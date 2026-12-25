use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{Mutex, RwLock};

use crate::storage::StateStore;

pub const MAX_WHATSAPP_LIST_ITEMS: usize = 10;
pub const MAX_SHEET_CSV_BYTES: usize = 2 * 1024 * 1024;
/// Generous safety bound for operator-configured inherited `SHEET_CSV_URL` env feeds so upgrading
/// existing large pre-Studio Sheets does not break cold-start catalog loading while preventing OOM.
pub const MAX_INHERITED_REMOTE_CSV_BYTES: usize = 16 * 1024 * 1024;
/// Maximum HTTP JSON request body size for `POST /api/catalog/import-csv` (2x `MAX_SHEET_CSV_BYTES`
/// plus envelope headroom). Managed SQLite storage enforces that every exported catalog fits within
/// BOTH `MAX_SHEET_CSV_BYTES` (for Sheet sync) AND `MAX_CSV_IMPORT_BODY_BYTES` when JSON-encoded
/// (including 6-byte `\u00XX` control-character escapes), guaranteeing one-request restore.
pub const MAX_CSV_IMPORT_BODY_BYTES: usize = MAX_SHEET_CSV_BYTES * 2 + 64 * 1024;
pub const MAX_CSV_IMPORT_JSON_ENVELOPE_BYTES: usize = 1024;
pub const MAX_CATALOG_ITEMS: usize = 2_000;
const MAX_SHEET_REDIRECTS: usize = 3;
pub const BUNDLED_SAMPLE_CSV: &str = include_str!("../assets/sample_catalog.csv");

/// Exact UTF-8 byte length of `s` when serialized as a JSON string (including quotes),
/// accounting for 2-byte escapes (`\"`, `\\`, `\b`, `\f`, `\n`, `\r`, `\t`) and 6-byte
/// `\u00XX` escapes for remaining ASCII control characters (`0x00..=0x1F`).
pub fn json_encoded_string_bytes(s: &str) -> usize {
    let mut total = 2usize;
    for &b in s.as_bytes() {
        total += match b {
            b'"' | b'\\' | 0x08 | 0x0C | b'\n' | b'\r' | b'\t' => 2,
            0x00..=0x1F => 6,
            _ => 1,
        };
    }
    total
}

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
    #[error("invalid catalog input: {0}")]
    Validation(String),
    #[error("blocked unsafe catalog URL: {0}")]
    UnsafeUrl(String),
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
    Managed {
        storage: StateStore,
        fallback_remote: Option<(String, reqwest::Client)>,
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
    managed_source_label: Option<&'static str>,
    revision: u64,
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

    /// Hybrid SQLite-managed catalog store: serves merchant-managed SQLite `catalog_items` once
    /// initialized (via CRUD, CSV import, or Google Sheets sync), otherwise falls back cleanly to
    /// `fallback_remote` (`SHEET_CSV_URL`) or the bundled 12-item Indian SMB sample catalog.
    pub fn managed(
        storage: StateStore,
        fallback_remote: Option<(String, reqwest::Client)>,
        ttl_secs: u64,
    ) -> Self {
        Self {
            source: CatalogSource::Managed {
                storage,
                fallback_remote,
            },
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
        guard.managed_source_label = None;
        guard.revision = 0;
    }

    /// Immediately publish a committed SQLite catalog snapshot, rejecting any older revision
    /// so concurrent refreshes or interleaved mutations can never restore stale rows.
    pub async fn replace_cached_products_at_revision(
        &self,
        products: Vec<Product>,
        source_label: &'static str,
        revision: u64,
    ) {
        let mut guard = self.cache.write().await;
        if revision < guard.revision {
            return;
        }
        guard.products = Arc::new(products);
        guard.last_fetch = Some(Instant::now());
        guard.last_failed_refresh = None;
        guard.last_error = None;
        guard.stale = false;
        guard.managed_source_label = Some(source_label);
        guard.revision = revision;
    }

    pub async fn health_snapshot(&self) -> CatalogHealth {
        let guard = self.cache.read().await;
        CatalogHealth {
            source: match &self.source {
                CatalogSource::BundledSample => "bundled_sample",
                CatalogSource::RemoteCsv { .. } => "remote_csv",
                CatalogSource::Managed {
                    fallback_remote, ..
                } => guard.managed_source_label.unwrap_or_else(|| {
                    if fallback_remote.is_some() {
                        "remote_csv"
                    } else {
                        "bundled_sample"
                    }
                }),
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

        let revision_before = {
            let guard = self.cache.read().await;
            if let Some(outcome) = self.try_serve_from_cache(&guard) {
                return Ok(outcome);
            }
            guard.revision
        };

        match self.load_from_source().await {
            Ok((products, source_label, loaded_revision)) => {
                let products = Arc::new(products);
                let mut guard = self.cache.write().await;
                if let Some(rev) = loaded_revision
                    && rev < guard.revision
                {
                    return Ok(CatalogFetchOutcome {
                        products: Arc::clone(&guard.products),
                        served_stale: guard.stale,
                        fetch_error: None,
                    });
                }
                if guard.last_fetch.is_none()
                    && let Some(first) = products.first()
                {
                    tracing::info!(
                        sku = %first.sku,
                        name = %first.name,
                        total_items = products.len(),
                        source = source_label,
                        "Loaded initial product catalog"
                    );
                }
                guard.products = Arc::clone(&products);
                guard.last_fetch = Some(Instant::now());
                guard.last_failed_refresh = None;
                guard.last_error = None;
                guard.stale = false;
                guard.managed_source_label = Some(source_label);
                if let Some(rev) = loaded_revision {
                    guard.revision = rev;
                }
                Ok(CatalogFetchOutcome {
                    products,
                    served_stale: false,
                    fetch_error: None,
                })
            }
            Err(err) => {
                let err_msg = err.to_string();
                let mut guard = self.cache.write().await;
                // If a newer managed catalog snapshot was published while this older refresh was
                // in flight, preserve that newer snapshot's healthy state and suppress the
                // obsolete fetch error instead of marking the newer snapshot stale.
                if guard.revision > revision_before && guard.last_fetch.is_some() {
                    return Ok(CatalogFetchOutcome {
                        products: Arc::clone(&guard.products),
                        served_stale: guard.stale,
                        fetch_error: None,
                    });
                }
                tracing::error!(error = %err_msg, "Failed to fetch or parse catalog CSV");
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
        if guard.products.is_empty() && guard.revision == 0 {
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

    async fn load_from_source(
        &self,
    ) -> Result<(Vec<Product>, &'static str, Option<u64>), CatalogError> {
        match &self.source {
            CatalogSource::BundledSample => Ok((
                parse_catalog_csv(BUNDLED_SAMPLE_CSV)?,
                "bundled_sample",
                None,
            )),
            CatalogSource::RemoteCsv { url, client } => {
                Ok((fetch_remote_csv(url, client).await?, "remote_csv", None))
            }
            CatalogSource::Managed {
                storage,
                fallback_remote,
            } => {
                if let Some(snapshot) = storage
                    .load_managed_catalog_snapshot()
                    .await
                    .map_err(|e| CatalogError::Fetch(e.to_string()))?
                {
                    let label = if snapshot.has_sheet_source {
                        "google_sheet"
                    } else {
                        "sqlite_managed"
                    };
                    return Ok((snapshot.items, label, Some(snapshot.revision)));
                }
                if let Some((url, client)) = fallback_remote {
                    return Ok((fetch_remote_csv(url, client).await?, "remote_csv", Some(0)));
                }
                Ok((
                    parse_catalog_csv(BUNDLED_SAMPLE_CSV)?,
                    "bundled_sample",
                    Some(0),
                ))
            }
        }
    }
}

async fn fetch_remote_csv(
    url: &str,
    client: &reqwest::Client,
) -> Result<Vec<Product>, CatalogError> {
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

    let body = read_bounded_text(response, MAX_INHERITED_REMOTE_CSV_BYTES).await?;
    parse_catalog_csv(&body)
}

async fn read_bounded_text(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<String, CatalogError> {
    let mut buf = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| CatalogError::Fetch(e.without_url().to_string()))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(CatalogError::Fetch(format!(
                "catalog CSV exceeded maximum allowed size ({max_bytes} bytes)"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf)
        .map_err(|_| CatalogError::Parse("catalog CSV response is not valid UTF-8 text".to_owned()))
}

/// Validate a merchant-supplied Google Sheet CSV URL against SSRF rules (HTTPS only, no userinfo,
/// no localhost/private/link-local/cloud-metadata hosts or resolved IPs) and fetch with DNS pinning
/// across bounded redirects.
pub async fn fetch_sheet_csv_safe(
    raw_url: &str,
    allow_insecure: bool,
    allow_empty: bool,
) -> Result<Vec<Product>, CatalogError> {
    let mut current_url = parse_and_check_sheet_url(raw_url, allow_insecure)?;

    for redirect_hop in 0..=MAX_SHEET_REDIRECTS {
        let host = current_url
            .host_str()
            .ok_or_else(|| CatalogError::UnsafeUrl("URL must include a hostname".to_owned()))?
            .to_owned();
        let port = current_url
            .port_or_known_default()
            .ok_or_else(|| CatalogError::UnsafeUrl("URL must include a valid port".to_owned()))?;

        let validated_addrs = resolve_and_validate_addrs(&host, port, allow_insecure).await?;

        let pinned_client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("autocatalog-whatsapp/", env!("CARGO_PKG_VERSION")))
            .resolve_to_addrs(&host, &validated_addrs)
            .build()
            .map_err(|e| CatalogError::Fetch(e.to_string()))?;

        let response = pinned_client
            .get(current_url.as_str())
            .send()
            .await
            .map_err(|e| CatalogError::Fetch(e.without_url().to_string()))?;

        if response.status().is_redirection() {
            if redirect_hop == MAX_SHEET_REDIRECTS {
                return Err(CatalogError::Fetch(
                    "too many redirects while fetching Google Sheet CSV".to_owned(),
                ));
            }
            let Some(location) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return Err(CatalogError::Fetch(
                    "redirect response missing Location header".to_owned(),
                ));
            };
            let next_url = current_url
                .join(location)
                .map_err(|e| CatalogError::UnsafeUrl(format!("invalid redirect URL: {e}")))?;
            current_url = parse_and_check_sheet_url(next_url.as_str(), allow_insecure)?;
            continue;
        }

        if !response.status().is_success() {
            return Err(CatalogError::Fetch(format!(
                "Google Sheet URL returned HTTP {}",
                response.status()
            )));
        }

        let body = read_bounded_text(response, MAX_SHEET_CSV_BYTES).await?;
        let lower_head: String = body
            .trim_start()
            .chars()
            .take(64)
            .collect::<String>()
            .to_ascii_lowercase();
        if lower_head.starts_with("<!doctype html") || lower_head.starts_with("<html") {
            return Err(CatalogError::Parse(
                "URL returned an HTML page instead of CSV. In Google Sheets, use File > Share > Publish to web > Comma-separated values (.csv)."
                    .to_owned(),
            ));
        }

        let items = parse_catalog_csv(&body)?;
        if items.is_empty() && !allow_empty {
            return Err(CatalogError::Parse(
                "CSV parsed successfully but contained 0 product rows (pass allow_empty: true to intentionally clear the storefront)"
                    .to_owned(),
            ));
        }
        if items.len() > MAX_CATALOG_ITEMS {
            return Err(CatalogError::Parse(format!(
                "CSV has {} items, exceeding the maximum supported {} items",
                items.len(),
                MAX_CATALOG_ITEMS
            )));
        }
        return Ok(items);
    }

    Err(CatalogError::Fetch(
        "failed to fetch Google Sheet CSV".to_owned(),
    ))
}

pub fn parse_and_check_sheet_url(
    raw_url: &str,
    allow_insecure: bool,
) -> Result<url::Url, CatalogError> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err(CatalogError::UnsafeUrl(
            "Sheet URL must be between 1 and 2048 characters".to_owned(),
        ));
    }

    let parsed = url::Url::parse(trimmed)
        .map_err(|e| CatalogError::UnsafeUrl(format!("invalid URL: {e}")))?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(CatalogError::UnsafeUrl(
            "URL must not include embedded credentials".to_owned(),
        ));
    }

    match parsed.scheme() {
        "https" => {}
        "http" if allow_insecure => {}
        "http" => {
            return Err(CatalogError::UnsafeUrl(
                "Sheet URL must use https://".to_owned(),
            ));
        }
        _ => {
            return Err(CatalogError::UnsafeUrl(
                "Sheet URL must use https:// scheme".to_owned(),
            ));
        }
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| CatalogError::UnsafeUrl("URL must include a hostname".to_owned()))?;
    let host_lower = host.trim_end_matches('.').to_ascii_lowercase();

    if !allow_insecure {
        if host_lower == "localhost"
            || host_lower.ends_with(".localhost")
            || host_lower.ends_with(".local")
            || host_lower.ends_with(".internal")
            || host_lower == "metadata.google.internal"
        {
            return Err(CatalogError::UnsafeUrl(
                "local or internal hostnames are not permitted".to_owned(),
            ));
        }

        // Check literal IP hosts immediately (also strips IPv6 brackets if present).
        let unbracketed = host_lower
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&host_lower);
        if let Ok(ip) = unbracketed.parse::<IpAddr>()
            && is_forbidden_ip(ip)
        {
            return Err(CatalogError::UnsafeUrl(
                "private, loopback, or link-local IP addresses are not permitted".to_owned(),
            ));
        }
    }

    Ok(parsed)
}

async fn resolve_and_validate_addrs(
    host: &str,
    port: u16,
    allow_insecure: bool,
) -> Result<Vec<SocketAddr>, CatalogError> {
    let lookup_fut = tokio::net::lookup_host((host, port));
    let addrs: Vec<SocketAddr> = tokio::time::timeout(Duration::from_secs(5), lookup_fut)
        .await
        .map_err(|_| CatalogError::Fetch("DNS lookup timed out for Sheet URL".to_owned()))?
        .map_err(|e| CatalogError::Fetch(format!("DNS lookup failed: {e}")))?
        .collect();

    if addrs.is_empty() {
        return Err(CatalogError::Fetch(
            "Sheet URL host did not resolve to any IP address".to_owned(),
        ));
    }

    if !allow_insecure {
        for addr in &addrs {
            if is_forbidden_ip(addr.ip()) {
                return Err(CatalogError::UnsafeUrl(
                    "Sheet URL resolved to a private, loopback, or link-local IP address"
                        .to_owned(),
                ));
            }
        }
    }

    Ok(addrs)
}

pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        IpAddr::V6(v6) => is_forbidden_ipv6(v6),
    }
}

fn is_forbidden_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        // RFC 6598 CGNAT 100.64.0.0/10
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64)
        // Reserved / benchmarking 198.18.0.0/15, 0.0.0.0/8, 240.0.0.0/4
        || o[0] == 0
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
        || o[0] >= 240
}

fn is_forbidden_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_forbidden_ipv4(v4);
    }
    let segs = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Unique Local Addresses fc00::/7
        || (segs[0] & 0xfe00) == 0xfc00
        // Link-local fe80::/10
        || (segs[0] & 0xffc0) == 0xfe80
        // Documentation 2001:db8::/32
        || (segs[0] == 0x2001 && segs[1] == 0x0db8)
}

/// Validate and normalize a single merchant product payload for Catalog CRUD endpoints.
#[derive(Debug, Clone, Deserialize)]
pub struct ProductInput {
    pub sku: String,
    pub name: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub keywords: String,
    #[serde(default)]
    pub price: Option<f64>,
    #[serde(default)]
    pub currency: String,
    #[serde(default)]
    pub stock: Option<i64>,
    #[serde(default)]
    pub image_url: Option<String>,
    #[serde(default)]
    pub upi_link: Option<String>,
}

pub fn validate_product_input(input: ProductInput) -> Result<Product, CatalogError> {
    let sku = input.sku.trim().to_owned();
    if sku.is_empty() || sku.chars().count() > 64 {
        return Err(CatalogError::Validation(
            "sku is required and must be at most 64 characters".to_owned(),
        ));
    }
    if sku.chars().any(|c| c.is_control() || c == '/' || c == '\\') {
        return Err(CatalogError::Validation(
            "sku cannot contain slashes or control characters".to_owned(),
        ));
    }

    let name = input.name.trim().to_owned();
    if name.is_empty() || name.chars().count() > 140 {
        return Err(CatalogError::Validation(
            "name is required and must be at most 140 characters".to_owned(),
        ));
    }

    let category: String = input.category.trim().chars().take(80).collect();
    let description: String = input.description.trim().chars().take(1000).collect();
    let keywords: String = input.keywords.trim().chars().take(300).collect();

    let price = match input.price {
        Some(v) if !v.is_finite() || v < 0.0 => {
            return Err(CatalogError::Validation(
                "price must be a non-negative number".to_owned(),
            ));
        }
        other => other,
    };

    let currency_raw = input.currency.trim().to_ascii_uppercase();
    let currency = if currency_raw.is_empty() {
        "INR".to_owned()
    } else if currency_raw.len() > 8 || !currency_raw.chars().all(|c| c.is_ascii_alphabetic()) {
        return Err(CatalogError::Validation(
            "currency must be an alphabetic ISO code such as INR or USD".to_owned(),
        ));
    } else {
        currency_raw
    };

    let stock = match input.stock {
        Some(v) if v < 0 => {
            return Err(CatalogError::Validation(
                "stock must be 0 or a positive integer".to_owned(),
            ));
        }
        other => other,
    };

    let image_url = match input.image_url.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(raw) => Some(sanitize_https_url(raw).ok_or_else(|| {
            CatalogError::Validation("image_url must be a valid https:// URL".to_owned())
        })?),
    };

    let upi_link = match input.upi_link.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(raw) => Some(sanitize_payment_link(raw).ok_or_else(|| {
            CatalogError::Validation("upi_link must use upi:// or https:// scheme".to_owned())
        })?),
    };

    Ok(Product {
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
    })
}

/// Export products in official Meta Commerce Manager CSV format:
/// `id,title,description,availability,condition,price,link,image_link,brand`
pub fn export_meta_commerce_csv(
    products: &[Product],
    brand: &str,
    store_base_url: Option<&str>,
) -> Result<String, CatalogError> {
    let mut wtr = csv::Writer::from_writer(Vec::new());
    wtr.write_record([
        "id",
        "title",
        "description",
        "availability",
        "condition",
        "price",
        "link",
        "image_link",
        "brand",
    ])
    .map_err(|e| CatalogError::Parse(e.to_string()))?;

    let clean_brand = neutralize_csv_formula(brand.trim());
    let base = store_base_url
        .map(str::trim)
        .filter(|s| s.starts_with("https://"))
        .unwrap_or("https://autocatalog-whatsapp.onrender.com");

    for (idx, p) in products.iter().enumerate() {
        let id = if p.sku.trim().is_empty() {
            format!("SKU-{}", idx + 1)
        } else {
            p.sku.trim().to_owned()
        };
        let title: String = neutralize_csv_formula(p.name.trim())
            .chars()
            .take(200)
            .collect();
        let desc_raw = if p.description.trim().is_empty() {
            p.name.trim()
        } else {
            p.description.trim()
        };
        let description: String = neutralize_csv_formula(desc_raw)
            .chars()
            .take(5000)
            .collect();
        let availability = if matches!(p.stock, Some(0)) {
            "out of stock"
        } else {
            "in stock"
        };
        let currency = if p.currency.trim().is_empty() {
            "INR".to_owned()
        } else {
            p.currency.trim().to_ascii_uppercase()
        };
        let price = format!("{:.2} {currency}", p.price.unwrap_or(0.0).max(0.0));
        let link = p
            .upi_link
            .as_deref()
            .filter(|u| u.starts_with("https://"))
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                format!(
                    "{}/?sku={}",
                    base.trim_end_matches('/'),
                    url_encode_sku(&id)
                )
            });
        let image_link = p.image_url.as_deref().unwrap_or("");

        wtr.write_record([
            neutralize_csv_formula(&id).as_str(),
            title.as_str(),
            description.as_str(),
            availability,
            "new",
            price.as_str(),
            link.as_str(),
            image_link,
            clean_brand.as_str(),
        ])
        .map_err(|e| CatalogError::Parse(e.to_string()))?;
    }

    let bytes = wtr
        .into_inner()
        .map_err(|e| CatalogError::Parse(e.to_string()))?;
    String::from_utf8(bytes).map_err(|e| CatalogError::Parse(e.to_string()))
}

/// Export products in AutoCatalog Google Sheets CSV schema with explicit `autocatalog_escaped_v1`
/// format marker header so CWE-1236 spreadsheet formula escapes round-trip cleanly without altering
/// literal apostrophes in ordinary third-party CSVs or existing merchant Google Sheets.
pub fn export_sheet_csv(products: &[Product]) -> Result<String, CatalogError> {
    let mut wtr = csv::Writer::from_writer(Vec::new());
    wtr.write_record([
        "sku",
        "name",
        "category",
        "description",
        "keywords",
        "price",
        "currency",
        "stock",
        "image_url",
        "upi_link",
        "autocatalog_escaped_v1",
    ])
    .map_err(|e| CatalogError::Parse(e.to_string()))?;

    for p in products {
        // Preserve lossless numeric precision for re-importable data export (including small
        // decimals such as 0.001 or 1e-7); presentation formatting stays in `formatted_price()`.
        let price_str = p.price.map(|v| v.to_string()).unwrap_or_default();
        let stock_str = p.stock.map(|s| s.to_string()).unwrap_or_default();

        wtr.write_record([
            neutralize_csv_formula(&p.sku).as_str(),
            neutralize_csv_formula(&p.name).as_str(),
            neutralize_csv_formula(&p.category).as_str(),
            neutralize_csv_formula(&p.description).as_str(),
            neutralize_csv_formula(&p.keywords).as_str(),
            price_str.as_str(),
            neutralize_csv_formula(&p.currency).as_str(),
            stock_str.as_str(),
            p.image_url.as_deref().unwrap_or(""),
            p.upi_link.as_deref().unwrap_or(""),
            "",
        ])
        .map_err(|e| CatalogError::Parse(e.to_string()))?;
    }

    let bytes = wtr
        .into_inner()
        .map_err(|e| CatalogError::Parse(e.to_string()))?;
    String::from_utf8(bytes).map_err(|e| CatalogError::Parse(e.to_string()))
}

/// Neutralize spreadsheet formula prefixes (`=`, `+`, `-`, `@`, `\t`, `\r`) to mitigate CWE-1236
/// using a bijective apostrophe-escaping rule: any cell whose leading run of zero or more `'`
/// characters is followed by a formula trigger gets one additional leading `'`. Ordinary cells
/// such as `'90s Tee` are untouched, while `+ABC` exports as `'+ABC` and `'+ABC` exports as
/// `''+ABC`, so `decode_csv_formula_neutralization` restores exact original values on re-import.
fn neutralize_csv_formula(cell: &str) -> String {
    let trimmed = cell.trim();
    if trimmed
        .trim_start_matches('\'')
        .starts_with(['=', '+', '-', '@', '\t', '\r'])
    {
        format!("'{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

/// Exact inverse of `neutralize_csv_formula`: strips one leading `'` ONLY when the remaining
/// string after any further `'` characters begins with a spreadsheet formula trigger.
fn decode_csv_formula_neutralization(cell: &str) -> String {
    let trimmed = cell.trim();
    if let Some(rest) = trimmed.strip_prefix('\'')
        && rest
            .trim_start_matches('\'')
            .starts_with(['=', '+', '-', '@', '\t', '\r'])
    {
        rest.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn url_encode_sku(sku: &str) -> String {
    let mut encoded = String::with_capacity(sku.len());
    for byte in sku.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(*byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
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

    // Only decode CWE-1236 formula escapes when the explicit `autocatalog_escaped_v1` header
    // marker is present so ordinary supplier CSVs and existing Google Sheets retain literal
    // apostrophe-prefixed SKUs (e.g. `'+ABC` alongside `+ABC`) unchanged!
    let decode_formula_escapes = col_idx.contains_key("autocatalog_escaped_v1");
    let maybe_decode = |raw: String| -> String {
        if decode_formula_escapes {
            decode_csv_formula_neutralization(&raw)
        } else {
            raw
        }
    };

    let mut products = Vec::new();
    for result in reader.records() {
        let record = result.map_err(|e| CatalogError::Parse(e.to_string()))?;
        let sku = maybe_decode(get_field(&record, "sku"));
        let name = maybe_decode(get_field(&record, "name"));
        if sku.is_empty() && name.is_empty() {
            continue;
        }

        let category = maybe_decode(get_field(&record, "category"));
        let description = maybe_decode(get_field(&record, "description"));
        let keywords = maybe_decode(get_field(&record, "keywords"));
        let price = parse_price(&get_field(&record, "price"));
        let currency = {
            let c = maybe_decode(get_field(&record, "currency"));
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
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    // Strip optional leading currency prefixes (including dotted `Rs.`) before extracting digits
    // so `Rs. 899` parses as `899.0` rather than `.899`.
    let lower = trimmed.to_ascii_lowercase();
    let stripped = if let Some(rest) = trimmed
        .strip_prefix('₹')
        .or_else(|| trimmed.strip_prefix('$'))
        .or_else(|| trimmed.strip_prefix('€'))
        .or_else(|| trimmed.strip_prefix('£'))
    {
        rest.trim()
    } else if let Some(prefix_len) = ["rs.", "rs", "inr", "usd", "eur", "gbp"]
        .iter()
        .find_map(|p| lower.starts_with(p).then_some(p.len()))
    {
        trimmed[prefix_len..].trim()
    } else {
        trimmed
    };
    // Try direct numeric parsing first (preserving scientific notation like `1e-7` as well as
    // standard decimal values like `.50`, `499.`, and `1,250.50`) before falling back to unit
    // stripping for strings such as `499/-` or `499 rupees`.
    let no_commas = stripped.replace(',', "");
    if let Ok(v) = no_commas.trim().parse::<f64>()
        && v.is_finite()
        && v >= 0.0
    {
        return Some(v);
    }
    let cleaned: String = stripped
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

    #[test]
    fn url_encode_sku_encodes_utf8_bytes_not_codepoints() {
        assert_eq!(url_encode_sku("SKU-101"), "SKU-101");
        assert_eq!(url_encode_sku("café"), "caf%C3%A9");
    }

    #[test]
    fn csv_formula_neutralization_is_cwe1236_safe_and_reversible() {
        let products = vec![
            Product {
                sku: "+ABC".to_owned(),
                name: "=SUM(A1:A2)".to_owned(),
                category: "'90s Retro".to_owned(),
                description: "'+LITERAL".to_owned(),
                keywords: "-tag".to_owned(),
                price: Some(499.0),
                currency: "INR".to_owned(),
                stock: Some(3),
                image_url: None,
                upi_link: None,
            },
            Product {
                sku: "SKU-101".to_owned(),
                name: "Normal Cotton Kurti".to_owned(),
                category: "Apparel".to_owned(),
                description: "Regular description".to_owned(),
                keywords: "kurti".to_owned(),
                price: Some(0.001),
                currency: "INR".to_owned(),
                stock: Some(10),
                image_url: None,
                upi_link: None,
            },
        ];

        let exported = export_sheet_csv(&products).expect("export sheet csv");
        // Spreadsheet formula cells must be prefixed with apostrophe (CWE-1236).
        assert!(exported.contains("'+ABC"));
        assert!(exported.contains("'=SUM(A1:A2)"));
        assert!(exported.contains("''+LITERAL"));

        // Re-importing exported CSV (with explicit `autocatalog_escaped_v1` header) restores exact
        // original SKUs, fields, and sub-cent decimal prices without rounding drift!
        assert!(
            exported
                .lines()
                .next()
                .unwrap()
                .contains("autocatalog_escaped_v1")
        );
        let reimported = parse_catalog_csv(&exported).expect("reimport csv");
        assert_eq!(reimported.len(), 2);
        assert_eq!(reimported[0].sku, "+ABC");
        assert_eq!(reimported[0].name, "=SUM(A1:A2)");
        assert_eq!(reimported[0].category, "'90s Retro");
        assert_eq!(reimported[0].description, "'+LITERAL");
        assert_eq!(reimported[0].keywords, "-tag");
        assert_eq!(reimported[1].sku, "SKU-101");
        assert_eq!(reimported[1].price, Some(0.001));

        // Ordinary CSV / Google Sheets WITHOUT `autocatalog_escaped_v1` MUST preserve literal
        // apostrophe-prefixed SKUs (e.g. `'+ABC` alongside `+ABC`) untouched!
        let ordinary_csv = "sku,name\n+ABC,First\n'+ABC,Second\n";
        let ordinary = parse_catalog_csv(ordinary_csv).expect("ordinary csv");
        assert_eq!(ordinary.len(), 2);
        assert_eq!(ordinary[0].sku, "+ABC");
        assert_eq!(ordinary[1].sku, "'+ABC");

        // Price parser handles compact currency prefixes, small decimals, and scientific notation.
        assert_eq!(parse_price("Rs499"), Some(499.0));
        assert_eq!(parse_price("Rs. 899"), Some(899.0));
        assert_eq!(parse_price("INR1250.50"), Some(1250.5));
        assert_eq!(parse_price(".50"), Some(0.5));
        assert_eq!(parse_price("499."), Some(499.0));
        assert_eq!(parse_price("0.0000001"), Some(1e-7));
        assert_eq!(parse_price("1e-7"), Some(1e-7));
    }
}
