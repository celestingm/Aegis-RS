use crate::application::graph_generator;
use crate::domain::entities::{
    Action, Alert, AlertData, Config, HealthStatus, MonitoredServices, ServiceStatus, SystemMetrics,
};
use crate::domain::ports::{MonitorPort, NotificationPort, RemediationPort};
use chrono::Local;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::time;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

/// Base delay after the first failed heal.
const BACKOFF_BASE: Duration = Duration::from_secs(30);
/// Upper bound for the backoff delay.
const BACKOFF_MAX: Duration = Duration::from_secs(15 * 60);

/// Consecutive healthy ticks required before a failing service's backoff
/// state is forgotten (avoids an immediate heal when a service flaps).
const HEALTHY_TICKS_TO_RESET: u32 = 3;

/// Ticks between status reports (6 ticks x 10 s = 60 s).
const REPORT_EVERY_TICKS: u64 = 6;

/// Per-service remediation state.
struct HealState {
    /// Consecutive failed heal attempts (0 after a success).
    failures: u32,
    /// No new alert/heal before this instant.
    next_attempt: Instant,
    /// Consecutive healthy ticks observed since the last critical one.
    healthy_streak: u32,
}

impl HealState {
    /// Records a healthy tick. Returns `true` when the state can be dropped:
    /// the service had failing heals and has now stayed healthy for
    /// `HEALTHY_TICKS_TO_RESET` consecutive ticks. A state with no failure
    /// (successful heal) is kept so its post-heal cooldown still applies.
    fn record_healthy_tick(&mut self) -> bool {
        self.healthy_streak = self.healthy_streak.saturating_add(1);
        self.failures > 0 && self.healthy_streak >= HEALTHY_TICKS_TO_RESET
    }

    /// Records a critical tick: the healthy streak starts over.
    fn record_critical_tick(&mut self) {
        self.healthy_streak = 0;
    }
}

/// "Services: H/T Healthy[, U Unknown]" line of the status report.
fn services_summary(services: &[ServiceStatus]) -> String {
    let healthy = services
        .iter()
        .filter(|s| matches!(s.status, HealthStatus::Healthy))
        .count();
    let unknown = services
        .iter()
        .filter(|s| matches!(s.status, HealthStatus::Unknown(_)))
        .count();
    let mut line = format!("Services: {}/{} Healthy", healthy, services.len());
    if unknown > 0 {
        line.push_str(&format!(", {} Unknown", unknown));
    }
    line
}

/// Whether `current` holds exactly the names in `services`.
fn same_services(current: &HashSet<String>, services: &[String]) -> bool {
    let wanted: HashSet<&str> = services.iter().map(String::as_str).collect();
    wanted.len() == current.len() && wanted.iter().all(|s| current.contains(*s))
}

/// Exponential backoff after `failures` consecutive failures:
/// 30 s, 60 s, 120 s... capped at 15 min.
fn backoff_delay(failures: u32) -> Duration {
    let exp = failures.saturating_sub(1).min(16);
    BACKOFF_BASE.saturating_mul(1u32 << exp).min(BACKOFF_MAX)
}

pub struct Orchestrator {
    config: Config,
    docker_monitor: Arc<dyn MonitorPort>,
    system_monitor: Arc<dyn MonitorPort>,
    remediator: Arc<dyn RemediationPort>,
    notifier: Arc<dyn NotificationPort>,
    metrics: Arc<Mutex<SystemMetrics>>,
    history: Arc<Mutex<VecDeque<SystemMetrics>>>,
    /// Shared with the API: services it may restart on request.
    monitored: MonitoredServices,
    last_discord_msg_id: Arc<Mutex<HashMap<String, String>>>, // Map webhook_url -> message_id
}

impl Orchestrator {
    pub fn new(
        config: Config,
        docker_monitor: Arc<dyn MonitorPort>,
        system_monitor: Arc<dyn MonitorPort>,
        remediator: Arc<dyn RemediationPort>,
        notifier: Arc<dyn NotificationPort>,
        metrics: Arc<Mutex<SystemMetrics>>,
        history: Arc<Mutex<VecDeque<SystemMetrics>>>,
    ) -> Self {
        Self {
            config,
            docker_monitor,
            system_monitor,
            remediator,
            notifier,
            metrics,
            history,
            monitored: MonitoredServices::default(),
            last_discord_msg_id: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Shares the set of supervised services (refreshed every tick) with
    /// another component, e.g. the API restart allowlist.
    pub fn with_monitored_services(mut self, monitored: MonitoredServices) -> Self {
        self.monitored = monitored;
        self
    }

    pub async fn run(&self, shutdown: CancellationToken) {
        let mut interval = time::interval(Duration::from_secs(10));
        let mut cooldowns: HashMap<String, Instant> = HashMap::new();
        let mut heal_states: HashMap<String, HealState> = HashMap::new();
        // Services whose last check errored (alert sent once per transition).
        let mut unknown_services: HashSet<String> = HashSet::new();
        // Last successful discovery result, reused if discovery fails.
        let mut last_discovered: Vec<String> = Vec::new();
        let mut discovery_failing = false;
        let cooldown_duration = Duration::from_secs(300);
        let mut tick_count = 0;

        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => {
                    info!("Orchestrator stopping.");
                    return;
                }
                _ = interval.tick() => {}
            }
            tick_count += 1;
            info!("Running health checks...");

            // Check System Metrics (CPU, RAM, Disk)
            let current_system_metrics = self.system_monitor.get_system_metrics().await;
            let disk_usage = current_system_metrics.disk_usage_percent;

            if tick_count % 6 == 0 {
                let mut h = self
                    .history
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                h.pop_front();
                h.push_back(current_system_metrics.clone());
            }

            // Status report every REPORT_EVERY_TICKS ticks; send_report filters per webhook provider.
            if tick_count % REPORT_EVERY_TICKS == 0 {
                info!("Sending periodic status report...");
                self.send_report(tick_count).await;
            }

            let services_to_check = if let Some(services) = &self.config.docker_services {
                services
            } else {
                match self.docker_monitor.discover_services().await {
                    Ok(list) => {
                        if discovery_failing {
                            info!("Service discovery recovered.");
                            discovery_failing = false;
                        }
                        last_discovered = list;
                    }
                    Err(e) => {
                        warn!(
                            "Service discovery failed: {:#}. Reusing last known list ({} services).",
                            e,
                            last_discovered.len()
                        );
                        if !discovery_failing {
                            discovery_failing = true;
                            self.broadcast_alert(Alert {
                                text: format!(
                                    "⚠️ Docker service discovery failed: {:#}. Monitoring the last known {} services.",
                                    e,
                                    last_discovered.len()
                                ),
                                level: "warning".to_string(),
                                timestamp: Local::now().to_rfc3339(),
                                data: Some(AlertData {
                                    service: "docker".to_string(),
                                    action: "discovery_failed".to_string(),
                                    details: Some(format!("{:#}", e)),
                                }),
                                graph_link: None,
                            })
                            .await;
                        }
                    }
                }
                &last_discovered
            };
            self.publish_monitored(services_to_check);

            let mut service_statuses = Vec::new();

            for service in services_to_check {
                let status = match self.docker_monitor.check_service(service).await {
                    Ok(status) => {
                        if unknown_services.remove(service) {
                            info!("Service {} can be checked again.", service);
                        }
                        status
                    }
                    Err(e) => {
                        warn!(
                            "Could not check service {}: {:#}. Reporting it as unknown, no remediation.",
                            service, e
                        );
                        let reason = format!("{:#}", e);
                        if unknown_services.insert(service.clone()) {
                            self.broadcast_alert(Alert {
                                text: format!(
                                    "❓ Service {} status is UNKNOWN: health check failed ({}).",
                                    service, reason
                                ),
                                level: "warning".to_string(),
                                timestamp: Local::now().to_rfc3339(),
                                data: Some(AlertData {
                                    service: service.clone(),
                                    action: "check_failed".to_string(),
                                    details: Some(reason.clone()),
                                }),
                                graph_link: None,
                            })
                            .await;
                        }
                        HealthStatus::Unknown(reason)
                    }
                };
                service_statuses.push(ServiceStatus {
                    name: service.clone(),
                    status: status.clone(),
                });

                match status {
                    HealthStatus::Critical(_) => {}
                    HealthStatus::Healthy => {
                        // Only forget a failing backoff once the service has
                        // stayed healthy for several consecutive ticks.
                        if heal_states
                            .get_mut(service)
                            .is_some_and(HealState::record_healthy_tick)
                        {
                            heal_states.remove(service);
                        }
                        continue;
                    }
                    // Unknown says nothing about health: never heal, and
                    // leave the healthy streak untouched.
                    HealthStatus::Unknown(_) => continue,
                }

                if let Some(state) = heal_states.get_mut(service) {
                    state.record_critical_tick();
                }

                let now = Instant::now();
                if let Some(state) = heal_states.get(service) {
                    if now < state.next_attempt {
                        warn!(
                            "Service {} is critical, but remediation is on cooldown/backoff. Skipping.",
                            service
                        );
                        continue;
                    }
                }

                info!("Service {} is critical. Attempting heal...", service);

                let alert = Alert {
                    text: format!("🚨 Service {} is DOWN. Restarting...", service),
                    level: "critical".to_string(),
                    timestamp: Local::now().to_rfc3339(),
                    data: Some(AlertData {
                        service: service.clone(),
                        action: "restart".to_string(),
                        details: None,
                    }),
                    graph_link: None,
                };
                self.broadcast_alert(alert).await;

                // Record the attempt whatever the outcome, so a failing heal
                // cannot trigger an alert/retry on every tick.
                let state = heal_states.entry(service.clone()).or_insert(HealState {
                    failures: 0,
                    next_attempt: now,
                    healthy_streak: 0,
                });
                match self
                    .remediator
                    .heal(Action::RestartDockerService(service.to_string()))
                    .await
                {
                    Ok(_) => {
                        state.failures = 0;
                        state.next_attempt = now + cooldown_duration;
                    }
                    Err(e) => {
                        state.failures += 1;
                        let delay = backoff_delay(state.failures);
                        state.next_attempt = now + delay;
                        error!(
                            "Heal failed for {} ({} consecutive failures, next attempt in {}s): {}",
                            service,
                            state.failures,
                            delay.as_secs(),
                            e
                        );
                    }
                }
            }

            if disk_usage > self.config.disk_threshold {
                let now = Instant::now();
                let last_heal = cooldowns.get("disk_cleanup");

                let should_run = match last_heal {
                    Some(last) => now.duration_since(*last) >= cooldown_duration,
                    None => true,
                };

                if should_run {
                    info!("Disk usage critical ({}%). Cleaning logs...", disk_usage);

                    let alert = Alert {
                        text: format!("💾 Disk Usage Critical: {}%. Cleaning logs...", disk_usage),
                        level: "warning".to_string(),
                        timestamp: Local::now().to_rfc3339(),
                        data: Some(AlertData {
                            service: "system".to_string(),
                            action: "clean_logs".to_string(),
                            details: Some(format!("Usage: {}%", disk_usage)),
                        }),
                        graph_link: None,
                    };
                    self.broadcast_alert(alert).await;

                    if let Err(e) = self.remediator.heal(Action::CleanLogs).await {
                        error!("Disk cleanup failed: {}", e);
                    }
                    cooldowns.insert("disk_cleanup".to_string(), now);
                } else {
                    warn!("Disk usage critical, but cleanup on cooldown.");
                }
            }

            {
                let mut guard = self
                    .metrics
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *guard = SystemMetrics {
                    services: service_statuses,
                    ..current_system_metrics
                };
            }

            // Send startup report at the end of the first tick (once metrics are populated)
            if tick_count == 1 && !self.config.webhooks.is_empty() {
                info!("Sending startup status report...");
                self.send_report(0).await;
            }
        }
    }

    /// Publishes the currently supervised services to the shared set, taking
    /// the write lock only when the list actually changed.
    fn publish_monitored(&self, services: &[String]) {
        let unchanged = {
            let current = self
                .monitored
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            same_services(&current, services)
        };
        if !unchanged {
            let mut guard = self
                .monitored
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = services.iter().cloned().collect();
        }
    }

    async fn broadcast_alert(&self, alert: Alert) {
        for webhook in &self.config.webhooks {
            self.notifier.send_alert(webhook, alert.clone()).await;
        }
    }

    async fn send_report(&self, tick_count: u64) {
        if self.config.webhooks.is_empty() {
            return;
        }

        let (message, png_data) = {
            let metrics = self
                .metrics
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let history = self
                .history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            let mut msg = String::new();
            msg.push_str("**System Status Report**\n");
            msg.push_str(&format!("Disk: {}%\n", metrics.disk_usage_percent));
            msg.push_str(&format!("CPU: {}%\n", metrics.cpu_usage_percent));
            msg.push_str(&format!(
                "RAM: {}% ({:.1}GB/{:.1}GB)\n",
                metrics.ram_usage_percent, metrics.ram_used_gb, metrics.ram_total_gb
            ));

            msg.push('\n');
            msg.push_str(&services_summary(&metrics.services));

            if !metrics.services.is_empty() {
                msg.push('\n');
                for service in &metrics.services {
                    let status_text = match service.status {
                        HealthStatus::Healthy => "[OK]",
                        HealthStatus::Critical(_) => "[ERR]",
                        HealthStatus::Unknown(_) => "[???]",
                    };
                    msg.push_str(&format!("{} {}\n", status_text, service.name));
                }
            }

            // Generate PNG
            let png_data = match graph_generator::generate_png_buffer(&history, &metrics) {
                Ok(data) => Some(data),
                Err(e) => {
                    error!("Failed to generate PNG for report: {}", e);
                    None
                }
            };
            (msg, png_data)
        };

        for (idx, webhook) in self.config.webhooks.iter().enumerate() {
            // Frequency Logic:
            // Discord: Every time (Live Dashboard)
            // Slack/Teams: Only once every hour (360 ticks of 10s = 1h), or startup

            let should_send = match webhook.provider {
                crate::domain::entities::Provider::Discord => true, // Always update dashboard
                _ => tick_count == 0 || tick_count.is_multiple_of(360), // Hourly for others to avoid spam
            };

            if !should_send {
                continue;
            }

            let previous_id = {
                let guard = self
                    .last_discord_msg_id
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.get(&webhook.url).cloned()
            };

            match self
                .notifier
                .send_status_report(
                    webhook,
                    message.clone(),
                    png_data.clone(),
                    previous_id.as_deref(),
                )
                .await
            {
                Ok(Some(new_id)) => {
                    let mut guard = self
                        .last_discord_msg_id
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.insert(webhook.url.clone(), new_id);
                }
                Ok(None) => {}
                Err(e) => {
                    // Never log the webhook URL (contains the secret token);
                    // reqwest errors embed it, so strip it before display.
                    let reason = match e.downcast::<reqwest::Error>() {
                        Ok(re) => re.without_url().to_string(),
                        Err(e) => e.to_string(),
                    };
                    error!(
                        "Failed to send/edit status report to webhook #{} ({:?}): {}",
                        idx, webhook.provider, reason
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_from_base() {
        assert_eq!(backoff_delay(1), Duration::from_secs(30));
        assert_eq!(backoff_delay(2), Duration::from_secs(60));
        assert_eq!(backoff_delay(3), Duration::from_secs(120));
    }

    #[test]
    fn backoff_is_capped() {
        assert_eq!(backoff_delay(6), BACKOFF_MAX);
        assert_eq!(backoff_delay(1000), BACKOFF_MAX);
    }

    #[test]
    fn backoff_zero_failures_is_base() {
        assert_eq!(backoff_delay(0), BACKOFF_BASE);
    }

    fn failing_state() -> HealState {
        HealState {
            failures: 2,
            next_attempt: Instant::now() + Duration::from_secs(60),
            healthy_streak: 0,
        }
    }

    #[test]
    fn single_healthy_tick_keeps_backoff() {
        let mut s = failing_state();
        assert!(!s.record_healthy_tick());
        assert_eq!(s.failures, 2);
    }

    #[test]
    fn backoff_reset_after_consecutive_healthy_ticks() {
        let mut s = failing_state();
        for _ in 1..HEALTHY_TICKS_TO_RESET {
            assert!(!s.record_healthy_tick());
        }
        assert!(s.record_healthy_tick());
    }

    #[test]
    fn flapping_restarts_healthy_streak() {
        let mut s = failing_state();
        for _ in 1..HEALTHY_TICKS_TO_RESET {
            assert!(!s.record_healthy_tick());
        }
        s.record_critical_tick();
        assert!(!s.record_healthy_tick());
    }

    #[test]
    fn successful_heal_state_is_kept_for_cooldown() {
        let mut s = failing_state();
        s.failures = 0;
        for _ in 0..10 {
            assert!(!s.record_healthy_tick());
        }
    }

    fn svc(name: &str, status: HealthStatus) -> ServiceStatus {
        ServiceStatus {
            name: name.to_string(),
            status,
        }
    }

    #[test]
    fn summary_counts_unknown_separately() {
        let services = vec![
            svc("a", HealthStatus::Healthy),
            svc("b", HealthStatus::Healthy),
            svc("c", HealthStatus::Unknown("docker down".into())),
        ];
        assert_eq!(
            services_summary(&services),
            "Services: 2/3 Healthy, 1 Unknown"
        );
    }

    #[test]
    fn same_services_detects_changes() {
        let set: HashSet<String> = ["a", "b"].iter().map(|s| s.to_string()).collect();
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(same_services(&set, &v(&["b", "a"])));
        assert!(same_services(&set, &v(&["a", "b", "a"])));
        assert!(!same_services(&set, &v(&["a"])));
        assert!(!same_services(&set, &v(&["a", "c"])));
        assert!(!same_services(&set, &v(&["a", "b", "c"])));
        assert!(same_services(&HashSet::new(), &[]));
    }

    #[test]
    fn summary_without_unknown() {
        let services = vec![
            svc("a", HealthStatus::Healthy),
            svc("b", HealthStatus::Critical("exited".into())),
        ];
        assert_eq!(services_summary(&services), "Services: 1/2 Healthy");
    }
}
