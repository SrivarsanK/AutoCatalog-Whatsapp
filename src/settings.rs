use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;

use crate::ai::{ALLOWED_GEMINI_MODELS, DEFAULT_AI_PERSONA, is_allowed_gemini_model};
use crate::config::{Config, RunMode, SecretString};
use crate::storage::{StateStore, StorageError};
use crate::whatsapp::{ReplyMode, TransportKind};

const KEY_WA_LIVE_MODE: &str = "wa_live_mode";
const KEY_WA_PHONE_ID: &str = "wa_phone_id";
const KEY_WA_TOKEN: &str = "wa_token";
const KEY_WA_APP_SECRET: &str = "wa_app_secret";
const KEY_WA_VERIFY_TOKEN: &str = "wa_verify_token";
const KEY_WA_CATALOG_ID: &str = "wa_catalog_id";
const KEY_WA_API_VERSION: &str = "wa_api_version";
const KEY_SHOP_NAME: &str = "shop_name";
const KEY_SUPPORT_CONTACT: &str = "support_contact";
const KEY_ADMIN_PHONE: &str = "admin_phone";
const KEY_WA_LAST_TEST_STATUS: &str = "wa_last_test_status";
const KEY_WA_LAST_TEST_AT: &str = "wa_last_test_at";

const KEY_AI_ENABLED: &str = "ai_enabled";
const KEY_AI_API_KEY: &str = "ai_api_key";
const KEY_AI_MODEL: &str = "ai_model";
const KEY_AI_PERSONA: &str = "ai_persona";
const KEY_AI_MAX_RECS: &str = "ai_max_recommendations";
const KEY_AI_LAST_STATUS: &str = "ai_last_status";
const KEY_AI_LAST_TESTED_AT: &str = "ai_last_tested_at";
const KEY_AI_LAST_STATUS_FP: &str = "ai_last_status_fingerprint";

const KEY_SHEET_CSV_URL: &str = "sheet_csv_url";
const KEY_SHEET_LAST_SYNC_AT: &str = "sheet_last_sync_at";
const KEY_SHEET_LAST_SYNC_COUNT: &str = "sheet_last_sync_count";

#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("{0}")]
    Validation(String),
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiKeySource {
    Database,
    Env,
    None,
}

#[derive(Debug, Clone)]
pub struct WhatsAppSettingsSnapshot {
    pub live_mode: bool,
    pub phone_id: Option<String>,
    pub wa_token: Option<SecretString>,
    pub app_secret: Option<SecretString>,
    pub verify_token: Option<SecretString>,
    pub catalog_id: Option<String>,
    pub meta_api_version: String,
    pub shop_name: String,
    pub support_contact: Option<String>,
    pub admin_phone: Option<String>,
    pub last_test_status: Option<String>,
    pub last_test_at: Option<i64>,
}

impl WhatsAppSettingsSnapshot {
    pub fn missing_live_fields(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.phone_id.as_deref().is_none_or(|s| s.trim().is_empty()) {
            missing.push("phone_id");
        }
        if self.wa_token.as_ref().is_none_or(SecretString::is_empty) {
            missing.push("wa_token");
        }
        if self.app_secret.as_ref().is_none_or(SecretString::is_empty) {
            missing.push("app_secret");
        }
        if self
            .verify_token
            .as_ref()
            .is_none_or(SecretString::is_empty)
        {
            missing.push("verify_token");
        }
        missing
    }

    /// Credentials strictly required to authenticate signed `POST /webhook` deliveries and
    /// dispatch outbound replies to Meta Cloud API (matching pre-Studio live transport rules for
    /// already-registered webhooks even when `VERIFY_TOKEN` is omitted).
    pub fn has_live_delivery_credentials(&self) -> bool {
        self.phone_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            && self.wa_token.as_ref().is_some_and(|s| !s.is_empty())
            && self.app_secret.as_ref().is_some_and(|s| !s.is_empty())
    }

    pub fn ready_for_live(&self) -> bool {
        self.missing_live_fields().is_empty()
    }

    pub fn effective_transport_kind(&self) -> TransportKind {
        if self.live_mode && self.has_live_delivery_credentials() {
            TransportKind::MetaCloud
        } else {
            TransportKind::DryRun
        }
    }

    pub fn effective_reply_mode(&self) -> ReplyMode {
        match self.catalog_id.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(id) => ReplyMode::NativeMeta {
                catalog_id: id.to_owned(),
            },
            None => ReplyMode::TextCard,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AiSettingsSnapshot {
    pub enabled: bool,
    pub api_key: Option<SecretString>,
    pub api_key_source: ApiKeySource,
    pub model: String,
    pub persona: String,
    pub max_recommendations: usize,
    pub last_status: Option<String>,
    pub last_tested_at: Option<i64>,
}

impl AiSettingsSnapshot {
    pub fn is_active(&self) -> bool {
        self.enabled && self.api_key.as_ref().is_some_and(|k| !k.is_empty())
    }
}

#[derive(Debug, Clone)]
pub struct CatalogSettingsSnapshot {
    pub sheet_csv_url: Option<String>,
    pub env_sheet_configured: bool,
    pub last_sheet_sync_at: Option<i64>,
    pub last_sheet_sync_count: Option<usize>,
}

#[derive(Debug, Clone)]
struct EffectiveState {
    run_mode: RunMode,
    whatsapp_generation: u64,
    env_gemini_key: Option<SecretString>,
    whatsapp: WhatsAppSettingsSnapshot,
    ai: AiSettingsSnapshot,
    catalog: CatalogSettingsSnapshot,
}

#[derive(Debug, Clone, Serialize)]
pub struct WhatsAppSettingsView {
    pub live_mode: bool,
    pub effective_transport: &'static str,
    pub ready_for_live: bool,
    pub missing_fields: Vec<&'static str>,
    pub webhook_path: &'static str,
    pub phone_id: String,
    pub catalog_id: String,
    pub meta_api_version: String,
    pub shop_name: String,
    pub support_contact: String,
    pub admin_phone: String,
    pub wa_token_configured: bool,
    pub wa_token_masked: Option<String>,
    pub app_secret_configured: bool,
    pub app_secret_masked: Option<String>,
    pub verify_token_configured: bool,
    pub verify_token_masked: Option<String>,
    pub last_test_status: Option<String>,
    pub last_test_at: Option<i64>,
    pub persistence_note: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct WhatsAppSettingsPatch {
    pub live_mode: Option<bool>,
    pub phone_id: Option<String>,
    pub wa_token: Option<String>,
    #[serde(default)]
    pub clear_wa_token: bool,
    pub app_secret: Option<String>,
    #[serde(default)]
    pub clear_app_secret: bool,
    pub verify_token: Option<String>,
    #[serde(default)]
    pub clear_verify_token: bool,
    pub catalog_id: Option<String>,
    pub meta_api_version: Option<String>,
    pub shop_name: Option<String>,
    pub support_contact: Option<String>,
    pub admin_phone: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AiSettingsView {
    pub enabled: bool,
    pub active: bool,
    pub model: String,
    pub available_models: &'static [&'static str],
    pub persona: String,
    pub max_recommendations: usize,
    pub api_key_configured: bool,
    pub api_key_masked: Option<String>,
    pub api_key_source: ApiKeySource,
    pub last_status: Option<String>,
    pub last_tested_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AiSettingsPatch {
    pub enabled: Option<bool>,
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: bool,
    pub model: Option<String>,
    pub persona: Option<String>,
    pub max_recommendations: Option<usize>,
}

/// Thread-safe runtime merchant settings hot-reloadable via SQLite `merchant_settings`.
/// All snapshot-persist-publish operations are serialized under `mutation_lock` so concurrent
/// updates or status writes can never overwrite each other in memory or diverge from SQLite.
#[derive(Clone)]
pub struct RuntimeSettings {
    inner: Arc<RwLock<EffectiveState>>,
    mutation_lock: Arc<AsyncMutex<()>>,
    db_path: Arc<str>,
}

impl RuntimeSettings {
    /// Build runtime settings from startup `Config` merged with persisted SQLite `merchant_settings`.
    /// Preserves strict `SIMULATOR_ONLY` startup isolation: stale env `WA_TOKEN`/`PHONE_ID` are
    /// never promoted to live mode unless explicitly enabled and saved in SQLite.
    pub fn load(
        config: &Config,
        storage: &StateStore,
        startup_transport_kind: TransportKind,
    ) -> Result<Self, StorageError> {
        let persisted = storage.get_all_settings_blocking()?;
        Ok(Self::from_config_and_map(
            config,
            startup_transport_kind,
            &persisted,
        ))
    }

    pub fn from_config_only(config: &Config, startup_transport_kind: TransportKind) -> Self {
        Self::from_config_and_map(config, startup_transport_kind, &HashMap::new())
    }

    fn from_config_and_map(
        config: &Config,
        startup_transport_kind: TransportKind,
        persisted: &HashMap<String, String>,
    ) -> Self {
        let persisted_non_empty = |key: &str| -> Option<String> {
            persisted
                .get(key)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };

        // Distinguish an explicitly cleared override (`Some("")` in SQLite) from an absent
        // override (`None`) so clearing a WhatsApp credential survives process restarts.
        let resolve_override = |key: &str, env_fallback: Option<String>| -> Option<String> {
            match persisted.get(key) {
                Some(v) => {
                    let trimmed = v.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                }
                None => env_fallback,
            }
        };

        // SIMULATOR_ONLY permanently rules out live WhatsApp delivery authority.
        let (env_phone_id, env_wa_token) = if config.run_mode == RunMode::SimulatorOnly {
            (None, None)
        } else {
            (config.phone_id.clone(), config.wa_token.clone())
        };

        let phone_id = resolve_override(KEY_WA_PHONE_ID, env_phone_id);
        let wa_token = resolve_override(KEY_WA_TOKEN, env_wa_token.map(|s| s.expose().to_owned()))
            .map(SecretString::new);
        let app_secret = resolve_override(
            KEY_WA_APP_SECRET,
            config.app_secret.as_ref().map(|s| s.expose().to_owned()),
        )
        .map(SecretString::new);
        let verify_token = resolve_override(
            KEY_WA_VERIFY_TOKEN,
            config.verify_token.as_ref().map(|s| s.expose().to_owned()),
        )
        .map(SecretString::new);
        let catalog_id = resolve_override(KEY_WA_CATALOG_ID, config.catalog_id.clone());
        let meta_api_version = persisted_non_empty(KEY_WA_API_VERSION)
            .filter(|v| validate_meta_api_version(v).is_ok())
            .unwrap_or_else(|| config.meta_api_version.clone());
        let shop_name =
            persisted_non_empty(KEY_SHOP_NAME).unwrap_or_else(|| config.shop_name.clone());
        let support_contact = resolve_override(KEY_SUPPORT_CONTACT, config.support_contact.clone());
        let admin_phone = resolve_override(KEY_ADMIN_PHONE, config.admin_phone.clone());

        let explicit_live = persisted
            .get(KEY_WA_LIVE_MODE)
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1"));

        let mut wa = WhatsAppSettingsSnapshot {
            live_mode: if config.run_mode == RunMode::SimulatorOnly {
                false
            } else {
                explicit_live.unwrap_or(startup_transport_kind == TransportKind::MetaCloud)
            },
            phone_id,
            wa_token,
            app_secret,
            verify_token,
            catalog_id,
            meta_api_version,
            shop_name,
            support_contact,
            admin_phone,
            last_test_status: persisted_non_empty(KEY_WA_LAST_TEST_STATUS),
            last_test_at: persisted
                .get(KEY_WA_LAST_TEST_AT)
                .and_then(|s| s.parse::<i64>().ok()),
        };
        if wa.live_mode && !wa.has_live_delivery_credentials() {
            wa.live_mode = false;
        }

        let db_ai_key = persisted_non_empty(KEY_AI_API_KEY).map(SecretString::new);
        let (ai_key, ai_key_source) = match db_ai_key {
            Some(k) => (Some(k), ApiKeySource::Database),
            None => match config.gemini_api_key.clone().filter(|k| !k.is_empty()) {
                Some(k) => (Some(k), ApiKeySource::Env),
                None => (None, ApiKeySource::None),
            },
        };
        let ai_enabled = match persisted.get(KEY_AI_ENABLED) {
            Some(v) => matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1"),
            None => ai_key.is_some(),
        };
        let ai_model = persisted_non_empty(KEY_AI_MODEL)
            .filter(|m| is_allowed_gemini_model(m))
            .unwrap_or_else(|| config.gemini_model.clone());
        let ai_persona =
            persisted_non_empty(KEY_AI_PERSONA).unwrap_or_else(|| DEFAULT_AI_PERSONA.to_owned());
        let ai_max_recs = persisted
            .get(KEY_AI_MAX_RECS)
            .and_then(|s| s.parse::<usize>().ok())
            .map(|n| n.clamp(1, 5))
            .unwrap_or(4);

        let expected_ai_fp = ai_selection_fingerprint(ai_key.as_ref(), &ai_model);
        let stored_ai_fp = persisted_non_empty(KEY_AI_LAST_STATUS_FP);
        let ai_status_matches =
            expected_ai_fp.is_some() && stored_ai_fp.as_deref() == expected_ai_fp.as_deref();
        let (ai_last_status, ai_last_tested_at) = if ai_status_matches {
            (
                persisted_non_empty(KEY_AI_LAST_STATUS),
                persisted
                    .get(KEY_AI_LAST_TESTED_AT)
                    .and_then(|s| s.parse::<i64>().ok()),
            )
        } else {
            (None, None)
        };

        let ai = AiSettingsSnapshot {
            enabled: ai_enabled,
            api_key: ai_key,
            api_key_source: ai_key_source,
            model: ai_model,
            persona: ai_persona,
            max_recommendations: ai_max_recs,
            last_status: ai_last_status,
            last_tested_at: ai_last_tested_at,
        };

        let catalog = CatalogSettingsSnapshot {
            sheet_csv_url: persisted_non_empty(KEY_SHEET_CSV_URL),
            env_sheet_configured: config.sheet_csv_url.is_some(),
            last_sheet_sync_at: persisted
                .get(KEY_SHEET_LAST_SYNC_AT)
                .and_then(|s| s.parse::<i64>().ok()),
            last_sheet_sync_count: persisted
                .get(KEY_SHEET_LAST_SYNC_COUNT)
                .and_then(|s| s.parse::<usize>().ok()),
        };

        Self {
            inner: Arc::new(RwLock::new(EffectiveState {
                run_mode: config.run_mode,
                whatsapp_generation: 1,
                env_gemini_key: config.gemini_api_key.clone(),
                whatsapp: wa,
                ai,
                catalog,
            })),
            mutation_lock: Arc::new(AsyncMutex::new(())),
            db_path: Arc::from(config.db_path.as_str()),
        }
    }

    pub fn run_mode(&self) -> RunMode {
        self.inner
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .run_mode
    }

    pub fn whatsapp_snapshot(&self) -> WhatsAppSettingsSnapshot {
        self.inner
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .whatsapp
            .clone()
    }

    /// Atomically read `run_mode`, monotonic `whatsapp_generation`, and `WhatsAppSettingsSnapshot`
    /// under one read lock so transport and admin alert authority checks never observe a split
    /// across a pause, credential rotation, or ABA owner switch.
    pub fn whatsapp_authority_snapshot_with_gen(&self) -> (RunMode, u64, WhatsAppSettingsSnapshot) {
        let guard = self.inner.read().unwrap_or_else(|p| p.into_inner());
        (
            guard.run_mode,
            guard.whatsapp_generation,
            guard.whatsapp.clone(),
        )
    }

    /// Atomically read `run_mode` and `WhatsAppSettingsSnapshot` under one read lock so callers
    /// evaluating live transport authority + credentials never observe a split across a pause.
    pub fn whatsapp_authority_snapshot(&self) -> (RunMode, WhatsAppSettingsSnapshot) {
        let (run_mode, _, snap) = self.whatsapp_authority_snapshot_with_gen();
        (run_mode, snap)
    }

    pub fn ai_snapshot(&self) -> AiSettingsSnapshot {
        self.inner
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .ai
            .clone()
    }

    pub fn catalog_snapshot(&self) -> CatalogSettingsSnapshot {
        self.inner
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .catalog
            .clone()
    }

    pub fn effective_transport_kind(&self) -> TransportKind {
        let guard = self.inner.read().unwrap_or_else(|p| p.into_inner());
        if guard.run_mode == RunMode::SimulatorOnly {
            return TransportKind::DryRun;
        }
        guard.whatsapp.effective_transport_kind()
    }

    pub fn effective_reply_mode(&self) -> ReplyMode {
        self.whatsapp_snapshot().effective_reply_mode()
    }

    pub fn whatsapp_masked_view(&self) -> WhatsAppSettingsView {
        let snap = self.whatsapp_snapshot();
        let transport = self.effective_transport_kind();
        let missing_fields = snap.missing_live_fields();
        let persistence_note = if self.db_path.starts_with("/tmp/")
            || self.db_path.as_ref() == ":memory:"
        {
            Some(
                "Current SQLite path is ephemeral (/tmp or in-memory). Saved credentials persist while this container is warm; mount a persistent disk for permanent production storage."
                    .to_owned(),
            )
        } else {
            None
        };

        WhatsAppSettingsView {
            live_mode: snap.live_mode,
            effective_transport: transport.as_str(),
            ready_for_live: missing_fields.is_empty(),
            missing_fields,
            webhook_path: "/webhook",
            phone_id: snap.phone_id.unwrap_or_default(),
            catalog_id: snap.catalog_id.unwrap_or_default(),
            meta_api_version: snap.meta_api_version,
            shop_name: snap.shop_name,
            support_contact: snap.support_contact.unwrap_or_default(),
            admin_phone: snap.admin_phone.unwrap_or_default(),
            wa_token_configured: snap.wa_token.as_ref().is_some_and(|s| !s.is_empty()),
            wa_token_masked: snap.wa_token.as_ref().and_then(mask_secret),
            app_secret_configured: snap.app_secret.as_ref().is_some_and(|s| !s.is_empty()),
            app_secret_masked: snap.app_secret.as_ref().and_then(mask_secret),
            verify_token_configured: snap.verify_token.as_ref().is_some_and(|s| !s.is_empty()),
            verify_token_masked: snap.verify_token.as_ref().and_then(mask_secret),
            last_test_status: snap.last_test_status,
            last_test_at: snap.last_test_at,
            persistence_note,
        }
    }

    pub fn ai_masked_view(&self) -> AiSettingsView {
        let snap = self.ai_snapshot();
        let configured = snap.api_key.as_ref().is_some_and(|s| !s.is_empty());
        AiSettingsView {
            enabled: snap.enabled,
            active: snap.enabled && configured,
            model: snap.model,
            available_models: ALLOWED_GEMINI_MODELS,
            persona: snap.persona,
            max_recommendations: snap.max_recommendations,
            api_key_configured: configured,
            api_key_masked: snap.api_key.as_ref().and_then(mask_secret),
            api_key_source: snap.api_key_source,
            last_status: snap.last_status,
            last_tested_at: snap.last_tested_at,
        }
    }

    /// Serialized snapshot-validate-persist-publish flow for WhatsApp settings, with:
    /// - `before_persist`: pre-commit validation/inspection run before SQLite write (side-effect free on error)
    /// - `on_commit`: synchronous post-persist coordinator invoked under `mutation_lock` with a
    ///   `publish` callback so intake recovery fences can be raised BEFORE exposing live settings
    ///   and recovery tasks spawned strictly serialized with subsequent saves.
    pub async fn update_whatsapp_coordinated<T, FPrep, FutPrep, FCommit>(
        &self,
        storage: &StateStore,
        patch: WhatsAppSettingsPatch,
        before_persist: FPrep,
        on_commit: FCommit,
    ) -> Result<(WhatsAppSettingsView, WhatsAppTransition), SettingsError>
    where
        FPrep: FnOnce(&WhatsAppTransition) -> FutPrep,
        FutPrep: std::future::Future<Output = Result<T, SettingsError>>,
        FCommit: FnOnce(&WhatsAppTransition, T, &mut dyn FnMut()),
    {
        let _mutation_guard = self.mutation_lock.lock().await;
        let (run_mode, prev) = {
            let guard = self.inner.read().unwrap_or_else(|p| p.into_inner());
            (guard.run_mode, guard.whatsapp.clone())
        };
        let mut next = prev.clone();
        let mut db_updates: Vec<(String, Option<String>)> = Vec::new();

        if let Some(raw_phone_id) = patch.phone_id {
            let trimmed = raw_phone_id.trim();
            if trimmed.is_empty() {
                next.phone_id = None;
                // Store explicit empty marker so clearing survives restart without restoring env.
                db_updates.push((KEY_WA_PHONE_ID.to_owned(), Some(String::new())));
            } else {
                validate_meta_identifier("phone_id", trimmed)?;
                next.phone_id = Some(trimmed.to_owned());
                db_updates.push((KEY_WA_PHONE_ID.to_owned(), Some(trimmed.to_owned())));
            }
        }

        if patch.clear_wa_token {
            next.wa_token = None;
            db_updates.push((KEY_WA_TOKEN.to_owned(), Some(String::new())));
        } else if let Some(raw_tok) = patch.wa_token {
            let trimmed = raw_tok.trim();
            if !trimmed.is_empty() {
                if trimmed.len() > 1024 {
                    return Err(SettingsError::Validation(
                        "wa_token exceeds maximum length (1024 chars)".to_owned(),
                    ));
                }
                next.wa_token = Some(SecretString::new(trimmed));
                db_updates.push((KEY_WA_TOKEN.to_owned(), Some(trimmed.to_owned())));
            }
        }

        if patch.clear_app_secret {
            next.app_secret = None;
            db_updates.push((KEY_WA_APP_SECRET.to_owned(), Some(String::new())));
        } else if let Some(raw_sec) = patch.app_secret {
            let trimmed = raw_sec.trim();
            if !trimmed.is_empty() {
                if trimmed.len() > 256 {
                    return Err(SettingsError::Validation(
                        "app_secret exceeds maximum length (256 chars)".to_owned(),
                    ));
                }
                next.app_secret = Some(SecretString::new(trimmed));
                db_updates.push((KEY_WA_APP_SECRET.to_owned(), Some(trimmed.to_owned())));
            }
        }

        if patch.clear_verify_token {
            next.verify_token = None;
            db_updates.push((KEY_WA_VERIFY_TOKEN.to_owned(), Some(String::new())));
        } else if let Some(raw_ver) = patch.verify_token {
            let trimmed = raw_ver.trim();
            if !trimmed.is_empty() {
                if trimmed.len() > 256 {
                    return Err(SettingsError::Validation(
                        "verify_token exceeds maximum length (256 chars)".to_owned(),
                    ));
                }
                next.verify_token = Some(SecretString::new(trimmed));
                db_updates.push((KEY_WA_VERIFY_TOKEN.to_owned(), Some(trimmed.to_owned())));
            }
        }

        if let Some(raw_cat) = patch.catalog_id {
            let trimmed = raw_cat.trim();
            if trimmed.is_empty() {
                next.catalog_id = None;
                db_updates.push((KEY_WA_CATALOG_ID.to_owned(), Some(String::new())));
            } else {
                validate_meta_identifier("catalog_id", trimmed)?;
                next.catalog_id = Some(trimmed.to_owned());
                db_updates.push((KEY_WA_CATALOG_ID.to_owned(), Some(trimmed.to_owned())));
            }
        }

        if let Some(raw_ver) = patch.meta_api_version {
            let trimmed = raw_ver.trim();
            if !trimmed.is_empty() {
                validate_meta_api_version(trimmed)?;
                next.meta_api_version = trimmed.to_owned();
                db_updates.push((KEY_WA_API_VERSION.to_owned(), Some(trimmed.to_owned())));
            }
        }

        if let Some(raw_shop) = patch.shop_name {
            let trimmed = raw_shop.trim();
            if !trimmed.is_empty() {
                let bounded: String = trimmed.chars().take(80).collect();
                next.shop_name = bounded.clone();
                db_updates.push((KEY_SHOP_NAME.to_owned(), Some(bounded)));
            }
        }

        if let Some(raw_support) = patch.support_contact {
            let trimmed: String = raw_support.trim().chars().take(80).collect();
            next.support_contact = (!trimmed.is_empty()).then_some(trimmed.clone());
            db_updates.push((KEY_SUPPORT_CONTACT.to_owned(), Some(trimmed)));
        }

        if let Some(raw_admin) = patch.admin_phone {
            let trimmed = raw_admin.trim();
            if trimmed.is_empty() {
                next.admin_phone = None;
                db_updates.push((KEY_ADMIN_PHONE.to_owned(), Some(String::new())));
            } else {
                let normalized = validate_phone_number("admin_phone", trimmed)?;
                next.admin_phone = Some(normalized.clone());
                db_updates.push((KEY_ADMIN_PHONE.to_owned(), Some(normalized)));
            }
        }

        if let Some(requested_live) = patch.live_mode {
            if requested_live {
                if run_mode == RunMode::SimulatorOnly {
                    return Err(SettingsError::Validation(
                        "SIMULATOR_ONLY=true permanently disables live Meta WhatsApp Cloud API delivery; deploy with SIMULATOR_ONLY=false and ADMIN_DASHBOARD_TOKEN to activate live mode."
                            .to_owned(),
                    ));
                }
                if !prev.live_mode {
                    let missing = next.missing_live_fields();
                    if !missing.is_empty() {
                        return Err(SettingsError::Validation(format!(
                            "Cannot enable Live Meta WhatsApp Cloud API mode; missing required field(s): {}",
                            missing.join(", ")
                        )));
                    }
                } else if !next.has_live_delivery_credentials() {
                    let missing = next.missing_live_fields();
                    return Err(SettingsError::Validation(format!(
                        "Cannot keep Live Meta WhatsApp Cloud API mode enabled; missing required field(s): {}",
                        missing.join(", ")
                    )));
                }
            }
            next.live_mode = requested_live;
            db_updates.push((
                KEY_WA_LIVE_MODE.to_owned(),
                Some(if requested_live { "true" } else { "false" }.to_owned()),
            ));
        } else if next.live_mode && !next.has_live_delivery_credentials() {
            // If user cleared a required delivery/signing credential while live mode was active,
            // automatically demote to Simulator Mode fail-closed.
            next.live_mode = false;
            db_updates.push((KEY_WA_LIVE_MODE.to_owned(), Some("false".to_owned())));
        }

        let credentials_changed =
            prev.wa_token != next.wa_token || prev.meta_api_version != next.meta_api_version;
        let transition = WhatsAppTransition {
            prev_live: run_mode != RunMode::SimulatorOnly
                && prev.effective_transport_kind() == TransportKind::MetaCloud,
            prev_phone_id: prev.phone_id.clone(),
            next_live: run_mode != RunMode::SimulatorOnly
                && next.effective_transport_kind() == TransportKind::MetaCloud,
            next_phone_id: next.phone_id.clone(),
            credentials_changed,
        };

        let prep_data = before_persist(&transition).await?;

        storage.set_settings_batch(db_updates).await?;

        let mut next_slot = Some(next);
        let inner = &self.inner;
        let mut publish = || {
            if let Some(val) = next_slot.take() {
                let mut guard = inner.write().unwrap_or_else(|p| p.into_inner());
                guard.whatsapp = val;
                guard.whatsapp_generation = guard.whatsapp_generation.saturating_add(1);
            }
        };
        on_commit(&transition, prep_data, &mut publish);
        publish();

        Ok((self.whatsapp_masked_view(), transition))
    }

    /// Validate, persist to SQLite, and hot-apply WhatsApp Cloud API settings without restart.
    pub async fn update_whatsapp(
        &self,
        storage: &StateStore,
        patch: WhatsAppSettingsPatch,
    ) -> Result<WhatsAppSettingsView, SettingsError> {
        let (view, _) = self
            .update_whatsapp_coordinated(
                storage,
                patch,
                |_| async { Ok(()) },
                |_, (), publish| publish(),
            )
            .await?;
        Ok(view)
    }

    /// Persist `last_test_status` and `last_test_at` ONLY if the tested credential selection
    /// (`phone_id`, `meta_api_version`, `wa_token`) still matches under `mutation_lock`
    /// (deliberately independent of `live_mode` so deliberate tests while automation is paused
    /// still record). Runs lock + identity check + SQLite commit + in-memory publish in a single
    /// cancel-safe spawned task so an HTTP client disconnect after SQLite commit never leaves
    /// in-memory status stale. Returns `Ok(true)` when persisted and `Ok(false)` when superseded.
    pub async fn record_whatsapp_test_if_matching(
        &self,
        storage: &StateStore,
        expected_phone_id: &str,
        expected_api_version: &str,
        expected_wa_token: &SecretString,
        status_summary: String,
    ) -> Result<bool, StorageError> {
        let settings = self.clone();
        let storage_owned = storage.clone();
        let phone_id = expected_phone_id.to_owned();
        let api_version = expected_api_version.to_owned();
        let wa_token = expected_wa_token.clone();

        tokio::spawn(async move {
            let _mutation_guard = settings.mutation_lock.lock().await;
            {
                let guard = settings.inner.read().unwrap_or_else(|p| p.into_inner());
                let still_matches = guard.run_mode != RunMode::SimulatorOnly
                    && guard.whatsapp.phone_id.as_deref() == Some(phone_id.as_str())
                    && guard.whatsapp.meta_api_version == api_version
                    && guard.whatsapp.wa_token.as_ref().is_some_and(|tok| {
                        crate::http::verify_token_constant_time(tok.expose(), wa_token.expose())
                    });
                if !still_matches {
                    return Ok(false);
                }
            }
            let now = unix_now_secs();
            let bounded: String = status_summary.chars().take(240).collect();
            storage_owned
                .set_settings_batch(vec![
                    (KEY_WA_LAST_TEST_STATUS.to_owned(), Some(bounded.clone())),
                    (KEY_WA_LAST_TEST_AT.to_owned(), Some(now.to_string())),
                ])
                .await?;
            let mut guard = settings.inner.write().unwrap_or_else(|p| p.into_inner());
            guard.whatsapp.last_test_status = Some(bounded);
            guard.whatsapp.last_test_at = Some(now);
            Ok(true)
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Validate, persist to SQLite, and hot-apply Gemini AI settings without restart.
    pub async fn update_ai(
        &self,
        storage: &StateStore,
        patch: AiSettingsPatch,
    ) -> Result<AiSettingsView, SettingsError> {
        let _mutation_guard = self.mutation_lock.lock().await;
        let (prev, env_gemini_key) = {
            let guard = self.inner.read().unwrap_or_else(|p| p.into_inner());
            (guard.ai.clone(), guard.env_gemini_key.clone())
        };
        let mut next = prev.clone();
        let mut db_updates: Vec<(String, Option<String>)> = Vec::new();

        if patch.clear_api_key {
            db_updates.push((KEY_AI_API_KEY.to_owned(), None));
            match env_gemini_key.filter(|k| !k.is_empty()) {
                Some(k) => {
                    next.api_key = Some(k);
                    next.api_key_source = ApiKeySource::Env;
                }
                None => {
                    next.api_key = None;
                    next.api_key_source = ApiKeySource::None;
                }
            }
        } else if let Some(ref raw_key) = patch.api_key {
            let trimmed = raw_key.trim();
            if !trimmed.is_empty() {
                if trimmed.len() > 256 {
                    return Err(SettingsError::Validation(
                        "Gemini API key exceeds maximum length (256 chars)".to_owned(),
                    ));
                }
                next.api_key = Some(SecretString::new(trimmed));
                next.api_key_source = ApiKeySource::Database;
                db_updates.push((KEY_AI_API_KEY.to_owned(), Some(trimmed.to_owned())));
            }
        }

        if let Some(raw_model) = patch.model {
            let trimmed = raw_model.trim();
            if !is_allowed_gemini_model(trimmed) {
                return Err(SettingsError::Validation(format!(
                    "Unsupported Gemini model `{trimmed}`. Allowed models: {}",
                    ALLOWED_GEMINI_MODELS.join(", ")
                )));
            }
            next.model = trimmed.to_owned();
            db_updates.push((KEY_AI_MODEL.to_owned(), Some(trimmed.to_owned())));
        }

        if let Some(raw_persona) = patch.persona {
            let trimmed: String = raw_persona.trim().chars().take(400).collect();
            let effective = if trimmed.is_empty() {
                DEFAULT_AI_PERSONA.to_owned()
            } else {
                trimmed
            };
            next.persona = effective.clone();
            db_updates.push((KEY_AI_PERSONA.to_owned(), Some(effective)));
        }

        if let Some(max_recs) = patch.max_recommendations {
            let clamped = max_recs.clamp(1, 5);
            next.max_recommendations = clamped;
            db_updates.push((KEY_AI_MAX_RECS.to_owned(), Some(clamped.to_string())));
        }

        if let Some(enabled) = patch.enabled {
            next.enabled = enabled;
            db_updates.push((
                KEY_AI_ENABLED.to_owned(),
                Some(if enabled { "true" } else { "false" }.to_owned()),
            ));
        } else if patch.clear_api_key || patch.api_key.is_some() {
            // Persist the effective running `enabled` choice alongside key updates so restarting
            // never flips an explicitly disabled or newly keyed disabled instance to enabled.
            db_updates.push((
                KEY_AI_ENABLED.to_owned(),
                Some(if next.enabled { "true" } else { "false" }.to_owned()),
            ));
        }

        if prev.api_key != next.api_key || prev.model != next.model {
            next.last_status = None;
            next.last_tested_at = None;
            db_updates.push((KEY_AI_LAST_STATUS.to_owned(), None));
            db_updates.push((KEY_AI_LAST_TESTED_AT.to_owned(), None));
            db_updates.push((KEY_AI_LAST_STATUS_FP.to_owned(), None));
        }

        storage.set_settings_batch(db_updates).await?;

        {
            let mut guard = self.inner.write().unwrap_or_else(|p| p.into_inner());
            guard.ai = next;
        }

        Ok(self.ai_masked_view())
    }

    /// Persist `ai_last_status` and `ai_last_tested_at` ONLY if the tested Gemini API key and
    /// model still match under `mutation_lock`. Executes lock + identity check + SQLite commit +
    /// in-memory publication inside a single cancel-safe spawned task so an HTTP client disconnect
    /// after SQLite commit never leaves in-memory AI status stale. Returns `Ok(true)` when
    /// persisted and `Ok(false)` when superseded by an intervening AI key or model change.
    pub async fn record_ai_status_if_matching(
        &self,
        storage: &StateStore,
        expected_api_key: &SecretString,
        expected_model: &str,
        status_summary: String,
    ) -> Result<bool, StorageError> {
        let settings = self.clone();
        let storage_owned = storage.clone();
        let api_key = expected_api_key.clone();
        let model = expected_model.to_owned();

        tokio::spawn(async move {
            let _mutation_guard = settings.mutation_lock.lock().await;
            {
                let guard = settings.inner.read().unwrap_or_else(|p| p.into_inner());
                let still_matches = guard.ai.model == model
                    && guard.ai.api_key.as_ref().is_some_and(|k| {
                        crate::http::verify_token_constant_time(k.expose(), api_key.expose())
                    });
                if !still_matches {
                    return Ok(false);
                }
            }
            let now = unix_now_secs();
            let bounded: String = status_summary.chars().take(240).collect();
            let fp = ai_selection_fingerprint(Some(&api_key), &model);
            storage_owned
                .set_settings_batch(vec![
                    (KEY_AI_LAST_STATUS.to_owned(), Some(bounded.clone())),
                    (KEY_AI_LAST_TESTED_AT.to_owned(), Some(now.to_string())),
                    (KEY_AI_LAST_STATUS_FP.to_owned(), fp),
                ])
                .await?;
            let mut guard = settings.inner.write().unwrap_or_else(|p| p.into_inner());
            guard.ai.last_status = Some(bounded);
            guard.ai.last_tested_at = Some(now);
            Ok(true)
        })
        .await
        .map_err(|e| StorageError::Worker(e.to_string()))?
    }

    /// Update in-memory catalog sync metadata after SQLite has atomically committed both
    /// the replacement catalog rows and `sheet_csv_url`/`sheet_last_sync_*` keys.
    pub async fn publish_sheet_sync_metadata(
        &self,
        sheet_url: Option<String>,
        item_count: usize,
        synced_at: i64,
    ) {
        let _mutation_guard = self.mutation_lock.lock().await;
        let mut guard = self.inner.write().unwrap_or_else(|p| p.into_inner());
        if let Some(url) = sheet_url {
            guard.catalog.sheet_csv_url = Some(url);
        }
        guard.catalog.last_sheet_sync_at = Some(synced_at);
        guard.catalog.last_sheet_sync_count = Some(item_count);
    }
}

#[derive(Debug, Clone)]
pub struct WhatsAppTransition {
    pub prev_live: bool,
    pub prev_phone_id: Option<String>,
    pub next_live: bool,
    pub next_phone_id: Option<String>,
    pub credentials_changed: bool,
}

/// Mask any secret for safe read-only API responses; never exposes short secrets or full tokens.
pub fn mask_secret(secret: &SecretString) -> Option<String> {
    let raw = secret.expose().trim();
    if raw.is_empty() {
        return None;
    }
    let chars: Vec<char> = raw.chars().collect();
    if chars.len() >= 8 {
        let suffix: String = chars[chars.len() - 4..].iter().collect();
        Some(format!("••••••{suffix}"))
    } else {
        Some("••••••".to_owned())
    }
}

pub fn validate_meta_identifier(field: &str, value: &str) -> Result<(), SettingsError> {
    if value.is_empty() || value.len() > 64 {
        return Err(SettingsError::Validation(format!(
            "{field} must be between 1 and 64 characters"
        )));
    }
    if !value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(SettingsError::Validation(format!(
            "{field} may contain only ASCII letters, digits, '-' and '_'"
        )));
    }
    Ok(())
}

pub fn validate_meta_api_version(version: &str) -> Result<(), SettingsError> {
    let Some(rest) = version.strip_prefix('v') else {
        return Err(SettingsError::Validation(
            "meta_api_version must look like v22.0".to_owned(),
        ));
    };
    let mut parts = rest.split('.');
    let major = parts.next().unwrap_or("");
    let minor = parts.next().unwrap_or("");
    let extra = parts.next();
    let valid = extra.is_none()
        && (1..=2).contains(&major.len())
        && (1..=2).contains(&minor.len())
        && major.chars().all(|c| c.is_ascii_digit())
        && minor.chars().all(|c| c.is_ascii_digit());
    if !valid {
        return Err(SettingsError::Validation(
            "meta_api_version must match format v<major>.<minor> (for example v22.0)".to_owned(),
        ));
    }
    Ok(())
}

pub fn validate_phone_number(field: &str, raw: &str) -> Result<String, SettingsError> {
    let digits: String = raw
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '+' | '(' | ')'))
        .collect();
    if !(7..=15).contains(&digits.len()) || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err(SettingsError::Validation(format!(
            "{field} must be a valid international phone number (7 to 15 digits, e.g. 919876543210)"
        )));
    }
    Ok(digits)
}

fn ai_selection_fingerprint(api_key: Option<&SecretString>, model: &str) -> Option<String> {
    let key = api_key
        .map(|k| k.expose().trim())
        .filter(|k| !k.is_empty())?;
    let mut hasher = Sha256::new();
    hasher.update(model.as_bytes());
    hasher.update(b"\0");
    hasher.update(key.as_bytes());
    Some(hex::encode(hasher.finalize()))
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_secret_never_reveals_short_or_full_secrets() {
        assert_eq!(mask_secret(&SecretString::new("")), None);
        assert_eq!(
            mask_secret(&SecretString::new("abc123")),
            Some("••••••".to_owned())
        );
        assert_eq!(
            mask_secret(&SecretString::new("sample_token_1234wxyz")),
            Some("••••••wxyz".to_owned())
        );
    }

    #[test]
    fn validators_reject_path_traversal_and_bad_versions() {
        assert!(validate_meta_identifier("phone_id", "1234567890").is_ok());
        assert!(validate_meta_identifier("phone_id", "../evil").is_err());
        assert!(validate_meta_api_version("v22.0").is_ok());
        assert!(validate_meta_api_version("v22.0/../../foo").is_err());
        assert_eq!(
            validate_phone_number("to", "+91 98765-43210").expect("valid phone"),
            "919876543210"
        );
        assert!(validate_phone_number("to", "123").is_err());
    }

    #[tokio::test]
    async fn inherited_production_live_credentials_without_verify_token_stay_meta_cloud() {
        let mut cfg = Config::from_lookup(|k| match k {
            "SIMULATOR_ONLY" => Some("true".to_owned()),
            _ => None,
        })
        .expect("base config");
        cfg.run_mode = RunMode::Production;
        cfg.phone_id = Some("100999".to_owned());
        cfg.wa_token = Some(SecretString::new("test-wa-token"));
        cfg.app_secret = Some(SecretString::new("test-app-secret"));
        cfg.verify_token = None;

        let settings = RuntimeSettings::from_config_only(&cfg, TransportKind::MetaCloud);
        assert_eq!(
            settings.effective_transport_kind(),
            TransportKind::MetaCloud
        );
        let (_, gen1, snap) = settings.whatsapp_authority_snapshot_with_gen();
        assert!(snap.live_mode);
        assert!(snap.has_live_delivery_credentials());
        assert!(!snap.ready_for_live());

        // Pausing live mode bumps generation; activating live mode via Studio from paused
        // still enforces verify_token for new activations.
        let storage = StateStore::open(":memory:").expect("sqlite");
        settings
            .update_whatsapp(
                &storage,
                WhatsAppSettingsPatch {
                    live_mode: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect("pause ok");
        let (_, gen2, paused_snap) = settings.whatsapp_authority_snapshot_with_gen();
        assert!(gen2 > gen1);
        assert!(!paused_snap.live_mode);

        let reactivate = settings
            .update_whatsapp(
                &storage,
                WhatsAppSettingsPatch {
                    live_mode: Some(true),
                    ..Default::default()
                },
            )
            .await;
        assert!(
            matches!(reactivate, Err(SettingsError::Validation(_))),
            "fresh Studio activation from paused must still require verify_token"
        );
    }
}
