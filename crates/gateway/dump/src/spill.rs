//! The bodies of a request while it is served. Port of
//! `gateway/dump/src/body-writer.ts` and of the sessions of `dump-store.ts`.
//!
//! A small body stays in memory until its record is written. A large one goes
//! straight into a gzip file of its own, which `spilled_files` knows as staged
//! until the record adopts it.

use std::io::Write as _;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Context as _;
use bytes::{Bytes, BytesMut};
use floway_gateway_repo::Repo;
use floway_gateway_repo::spilled_files::SPILLED_FILE_STAGE_GRACE_MS;
use floway_http::{ReplayableBody, RequestBody, read_replayable_body};
use floway_json::date;
use floway_platform::file_store::GzipFile;
use futures_util::{Stream, StreamExt as _};
use rusqlite::params;
use serde_json::json;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::wire::{Encoding, EncodingTracker};

/// `DEFAULT_DUMP_SPILL_THRESHOLD_BYTES`.
pub(crate) const SPILL_THRESHOLD_BYTES: usize = 512 * 1024;

/// How much of a growing body is compressed at once.
const PIECE_BYTES: usize = 64 * 1024;

/// A body in a staged file.
#[derive(Debug, Clone)]
pub(crate) struct SpilledBody {
    pub(crate) key: String,
    /// Which blob of the record it is; `None` for the client's request.
    pub(crate) blob_index: Option<i64>,
    pub(crate) encoding: Encoding,
}

/// `DumpBlobBody` and `DumpRequestBody`.
#[derive(Debug, Clone)]
pub(crate) enum CapturedBody {
    Bytes(Bytes),
    /// Never empty.
    Spilled(SpilledBody),
}

impl Default for CapturedBody {
    fn default() -> Self {
        Self::Bytes(Bytes::new())
    }
}

impl CapturedBody {
    pub(crate) fn is_empty(&self) -> bool {
        matches!(self, Self::Bytes(bytes) if bytes.is_empty())
    }
}

/// What a file of a record holds.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Side {
    Request,
    Response,
    Upstream,
    Blob(i64),
}

impl Side {
    fn owner_kind(self) -> &'static str {
        match self {
            Self::Request => "dump-request",
            Self::Response => "dump-response",
            Self::Upstream => "dump-response-upstream",
            Self::Blob(_) => "dump-blob",
        }
    }
}

pub(crate) struct RecordFile {
    pub(crate) key: String,
    side: Side,
}

#[derive(Default)]
struct State {
    next_blob_index: i64,
    /// Files written before the record, which it may never adopt.
    staged: Vec<String>,
}

struct Session {
    repo: Repo,
    key_id: String,
    record_id: String,
    started_at: i64,
    threshold: usize,
    state: Mutex<State>,
}

/// `DumpSpillSession`: the files of one record.
#[derive(Clone)]
pub(crate) struct DumpSession(Arc<Session>);

async fn on_blocking_pool<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let done = tokio::task::spawn_blocking(work).await;
    done.context("Writing a dump body panicked or was cancelled")?
}

impl DumpSession {
    pub(crate) fn new(repo: Repo, key_id: String, record_id: String, started_at: i64, threshold: usize) -> Self {
        Self(Arc::new(Session {
            repo,
            key_id,
            record_id,
            started_at,
            threshold,
            state: Mutex::default(),
        }))
    }

    pub(crate) fn repo(&self) -> &Repo {
        &self.0.repo
    }

    pub(crate) fn key_id(&self) -> &str {
        &self.0.key_id
    }

    pub(crate) fn threshold(&self) -> usize {
        self.0.threshold
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn next_blob(&self) -> Side {
        let mut state = self.state();
        state.next_blob_index += 1;
        Side::Blob(state.next_blob_index - 1)
    }

    /// Names a file at
    /// `dumps/v1/{key}/{YYYYMMDDHH}/{record}-{uuid}.{side}.gz`. The hour, which
    /// is that of `at`, is there for people; what is kept and collected is up
    /// to the `spilled_files` registry.
    pub(crate) fn file(&self, side: Side, at: i64) -> RecordFile {
        let Session {
            repo,
            key_id,
            record_id,
            ..
        } = &*self.0;
        let hour: String = date::iso_string(at)[..13]
            .chars()
            .filter(char::is_ascii_digit)
            .collect();
        let mut uuid = repo.random_bytes::<16>();
        uuid[6] = (uuid[6] & 0x0f) | 0x40;
        uuid[8] = (uuid[8] & 0x3f) | 0x80;
        let hex = floway_json::encode_hex(&uuid);
        let side_name = match side {
            Side::Request => "req".to_owned(),
            Side::Response => "resp".to_owned(),
            Side::Upstream => "resp.up".to_owned(),
            Side::Blob(index) => format!("blob.{index}"),
        };
        let key = format!(
            "dumps/v1/{key_id}/{hour}/{record_id}-{}-{}-{}-{}-{}.{side_name}.gz",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        );
        RecordFile { key, side }
    }

    /// Tells the registry of files that are about to be written.
    pub(crate) fn stage(&self, files: &[RecordFile]) -> anyhow::Result<()> {
        let Session {
            repo,
            key_id,
            record_id,
            ..
        } = &*self.0;
        let owner_key = |side| match side {
            Side::Blob(index) => json!([key_id, record_id, index]),
            _ => json!([key_id, record_id]),
        };
        let staged: Vec<_> = files
            .iter()
            .map(|file| {
                json!({
                    "fileKey": file.key,
                    "ownerKind": file.side.owner_kind(),
                    "ownerKey": owner_key(file.side).to_string(),
                })
            })
            .collect();
        let staged = serde_json::Value::from(staged).to_string();
        let collect_after = repo.now_ms() + SPILLED_FILE_STAGE_GRACE_MS;
        repo.call_blocking(|repo| {
            repo.run(
                "INSERT INTO spilled_files (file_key, owner_kind, owner_key, state, collect_after)
                 SELECT
                   json_extract(value, '$.fileKey'),
                   json_extract(value, '$.ownerKind'),
                   json_extract(value, '$.ownerKey'),
                   'staged',
                   ?
                 FROM json_each(?)",
                params![collect_after, staged],
            )
        })?;
        Ok(())
    }

    /// Writes the pieces of a body to a file as they come.
    fn spill(
        &self,
        side: Side,
        content_type: &str,
        pieces: impl Stream<Item = anyhow::Result<Bytes>> + Send + 'static,
    ) -> JoinHandle<anyhow::Result<SpilledBody>> {
        let file = self.file(side, self.0.started_at);
        let encoding = EncodingTracker::new(content_type);
        let session = self.clone();
        tokio::spawn(async move {
            let mut file = on_blocking_pool(move || SpillFile::create(&session, file, encoding)).await?;
            let mut pieces = std::pin::pin!(pieces);
            while let Some(piece) = pieces.next().await {
                let piece = piece?;
                file = on_blocking_pool(move || file.add(&piece)).await?;
            }
            on_blocking_pool(move || file.finish()).await
        })
    }

    fn spill_bytes(&self, side: Side, content_type: &str, body: Bytes) -> PendingBody {
        let pieces = futures_util::stream::once(std::future::ready(Ok(body)));
        PendingBody::Spilling(self.spill(side, content_type, pieces))
    }

    /// `captureRequestBytes`: the client's request.
    pub(crate) fn capture_request(&self, body: Bytes, content_type: &str) -> PendingBody {
        if body.len() < self.0.threshold {
            return PendingBody::Here(body);
        }
        self.spill_bytes(Side::Request, content_type, body)
    }

    /// `captureBlobBytes` and `captureBlobStream`: a request to an upstream.
    pub(crate) fn capture_blob(&self, body: RequestBody, content_type: &str) -> PendingBody {
        let is_large = body.content_length() >= self.0.threshold as u64;
        match body {
            RequestBody::Bytes(body) if is_large => self.spill_bytes(self.next_blob(), content_type, body),
            RequestBody::Bytes(body) => PendingBody::Here(body),
            RequestBody::Replayable(body) if is_large => {
                let pieces = body.open().map(|piece| Ok(piece?));
                PendingBody::Spilling(self.spill(self.next_blob(), content_type, pieces))
            }
            RequestBody::Replayable(body) => PendingBody::Replayable(body),
        }
    }

    /// `createBlobWriter`: an upstream's answer.
    pub(crate) fn writer(&self, content_type: &str) -> BodyWriter {
        BodyWriter {
            session: self.clone(),
            content_type: content_type.to_owned(),
            waiting: BytesMut::new(),
            sink: None,
        }
    }

    /// Deletes the files written before the record that it did not adopt.
    pub(crate) async fn discard(&self) {
        let staged = std::mem::take(&mut self.state().staged);
        if staged.is_empty() {
            return;
        }
        if let Err(error) = self.release(&staged).await {
            // The sweep collects what is left once its grace is over.
            tracing::warn!("[dump] cannot delete the files a request left: {error:#}");
        }
    }

    async fn release(&self, keys: &[String]) -> anyhow::Result<()> {
        let repo = &self.0.repo;
        let keys = json!(keys).to_string();
        let retired: Vec<String> = repo
            .call(move |repo| {
                repo.all(
                    "UPDATE spilled_files
                     SET state = 'retired', collect_after = 0
                     WHERE file_key IN (SELECT value FROM json_each(?)) AND state = 'staged' AND claim_token IS NULL
                     RETURNING file_key",
                    [keys],
                    |row| row.get(0),
                )
            })
            .await?;
        if retired.is_empty() {
            return Ok(());
        }
        repo.files().delete_keys(&retired).await?;
        let retired = json!(retired).to_string();
        repo.call(move |repo| {
            repo.run(
                "DELETE FROM spilled_files
                 WHERE file_key IN (SELECT value FROM json_each(?)) AND state = 'retired' AND claim_token IS NULL",
                [retired],
            )
        })
        .await?;
        Ok(())
    }
}

/// A body on its way into its file.
struct SpillFile {
    file: GzipFile,
    body: RecordFile,
    encoding: EncodingTracker,
}

impl SpillFile {
    fn create(session: &DumpSession, body: RecordFile, encoding: EncodingTracker) -> anyhow::Result<Self> {
        session.stage(std::slice::from_ref(&body))?;
        session.state().staged.push(body.key.clone());
        Ok(Self {
            file: session.repo().files().create_gzip_blocking(&body.key)?,
            body,
            encoding,
        })
    }

    fn add(mut self, piece: &[u8]) -> anyhow::Result<Self> {
        self.encoding.push(piece);
        self.file
            .write_all(piece)
            .with_context(|| format!("Cannot write the dump body {}", self.body.key))?;
        Ok(self)
    }

    fn finish(self) -> anyhow::Result<SpilledBody> {
        self.file.finish()?;
        Ok(SpilledBody {
            key: self.body.key,
            blob_index: match self.body.side {
                Side::Blob(index) => Some(index),
                _ => None,
            },
            encoding: self.encoding.finish(),
        })
    }
}

/// A body whose record is not written yet.
pub(crate) enum PendingBody {
    Here(Bytes),
    /// Read when the record is written.
    Replayable(Arc<dyn ReplayableBody>),
    Spilling(JoinHandle<anyhow::Result<SpilledBody>>),
}

impl Default for PendingBody {
    fn default() -> Self {
        Self::Here(Bytes::new())
    }
}

async fn spilled(done: JoinHandle<anyhow::Result<SpilledBody>>) -> anyhow::Result<CapturedBody> {
    let done = done.await.context("Writing a dump body panicked or was cancelled")?;
    Ok(CapturedBody::Spilled(done?))
}

impl PendingBody {
    pub(crate) async fn finish(self) -> anyhow::Result<CapturedBody> {
        match self {
            Self::Here(body) => Ok(CapturedBody::Bytes(body)),
            Self::Replayable(body) => Ok(CapturedBody::Bytes(read_replayable_body(&*body).await?)),
            Self::Spilling(done) => spilled(done).await,
        }
    }
}

struct Sink {
    pieces: mpsc::UnboundedSender<Bytes>,
    done: JoinHandle<anyhow::Result<SpilledBody>>,
}

/// `DumpBodyWriter`: a body whose length is not known before its end.
pub(crate) struct BodyWriter {
    session: DumpSession,
    content_type: String,
    /// What is not on its way into the file, if there is one.
    waiting: BytesMut,
    sink: Option<Sink>,
}

impl BodyWriter {
    pub(crate) fn write(&mut self, chunk: &[u8]) {
        self.waiting.extend_from_slice(chunk);
        let is_due = match &self.sink {
            None => self.waiting.len() >= self.session.threshold(),
            Some(_) => self.waiting.len() >= PIECE_BYTES,
        };
        if is_due {
            let (session, content_type) = (&self.session, &self.content_type);
            let sink = self.sink.get_or_insert_with(|| {
                let (pieces, mut waiting) = mpsc::unbounded_channel();
                let waiting = futures_util::stream::poll_fn(move |cx| waiting.poll_recv(cx)).map(Ok);
                Sink {
                    pieces,
                    done: session.spill(session.next_blob(), content_type, waiting),
                }
            });
            // Nobody takes it once the writing failed, which `finish` tells.
            let _ = sink.pieces.send(self.waiting.split().freeze());
        }
    }

    pub(crate) async fn finish(self) -> anyhow::Result<CapturedBody> {
        let rest = self.waiting.freeze();
        let Some(Sink { pieces, done }) = self.sink else {
            return Ok(CapturedBody::Bytes(rest));
        };
        if !rest.is_empty() {
            let _ = pieces.send(rest);
        }
        drop(pieces);
        spilled(done).await
    }
}
