//! When each API key's expired rows are next due for deletion. Port of
//! `gateway/repo/src/expiration-sweeps-sql.ts`.

use anyhow::Context as _;
use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::ctx::Ctx;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExpirationDomain {
    Responses,
    Dumps,
}

impl ExpirationDomain {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Responses => "responses",
            Self::Dumps => "dumps",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpirationSweepClaim {
    pub domain: ExpirationDomain,
    pub key_id: String,
    pub revision: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum ExpirationSweepCompletion {
    /// Nothing expired is left; `None` when nothing is stored either.
    Drained { next_due_at: Option<i64> },
    /// The batch limit ended the sweep early.
    Partial { retry_at: i64 },
}

/// Tables whose rows may predate sweep scheduling.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BackfillSource {
    DumpRecords,
    ResponsesItems,
    ResponsesSnapshots,
}

impl BackfillSource {
    /// Table, sweep domain and API key column.
    fn config(self) -> (&'static str, ExpirationDomain, &'static str) {
        match self {
            Self::DumpRecords => ("dump_records", ExpirationDomain::Dumps, "key_id"),
            Self::ResponsesItems => ("responses_items", ExpirationDomain::Responses, "api_key_id"),
            Self::ResponsesSnapshots => ("responses_snapshots", ExpirationDomain::Responses, "api_key_id"),
        }
    }

    fn from_table(table: &str) -> Option<Self> {
        [Self::DumpRecords, Self::ResponsesItems, Self::ResponsesSnapshots]
            .into_iter()
            .find(|source| source.config().0 == table)
    }
}

/// `dumpBodyDescriptorSchema`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DumpBodyDescriptor {
    key: String,
    #[serde(rename = "type")]
    _kind: DumpBodyKind,
    #[serde(default, rename = "encoding")]
    _encoding: Option<DumpBodyEncoding>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum DumpBodyEncoding {
    Utf8,
    Base64,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum DumpBodyKind {
    Bytes,
    Events,
    Capture,
}

/// Descriptor column, owner kind, and what an error calls the body.
const DUMP_BODIES: [(&str, &str, &str); 3] = [
    ("request_body_descriptor", "dump-request", "request"),
    ("response_body_descriptor", "dump-response", "response"),
    (
        "response_upstream_body_descriptor",
        "dump-response-upstream",
        "upstream response",
    ),
];

pub struct ExpirationSweeps<'c>(pub(crate) Ctx<'c>);

impl ExpirationSweeps<'_> {
    /// Schedules sweeps for up to `limit` rows older than sweep tracking,
    /// shared evenly between the tables not yet done.
    pub fn backfill_cleanup_tracking(&self, limit: i64) -> anyhow::Result<()> {
        anyhow::ensure!(limit > 0, "Retention cleanup backfill limit must be positive: {limit}");
        let sources = self.0.all(
            "SELECT source, next_rowid FROM cleanup_backfills WHERE complete = 0 ORDER BY source",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )?;
        let mut remaining = limit;
        for ((table, cursor), left) in sources.iter().zip((1..=sources.len() as i64).rev()) {
            if remaining <= 0 {
                break;
            }
            let source = BackfillSource::from_table(table)
                .ok_or_else(|| anyhow::anyhow!("Unknown retention cleanup backfill source: {table}"))?;
            remaining -= self.backfill_source(source, *cursor, (remaining / left).max(1))?;
        }
        Ok(())
    }

    /// The number of rows read.
    fn backfill_source(&self, source: BackfillSource, cursor: i64, limit: i64) -> anyhow::Result<i64> {
        let (table, domain, key_column) = source.config();
        let rows = self.0.all(
            &format!("SELECT rowid, {key_column} FROM {table} WHERE rowid > ? ORDER BY rowid LIMIT ?"),
            [cursor, limit],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )?;
        let next_rowid = rows.last().map_or(cursor, |(rowid, _)| *rowid);
        if !rows.is_empty() {
            let mut seen = std::collections::HashSet::new();
            let key_ids: Vec<&str> = rows
                .iter()
                .map(|(_, key_id)| key_id.as_str())
                .filter(|key_id| seen.insert(*key_id))
                .collect();
            self.0.run(
                "INSERT INTO expiration_sweeps (domain, key_id, due_at)
                 SELECT ?, value, 0 FROM json_each(?)
                 WHERE true
                 ON CONFLICT (domain, key_id) DO UPDATE SET
                   due_at = 0,
                   revision = expiration_sweeps.revision + 1
                 WHERE expiration_sweeps.claim_token IS NOT NULL
                    OR expiration_sweeps.due_at > 0",
                params![domain.as_str(), serde_json::to_string(&key_ids)?],
            )?;
            if source == BackfillSource::DumpRecords {
                self.register_dump_files(cursor, next_rowid)?;
            }
        }
        let read = i64::try_from(rows.len())?;
        self.0.run(
            "UPDATE cleanup_backfills
             SET next_rowid = MAX(next_rowid, ?), complete = MAX(complete, ?)
             WHERE source = ?",
            params![next_rowid, read < limit, table],
        )?;
        Ok(read)
    }

    /// Records the files the dump records in `(after, through]` own.
    fn register_dump_files(&self, after: i64, through: i64) -> anyhow::Result<()> {
        let rows = self.0.all(
            "SELECT key_id, id, request_body_descriptor, response_body_descriptor, response_upstream_body_descriptor
             FROM dump_records WHERE rowid > ? AND rowid <= ? ORDER BY rowid",
            [after, through],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    [row.get::<_, Option<String>>(2)?, row.get(3)?, row.get(4)?],
                ))
            },
        )?;
        let mut files = Vec::new();
        for (key_id, record_id, descriptors) in rows {
            for ((_, owner_kind, body), descriptor) in DUMP_BODIES.iter().zip(descriptors) {
                let Some(descriptor) = descriptor else { continue };
                let descriptor: DumpBodyDescriptor = serde_json::from_str(&descriptor).with_context(|| {
                    format!(
                        "Invalid dump record {key_id}/{record_id} {body} body descriptor during expiration backfill"
                    )
                })?;
                files.push((descriptor.key, *owner_kind, key_id.clone(), record_id.clone()));
            }
        }
        for file in files {
            self.0.run(
                "INSERT INTO spilled_files (file_key, owner_kind, owner_key, state, collect_after)
                 VALUES (?, ?, json_array(?, ?), 'owned', NULL)
                 ON CONFLICT (file_key) DO NOTHING",
                file,
            )?;
        }
        Ok(())
    }

    /// Moves the key's sweep up to `due_at` if it is not due earlier.
    pub fn schedule(&self, domain: ExpirationDomain, key_id: &str, due_at: i64) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO expiration_sweeps (domain, key_id, due_at) VALUES (?, ?, ?)
             ON CONFLICT (domain, key_id) DO UPDATE SET
               due_at = MIN(expiration_sweeps.due_at, excluded.due_at),
               revision = expiration_sweeps.revision + 1",
            params![domain.as_str(), key_id, due_at],
        )?;
        Ok(())
    }

    /// Claims the longest-due sweep.
    pub fn claim(
        &self,
        token: &str,
        now: i64,
        stale_claimed_before: i64,
    ) -> anyhow::Result<Option<ExpirationSweepClaim>> {
        self.0.run(
            "UPDATE expiration_sweeps
             SET claim_token = ?, claimed_at = ?
             WHERE (domain, key_id) = (
               SELECT domain, key_id FROM expiration_sweeps
               WHERE due_at <= ? AND (claim_token IS NULL OR claimed_at < ?)
               ORDER BY due_at, key_id, domain
               LIMIT 1
             )",
            params![token, now, now, stale_claimed_before],
        )?;
        let claimed = self.0.first(
            "SELECT domain, key_id, revision FROM expiration_sweeps WHERE claim_token = ?",
            [token],
            |row| Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?)),
        )?;
        claimed
            .map(|(domain, key_id, revision)| {
                Ok(ExpirationSweepClaim {
                    domain: match domain.as_str() {
                        "responses" => ExpirationDomain::Responses,
                        "dumps" => ExpirationDomain::Dumps,
                        _ => anyhow::bail!("Unknown expiration sweep domain: {domain}"),
                    },
                    key_id,
                    revision,
                })
            })
            .transpose()
    }

    /// Ends the claim. A sweep scheduled again since `expected_revision` keeps
    /// its earlier due time.
    pub fn complete(
        &self,
        token: &str,
        expected_revision: i64,
        completion: ExpirationSweepCompletion,
    ) -> anyhow::Result<()> {
        let (partial, next_due_at) = match completion {
            ExpirationSweepCompletion::Partial { retry_at } => (true, retry_at),
            ExpirationSweepCompletion::Drained {
                next_due_at: Some(next_due_at),
            } => (false, next_due_at),
            ExpirationSweepCompletion::Drained { next_due_at: None } => {
                return self.0.atomic(|| {
                    self.0.run(
                        "DELETE FROM expiration_sweeps WHERE claim_token = ? AND revision = ?",
                        params![token, expected_revision],
                    )?;
                    self.0.run(
                        "UPDATE expiration_sweeps SET claim_token = NULL, claimed_at = NULL WHERE claim_token = ?",
                        [token],
                    )?;
                    Ok(())
                });
            }
        };
        self.0.run(
            "UPDATE expiration_sweeps
             SET due_at = CASE WHEN revision = ? OR ? THEN ? ELSE MIN(due_at, ?) END,
                 claim_token = NULL,
                 claimed_at = NULL
             WHERE claim_token = ?",
            params![expected_revision, partial, next_due_at, next_due_at, token],
        )?;
        Ok(())
    }
}
