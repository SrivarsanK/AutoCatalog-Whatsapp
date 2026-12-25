use std::fmt;

use thiserror::Error;

/// Redacted secret wrapper so tokens/secrets can never leak into `Debug` logs.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.trim().is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    Production,
    SimulatorOnly,
}

impl RunMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Production => "production",
            Self::SimulatorOnly => "simulator_only",
        }
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error(
        "missing or empty required environment variable `{0}` (set SIMULATOR_ONLY=true for local demo without Meta credentials)"
    )]
    MissingRequired(&'static str),
    #[error("invalid value for `{key}`: {reason}")]
    InvalidValue { key: &'static str, reason: String },
}

#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub run_mode: RunMode,
    pub simulator_enabled: bool,
    pub allow_dry_run_transport: bool,
    pub app_secret: Option<SecretString>,
    pub verify_token: Option<SecretString>,
    pub wa_token: Option<SecretString>,
    pub phone_id: Option<String>,
    pub catalog_id: Option<String>,
    pub meta_api_base: String,
    pub meta_api_version: String,
    pub sheet_csv_url: Option<String>,
    pub allow_insecure_sheet_url: bool,
    pub cache_ttl_secs: u64,
    pub shop_name: String,
    pub support_contact: Option<String>,
    pub admin_phone: Option<String>,
    pub admin_dashboard_token: Option<SecretString>,
    pub gemini_api_key: Option<SecretString>,
    pub gemini_api_base: String,
    pub gemini_model: String,
    pub db_path: String,
    pub sender_rate_limit_per_min: u32,
    pub simulator_rate_limit_per_min: u32,
    pub webhook_ingress_rate_limit_per_min: u32,
    pub webhook_auth_fail_limit_per_min: u32,
    pub trust_proxy_headers: bool,
    pub client_ip_header: Option<String>,
    pub max_webhook_concurrency: usize,
    pub max_pending_inbox_messages: usize,
    pub max_pending_per_sender: usize,
}

impl Config {
    /// Load configuration from process environment variables.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Parse and validate configuration from any key-value lookup source.
    pub fn from_lookup<F>(lookup: F) -> Result<Self, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let get_trimmed = |key: &str| -> Option<String> {
            lookup(key)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };

        let run_mode = match get_trimmed("SIMULATOR_ONLY")
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("true" | "1" | "yes") => RunMode::SimulatorOnly,
            _ => RunMode::Production,
        };

        let simulator_enabled = match get_trimmed("SIMULATOR_ENABLED")
            .as_deref()
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("true" | "1" | "yes") => true,
            Some("false" | "0" | "no") => false,
            _ => run_mode == RunMode::SimulatorOnly,
        };

        let allow_dry_run_transport = run_mode == RunMode::SimulatorOnly
            || matches!(
                get_trimmed("ALLOW_DRY_RUN_TRANSPORT")
                    .as_deref()
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("true" | "1" | "yes")
            );

        let allow_insecure_meta_base = matches!(
            get_trimmed("ALLOW_INSECURE_META_API_BASE")
                .as_deref()
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("true" | "1" | "yes")
        );

        let allow_insecure_gemini_base = matches!(
            get_trimmed("ALLOW_INSECURE_GEMINI_API_BASE")
                .as_deref()
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("true" | "1" | "yes")
        );

        let allow_insecure_sheet_url = matches!(
            get_trimmed("ALLOW_INSECURE_SHEET_URL")
                .as_deref()
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("true" | "1" | "yes")
        );

        let app_secret = get_trimmed("APP_SECRET").map(SecretString::new);
        let verify_token = get_trimmed("VERIFY_TOKEN").map(SecretString::new);
        let wa_token = get_trimmed("WA_TOKEN").map(SecretString::new);
        let phone_id = get_trimmed("PHONE_ID");
        let admin_dashboard_token = get_trimmed("ADMIN_DASHBOARD_TOKEN").map(SecretString::new);
        let gemini_api_key = get_trimmed("GEMINI_API_KEY").map(SecretString::new);

        if run_mode == RunMode::Production {
            if app_secret.as_ref().is_none_or(SecretString::is_empty) {
                return Err(ConfigError::MissingRequired("APP_SECRET"));
            }
            if verify_token.as_ref().is_none_or(SecretString::is_empty) {
                return Err(ConfigError::MissingRequired("VERIFY_TOKEN"));
            }
            if !allow_dry_run_transport {
                if wa_token.as_ref().is_none_or(SecretString::is_empty) {
                    return Err(ConfigError::MissingRequired("WA_TOKEN"));
                }
                if phone_id.is_none() {
                    return Err(ConfigError::MissingRequired("PHONE_ID"));
                }
            }
        }

        let port = match get_trimmed("PORT") {
            Some(raw) => raw.parse::<u16>().map_err(|e| ConfigError::InvalidValue {
                key: "PORT",
                reason: e.to_string(),
            })?,
            None => 3000,
        };

        let cache_ttl_secs = parse_u64(&get_trimmed, "CATALOG_CACHE_TTL_SECS", 300)?.max(1);
        let sender_rate_limit_per_min =
            parse_u32(&get_trimmed, "SENDER_RATE_LIMIT_PER_MIN", 20)?.max(1);
        let simulator_rate_limit_per_min =
            parse_u32(&get_trimmed, "SIMULATOR_RATE_LIMIT_PER_MIN", 60)?.max(1);
        let webhook_ingress_rate_limit_per_min =
            parse_u32(&get_trimmed, "WEBHOOK_INGRESS_RATE_LIMIT_PER_MIN", 600)?.max(1);
        let webhook_auth_fail_limit_per_min =
            parse_u32(&get_trimmed, "WEBHOOK_AUTH_FAIL_LIMIT_PER_MIN", 30)?.max(1);
        let trust_proxy_headers = matches!(
            get_trimmed("TRUST_PROXY_HEADERS")
                .as_deref()
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("true" | "1" | "yes")
        );
        let client_ip_header = match get_trimmed("CLIENT_IP_HEADER") {
            Some(raw) => {
                let normalized = raw.to_ascii_lowercase();
                axum::http::header::HeaderName::from_bytes(normalized.as_bytes()).map_err(|e| {
                    ConfigError::InvalidValue {
                        key: "CLIENT_IP_HEADER",
                        reason: e.to_string(),
                    }
                })?;
                Some(normalized)
            }
            None => None,
        };
        let max_webhook_concurrency =
            parse_usize(&get_trimmed, "MAX_WEBHOOK_CONCURRENCY", 32)?.clamp(1, 256);
        let max_pending_inbox_messages =
            parse_usize(&get_trimmed, "MAX_PENDING_INBOX_MESSAGES", 1_000)?.clamp(1, 50_000);
        let max_pending_per_sender = parse_usize(&get_trimmed, "MAX_PENDING_PER_SENDER", 32)?
            .clamp(1, max_pending_inbox_messages);

        let meta_api_base = get_trimmed("META_API_BASE")
            .unwrap_or_else(|| "https://graph.facebook.com".to_owned())
            .trim_end_matches('/')
            .to_owned();
        validate_meta_api_base(&meta_api_base, run_mode, allow_insecure_meta_base)?;

        let meta_api_version = get_trimmed("META_API_VERSION")
            .or_else(|| get_trimmed("META_GRAPH_VERSION"))
            .unwrap_or_else(|| "v22.0".to_owned());

        let gemini_api_base = get_trimmed("GEMINI_API_BASE")
            .unwrap_or_else(|| "https://generativelanguage.googleapis.com".to_owned())
            .trim_end_matches('/')
            .to_owned();
        validate_https_api_base(
            &gemini_api_base,
            "GEMINI_API_BASE",
            run_mode,
            allow_insecure_gemini_base,
        )?;

        let gemini_model =
            get_trimmed("GEMINI_MODEL").unwrap_or_else(|| "gemini-2.5-flash".to_owned());
        if !crate::ai::is_allowed_gemini_model(&gemini_model) {
            return Err(ConfigError::InvalidValue {
                key: "GEMINI_MODEL",
                reason: format!(
                    "unsupported model `{gemini_model}` (allowed: {})",
                    crate::ai::ALLOWED_GEMINI_MODELS.join(", ")
                ),
            });
        }

        let sheet_csv_url = get_trimmed("SHEET_CSV_URL");
        if let Some(ref raw_url) = sheet_csv_url {
            let parsed = url::Url::parse(raw_url).map_err(|e| ConfigError::InvalidValue {
                key: "SHEET_CSV_URL",
                reason: e.to_string(),
            })?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(ConfigError::InvalidValue {
                    key: "SHEET_CSV_URL",
                    reason: "must use http or https scheme".to_owned(),
                });
            }
        }

        Ok(Self {
            host: get_trimmed("HOST").unwrap_or_else(|| "0.0.0.0".to_owned()),
            port,
            run_mode,
            simulator_enabled,
            allow_dry_run_transport,
            app_secret,
            verify_token,
            wa_token,
            phone_id,
            catalog_id: get_trimmed("CATALOG_ID"),
            meta_api_base,
            meta_api_version,
            sheet_csv_url,
            allow_insecure_sheet_url,
            cache_ttl_secs,
            shop_name: get_trimmed("SHOP_NAME").unwrap_or_else(|| "AutoCatalog Store".to_owned()),
            support_contact: get_trimmed("SUPPORT_CONTACT"),
            admin_phone: get_trimmed("ADMIN_PHONE"),
            admin_dashboard_token,
            gemini_api_key,
            gemini_api_base,
            gemini_model,
            db_path: get_trimmed("DB_PATH").unwrap_or_else(|| "autocatalog.db".to_owned()),
            sender_rate_limit_per_min,
            simulator_rate_limit_per_min,
            webhook_ingress_rate_limit_per_min,
            webhook_auth_fail_limit_per_min,
            trust_proxy_headers,
            client_ip_header,
            max_webhook_concurrency,
            max_pending_inbox_messages,
            max_pending_per_sender,
        })
    }

    pub fn has_native_catalog(&self) -> bool {
        self.catalog_id.is_some()
    }

    pub fn has_live_transport_credentials(&self) -> bool {
        self.wa_token.as_ref().is_some_and(|t| !t.is_empty()) && self.phone_id.is_some()
    }
}

fn validate_meta_api_base(
    raw_url: &str,
    run_mode: RunMode,
    allow_insecure_meta_base: bool,
) -> Result<(), ConfigError> {
    validate_https_api_base(raw_url, "META_API_BASE", run_mode, allow_insecure_meta_base)
}

fn validate_https_api_base(
    raw_url: &str,
    key: &'static str,
    run_mode: RunMode,
    allow_insecure: bool,
) -> Result<(), ConfigError> {
    let parsed = url::Url::parse(raw_url).map_err(|e| ConfigError::InvalidValue {
        key,
        reason: e.to_string(),
    })?;

    match parsed.scheme() {
        "https" => Ok(()),
        "http" if allow_insecure || run_mode == RunMode::SimulatorOnly => Ok(()),
        "http" => Err(ConfigError::InvalidValue {
            key,
            reason: format!(
                "must use https scheme in production (set ALLOW_INSECURE_{key}=true only for local testing)"
            ),
        }),
        _ => Err(ConfigError::InvalidValue {
            key,
            reason: "must use https scheme".to_owned(),
        }),
    }
}

fn parse_u64(
    get: &impl Fn(&str) -> Option<String>,
    key: &'static str,
    default: u64,
) -> Result<u64, ConfigError> {
    match get(key) {
        Some(raw) => raw.parse::<u64>().map_err(|e| ConfigError::InvalidValue {
            key,
            reason: e.to_string(),
        }),
        None => Ok(default),
    }
}

fn parse_u32(
    get: &impl Fn(&str) -> Option<String>,
    key: &'static str,
    default: u32,
) -> Result<u32, ConfigError> {
    match get(key) {
        Some(raw) => raw.parse::<u32>().map_err(|e| ConfigError::InvalidValue {
            key,
            reason: e.to_string(),
        }),
        None => Ok(default),
    }
}

fn parse_usize(
    get: &impl Fn(&str) -> Option<String>,
    key: &'static str,
    default: usize,
) -> Result<usize, ConfigError> {
    match get(key) {
        Some(raw) => raw.parse::<usize>().map_err(|e| ConfigError::InvalidValue {
            key,
            reason: e.to_string(),
        }),
        None => Ok(default),
    }
}
