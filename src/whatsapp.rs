use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;

use crate::catalog::MAX_WHATSAPP_LIST_ITEMS;
use crate::config::SecretString;
use crate::settings::RuntimeSettings;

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

    /// Return the Meta Commerce `catalog_id` embedded in native interactive product replies.
    pub fn native_catalog_id(&self) -> Option<&str> {
        match self {
            Self::SingleProduct { catalog_id, .. } | Self::ProductList { catalog_id, .. } => {
                Some(catalog_id.as_str())
            }
            Self::Text { .. } | Self::ImageCard { .. } => None,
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
    #[error("live WhatsApp delivery is paused (switched to dry-run mode)")]
    LiveDeliveryPaused,
    #[error(
        "active WhatsApp phone_id `{active}` does not match accepted message owner `{expected}`"
    )]
    OwnerMismatch { expected: String, active: String },
    #[error("active Meta Commerce catalog_id changed after reply was built")]
    CatalogChanged { delivery_attempted: bool },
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
            Self::NotConfigured
            | Self::LiveDeliveryPaused
            | Self::OwnerMismatch { .. }
            | Self::CatalogChanged { .. } => false,
        }
    }

    /// True when live delivery was paused or the active business phone_id changed while a
    /// previously accepted message was queued, so the row must stay durably pending untouched.
    pub fn is_deferred_ownership(&self) -> bool {
        matches!(self, Self::LiveDeliveryPaused | Self::OwnerMismatch { .. })
    }
}

/// Async transport seam: production sends to Meta Cloud API, simulator & tests capture in memory.
pub trait WhatsAppTransport: Send + Sync {
    fn send<'a>(&'a self, reply: &'a OutboundReply) -> BoxFuture<'a, Result<(), TransportError>>;

    /// Verify synchronously whether live delivery is currently active for `owner_phone_id`.
    /// Returns `Err(TransportError::LiveDeliveryPaused | OwnerMismatch)` when the message should
    /// stay durably pending in SQLite rather than executing work or sending alerts under a
    /// different owner.
    fn check_owner_active(&self, _owner_phone_id: &str) -> Result<(), TransportError> {
        Ok(())
    }

    /// Deliver an outbound reply bound to the accepted webhook's owning `phone_id`.
    fn send_for_owner<'a>(
        &'a self,
        _owner_phone_id: &'a str,
        reply: &'a OutboundReply,
    ) -> BoxFuture<'a, Result<(), TransportError>> {
        self.send(reply)
    }

    /// Deliver an outbound reply bound to both `owner_phone_id` and an exact `RuntimeSettings`
    /// authority generation (used by admin alerts so an ABA owner rotation between recipient
    /// selection and HTTP POST is rejected before sending).
    fn send_for_owner_generation<'a>(
        &'a self,
        owner_phone_id: &'a str,
        _expected_generation: Option<u64>,
        reply: &'a OutboundReply,
    ) -> BoxFuture<'a, Result<(), TransportError>> {
        self.send_for_owner(owner_phone_id, reply)
    }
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

    /// Send `reply` with retries while re-checking `check_authority` immediately before EVERY
    /// `client.post(...)` attempt (attempt 0 and every retry after backoff). If live delivery is
    /// paused or credentials rotate before a POST begins, returns immediately without starting
    /// the new HTTP request.
    pub async fn send_with_authority_check<F>(
        &self,
        reply: &OutboundReply,
        check_authority: F,
    ) -> Result<(), TransportError>
    where
        F: Fn() -> Result<(), TransportError>,
    {
        let payload = reply.to_meta_json();
        let mut attempt = 0usize;
        let mut delivery_attempted = false;

        loop {
            if let Err(err) = check_authority() {
                return Err(match err {
                    TransportError::CatalogChanged { .. } => {
                        TransportError::CatalogChanged { delivery_attempted }
                    }
                    other => other,
                });
            }

            delivery_attempted = true;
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
    }
}

impl WhatsAppTransport for MetaCloudTransport {
    fn send<'a>(&'a self, reply: &'a OutboundReply) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(async move { self.send_with_authority_check(reply, || Ok(())).await })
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

struct CachedMetaClient {
    phone_id: String,
    api_version: String,
    token_fingerprint: String,
    transport: Arc<MetaCloudTransport>,
}

struct ResolvedLiveClient {
    transport: Arc<MetaCloudTransport>,
    phone_id: String,
    api_version: String,
    token_fingerprint: String,
}

fn token_fingerprint(token: &SecretString) -> String {
    format!(
        "{}:{}",
        token.expose().len(),
        hex::encode(Sha256::digest(token.expose().as_bytes()))
    )
}

/// Hot-switchable WhatsApp transport driven by `RuntimeSettings` so merchants can toggle
/// between Simulator Mode (`DryRunTransport`) and Live Meta WhatsApp Cloud API Mode without
/// restarting or redeploying the server.
pub struct DynamicWhatsAppTransport {
    client: reqwest::Client,
    meta_api_base: String,
    settings: Arc<RuntimeSettings>,
    cached: Mutex<Option<CachedMetaClient>>,
}

impl DynamicWhatsAppTransport {
    pub fn new(
        client: reqwest::Client,
        meta_api_base: impl Into<String>,
        settings: Arc<RuntimeSettings>,
    ) -> Self {
        Self {
            client,
            meta_api_base: meta_api_base.into().trim_end_matches('/').to_owned(),
            settings,
            cached: Mutex::new(None),
        }
    }

    fn verify_live_authority(
        &self,
        expected_owner_phone_id: Option<&str>,
        expected_generation: Option<u64>,
        expected_catalog_id: Option<&str>,
        resolved_phone_id: &str,
        resolved_api_version: &str,
        resolved_token_fp: &str,
    ) -> Result<(), TransportError> {
        let (run_mode, generation, snap) = self.settings.whatsapp_authority_snapshot_with_gen();
        if run_mode == crate::config::RunMode::SimulatorOnly
            || snap.effective_transport_kind() != TransportKind::MetaCloud
        {
            return Err(TransportError::LiveDeliveryPaused);
        }
        if let Some(expected_gen) = expected_generation
            && generation != expected_gen
        {
            return Err(TransportError::LiveDeliveryPaused);
        }
        let active_phone_id = snap.phone_id.ok_or(TransportError::LiveDeliveryPaused)?;
        if let Some(expected) = expected_owner_phone_id
            && (expected.is_empty() || expected != active_phone_id)
        {
            return Err(TransportError::OwnerMismatch {
                expected: expected.to_owned(),
                active: active_phone_id,
            });
        }
        if active_phone_id != resolved_phone_id {
            return Err(TransportError::OwnerMismatch {
                expected: resolved_phone_id.to_owned(),
                active: active_phone_id,
            });
        }
        let wa_token = snap.wa_token.ok_or(TransportError::LiveDeliveryPaused)?;
        if snap.meta_api_version != resolved_api_version
            || token_fingerprint(&wa_token) != resolved_token_fp
        {
            return Err(TransportError::LiveDeliveryPaused);
        }
        if let Some(reply_cat_id) = expected_catalog_id
            && snap.catalog_id.as_deref() != Some(reply_cat_id)
        {
            return Err(TransportError::CatalogChanged {
                delivery_attempted: false,
            });
        }
        Ok(())
    }

    fn resolve_live_transport(
        &self,
        expected_owner_phone_id: Option<&str>,
        expected_generation: Option<u64>,
    ) -> Result<ResolvedLiveClient, TransportError> {
        let (run_mode, generation, snap) = self.settings.whatsapp_authority_snapshot_with_gen();
        if run_mode == crate::config::RunMode::SimulatorOnly
            || snap.effective_transport_kind() != TransportKind::MetaCloud
        {
            return Err(TransportError::LiveDeliveryPaused);
        }
        if let Some(expected_gen) = expected_generation
            && generation != expected_gen
        {
            return Err(TransportError::LiveDeliveryPaused);
        }
        let phone_id = snap.phone_id.ok_or(TransportError::LiveDeliveryPaused)?;
        if let Some(expected) = expected_owner_phone_id
            && (expected.is_empty() || expected != phone_id)
        {
            return Err(TransportError::OwnerMismatch {
                expected: expected.to_owned(),
                active: phone_id,
            });
        }
        let wa_token = snap.wa_token.ok_or(TransportError::LiveDeliveryPaused)?;
        let api_version = snap.meta_api_version;
        let token_fp = token_fingerprint(&wa_token);

        let mut guard = self
            .cached
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = guard.as_ref()
            && entry.phone_id == phone_id
            && entry.api_version == api_version
            && entry.token_fingerprint == token_fp
        {
            return Ok(ResolvedLiveClient {
                transport: Arc::clone(&entry.transport),
                phone_id,
                api_version,
                token_fingerprint: token_fp,
            });
        }

        let transport = Arc::new(MetaCloudTransport::new(
            self.client.clone(),
            &self.meta_api_base,
            &api_version,
            &phone_id,
            wa_token,
        ));
        *guard = Some(CachedMetaClient {
            phone_id: phone_id.clone(),
            api_version: api_version.clone(),
            token_fingerprint: token_fp.clone(),
            transport: Arc::clone(&transport),
        });
        Ok(ResolvedLiveClient {
            transport,
            phone_id,
            api_version,
            token_fingerprint: token_fp,
        })
    }

    async fn send_checked(
        &self,
        expected_owner_phone_id: Option<&str>,
        expected_generation: Option<u64>,
        reply: &OutboundReply,
    ) -> Result<(), TransportError> {
        let expected_catalog_id = reply.native_catalog_id();
        let resolved = self.resolve_live_transport(expected_owner_phone_id, expected_generation)?;
        resolved
            .transport
            .send_with_authority_check(reply, || {
                self.verify_live_authority(
                    expected_owner_phone_id,
                    expected_generation,
                    expected_catalog_id,
                    &resolved.phone_id,
                    &resolved.api_version,
                    &resolved.token_fingerprint,
                )
            })
            .await
    }
}

impl WhatsAppTransport for DynamicWhatsAppTransport {
    fn send<'a>(&'a self, reply: &'a OutboundReply) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(async move { self.send_checked(None, None, reply).await })
    }

    fn check_owner_active(&self, owner_phone_id: &str) -> Result<(), TransportError> {
        let (run_mode, snap) = self.settings.whatsapp_authority_snapshot();
        if run_mode == crate::config::RunMode::SimulatorOnly
            || snap.effective_transport_kind() != TransportKind::MetaCloud
        {
            return Err(TransportError::LiveDeliveryPaused);
        }
        let active_phone_id = snap.phone_id.ok_or(TransportError::LiveDeliveryPaused)?;
        if owner_phone_id.is_empty() || owner_phone_id != active_phone_id {
            return Err(TransportError::OwnerMismatch {
                expected: owner_phone_id.to_owned(),
                active: active_phone_id,
            });
        }
        if snap.wa_token.is_none() {
            return Err(TransportError::LiveDeliveryPaused);
        }
        Ok(())
    }

    fn send_for_owner<'a>(
        &'a self,
        owner_phone_id: &'a str,
        reply: &'a OutboundReply,
    ) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(async move { self.send_checked(Some(owner_phone_id), None, reply).await })
    }

    fn send_for_owner_generation<'a>(
        &'a self,
        owner_phone_id: &'a str,
        expected_generation: Option<u64>,
        reply: &'a OutboundReply,
    ) -> BoxFuture<'a, Result<(), TransportError>> {
        Box::pin(async move {
            self.send_checked(Some(owner_phone_id), expected_generation, reply)
                .await
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MetaPhoneProfile {
    pub display_phone_number: Option<String>,
    pub verified_name: Option<String>,
    pub quality_rating: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MetaTestSendReport {
    pub ok: bool,
    pub verified_connection: bool,
    pub api_accepted: bool,
    pub message_sent: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub credentials_changed: bool,
    pub api_version: String,
    pub phone_id: String,
    pub verify_http_status: u16,
    pub send_http_status: Option<u16>,
    pub phone_profile: Option<MetaPhoneProfile>,
    pub message_id: Option<String>,
    pub meta_error: Option<Value>,
    pub summary: String,
}

/// Verify Meta Graph API credentials (`GET /{version}/{phone_id}`) and optionally send a real
/// test WhatsApp message (`POST /{version}/{phone_id}/messages`), returning exact sanitized Meta
/// delivery status without ever echoing the access token.
pub async fn verify_and_test_send_whatsapp(
    client: &reqwest::Client,
    meta_api_base: &str,
    api_version: &str,
    phone_id: &str,
    wa_token: &SecretString,
    recipient: Option<&str>,
    message_body: &str,
) -> MetaTestSendReport {
    verify_and_test_send_whatsapp_checked(
        client,
        meta_api_base,
        api_version,
        phone_id,
        wa_token,
        recipient,
        message_body,
        || Ok(()),
    )
    .await
}

/// Same as `verify_and_test_send_whatsapp`, invoking `before_send` immediately BEFORE the Step 2
/// `POST /{version}/{phone_id}/messages` request so rotating or clearing Studio credentials during
/// Step 1 verification cleanly aborts the send without starting a POST with superseded credentials.
#[allow(clippy::too_many_arguments)]
pub async fn verify_and_test_send_whatsapp_checked<F>(
    client: &reqwest::Client,
    meta_api_base: &str,
    api_version: &str,
    phone_id: &str,
    wa_token: &SecretString,
    recipient: Option<&str>,
    message_body: &str,
    before_send: F,
) -> MetaTestSendReport
where
    F: FnOnce() -> Result<(), String>,
{
    let base = meta_api_base.trim_end_matches('/');
    let version = api_version.trim_matches('/');

    // Step 1: Verify Phone Number ID & Access Token via Graph API.
    let verify_url = format!(
        "{base}/{version}/{phone_id}?fields=display_phone_number,verified_name,quality_rating"
    );
    let verify_res = client
        .get(&verify_url)
        .bearer_auth(wa_token.expose())
        .send()
        .await;

    let (verify_status, phone_profile, verify_err) = match verify_res {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let raw = read_bounded_meta_body(resp, 64 * 1024).await;
            if (200..300).contains(&status) {
                let parsed: Value = serde_json::from_str(&raw).unwrap_or_default();
                let profile = MetaPhoneProfile {
                    display_phone_number: parsed
                        .get("display_phone_number")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    verified_name: parsed
                        .get("verified_name")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    quality_rating: parsed
                        .get("quality_rating")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                };
                (status, Some(profile), None)
            } else {
                (status, None, Some(parse_meta_error_body(&raw)))
            }
        }
        Err(err) => {
            let msg = err.without_url().to_string();
            return MetaTestSendReport {
                ok: false,
                verified_connection: false,
                api_accepted: false,
                message_sent: false,
                credentials_changed: false,
                api_version: version.to_owned(),
                phone_id: phone_id.to_owned(),
                verify_http_status: 0,
                send_http_status: None,
                phone_profile: None,
                message_id: None,
                meta_error: Some(json!({ "message": msg })),
                summary: format!("Network error reaching Meta Graph API: {msg}"),
            };
        }
    };

    let verified_connection = verify_err.is_none();

    let Some(to) = recipient.filter(|r| !r.trim().is_empty()) else {
        let summary = if verified_connection {
            match &phone_profile {
                Some(p) if p.verified_name.is_some() || p.display_phone_number.is_some() => {
                    format!(
                        "Connected to {} ({})",
                        p.verified_name.as_deref().unwrap_or("Meta WhatsApp"),
                        p.display_phone_number.as_deref().unwrap_or(phone_id)
                    )
                }
                _ => format!("Meta Graph API {version} credentials verified"),
            }
        } else {
            format!("Meta Graph API verification failed (HTTP {verify_status})")
        };
        return MetaTestSendReport {
            ok: verified_connection,
            verified_connection,
            api_accepted: false,
            message_sent: false,
            credentials_changed: false,
            api_version: version.to_owned(),
            phone_id: phone_id.to_owned(),
            verify_http_status: verify_status,
            send_http_status: None,
            phone_profile,
            message_id: None,
            meta_error: verify_err,
            summary,
        };
    };

    // If credential verification failed, stop cleanly and surface Meta's exact error.
    if !verified_connection {
        return MetaTestSendReport {
            ok: false,
            verified_connection: false,
            api_accepted: false,
            message_sent: false,
            credentials_changed: false,
            api_version: version.to_owned(),
            phone_id: phone_id.to_owned(),
            verify_http_status: verify_status,
            send_http_status: None,
            phone_profile: None,
            message_id: None,
            meta_error: verify_err,
            summary: format!(
                "Meta Graph API credential verification failed (HTTP {verify_status}); test message was not sent"
            ),
        };
    }

    if let Err(reason) = before_send() {
        return MetaTestSendReport {
            ok: false,
            verified_connection: true,
            api_accepted: false,
            message_sent: false,
            credentials_changed: true,
            api_version: version.to_owned(),
            phone_id: phone_id.to_owned(),
            verify_http_status: verify_status,
            send_http_status: None,
            phone_profile,
            message_id: None,
            meta_error: Some(json!({ "message": reason })),
            summary: reason,
        };
    }

    // Step 2: Send real WhatsApp text message via Graph API.
    let send_url = format!("{base}/{version}/{phone_id}/messages");
    let reply = OutboundReply::Text {
        to: to.to_owned(),
        body: message_body.to_owned(),
    };
    let send_res = client
        .post(&send_url)
        .bearer_auth(wa_token.expose())
        .json(&reply.to_meta_json())
        .send()
        .await;

    match send_res {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let raw = read_bounded_meta_body(resp, 64 * 1024).await;
            if (200..300).contains(&status) {
                let parsed: Value = serde_json::from_str(&raw).unwrap_or_default();
                let message_id = parsed
                    .get("messages")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|m| m.get("id"))
                    .and_then(Value::as_str)
                    .filter(|id| !id.trim().is_empty())
                    .map(ToOwned::to_owned);
                let has_msg_id = message_id.is_some();
                let summary = match &message_id {
                    Some(id) => format!(
                        "Meta Cloud API accepted test message (id: {id}); delivery to recipient occurs asynchronously."
                    ),
                    None => format!(
                        "Meta Cloud API returned HTTP {status} without a message ID; verify recipient number and account status."
                    ),
                };
                MetaTestSendReport {
                    ok: has_msg_id,
                    verified_connection: true,
                    api_accepted: true,
                    message_sent: has_msg_id,
                    credentials_changed: false,
                    api_version: version.to_owned(),
                    phone_id: phone_id.to_owned(),
                    verify_http_status: verify_status,
                    send_http_status: Some(status),
                    phone_profile,
                    message_id,
                    meta_error: None,
                    summary,
                }
            } else {
                let err_val = parse_meta_error_body(&raw);
                MetaTestSendReport {
                    ok: false,
                    verified_connection: true,
                    api_accepted: false,
                    message_sent: false,
                    credentials_changed: false,
                    api_version: version.to_owned(),
                    phone_id: phone_id.to_owned(),
                    verify_http_status: verify_status,
                    send_http_status: Some(status),
                    phone_profile,
                    message_id: None,
                    meta_error: Some(err_val),
                    summary: format!(
                        "Credentials verified, but Meta rejected test message (HTTP {status})"
                    ),
                }
            }
        }
        Err(err) => {
            let msg = err.without_url().to_string();
            MetaTestSendReport {
                ok: false,
                verified_connection: true,
                api_accepted: false,
                message_sent: false,
                credentials_changed: false,
                api_version: version.to_owned(),
                phone_id: phone_id.to_owned(),
                verify_http_status: verify_status,
                send_http_status: None,
                phone_profile,
                message_id: None,
                meta_error: Some(json!({ "message": msg })),
                summary: format!("Credentials verified, but network error sending test: {msg}"),
            }
        }
    }
}

async fn read_bounded_meta_body(mut resp: reqwest::Response, max_bytes: usize) -> String {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        let remaining = max_bytes.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn parse_meta_error_body(raw: &str) -> Value {
    if let Ok(parsed) = serde_json::from_str::<Value>(raw)
        && let Some(err_obj) = parsed.get("error")
    {
        return json!({
            "message": err_obj.get("message").and_then(Value::as_str).unwrap_or("Meta API error"),
            "type": err_obj.get("type").and_then(Value::as_str),
            "code": err_obj.get("code"),
            "error_subcode": err_obj.get("error_subcode"),
            "fbtrace_id": err_obj.get("fbtrace_id").and_then(Value::as_str),
        });
    }
    json!({ "message": raw.trim().chars().take(240).collect::<String>() })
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

type AdminAlertCooldownKey = (Option<String>, String);

/// Rate-limited admin alert sender (max 1 WhatsApp alert per minute per owner + error type).
pub struct AdminNotifier {
    admin_phone: Option<String>,
    runtime_settings: Option<Arc<RuntimeSettings>>,
    cooldown: Duration,
    last_sent: AsyncMutex<HashMap<AdminAlertCooldownKey, Instant>>,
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
            runtime_settings: None,
            cooldown,
            last_sent: AsyncMutex::new(HashMap::new()),
        }
    }

    pub fn with_runtime_settings(mut self, settings: Arc<RuntimeSettings>) -> Self {
        self.runtime_settings = Some(settings);
        self
    }

    /// Atomically verify originating owner authority and resolve `admin_phone` plus the exact
    /// settings generation from a single `RuntimeSettings` read snapshot so a runtime rotation
    /// (including A -> B -> A) can never target an admin recipient from a different configuration.
    fn resolve_owner_admin_snapshot(
        &self,
        owner_phone_id: Option<&str>,
        transport: &dyn WhatsAppTransport,
    ) -> Option<(String, Option<u64>)> {
        if let Some(ref settings) = self.runtime_settings {
            let (run_mode, generation, snap) = settings.whatsapp_authority_snapshot_with_gen();
            if let Some(owner) = owner_phone_id {
                if run_mode == crate::config::RunMode::SimulatorOnly
                    || snap.effective_transport_kind() != TransportKind::MetaCloud
                    || snap.phone_id.as_deref() != Some(owner)
                    || snap.wa_token.is_none()
                {
                    return None;
                }
                if let Err(err) = transport.check_owner_active(owner)
                    && err.is_deferred_ownership()
                {
                    return None;
                }
            }
            let admin_phone = snap.admin_phone?;
            return Some((admin_phone, Some(generation)));
        }

        if let Some(owner) = owner_phone_id
            && let Err(err) = transport.check_owner_active(owner)
            && err.is_deferred_ownership()
        {
            return None;
        }
        self.admin_phone.clone().map(|p| (p, None))
    }

    pub async fn notify(
        &self,
        error_type: &str,
        error_detail: &str,
        transport: &dyn WhatsAppTransport,
    ) {
        self.notify_for_owner(None, error_type, error_detail, transport)
            .await;
    }

    /// Send a rate-limited admin alert strictly bound to `owner_phone_id` and its exact settings
    /// generation when provided, so stale prior-owner errors or ABA rotations never alert a
    /// different owner's administrator or consume another owner's alert cooldown.
    pub async fn notify_for_owner(
        &self,
        owner_phone_id: Option<&str>,
        error_type: &str,
        error_detail: &str,
        transport: &dyn WhatsAppTransport,
    ) {
        let cooldown_key = (owner_phone_id.map(ToOwned::to_owned), error_type.to_owned());
        let (admin_phone, expected_generation) = {
            let mut map = self.last_sent.lock().await;
            let Some((admin_phone, expected_gen)) =
                self.resolve_owner_admin_snapshot(owner_phone_id, transport)
            else {
                tracing::debug!(
                    error_type,
                    owner_phone_id = owner_phone_id.unwrap_or(""),
                    "Skipping admin alert because originating owner is inactive or ADMIN_PHONE is unset"
                );
                return;
            };
            if let Some(last) = map.get(&cooldown_key)
                && last.elapsed() < self.cooldown
            {
                tracing::debug!(
                    error_type,
                    "Skipping admin notification due to per-owner per-error-type rate limit"
                );
                return;
            }
            map.insert(cooldown_key, Instant::now());
            (admin_phone, expected_gen)
        };

        let safe_detail: String = error_detail.chars().take(240).collect();
        let reply = OutboundReply::Text {
            to: admin_phone,
            body: format!("🚨 System Error [{error_type}]: {safe_detail}"),
        };

        let send_res = match owner_phone_id {
            Some(owner) => {
                transport
                    .send_for_owner_generation(owner, expected_generation, &reply)
                    .await
            }
            None => transport.send(&reply).await,
        };
        if let Err(err) = send_res {
            if err.is_deferred_ownership() {
                tracing::debug!(
                    error_type,
                    error = %err,
                    "Suppressed admin alert after owner/mode transition"
                );
            } else {
                tracing::error!(error_type, error = %err, "Failed to send admin notification");
            }
        }
    }
}
