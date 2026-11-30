mod application;
mod domain;
mod infrastructure;
mod presentation;

use crate::application::orchestrator::Orchestrator;
use crate::domain::entities::MonitoredServices;
use crate::domain::ports::{ConfigPort, MonitorPort, RemediationPort};
use crate::infrastructure::config_loader::FileConfigLoader;
use crate::infrastructure::docker_monitor::DockerMonitor;
use crate::infrastructure::notification_adapter::WebhookNotifier;
use crate::infrastructure::remediation_adapter::SystemRemediator;
use crate::infrastructure::system_monitor::SystemMonitor;
use crate::presentation::api::{start_server, AppState};
use anyhow::Context;
use clap::{Parser, Subcommand};
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn, Level};
use tracing_subscriber::FmtSubscriber;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    #[arg(short, long, default_value = "config.toml")]
    config: String,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    Webhook {
        #[command(subcommand)]
        action: WebhookCommands,
    },
}

#[derive(Subcommand, Debug)]
enum WebhookCommands {
    Add {
        #[arg(long)]
        url: String,
        #[arg(long)]
        provider: String,
    },
    List,
}

/// Timeout of a single remediation command (`docker restart`), mirrored from
/// `infrastructure/remediation_adapter.rs` (`COMMAND_TIMEOUT`).
const REMEDIATION_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// Safety margin on top of the worst-case orchestrator iteration (notifications, API drain).
const SHUTDOWN_MARGIN: Duration = Duration::from_secs(15);

/// Grace period for tasks to stop after a shutdown request. The orchestrator only
/// observes cancellation between ticks, so an in-flight heal can run for up to
/// `REMEDIATION_COMMAND_TIMEOUT`; abandoning it earlier would kill `docker restart`
/// mid-way (`kill_on_drop`). The systemd unit must set `TimeoutStopSec` above this
/// value (e.g. 60s), otherwise systemd sends SIGKILL first.
const SHUTDOWN_TIMEOUT: Duration =
    Duration::from_secs(REMEDIATION_COMMAND_TIMEOUT.as_secs() + SHUTDOWN_MARGIN.as_secs());

/// Registers the Ctrl+C / SIGTERM handlers immediately (synchronously) and returns a
/// future that resolves when one of them fires. Signals received after this call
/// but before the future is first polled are not lost.
fn install_shutdown_signal() -> impl std::future::Future<Output = ()> {
    #[cfg(unix)]
    let mut sigterm = {
        use tokio::signal::unix::{signal, SignalKind};
        signal(SignalKind::terminate())
            .map_err(|e| error!("Failed to listen for SIGTERM: {}", e))
            .ok()
    };
    #[cfg(unix)]
    let mut sigint = {
        use tokio::signal::unix::{signal, SignalKind};
        signal(SignalKind::interrupt())
            .map_err(|e| error!("Failed to listen for SIGINT: {}", e))
            .ok()
    };

    async move {
        #[cfg(unix)]
        {
            let term = async {
                match sigterm.as_mut() {
                    Some(s) => {
                        s.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            let int = async {
                match sigint.as_mut() {
                    Some(s) => {
                        s.recv().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                () = int => info!("Received Ctrl+C."),
                () = term => info!("Received SIGTERM."),
            }
        }
        #[cfg(not(unix))]
        {
            if let Err(e) = tokio::signal::ctrl_c().await {
                error!("Failed to listen for Ctrl+C: {}", e);
                std::future::pending::<()>().await;
            }
            info!("Received Ctrl+C.");
        }
    }
}

/// Masks a webhook URL (which embeds a secret token): keeps scheme and host only.
fn mask_webhook_url(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split(['/', '?', '#']).next().unwrap_or("");
            format!("{}://{}/…", scheme, host)
        }
        None => "***".to_string(),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let subscriber = FmtSubscriber::builder()
        .with_max_level(Level::INFO)
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("setting default subscriber failed");

    let args = Args::parse();

    // Handle CLI commands first
    if let Some(Commands::Webhook { action }) = &args.command {
        let loader = FileConfigLoader;
        match action {
            WebhookCommands::Add { url, provider } => {
                loader
                    .add_webhook(&args.config, url.clone(), provider.clone())
                    .with_context(|| format!("Failed to add webhook to {}", args.config))?;
                info!("Successfully added webhook to {}", args.config);
            }
            WebhookCommands::List => {
                let hooks = loader
                    .list_webhooks(&args.config)
                    .with_context(|| format!("Failed to list webhooks from {}", args.config))?;
                println!("Configured Webhooks:");
                for (url, provider) in hooks {
                    println!("- Provider: {}, URL: {}", provider, mask_webhook_url(&url));
                }
            }
        }
        return Ok(());
    }

    info!("Starting Aegis-RS v{}", env!("CARGO_PKG_VERSION"));

    let config_loader = FileConfigLoader;
    let config = config_loader.load_config(&args.config).with_context(|| {
        format!(
            "Refusing to start: invalid or unreadable config {}",
            args.config
        )
    })?;
    info!("Configuration loaded.");

    // Install signal handlers before any further startup work so an early
    // SIGTERM/Ctrl+C is not fatal; consumed by the final select!.
    let shutdown_signal = install_shutdown_signal();
    tokio::pin!(shutdown_signal);

    // Bind the API before starting the orchestrator: if the port is unavailable
    // the process must exit before any tick (alerts, restarts) has run.
    let api_addr = format!("0.0.0.0:{}", config.api_port);
    let listener = tokio::net::TcpListener::bind(&api_addr)
        .await
        .with_context(|| format!("Refusing to start: failed to bind API on {api_addr}"))?;

    let remediator: Arc<dyn RemediationPort> = Arc::new(SystemRemediator::new(config.clone()));
    let notifier = Arc::new(WebhookNotifier::new()?);
    let docker_monitor = Arc::new(DockerMonitor::new());
    let system_monitor = Arc::new(SystemMonitor::new());

    // Fetch initial metrics to populate history
    let initial_metrics = system_monitor.get_system_metrics().await;

    let metrics = Arc::new(Mutex::new(initial_metrics.clone()));

    // Store history of SystemMetrics for graph generation
    let mut history_deque = VecDeque::with_capacity(60);
    for _ in 0..60 {
        history_deque.push_back(initial_metrics.clone());
    }
    let history = Arc::new(Mutex::new(history_deque));

    // Services the API may restart; seeded with the static list (if any) and
    // refreshed by the orchestrator on every tick (label discovery included).
    let monitored: MonitoredServices = Arc::new(RwLock::new(
        config
            .docker_services
            .iter()
            .flatten()
            .cloned()
            .collect::<HashSet<String>>(),
    ));

    let orchestrator = Orchestrator::new(
        config.clone(),
        docker_monitor,
        system_monitor,
        remediator.clone(),
        notifier.clone(),
        metrics.clone(),
        history.clone(),
    )
    .with_monitored_services(monitored.clone());

    let shutdown = CancellationToken::new();

    let orchestrator = Arc::new(orchestrator);
    let orchestrator_token = shutdown.clone();
    let mut orchestrator_handle =
        tokio::spawn(async move { orchestrator.run(orchestrator_token).await });

    let app_state = AppState {
        metrics: metrics.clone(),
        history: history.clone(),
        secret_token: config.secret_token.clone(),
        monitored,
        remediator,
    };

    let mut server_handle = tokio::spawn(start_server(listener, app_state, shutdown.clone()));

    tokio::select! {
        () = &mut shutdown_signal => {
            info!("Shutting down (timeout {}s)...", SHUTDOWN_TIMEOUT.as_secs());
            shutdown.cancel();
            let tasks = async { tokio::join!(server_handle, orchestrator_handle) };
            match tokio::time::timeout(SHUTDOWN_TIMEOUT, tasks).await {
                Ok((server_res, orchestrator_res)) => {
                    match server_res {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => warn!("API server stopped with error: {:#}", e),
                        Err(e) => warn!("API server task failed: {}", e),
                    }
                    if let Err(e) = orchestrator_res {
                        warn!("Orchestrator task failed: {}", e);
                    }
                }
                Err(_) => warn!(
                    "Tasks did not stop within {}s, exiting anyway",
                    SHUTDOWN_TIMEOUT.as_secs()
                ),
            }
            info!("shutdown complete");
            Ok(())
        }
        res = &mut server_handle => {
            let err = match res {
                Ok(Ok(())) => anyhow::anyhow!("API server exited unexpectedly"),
                Ok(Err(e)) => e,
                Err(e) => anyhow::Error::new(e).context("API server task aborted"),
            };
            error!("API server stopped: {:#}", err);
            shutdown.cancel();
            if tokio::time::timeout(SHUTDOWN_TIMEOUT, orchestrator_handle).await.is_err() {
                warn!("Orchestrator did not stop within {}s", SHUTDOWN_TIMEOUT.as_secs());
            }
            Err(err)
        }
        res = &mut orchestrator_handle => {
            let err = match res {
                Ok(()) => anyhow::anyhow!("Orchestrator loop exited unexpectedly"),
                Err(e) => anyhow::Error::new(e).context("Orchestrator task panicked or was aborted"),
            };
            error!("Orchestrator stopped: {:#}", err);
            shutdown.cancel();
            if tokio::time::timeout(SHUTDOWN_TIMEOUT, server_handle).await.is_err() {
                warn!("API server did not stop within {}s", SHUTDOWN_TIMEOUT.as_secs());
            }
            Err(err)
        }
    }
}
