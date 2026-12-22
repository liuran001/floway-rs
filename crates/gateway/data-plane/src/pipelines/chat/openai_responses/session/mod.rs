//! What Floway remembers of a client's responses. Port of
//! `openai-responses/lib/session/turn.ts` and of the `manage-session` stage.

pub mod store;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Result, ensure};
use async_stream::stream;
use floway_json::{Json, JsonObject, ObjectExt};
use floway_protocols::openai_responses::is_compaction_item;
use floway_upstream_runtime::StreamFailure;
use floway_upstream_runtime::ops::EventStream;
use futures_util::StreamExt;

pub use super::errors::SessionError;
use super::{kind, text};
use crate::pipelines::common::Services;
use crate::pipelines::common::stamp::with_id;
use store::{ConnectionMemory, SessionStore, SnapshotMode};

/// The state of one turn, whose work is done on threads that may block.
#[derive(Clone)]
pub struct Session {
    services: Services,
    store: Arc<Mutex<SessionStore>>,
    writes_state: bool,
    writes_durable_state: bool,
}

impl Session {
    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut SessionStore) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let store = self.store.clone();
        let work = move |_: &_| work(&mut store.lock().unwrap_or_else(PoisonError::into_inner));
        self.services.repo().blocking(work).await
    }

    /// `resolveSessionInput`: the turn with all that it refers to.
    pub async fn resolve(
        services: &Services,
        payload: &mut Json,
        connection: Option<&ConnectionMemory>,
    ) -> Result<Result<Self, SessionError>> {
        let store = SessionStore::new(services, payload.get("store"), connection)?;
        let session = Self {
            services: services.clone(),
            writes_state: store.writes_state(),
            writes_durable_state: store.writes_durable_state(),
            store: Arc::new(Mutex::new(store)),
        };
        let mut stated = payload.as_object().cloned().unwrap_or_default();
        let resolved = if session.is_idle() {
            let mut store = session.store.lock().unwrap_or_else(PoisonError::into_inner);
            let resolved = store.resolve(&mut stated);
            resolved.map(|resolved| (resolved, stated))
        } else {
            let resolve = move |store: &mut SessionStore| Ok((store.resolve(&mut stated)?, stated));
            session.blocking(resolve).await
        };
        let (resolved, resolved_payload) = resolved?;
        if let (Err(_), Some(dump)) = (&resolved, &services.dump) {
            dump.gateway_error();
        }
        Ok(resolved.map(|()| {
            *payload = resolved_payload.into();
            session
        }))
    }

    /// Whether what this turn brings outlives the client's connection.
    pub fn writes_durable_state(&self) -> bool {
        self.writes_durable_state
    }

    /// Whether nothing is stored for this turn, so that no work of it blocks.
    fn is_idle(&self) -> bool {
        self.store.lock().unwrap_or_else(PoisonError::into_inner).is_idle()
    }
}

fn require_message_id(item: &Json) -> Result<()> {
    ensure!(
        kind(item) != "message" || text(item, "id").is_some_and(|id| !id.is_empty()),
        "OpenAI Responses message output has no id"
    );
    Ok(())
}

/// `createOpenAIResponsesTurnCommitter`: stores what a turn brings. A finished
/// item can be referred to from its `output_item.done` on, and the response
/// from before its last event, so that a client may go on at once.
pub struct TurnCommitter {
    session: Session,
    pub response_id: String,
    finished: BTreeMap<u64, String>,
    saw_compaction: bool,
    is_committed: bool,
}

impl TurnCommitter {
    pub fn new(session: Session, response_id: String) -> Self {
        Self {
            session,
            response_id,
            finished: BTreeMap::new(),
            saw_compaction: false,
            is_committed: false,
        }
    }

    pub fn writes_state(&self) -> bool {
        self.session.writes_state
    }

    async fn persist(&mut self, item: &Json, index: u64) -> Result<()> {
        require_message_id(item)?;
        if !self.writes_state() {
            return Ok(());
        }
        self.saw_compaction |= is_compaction_item(item);
        if self.finished.contains_key(&index) {
            return Ok(());
        }
        let item = item.clone();
        let id = self.session.blocking(move |store| store.persist(&item)).await?;
        self.finished.insert(index, id);
        Ok(())
    }

    async fn commit(&mut self) -> Result<()> {
        self.is_committed = true;
        let mode = if self.saw_compaction {
            SnapshotMode::Replace
        } else {
            SnapshotMode::Append
        };
        let (id, output) = (self.response_id.clone(), self.finished.values().cloned().collect());
        self.session
            .blocking(move |store| store.commit_snapshot(&id, mode, output))
            .await
    }

    async fn commit_response(&mut self, response: &JsonObject) -> Result<()> {
        let output = response.get("output").and_then(Json::as_array).unwrap_or_default();
        output.iter().try_for_each(require_message_id)?;
        if !self.writes_state() || self.is_committed {
            return Ok(());
        }
        for (index, item) in (0..).zip(output) {
            let is_stored = text(item, "id").is_some_and(|id| self.finished.values().any(|stored| stored == id));
            ensure!(
                is_stored || self.finished.contains_key(&index),
                "OpenAI Responses terminal output_index {index} arrived before output_item.done"
            );
        }
        self.commit().await
    }

    /// `commitInterrupted`: stores a response that its client ended.
    pub async fn commit_interrupted(&mut self) -> Result<()> {
        if !self.writes_state() || self.is_committed {
            return Ok(());
        }
        self.commit().await
    }

    /// `applyOpenAIResponsesSessionEvent`: stores what an event finishes and
    /// gives it the response's ID. Also whether it was the last one.
    pub async fn apply(&mut self, mut event: Json) -> Result<(Json, bool)> {
        let has_ended = match kind(&event) {
            "response.queued" | "response.created" | "response.in_progress" => false,
            "response.output_item.added" => {
                event.get("item").map_or(Ok(()), require_message_id)?;
                return Ok((event, false));
            }
            "response.output_item.done" => {
                let index = event.get("output_index").and_then(Json::as_index).unwrap_or(0);
                if let Some(item) = event.get("item") {
                    self.persist(item, index).await?;
                }
                return Ok((event, false));
            }
            "response.output_item.interrupted" => {
                if let Some(event) = event.as_object_mut() {
                    event.set("response_id", self.response_id.as_str());
                }
                return Ok((event, false));
            }
            "response.completed" | "response.incomplete" => {
                if let Some(response) = event.get("response").and_then(Json::as_object) {
                    self.commit_response(response).await?;
                }
                true
            }
            "response.failed" => true,
            _ => return Ok((event, false)),
        };
        if let Some(event) = event.as_object_mut()
            && let Some(response) = event.get("response").cloned()
        {
            event.set("response", with_id(response, &self.response_id));
        }
        Ok((event, has_ended))
    }
}

/// `wrapOpenAIResponsesSessionOutputStream`. The stream is read on after its
/// last event, so that whoever measures it sees its end.
pub fn store_response(mut events: EventStream, mut turn: TurnCommitter) -> EventStream {
    Box::pin(stream! {
        let mut has_ended = false;
        while let Some(event) = events.next().await {
            match event {
                Err(failure) => {
                    yield Err(failure);
                    return;
                }
                Ok(_) if has_ended => {}
                Ok(event) => match turn.apply(event).await {
                    Ok((event, ends)) => {
                        has_ended = ends;
                        yield Ok(event);
                    }
                    Err(error) => {
                        yield Err(StreamFailure::Internal(error));
                        return;
                    }
                },
            }
        }
    })
}
