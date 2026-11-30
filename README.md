# Aegis-RS

> **Autonomous Self-Healing Infrastructure Orchestrator**
>
> *Built with Rust, Tokio, and Clean Architecture.*

![Rust](https://img.shields.io/badge/rust-%23000000.svg?style=for-the-badge&logo=rust&logoColor=white)
![Build Status](https://github.com/celestingm/Aegis-RS/actions/workflows/ci.yml/badge.svg)
![License](https://img.shields.io/badge/license-MIT-green.svg?style=for-the-badge)

---

**Aegis-RS** is a monitoring and self-healing agent for Docker hosts. It tracks CPU, RAM and disk usage together with the state of selected Docker containers, restarts containers that are not running, and sends status reports to Discord, Slack or Microsoft Teams.

## Features

- **System and service monitoring** — Samples CPU usage, RAM usage and disk usage, and checks the state of the supervised Docker containers, every 10 seconds.
- **Self-healing** — Restarts a supervised container that is not running (or not found) with `docker restart`, with a cooldown and exponential backoff. Runs `journalctl --vacuum-time=7d` when disk usage exceeds `disk_threshold`.
- **Status reports** — Sends periodic reports to the configured webhooks. Discord reports include a PNG chart of recent metrics and update the same message; Slack and Teams reports are text only.
- **Notifications** — Supports Discord, Slack and Microsoft Teams webhooks. Alerts are sent when a service goes down, when its status cannot be determined, and when disk cleanup is triggered.
- **HTTP API** — `/metrics` (Prometheus text format), `/graph` (auto-refreshing SVG page) and an authenticated `/webhook` endpoint for manual remediation.
- **CLI webhook management** — Add or list webhooks from the command line.
- **Hexagonal architecture** — Domain, application, infrastructure and presentation layers.

## Requirements

Aegis-RS drives the host through external programs and libraries:

- The `docker` command-line client, able to reach the Docker daemon (for example through `/var/run/docker.sock`). Aegis-RS runs `docker inspect`, `docker ps` and `docker restart`; it does not use the Docker API directly.
- `journalctl`, only for the `clean_logs` remediation. It acts on the journal of the machine where it runs.
- `libfontconfig` (runtime), used to render charts.
- OpenSSL and CA certificates for HTTPS webhooks.
- Linux. Signal handling is written for Unix; other platforms are not documented here.

---

## Installation

### Option 1: Download Binary

1. Go to the [Releases](https://github.com/celestingm/Aegis-RS/releases) page.
2. Download the `aegis-rs` binary for Linux.
3. Create a configuration file (see [Configuration](#configuration)), then run:

```bash
chmod +x aegis-rs
./aegis-rs --config config.toml
```

### Option 2: Build from Source

```bash
# Prerequisites: Rust toolchain, pkg-config, OpenSSL and fontconfig development headers
sudo apt-get install pkg-config libssl-dev libfontconfig1-dev

git clone https://github.com/celestingm/Aegis-RS.git
cd Aegis-RS

cargo build --release
./target/release/aegis-rs --config config.toml
```

### Option 3: Docker

See [Deployment](#deployment).

---

## Configuration

A valid configuration file is required. Aegis-RS refuses to start if the file is missing, unreadable or invalid. The default path is `config.toml` in the current directory; use `--config` to choose another one.

```bash
cp config.example.toml config.toml

# Generate a token and paste it as secret_token
openssl rand -hex 32
```

```toml
# config.toml
api_port = 3000
secret_token = "<output of openssl rand -hex 32>"
disk_threshold = 90
docker_services = ["grafana", "prometheus", "backend", "frontend"]

# Discord (status message is edited in place)
[[webhooks]]
url = "https://discord.com/api/webhooks/YOUR_ID/YOUR_TOKEN"
provider = "discord"

# Slack
# [[webhooks]]
# url = "https://hooks.slack.com/services/YOUR/SLACK/HOOK"
# provider = "slack"

# Microsoft Teams
# [[webhooks]]
# url = "https://your-teams-workflow-url"
# provider = "teams"
```

| Key              | Default | Description |
| :--------------- | :------ | :---------- |
| `api_port`       | `3000`  | Port of the HTTP API (listens on `0.0.0.0`). |
| `secret_token`   | none    | Required. Bearer token for `POST /webhook`. |
| `disk_threshold` | `90`    | Disk usage in percent; `clean_logs` runs when usage is above it. |
| `docker_services`| absent  | Names of the containers to supervise. If absent, containers with the label `aegis.monitor=true` are discovered on every cycle. |
| `webhooks`       | none    | List of `url` and `provider` entries. |

Validation rules, enforced at startup:

- `secret_token` is required, at least 16 characters, without whitespace or control characters. The placeholders `change-me` and `change-me-to-a-secure-token` are rejected.
- `disk_threshold` must be between 1 and 100.
- Webhook URLs must use `https://`.
- `provider` must be `discord`, `slack` or `teams`; any other value is an error.

---

## CLI: Webhook Management

```bash
# Add a webhook (written to the config file)
./aegis-rs --config config.toml webhook add --url "https://discord.com/api/webhooks/..." --provider discord

# List configured webhooks (URLs are masked: only scheme and host are shown)
./aegis-rs --config config.toml webhook list
```

`webhook add` validates the provider and the URL (https only) and rewrites the config file; comments in the file are not preserved.

---

## Behavior

- **Check cycle** — Every 10 seconds the orchestrator reads system metrics and checks each supervised service.
- **Service state** — Only the container's running state is checked (`docker inspect`). A container that is running is healthy; one that is stopped or does not exist is critical. If the check itself fails (for example the Docker daemon is unreachable), the service is reported as unknown: an alert is sent once, no restart is attempted, and `/metrics` flags it with `aegis_service_check_failed`.
- **Restart, cooldown and backoff** — A critical service is restarted with `docker restart`. After a successful restart, further restarts of that service are suppressed for 5 minutes. After a failed restart, the delay before the next attempt doubles on each consecutive failure: 30 s, 60 s, 120 s, and so on, capped at 15 minutes. The backoff is cleared after the service has been healthy for 3 consecutive cycles.
- **Disk cleanup** — When disk usage is above `disk_threshold`, an alert is sent and `journalctl --vacuum-time=7d` is run, at most once every 5 minutes.
- **Service discovery** — If `docker_services` is absent, running containers labelled `aegis.monitor=true` are supervised (`docker run --label aegis.monitor=true ...`). If discovery fails, the last known list is reused and a warning alert is sent once.
- **Reports** — Discord: a status report every 60 seconds, edited in place (a new message is sent if the previous one cannot be edited). Slack and Teams: one report at startup, then one per hour. The chart is attached for Discord only. The chart history holds 60 samples taken once per minute.
- **Shutdown** — On SIGTERM or SIGINT (Ctrl+C), the API server and the orchestrator stop gracefully. An in-flight remediation may be allowed to finish; the process exits after at most 45 seconds.

---

## API Reference

| Endpoint   | Method | Description                                   | Auth |
| :--------- | :----- | :-------------------------------------------- | :--: |
| `/metrics` | `GET`  | Prometheus text exposition format (0.0.4).    | No   |
| `/graph`   | `GET`  | HTML page with an SVG chart, refreshed every 5 seconds. | No   |
| `/webhook` | `POST` | Trigger a remediation action.                 | Yes  |

The API listens on `0.0.0.0:<api_port>`. `/metrics` and `/graph` are unauthenticated; restrict network access to them if the host is exposed.

### GET /metrics

All metrics are gauges with the prefix `aegis_`:

| Metric                       | Description |
| :--------------------------- | :---------- |
| `aegis_disk_usage_percent`   | Disk usage in percent. |
| `aegis_cpu_usage_percent`    | CPU usage in percent. |
| `aegis_ram_usage_percent`    | RAM usage in percent. |
| `aegis_ram_total_bytes`      | Total RAM in bytes. |
| `aegis_ram_used_bytes`       | Used RAM in bytes. |
| `aegis_service_up{name}`     | 1 if the service is healthy, 0 otherwise (down or unknown). |
| `aegis_service_check_failed{name}` | 1 if the last health check of the service failed (status unknown), 0 otherwise. |

### GET /graph

Returns an HTML page embedding an SVG chart of recent metrics. The page reloads itself every 5 seconds.

### POST /webhook

Requires the header `Authorization: Bearer <secret_token>`. The body is JSON:

```bash
# Restart a supervised container
curl -X POST http://localhost:3000/webhook \
  -H "Authorization: Bearer $SECRET_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"action": "restart", "target": "backend"}'

# Clean the journal
curl -X POST http://localhost:3000/webhook \
  -H "Authorization: Bearer $SECRET_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"action": "clean_logs"}'
```

| Action       | Fields            | Notes |
| :----------- | :---------------- | :---- |
| `restart`    | `target` (required) | `target` must be a supervised service. If `docker_services` is set, it must be listed there. Otherwise, it must be a container found by label discovery (`aegis.monitor=true`). Before the first successful discovery, every restart is refused. |
| `clean_logs` | none              | Runs `journalctl --vacuum-time=7d`. |

| Status | Meaning |
| :----- | :------ |
| `202`  | Action accepted and started in the background (`{"status":"action_triggered"}`). The outcome is logged, not returned. |
| `400`  | Invalid JSON, unknown action, or missing/invalid `target` (`invalid_payload`, `unknown_action`, `missing_target`, `invalid_target`). |
| `401`  | Missing or incorrect bearer token. |
| `403`  | `target` is not a supervised service (`target_not_allowed`). |

---

## Deployment

The configuration file is required in every deployment mode. Prepare it first (see [Configuration](#configuration)).

### Docker

The repository provides a `Dockerfile`; no image is published, so build it locally. The image contains the binary, the `docker` CLI, `journalctl`, fontconfig and CA certificates. The configuration is not baked into the image.

```bash
docker build -t aegis-rs .

docker run -d --name aegis-rs \
  -p 3000:3000 \
  -v "$PWD/config.toml:/etc/aegis/config.toml:ro" \
  -v /var/run/docker.sock:/var/run/docker.sock \
  aegis-rs
```

Notes:

- The container starts with `--config /etc/aegis/config.toml` by default.
- Mounting the Docker socket gives the container control over the host's Docker daemon. Treat it as privileged.
- `clean_logs` runs `journalctl` inside the container, which only affects the host journal if `/var/log/journal` and `/run/log/journal` are mounted. Without them the action has no effect on the host.
- If you change `api_port`, adjust the published port accordingly.

Subcommands use the same image; pass the arguments after the image name, and keep the config mount writable for `webhook add`:

```bash
docker run --rm \
  -v "$PWD/config.toml:/etc/aegis/config.toml:ro" \
  aegis-rs --config /etc/aegis/config.toml webhook list
```

### systemd

No unit file is shipped with the repository. The following is an example to adapt. It assumes the binary is installed at `/usr/local/bin/aegis-rs` and the config at `/etc/aegis/config.toml`.

```bash
sudo useradd --system --no-create-home --shell /usr/sbin/nologin --groups docker aegis
sudo install -d -m 0750 -o root -g aegis /etc/aegis
sudo install -m 0640 -o root -g aegis config.toml /etc/aegis/config.toml
sudo install -m 0755 target/release/aegis-rs /usr/local/bin/aegis-rs
```

```ini
# /etc/systemd/system/aegis-rs.service
[Unit]
Description=Aegis-RS monitoring and self-healing agent
After=network-online.target docker.service
Wants=network-online.target
Requires=docker.service

[Service]
Type=simple
User=aegis
Group=aegis
SupplementaryGroups=docker
ExecStart=/usr/local/bin/aegis-rs --config /etc/aegis/config.toml
Restart=on-failure
RestartSec=5
# The application allows up to 45 s to stop; keep this value above it.
TimeoutStopSec=60

# Basic hardening
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
# Only needed if you use `webhook add` against this file as the service user.
# ReadWritePaths=/etc/aegis

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now aegis-rs
journalctl -u aegis-rs -f
```

Membership of the `docker` group is equivalent to root access on the host. The `clean_logs` remediation (`journalctl --vacuum-time=7d`) normally requires privileges to modify the system journal that an unprivileged user does not have, so it may fail under this unit; adjust the user or permissions if you rely on it.

---

## Development

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The code base includes unit tests for configuration validation, metrics rendering, the orchestrator and the notification adapter.

---

## Architecture

Aegis-RS follows a hexagonal (ports and adapters) layout.

```mermaid
graph TD
    User((User / Browser)) --> Presentation
    subgraph "Aegis-RS Core"
        Presentation["Presentation\n(Axum HTTP API)"] --> Application
        Application["Application\n(Orchestrator)"] --> Domain
        Infrastructure["Infrastructure\n(Docker CLI, Sysinfo, Notifiers)"] -.->|Implements Ports| Domain
        Application -->|Uses| Infrastructure
    end
    Domain["Domain\n(Entities & Ports)"]
```

- **Domain** — Entities (`SystemMetrics`, `Alert`, `HealthStatus`, `Config`) and port trait definitions. It performs no I/O and does not depend on the other layers; it uses only the standard library and serde.
- **Application** — The `Orchestrator` loop driving health checks, remediation, graph generation and notification dispatch.
- **Infrastructure** — Adapters: `SystemMonitor` (sysinfo), `DockerMonitor` and `SystemRemediator` (docker CLI, journalctl), `WebhookNotifier` (reqwest), `FileConfigLoader`.
- **Presentation** — Axum HTTP server exposing the metrics, graph and webhook endpoints.

---

## License

[MIT](LICENSE)
