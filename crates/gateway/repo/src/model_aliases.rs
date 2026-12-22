//! Model aliases. Port of `SqlModelAliasesRepo` in `gateway/repo/src/sql.ts`
//! and its `model-alias-codecs.ts`.
//!
//! `targets` and `announcedMetadata` are stored JSON the TypeScript repo
//! casts without validating, so they stay JSON values here: a row reads back
//! exactly as `JSON.parse` would give it, and writes back as `JSON.stringify`
//! would write it.

use anyhow::Context as _;
use floway_upstream_shared::endpoints::{ModelKind, parse_model_kind};
use rusqlite::{Row, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ctx::Ctx;

/// `AliasSelection`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AliasSelection {
    Random,
    FirstAvailable,
}

impl AliasSelection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Random => "random",
            Self::FirstAvailable => "first-available",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelAliasRecord {
    /// Server-issued row handle, stable across renames; `name` is
    /// operator-owned public data.
    pub id: String,
    pub name: String,
    pub kind: ModelKind,
    pub selection: AliasSelection,
    /// `None` = derive at render time from targets and rules.
    pub display_name: Option<String>,
    pub visible_in_models_list: bool,
    /// `AliasTarget[]`; order matters for `first-available`.
    pub targets: Value,
    /// `AnnouncedMetadata`; `None` = compute the announced payload from the
    /// targets at listing time.
    pub announced_metadata: Option<Value>,
    pub sort_order: i64,
    pub created_at: String,
    pub updated_at: String,
}

const MODEL_ALIAS_COLUMNS: &str = "id, name, kind, selection, display_name, visible_in_models_list, targets, announced_metadata_json, sort_order, created_at, updated_at";

/// `parseStoredJson`: the message names the row; the parse error is its cause.
fn parse_stored_json(raw: &str, message: impl FnOnce() -> String) -> anyhow::Result<Value> {
    floway_json::parse_as_js(raw).with_context(message)
}

fn to_model_alias_record(row: &Row<'_>) -> anyhow::Result<ModelAliasRecord> {
    let id: String = row.get("id")?;
    let name: String = row.get("name")?;
    let kind = parse_model_kind(
        &Value::String(row.get("kind")?),
        &format!("model_aliases.kind for {name}"),
    )?;
    // `row.selection as AliasSelection`: the column's CHECK admits only the two.
    let selection = match row.get::<_, String>("selection")?.as_str() {
        "random" => AliasSelection::Random,
        _ => AliasSelection::FirstAvailable,
    };
    let targets: String = row.get("targets")?;
    let targets = parse_stored_json(&targets, || {
        format!("model_aliases.targets JSON is malformed for id={id}")
    })?;
    let announced: Option<String> = row.get("announced_metadata_json")?;
    let announced_metadata = announced
        .map(|raw| {
            parse_stored_json(&raw, || {
                format!("model_aliases.announced_metadata_json JSON is malformed for id={id}")
            })
        })
        .transpose()?;
    Ok(ModelAliasRecord {
        name,
        kind,
        selection,
        display_name: row.get("display_name")?,
        visible_in_models_list: row.get::<_, i64>("visible_in_models_list")? != 0,
        targets,
        announced_metadata,
        sort_order: row.get("sort_order")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        id,
    })
}

fn encode(value: &Value) -> String {
    serde_json::to_string(value).expect("a JSON value serializes")
}

pub struct ModelAliases<'c>(pub(crate) Ctx<'c>);

impl ModelAliases<'_> {
    fn query(&self, sql: &str, params: impl rusqlite::Params) -> anyhow::Result<Vec<ModelAliasRecord>> {
        let mut stmt = self.0.conn.prepare_cached(sql)?;
        let mut rows = stmt.query(params)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(to_model_alias_record(row)?);
        }
        Ok(out)
    }

    pub fn list(&self) -> anyhow::Result<Vec<ModelAliasRecord>> {
        self.query(
            &format!("SELECT {MODEL_ALIAS_COLUMNS} FROM model_aliases ORDER BY sort_order, created_at"),
            [],
        )
    }

    pub fn get_by_name(&self, name: &str) -> anyhow::Result<Option<ModelAliasRecord>> {
        Ok(self
            .query(
                &format!("SELECT {MODEL_ALIAS_COLUMNS} FROM model_aliases WHERE name = ?"),
                [name],
            )?
            .into_iter()
            .next())
    }

    pub fn get_by_id(&self, id: &str) -> anyhow::Result<Option<ModelAliasRecord>> {
        Ok(self
            .query(
                &format!("SELECT {MODEL_ALIAS_COLUMNS} FROM model_aliases WHERE id = ?"),
                [id],
            )?
            .into_iter()
            .next())
    }

    pub fn insert(&self, record: &ModelAliasRecord) -> anyhow::Result<()> {
        self.0.run(
            &format!("INSERT INTO model_aliases ({MODEL_ALIAS_COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"),
            params![
                record.id,
                record.name,
                record.kind.as_str(),
                record.selection.as_str(),
                record.display_name,
                i64::from(record.visible_in_models_list),
                encode(&record.targets),
                record.announced_metadata.as_ref().map(encode),
                record.sort_order,
                record.created_at,
                record.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn update(&self, record: &ModelAliasRecord) -> anyhow::Result<()> {
        let changes = self.0.run(
            "UPDATE model_aliases SET
           name = ?,
           kind = ?,
           selection = ?,
           display_name = ?,
           visible_in_models_list = ?,
           targets = ?,
           announced_metadata_json = ?,
           sort_order = ?,
           created_at = ?,
           updated_at = ?
         WHERE id = ?",
            params![
                record.name,
                record.kind.as_str(),
                record.selection.as_str(),
                record.display_name,
                i64::from(record.visible_in_models_list),
                encode(&record.targets),
                record.announced_metadata.as_ref().map(encode),
                record.sort_order,
                record.created_at,
                record.updated_at,
                record.id,
            ],
        )?;
        if changes == 0 {
            anyhow::bail!("alias {} not found", record.id);
        }
        Ok(())
    }

    pub fn delete(&self, id: &str) -> anyhow::Result<bool> {
        Ok(self.0.run("DELETE FROM model_aliases WHERE id = ?", [id])? > 0)
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM model_aliases", [])?;
        Ok(())
    }
}
