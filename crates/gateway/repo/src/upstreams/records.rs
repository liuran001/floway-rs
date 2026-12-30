//! The `upstreams` table. Port of `SqlUpstreamRepo` in
//! `gateway/repo/src/upstreams/models-sql.ts`, with its `parse.ts` and
//! `codecs.ts`.
//!
//! TypeScript guards every child-table statement of a write with
//! `EXISTS (… WHERE id = ? AND version = ?)` because a D1 batch cannot stop
//! after a parent write that matched nothing. Here the parent and its children
//! share one interactive transaction, so a lost version check returns before
//! any child statement runs and the guards are gone.

use anyhow::Context as _;
use floway_upstream_shared::disabled_public_models::{
    normalize_disabled_public_model_ids, normalize_disabled_public_model_ids_json,
};
use floway_upstream_shared::hue::normalize_upstream_hue;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::model_prefix::{AddressableForm, ModelPrefixConfig};
use floway_upstream_shared::options::{UpstreamOptionOverrides, normalize_option_overrides};
use floway_upstream_shared::proxy_fallback_list::{ProxyFallbackEntry, normalize_proxy_fallback_list};
use floway_upstream_shared::record::{UpstreamGoneError, UpstreamRecord, assert_upstream_kind};
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{params, params_from_iter};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::json::{canonical_json, serialize_stored_state};
use super::models::{replace_models, sync_disabled};
use super::types::*;
use crate::ctx::Ctx;
use crate::row::{Columns, Row};

/// How often `save_state` re-reads a contended row before calling it
/// unwritable. A judgement call, not a derived figure.
pub const UPSTREAM_STATE_WRITE_ATTEMPTS: usize = 4;

const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

const UPSTREAM_META_COLUMNS: &str = "id, kind, name, enabled, sort_order, hue";

pub(super) const UPSTREAM_COLUMNS: [&str; 23] = [
    "id",
    "kind",
    "name",
    "enabled",
    "usage_refresh_interval_minutes",
    "sort_order",
    "created_at",
    "updated_at",
    "version",
    "config_json",
    "state_json",
    "option_overrides",
    "disabled_public_model_ids",
    "proxy_fallback_list_json",
    "model_prefix",
    "model_prefix_addressable",
    "model_prefix_listed",
    "models_cache_revision",
    "models_cache_fetched_at",
    "models_cache_error_message",
    "models_cache_error_at",
    "models_cache_failure_count",
    "hue",
];

fn encode<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("a JSON value serializes")
}

/// `parseStoredJson` of one column; `what` completes "Malformed upstream …".
pub(super) fn decode_json(raw: &str, what: &str, id: &str) -> anyhow::Result<Value> {
    floway_json::parse_as_js(raw).with_context(|| format!("Malformed upstream {what} for {id}"))
}

fn decode_typed<T: DeserializeOwned>(raw: &str, what: &str, id: &str) -> anyhow::Result<T> {
    serde_json::from_str(raw).with_context(|| format!("Malformed upstream {what} for {id}"))
}

/// A model row, its numbers as JavaScript reads them.
pub(super) fn decode_model_json<T: DeserializeOwned>(raw: &str, what: &str, id: &str) -> anyhow::Result<T> {
    let value = decode_json(raw, what, id)?;
    serde_json::from_value(value).with_context(|| format!("Malformed upstream {what} for {id}"))
}

/// `parseUpstreamKind`.
pub(super) fn read_kind(row: &Row<'_>, id: &str) -> anyhow::Result<String> {
    read_kind_column(row, "kind", id)
}

/// `parseUpstreamKind` of a joined row's `column`.
pub fn read_kind_column(row: &Row<'_>, column: &'static str, id: &str) -> anyhow::Result<String> {
    let kind: String = row.get(column)?;
    assert_upstream_kind(&kind).with_context(|| format!("Invalid upstream kind for {id}"))?;
    Ok(kind)
}

/// `parseUpstreamHue`. The column's INTEGER affinity still admits a float.
pub(super) fn read_hue(row: &Row<'_>, id: &str) -> anyhow::Result<i64> {
    read_hue_column(row, "hue", id)
}

/// `parseUpstreamHue` of a joined row's `column`.
pub fn read_hue_column(row: &Row<'_>, column: &'static str, id: &str) -> anyhow::Result<i64> {
    let value = match row.get_ref(column)? {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(hue) => hue.into(),
        ValueRef::Real(hue) => floway_json::js_number(hue),
        ValueRef::Text(text) | ValueRef::Blob(text) => String::from_utf8_lossy(text).into(),
    };
    normalize_upstream_hue(&value).with_context(|| format!("Invalid upstream hue for {id}"))
}

fn forms_from_stored_mode(mode: &str, field: &str, id: &str) -> anyhow::Result<Vec<AddressableForm>> {
    use AddressableForm::{Prefixed, Unprefixed};
    Ok(match mode {
        "none" => vec![],
        "unprefixed" => vec![Unprefixed],
        "prefixed" => vec![Prefixed],
        "both" => vec![Unprefixed, Prefixed],
        _ => anyhow::bail!("Invalid upstream {field} for {id}: {mode}"),
    })
}

/// `parseModelPrefixColumns`.
pub(super) fn read_model_prefix(row: &Row<'_>, id: &str) -> anyhow::Result<Option<ModelPrefixConfig>> {
    let column = |name: &'static str| row.get::<_, Option<String>>(name);
    let (prefix, addressable, listed) = match (
        column("model_prefix")?,
        column("model_prefix_addressable")?,
        column("model_prefix_listed")?,
    ) {
        (None, None, None) => return Ok(None),
        (Some(prefix), Some(addressable), Some(listed)) => (prefix, addressable, listed),
        _ => anyhow::bail!("Incomplete upstream model_prefix columns for {id}"),
    };
    let parse = || {
        let addressable = forms_from_stored_mode(&addressable, "model_prefix_addressable", id)?;
        let listed = forms_from_stored_mode(&listed, "model_prefix_listed", id)?;
        anyhow::Ok(ModelPrefixConfig::normalized(&prefix, &addressable, &listed)?)
    };
    parse()
        .map(Some)
        .with_context(|| format!("Invalid upstream model_prefix columns for {id}"))
}

/// `encodeModelPrefixColumns`: prefix, addressable mode, listed mode.
fn encode_model_prefix(
    prefix: Option<&ModelPrefixConfig>,
) -> anyhow::Result<(Option<String>, Option<&'static str>, Option<&'static str>)> {
    use AddressableForm::{Prefixed, Unprefixed};
    let Some(config) = prefix else {
        return Ok((None, None, None));
    };
    let config = ModelPrefixConfig::normalized(&config.prefix, &config.addressable, &config.listed)?;
    let mode = |forms: &[AddressableForm]| match (forms.contains(&Unprefixed), forms.contains(&Prefixed)) {
        (true, true) => "both",
        (false, true) => "prefixed",
        (true, false) => "unprefixed",
        (false, false) => "none",
    };
    let (addressable, listed) = (mode(&config.addressable), mode(&config.listed));
    Ok((Some(config.prefix), Some(addressable), Some(listed)))
}

/// `parseModelsCacheState`.
fn read_models_cache(row: &Row<'_>, id: &str) -> anyhow::Result<UpstreamModelsCacheState> {
    let failure_count: i64 = row.get("models_cache_failure_count")?;
    let last_error = match row.get::<_, Option<String>>("models_cache_error_message")? {
        None => None,
        Some(message) => match row.get::<_, Option<i64>>("models_cache_error_at")? {
            Some(at) if failure_count >= 1 => Some(UpstreamModelsCacheError {
                message,
                at,
                failure_count,
            }),
            _ => anyhow::bail!("Invalid upstream models cache error state for {id}"),
        },
    };
    Ok(UpstreamModelsCacheState {
        revision: row.get("models_cache_revision")?,
        fetched_at: row.get("models_cache_fetched_at")?,
        last_error,
    })
}

/// `toUpstreamMeta`.
fn to_upstream_meta(row: &Row<'_>) -> anyhow::Result<StoredUpstreamMeta> {
    let id: String = row.get("id")?;
    Ok(StoredUpstreamMeta {
        kind: read_kind(row, &id)?,
        name: row.get("name")?,
        enabled: row.get::<_, i64>("enabled")? != 0,
        sort_order: row.get("sort_order")?,
        hue: read_hue(row, &id)?,
        id,
    })
}

/// `toUpstreamRecord`.
pub(super) fn to_upstream_record(row: &Row<'_>) -> anyhow::Result<StoredUpstreamRecord> {
    let id: String = row.get("id")?;
    let text = |column: &'static str| row.get::<_, String>(column);
    let config = decode_json(&text("config_json")?, "config JSON", &id)?;
    let state = match row.get::<_, Option<String>>("state_json")? {
        None => Value::Null,
        Some(raw) => decode_json(&raw, "state JSON", &id)?,
    };
    let version: i64 = row.get("version")?;
    if !(1..=MAX_SAFE_INTEGER).contains(&version) {
        anyhow::bail!("Invalid upstream version for {id}");
    }
    let kind = read_kind(row, &id)?;
    let option_overrides =
        normalize_option_overrides(&decode_json(&text("option_overrides")?, "option_overrides JSON", &id)?)?;
    let disabled: Vec<Value> = decode_typed(
        &text("disabled_public_model_ids")?,
        "disabled_public_model_ids JSON",
        &id,
    )?;
    let disabled_public_model_ids = normalize_disabled_public_model_ids_json(&disabled)?;
    let proxies: Vec<ProxyFallbackEntry> =
        decode_typed(&text("proxy_fallback_list_json")?, "proxy_fallback_list_json", &id)?;
    let model_prefix = read_model_prefix(row, &id)?;
    let hue = read_hue(row, &id)?;
    let models_cache = read_models_cache(row, &id)?;
    Ok(StoredUpstreamRecord {
        version,
        models_cache,
        record: UpstreamRecord {
            kind,
            name: text("name")?,
            enabled: row.get::<_, i64>("enabled")? != 0,
            usage_refresh_interval_minutes: row.get("usage_refresh_interval_minutes")?,
            sort_order: row.get("sort_order")?,
            created_at: text("created_at")?,
            updated_at: text("updated_at")?,
            config,
            state,
            option_overrides,
            disabled_public_model_ids,
            proxy_fallback_list: normalize_proxy_fallback_list(&proxies),
            model_prefix,
            hue,
            id,
        },
    })
}

/// `nextRowVersion`: a random non-zero 48-bit integer other than `previous`.
/// Non-sequential, so two writers that start from the same version never
/// choose the same target.
fn next_row_version(ctx: &Ctx<'_>, previous: Option<i64>) -> i64 {
    loop {
        // `Uint32Array(2)`: the low 16 bits of the first word over the second.
        let bytes: [u8; 8] = ctx.random_bytes();
        let [high, low] = [0, 4].map(|at| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes")));
        let candidate = (i64::from(high & 0xffff) << 32) + i64::from(low);
        if candidate != 0 && Some(candidate) != previous {
            return candidate;
        }
    }
}

/// `cacheSetClause`.
fn cache_set_clause(action: UpstreamModelsCacheAction) -> (&'static str, Vec<SqlValue>) {
    match action {
        UpstreamModelsCacheAction::Preserve => ("", vec![]),
        UpstreamModelsCacheAction::MarkStale => (
            ", models_cache_revision = NULL, models_cache_error_message = NULL, models_cache_error_at = NULL, models_cache_failure_count = 0",
            vec![],
        ),
        UpstreamModelsCacheAction::ClearCache => (
            ", models_cache_revision = NULL, models_cache_fetched_at = NULL, models_cache_error_message = NULL, models_cache_error_at = NULL, models_cache_failure_count = 0",
            vec![],
        ),
        UpstreamModelsCacheAction::SetFresh { revision, fetched_at } => (
            ", models_cache_revision = ?, models_cache_fetched_at = ?, models_cache_error_message = NULL, models_cache_error_at = NULL, models_cache_failure_count = 0",
            vec![revision.into(), fetched_at.into()],
        ),
    }
}

/// `encodeUpstreamOptionOverrides` side of a write: validated and sorted.
fn encode_option_overrides(overrides: &UpstreamOptionOverrides) -> anyhow::Result<String> {
    Ok(encode(&normalize_option_overrides(&Value::Object(
        overrides.0.clone(),
    ))?))
}

/// `buildManualModelsReplacementStatements`.
fn replace_manual_models(ctx: &Ctx<'_>, upstream_id: &str, models: &[UpstreamModelConfig]) -> anyhow::Result<()> {
    ctx.run(
        "DELETE FROM upstream_manual_models WHERE upstream_id = ?",
        [upstream_id],
    )?;
    for (position, model) in (0_i64..).zip(models) {
        ctx.run(
            "INSERT INTO upstream_manual_models (upstream_id, position, upstream_model_id, public_model_id, kind, config_json)
             VALUES (?, ?, ?, ?, ?, ?)",
            params![
                upstream_id,
                position,
                model.upstream_model_id,
                model.public_model_id(),
                model.kind.as_str(),
                canonical_json(&serde_json::to_value(model)?),
            ],
        )?;
    }
    Ok(())
}

pub struct Upstreams<'c>(pub(crate) Ctx<'c>);

impl Upstreams<'_> {
    fn query<T>(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
        mut map: impl FnMut(&Row<'_>) -> anyhow::Result<T>,
    ) -> anyhow::Result<Vec<T>> {
        let mut stmt = self.0.conn.prepare_cached(sql)?;
        let mut rows = stmt.query(params)?;
        let mut out = Vec::new();
        let columns = Columns::default();
        while let Some(row) = rows.next()?.map(|row| columns.row(row)) {
            out.push(map(&row)?);
        }
        Ok(out)
    }

    pub fn list(&self) -> anyhow::Result<Vec<StoredUpstreamRecord>> {
        self.query(
            &format!(
                "SELECT {} FROM upstreams ORDER BY sort_order, created_at, id",
                UPSTREAM_COLUMNS.join(", ")
            ),
            [],
            to_upstream_record,
        )
    }

    pub fn list_ids(&self) -> anyhow::Result<Vec<String>> {
        self.0.all(
            "SELECT id FROM upstreams ORDER BY sort_order, created_at, id",
            [],
            |row| row.get(0),
        )
    }

    pub fn list_meta(&self) -> anyhow::Result<Vec<StoredUpstreamMeta>> {
        self.query(
            &format!("SELECT {UPSTREAM_META_COLUMNS} FROM upstreams ORDER BY sort_order, created_at, id"),
            [],
            to_upstream_meta,
        )
    }

    pub fn get_meta_by_ids(&self, ids: &[String]) -> anyhow::Result<Vec<StoredUpstreamMeta>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.query(
            &format!(
                "SELECT {UPSTREAM_META_COLUMNS}
                 FROM upstreams
                 WHERE id IN (SELECT CAST(value AS TEXT) FROM json_each(?))
                 ORDER BY sort_order, created_at, id"
            ),
            [encode(&ids)],
            to_upstream_meta,
        )
    }

    pub fn get_by_id(&self, id: &str) -> anyhow::Result<Option<StoredUpstreamRecord>> {
        Ok(self
            .query(
                &format!("SELECT {} FROM upstreams WHERE id = ?", UPSTREAM_COLUMNS.join(", ")),
                [id],
                to_upstream_record,
            )?
            .pop())
    }

    pub fn list_enabled_models_cache_rows(&self) -> anyhow::Result<Vec<EnabledUpstreamModelsCacheRow>> {
        self.query(
            "SELECT
               id, version, kind, config_json,
               models_cache_revision, models_cache_fetched_at,
               models_cache_error_message, models_cache_error_at, models_cache_failure_count
             FROM upstreams
             WHERE enabled = 1
             ORDER BY sort_order, created_at, id",
            [],
            |row| {
                let id: String = row.get("id")?;
                Ok(EnabledUpstreamModelsCacheRow {
                    version: row.get("version")?,
                    kind: read_kind(row, &id)?,
                    config: decode_json(&row.get::<_, String>("config_json")?, "config JSON", &id)?,
                    models_cache: read_models_cache(row, &id)?,
                    id,
                })
            },
        )
    }

    /// Assigns sort orders if the table still holds exactly `expected_ids` in
    /// that order; `None` when it does not.
    pub fn reorder(
        &self,
        expected_ids: &[String],
        assignments: &[UpstreamSortOrder],
    ) -> anyhow::Result<Option<Vec<StoredUpstreamMeta>>> {
        let mut seen = std::collections::HashSet::new();
        if !assignments
            .iter()
            .all(|assignment| seen.insert(&assignment.id) && expected_ids.contains(&assignment.id))
        {
            return Ok(None);
        }
        let mut updated = self.query(
            &format!(
                "WITH current_ids AS MATERIALIZED (
                   SELECT id FROM upstreams ORDER BY sort_order, created_at, id
                 ), valid_order AS MATERIALIZED (
                   SELECT json_group_array(id) = ? AS valid FROM current_ids
                 ), assignments AS MATERIALIZED (
                   SELECT
                     CAST(json_extract(value, '$.id') AS TEXT) AS id,
                     CAST(json_extract(value, '$.sortOrder') AS INTEGER) AS sort_order
                   FROM json_each(?)
                 )
                 UPDATE upstreams SET
                   sort_order = (SELECT sort_order FROM assignments WHERE assignments.id = upstreams.id),
                   updated_at = ?,
                   version = ?
                 WHERE id IN (SELECT id FROM assignments) AND (SELECT valid FROM valid_order)
                 RETURNING {UPSTREAM_META_COLUMNS}"
            ),
            params![
                encode(&expected_ids),
                encode(&assignments),
                self.0.now_iso(),
                next_row_version(&self.0, None)
            ],
            to_upstream_meta,
        )?;
        if updated.len() != assignments.len() {
            return Ok(None);
        }
        updated.sort_by_key(|meta| assignments.iter().position(|assignment| assignment.id == meta.id));
        Ok(Some(updated))
    }

    /// `sort_order: None` places the row after every existing upstream.
    fn insert_with(
        &self,
        sort_order: Option<i64>,
        input: &UpstreamInsertInput,
    ) -> anyhow::Result<Option<StoredUpstreamRecord>> {
        let upstream = &input.upstream;
        let version = next_row_version(&self.0, None);
        let (prefix, addressable, listed) = encode_model_prefix(upstream.model_prefix.as_ref())?;
        let (revision, fetched_at) = match input.models_write.as_ref().map(|write| write.cache_action) {
            Some(UpstreamModelsCacheAction::SetFresh { revision, fetched_at }) => (Some(revision), Some(fetched_at)),
            _ => (None, None),
        };
        let inserted = self.0.atomic(|| {
            let changes = self.0.run(
                "INSERT INTO upstreams (
                       id, kind, name, enabled, usage_refresh_interval_minutes, sort_order,
                       created_at, updated_at, version,
                       config_json, state_json, option_overrides, disabled_public_model_ids, proxy_fallback_list_json,
                       model_prefix, model_prefix_addressable, model_prefix_listed,
                       models_cache_revision, models_cache_fetched_at,
                       models_cache_error_message, models_cache_error_at, models_cache_failure_count,
                       hue
                     ) VALUES (
                       ?1, ?2, ?3, ?4, ?5,
                       coalesce(?6, (SELECT coalesce(max(sort_order), -1) + 1 FROM upstreams)),
                       ?7, ?8, ?9,
                       ?10, ?11, ?12, ?13, ?14,
                       ?15, ?16, ?17,
                       ?18, ?19,
                       NULL, NULL, 0,
                       ?20
                     ) ON CONFLICT (id) DO NOTHING",
                params![
                    upstream.id,
                    upstream.kind,
                    upstream.name,
                    upstream.enabled,
                    upstream.usage_refresh_interval_minutes,
                    sort_order,
                    upstream.created_at,
                    upstream.updated_at,
                    version,
                    canonical_json(&upstream.config),
                    serialize_stored_state(&upstream.state),
                    encode_option_overrides(&upstream.option_overrides)?,
                    encode(&normalize_disabled_public_model_ids(
                        &upstream.disabled_public_model_ids
                    )),
                    encode(&normalize_proxy_fallback_list(&upstream.proxy_fallback_list)),
                    prefix,
                    addressable,
                    listed,
                    revision,
                    fetched_at,
                    upstream.hue,
                ],
            )?;
            if changes == 0 {
                return Ok(false);
            }
            self.write_children(
                &upstream.id,
                input.manual_models.as_deref(),
                input.models_write.as_ref(),
                None,
            )?;
            Ok(true)
        })?;
        if inserted {
            self.get_by_id(&upstream.id)
        } else {
            Ok(None)
        }
    }

    /// `appendChildWriteStatements`.
    fn write_children(
        &self,
        upstream_id: &str,
        manual_models: Option<&[UpstreamModelConfig]>,
        models_write: Option<&UpstreamModelsWritePayload>,
        changed_disabled_json: Option<&str>,
    ) -> anyhow::Result<()> {
        if let Some(models) = manual_models {
            replace_manual_models(&self.0, upstream_id, models)?;
        }
        if let Some(models) = models_write.and_then(|write| write.models.as_deref()) {
            replace_models(&self.0, upstream_id, models)
        } else if let Some(disabled) = changed_disabled_json {
            sync_disabled(&self.0, upstream_id, disabled)
        } else {
            Ok(())
        }
    }

    /// Inserts after every existing upstream. `None` when the id is taken.
    pub fn insert_at_end(&self, input: &UpstreamInsertInput) -> anyhow::Result<Option<StoredUpstreamRecord>> {
        self.insert_with(None, input)
    }

    /// Inserts at `upstream.sort_order`. `None` when the id is taken.
    pub fn insert(&self, input: &UpstreamInsertInput) -> anyhow::Result<Option<StoredUpstreamRecord>> {
        self.insert_with(Some(input.upstream.sort_order), input)
    }

    /// `None` when the row is gone or no longer at `previous.version`.
    pub fn replace(&self, input: &UpstreamReplaceInput) -> anyhow::Result<Option<StoredUpstreamRecord>> {
        let UpstreamReplaceInput { previous, upstream, .. } = input;
        let state = serialize_stored_state(&upstream.state);
        let replace_state = input
            .replace_state
            .unwrap_or_else(|| serialize_stored_state(&previous.state) != state);
        let version = next_row_version(&self.0, Some(previous.version));
        let (prefix, addressable, listed) = encode_model_prefix(upstream.model_prefix.as_ref())?;
        let (cache_sql, cache_binds) = cache_set_clause(
            input
                .models_write
                .as_ref()
                .map(|write| write.cache_action)
                .unwrap_or_default(),
        );
        let previous_disabled = normalize_disabled_public_model_ids(&previous.disabled_public_model_ids);
        let disabled = normalize_disabled_public_model_ids(&upstream.disabled_public_model_ids);
        let disabled_changed = previous_disabled != disabled;
        let disabled = encode(&disabled);

        let mut binds: Vec<SqlValue> = vec![
            upstream.kind.clone().into(),
            upstream.name.clone().into(),
            upstream.enabled.into(),
            upstream.usage_refresh_interval_minutes.into(),
            upstream.sort_order.into(),
            upstream.updated_at.clone().into(),
            version.into(),
            canonical_json(&upstream.config).into(),
            replace_state.into(),
            state.into(),
            encode_option_overrides(&upstream.option_overrides)?.into(),
            disabled.clone().into(),
            encode(&normalize_proxy_fallback_list(&upstream.proxy_fallback_list)).into(),
            prefix.into(),
            addressable.map(str::to_owned).into(),
            listed.map(str::to_owned).into(),
            upstream.hue.into(),
        ];
        binds.extend(cache_binds);
        binds.extend([upstream.id.clone().into(), previous.version.into()]);

        let replaced = self.0.atomic(|| {
            let changes = self.0.run(
                &format!(
                    "UPDATE upstreams SET
                       kind = ?,
                       name = ?,
                       enabled = ?,
                       usage_refresh_interval_minutes = ?,
                       sort_order = ?,
                       updated_at = ?,
                       version = ?,
                       config_json = ?,
                       state_json = CASE WHEN ? THEN ? ELSE state_json END,
                       option_overrides = ?,
                       disabled_public_model_ids = ?,
                       proxy_fallback_list_json = ?,
                       model_prefix = ?,
                       model_prefix_addressable = ?,
                       model_prefix_listed = ?,
                       hue = ?{cache_sql}
                     WHERE id = ?
                       AND version = ?"
                ),
                params_from_iter(&binds),
            )?;
            if changes == 0 {
                return Ok(false);
            }
            self.write_children(
                &upstream.id,
                input.manual_models.as_deref(),
                input.models_write.as_ref(),
                disabled_changed.then_some(disabled.as_str()),
            )?;
            Ok(true)
        })?;
        if replaced {
            self.get_by_id(&upstream.id)
        } else {
            Ok(None)
        }
    }

    /// Switches an upstream off that is on and still at `version`. Whether it
    /// did. Of this server only.
    pub fn disable(&self, id: &str, version: i64) -> anyhow::Result<bool> {
        let next = next_row_version(&self.0, Some(version));
        let changes = self.0.run(
            "UPDATE upstreams SET enabled = 0, updated_at = ?, version = ?
             WHERE id = ? AND version = ? AND enabled <> 0",
            params![self.0.now_iso(), next, id, version],
        )?;
        Ok(changes > 0)
    }

    pub fn delete(&self, id: &str) -> anyhow::Result<bool> {
        Ok(self.0.run("DELETE FROM upstreams WHERE id = ?", [id])? > 0)
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM upstreams", [])?;
        Ok(())
    }

    /// Stores a fetched catalog. The new row version, or `None` when the row
    /// changed since the refresh started.
    pub fn publish_models_refresh(&self, input: &ModelsRefreshSuccessInput) -> anyhow::Result<Option<i64>> {
        let version = next_row_version(&self.0, Some(input.version));
        self.0.atomic(|| {
            let changes = self.0.run(
                "UPDATE upstreams
                 SET models_cache_revision = ?,
                     models_cache_fetched_at = ?,
                     models_cache_error_message = NULL,
                     models_cache_error_at = NULL,
                     models_cache_failure_count = 0,
                     version = ?
                 WHERE id = ? AND version = ?",
                params![input.revision, input.fetched_at, version, input.id, input.version],
            )?;
            if changes == 0 {
                return Ok(None);
            }
            replace_models(&self.0, &input.id, &input.models)?;
            Ok(Some(version))
        })
    }

    pub fn record_models_refresh_failure(&self, input: &ModelsRefreshFailureInput) -> anyhow::Result<bool> {
        Ok(self.0.run(
            "UPDATE upstreams
             SET models_cache_error_message = ?,
                 models_cache_error_at = ?,
                 models_cache_failure_count = models_cache_failure_count + 1
             WHERE id = ? AND version = ?",
            params![input.error.message, input.error.at, input.id, input.version],
        )? > 0)
    }

    /// Read-modify-write under optimistic concurrency, retried against the
    /// winner on a loss. `IS` so a NULL `state_json` still matches. The
    /// predicate binds the exact text this method read, so it holds against a
    /// row written by anything, including a migration.
    pub fn save_state(
        &self,
        id: &str,
        mut mutate: impl FnMut(Value, i64) -> anyhow::Result<Value>,
    ) -> anyhow::Result<()> {
        for _ in 0..UPSTREAM_STATE_WRITE_ATTEMPTS {
            let (stored, version): (Option<String>, i64) = self
                .0
                .first("SELECT state_json, version FROM upstreams WHERE id = ?", [id], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .ok_or_else(|| UpstreamGoneError {
                    upstream_id: id.to_owned(),
                })?;
            let current = match &stored {
                None => Value::Null,
                Some(raw) => decode_json(raw, "state JSON", id)?,
            };
            let next = serialize_stored_state(&mutate(current, version)?);
            if next == stored {
                return Ok(());
            }
            let changes = self.0.run(
                "UPDATE upstreams SET state_json = ? WHERE id = ? AND state_json IS ? AND version = ?",
                params![next, id, stored, version],
            )?;
            if changes > 0 {
                return Ok(());
            }
        }
        anyhow::bail!("Upstream {id} state write lost {UPSTREAM_STATE_WRITE_ATTEMPTS} consecutive races")
    }
}
