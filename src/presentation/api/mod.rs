use crate::domain::entities::{Action, HealthStatus, MonitoredServices, SystemMetrics};
use crate::domain::ports::RemediationPort;
use anyhow::Context;
use axum::{
    body::Bytes,
    extract::State,
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    response::Html,
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;
use tower_http::trace::TraceLayer;
use tracing::{error, info, warn};

#[derive(Clone)]
pub struct AppState {
    pub metrics: Arc<Mutex<SystemMetrics>>,
    pub history: Arc<Mutex<VecDeque<SystemMetrics>>>,
    pub secret_token: String,
    /// Services currently supervised by the orchestrator (static list or last
    /// successful discovery): the only valid `restart` targets.
    pub monitored: MonitoredServices,
    pub remediator: Arc<dyn RemediationPort>,
}

/// Serves the API on an already bound `listener` (bound by the caller so a bind
/// failure is detected before any other task starts) until `shutdown` fires.
pub async fn start_server(
    listener: tokio::net::TcpListener,
    state: AppState,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    let app = Router::new()
        .route("/metrics", get(get_metrics))
        .route("/graph", get(get_graph))
        .route("/webhook", post(handle_webhook))
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    match listener.local_addr() {
        Ok(addr) => info!("API Server listening on {}", addr),
        Err(e) => warn!("API Server listening (local address unavailable: {})", e),
    }
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await
        .context("API server failed")?;
    Ok(())
}

use crate::application::graph_generator;

async fn get_graph(State(state): State<AppState>) -> Html<String> {
    let metrics = state
        .metrics
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let history = state
        .history
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();

    let svg_content = graph_generator::generate_svg_string(&history, &metrics)
        .unwrap_or_else(|e| format!("<svg><text>Error generating graph: {}</text></svg>", e));

    let html = format!(
        r#"<!DOCTYPE html>
<html>
<head>
    <title>Aegis-RS System Status</title>
    <meta http-equiv="refresh" content="5">
    <style>
        body {{ background-color: #1e1e2e; display: flex; justify-content: center; align-items: center; height: 100vh; margin: 0; }}
    </style>
</head>
<body>
    {}
</body>
</html>"#,
        svg_content
    );

    Html(html)
}

async fn get_metrics(State(state): State<AppState>) -> impl axum::response::IntoResponse {
    // Hold the lock only long enough to clone.
    let metrics = state
        .metrics
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        render_prometheus(&metrics),
    )
}

/// Escape a label value per the Prometheus text exposition format.
fn escape_label_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out
}

fn push_gauge(out: &mut String, name: &str, help: &str, value: impl std::fmt::Display) {
    out.push_str(&format!(
        "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}\n"
    ));
}

/// Render system metrics in the Prometheus text exposition format (0.0.4).
fn render_prometheus(metrics: &SystemMetrics) -> String {
    let mut out = String::new();

    push_gauge(
        &mut out,
        "aegis_disk_usage_percent",
        "Disk usage in percent",
        metrics.disk_usage_percent,
    );
    push_gauge(
        &mut out,
        "aegis_cpu_usage_percent",
        "CPU usage in percent",
        metrics.cpu_usage_percent,
    );
    push_gauge(
        &mut out,
        "aegis_ram_usage_percent",
        "RAM usage in percent",
        metrics.ram_usage_percent,
    );
    push_gauge(
        &mut out,
        "aegis_ram_total_bytes",
        "Total RAM in bytes",
        (metrics.ram_total_gb as f64 * 1_073_741_824.0).round(),
    );
    push_gauge(
        &mut out,
        "aegis_ram_used_bytes",
        "Used RAM in bytes",
        (metrics.ram_used_gb as f64 * 1_073_741_824.0).round(),
    );

    out.push_str(
        "# HELP aegis_service_up Status of docker services (1 = healthy, 0 = not healthy)\n",
    );
    out.push_str("# TYPE aegis_service_up gauge\n");
    for service in &metrics.services {
        let val = i32::from(matches!(service.status, HealthStatus::Healthy));
        out.push_str(&format!(
            "aegis_service_up{{name=\"{}\"}} {}\n",
            escape_label_value(&service.name),
            val
        ));
    }

    // A failed check (e.g. Docker daemon unreachable) reports the service as
    // down above AND flags it here, so "down" and "unknown" can be told apart.
    out.push_str(
        "# HELP aegis_service_check_failed Whether the last health check of the service failed (1 = status unknown)\n",
    );
    out.push_str("# TYPE aegis_service_check_failed gauge\n");
    for service in &metrics.services {
        let val = i32::from(matches!(service.status, HealthStatus::Unknown(_)));
        out.push_str(&format!(
            "aegis_service_check_failed{{name=\"{}\"}} {}\n",
            escape_label_value(&service.name),
            val
        ));
    }

    out
}

#[cfg(test)]
mod metrics_render_tests {
    use super::*;
    use crate::domain::entities::ServiceStatus;

    fn sample(name: &str) -> SystemMetrics {
        SystemMetrics {
            disk_usage_percent: 42,
            cpu_usage_percent: 7,
            ram_usage_percent: 50,
            ram_total_gb: 2.0,
            ram_used_gb: 1.0,
            services: vec![ServiceStatus {
                name: name.to_string(),
                status: HealthStatus::Healthy,
            }],
        }
    }

    #[test]
    fn unknown_service_is_down_and_flagged() {
        let mut m = sample("web");
        m.services.push(ServiceStatus {
            name: "db".to_string(),
            status: HealthStatus::Unknown("docker unreachable".to_string()),
        });
        m.services.push(ServiceStatus {
            name: "cache".to_string(),
            status: HealthStatus::Critical("exited".to_string()),
        });
        let out = render_prometheus(&m);
        assert!(out.contains("aegis_service_up{name=\"web\"} 1\n"));
        assert!(out.contains("aegis_service_check_failed{name=\"web\"} 0\n"));
        assert!(out.contains("aegis_service_up{name=\"db\"} 0\n"));
        assert!(out.contains("aegis_service_check_failed{name=\"db\"} 1\n"));
        assert!(out.contains("aegis_service_up{name=\"cache\"} 0\n"));
        assert!(out.contains("aegis_service_check_failed{name=\"cache\"} 0\n"));
    }

    #[test]
    fn escapes_label_value() {
        let out = render_prometheus(&sample("a\\b\"c\nd"));
        assert!(out.contains("aegis_service_up{name=\"a\\\\b\\\"c\\nd\"} 1\n"));
    }

    #[test]
    fn has_help_and_type_for_each_metric() {
        let out = render_prometheus(&sample("web"));
        for m in [
            "aegis_disk_usage_percent",
            "aegis_cpu_usage_percent",
            "aegis_ram_usage_percent",
            "aegis_ram_total_bytes",
            "aegis_ram_used_bytes",
            "aegis_service_up",
            "aegis_service_check_failed",
        ] {
            assert!(out.contains(&format!("# HELP {m} ")), "missing HELP {m}");
            assert!(
                out.contains(&format!("# TYPE {m} gauge\n")),
                "missing TYPE {m}"
            );
        }
    }

    #[test]
    fn renders_values() {
        let out = render_prometheus(&sample("web"));
        assert!(out.contains("aegis_disk_usage_percent 42\n"));
        assert!(out.contains("aegis_ram_total_bytes 2147483648\n"));
        assert!(out.contains("aegis_ram_used_bytes 1073741824\n"));
    }
}

#[derive(Deserialize)]
struct WebhookRequest {
    action: String,
    target: Option<String>,
}

const MAX_TARGET_LEN: usize = 128;

fn error_response(status: StatusCode, error: &str) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "error": error })))
}

fn is_authorized(headers: &HeaderMap, secret: &str) -> bool {
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    match token {
        Some(token) if !secret.is_empty() => token.as_bytes().ct_eq(secret.as_bytes()).into(),
        _ => false,
    }
}

fn is_valid_container_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TARGET_LEN
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Restart authorization: only a currently supervised service may be restarted.
fn is_target_allowed(allowed: &HashSet<String>, target: &str) -> bool {
    allowed.contains(target)
}

fn spawn_action(remediator: Arc<dyn RemediationPort>, action: Action) {
    tokio::spawn(async move {
        if let Err(e) = remediator.heal(action.clone()).await {
            error!("Webhook action {:?} failed: {:#}", action, e);
        }
    });
}

async fn handle_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    if !is_authorized(&headers, &state.secret_token) {
        warn!("Unauthorized webhook attempt");
        return error_response(StatusCode::UNAUTHORIZED, "unauthorized");
    }

    let Ok(request) = serde_json::from_slice::<WebhookRequest>(&body) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_payload");
    };

    let action = match request.action.as_str() {
        "restart" => {
            let Some(target) = request.target else {
                return error_response(StatusCode::BAD_REQUEST, "missing_target");
            };
            if !is_valid_container_name(&target) {
                return error_response(StatusCode::BAD_REQUEST, "invalid_target");
            }
            let allowed = {
                let monitored = state
                    .monitored
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                is_target_allowed(&monitored, &target)
            };
            if !allowed {
                warn!(
                    "Webhook restart refused for non-allowlisted target {}",
                    target
                );
                return error_response(StatusCode::FORBIDDEN, "target_not_allowed");
            }
            info!("Webhook accepted: action=restart target={}", target);
            Action::RestartDockerService(target)
        }
        "clean_logs" => {
            info!("Webhook accepted: action=clean_logs");
            Action::CleanLogs
        }
        _ => return error_response(StatusCode::BAD_REQUEST, "unknown_action"),
    };

    spawn_action(state.remediator.clone(), action);
    (
        StatusCode::ACCEPTED,
        Json(json!({ "status": "action_triggered" })),
    )
}

#[cfg(test)]
mod webhook_auth_tests {
    use super::*;

    fn set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn allows_supervised_target() {
        let allowed = set(&["web", "db"]);
        assert!(is_target_allowed(&allowed, "web"));
        assert!(is_target_allowed(&allowed, "db"));
    }

    #[test]
    fn refuses_unsupervised_target() {
        let allowed = set(&["web"]);
        assert!(!is_target_allowed(&allowed, "db"));
        assert!(!is_target_allowed(&allowed, "WEB"));
        assert!(!is_target_allowed(&allowed, "web "));
    }

    #[test]
    fn empty_set_refuses_everything() {
        // Discovery mode before the first successful discovery.
        assert!(!is_target_allowed(&HashSet::new(), "web"));
    }
}
