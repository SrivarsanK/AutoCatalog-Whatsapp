use std::sync::Arc;

use crate::catalog::{CatalogStore, Product, search_products};
use crate::i18n::Lang;
use crate::rate_limit::KeyedLimiter;
use crate::storage::StateStore;
use crate::whatsapp::{AdminNotifier, OutboundReply, ReplyMode, WhatsAppTransport};

const MAX_QUERY_CHARS: usize = 100;
const MAX_META_IMAGE_CAPTION_CHARS: usize = 1024;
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
    /// Permanent transport error (e.g. Meta 4xx) that should not be retried indefinitely.
    PermanentFailure,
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
        }
    }

    pub fn default_reply_mode(&self) -> &ReplyMode {
        &self.default_reply_mode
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
        let reply_mode = mode_override.unwrap_or_else(|| self.default_reply_mode.clone());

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
            };
        }

        // UTF-8 safe normalization and 100-character query clamp.
        let normalized: String = raw_text
            .trim()
            .to_lowercase()
            .chars()
            .take(MAX_QUERY_CHARS)
            .collect();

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
                self.notify_admin_if_live(context, "StorageError", &msg, transport)
                    .await;
                let disposition = self
                    .send_localized_error(sender, current_lang, transport)
                    .await;
                return BotOutcome {
                    language: current_lang,
                    reply_mode,
                    rate_limited: false,
                    matched_count: 0,
                    catalog_count: catalog_override.map_or(0, <[Product]>::len),
                    error: Some(msg),
                    disposition,
                };
            }

            let reply = OutboundReply::Text {
                to: sender.to_owned(),
                body: new_lang.lang_changed().to_owned(),
            };
            let (error, disposition) = self
                .send_or_fallback(sender, new_lang, &reply, transport, context)
                .await;
            return BotOutcome {
                language: new_lang,
                reply_mode,
                rate_limited: false,
                matched_count: 0,
                catalog_count: catalog_override.map_or(0, <[Product]>::len),
                error,
                disposition,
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
                .send_or_fallback(sender, lang, &reply, transport, context)
                .await;
            return BotOutcome {
                language: lang,
                reply_mode,
                rate_limited: false,
                matched_count: 0,
                catalog_count: catalog_override.map_or(0, <[Product]>::len),
                error,
                disposition,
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
                    self.notify_admin_if_live(context, "SheetsFetchError", &msg, transport)
                        .await;
                    self.notify_admin_if_live(context, "HandlerError", &msg, transport)
                        .await;
                    let disposition = self.send_localized_error(sender, lang, transport).await;
                    return BotOutcome {
                        language: lang,
                        reply_mode,
                        rate_limited: false,
                        matched_count: 0,
                        catalog_count: 0,
                        error: Some(msg),
                        disposition,
                    };
                }
            }
        };

        let catalog_count = products.len();
        let results = search_products(&products, &normalized);
        let matched_count = results.len();

        let reply = build_catalog_reply(sender, &normalized, &results, lang, &reply_mode);
        let (error, disposition) = self
            .send_or_fallback(sender, lang, &reply, transport, context)
            .await;

        BotOutcome {
            language: lang,
            reply_mode,
            rate_limited: false,
            matched_count,
            catalog_count,
            error,
            disposition,
        }
    }

    async fn notify_admin_if_live(
        &self,
        context: DispatchContext,
        error_type: &str,
        detail: &str,
        transport: &dyn WhatsAppTransport,
    ) {
        if matches!(context, DispatchContext::Live | DispatchContext::Recovered) {
            self.admin.notify(error_type, detail, transport).await;
        }
    }

    async fn send_or_fallback(
        &self,
        sender: &str,
        lang: Lang,
        reply: &OutboundReply,
        transport: &dyn WhatsAppTransport,
        context: DispatchContext,
    ) -> (Option<String>, DeliveryDisposition) {
        if let Err(primary_err) = transport.send(reply).await {
            let primary_retryable = primary_err.is_retryable();
            let msg = primary_err.to_string();
            tracing::error!(error = %msg, "Failed to send WhatsApp reply");
            self.notify_admin_if_live(context, "HandlerError", &msg, transport)
                .await;
            let fallback_disp = self.send_localized_error(sender, lang, transport).await;
            let disposition = match fallback_disp {
                DeliveryDisposition::Delivered => DeliveryDisposition::Delivered,
                DeliveryDisposition::RetryableFailure => DeliveryDisposition::RetryableFailure,
                DeliveryDisposition::PermanentFailure => {
                    if primary_retryable {
                        DeliveryDisposition::RetryableFailure
                    } else {
                        DeliveryDisposition::PermanentFailure
                    }
                }
            };
            return (Some(msg), disposition);
        }
        (None, DeliveryDisposition::Delivered)
    }

    async fn send_localized_error(
        &self,
        sender: &str,
        lang: Lang,
        transport: &dyn WhatsAppTransport,
    ) -> DeliveryDisposition {
        let fallback = OutboundReply::Text {
            to: sender.to_owned(),
            body: truncate_chars(
                &lang.temporary_error(self.support_contact.as_deref()),
                MAX_META_TEXT_BODY_CHARS,
            ),
        };
        if let Err(err) = transport.send(&fallback).await {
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
