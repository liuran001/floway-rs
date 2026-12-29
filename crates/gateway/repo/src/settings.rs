//! Deployment settings: site settings, client settings overrides and the web
//! search configuration. Port of `SqlSiteSettingsRepo`,
//! `SqlClientSettingsRepo` and `SqlWebSearchConfigRepo` in
//! `gateway/repo/src/sql.ts`.

use floway_gateway_contracts::client_settings::{
    ClientSettingsLayers, ClientSettingsOverrideScope, ClientSettingsOverrides, ResolvedClientSettings,
    parse_stored_client_settings_overrides, resolve_client_settings, serialize_client_settings_overrides,
};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ctx::Ctx;

/// `RequestLogSettings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestLogSettings {
    pub enabled: bool,
    /// `None` = retain forever; a positive integer = days.
    pub retention_days: Option<i64>,
    pub record_ip: bool,
    pub user_max_range_days: i64,
    pub user_export_enabled: bool,
}

/// `DEFAULT_REQUEST_LOG_SETTINGS`.
impl Default for RequestLogSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: None,
            record_ip: true,
            user_max_range_days: 90,
            user_export_enabled: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteSettings {
    /// `None` = the deployment has not chosen a name; the dashboard renders
    /// its built-in default.
    pub site_name: Option<String>,
    pub announcement: Option<String>,
    pub request_logs: RequestLogSettings,
}

const SITE_SETTINGS_CACHE_TTL_MS: i64 = 5_000;

/// The process-wide site settings cache (`SqlSiteSettingsRepo.cached`).
#[derive(Debug, Default)]
pub struct SiteSettingsCache(std::sync::Mutex<KnownSettings>);

#[derive(Debug, Default)]
struct KnownSettings {
    /// How often settings were saved. What was read before the last time is
    /// not kept.
    saves: u64,
    value: Option<(i64, SiteSettings)>,
}

impl SiteSettingsCache {
    fn get(&self, now: i64) -> Option<SiteSettings> {
        let cached = self.known();
        let fresh = cached.value.as_ref().filter(|(expires_at, _)| *expires_at > now);
        fresh.map(|(_, value)| value.clone())
    }

    fn known(&self) -> std::sync::MutexGuard<'_, KnownSettings> {
        self.0.lock().expect("site settings cache poisoned")
    }

    /// Keeps what was read since there were `saves`.
    fn keep(&self, saves: u64, expires_at: i64, value: SiteSettings) {
        let mut known = self.known();
        if known.saves == saves {
            known.value = Some((expires_at, value));
        }
    }

    fn set(&self, expires_at: i64, value: SiteSettings) {
        let mut known = self.known();
        known.saves += 1;
        known.value = Some((expires_at, value));
    }
}

pub struct SiteSettingsRepo<'c>(pub(crate) Ctx<'c>);

impl SiteSettingsRepo<'_> {
    pub fn get(&self) -> anyhow::Result<SiteSettings> {
        let now = self.0.now_ms();
        if let Some(value) = self.0.state.site_settings.get(now) {
            return Ok(value);
        }
        let saves = self.0.state.site_settings.known().saves;
        let value = self
            .0
            .first(
                "SELECT
           site_name,
           announcement,
           request_log_enabled,
           request_log_retention_days,
           request_log_record_ip,
           request_log_user_max_range_days,
           request_log_user_export_enabled
         FROM site_settings
         WHERE id = 1",
                [],
                |row| {
                    Ok(SiteSettings {
                        site_name: row.get("site_name")?,
                        announcement: row.get("announcement")?,
                        request_logs: RequestLogSettings {
                            enabled: row.get::<_, i64>("request_log_enabled")? == 1,
                            retention_days: row.get("request_log_retention_days")?,
                            record_ip: row.get::<_, i64>("request_log_record_ip")? == 1,
                            user_max_range_days: row.get("request_log_user_max_range_days")?,
                            user_export_enabled: row.get::<_, i64>("request_log_user_export_enabled")? == 1,
                        },
                    })
                },
            )?
            .ok_or_else(|| anyhow::anyhow!("site_settings singleton row missing"))?;
        self.0
            .state
            .site_settings
            .keep(saves, now + SITE_SETTINGS_CACHE_TTL_MS, value.clone());
        Ok(value)
    }

    pub fn save(&self, settings: &SiteSettings) -> anyhow::Result<()> {
        self.0.run(
            "UPDATE site_settings
         SET site_name = ?,
             announcement = ?,
             request_log_enabled = ?,
             request_log_retention_days = ?,
             request_log_record_ip = ?,
             request_log_user_max_range_days = ?,
             request_log_user_export_enabled = ?,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = 1",
            params![
                settings.site_name,
                settings.announcement,
                i64::from(settings.request_logs.enabled),
                settings.request_logs.retention_days,
                i64::from(settings.request_logs.record_ip),
                settings.request_logs.user_max_range_days,
                i64::from(settings.request_logs.user_export_enabled),
            ],
        )?;
        self.0
            .state
            .site_settings
            .set(self.0.now_ms() + SITE_SETTINGS_CACHE_TTL_MS, settings.clone());
        Ok(())
    }
}

/// The three layers `getEffectiveLayers` reads for one request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct EffectiveClientSettingsLayers {
    pub global: ClientSettingsOverrides,
    pub user: ClientSettingsOverrides,
    pub key: ClientSettingsOverrides,
}

impl EffectiveClientSettingsLayers {
    /// `resolveClientSettings` of these layers.
    pub fn resolve(self) -> ResolvedClientSettings {
        resolve_client_settings(&ClientSettingsLayers {
            global: Some(self.global),
            user: Some(self.user),
            key: Some(self.key),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientSettingsRecord {
    pub scope: ClientSettingsOverrideScope,
    pub scope_id: String,
    pub settings: ClientSettingsOverrides,
}

fn context(scope: &str, scope_id: &str) -> String {
    format!("client_settings.{scope}:{scope_id}")
}

pub struct ClientSettingsRepo<'c>(pub(crate) Ctx<'c>);

impl ClientSettingsRepo<'_> {
    pub fn get(&self, scope: ClientSettingsOverrideScope, scope_id: &str) -> anyhow::Result<ClientSettingsOverrides> {
        let row = self.0.first(
            "SELECT settings_json FROM client_settings WHERE scope = ? AND scope_id = ?",
            [scope.as_str(), scope_id],
            |row| row.get::<_, String>("settings_json"),
        )?;
        Ok(match row {
            None => ClientSettingsOverrides::default(),
            Some(raw) => parse_stored_client_settings_overrides(&raw, &context(scope.as_str(), scope_id))?,
        })
    }

    pub fn get_effective_layers(
        &self,
        user_id: i64,
        api_key_id: &str,
    ) -> anyhow::Result<EffectiveClientSettingsLayers> {
        let rows = self.0.all(
            "SELECT scope, scope_id, settings_json
         FROM client_settings
         WHERE (scope = 'global' AND scope_id = 'global')
            OR (scope = 'user' AND scope_id = ?)
            OR (scope = 'key' AND scope_id = ?)",
            params![user_id.to_string(), api_key_id],
            |row| {
                Ok((
                    row.get::<_, String>("scope")?,
                    row.get::<_, String>("scope_id")?,
                    row.get::<_, String>("settings_json")?,
                ))
            },
        )?;
        let mut layers = EffectiveClientSettingsLayers::default();
        for (scope, scope_id, raw) in rows {
            let parsed = parse_stored_client_settings_overrides(&raw, &context(&scope, &scope_id))?;
            match scope.as_str() {
                "global" => layers.global = parsed,
                "user" => layers.user = parsed,
                _ => layers.key = parsed,
            }
        }
        Ok(layers)
    }

    /// Overrides by scope id, in row order (a JavaScript `Map`).
    pub fn list_by_scope(
        &self,
        scope: ClientSettingsOverrideScope,
        scope_ids: &[String],
    ) -> anyhow::Result<Vec<(String, ClientSettingsOverrides)>> {
        if scope_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut unique: Vec<&String> = Vec::new();
        for id in scope_ids {
            if !unique.contains(&id) {
                unique.push(id);
            }
        }
        let rows = self.0.all(
            "SELECT scope_id, settings_json
         FROM client_settings
         WHERE scope = ?
           AND scope_id IN (SELECT CAST(value AS TEXT) FROM json_each(?))",
            params![scope.as_str(), serde_json::to_string(&unique)?],
            |row| {
                Ok((
                    row.get::<_, String>("scope_id")?,
                    row.get::<_, String>("settings_json")?,
                ))
            },
        )?;
        let mut out: Vec<(String, ClientSettingsOverrides)> = Vec::new();
        for (scope_id, raw) in rows {
            let parsed = parse_stored_client_settings_overrides(&raw, &context(scope.as_str(), &scope_id))?;
            match out.iter_mut().find(|(k, _)| *k == scope_id) {
                Some(entry) => entry.1 = parsed,
                None => out.push((scope_id, parsed)),
            }
        }
        Ok(out)
    }

    /// An override set that overrides nothing deletes the row.
    pub fn save(
        &self,
        scope: ClientSettingsOverrideScope,
        scope_id: &str,
        settings: &ClientSettingsOverrides,
    ) -> anyhow::Result<()> {
        match serialize_client_settings_overrides(settings) {
            None => {
                self.0.run(
                    "DELETE FROM client_settings WHERE scope = ? AND scope_id = ?",
                    [scope.as_str(), scope_id],
                )?;
            }
            Some(serialized) => {
                self.0.run(
                    "INSERT INTO client_settings (scope, scope_id, settings_json, updated_at)
         VALUES (?, ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
         ON CONFLICT (scope, scope_id) DO UPDATE SET
           settings_json = excluded.settings_json,
           updated_at = excluded.updated_at",
                    params![scope.as_str(), scope_id, serialized],
                )?;
            }
        }
        Ok(())
    }

    pub fn list_all(&self) -> anyhow::Result<Vec<ClientSettingsRecord>> {
        let rows = self.0.all(
            "SELECT scope, scope_id, settings_json FROM client_settings ORDER BY scope, scope_id",
            [],
            |row| {
                Ok((
                    row.get::<_, String>("scope")?,
                    row.get::<_, String>("scope_id")?,
                    row.get::<_, String>("settings_json")?,
                ))
            },
        )?;
        rows.into_iter()
            .map(|(scope, scope_id, raw)| {
                let settings = parse_stored_client_settings_overrides(&raw, &context(&scope, &scope_id))?;
                Ok(ClientSettingsRecord {
                    scope: serde_json::from_value(Value::String(scope))?,
                    scope_id,
                    settings,
                })
            })
            .collect()
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM client_settings", [])?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeySetting {
    pub api_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PassthroughOpenAiSearch {
    pub enabled: bool,
    pub upstream_id: String,
    pub model: String,
}

/// `WebSearchConfig`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSearchConfig {
    pub backend: String,
    pub tavily: ApiKeySetting,
    pub microsoft_web_iq: ApiKeySetting,
    pub jina: ApiKeySetting,
    pub passthrough_open_ai_search: PassthroughOpenAiSearch,
}

pub struct WebSearchConfigRepo<'c>(pub(crate) Ctx<'c>);

impl WebSearchConfigRepo<'_> {
    /// The stored configuration as an unvalidated JSON value; callers parse it.
    pub fn get(&self) -> anyhow::Result<Value> {
        self.0
            .first(
                "SELECT backend, tavily_api_key, microsoft_web_iq_api_key, jina_api_key, passthrough_openai_search, alpha_search_upstream_id, alpha_search_model FROM search_config WHERE id = 1",
                [],
                |row| {
                    Ok(json!({
                        "backend": row.get::<_, String>("backend")?,
                        "tavily": { "apiKey": row.get::<_, String>("tavily_api_key")? },
                        "microsoftWebIq": { "apiKey": row.get::<_, String>("microsoft_web_iq_api_key")? },
                        "jina": { "apiKey": row.get::<_, String>("jina_api_key")? },
                        "passthroughOpenAiSearch": {
                            "enabled": row.get::<_, i64>("passthrough_openai_search")? == 1,
                            "upstreamId": row.get::<_, String>("alpha_search_upstream_id")?,
                            "model": row.get::<_, String>("alpha_search_model")?,
                        },
                    }))
                },
            )?
            .ok_or_else(|| anyhow::anyhow!("search_config singleton row missing"))
    }

    pub fn save(&self, config: &WebSearchConfig) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO search_config (id, backend, tavily_api_key, microsoft_web_iq_api_key, jina_api_key, passthrough_openai_search, alpha_search_upstream_id, alpha_search_model, updated_at)
         VALUES (1, ?, ?, ?, ?, ?, ?, ?, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
         ON CONFLICT (id) DO UPDATE SET
           backend = excluded.backend,
           tavily_api_key = excluded.tavily_api_key,
           microsoft_web_iq_api_key = excluded.microsoft_web_iq_api_key,
           jina_api_key = excluded.jina_api_key,
           passthrough_openai_search = excluded.passthrough_openai_search,
           alpha_search_upstream_id = excluded.alpha_search_upstream_id,
           alpha_search_model = excluded.alpha_search_model,
           updated_at = excluded.updated_at",
            params![
                config.backend,
                config.tavily.api_key,
                config.microsoft_web_iq.api_key,
                config.jina.api_key,
                i64::from(config.passthrough_open_ai_search.enabled),
                config.passthrough_open_ai_search.upstream_id,
                config.passthrough_open_ai_search.model,
            ],
        )?;
        Ok(())
    }
}
