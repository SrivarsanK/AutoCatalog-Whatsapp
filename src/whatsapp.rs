use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;

use crate::catalog::MAX_WHATSAPP_LIST_ITEMS;
use crate::config::SecretString;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    MetaCloud,
    DryRun,
}

impl TransportKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MetaCloud => "meta_cloud",
            Self::DryRun => "dry_run",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ReplyMode {
    NativeMeta { catalog_id: String },
    TextCard,
}

impl ReplyMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NativeMeta { .. } => "native_meta",
            Self::TextCard => "text_card_fallback",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutboundReply {
    Text {
        to: String,
        body: String,
    },
    SingleProduct {
        to: String,
        catalog_id: String,
        sku: String,
        body_text: String,
    },
    ProductList {
        to: String,
        catalog_id: String,
        header_text: String,
        body_text: String,
        section_title: String,
        skus: Vec<String>,
    },
    ImageCard {
        to: String,
        image_url: String,
        caption: String,
    },
}

impl OutboundReply {
    pub fn recipient(&self) -> &str {
        match self {
            Self::Text { to, .. }
            | Self::SingleProduct { to, .. }
            | Self::ProductList { to, .. }
            | Self::ImageCard { to, .. } => to.as_str(),
        }
    }

    /// Convert into the exact Meta WhatsApp Cloud API `/messages` JSON wire format.
    pub fn to_meta_json(&self) -> Value {
        match self {
            Self::Text { to, body } => json!({
                "messaging_product": "whatsapp",
                "recipient_type": "individual",
                "to": to,
                "type": "text",
                "text": {
                    "preview_url": false,
                    "body": body
                }
            }),
            Self::SingleProduct {
                to,
                catalog_id,
                sku,
                body_text,
            } => json!({
                "messaging_product": "whatsapp",
                "recipient_type": "individual",
                "to": to,
                "type": "interactive",
                "interactive": {
                    "type": "product",
                    "body": { "text": body_text },
                    "action": {
                        "catalog_id": catalog_id,
                        "product_retailer_id": sku
                    }
                }
            }),
            Self::ProductList {
                to,
                catalog_id,
                header_text,
                body_text,
                section_title,
                skus,
            } => {
                let items: Vec<Value> = skus
                    .iter()
                    .take(MAX_WHATSAPP_LIST_ITEMS)
                    .map(|sku| json!({ "product_retailer_id": sku }))
                    .collect();
                json!({
                    "messaging_product": "whatsapp",
                    "recipient_type": "individual",
                    "to": to,
                    "type": "interactive",
                    "interactive": {
                        "type": "product_list",
                        "header": { "type": "text", "text": header_text },
                        "body": { "text": body_text },
                        "action": {
                            "catalog_id": catalog_id,
                            "sections": [
                                {
                                    "title": section_title,
                                    "product_items": items
                                }
                            ]
                        }
                    }
                })
            }
            Self::ImageCard {
                to,
                image_url,
                caption,
            } => json!({
                "messaging_product": "whatsapp",
                "recipient_type": "individual",
                "to": to,
                "type": "image",
                "image": {
                    "link": image_url,
                    "caption": caption
                }
            }),
        }
    }
}

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("WhatsApp transport is not configured (missing WA_TOKEN or PHONE_ID)")]
    NotConfigured,
    #[error("WhatsApp HTTP request failed: {0}")]
    Network(String),
    #[error("Meta Graph API returned HTTP {status}: {body}")]
    ApiStatus { status: u16, body: String },
}

impl TransportError {
    /// True when the error reflects a transient outage (network, 429, or 5xx) eligible for
    /// bounded durable retry rather than a permanent 4xx recipient/configuration rejection.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Network(_) => true,
            Self::ApiStatus { status, .. } => *status == 429 || (500..=599).contains(status),
            Self::NotConfigured => false,
        }
    }
}

/// Async transport seam: production sends to Meta Cloud API, simulator & tests capture in memory.
pub trait WhatsAppTransport: Send + Sync {
    fn send<'a>(&'a self, reply: &'a OutboundReply) -> BoxFuture<'a, Result<(), TransportError>>;
}

pub struct MetaCloudTransport {
    client: reqwest::Client,
    endpoint_url: String,
    wa_token: SecretString,
    max_retries: usize,
    base_backoff: Duration,
}

impl MetaCloudTransport {
    pub fn new(
        client: reqwest::Client,
        api_base: &str,
        api_version: &str,
        phone_id: &str,
        wa_token: SecretString,
    ) -> Self {
        let base = api_base.trim_end_matches('/');
        let version = api_version.trim_matches('/');
        Self {
            client,
            endpoint_url: format!("{base}/{version}/{phone_id}/messages"),
            wa_token,
            max_retries: 3,
            base_backoff: Duration::from_millis(200),
        }
    }

    pub fn with_retry_policy(mut self, max_retries: usize, base_backoff: Duration) -> Self {
        self.max_retries = max_retries;
        self.base_backoff = base_backoff;
        self
    }
}

impl WhatsAppTransport for MetaCloudTransport {
    fn send<'a>(&'a self, reply: &'a OutboundReply) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(async move {
            let payload = reply.to_meta_json();
            let mut attempt = 0usize;

            loop {
                let res = self
                    .client
                    .post(&self.endpoint_url)
                    .bearer_auth(self.wa_token.expose())
                    .json(&payload)
                    .send()
                    .await;

                match res {
                    Ok(response) if response.status().is_success() => return Ok(()),
                    Ok(response) => {
                        let status = response.status().as_u16();
                        let body = response
                            .text()
                            .await
                            .unwrap_or_default()
                            .chars()
                            .take(240)
                            .collect::<String>();
                        let retryable = status == 429 || (500..=599).contains(&status);
                        if retryable && attempt < self.max_retries {
                            let delay = self.base_backoff.saturating_mul(1u32 << attempt);
                            tracing::warn!(
                                status,
                                attempt = attempt + 1,
                                delay_ms = delay.as_millis() as u64,
                                "Transient Meta API error, retrying"
                            );
                            tokio::time::sleep(delay).await;
                            attempt += 1;
                            continue;
                        }
                        return Err(TransportError::ApiStatus { status, body });
                    }
                    Err(err) => {
                        if attempt < self.max_retries {
                            let delay = self.base_backoff.saturating_mul(1u32 << attempt);
                            tracing::warn!(
                                error = %err,
                                attempt = attempt + 1,
                                delay_ms = delay.as_millis() as u64,
                                "Network error calling Meta API, retrying"
                            );
                            tokio::time::sleep(delay).await;
                            attempt += 1;
                            continue;
                        }
                        return Err(TransportError::Network(err.to_string()));
                    }
                }
            }
        })
    }
}

/// Logs replies cleanly when running in `SIMULATOR_ONLY` mode without Meta credentials.
pub struct DryRunTransport;

impl WhatsAppTransport for DryRunTransport {
    fn send<'a>(&'a self, reply: &'a OutboundReply) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(async move {
            tracing::info!(reply_kind = ?reply_kind_name(reply), "Dry-run transport captured outbound reply");
            Ok(())
        })
    }
}

fn reply_kind_name(reply: &OutboundReply) -> &'static str {
    match reply {
        OutboundReply::Text { .. } => "text",
        OutboundReply::SingleProduct { .. } => "single_product",
        OutboundReply::ProductList { .. } => "product_list",
        OutboundReply::ImageCard { .. } => "image_card",
    }
}

/// In-memory transport adapter powering both the interactive Web Simulator and tests.
#[derive(Clone, Default)]
pub struct MemoryTransport {
    replies: Arc<Mutex<Vec<OutboundReply>>>,
}

impl MemoryTransport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn take_replies(&self) -> Vec<OutboundReply> {
        let mut guard = self
            .replies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *guard)
    }

    pub fn snapshot(&self) -> Vec<OutboundReply> {
        self.replies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl WhatsAppTransport for MemoryTransport {
    fn send<'a>(&'a self, reply: &'a OutboundReply) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(async move {
            let mut guard = self
                .replies
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.push(reply.clone());
            Ok(())
        })
    }
}

/// Rate-limited admin alert sender (max 1 WhatsApp alert per minute per error type).
pub struct AdminNotifier {
    admin_phone: Option<String>,
    cooldown: Duration,
    last_sent: AsyncMutex<HashMap<String, Instant>>,
}

impl AdminNotifier {
    pub fn new(admin_phone: Option<String>) -> Self {
        Self::with_cooldown(admin_phone, Duration::from_secs(60))
    }

    pub fn with_cooldown(admin_phone: Option<String>, cooldown: Duration) -> Self {
        Self {
            admin_phone: admin_phone
                .map(|p| p.trim().to_owned())
                .filter(|p| !p.is_empty()),
            cooldown,
            last_sent: AsyncMutex::new(HashMap::new()),
        }
    }

    pub async fn notify(
        &self,
        error_type: &str,
        error_detail: &str,
        transport: &dyn WhatsAppTransport,
    ) {
        let Some(ref admin_phone) = self.admin_phone else {
            tracing::warn!(
                error_type,
                "ADMIN_PHONE not configured; skipping admin alert"
            );
            return;
        };

        {
            let mut map = self.last_sent.lock().await;
            if let Some(last) = map.get(error_type)
                && last.elapsed() < self.cooldown
            {
                tracing::debug!(
                    error_type,
                    "Skipping admin notification due to per-error-type rate limit"
                );
                return;
            }
            map.insert(error_type.to_owned(), Instant::now());
        }

        let safe_detail: String = error_detail.chars().take(240).collect();
        let reply = OutboundReply::Text {
            to: admin_phone.clone(),
            body: format!("🚨 System Error [{error_type}]: {safe_detail}"),
        };

        if let Err(err) = transport.send(&reply).await {
            tracing::error!(error_type, error = %err, "Failed to send admin notification");
        }
    }
}
