use crate::domain::entities::HealthStatus;
use crate::domain::ports::MonitorPort;
use anyhow::{bail, Context, Result};
use std::process::Output;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;
use tracing::error;

const DOCKER_TIMEOUT: Duration = Duration::from_secs(10);

pub struct DockerMonitor;

impl DockerMonitor {
    pub fn new() -> Self {
        Self
    }
}

async fn run_docker(args: &[&str]) -> Result<Output> {
    let output = Command::new("docker")
        .args(args)
        .kill_on_drop(true)
        .output();
    timeout(DOCKER_TIMEOUT, output)
        .await
        .with_context(|| format!("docker {} timed out", args[0]))?
        .with_context(|| format!("Failed to execute docker {}", args[0]))
}

fn is_missing_container(stderr: &str) -> bool {
    stderr.contains("No such object") || stderr.contains("No such container")
}

#[async_trait::async_trait]
impl MonitorPort for DockerMonitor {
    async fn check_service(&self, service_name: &str) -> Result<HealthStatus> {
        let output = run_docker(&[
            "inspect",
            "--type",
            "container",
            "-f",
            "{{.State.Running}}",
            "--",
            service_name,
        ])
        .await?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if is_missing_container(&stderr) {
                error!("Service {} not found", service_name);
                return Ok(HealthStatus::Critical(format!(
                    "Service {} not found",
                    service_name
                )));
            }
            bail!("docker inspect failed: {}", stderr.trim());
        }

        if String::from_utf8_lossy(&output.stdout).trim() == "true" {
            Ok(HealthStatus::Healthy)
        } else {
            error!("Service {} is NOT running", service_name);
            Ok(HealthStatus::Critical(format!(
                "Service {} is down",
                service_name
            )))
        }
    }

    async fn get_system_metrics(&self) -> crate::domain::entities::SystemMetrics {
        crate::domain::entities::SystemMetrics {
            disk_usage_percent: 0,
            cpu_usage_percent: 0,
            ram_usage_percent: 0,
            ram_total_gb: 0.0,
            ram_used_gb: 0.0,
            services: vec![],
        }
    }

    async fn discover_services(&self) -> Result<Vec<String>> {
        let output = run_docker(&[
            "ps",
            "--filter",
            "label=aegis.monitor=true",
            "--format",
            "{{.Names}}",
        ])
        .await?;

        if !output.status.success() {
            bail!(
                "docker ps failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }

        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect())
    }
}
