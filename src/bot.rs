use std::sync::Arc;

use crate::ai::AiAssistant;
use crate::catalog::{CatalogStore, Product, search_products};
use crate::i18n::Lang;
use crate::rate_limit::KeyedLimiter;
use crate::settings::RuntimeSettings;
use crate::storage::StateStore;
use crate::whatsapp::{AdminNotifier, OutboundReply, ReplyMode, TransportError, WhatsAppTransport};

const MAX_QUERY_CHARS: usize = 100;
const MAX_META_IMAGE_CAPTION_CHARS: usize = 1024;
const MAX_META_INTERACTIVE_BODY_CHARS: usize = 1024;
const MAX_META_TEXT_BODY_CHARS: usize = 4096;
const MAX_CARD_DESCRIPTION_CHARS: usize = 280;
const GREETINGS: &[&str] = &["hi", "hello", "hey", "start", "menu", "catalog"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchContext {
    /// Live WhatsApp webhook message: drops on per-sender burst overflow, may trigger admin alerts.
    Live,
    /// Startup-recovered pending message: paces per-sender rate limit instead of dropping work.
    Recovered,
    /// Interactive web simulator message: isolated from live admin alert state & recipients.
    Simulated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryDisposition {
    /// Reply (or localized fallback error message) was delivered, or sender was rate-limited.
    Delivered,
    /// Both reply and fallback failed due to a transient error eligible for bounded durable retry.
    RetryableFailure,
    /// Pre-send configuration conflict (e.g., repeated concurrent Meta `catalog_id` change before
    /// any Meta delivery was attempted): halt `(owner, sender)` for ordered FIFO replay without
    /// consuming the attempted-delivery retry budget or erasing the message payload.
    ConfigRetry,
    /// Permanent transport error (e.g. Meta 4xx) that should not be retried indefinitely.
    PermanentFailure,
    /// Live mode was paused or the active business `phone_id` changed while this accepted message
    /// was queued; preserve its durable `pending` row untouched for future owner recovery.
    DeferredForOwner,
}

#[derive(Debug, Clone)]
pub struct BotOutcome {
    pub language: Lang,
    pub reply_mode: ReplyMode,
    pub rate_limited: bool,
    pub matched_count: usize,
    pub catalog_count: usize,
    pub error: Option<String>,
    pub disposition: DeliveryDisposition,
    pub ai_used: bool,
    pub ai_model: Option<String>,
    pub ai_fallback_reason: Option<String>,
}

/// Core AutoCatalog message router shared identically across live Meta webhooks,
/// the built-in interactive web simulator, and integration tests.
pub struct BotEngine {
    catalog: Arc<CatalogStore>,
    storage: StateStore,
    admin: Arc<AdminNotifier>,
    sender_limiter: KeyedLimiter,
    default_reply_mode: ReplyMode,
    support_contact: Option<String>,
    runtime_settings: Option<Arc<RuntimeSettings>>,
    ai_assistant: Option<Arc<AiAssistant>>,
}

impl BotEngine {
    pub fn new(
        catalog: Arc<CatalogStore>,
        storage: StateStore,
        admin: Arc<AdminNotifier>,
        sender_limiter: KeyedLimiter,
        default_reply_mode: ReplyMode,
        support_contact: Option<String>,
    ) -> Self {
        Self {
            catalog,
            storage,
            admin,
            sender_limiter,
            default_reply_mode,
            support_contact: support_contact
                .map(|c| c.trim().to_owned())
                .filter(|c| !c.is_empty()),
            runtime_settings: None,
            ai_assistant: None,
        }
    }

    pub fn with_runtime_settings(mut self, settings: Arc<RuntimeSettings>) -> Self {
        self.runtime_settings = Some(settings);
        self
    }

    pub fn with_ai_assistant(mut self, ai: Arc<AiAssistant>) -> Self {
        self.ai_assistant = Some(ai);
        self
    }

    pub fn default_reply_mode(&self) -> ReplyMode {
        if let Some(ref settings) = self.runtime_settings {
            return settings.effective_reply_mode();
        }
        self.default_reply_mode.clone()
    }

    fn effective_support_contact(&self) -> Option<String> {
        if let Some(ref settings) = self.runtime_settings {
            return settings.whatsapp_snapshot().support_contact;
        }
        self.support_contact.clone()
    }

    pub fn recovery_send_interval(&self) -> std::time::Duration {
        self.sender_limiter.min_interval()
    }

    /// Consume one token from the shared per-sender limiter, waiting asynchronously if needed.
    /// Used by `DispatchContext::Recovered` outside the shared worker semaphore so recovery and
    /// live dispatch account against the exact same per-sender quota.
    pub async fn await_sender_quota(&self, sender: &str) {
        self.sender_limiter.await_key(sender).await;
    }

    pub async fn handle_message(
        &self,
        sender: &str,
        raw_text: &str,
        transport: &dyn WhatsAppTransport,
        mode_override: Option<ReplyMode>,
        catalog_override: Option<&[Product]>,
    ) -> BotOutcome {
        self.handle_message_with_context(
            sender,
            raw_text,
            transport,
            mode_override,
            catalog_override,
            DispatchContext::Live,
        )
        .await
    }

    pub async fn handle_message_with_context(
        &self,
        sender: &str,
        raw_text: &str,
        transport: &dyn WhatsAppTransport,
        mode_override: Option<ReplyMode>,
        catalog_override: Option<&[Product]>,
        context: DispatchContext,
    ) -> BotOutcome {
        self.handle_message_for_owner(
            None,
            sender,
            raw_text,
            transport,
            mode_override,
            catalog_override,
            context,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn handle_message_for_owner(
        &self,
        owner_phone_id: Option<&str>,
        sender: &str,
        raw_text: &str,
        transport: &dyn WhatsAppTransport,
        mode_override: Option<ReplyMode>,
        catalog_override: Option<&[Product]>,
        context: DispatchContext,
    ) -> BotOutcome {
        self.handle_message_for_owner_with_ai(
            owner_phone_id,
            sender,
            raw_text,
            transport,
            mode_override,
            catalog_override,
            context,
            true,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn handle_message_for_owner_with_ai(
        &self,
        owner_phone_id: Option<&str>,
        sender: &str,
        raw_text: &str,
        transport: &dyn WhatsAppTransport,
        mode_override: Option<ReplyMode>,
        catalog_override: Option<&[Product]>,
        context: DispatchContext,
        allow_ai: bool,
        external_ai_quota: Option<(&KeyedLimiter, &str)>,
    ) -> BotOutcome {
        let reply_mode = mode_override
            .clone()
            .unwrap_or_else(|| self.default_reply_mode());

        // Short-circuit stale prior-owner or paused live work before touching SQLite, catalog,
        // AI quota, or admin alerts so the pending row stays cleanly untouched for its owner.
        if matches!(context, DispatchContext::Live | DispatchContext::Recovered)
            && let Some(owner) = owner_phone_id
            && let Err(err) = transport.check_owner_active(owner)
            && err.is_deferred_ownership()
        {
            return BotOutcome {
                language: Lang::En,
                reply_mode,
                rate_limited: false,
                matched_count: 0,
                catalog_count: 0,
                error: Some(err.to_string()),
                disposition: DeliveryDisposition::DeferredForOwner,
                ai_used: false,
                ai_model: None,
                ai_fallback_reason: None,
            };
        }

        // Recovered messages already awaited per-sender quota before acquiring a shared permit,
        // so only Live/Simulated paths check quota here (avoiding double consumption).
        if context != DispatchContext::Recovered && !self.sender_limiter.check(sender) {
            tracing::warn!("Per-sender rate limit exceeded; dropping message to avoid reply loop");
            let lang = self
                .storage
                .get_user_language(sender)
                .await
                .unwrap_or_default();
            return BotOutcome {
                language: lang,
                reply_mode,
                rate_limited: true,
                matched_count: 0,
                catalog_count: 0,
                error: None,
                disposition: DeliveryDisposition::Delivered,
                ai_used: false,
                ai_model: None,
                ai_fallback_reason: None,
            };
        }

        // UTF-8 safe normalization and 100-character query clamp.
        let trimmed_query: String = raw_text.trim().chars().take(MAX_QUERY_CHARS).collect();
        let normalized: String = trimmed_query.to_lowercase();

        let current_lang = match self.storage.get_user_language(sender).await {
            Ok(l) => l,
            Err(err) => {
                tracing::error!(error = %err, "Failed to load user language preference");
                Lang::En
            }
        };

        // 1. Language switch command (english / hindi / हिंदी / tamil / தமிழ்)
        if let Some(new_lang) = Lang::from_switch_command(&normalized) {
            if let Err(err) = self.storage.set_user_language(sender, new_lang).await {
                let msg = err.to_string();
                tracing::error!(error = %msg, "Failed to persist user language preference");
                self.notify_admin_if_live(owner_phone_id, context, "StorageError", &msg, transport)
                    .await;
                let disposition = self
                    .send_localized_error(owner_phone_id, sender, current_lang, transport)
                    .await;
                return BotOutcome {
                    language: current_lang,
                    reply_mode,
                    rate_limited: false,
                    matched_count: 0,
                    catalog_count: catalog_override.map_or(0, <[Product]>::len),
                    error: Some(msg),
                    disposition,
                    ai_used: false,
                    ai_model: None,
                    ai_fallback_reason: None,
                };
            }

            let reply = OutboundReply::Text {
                to: sender.to_owned(),
                body: new_lang.lang_changed().to_owned(),
            };
            let (error, disposition) = self
                .send_or_fallback(owner_phone_id, sender, new_lang, &reply, transport, context)
                .await;
            return BotOutcome {
                language: new_lang,
                reply_mode,
                rate_limited: false,
                matched_count: 0,
                catalog_count: catalog_override.map_or(0, <[Product]>::len),
                error,
                disposition,
                ai_used: false,
                ai_model: None,
                ai_fallback_reason: None,
            };
        }

        let lang = current_lang;

        // 2. Greetings or empty text -> localized welcome message
        if normalized.is_empty() || GREETINGS.contains(&normalized.as_str()) {
            let reply = OutboundReply::Text {
                to: sender.to_owned(),
                body: lang.welcome().to_owned(),
            };
            let (error, disposition) = self
                .send_or_fallback(owner_phone_id, sender, lang, &reply, transport, context)
                .await;
            return BotOutcome {
                language: lang,
                reply_mode,
                rate_limited: false,
                matched_count: 0,
                catalog_count: catalog_override.map_or(0, <[Product]>::len),
                error,
                disposition,
                ai_used: false,
                ai_model: None,
                ai_fallback_reason: None,
            };
        }

        // 3. Load catalog (either inline simulator CSV override or cached CatalogStore)
        let products: Arc<Vec<Product>> = if let Some(custom) = catalog_override {
            Arc::new(custom.to_vec())
        } else {
            match self.catalog.fetch_catalog().await {
                Ok(outcome) => {
                    if let Some(fetch_err) = outcome.fetch_error {
                        self.notify_admin_if_live(
                            owner_phone_id,
                            context,
                            "SheetsFetchError",
                            &fetch_err,
                            transport,
                        )
                        .await;
                    }
                    outcome.products
                }
                Err(err) => {
                    let msg = err.to_string();
                    self.notify_admin_if_live(
                        owner_phone_id,
                        context,
                        "SheetsFetchError",
                        &msg,
                        transport,
                    )
                    .await;
                    self.notify_admin_if_live(
                        owner_phone_id,
                        context,
                        "HandlerError",
                        &msg,
                        transport,
                    )
                    .await;
                    let disposition = self
                        .send_localized_error(owner_phone_id, sender, lang, transport)
                        .await;
                    return BotOutcome {
                        language: lang,
                        reply_mode,
                        rate_limited: false,
                        matched_count: 0,
                        catalog_count: 0,
                        error: Some(msg),
                        disposition,
                        ai_used: false,
                        ai_model: None,
                        ai_fallback_reason: None,
                    };
                }
            }
        };

        let catalog_count = products.len();

        // Keep explicit `all` and exact SKU lookups instant and deterministic without LLM latency.
        let is_exact_sku = products
            .iter()
            .any(|p| !p.sku.is_empty() && p.sku.eq_ignore_ascii_case(&normalized));

        let mut ai_fallback_reason: Option<String> = None;

        if normalized != "all"
            && !is_exact_sku
            && let (Some(settings), Some(ai)) = (&self.runtime_settings, &self.ai_assistant)
        {
            let ai_cfg = settings.ai_snapshot();
            if ai_cfg.enabled
                && let Some(ref api_key) = ai_cfg.api_key
                && !api_key.is_empty()
            {
                if !allow_ai {
                    ai_fallback_reason = Some(
                        "Unlock Studio with ADMIN_DASHBOARD_TOKEN to invoke live Gemini AI in the simulator"
                            .to_owned(),
                    );
                } else if let Some((limiter, client_key)) = external_ai_quota
                    && !limiter.check(client_key)
                {
                    ai_fallback_reason = Some(
                        "External AI test rate limit exceeded; served deterministic catalog match"
                            .to_owned(),
                    );
                } else {
                    let shop_name = settings.whatsapp_snapshot().shop_name;
                    match ai
                        .recommend(
                            api_key,
                            &ai_cfg.model,
                            &ai_cfg.persona,
                            &shop_name,
                            &trimmed_query,
                            lang,
                            &products,
                            ai_cfg.max_recommendations,
                        )
                        .await
                    {
                        Ok(grounded) => {
                            if !grounded.products.is_empty() {
                                let (effective_mode, error, disposition) = self
                                    .send_catalog_bound_or_fallback(
                                        owner_phone_id,
                                        sender,
                                        lang,
                                        mode_override.as_ref(),
                                        |mode| {
                                            build_ai_grounded_reply(
                                                sender,
                                                &grounded.intro_message,
                                                &grounded.products,
                                                lang,
                                                mode,
                                            )
                                        },
                                        transport,
                                        context,
                                    )
                                    .await;
                                return BotOutcome {
                                    language: lang,
                                    reply_mode: effective_mode,
                                    rate_limited: false,
                                    matched_count: grounded.products.len(),
                                    catalog_count,
                                    error,
                                    disposition,
                                    ai_used: true,
                                    ai_model: Some(grounded.model),
                                    ai_fallback_reason: None,
                                };
                            }

                            // If AI returned 0 verified SKUs, check deterministic search as safety net
                            // before sending AI's zero-match guidance reply.
                            let det_results = search_products(&products, &normalized);
                            if det_results.is_empty() {
                                let reply = OutboundReply::Text {
                                    to: sender.to_owned(),
                                    body: truncate_chars(
                                        &grounded.intro_message,
                                        MAX_META_TEXT_BODY_CHARS,
                                    ),
                                };
                                let (error, disposition) = self
                                    .send_or_fallback(
                                        owner_phone_id,
                                        sender,
                                        lang,
                                        &reply,
                                        transport,
                                        context,
                                    )
                                    .await;
                                return BotOutcome {
                                    language: lang,
                                    reply_mode,
                                    rate_limited: false,
                                    matched_count: 0,
                                    catalog_count,
                                    error,
                                    disposition,
                                    ai_used: true,
                                    ai_model: Some(grounded.model),
                                    ai_fallback_reason: None,
                                };
                            }

                            ai_fallback_reason = Some(
                                "AI returned 0 verified SKUs; served deterministic match"
                                    .to_owned(),
                            );
                        }
                        Err(err) => {
                            let reason = err.to_string();
                            tracing::warn!(
                                error = %reason,
                                "Gemini AI recommendation failed; falling back to deterministic search"
                            );
                            ai_fallback_reason = Some(reason);
                        }
                    }
                }
            }
        }

        let results = search_products(&products, &normalized);
        let matched_count = results.len();

        let (effective_mode, error, disposition) = self
            .send_catalog_bound_or_fallback(
                owner_phone_id,
                sender,
                lang,
                mode_override.as_ref(),
                |mode| build_catalog_reply(sender, &normalized, &results, lang, mode),
                transport,
                context,
            )
            .await;

        BotOutcome {
            language: lang,
            reply_mode: effective_mode,
            rate_limited: false,
            matched_count,
            catalog_count,
            error,
            disposition,
            ai_used: false,
            ai_model: None,
            ai_fallback_reason,
        }
    }

    /// Build a product reply using the freshest `ReplyMode` (including current `catalog_id`),
    /// and if `DynamicWhatsAppTransport` reports `TransportError::CatalogChanged` because a
    /// merchant replaced or cleared `catalog_id` mid-flight, rebuild ONCE against the current
    /// `ReplyMode` before sending. If a second concurrent catalog switch invalidates the rebuilt
    /// reply too, return `DeliveryDisposition::RetryableFailure` directly (without sending a
    /// localized error fallback) so the dispatcher halts `(owner, sender)` under `PendingReplay`
    /// and retries strictly in FIFO order without stranding or reordering messages.
    #[allow(clippy::too_many_arguments)]
    async fn send_catalog_bound_or_fallback<F>(
        &self,
        owner_phone_id: Option<&str>,
        sender: &str,
        lang: Lang,
        mode_override: Option<&ReplyMode>,
        build_reply: F,
        transport: &dyn WhatsAppTransport,
        context: DispatchContext,
    ) -> (ReplyMode, Option<String>, DeliveryDisposition)
    where
        F: Fn(&ReplyMode) -> OutboundReply,
    {
        let mut active_mode = mode_override
            .cloned()
            .unwrap_or_else(|| self.default_reply_mode());
        let reply = build_reply(&active_mode);
        let first_res = match owner_phone_id {
            Some(pid) => transport.send_for_owner(pid, &reply).await,
            None => transport.send(&reply).await,
        };
        match first_res {
            Ok(()) => (active_mode, None, DeliveryDisposition::Delivered),
            Err(TransportError::CatalogChanged) if mode_override.is_none() => {
                active_mode = self.default_reply_mode();
                let rebuilt = build_reply(&active_mode);
                let second_res = match owner_phone_id {
                    Some(pid) => transport.send_for_owner(pid, &rebuilt).await,
                    None => transport.send(&rebuilt).await,
                };
                match second_res {
                    Ok(()) => (active_mode, None, DeliveryDisposition::Delivered),
                    Err(err @ TransportError::CatalogChanged) => (
                        active_mode,
                        Some(err.to_string()),
                        DeliveryDisposition::ConfigRetry,
                    ),
                    Err(second_err) => {
                        let (err, disp) = self
                            .handle_primary_send_error(
                                owner_phone_id,
                                sender,
                                lang,
                                second_err,
                                transport,
                                context,
                            )
                            .await;
                        (active_mode, err, disp)
                    }
                }
            }
            Err(err @ TransportError::CatalogChanged) => (
                active_mode,
                Some(err.to_string()),
                DeliveryDisposition::ConfigRetry,
            ),
            Err(primary_err) => {
                let (err, disp) = self
                    .handle_primary_send_error(
                        owner_phone_id,
                        sender,
                        lang,
                        primary_err,
                        transport,
                        context,
                    )
                    .await;
                (active_mode, err, disp)
            }
        }
    }

    async fn notify_admin_if_live(
        &self,
        owner_phone_id: Option<&str>,
        context: DispatchContext,
        error_type: &str,
        detail: &str,
        transport: &dyn WhatsAppTransport,
    ) {
        if matches!(context, DispatchContext::Live | DispatchContext::Recovered) {
            self.admin
                .notify_for_owner(owner_phone_id, error_type, detail, transport)
                .await;
        }
    }

    async fn send_or_fallback(
        &self,
        owner_phone_id: Option<&str>,
        sender: &str,
        lang: Lang,
        reply: &OutboundReply,
        transport: &dyn WhatsAppTransport,
        context: DispatchContext,
    ) -> (Option<String>, DeliveryDisposition) {
        let send_res = match owner_phone_id {
            Some(pid) => transport.send_for_owner(pid, reply).await,
            None => transport.send(reply).await,
        };
        if let Err(primary_err) = send_res {
            return self
                .handle_primary_send_error(
                    owner_phone_id,
                    sender,
                    lang,
                    primary_err,
                    transport,
                    context,
                )
                .await;
        }
        (None, DeliveryDisposition::Delivered)
    }

    async fn handle_primary_send_error(
        &self,
        owner_phone_id: Option<&str>,
        sender: &str,
        lang: Lang,
        primary_err: TransportError,
        transport: &dyn WhatsAppTransport,
        context: DispatchContext,
    ) -> (Option<String>, DeliveryDisposition) {
        if primary_err.is_deferred_ownership() {
            return (
                Some(primary_err.to_string()),
                DeliveryDisposition::DeferredForOwner,
            );
        }
        if matches!(primary_err, TransportError::CatalogChanged) {
            return (
                Some(primary_err.to_string()),
                DeliveryDisposition::ConfigRetry,
            );
        }
        let primary_retryable = primary_err.is_retryable();
        let msg = primary_err.to_string();
        tracing::error!(error = %msg, "Failed to send WhatsApp reply");
        self.notify_admin_if_live(owner_phone_id, context, "HandlerError", &msg, transport)
            .await;
        let fallback_disp = self
            .send_localized_error(owner_phone_id, sender, lang, transport)
            .await;
        let disposition = match fallback_disp {
            DeliveryDisposition::Delivered => DeliveryDisposition::Delivered,
            DeliveryDisposition::DeferredForOwner => DeliveryDisposition::DeferredForOwner,
            DeliveryDisposition::ConfigRetry => DeliveryDisposition::ConfigRetry,
            DeliveryDisposition::RetryableFailure => DeliveryDisposition::RetryableFailure,
            DeliveryDisposition::PermanentFailure => {
                if primary_retryable {
                    DeliveryDisposition::RetryableFailure
                } else {
                    DeliveryDisposition::PermanentFailure
                }
            }
        };
        (Some(msg), disposition)
    }

    async fn send_localized_error(
        &self,
        owner_phone_id: Option<&str>,
        sender: &str,
        lang: Lang,
        transport: &dyn WhatsAppTransport,
    ) -> DeliveryDisposition {
        let support = self.effective_support_contact();
        let fallback = OutboundReply::Text {
            to: sender.to_owned(),
            body: truncate_chars(
                &lang.temporary_error(support.as_deref()),
                MAX_META_TEXT_BODY_CHARS,
            ),
        };
        let send_res = match owner_phone_id {
            Some(pid) => transport.send_for_owner(pid, &fallback).await,
            None => transport.send(&fallback).await,
        };
        if let Err(err) = send_res {
            if err.is_deferred_ownership() {
                return DeliveryDisposition::DeferredForOwner;
            }
            tracing::error!(error = %err, "Failed to deliver localized fallback error message");
            return if err.is_retryable() {
                DeliveryDisposition::RetryableFailure
            } else {
                DeliveryDisposition::PermanentFailure
            };
        }
        DeliveryDisposition::Delivered
    }
}

/// Build a single atomic outbound reply for Gemini-grounded recommendations across both
/// `NativeMeta` (embedding the intro directly inside Meta's interactive `body.text`, max 1024
/// chars) and `TextCard`, eliminating any possibility of partial multi-message replay on pause.
fn build_ai_grounded_reply(
    sender: &str,
    intro: &str,
    results: &[Product],
    lang: Lang,
    mode: &ReplyMode,
) -> OutboundReply {
    let trimmed_intro = intro.trim();
    match results {
        [] => OutboundReply::Text {
            to: sender.to_owned(),
            body: truncate_chars(intro, MAX_META_TEXT_BODY_CHARS),
        },
        [single] => match mode {
            ReplyMode::NativeMeta { catalog_id } => {
                let body_text = if trimmed_intro.is_empty() {
                    lang.product_detail_body().to_owned()
                } else {
                    truncate_chars(trimmed_intro, MAX_META_INTERACTIVE_BODY_CHARS)
                };
                OutboundReply::SingleProduct {
                    to: sender.to_owned(),
                    catalog_id: catalog_id.clone(),
                    sku: single.sku.clone(),
                    body_text,
                }
            }
            ReplyMode::TextCard => {
                let card = format!("{intro}\n\n{}", format_single_product_card(single, lang));
                if let Some(ref image_url) = single.image_url {
                    OutboundReply::ImageCard {
                        to: sender.to_owned(),
                        image_url: image_url.clone(),
                        caption: truncate_chars(&card, MAX_META_IMAGE_CAPTION_CHARS),
                    }
                } else {
                    OutboundReply::Text {
                        to: sender.to_owned(),
                        body: truncate_chars(&card, MAX_META_TEXT_BODY_CHARS),
                    }
                }
            }
        },
        many => match mode {
            ReplyMode::NativeMeta { catalog_id } => {
                let body_text = if trimmed_intro.is_empty() {
                    lang.product_list_body().to_owned()
                } else {
                    truncate_chars(trimmed_intro, MAX_META_INTERACTIVE_BODY_CHARS)
                };
                OutboundReply::ProductList {
                    to: sender.to_owned(),
                    catalog_id: catalog_id.clone(),
                    header_text: lang.multiple_results_header(many.len()),
                    body_text,
                    section_title: lang.search_results_section_title().to_owned(),
                    skus: many.iter().map(|p| p.sku.clone()).collect(),
                }
            }
            ReplyMode::TextCard => {
                let header = lang.multiple_results_header(many.len());
                let body = format!(
                    "{intro}\n\n{}",
                    format_product_list_card(&header, many, lang)
                );
                OutboundReply::Text {
                    to: sender.to_owned(),
                    body: truncate_chars(&body, MAX_META_TEXT_BODY_CHARS),
                }
            }
        },
    }
}

fn build_catalog_reply(
    sender: &str,
    normalized_query: &str,
    results: &[Product],
    lang: Lang,
    mode: &ReplyMode,
) -> OutboundReply {
    match results {
        [] => OutboundReply::Text {
            to: sender.to_owned(),
            body: truncate_chars(&lang.no_results(normalized_query), MAX_META_TEXT_BODY_CHARS),
        },
        [single] => match mode {
            ReplyMode::NativeMeta { catalog_id } => OutboundReply::SingleProduct {
                to: sender.to_owned(),
                catalog_id: catalog_id.clone(),
                sku: single.sku.clone(),
                body_text: lang.product_detail_body().to_owned(),
            },
            ReplyMode::TextCard => {
                let card = format_single_product_card(single, lang);
                if let Some(ref image_url) = single.image_url {
                    OutboundReply::ImageCard {
                        to: sender.to_owned(),
                        image_url: image_url.clone(),
                        caption: truncate_chars(&card, MAX_META_IMAGE_CAPTION_CHARS),
                    }
                } else {
                    OutboundReply::Text {
                        to: sender.to_owned(),
                        body: truncate_chars(&card, MAX_META_TEXT_BODY_CHARS),
                    }
                }
            }
        },
        many => {
            let header = if normalized_query == "all" {
                lang.full_catalog_header().to_owned()
            } else {
                lang.multiple_results_header(many.len())
            };
            match mode {
                ReplyMode::NativeMeta { catalog_id } => OutboundReply::ProductList {
                    to: sender.to_owned(),
                    catalog_id: catalog_id.clone(),
                    header_text: header,
                    body_text: lang.product_list_body().to_owned(),
                    section_title: lang.search_results_section_title().to_owned(),
                    skus: many.iter().map(|p| p.sku.clone()).collect(),
                },
                ReplyMode::TextCard => OutboundReply::Text {
                    to: sender.to_owned(),
                    body: truncate_chars(
                        &format_product_list_card(&header, many, lang),
                        MAX_META_TEXT_BODY_CHARS,
                    ),
                },
            }
        }
    }
}

pub fn format_single_product_card(product: &Product, lang: Lang) -> String {
    let mut lines = Vec::with_capacity(6);
    lines.push(format!("*{}*", product.name));

    let mut meta_parts = Vec::new();
    if let Some(price) = product.formatted_price() {
        meta_parts.push(format!("{}: {price}", lang.price_label()));
    }
    if !product.sku.is_empty() {
        meta_parts.push(format!("{}: {}", lang.sku_label(), product.sku));
    }
    if let Some(stock) = product.stock {
        let status = if stock > 0 {
            format!("{} ({stock})", lang.in_stock_label())
        } else {
            lang.out_of_stock_label().to_owned()
        };
        meta_parts.push(status);
    }
    if !meta_parts.is_empty() {
        lines.push(meta_parts.join(" | "));
    }

    if !product.category.is_empty() {
        lines.push(product.category.clone());
    }
    if !product.description.is_empty() {
        lines.push(truncate_chars(
            &product.description,
            MAX_CARD_DESCRIPTION_CHARS,
        ));
    }
    if let Some(ref upi) = product.upi_link {
        lines.push(format!("{}: {upi}", lang.pay_upi_label()));
    }

    lines.join("\n")
}

pub fn format_product_list_card(header: &str, products: &[Product], lang: Lang) -> String {
    let mut lines = Vec::with_capacity(products.len() * 2 + 3);
    lines.push(format!("*{header}*"));
    lines.push(String::new());

    for (idx, product) in products.iter().enumerate() {
        let mut entry = format!("{}. *{}*", idx + 1, product.name);
        if let Some(price) = product.formatted_price() {
            entry.push_str(&format!(" - {price}"));
        }
        if !product.sku.is_empty() {
            entry.push_str(&format!(" ({})", product.sku));
        }
        if matches!(product.stock, Some(0)) {
            entry.push_str(&format!(" [{}]", lang.out_of_stock_label()));
        }
        lines.push(entry);
        if !product.description.is_empty() {
            lines.push(format!(
                "   {}",
                truncate_chars(&product.description, MAX_CARD_DESCRIPTION_CHARS)
            ));
        }
    }

    lines.push(String::new());
    lines.push(lang.card_list_footer().to_owned());
    lines.join("\n")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    let prefix: String = text.chars().take(max_chars - 3).collect();
    format!("{prefix}...")
}
