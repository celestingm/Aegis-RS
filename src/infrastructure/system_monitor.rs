use crate::domain::entities::{HealthStatus, SystemMetrics};
use crate::domain::ports::MonitorPort;
use anyhow::Result;
use std::sync::{Arc, Mutex};
use sysinfo::{Disks, System};
use tracing::error;

struct Probe {
    sys: System,
    disks: Disks,
}

impl Probe {
    fn collect(&mut self) -> SystemMetrics {
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        self.disks.refresh_list();

        let disk_usage_percent = self
            .disks
            .iter()
            .find(|disk| disk.mount_point() == std::path::Path::new("/"))
            .map(|disk| {
                let total = disk.total_space();
                let used = total.saturating_sub(disk.available_space());
                if total > 0 {
                    ((used as f64 / total as f64) * 100.0) as u8
                } else {
                    0
                }
            })
            .unwrap_or(0);

        let cpu_usage_percent = self.sys.global_cpu_info().cpu_usage() as u8;

        let total_ram = self.sys.total_memory() as f64;
        let used_ram = self.sys.used_memory() as f64;
        let ram_usage_percent = if total_ram > 0.0 {
            ((used_ram / total_ram) * 100.0) as u8
        } else {
            0
        };

        SystemMetrics {
            disk_usage_percent,
            cpu_usage_percent,
            ram_usage_percent,
            ram_total_gb: (total_ram / 1_073_741_824.0) as f32,
            ram_used_gb: (used_ram / 1_073_741_824.0) as f32,
            services: vec![], // Services are filled by DockerMonitor
        }
    }
}

pub struct SystemMonitor {
    probe: Arc<Mutex<Probe>>,
}

impl SystemMonitor {
    pub fn new() -> Self {
        let mut sys = System::new();
        sys.refresh_cpu_usage();
        sys.refresh_memory();
        Self {
            probe: Arc::new(Mutex::new(Probe {
                sys,
                disks: Disks::new_with_refreshed_list(),
            })),
        }
    }
}

#[async_trait::async_trait]
impl MonitorPort for SystemMonitor {
    async fn check_service(&self, _name: &str) -> Result<HealthStatus> {
        Ok(HealthStatus::Healthy)
    }

    async fn discover_services(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }

    async fn get_system_metrics(&self) -> SystemMetrics {
        let probe = Arc::clone(&self.probe);
        let collected = tokio::task::spawn_blocking(move || {
            probe
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .collect()
        })
        .await;

        collected.unwrap_or_else(|e| {
            error!("System metrics collection failed: {}", e);
            SystemMetrics {
                disk_usage_percent: 0,
                cpu_usage_percent: 0,
                ram_usage_percent: 0,
                ram_total_gb: 0.0,
                ram_used_gb: 0.0,
                services: vec![],
            }
        })
    }
}
