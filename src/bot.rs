use std::sync::Arc;

use crate::catalog::{CatalogStore, Product, search_products};
use crate::i18n::Lang;
use crate::rate_limit::KeyedLimiter;
use crate::storage::StateStore;
use crate::whatsapp::{AdminNotifier, OutboundReply, ReplyMode, WhatsAppTransport};

const MAX_QUERY_CHARS: usize = 100;
const GREETINGS: &[&str] = &["hi", "hello", "hey", "start", "menu", "catalog"];

#[derive(Debug, Clone)]
pub struct BotOutcome {
    pub language: Lang,
    pub reply_mode: ReplyMode,
    pub rate_limited: bool,
    pub matched_count: usize,
    pub catalog_count: usize,
    pub error: Option<String>,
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

    pub async fn handle_message(
        &self,
        sender: &str,
        raw_text: &str,
        transport: &dyn WhatsAppTransport,
        mode_override: Option<ReplyMode>,
        catalog_override: Option<&[Product]>,
    ) -> BotOutcome {
        let reply_mode = mode_override.unwrap_or_else(|| self.default_reply_mode.clone());

        if !self.sender_limiter.check(sender) {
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
            };
        }

        // UTF-8 safe normalization and 100-character query clamp.
        let normalized: String = raw_text
            .trim()
            .to_lowercase()
            .chars()
            .take(MAX_QUERY_CHARS)
            .collect();

        // 1. Language switch command (english / hindi / हिंदी / tamil / தமிழ்)
        if let Some(new_lang) = Lang::from_switch_command(&normalized) {
            if let Err(err) = self.storage.set_user_language(sender, new_lang).await {
                tracing::error!(error = %err, "Failed to persist user language preference");
            }
            let reply = OutboundReply::Text {
                to: sender.to_owned(),
                body: new_lang.lang_changed().to_owned(),
            };
            let error = self
                .send_or_fallback(sender, new_lang, &reply, transport)
                .await;
            return BotOutcome {
                language: new_lang,
                reply_mode,
                rate_limited: false,
                matched_count: 0,
                catalog_count: catalog_override.map_or(0, <[Product]>::len),
                error,
            };
        }

        let lang = match self.storage.get_user_language(sender).await {
            Ok(l) => l,
            Err(err) => {
                tracing::error!(error = %err, "Failed to load user language preference");
                Lang::En
            }
        };

        // 2. Greetings or empty text -> localized welcome message
        if normalized.is_empty() || GREETINGS.contains(&normalized.as_str()) {
            let reply = OutboundReply::Text {
                to: sender.to_owned(),
                body: lang.welcome().to_owned(),
            };
            let error = self.send_or_fallback(sender, lang, &reply, transport).await;
            return BotOutcome {
                language: lang,
                reply_mode,
                rate_limited: false,
                matched_count: 0,
                catalog_count: catalog_override.map_or(0, <[Product]>::len),
                error,
            };
        }

        // 3. Load catalog (either inline simulator CSV override or cached CatalogStore)
        let products: Arc<Vec<Product>> = if let Some(custom) = catalog_override {
            Arc::new(custom.to_vec())
        } else {
            match self.catalog.fetch_catalog().await {
                Ok(outcome) => {
                    if let Some(fetch_err) = outcome.fetch_error {
                        self.admin
                            .notify("SheetsFetchError", &fetch_err, transport)
                            .await;
                    }
                    outcome.products
                }
                Err(err) => {
                    let msg = err.to_string();
                    self.admin.notify("SheetsFetchError", &msg, transport).await;
                    self.admin.notify("HandlerError", &msg, transport).await;
                    self.send_localized_error(sender, lang, transport).await;
                    return BotOutcome {
                        language: lang,
                        reply_mode,
                        rate_limited: false,
                        matched_count: 0,
                        catalog_count: 0,
                        error: Some(msg),
                    };
                }
            }
        };

        let catalog_count = products.len();
        let results = search_products(&products, &normalized);
        let matched_count = results.len();

        let reply = build_catalog_reply(sender, &normalized, &results, lang, &reply_mode);
        let error = self.send_or_fallback(sender, lang, &reply, transport).await;

        BotOutcome {
            language: lang,
            reply_mode,
            rate_limited: false,
            matched_count,
            catalog_count,
            error,
        }
    }

    async fn send_or_fallback(
        &self,
        sender: &str,
        lang: Lang,
        reply: &OutboundReply,
        transport: &dyn WhatsAppTransport,
    ) -> Option<String> {
        if let Err(err) = transport.send(reply).await {
            let msg = err.to_string();
            tracing::error!(error = %msg, "Failed to send WhatsApp reply");
            self.admin.notify("HandlerError", &msg, transport).await;
            self.send_localized_error(sender, lang, transport).await;
            return Some(msg);
        }
        None
    }

    async fn send_localized_error(
        &self,
        sender: &str,
        lang: Lang,
        transport: &dyn WhatsAppTransport,
    ) {
        let fallback = OutboundReply::Text {
            to: sender.to_owned(),
            body: lang.temporary_error(self.support_contact.as_deref()),
        };
        if let Err(err) = transport.send(&fallback).await {
            tracing::error!(error = %err, "Failed to deliver localized fallback error message");
        }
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
            body: lang.no_results(normalized_query),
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
                        caption: card,
                    }
                } else {
                    OutboundReply::Text {
                        to: sender.to_owned(),
                        body: card,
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
                    body: format_product_list_card(&header, many, lang),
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
        lines.push(product.description.clone());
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
            lines.push(format!("   {}", product.description));
        }
    }

    lines.push(String::new());
    lines.push(lang.card_list_footer().to_owned());
    lines.join("\n")
}
