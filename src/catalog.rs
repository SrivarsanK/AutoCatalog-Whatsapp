use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{Mutex, RwLock};

pub const MAX_WHATSAPP_LIST_ITEMS: usize = 10;
pub const BUNDLED_SAMPLE_CSV: &str = include_str!("../assets/sample_catalog.csv");

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Product {
    pub sku: String,
    pub name: String,
    pub category: String,
    pub description: String,
    pub keywords: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<f64>,
    pub currency: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stock: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upi_link: Option<String>,
}

impl Product {
    pub fn formatted_price(&self) -> Option<String> {
        let price = self.price?;
        let currency_upper = self.currency.trim().to_ascii_uppercase();
        let symbol = match currency_upper.as_str() {
            "" | "INR" | "RS" | "RS." => "₹",
            "USD" => "$",
            "EUR" => "€",
            "GBP" => "£",
            other => other,
        };
        if (price.fract()).abs() < 1e-6 {
            Some(format!("{symbol}{}", price.round() as i64))
        } else {
            Some(format!("{symbol}{price:.2}"))
        }
    }
}

#[derive(Debug, Error)]
pub enum CatalogError {
    #[error("failed to fetch catalog CSV: {0}")]
    Fetch(String),
    #[error("failed to parse catalog CSV: {0}")]
    Parse(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct CatalogHealth {
    pub source: &'static str,
    pub items: usize,
    pub cache_age_secs: Option<u64>,
    pub stale: bool,
}

#[derive(Debug, Clone)]
pub struct CatalogFetchOutcome {
    pub products: Arc<Vec<Product>>,
    pub served_stale: bool,
    pub fetch_error: Option<String>,
}

enum CatalogSource {
    BundledSample,
    RemoteCsv {
        url: String,
        client: reqwest::Client,
    },
}

const DEFAULT_FAILURE_BACKOFF_SECS: u64 = 15;

#[derive(Default)]
struct CacheState {
    products: Arc<Vec<Product>>,
    last_fetch: Option<Instant>,
    last_failed_refresh: Option<Instant>,
    last_error: Option<String>,
    stale: bool,
}

/// Thread-safe catalog cache with single-flight refresh coalescing, failure backoff,
/// and stale-cache fallback.
pub struct CatalogStore {
    source: CatalogSource,
    ttl: Duration,
    failure_backoff: Duration,
    cache: RwLock<CacheState>,
    refresh_lock: Mutex<()>,
}

impl CatalogStore {
    pub fn bundled(ttl_secs: u64) -> Self {
        Self {
            source: CatalogSource::BundledSample,
            ttl: Duration::from_secs(ttl_secs.max(1)),
            failure_backoff: Duration::from_secs(DEFAULT_FAILURE_BACKOFF_SECS),
            cache: RwLock::new(CacheState::default()),
            refresh_lock: Mutex::new(()),
        }
    }

    pub fn remote(url: String, client: reqwest::Client, ttl_secs: u64) -> Self {
        Self {
            source: CatalogSource::RemoteCsv { url, client },
            ttl: Duration::from_secs(ttl_secs.max(1)),
            failure_backoff: Duration::from_secs(DEFAULT_FAILURE_BACKOFF_SECS),
            cache: RwLock::new(CacheState::default()),
            refresh_lock: Mutex::new(()),
        }
    }

    pub fn with_failure_backoff(mut self, backoff: Duration) -> Self {
        self.failure_backoff = backoff;
        self
    }

    pub async fn clear_cache(&self) {
        let mut guard = self.cache.write().await;
        guard.products = Arc::new(Vec::new());
        guard.last_fetch = None;
        guard.last_failed_refresh = None;
        guard.last_error = None;
        guard.stale = false;
    }

    pub async fn health_snapshot(&self) -> CatalogHealth {
        let guard = self.cache.read().await;
        CatalogHealth {
            source: match self.source {
                CatalogSource::BundledSample => "bundled_sample",
                CatalogSource::RemoteCsv { .. } => "remote_csv",
            },
            items: guard.products.len(),
            cache_age_secs: guard.last_fetch.map(|t| t.elapsed().as_secs()),
            stale: guard.stale,
        }
    }

    /// Fetch catalog using fresh cache when valid, coalescing concurrent refreshes
    /// (including recent failure backoff so waiters do not hammer a down upstream),
    /// and falling back to stale cached items on upstream outage.
    pub async fn fetch_catalog(&self) -> Result<CatalogFetchOutcome, CatalogError> {
        {
            let guard = self.cache.read().await;
            if let Some(outcome) = self.try_serve_from_cache(&guard) {
                return Ok(outcome);
            }
        }

        // Single-flight lock prevents thundering herd on cache expiry.
        let _refresh_guard = self.refresh_lock.lock().await;

        {
            let guard = self.cache.read().await;
            if let Some(outcome) = self.try_serve_from_cache(&guard) {
                return Ok(outcome);
            }
        }

        match self.load_from_source().await {
            Ok(products) => {
                let products = Arc::new(products);
                let mut guard = self.cache.write().await;
                if guard.last_fetch.is_none()
                    && let Some(first) = products.first()
                {
                    tracing::info!(
                        sku = %first.sku,
                        name = %first.name,
                        total_items = products.len(),
                        "Loaded initial product catalog"
                    );
                }
                guard.products = Arc::clone(&products);
                guard.last_fetch = Some(Instant::now());
                guard.last_failed_refresh = None;
                guard.last_error = None;
                guard.stale = false;
                Ok(CatalogFetchOutcome {
                    products,
                    served_stale: false,
                    fetch_error: None,
                })
            }
            Err(err) => {
                let err_msg = err.to_string();
                tracing::error!(error = %err_msg, "Failed to fetch or parse catalog CSV");
                let mut guard = self.cache.write().await;
                guard.last_failed_refresh = Some(Instant::now());
                guard.last_error = Some(err_msg.clone());
                if !guard.products.is_empty() {
                    guard.stale = true;
                    tracing::warn!(
                        cached_items = guard.products.len(),
                        "Serving stale catalog from cache after fetch failure"
                    );
                    return Ok(CatalogFetchOutcome {
                        products: Arc::clone(&guard.products),
                        served_stale: true,
                        fetch_error: Some(err_msg),
                    });
                }
                Err(err)
            }
        }
    }

    fn try_serve_from_cache(&self, guard: &CacheState) -> Option<CatalogFetchOutcome> {
        if guard.products.is_empty() {
            return None;
        }
        if let Some(last) = guard.last_fetch
            && last.elapsed() < self.ttl
        {
            return Some(CatalogFetchOutcome {
                products: Arc::clone(&guard.products),
                served_stale: guard.stale,
                fetch_error: None,
            });
        }
        // Coalesce waiting callers behind a failed refresh backoff while preserving last_fetch.
        if let Some(failed_at) = guard.last_failed_refresh
            && failed_at.elapsed() < self.failure_backoff
        {
            return Some(CatalogFetchOutcome {
                products: Arc::clone(&guard.products),
                served_stale: true,
                fetch_error: guard.last_error.clone(),
            });
        }
        None
    }

    async fn load_from_source(&self) -> Result<Vec<Product>, CatalogError> {
        match &self.source {
            CatalogSource::BundledSample => parse_catalog_csv(BUNDLED_SAMPLE_CSV),
            CatalogSource::RemoteCsv { url, client } => {
                // Strip the configured URL from reqwest errors so secret Sheet tokens never leak.
                let response = client
                    .get(url)
                    .send()
                    .await
                    .map_err(|e| CatalogError::Fetch(e.without_url().to_string()))?;

                if !response.status().is_success() {
                    return Err(CatalogError::Fetch(format!(
                        "upstream returned HTTP {}",
                        response.status()
                    )));
                }

                let body = response
                    .text()
                    .await
                    .map_err(|e| CatalogError::Fetch(e.without_url().to_string()))?;
                parse_catalog_csv(&body)
            }
        }
    }
}

/// Parse a published Google Sheets CSV into typed `Product` records.
pub fn parse_catalog_csv(raw_csv: &str) -> Result<Vec<Product>, CatalogError> {
    let trimmed = raw_csv.trim();
    if trimmed.is_empty() {
        return Err(CatalogError::Parse("CSV input is empty".to_owned()));
    }

    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(trimmed.as_bytes());

    let headers = reader
        .headers()
        .map_err(|e| CatalogError::Parse(e.to_string()))?;

    let mut col_idx: HashMap<String, usize> = HashMap::new();
    for (idx, header) in headers.iter().enumerate() {
        let normalized = header.trim().trim_start_matches('\u{feff}').to_lowercase();
        if !normalized.is_empty() {
            col_idx.insert(normalized, idx);
        }
    }

    if !col_idx.contains_key("sku") && !col_idx.contains_key("name") {
        return Err(CatalogError::Parse(
            "CSV must include at least `sku` or `name` header column".to_owned(),
        ));
    }

    let get_field = |record: &csv::StringRecord, key: &str| -> String {
        col_idx
            .get(key)
            .and_then(|&i| record.get(i))
            .map(str::trim)
            .unwrap_or_default()
            .to_owned()
    };

    let mut products = Vec::new();
    for result in reader.records() {
        let record = result.map_err(|e| CatalogError::Parse(e.to_string()))?;
        let sku = get_field(&record, "sku");
        let name = get_field(&record, "name");
        if sku.is_empty() && name.is_empty() {
            continue;
        }

        let category = get_field(&record, "category");
        let description = get_field(&record, "description");
        let keywords = get_field(&record, "keywords");
        let price = parse_price(&get_field(&record, "price"));
        let currency = {
            let c = get_field(&record, "currency");
            if c.is_empty() { "INR".to_owned() } else { c }
        };
        let stock = parse_stock(&get_field(&record, "stock"));
        let image_url = sanitize_https_url(&get_field(&record, "image_url"));
        let upi_link = sanitize_payment_link(&get_field(&record, "upi_link"));

        products.push(Product {
            sku,
            name,
            category,
            description,
            keywords,
            price,
            currency,
            stock,
            image_url,
            upi_link,
        });
    }

    Ok(products)
}

/// Search catalog with exact parity (`all`, substring match across name/category/description/keywords)
/// plus exact SKU lookup, numeric price filters (`under 500`, `< 1000`), and typo-tolerant tokens.
pub fn search_products(products: &[Product], raw_query: &str) -> Vec<Product> {
    let kw = raw_query.trim().to_lowercase();
    if kw.is_empty() {
        return Vec::new();
    }

    if kw == "all" {
        return products
            .iter()
            .take(MAX_WHATSAPP_LIST_ITEMS)
            .cloned()
            .collect();
    }

    let (text_query, max_price) = extract_price_filter(&kw);

    let price_eligible: Vec<(usize, &Product)> = products
        .iter()
        .enumerate()
        .filter(|(_, p)| match max_price {
            Some(cap) => p.price.is_some_and(|price| price <= cap),
            None => true,
        })
        .collect();

    if text_query.is_empty() {
        return if max_price.is_some() {
            price_eligible
                .into_iter()
                .take(MAX_WHATSAPP_LIST_ITEMS)
                .map(|(_, p)| p.clone())
                .collect()
        } else {
            Vec::new()
        };
    }

    let query_tokens = tokenize(&text_query);
    let mut scored: Vec<(u32, usize, &Product)> = Vec::new();

    for (orig_idx, product) in price_eligible {
        if let Some(score) = score_product(product, &text_query, &query_tokens) {
            scored.push((score, orig_idx, product));
        }
    }

    // Highest score first; preserve original sheet row order on ties.
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    scored
        .into_iter()
        .take(MAX_WHATSAPP_LIST_ITEMS)
        .map(|(_, _, p)| p.clone())
        .collect()
}

fn score_product(product: &Product, text_query: &str, query_tokens: &[String]) -> Option<u32> {
    let sku_l = product.sku.to_lowercase();
    let name_l = product.name.to_lowercase();
    let cat_l = product.category.to_lowercase();
    let desc_l = product.description.to_lowercase();
    let kw_l = product.keywords.to_lowercase();

    // Tier 1: Exact SKU match.
    if !sku_l.is_empty() && sku_l == text_query {
        return Some(100);
    }

    // Tier 2: Direct substring match (preserves exact original sheets.js matching behavior).
    if name_l.contains(text_query) {
        return Some(80);
    }
    if cat_l.contains(text_query) || kw_l.contains(text_query) {
        return Some(70);
    }
    if desc_l.contains(text_query) || sku_l.contains(text_query) {
        return Some(60);
    }

    // Tier 3: Multi-token and typo-tolerant match (distance <= 1 for tokens >= 4 chars).
    if query_tokens.is_empty() {
        return None;
    }

    let combined = format!("{sku_l} {name_l} {cat_l} {desc_l} {kw_l}");
    let product_words = tokenize(&combined);
    let mut exact_token_hits = 0u32;

    for token in query_tokens {
        if combined.contains(token.as_str()) {
            exact_token_hits += 1;
            continue;
        }
        if token.chars().count() >= 4
            && product_words
                .iter()
                .any(|w| w.chars().count() >= 4 && levenshtein_at_most_one(token, w))
        {
            continue;
        }
        return None;
    }

    Some(20 + exact_token_hits * 5)
}

/// Extract optional upper price bound such as `"kurti under 500"`, `"shirt <= 1000"`, `"below 300"`.
fn extract_price_filter(query: &str) -> (String, Option<f64>) {
    // Single-pass operator spacing so `<=` stays intact and is not split by `<`.
    let mut normalized = String::with_capacity(query.len() + 8);
    let mut chars = query.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '<' {
            normalized.push(' ');
            normalized.push('<');
            if chars.peek() == Some(&'=') {
                normalized.push('=');
                let _ = chars.next();
            }
            normalized.push(' ');
        } else {
            normalized.push(ch);
        }
    }
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    let mut kept: Vec<&str> = Vec::with_capacity(tokens.len());
    let mut max_price: Option<f64> = None;

    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        if matches!(tok, "under" | "below" | "<" | "<=")
            && i + 1 < tokens.len()
            && let Some(val) = parse_price(tokens[i + 1])
            && val > 0.0
        {
            max_price = Some(val);
            i += 2;
            continue;
        }
        kept.push(tok);
        i += 1;
    }

    (kept.join(" "), max_price)
}

fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .filter(|tok| !matches!(*tok, "for" | "the" | "and" | "in" | "of" | "rs" | "inr"))
        .map(ToOwned::to_owned)
        .collect()
}

/// Returns true iff Levenshtein edit distance between `a` and `b` is at most 1.
fn levenshtein_at_most_one(a: &str, b: &str) -> bool {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let (la, lb) = (a_chars.len(), b_chars.len());
    if la.abs_diff(lb) > 1 {
        return false;
    }

    let mut i = 0;
    let mut j = 0;
    let mut edits = 0;
    while i < la && j < lb {
        if a_chars[i] == b_chars[j] {
            i += 1;
            j += 1;
        } else {
            edits += 1;
            if edits > 1 {
                return false;
            }
            if la > lb {
                i += 1;
            } else if lb > la {
                j += 1;
            } else {
                i += 1;
                j += 1;
            }
        }
    }
    if i < la || j < lb {
        edits += 1;
    }
    edits <= 1
}

fn parse_price(raw: &str) -> Option<f64> {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    cleaned
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

fn parse_stock(raw: &str) -> Option<i64> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(n) = trimmed.parse::<i64>() {
        return Some(n.max(0));
    }
    match trimmed.as_str() {
        "out" | "out of stock" | "no" | "false" => Some(0),
        _ => None,
    }
}

fn sanitize_https_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    (parsed.scheme() == "https").then(|| parsed.to_string())
}

fn sanitize_payment_link(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    matches!(parsed.scheme(), "upi" | "https").then(|| parsed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_utf8_bom_and_rejects_invalid_schemes() {
        let raw = "\u{feff}SKU,Name,Price,Currency,Stock,Image_Url,Upi_Link\n\
                   A1,Test Item,₹499.50,INR,out of stock,javascript:alert(1),http://insecure.example\n";
        let items = parse_catalog_csv(raw).expect("parse csv with BOM");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].sku, "A1");
        assert_eq!(items[0].formatted_price().as_deref(), Some("₹499.50"));
        assert_eq!(items[0].stock, Some(0));
        assert!(items[0].image_url.is_none());
        assert!(items[0].upi_link.is_none());
    }

    #[test]
    fn rejects_empty_or_headerless_csv() {
        assert!(parse_catalog_csv("   ").is_err());
        assert!(parse_catalog_csv("foo,bar\n1,2\n").is_err());
    }

    #[test]
    fn price_filter_only_query_works() {
        let items = parse_catalog_csv(BUNDLED_SAMPLE_CSV).expect("bundled sample valid");
        let cheap = search_products(&items, "under 300");
        assert!(!cheap.is_empty());
        assert!(cheap.iter().all(|p| p.price.is_some_and(|v| v <= 300.0)));

        let lte_kurtis = search_products(&items, "kurti <= 500");
        assert_eq!(lte_kurtis.len(), 1);
        assert_eq!(lte_kurtis[0].sku, "SKU-101");

        let compact_lte = search_products(&items, "kurti<=449");
        assert_eq!(compact_lte.len(), 1);
        assert_eq!(compact_lte[0].sku, "SKU-101");
    }
}
