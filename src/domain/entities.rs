use serde::Serialize;
use std::collections::HashSet;
use std::sync::{Arc, RwLock};

/// Names of the Docker services currently supervised: the static
/// `docker_services` list, or the last successful label-based discovery.
/// Written by the orchestrator each tick, read by the API (restart allowlist).
/// The lock is only held for short, synchronous sections (never across `.await`).
pub type MonitoredServices = Arc<RwLock<HashSet<String>>>;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum HealthStatus {
    Healthy,
    Critical(String),
    /// The check itself failed (e.g. Docker daemon unreachable): the real
    /// state of the service is not known. Never triggers a heal.
    Unknown(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceStatus {
    pub name: String,
    pub status: HealthStatus,
}

#[derive(Debug, Clone, Serialize)]
pub struct SystemMetrics {
    pub disk_usage_percent: u8,
    pub cpu_usage_percent: u8,
    pub ram_usage_percent: u8,
    pub ram_total_gb: f32,
    pub ram_used_gb: f32,
    pub services: Vec<ServiceStatus>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub enum Provider {
    Discord,
    Slack,
    Teams,
}

#[derive(Debug, Clone, Serialize)]
pub struct WebhookConfig {
    pub url: String,
    pub provider: Provider,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub api_port: u16,
    pub secret_token: String,
    pub disk_threshold: u8,
    pub docker_services: Option<Vec<String>>,
    pub webhooks: Vec<WebhookConfig>,
}

#[derive(Debug, Clone)]
pub enum Action {
    RestartDockerService(String),
    CleanLogs,
}

#[derive(Debug, Clone, Serialize)]
pub struct Alert {
    pub text: String,
    pub level: String,
    pub timestamp: String,
    pub data: Option<AlertData>,
    pub graph_link: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AlertData {
    pub service: String,
    pub action: String,
    pub details: Option<String>,
}
