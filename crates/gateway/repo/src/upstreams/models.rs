//! The `upstream_models` and `upstream_manual_models` tables. Port of
//! `SqlUpstreamModelsRepo` in `gateway/repo/src/upstreams/models-sql.ts`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use floway_json::string::compare_code_units;
use floway_upstream_shared::endpoints::ModelKind;
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::model_prefix::{AddressableForm, MODEL_PREFIX_MAX_LENGTH};
use rusqlite::{params, params_from_iter};
use serde::Serialize;

use super::json::canonical_json;
use super::records::{UPSTREAM_COLUMNS, decode_model_json, read_hue, read_kind, read_model_prefix, to_upstream_record};
use super::types::*;
use crate::ctx::Ctx;
use crate::row::{Columns, Row};

fn encode<T: Serialize + ?Sized>(value: &T) -> String {
    serde_json::to_string(value).expect("a JSON value serializes")
}

fn decode_model(raw: &str, upstream_id: &str) -> anyhow::Result<UpstreamModel> {
    decode_model_json(raw, "model JSON", upstream_id)
}

fn decode_manual_model(raw: &str, upstream_id: &str) -> anyhow::Result<UpstreamModelConfig> {
    decode_model_json(raw, "manual model JSON", upstream_id)
}

/// `dedupeModelsForStorage`: the first entry of each (id, kind); entries
/// without an id are dropped.
fn dedupe_models(entries: &[UpstreamModelEntry]) -> Vec<&UpstreamModelEntry> {
    let mut seen = HashSet::new();
    entries
        .iter()
        .filter(|entry| !entry.model.id.is_empty() && seen.insert((&entry.model.id, entry.model.kind)))
        .collect()
}

/// `buildModelsReplacementStatements`, inside the caller's transaction. Rows
/// that would not change are left alone.
pub(super) fn replace_models(ctx: &Ctx<'_>, upstream_id: &str, models: &[UpstreamModelEntry]) -> anyhow::Result<()> {
    #[derive(Serialize)]
    struct Key<'m> {
        m: &'m str,
        k: &'m str,
    }
    let models = dedupe_models(models);
    let keys: Vec<_> = models
        .iter()
        .map(|entry| Key {
            m: &entry.model.id,
            k: entry.model.kind.as_str(),
        })
        .collect();
    ctx.run(
        "DELETE FROM upstream_models
         WHERE upstream_id = ?
           AND (model_id, kind) NOT IN (
             SELECT
               CAST(json_extract(j.value, '$.m') AS TEXT),
               CAST(json_extract(j.value, '$.k') AS TEXT)
             FROM json_each(?) j
           )",
        params![upstream_id, encode(&keys)],
    )?;
    for UpstreamModelEntry { source, model } in models {
        ctx.run(
            "INSERT INTO upstream_models (upstream_id, model_id, upstream_model_id, kind, source, disabled, model_json)
             SELECT
               u.id, ?2, ?3, ?4, ?5,
               EXISTS (SELECT 1 FROM json_each(u.disabled_public_model_ids) d WHERE d.value = ?2),
               ?6
             FROM upstreams u
             WHERE u.id = ?1
             ON CONFLICT (upstream_id, model_id, kind) DO UPDATE SET
               upstream_model_id = excluded.upstream_model_id,
               source = excluded.source,
               disabled = excluded.disabled,
               model_json = excluded.model_json
             WHERE upstream_models.upstream_model_id != excluded.upstream_model_id
                OR upstream_models.source != excluded.source
                OR upstream_models.disabled != excluded.disabled
                OR upstream_models.model_json != excluded.model_json",
            params![
                upstream_id,
                model.id,
                model.upstream_model_id,
                model.kind.as_str(),
                source.as_str(),
                canonical_json(&serde_json::to_value(model)?),
            ],
        )?;
    }
    Ok(())
}

/// `buildSyncDisabledStatement`.
pub(super) fn sync_disabled(ctx: &Ctx<'_>, upstream_id: &str, disabled_ids_json: &str) -> anyhow::Result<()> {
    ctx.run(
        "UPDATE upstream_models
         SET disabled = NOT disabled
         WHERE upstream_id = ?
           AND disabled != (model_id IN (SELECT CAST(value AS TEXT) FROM json_each(?)))",
        [upstream_id, disabled_ids_json],
    )?;
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PrefixLookupPair<'m> {
    input_id: &'m str,
    prefix: &'m str,
    rest: &'m str,
}

/// `extractPrefixPairs`: every split of an id after a slash that leaves a
/// prefix short enough to be configured and a non-empty rest.
fn extract_prefix_pairs<'m>(model_ids: &[&'m str]) -> Vec<PrefixLookupPair<'m>> {
    let mut pairs = Vec::new();
    for &input_id in model_ids {
        let mut units = 0;
        for (at, c) in input_id.char_indices() {
            units += c.len_utf16();
            if units > MODEL_PREFIX_MAX_LENGTH {
                break;
            }
            let (prefix, rest) = input_id.split_at(at + c.len_utf8());
            if c == '/' && !rest.is_empty() {
                pairs.push(PrefixLookupPair { input_id, prefix, rest });
            }
        }
    }
    pairs
}

/// `new Map(ids.map((id, index) => [id, index]))`: a repeated id keeps its
/// last index.
fn ranks(ids: &[String]) -> HashMap<&str, usize> {
    ids.iter().enumerate().map(|(index, id)| (id.as_str(), index)).collect()
}

pub struct UpstreamModels<'c>(pub(crate) Ctx<'c>);

impl UpstreamModels<'_> {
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

    /// Finds the enabled models any of `model_ids` addresses, bare or through
    /// an upstream's prefix. `upstream_ids` restricts and orders the matches;
    /// `None` admits every upstream in the configured order.
    pub fn resolve(
        &self,
        model_ids: &[String],
        upstream_ids: Option<&[String]>,
    ) -> anyhow::Result<Vec<ResolvedUpstreamModelMatch>> {
        let mut seen = HashSet::new();
        let model_ids: Vec<&str> = model_ids
            .iter()
            .map(String::as_str)
            .filter(|id| !id.is_empty() && seen.insert(*id))
            .collect();
        if model_ids.is_empty() || upstream_ids.is_some_and(<[_]>::is_empty) {
            return Ok(Vec::new());
        }

        let columns = UPSTREAM_COLUMNS.map(|column| format!("u.{column}")).join(", ");
        let upstream_filter_json = upstream_ids.map(encode);
        let upstream_filter_sql = match upstream_filter_json {
            Some(_) => " AND u.id IN (SELECT CAST(value AS TEXT) FROM json_each(?))",
            None => "",
        };
        let mut binds: Vec<String> = Vec::new();
        let unprefixed_predicate = if let [id] = model_ids[..] {
            binds.push(id.to_owned());
            "m.model_id = ?"
        } else {
            binds.push(encode(&model_ids));
            "m.model_id IN (SELECT CAST(value AS TEXT) FROM json_each(?))"
        };
        binds.extend(upstream_filter_json.clone());

        let unprefixed_arm = format!(
            "SELECT
               0 AS form_order,
               m.kind AS matched_kind,
               m.model_id AS matched_input_id,
               m.model_json AS matched_model_json,
               {columns}
             FROM upstream_models m
             JOIN upstreams u ON u.id = m.upstream_id
             WHERE {unprefixed_predicate}
               AND m.disabled = 0
               AND u.enabled = 1
               AND (u.model_prefix IS NULL OR u.model_prefix_addressable IN ('unprefixed', 'both')){upstream_filter_sql}"
        );
        let prefix_pairs = extract_prefix_pairs(&model_ids);
        let sql = if prefix_pairs.is_empty() {
            format!("{unprefixed_arm} ORDER BY u.sort_order, u.created_at, u.id, m.kind")
        } else {
            binds.push(encode(&prefix_pairs));
            binds.extend(upstream_filter_json);
            format!(
                "SELECT * FROM (
                   {unprefixed_arm}
                   UNION ALL
                   SELECT
                     1 AS form_order,
                     m.kind AS matched_kind,
                     p.input_id AS matched_input_id,
                     m.model_json AS matched_model_json,
                     {columns}
                   FROM (
                     SELECT
                       CAST(json_extract(value, '$.inputId') AS TEXT) AS input_id,
                       CAST(json_extract(value, '$.prefix') AS TEXT) AS prefix,
                       CAST(json_extract(value, '$.rest') AS TEXT) AS rest
                     FROM json_each(?)
                   ) p
                   JOIN upstreams u
                     ON u.model_prefix IS NOT NULL
                    AND u.model_prefix = p.prefix
                    AND u.enabled = 1
                    AND u.model_prefix_addressable IN ('prefixed', 'both')
                   JOIN upstream_models m
                     ON m.upstream_id = u.id
                    AND m.model_id = p.rest
                    AND m.disabled = 0
                   WHERE 1 = 1{upstream_filter_sql}
                 )
                 ORDER BY sort_order, created_at, id, matched_kind, form_order"
            )
        };

        let mut upstreams: HashMap<String, Arc<StoredUpstreamRecord>> = HashMap::new();
        let mut matches = self.query(&sql, params_from_iter(&binds), |row| {
            let id: String = row.get("id")?;
            let upstream = match upstreams.get(&id) {
                Some(upstream) => Arc::clone(upstream),
                None => {
                    let upstream = Arc::new(to_upstream_record(row)?);
                    upstreams.insert(id.clone(), Arc::clone(&upstream));
                    upstream
                }
            };
            Ok(ResolvedUpstreamModelMatch {
                matched_input_id: row.get("matched_input_id")?,
                matched_form: match row.get::<_, i64>("form_order")? {
                    0 => AddressableForm::Unprefixed,
                    _ => AddressableForm::Prefixed,
                },
                upstream,
                model: decode_model(&row.get::<_, String>("matched_model_json")?, &id)?,
            })
        })?;

        if let Some(ids) = upstream_ids {
            let ranks = ranks(ids);
            matches.sort_by_key(|found| {
                (
                    ranks.get(found.upstream.id.as_str()).copied(),
                    found.matched_form == AddressableForm::Prefixed,
                )
            });
        }
        Ok(matches)
    }

    /// Every enabled upstream and its enabled models, for the public catalog.
    pub fn list_catalog(&self, filter: &UpstreamCatalogFilter) -> anyhow::Result<UpstreamCatalog> {
        let include = filter.include.as_deref();
        if include.is_some_and(<[_]>::is_empty) {
            return Ok(UpstreamCatalog::default());
        }
        let mut filter_sql = String::new();
        let mut binds: Vec<String> = Vec::new();
        if let Some(include) = include {
            filter_sql.push_str(" AND u.id IN (SELECT CAST(value AS TEXT) FROM json_each(?))");
            binds.push(encode(include));
        }
        if let Some(exclude) = filter.exclude.as_deref().filter(|exclude| !exclude.is_empty()) {
            filter_sql.push_str(" AND u.id NOT IN (SELECT CAST(value AS TEXT) FROM json_each(?))");
            binds.push(encode(exclude));
        }

        let mut upstreams = self.query(
            &format!(
                "SELECT
                   u.id, u.kind, u.name, u.hue,
                   u.model_prefix, u.model_prefix_addressable, u.model_prefix_listed
                 FROM upstreams u
                 WHERE u.enabled = 1{filter_sql}
                 ORDER BY u.sort_order, u.created_at, u.id"
            ),
            params_from_iter(&binds),
            |row| {
                let id: String = row.get("id")?;
                Ok(CatalogUpstreamRow {
                    kind: read_kind(row, &id)?,
                    name: row.get("name")?,
                    hue: read_hue(row, &id)?,
                    model_prefix: read_model_prefix(row, &id)?,
                    id,
                })
            },
        )?;
        if let Some(include) = include.filter(|_| filter.preserve_include_order) {
            let ranks = ranks(include);
            upstreams.sort_by_key(|upstream| ranks.get(upstream.id.as_str()).copied());
        }

        // No ORDER BY, so SQLite builds no temporary B-tree; an upstream's
        // models are sorted by kind only in the rare case that ids repeat.
        let mut models_by_upstream: Vec<(String, Vec<UpstreamModel>)> = Vec::new();
        let mut index_by_upstream: HashMap<String, usize> = HashMap::new();
        self.query(
            &format!(
                "SELECT m.upstream_id, m.model_json
                 FROM upstream_models m
                 JOIN upstreams u ON u.id = m.upstream_id
                 WHERE u.enabled = 1
                   AND m.disabled = 0{filter_sql}"
            ),
            params_from_iter(&binds),
            |row| {
                let upstream_id: String = row.get("upstream_id")?;
                let model = decode_model(&row.get::<_, String>("model_json")?, &upstream_id)?;
                let index = *index_by_upstream.entry(upstream_id).or_insert_with_key(|id| {
                    models_by_upstream.push((id.clone(), Vec::new()));
                    models_by_upstream.len() - 1
                });
                models_by_upstream[index].1.push(model);
                Ok(())
            },
        )?;
        for (_, models) in &mut models_by_upstream {
            let mut ids = HashSet::new();
            if !models.iter().all(|model| ids.insert(model.id.as_str())) {
                models.sort_by(|a, b| compare_code_units(a.kind.as_str(), b.kind.as_str()));
            }
        }
        Ok(UpstreamCatalog {
            upstreams,
            models_by_upstream,
        })
    }

    pub fn list_addressable_ids_for_upstreams(&self, upstream_ids: &[String]) -> anyhow::Result<Vec<AddressableId>> {
        if upstream_ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = self.0.all(
            "SELECT DISTINCT
               m.upstream_id,
               m.model_id,
               u.model_prefix,
               u.model_prefix_addressable
             FROM upstream_models m
             JOIN upstreams u ON u.id = m.upstream_id
             WHERE u.enabled = 1
               AND m.disabled = 0
               AND u.id IN (SELECT CAST(value AS TEXT) FROM json_each(?))",
            [encode(upstream_ids)],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )?;
        let mut out = Vec::new();
        for (upstream_id, model_id, prefix, addressable) in rows {
            let mut push = |addressable_id: String| {
                out.push(AddressableId {
                    upstream_id: upstream_id.clone(),
                    model_id: model_id.clone(),
                    addressable_id,
                });
            };
            let Some(prefix) = prefix else {
                push(model_id.clone());
                continue;
            };
            if matches!(addressable.as_deref(), Some("unprefixed" | "both")) {
                push(model_id.clone());
            }
            if matches!(addressable.as_deref(), Some("prefixed" | "both")) {
                push(format!("{prefix}{model_id}"));
            }
        }
        Ok(out)
    }

    /// Enabled model ids per upstream; `None` where no catalog was ever
    /// fetched and nothing is stored.
    pub fn count_active_by_upstream(
        &self,
        upstream_ids: Option<&[String]>,
    ) -> anyhow::Result<Vec<(String, Option<i64>)>> {
        if upstream_ids.is_some_and(<[_]>::is_empty) {
            return Ok(Vec::new());
        }
        let where_sql = match upstream_ids {
            Some(_) => " WHERE u.id IN (SELECT CAST(value AS TEXT) FROM json_each(?))",
            None => "",
        };
        self.0.all(
            &format!(
                "SELECT
                   u.id,
                   u.models_cache_fetched_at,
                   (
                     SELECT COUNT(DISTINCT m.model_id)
                     FROM upstream_models m
                     WHERE m.upstream_id = u.id
                       AND m.disabled = 0
                   ) AS active_model_count
                 FROM upstreams u{where_sql}"
            ),
            params_from_iter(upstream_ids.map(encode)),
            |row| {
                let fetched_at: Option<i64> = row.get(1)?;
                let count: i64 = row.get(2)?;
                Ok((row.get(0)?, (fetched_at.is_some() || count != 0).then_some(count)))
            },
        )
    }

    pub fn list_by_upstream(
        &self,
        upstream_id: &str,
        source: Option<UpstreamModelSource>,
    ) -> anyhow::Result<Vec<UpstreamModelEntry>> {
        self.query(
            "SELECT source, model_json
             FROM upstream_models
             WHERE upstream_id = ?1 AND (?2 IS NULL OR source = ?2)
             ORDER BY kind, model_id",
            params![upstream_id, source.map(UpstreamModelSource::as_str)],
            |row| {
                Ok(UpstreamModelEntry {
                    // The column's CHECK admits only the two.
                    source: match row.get::<_, String>("source")?.as_str() {
                        "manual" => UpstreamModelSource::Manual,
                        _ => UpstreamModelSource::Auto,
                    },
                    model: decode_model(&row.get::<_, String>("model_json")?, upstream_id)?,
                })
            },
        )
    }

    pub fn get_by_key(
        &self,
        upstream_id: &str,
        model_id: &str,
        kind: ModelKind,
    ) -> anyhow::Result<Option<UpstreamModel>> {
        self.0
            .first(
                "SELECT model_json FROM upstream_models WHERE upstream_id = ? AND model_id = ? AND kind = ?",
                params![upstream_id, model_id, kind.as_str()],
                |row| row.get::<_, String>(0),
            )?
            .map(|raw| decode_model(&raw, upstream_id))
            .transpose()
    }

    pub fn list_manual_models(&self, upstream_id: &str) -> anyhow::Result<Vec<UpstreamModelConfig>> {
        self.query(
            "SELECT config_json FROM upstream_manual_models WHERE upstream_id = ? ORDER BY position",
            [upstream_id],
            |row| decode_manual_model(&row.get::<_, String>(0)?, upstream_id),
        )
    }

    /// One entry per distinct requested id, in request order, empty when the
    /// upstream has no manual models.
    pub fn list_manual_models_by_upstreams(
        &self,
        upstream_ids: &[String],
    ) -> anyhow::Result<Vec<(String, Vec<UpstreamModelConfig>)>> {
        let mut index = HashMap::new();
        let mut out: Vec<(String, Vec<UpstreamModelConfig>)> = Vec::new();
        for id in upstream_ids {
            index.entry(id.as_str()).or_insert_with(|| {
                out.push((id.clone(), Vec::new()));
                out.len() - 1
            });
        }
        if out.is_empty() {
            return Ok(out);
        }
        self.query(
            "SELECT upstream_id, config_json
             FROM upstream_manual_models
             WHERE upstream_id IN (SELECT CAST(value AS TEXT) FROM json_each(?))
             ORDER BY upstream_id, position",
            [encode(upstream_ids)],
            |row| {
                let upstream_id: String = row.get(0)?;
                let model = decode_manual_model(&row.get::<_, String>(1)?, &upstream_id)?;
                out[index[upstream_id.as_str()]].1.push(model);
                Ok(())
            },
        )?;
        Ok(out)
    }
}
