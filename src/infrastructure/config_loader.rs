use crate::domain::entities::Config;
use crate::domain::ports::ConfigPort;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Deserialize, Serialize, Clone)]
pub struct TomlWebhook {
    url: String,
    provider: String,
}

#[derive(Deserialize, Serialize)]
struct TomlConfig {
    #[serde(default = "default_api_port")]
    api_port: u16,
    // Optional at parse time so CLI commands work on files without a token;
    // startup (`load_config`) still requires it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secret_token: Option<String>,
    #[serde(default = "default_disk_threshold")]
    disk_threshold: u8,
    #[serde(default)]
    docker_services: Option<Vec<String>>,
    #[serde(default)]
    webhooks: Option<Vec<TomlWebhook>>,
}

fn default_api_port() -> u16 {
    3000
}

const MIN_TOKEN_LEN: usize = 16;
const FORBIDDEN_TOKENS: [&str; 2] = ["change-me", "change-me-to-a-secure-token"];

/// Checks a webhook URL (https only, no whitespace/control characters).
/// Error messages never contain the URL.
fn check_webhook_url(url: &str) -> Result<()> {
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        anyhow::bail!("webhook URL must not contain whitespace or control characters");
    }
    if !url.to_ascii_lowercase().starts_with("https://") {
        anyhow::bail!("webhook URL must use an https:// URL");
    }
    Ok(())
}

/// Validates a loaded configuration. Error messages never contain the token or webhook URLs.
pub fn validate(config: &Config) -> Result<()> {
    let token = config.secret_token.as_str();
    if token.trim().is_empty() {
        anyhow::bail!("Invalid config: secret_token is required and must not be empty");
    }
    if token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        anyhow::bail!(
            "Invalid config: secret_token must not contain whitespace or control characters"
        );
    }
    if FORBIDDEN_TOKENS
        .iter()
        .any(|t| token.eq_ignore_ascii_case(t))
    {
        anyhow::bail!(
            "Invalid config: secret_token is a default/placeholder value; set a unique secret token"
        );
    }
    if token.chars().count() < MIN_TOKEN_LEN {
        anyhow::bail!(
            "Invalid config: secret_token is too short (minimum {} characters)",
            MIN_TOKEN_LEN
        );
    }
    if !(1..=100).contains(&config.disk_threshold) {
        anyhow::bail!("Invalid config: disk_threshold must be between 1 and 100");
    }
    for (i, w) in config.webhooks.iter().enumerate() {
        check_webhook_url(&w.url)
            .map_err(|e| anyhow::anyhow!("Invalid config: webhook #{}: {}", i + 1, e))?;
    }
    Ok(())
}

fn default_disk_threshold() -> u8 {
    90
}

fn parse_provider(name: &str) -> Result<crate::domain::entities::Provider> {
    match name.to_lowercase().as_str() {
        "discord" => Ok(crate::domain::entities::Provider::Discord),
        "slack" => Ok(crate::domain::entities::Provider::Slack),
        "teams" => Ok(crate::domain::entities::Provider::Teams),
        _ => anyhow::bail!(
            "Unknown webhook provider '{}' (accepted values: discord, slack, teams)",
            name
        ),
    }
}

/// Writes `content` to a temporary file in the same directory, then renames it over `path`.
fn write_atomic(path: &str, content: &str) -> Result<()> {
    use std::path::Path;
    let target = Path::new(path);
    let dir = match target.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let name = target
        .file_name()
        .context("Invalid config path")?
        .to_string_lossy();
    let tmp = dir.join(format!(".{}.{}.tmp", name, std::process::id()));
    let result = (|| -> Result<()> {
        fs::write(&tmp, content).context("Failed to write temporary config file")?;
        if let Ok(meta) = fs::metadata(target) {
            let _ = fs::set_permissions(&tmp, meta.permissions());
        }
        fs::rename(&tmp, target).context("Failed to replace config file")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub struct FileConfigLoader;

impl ConfigPort for FileConfigLoader {
    fn load_config(&self, path: &str) -> Result<Config> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file at {}", path))?;

        let toml_config: TomlConfig =
            toml::from_str(&content).context("Failed to parse config file")?;

        let webhooks = toml_config
            .webhooks
            .unwrap_or_default()
            .into_iter()
            .map(|w| {
                let provider = parse_provider(&w.provider)?;
                Ok(crate::domain::entities::WebhookConfig {
                    url: w.url,
                    provider,
                })
            })
            .collect::<Result<Vec<_>>>()?;

        let config = Config {
            api_port: toml_config.api_port,
            secret_token: toml_config
                .secret_token
                .context("Invalid config: secret_token is required")?,
            disk_threshold: toml_config.disk_threshold,
            docker_services: toml_config.docker_services,
            webhooks,
        };
        validate(&config)?;
        Ok(config)
    }
}

impl FileConfigLoader {
    pub fn add_webhook(&self, path: &str, url: String, provider: String) -> Result<()> {
        parse_provider(&provider)?;
        check_webhook_url(&url)?;
        let mut toml_config: TomlConfig = match fs::read_to_string(path) {
            Ok(content) => toml::from_str(&content)
                .with_context(|| format!("Failed to parse config file at {}", path))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => TomlConfig {
                api_port: default_api_port(),
                // Not written: startup reports "secret_token is required" until it is set.
                secret_token: None,
                disk_threshold: default_disk_threshold(),
                docker_services: None,
                webhooks: None,
            },
            Err(e) => {
                return Err(e).with_context(|| format!("Failed to read config file at {}", path));
            }
        };

        let new_webhook = TomlWebhook { url, provider };

        match &mut toml_config.webhooks {
            Some(hooks) => hooks.push(new_webhook),
            None => toml_config.webhooks = Some(vec![new_webhook]),
        }

        let new_content = toml::to_string(&toml_config).context("Failed to serialize config")?;
        write_atomic(path, &new_content)
    }

    pub fn list_webhooks(&self, path: &str) -> Result<Vec<(String, String)>> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file at {}", path))?;
        let toml_config: TomlConfig =
            toml::from_str(&content).context("Failed to parse config file")?;

        Ok(toml_config
            .webhooks
            .unwrap_or_default()
            .into_iter()
            .map(|w| (w.url, w.provider))
            .collect())
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            api_port: default_api_port(),
            // Intentionally unusable: rejected by `validate`.
            secret_token: String::new(),
            disk_threshold: default_disk_threshold(),
            docker_services: None,
            webhooks: vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entities::{Provider, WebhookConfig};

    fn valid() -> Config {
        Config {
            api_port: 3000,
            secret_token: "a-very-strong-token-123".to_string(),
            disk_threshold: 90,
            docker_services: None,
            webhooks: vec![WebhookConfig {
                url: "https://example.com/hook".to_string(),
                provider: Provider::Discord,
            }],
        }
    }

    #[test]
    fn valid_config_is_accepted() {
        assert!(validate(&valid()).is_ok());
    }

    #[test]
    fn placeholder_token_is_rejected() {
        for t in ["change-me", "CHANGE-ME-TO-A-SECURE-TOKEN", ""] {
            let mut c = valid();
            c.secret_token = t.to_string();
            assert!(validate(&c).is_err(), "{t}");
        }
    }

    #[test]
    fn short_token_is_rejected() {
        let mut c = valid();
        c.secret_token = "short-token".to_string();
        assert!(validate(&c).is_err());
    }

    #[test]
    fn token_with_whitespace_is_rejected() {
        for t in [
            "abcd            ",
            "  a-very-strong-token-123",
            "a-very-strong-token-123\n",
            "a-very-strong token-123",
            "a-very-strong-token\t-123",
        ] {
            let mut c = valid();
            c.secret_token = t.to_string();
            assert!(validate(&c).is_err(), "{t:?}");
        }
    }

    #[test]
    fn non_https_webhook_is_rejected() {
        let mut c = valid();
        c.webhooks[0].url = "http://example.com/hook".to_string();
        assert!(validate(&c).is_err());
        assert!(check_webhook_url("ftp://x").is_err());
        assert!(check_webhook_url("https://ok.example").is_ok());
    }

    #[test]
    fn disk_threshold_bounds() {
        for (v, ok) in [(0u8, false), (1, true), (100, true), (101, false)] {
            let mut c = valid();
            c.disk_threshold = v;
            assert_eq!(validate(&c).is_ok(), ok, "{v}");
        }
    }

    #[test]
    fn cli_parsing_does_not_require_secret_token() {
        let cfg: TomlConfig =
            toml::from_str("[[webhooks]]\nurl = \"https://example.com/h\"\nprovider = \"slack\"\n")
                .unwrap();
        assert!(cfg.secret_token.is_none());
        assert_eq!(cfg.webhooks.unwrap().len(), 1);
    }

    #[test]
    fn add_webhook_flow_without_token() {
        let dir = std::env::temp_dir().join(format!("aegis-cfg-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let p = path.to_str().unwrap();
        let loader = FileConfigLoader;

        assert!(loader
            .add_webhook(p, "http://example.com".into(), "discord".into())
            .is_err());
        assert!(!path.exists());

        loader
            .add_webhook(p, "https://example.com/h".into(), "discord".into())
            .unwrap();
        let content = fs::read_to_string(&path).unwrap();
        assert!(!content.contains("secret_token"));
        assert_eq!(loader.list_webhooks(p).unwrap().len(), 1);
        let err = loader.load_config(p).unwrap_err().to_string();
        assert!(err.contains("secret_token is required"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }
}
