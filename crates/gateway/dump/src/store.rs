//! Dumps: rows in the database, bodies in files. Port of
//! `gateway/dump/src/dump-store.ts`, `record-wire.ts` and `storage-codec.ts`.
//!
//! A body lives at `dumps/v1/{key}/{YYYYMMDDHH}/{record}-{uuid}.{side}.gz`.
//! The hour is there for people; what is kept and collected is up to the
//! `spilled_files` registry.

use std::io::{self, Read, Write};
use std::pin::Pin;

use anyhow::{anyhow, bail};
use bytes::Bytes;
use floway_gateway_contracts::dump::{DumpMetadata, DumpUpstreamRef};
use floway_gateway_repo::row::Row;
use floway_gateway_repo::spilled_files::SPILLED_FILE_STAGE_GRACE_MS;
use floway_gateway_repo::upstreams::{read_hue_column, read_kind_column};
use floway_gateway_repo::{Ctx, Repo};
use floway_json::date;
use floway_platform::FileStore;
use futures_util::Stream;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::mpsc;

use crate::capture::{CaptureFile, write_capture};
use crate::record::{HeaderLines, WriteBody, WriteRecord};
use crate::wire::{choose_encoding, content_type_of, render_body, write_json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum BodyType {
    Bytes,
    Events,
    Capture,
}

/// `DumpBodyDescriptor`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BodyDescriptor {
    key: String,
    #[serde(rename = "type")]
    kind: BodyType,
}

#[derive(Debug, Clone, Default)]
pub struct DumpListOptions {
    /// Only records older than this one.
    pub before: Option<String>,
    /// Only records whose id, path, model, upstream, status or error has this
    /// text, in any case.
    pub query: Option<String>,
    pub failures: bool,
    pub limit: i64,
    pub seen_upstreams: SeenUpstreams,
}

/// The upstreams that whom a dump is for may know of; `None` for all. The
/// others are as if deleted, and what they were sent and answered is left out.
pub type SeenUpstreams = Option<Vec<String>>;

fn seen_upstreams_param(seen: &SeenUpstreams) -> Option<String> {
    seen.as_ref().map(|ids| json!(ids).to_string())
}

/// The JSON of a `DumpRecord`, piece by piece.
pub type DumpWireStream = Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>;

#[derive(Clone)]
pub struct DumpStore {
    repo: Repo,
}

fn read_json<T: DeserializeOwned>(text: &str, context: impl FnOnce() -> String) -> anyhow::Result<T> {
    floway_json::from_js_text(text).map_err(|error| {
        let detail = format!("Invalid {}: {error}", context());
        anyhow!(error).context(detail)
    })
}

/// An upstream that was deleted since, or that never was, has no name.
fn read_upstream(row: &Row<'_>) -> anyhow::Result<Option<DumpUpstreamRef>> {
    let id: Option<String> = row.get("upstream_id")?;
    let name: Option<String> = row.get("upstream_name")?;
    let (Some(id), Some(name)) = (id, name) else {
        return Ok(None);
    };
    Ok(Some(DumpUpstreamRef {
        kind: read_kind_column(row, "upstream_kind", &id)?,
        hue: read_hue_column(row, "upstream_hue", &id)?,
        name,
        id,
    }))
}

fn read_metadata(row: &Row<'_>) -> anyhow::Result<DumpMetadata> {
    let id: String = row.get("id")?;
    let text: String = row.get("meta_json")?;
    Ok(DumpMetadata {
        persisted: read_json(&text, || format!("dump record {id} metadata"))?,
        upstream: read_upstream(row)?,
    })
}

/// Hands the rows to code whose errors are not SQLite's.
fn rows<T>(
    repo: &Ctx<'_>,
    sql: &str,
    params: impl rusqlite::Params,
    map: impl Fn(&Row<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<Vec<T>> {
    repo.all(sql, params, |row| Ok(map(row)))?.into_iter().collect()
}

/// Its first parameter is [`seen_upstreams_param`].
const DUMP_SOURCE: &str = "FROM dump_records d LEFT JOIN upstreams u ON u.id = d.upstream_id \
     AND (?1 IS NULL OR u.id IN (SELECT value FROM json_each(?1))) \
     JOIN api_keys k ON k.id = d.key_id AND k.deleted_at IS NULL AND k.dump_retention_seconds IS NOT NULL";
const UPSTREAM_COLUMNS: &str = "d.upstream_id, u.name AS upstream_name, u.kind AS upstream_kind, u.hue AS upstream_hue";

/// Names the files of one record.
struct BodyPaths<'r> {
    repo: &'r Repo,
    prefix: String,
    staged: Vec<serde_json::Value>,
}

impl BodyPaths<'_> {
    fn add(&mut self, side: &str, owner_kind: &str) -> String {
        let mut uuid = self.repo.random_bytes::<16>();
        uuid[6] = (uuid[6] & 0x0f) | 0x40;
        uuid[8] = (uuid[8] & 0x3f) | 0x80;
        let hex = floway_json::encode_hex(&uuid);
        let key = format!(
            "{}-{}-{}-{}-{}-{}.{side}.gz",
            self.prefix,
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        );
        self.staged.push(json!({ "fileKey": key, "ownerKind": owner_kind }));
        key
    }
}

impl DumpStore {
    pub fn new(repo: Repo) -> Self {
        Self { repo }
    }

    /// Writes the files before the row: a failure in between leaves files the
    /// sweep collects, not a record whose bodies are missing.
    pub async fn put(&self, key_id: String, record: WriteRecord) -> anyhow::Result<()> {
        self.repo.blocking(move |repo| put(repo, &key_id, record)).await
    }

    /// Newest first. Records past the key's retention are left out even before
    /// they are deleted.
    pub async fn list(&self, key_id: String, options: DumpListOptions) -> anyhow::Result<Vec<DumpMetadata>> {
        self.repo.call(move |repo| list(repo, &key_id, options)).await
    }

    /// The record as the dashboard reads it, or `None` if it is not kept.
    pub async fn open_wire_stream(
        &self,
        key_id: String,
        record_id: String,
        seen_upstreams: SeenUpstreams,
    ) -> anyhow::Result<Option<DumpWireStream>> {
        let wire = self
            .repo
            .blocking(move |repo| RecordWire::open(repo, &key_id, &record_id, &seen_upstreams))
            .await?;
        Ok(wire.map(RecordWire::into_stream))
    }

    /// Deletes up to `limit` records of the key that are past its retention,
    /// or any if the key keeps none. How many there were.
    pub async fn delete_expired_batch(&self, key_id: String, now: i64, limit: i64) -> anyhow::Result<i64> {
        self.repo
            .call(move |repo| delete_expired_batch(repo, &key_id, now, limit))
            .await
    }

    pub async fn find_oldest_created_at(&self, key_id: String) -> anyhow::Result<Option<i64>> {
        self.repo
            .call(move |repo| {
                repo.first(
                    "SELECT created_at FROM dump_records WHERE key_id = ? ORDER BY created_at LIMIT 1",
                    [key_id],
                    |row| row.get(0),
                )
            })
            .await
    }
}

fn put(repo: &Repo, key_id: &str, record: WriteRecord) -> anyhow::Result<()> {
    let WriteRecord {
        metadata,
        capture,
        request_headers,
        request_body,
        response_headers,
        response_body,
        upstream,
    } = record;
    let files = repo.files();
    let id = &metadata.persisted.id;
    let created_at = metadata.persisted.completed_at;

    let hour: String = date::iso_string(created_at)[..13]
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    let mut paths = BodyPaths {
        repo,
        prefix: format!("dumps/v1/{key_id}/{hour}/{id}"),
        staged: Vec::new(),
    };
    let is_stored = |body: &WriteBody| match body {
        WriteBody::Stream(_) => true,
        WriteBody::Bytes(body) => !body.is_empty(),
        WriteBody::None => false,
    };
    let has_upstream = capture.is_some() || upstream.as_ref().is_some_and(|upstream| is_stored(&upstream.body));
    let request_key = (request_body.decoded_length > 0).then(|| paths.add("req", "dump-request"));
    let response_key = is_stored(&response_body).then(|| paths.add("resp", "dump-response"));
    let upstream_key = has_upstream.then(|| paths.add("resp.up", "dump-response-upstream"));
    if !paths.staged.is_empty() {
        let staged = serde_json::Value::from(paths.staged).to_string();
        let collect_after = repo.now_ms() + SPILLED_FILE_STAGE_GRACE_MS;
        repo.call_blocking(|repo| {
            repo.run(
                "INSERT INTO spilled_files (file_key, owner_kind, owner_key, state, collect_after)
                 SELECT
                   json_extract(value, '$.fileKey'),
                   json_extract(value, '$.ownerKind'),
                   json_array(?, ?),
                   'staged',
                   ?
                 FROM json_each(?)",
                params![key_id, id, collect_after, staged],
            )
        })?;
    }

    let descriptor =
        |key: String, kind| -> anyhow::Result<String> { Ok(serde_json::to_string(&BodyDescriptor { key, kind })?) };
    let request_descriptor = match request_key {
        Some(key) => {
            files.put_blocking(&key, &request_body.gzip)?;
            Some(descriptor(key, BodyType::Bytes)?)
        }
        None => None,
    };
    let has_response = !matches!(response_body, WriteBody::None);
    let response_descriptor = match response_key {
        Some(key) => {
            let kind = put_body(files, &key, response_body)?;
            Some(descriptor(key, kind)?)
        }
        None => None,
    };
    let upstream_descriptor = match (upstream_key, capture, upstream) {
        (Some(key), Some(capture), upstream) => {
            files.put_gzip_blocking(&key, |out| {
                write_capture(out, capture, content_type_of(&response_headers), upstream, files)
            })?;
            Some(descriptor(key, BodyType::Capture)?)
        }
        (Some(key), None, Some(upstream)) => {
            let kind = put_body(files, &key, upstream.body)?;
            Some(descriptor(key, kind)?)
        }
        _ => None,
    };

    let upstream_id = metadata.upstream.as_ref().map(|upstream| &upstream.id);
    let metadata_json = serde_json::to_string(&metadata.persisted)?;
    let request_headers = serde_json::to_string(&request_headers)?;
    let response_headers = has_response
        .then(|| serde_json::to_string(&response_headers))
        .transpose()?;
    repo.call_blocking(|repo| {
        repo.run(
            "INSERT INTO dump_records
             (key_id, id, created_at, upstream_id, meta_json, request_headers_json, response_headers_json, request_body_descriptor, response_body_descriptor, response_upstream_body_descriptor)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                key_id,
                id,
                created_at,
                upstream_id,
                metadata_json,
                request_headers,
                response_headers,
                request_descriptor,
                response_descriptor,
                upstream_descriptor,
            ],
        )
    })?;
    Ok(())
}

fn put_body(files: &FileStore, key: &str, body: WriteBody) -> anyhow::Result<BodyType> {
    let (texts, bytes, kind) = match body {
        WriteBody::Stream(events) => (events.into_json(files)?, Bytes::new(), BodyType::Events),
        WriteBody::Bytes(bytes) => (Vec::new(), bytes, BodyType::Bytes),
        WriteBody::None => unreachable!("an absent body has no file"),
    };
    files.put_gzip_blocking::<anyhow::Error>(key, |out| {
        for text in &texts {
            out.write_all(text.as_bytes())?;
        }
        out.write_all(&bytes)?;
        Ok(())
    })?;
    Ok(kind)
}

fn list(repo: Ctx<'_>, key_id: &str, options: DumpListOptions) -> anyhow::Result<Vec<DumpMetadata>> {
    let before = match options.before {
        Some(before) => {
            let created_at: Option<i64> = repo.first(
                "SELECT created_at FROM dump_records WHERE key_id = ? AND id = ?",
                [key_id, &before],
                |row| row.get(0),
            )?;
            match created_at {
                Some(created_at) => Some((before, created_at)),
                None => return Ok(Vec::new()),
            }
        }
        None => None,
    };

    // Ids order the records of one millisecond, so that a page neither
    // repeats nor skips any.
    let mut conditions = String::from("d.key_id = ? AND d.created_at >= ? - k.dump_retention_seconds * 1000");
    let mut params: Vec<SqlValue> = vec![
        seen_upstreams_param(&options.seen_upstreams).into(),
        key_id.to_owned().into(),
        repo.now_ms().into(),
    ];
    if let Some((id, created_at)) = before {
        conditions.push_str(" AND (d.created_at < ? OR (d.created_at = ? AND d.id < ?))");
        params.extend([created_at.into(), created_at.into(), id.into()]);
    }
    if options.failures {
        conditions.push_str(
            " AND (json_type(d.meta_json, '$.error') != 'null' OR json_extract(d.meta_json, '$.status') >= 400)",
        );
    }
    if let Some(query) = options.query.filter(|query| !query.is_empty()) {
        conditions.push_str(" AND instr(lower(d.id || ' ' || coalesce(json_extract(d.meta_json, '$.path'), '') || ' ' || coalesce(json_extract(d.meta_json, '$.model'), '') || ' ' || coalesce(u.name, '') || ' ' || coalesce(json_extract(d.meta_json, '$.status'), '') || ' ' || coalesce(json_extract(d.meta_json, '$.error.reason'), json_extract(d.meta_json, '$.error.kind'), '')), lower(?)) > 0");
        params.push(query.into());
    }
    params.push(options.limit.into());
    rows(
        &repo,
        &format!(
            "SELECT d.id, d.meta_json, {UPSTREAM_COLUMNS} {DUMP_SOURCE} WHERE {conditions} \
             ORDER BY d.created_at DESC, d.id DESC LIMIT ?"
        ),
        params_from_iter(params),
        read_metadata,
    )
}

fn delete_expired_batch(repo: Ctx<'_>, key_id: &str, now: i64, limit: i64) -> anyhow::Result<i64> {
    let deleted = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> anyhow::Result<i64> {
        Ok(i64::try_from(repo.all(sql, params, |row| row.get::<_, i64>(0))?.len())?)
    };
    // A trigger retires the files of a deleted row, and SQLite may count its
    // writes too, hence the returned rows.
    // https://www.sqlite.org/c3ref/total_changes.html
    let expired = deleted(
        "DELETE FROM dump_records WHERE rowid IN (
           SELECT records.rowid
           FROM api_keys
           CROSS JOIN dump_records AS records
           WHERE api_keys.id = ?
             AND api_keys.deleted_at IS NULL
             AND api_keys.dump_retention_seconds IS NOT NULL
             AND records.key_id = api_keys.id
             AND records.created_at < ? - api_keys.dump_retention_seconds * 1000
           ORDER BY records.created_at, records.rowid
           LIMIT ?
         )
         RETURNING rowid",
        params![key_id, now, limit],
    )?;
    if expired >= limit {
        return Ok(expired);
    }
    // The key is null while its retention is on, which spares the search.
    let unkept = deleted(
        "DELETE FROM dump_records WHERE rowid IN (
           SELECT records.rowid FROM dump_records AS records
           WHERE records.key_id = (
             SELECT ? WHERE NOT EXISTS (
               SELECT 1 FROM api_keys
               WHERE api_keys.id = ?
                 AND api_keys.deleted_at IS NULL
                 AND api_keys.dump_retention_seconds IS NOT NULL
             )
           )
           ORDER BY records.created_at, records.rowid
           LIMIT ?
         )
         RETURNING rowid",
        params![key_id, key_id, limit - expired],
    )?;
    Ok(expired + unkept)
}

/// `RecordWireInput`: a record whose bodies are still in their files.
struct RecordWire {
    files: FileStore,
    metadata: DumpMetadata,
    request_headers: HeaderLines,
    request_body: Option<BodyDescriptor>,
    /// `None` when no response was captured.
    response_headers: Option<HeaderLines>,
    /// `None` with headers when the response was empty.
    response_body: Option<BodyDescriptor>,
    capture: Option<CaptureFile>,
    /// The upstream's view, when it has a file of its own.
    upstream_body: Option<BodyDescriptor>,
}

fn open_body(files: &FileStore, body: &BodyDescriptor) -> anyhow::Result<Box<dyn Read + Send>> {
    match files.open_gzip_blocking(&body.key)? {
        Some(file) => Ok(Box::new(file)),
        None => bail!("dump body missing for key={}", body.key),
    }
}

impl RecordWire {
    fn open(
        repo: &Repo,
        key_id: &str,
        record_id: &str,
        seen_upstreams: &SeenUpstreams,
    ) -> anyhow::Result<Option<Self>> {
        let context = |part: &str| format!("dump record {record_id} {part}");
        let files = repo.files();
        let found = repo.call_blocking(|repo| {
            rows(
                &repo,
                &format!(
                    "SELECT d.id, {UPSTREAM_COLUMNS}, d.meta_json, d.request_headers_json, d.response_headers_json, \
                     d.request_body_descriptor, d.response_body_descriptor, d.response_upstream_body_descriptor \
                     {DUMP_SOURCE} \
                     WHERE d.key_id = ? AND d.id = ? AND d.created_at >= ? - k.dump_retention_seconds * 1000"
                ),
                params![seen_upstreams_param(seen_upstreams), key_id, record_id, repo.now_ms()],
                |row| {
                    let body = |column: &'static str, part: &str| -> anyhow::Result<Option<BodyDescriptor>> {
                        let text: Option<String> = row.get(column)?;
                        text.map(|text| read_json(&text, || context(part))).transpose()
                    };
                    let response_headers: Option<String> = row.get("response_headers_json")?;
                    Ok(Self {
                        files: files.clone(),
                        metadata: read_metadata(row)?,
                        request_headers: read_json(&row.get::<_, String>("request_headers_json")?, || {
                            context("request headers")
                        })?,
                        request_body: body("request_body_descriptor", "request body descriptor")?,
                        response_headers: response_headers
                            .map(|text| read_json(&text, || context("response headers")))
                            .transpose()?,
                        response_body: body("response_body_descriptor", "response body descriptor")?,
                        capture: None,
                        upstream_body: body("response_upstream_body_descriptor", "upstream response body descriptor")?,
                    })
                },
            )
        })?;
        let Some(mut wire) = found.into_iter().next() else {
            return Ok(None);
        };
        // Opened here, so that a missing or broken file is reported before the
        // answer starts.
        if let Some(body) = wire.upstream_body.take_if(|body| body.kind == BodyType::Capture) {
            wire.capture = Some(CaptureFile::open(open_body(&wire.files, &body)?)?);
        }
        if let Some(seen) = seen_upstreams {
            if wire.metadata.upstream.is_none() {
                wire.upstream_body = None;
            }
            if let Some(capture) = &mut wire.capture {
                capture.hide_others(seen, wire.metadata.upstream.is_some());
            }
        }
        Ok(Some(wire))
    }

    fn render_bytes(
        &self,
        out: &mut dyn Write,
        body: Option<&BodyDescriptor>,
        content_type: &str,
    ) -> anyhow::Result<()> {
        let open = || -> anyhow::Result<Box<dyn Read + Send>> {
            match body {
                Some(body) => open_body(&self.files, body),
                None => Ok(Box::new(io::empty())),
            }
        };
        let encoding = choose_encoding(&mut *open()?, content_type)?;
        render_body(out, encoding, &mut *open()?)
    }

    fn render_stored(
        &self,
        out: &mut dyn Write,
        body: Option<&BodyDescriptor>,
        content_type: &str,
    ) -> anyhow::Result<()> {
        match body {
            Some(body) if body.kind == BodyType::Events => {
                out.write_all(br#"{"type":"stream","events":"#)?;
                io::copy(&mut open_body(&self.files, body)?, out)?;
            }
            body => {
                out.write_all(br#"{"type":"bytes","body":"#)?;
                self.render_bytes(out, body, content_type)?;
            }
        }
        out.write_all(b"}")?;
        Ok(())
    }

    /// `renderDumpRecordWire`.
    fn render(mut self, out: &mut dyn Write) -> anyhow::Result<()> {
        let mut capture = self.capture.take();
        let metadata = &self.metadata.persisted;
        out.write_all(b"{")?;
        if let Some(capture) = &mut capture {
            out.write_all(br#""capture":"#)?;
            capture.render_capture(out)?;
            out.write_all(b",")?;
        }
        out.write_all(br#""meta":"#)?;
        write_json(out, &self.metadata)?;
        out.write_all(br#","request":{"method":"#)?;
        write_json(out, &metadata.method)?;
        out.write_all(br#","path":"#)?;
        write_json(out, &metadata.path)?;
        out.write_all(br#","headers":"#)?;
        write_json(out, &self.request_headers)?;
        out.write_all(br#","body":"#)?;
        self.render_bytes(out, self.request_body.as_ref(), content_type_of(&self.request_headers))?;
        out.write_all(br#"},"response":{"status":"#)?;
        write_json(out, &metadata.status)?;
        out.write_all(br#","headers":"#)?;
        let headers = self.response_headers.as_ref();
        write_json(out, headers.unwrap_or(&Vec::new()))?;
        out.write_all(br#","body":"#)?;
        match headers {
            None => out.write_all(br#"{"type":"none"}"#)?,
            Some(headers) => self.render_stored(out, self.response_body.as_ref(), content_type_of(headers))?,
        }
        if let Some(capture) = capture.as_mut().filter(|capture| capture.has_upstream()) {
            out.write_all(br#","upstream":"#)?;
            capture.render_upstream(out)?;
        } else if let Some(body) = &self.upstream_body {
            // Its status and headers were not kept in this older form.
            out.write_all(br#","upstream":{"status":null,"headers":[],"body":"#)?;
            self.render_stored(out, Some(body), "")?;
            out.write_all(b"}")?;
        }
        out.write_all(b"}}")?;
        Ok(())
    }

    /// Renders on the blocking pool, as fast as the stream is read.
    fn into_stream(self) -> DumpWireStream {
        let (sender, mut receiver) = mpsc::channel(1);
        tokio::task::spawn_blocking(move || {
            let mut out = io::BufWriter::with_capacity(PIECE_BYTES, Pieces(sender.clone()));
            let result = self.render(&mut out).and_then(|()| Ok(out.flush()?));
            if let Err(error) = result {
                // Dropping the writer would send what it still holds.
                let _ = out.into_parts();
                let error = error.downcast().unwrap_or_else(io::Error::other);
                // The reader may be gone, and is then why this failed.
                let _ = sender.blocking_send(Err(error));
            }
        });
        Box::pin(futures_util::stream::poll_fn(move |cx| receiver.poll_recv(cx)))
    }
}

const PIECE_BYTES: usize = 64 * 1024;

struct Pieces(mpsc::Sender<io::Result<Bytes>>);

impl Write for Pieces {
    fn write(&mut self, piece: &[u8]) -> io::Result<usize> {
        self.0
            .blocking_send(Ok(Bytes::copy_from_slice(piece)))
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Ok(piece.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
