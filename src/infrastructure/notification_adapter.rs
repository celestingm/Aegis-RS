use crate::domain::entities::{Alert, Provider};
use crate::domain::ports::NotificationPort;
use async_trait::async_trait;
use reqwest::Client;
use std::time::Duration;
use tracing::{error, info};

/// Discord rejects webhook messages whose `content` exceeds 2000 characters.
const DISCORD_CONTENT_LIMIT: usize = 2000;

/// Whether a failed Discord message edit should be followed by a new message.
/// Only 404 (message deleted) qualifies; 429/5xx/others must not duplicate the report.
fn should_recreate(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::NOT_FOUND
}

/// Truncates to at most `max` characters (not bytes), ending with an ellipsis when cut.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn teams_adaptive_card(message: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "message",
        "attachments": [
            {
                "contentType": "application/vnd.microsoft.card.adaptive",
                "contentUrl": null,
                "content": {
                    "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
                    "type": "AdaptiveCard",
                    "version": "1.4",
                    "body": [
                        {
                            "type": "TextBlock",
                            "text": message,
                            "wrap": true
                        }
                    ]
                }
            }
        ]
    })
}

/// Overall request timeout so an unresponsive webhook cannot block supervision.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub struct WebhookNotifier {
    client: Client,
}

impl WebhookNotifier {
    pub fn new() -> anyhow::Result<Self> {
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .build()?;
        Ok(Self { client })
    }
}

#[async_trait]
impl NotificationPort for WebhookNotifier {
    async fn send_alert(&self, config: &crate::domain::entities::WebhookConfig, alert: Alert) {
        let client = &self.client;
        let payload = match config.provider {
            Provider::Discord => {
                serde_json::json!({ "content": truncate_chars(&alert.text, DISCORD_CONTENT_LIMIT) })
            }
            Provider::Slack => serde_json::json!({ "text": alert.text }),
            Provider::Teams => teams_adaptive_card(&alert.text),
        };
        let result = client.post(&config.url).json(&payload).send().await;
        self.handle_provider_result(config.provider.clone(), result);
    }
    async fn send_status_report(
        &self,
        config: &crate::domain::entities::WebhookConfig,
        message: String,
        image_data: Option<Vec<u8>>,
        previous_message_id: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        let client = &self.client;

        match config.provider {
            crate::domain::entities::Provider::Discord => {
                self.send_discord_status(
                    client,
                    &config.url,
                    message,
                    image_data,
                    previous_message_id,
                )
                .await
            }
            crate::domain::entities::Provider::Slack => {
                let payload = serde_json::json!({ "text": message });
                let result = client.post(&config.url).json(&payload).send().await;
                self.handle_provider_result(config.provider.clone(), result);
                Ok(None)
            }
            crate::domain::entities::Provider::Teams => {
                // Teams Workflows often accept Adaptive Cards better than plain text
                let payload = teams_adaptive_card(&message);
                let result = client.post(&config.url).json(&payload).send().await;
                self.handle_provider_result(config.provider.clone(), result);
                Ok(None)
            }
        }
    }
}

impl WebhookNotifier {
    /// Builds the multipart form (JSON payload + PNG attachment) shared by create and edit.
    fn discord_image_form(
        message: &str,
        image_bytes: Vec<u8>,
    ) -> anyhow::Result<reqwest::multipart::Form> {
        let part = reqwest::multipart::Part::bytes(image_bytes)
            .file_name("status.png")
            .mime_str("image/png")?;
        let payload = serde_json::json!({
            "content": message,
            "embeds": [{
                "image": { "url": "attachment://status.png" },
                "color": 5763719
            }],
            "attachments": [{ "id": 0, "filename": "status.png" }]
        });
        Ok(reqwest::multipart::Form::new()
            .text("payload_json", payload.to_string())
            .part("files[0]", part))
    }

    /// Sends a request body (multipart if an image is present, JSON otherwise).
    async fn send_discord_request(
        client: &Client,
        method: reqwest::Method,
        url: reqwest::Url,
        message: &str,
        image_data: Option<&[u8]>,
    ) -> anyhow::Result<reqwest::Response> {
        let builder = client.request(method, url);
        let builder = match image_data {
            Some(bytes) => builder.multipart(Self::discord_image_form(message, bytes.to_vec())?),
            None => builder.json(&serde_json::json!({ "content": message })),
        };
        // `without_url` so the webhook secret never ends up in error messages.
        builder
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Discord request failed: {}", e.without_url()))
    }

    async fn send_discord_status(
        &self,
        client: &Client,
        webhook_url: &str,
        message: String,
        image_data: Option<Vec<u8>>,
        previous_message_id: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        let message = truncate_chars(&message, DISCORD_CONTENT_LIMIT);
        let base = reqwest::Url::parse(webhook_url)
            .map_err(|_| anyhow::anyhow!("Invalid Discord webhook URL"))?;

        if let Some(msg_id) = previous_message_id {
            // EDIT existing message (query string such as thread_id is preserved).
            let mut edit_url = base.clone();
            edit_url
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("Invalid Discord webhook URL"))?
                .pop_if_empty()
                .push("messages")
                .push(msg_id);

            let res = Self::send_discord_request(
                client,
                reqwest::Method::PATCH,
                edit_url,
                &message,
                image_data.as_deref(),
            )
            .await?;
            if res.status().is_success() {
                return Ok(Some(msg_id.to_string()));
            }
            let status = res.status();
            if !should_recreate(status) {
                // 429 / 5xx / other: transient or unknown; keep the existing message id
                // (the caller must not drop it) and do not create a duplicate message.
                anyhow::bail!("Discord message edit failed with status {}", status);
            }
            // 404: the message was deleted; fall back to a new message.
            error!(
                "Discord message not found (status {}); sending a new message",
                status
            );
        }

        // CREATE new message
        let mut create_url = base;
        create_url.query_pairs_mut().append_pair("wait", "true");
        let res = Self::send_discord_request(
            client,
            reqwest::Method::POST,
            create_url,
            &message,
            image_data.as_deref(),
        )
        .await?;
        let status = res.status();
        if !status.is_success() {
            anyhow::bail!("Discord webhook returned status {}", status);
        }
        let json = res
            .json::<serde_json::Value>()
            .await
            .map_err(|e| anyhow::anyhow!("Invalid Discord response: {}", e.without_url()))?;
        let id = json
            .get("id")
            .and_then(|id| id.as_str())
            .ok_or_else(|| anyhow::anyhow!("Discord response missing message id"))?;
        info!("Notification sent successfully, ID: {}", id);
        Ok(Some(id.to_string()))
    }

    fn handle_provider_result(
        &self,
        provider: crate::domain::entities::Provider,
        result: Result<reqwest::Response, reqwest::Error>,
    ) {
        match result {
            Ok(res) => {
                if res.status().is_success() {
                    info!("Notification sent to {:?} successfully.", provider);
                } else {
                    error!("Failed to send to {:?}: Status {}", provider, res.status());
                }
            }
            Err(e) => error!("Failed to send to {:?}: {}", provider, e.without_url()),
        }
    }
}

#[cfg(test)]
mod should_recreate_tests {
    use super::should_recreate;
    use reqwest::StatusCode;

    #[test]
    fn only_404_recreates() {
        assert!(should_recreate(StatusCode::NOT_FOUND));
        for s in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::FORBIDDEN,
            StatusCode::UNAUTHORIZED,
            StatusCode::BAD_REQUEST,
        ] {
            assert!(!should_recreate(s), "{s}");
        }
    }
}
