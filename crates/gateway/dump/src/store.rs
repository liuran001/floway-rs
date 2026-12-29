//! Dumps: rows in the database, bodies in files. Port of
//! `gateway/dump/src/dump-store.ts`, `record-wire.ts` and `storage-codec.ts`.
//!
//! What went over the wire for a record is one file of JSON, in which a large
//! body is but the name of a file of its own. `dump_record_blobs` ties those
//! to the record.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::pin::Pin;

use anyhow::{anyhow, bail};
use bytes::Bytes;
use floway_gateway_contracts::dump::{DumpMetadata, DumpUpstreamRef};
use floway_gateway_repo::row::Row;
use floway_gateway_repo::upstreams::{read_hue_column, read_kind_column};
use floway_gateway_repo::{Ctx, Repo};
use floway_platform::FileStore;
use futures_util::Stream;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::mpsc;

use crate::capture::{CaptureFile, EncodedCapture, StoredBody};
use crate::record::{HeaderLines, WriteBody, WriteRecord};
use crate::spill::{CapturedBody, DumpSession, RecordFile, SPILL_THRESHOLD_BYTES, Side};
use crate::wire::{Encoding, choose_encoding, content_type_of, encoding_of, render_body, write_json};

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
    /// Older records do not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encoding: Option<Encoding>,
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
    spill_threshold: usize,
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

/// The blobs a record is to own, and their index.
pub(crate) struct Blobs<'s> {
    session: &'s DumpSession,
    completed_at: i64,
    adopted: BTreeMap<String, i64>,
}

impl Blobs<'_> {
    /// `encodeCaptureBody`: a body as a capture has it.
    pub(crate) fn store(&mut self, body: CapturedBody, content_type: &str) -> anyhow::Result<StoredBody> {
        let body = match body {
            CapturedBody::Spilled(body) => {
                let index = body
                    .blob_index
                    .ok_or_else(|| anyhow!("dump file {} is the request of the client, not a blob", body.key))?;
                self.adopted.insert(body.key.clone(), index);
                return Ok(StoredBody::blob(body.key, body.encoding));
            }
            CapturedBody::Bytes(body) => body,
        };
        let encoding = encoding_of(&body, content_type);
        if body.len() < self.session.threshold() {
            return Ok(StoredBody::inline(body, encoding));
        }
        let side = self.session.next_blob();
        let file = self.session.file(side, self.completed_at);
        self.session.stage(std::slice::from_ref(&file))?;
        put_bytes(self.session.repo().files(), &file.key, &body)?;
        if let Side::Blob(index) = side {
            self.adopted.insert(file.key.clone(), index);
        }
        Ok(StoredBody::blob(file.key, encoding))
    }
}

impl DumpStore {
    pub fn new(repo: Repo) -> Self {
        Self {
            repo,
            spill_threshold: SPILL_THRESHOLD_BYTES,
        }
    }

    /// `spillThresholdBytes`: the length from which a body has its own file.
    #[must_use]
    pub fn with_spill_threshold(self, bytes: usize) -> Self {
        Self {
            spill_threshold: bytes,
            ..self
        }
    }

    pub(crate) fn open_session(&self, key_id: String, record_id: String, started_at: i64) -> DumpSession {
        DumpSession::new(self.repo.clone(), key_id, record_id, started_at, self.spill_threshold)
    }

    /// Writes the files before the row: a failure in between leaves files the
    /// sweep collects, not a record whose bodies are missing.
    pub(crate) async fn put(&self, session: DumpSession, record: WriteRecord) -> anyhow::Result<()> {
        self.repo.blocking(move |_| put(&session, record)).await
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

fn put(session: &DumpSession, record: WriteRecord) -> anyhow::Result<()> {
    let WriteRecord {
        metadata,
        capture,
        request_headers,
        request_body,
        response_headers,
        response_body,
        upstream,
    } = record;
    let (repo, key_id) = (session.repo(), session.key_id());
    let files = repo.files();
    let id = &metadata.persisted.id;
    let created_at = metadata.persisted.completed_at;

    let mut staged: Vec<RecordFile> = Vec::new();
    let mut add = |side| {
        staged.push(session.file(side, created_at));
        staged[staged.len() - 1].key.clone()
    };
    // One that was spilled has its file.
    let request_key = match &request_body {
        CapturedBody::Bytes(body) if !body.is_empty() => Some(add(Side::Request)),
        _ => None,
    };
    let response_key = match &response_body {
        WriteBody::Stream(_) => Some(add(Side::Response)),
        WriteBody::Bytes(body) if !body.is_empty() => Some(add(Side::Response)),
        _ => None,
    };
    let capture_key = add(Side::Upstream);
    session.stage(&staged)?;

    let request_descriptor = match (request_key, request_body) {
        (Some(key), CapturedBody::Bytes(body)) => {
            put_bytes(files, &key, &body)?;
            Some(BodyDescriptor {
                key,
                kind: BodyType::Bytes,
                encoding: Some(encoding_of(&body, content_type_of(&request_headers))),
            })
        }
        (_, CapturedBody::Spilled(body)) => Some(BodyDescriptor {
            key: body.key,
            kind: BodyType::Bytes,
            encoding: Some(body.encoding),
        }),
        (None, CapturedBody::Bytes(_)) => None,
    };
    let has_response = !matches!(response_body, WriteBody::None);
    let response_content_type = content_type_of(&response_headers);
    let response_descriptor = match (response_key, response_body) {
        (Some(key), WriteBody::Stream(events)) => {
            let texts = events.into_json(files)?;
            files.put_gzip_blocking::<anyhow::Error>(&key, |out| {
                texts.iter().try_for_each(|text| Ok(out.write_all(text.as_bytes())?))
            })?;
            Some(BodyDescriptor {
                key,
                kind: BodyType::Events,
                encoding: None,
            })
        }
        (Some(key), WriteBody::Bytes(body)) => {
            put_bytes(files, &key, &body)?;
            Some(BodyDescriptor {
                key,
                kind: BodyType::Bytes,
                encoding: Some(encoding_of(&body, response_content_type)),
            })
        }
        _ => None,
    };
    let mut blobs = Blobs {
        session,
        completed_at: created_at,
        adopted: BTreeMap::new(),
    };
    let capture = EncodedCapture::new(capture, response_content_type, upstream, files, &mut blobs)?;
    files.put_gzip_blocking(&capture_key, |out| capture.write(out))?;
    let capture_descriptor = BodyDescriptor {
        key: capture_key,
        kind: BodyType::Capture,
        encoding: None,
    };

    let descriptor = |body: &BodyDescriptor| serde_json::to_string(body);
    let request_descriptor = request_descriptor.as_ref().map(descriptor).transpose()?;
    let response_descriptor = response_descriptor.as_ref().map(descriptor).transpose()?;
    let capture_descriptor = descriptor(&capture_descriptor)?;
    let upstream_id = metadata.upstream.as_ref().map(|upstream| &upstream.id);
    let metadata_json = serde_json::to_string(&metadata.persisted)?;
    let request_headers = serde_json::to_string(&request_headers)?;
    let response_headers = has_response
        .then(|| serde_json::to_string(&response_headers))
        .transpose()?;
    let adopted = blobs.adopted.iter();
    let adopted: Vec<_> = adopted
        .map(|(key, index)| json!({ "fileKey": key, "blobIndex": index }))
        .collect();
    repo.call_blocking(|repo| {
        repo.atomic(|| {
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
                    capture_descriptor,
                ],
            )?;
            if !adopted.is_empty() {
                repo.run(
                    "INSERT INTO dump_record_blobs (key_id, record_id, blob_index, file_key)
                     SELECT ?, ?, json_extract(value, '$.blobIndex'), json_extract(value, '$.fileKey')
                     FROM json_each(?)",
                    params![key_id, id, serde_json::Value::from(adopted).to_string()],
                )?;
            }
            Ok(())
        })
    })
}

fn put_bytes(files: &FileStore, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
    files.put_gzip_blocking::<anyhow::Error>(key, |out| Ok(out.write_all(bytes)?))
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

pub(crate) fn open_body(files: &FileStore, key: &str) -> anyhow::Result<Box<dyn Read + Send>> {
    match files.open_gzip_blocking(key)? {
        Some(file) => Ok(Box::new(file)),
        None => bail!("dump body missing for key={key}"),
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
        // Read here, so that a missing or broken file is reported before the
        // answer starts. Large bodies are not in it.
        if let Some(body) = wire.upstream_body.take_if(|body| body.kind == BodyType::Capture) {
            let mut text = String::new();
            open_body(files, &body.key)?.read_to_string(&mut text)?;
            wire.capture = Some(CaptureFile::parse(&text, &context("capture"))?);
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
        let Some(body) = body else {
            return render_body(out, encoding_of(&[], content_type), &mut io::empty());
        };
        let encoding = match body.encoding {
            Some(encoding) => encoding,
            None => choose_encoding(&mut *open_body(&self.files, &body.key)?, content_type)?,
        };
        render_body(out, encoding, &mut *open_body(&self.files, &body.key)?)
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
                io::copy(&mut open_body(&self.files, &body.key)?, out)?;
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
        let capture = self.capture.take();
        let metadata = &self.metadata.persisted;
        out.write_all(b"{")?;
        if let Some(capture) = &capture {
            out.write_all(br#""capture":"#)?;
            capture.render_capture(out, &self.files)?;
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
        if let Some(upstream) = capture.as_ref().and_then(CaptureFile::upstream) {
            out.write_all(br#","upstream":"#)?;
            upstream.render(out, &self.files)?;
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
