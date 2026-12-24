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
        "missing or empty required environment variable `{0}` (set SIMULATOR_ONLY=true for local demo without Meta webhook credentials)"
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
    pub app_secret: Option<SecretString>,
    pub verify_token: Option<SecretString>,
    pub wa_token: Option<SecretString>,
    pub phone_id: Option<String>,
    pub catalog_id: Option<String>,
    pub meta_api_base: String,
    pub meta_api_version: String,
    pub sheet_csv_url: Option<String>,
    pub cache_ttl_secs: u64,
    pub shop_name: String,
    pub support_contact: Option<String>,
    pub admin_phone: Option<String>,
    pub db_path: String,
    pub sender_rate_limit_per_min: u32,
    pub simulator_rate_limit_per_min: u32,
    pub max_webhook_concurrency: usize,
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

        let simulator_enabled = !matches!(
            get_trimmed("SIMULATOR_ENABLED")
                .as_deref()
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("false" | "0" | "no")
        );

        let app_secret = get_trimmed("APP_SECRET").map(SecretString::new);
        let verify_token = get_trimmed("VERIFY_TOKEN").map(SecretString::new);

        if run_mode == RunMode::Production {
            if app_secret.as_ref().is_none_or(SecretString::is_empty) {
                return Err(ConfigError::MissingRequired("APP_SECRET"));
            }
            if verify_token.as_ref().is_none_or(SecretString::is_empty) {
                return Err(ConfigError::MissingRequired("VERIFY_TOKEN"));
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
        let max_webhook_concurrency =
            parse_usize(&get_trimmed, "MAX_WEBHOOK_CONCURRENCY", 32)?.clamp(1, 256);

        let meta_api_base = get_trimmed("META_API_BASE")
            .unwrap_or_else(|| "https://graph.facebook.com".to_owned())
            .trim_end_matches('/')
            .to_owned();

        let meta_api_version = get_trimmed("META_API_VERSION")
            .or_else(|| get_trimmed("META_GRAPH_VERSION"))
            .unwrap_or_else(|| "v22.0".to_owned());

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
            app_secret,
            verify_token,
            wa_token: get_trimmed("WA_TOKEN").map(SecretString::new),
            phone_id: get_trimmed("PHONE_ID"),
            catalog_id: get_trimmed("CATALOG_ID"),
            meta_api_base,
            meta_api_version,
            sheet_csv_url,
            cache_ttl_secs,
            shop_name: get_trimmed("SHOP_NAME").unwrap_or_else(|| "AutoCatalog Store".to_owned()),
            support_contact: get_trimmed("SUPPORT_CONTACT"),
            admin_phone: get_trimmed("ADMIN_PHONE"),
            db_path: get_trimmed("DB_PATH").unwrap_or_else(|| "autocatalog.db".to_owned()),
            sender_rate_limit_per_min,
            simulator_rate_limit_per_min,
            max_webhook_concurrency,
        })
    }

    pub fn has_native_catalog(&self) -> bool {
        self.catalog_id.is_some()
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
