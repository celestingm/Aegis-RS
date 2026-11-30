use crate::domain::entities::Action;
use crate::domain::ports::RemediationPort;
use anyhow::{Context, Result};
use async_trait::async_trait;
use std::process::Output;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;
use tracing::info;

use crate::domain::entities::Config;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

pub struct SystemRemediator {
    _config: Config,
}

impl SystemRemediator {
    pub fn new(config: Config) -> Self {
        Self { _config: config }
    }
}

async fn run(program: &str, args: &[&str]) -> Result<Output> {
    let output = Command::new(program).args(args).kill_on_drop(true).output();
    timeout(COMMAND_TIMEOUT, output)
        .await
        .with_context(|| format!("{} timed out after {}s", program, COMMAND_TIMEOUT.as_secs()))?
        .with_context(|| format!("Failed to execute {}", program))
}

#[async_trait]
impl RemediationPort for SystemRemediator {
    async fn heal(&self, action: Action) -> Result<()> {
        match action {
            Action::RestartDockerService(service) => {
                info!("Executing: docker restart {}", service);
                let output = run("docker", &["restart", "--", &service]).await?;

                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    anyhow::bail!("Docker restart failed: {}", stderr);
                }
            }
            Action::CleanLogs => {
                info!("Executing: journalctl --vacuum-time=7d");
                let output = run("journalctl", &["--vacuum-time=7d"]).await?;

                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    anyhow::bail!("Journal cleanup failed: {}", stderr);
                }
            }
        }
        Ok(())
    }
}
