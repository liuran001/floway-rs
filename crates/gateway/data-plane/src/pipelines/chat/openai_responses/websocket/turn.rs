//! One turn of a connection, from the client's message on. Port of
//! `openai-responses/websocket/lib/turn.ts`.

use std::sync::Arc;

use anyhow::{Error, Result};
use bytes::Bytes;
use floway_json::Json;
use floway_upstream_runtime::graceful_interrupt::GracefulInterrupt;
use floway_upstream_runtime::ops::{EventStream, OperationOk, ResponsesAction, ResponsesRequest};
use floway_upstream_runtime::{OperationError, ResponseHead};
use tokio::sync::mpsc;

use super::super::resource::{Complete, ResourceDefaults};
use super::super::session::{Session as State, TurnCommitter};
use super::super::{ask, serialized, text};
use super::deliver::Delivery;
use super::protocol::{self, Refusal};
use super::{Session, Turn};
use crate::hosts::websocket::message_text;
use crate::pipelines::common::Services;
use crate::pipelines::common::errors::panic_status;

/// What a failure of the turn is written into.
#[derive(Default)]
pub(super) struct Origin {
    /// The ID the client gave its message.
    pub event_id: Option<String>,
    pub services: Option<Services>,
    pub previous_response_id: Option<String>,
    pub api_key_id: String,
}

/// A response on its way to the client.
pub(super) struct Started {
    pub model: String,
    pub events: EventStream,
    pub committer: TurnCommitter,
    pub complete: Complete,
    pub graceful_interrupt: Arc<GracefulInterrupt>,
}

impl Session {
    /// `evictPreviousSnapshot`: after a failure, the connection forgets the
    /// response that the turn went on from.
    pub(super) fn forget_previous(&self, origin: &Origin) {
        if let Some(id) = &origin.previous_response_id {
            self.memory.evict(&origin.api_key_id, id);
        }
    }

    /// `failTurn`.
    pub(super) fn fail(&self, origin: &Origin, refusal: Refusal, retry_after: Option<&str>) {
        self.forget_previous(origin);
        let sent = self.refuse(refusal, origin.event_id.as_deref(), retry_after);
        if let Some(dump) = origin.services.as_ref().and_then(|services| services.dump.as_ref()) {
            dump.record_sent_payload_bytes(sent);
        }
    }

    fn fail_and_record(&self, origin: &Origin, refusal: Refusal, retry_after: Option<&str>, error: Option<&Error>) {
        let status = refusal.status;
        self.fail(origin, refusal, retry_after);
        if let Some(services) = &origin.services {
            if let (Some(dump), Some(error)) = (&services.dump, error) {
                dump.failed_with(error);
            }
            self.client.record(services, status);
        }
    }

    /// `runOpenAIResponsesWebSocketTurn`.
    pub(super) async fn run(&self, turn: &Turn, interrupted: mpsc::UnboundedReceiver<Option<String>>, message: Bytes) {
        let mut origin = Origin::default();
        let started = self.start(&mut origin, turn, message);
        let Some(started) = self.client.gone.run_until_cancelled(started).await else {
            return;
        };
        match started {
            Ok(None) => {}
            Ok(Some(started)) => Delivery::new(self, turn, &origin, started).run(interrupted).await,
            Err(error) => {
                let refusal = Refusal {
                    status: panic_status(&error),
                    error: protocol::server_error(&error),
                };
                self.fail_and_record(&origin, refusal, None, Some(&error));
            }
        }
    }

    /// Has an upstream begin to answer, unless the client was told why none
    /// will.
    async fn start(&self, origin: &mut Origin, turn: &Turn, message: Bytes) -> Result<Option<Started>> {
        let identity = match self.client.authenticate().await? {
            Ok(identity) => identity,
            Err(failure) => {
                self.fail(origin, failure.into(), None);
                return Ok(None);
            }
        };
        origin.api_key_id.clone_from(&identity.caller.api_key.id);
        let (event_id, create) = protocol::parse_create(&message_text(&message));
        origin.event_id = event_id;
        let protocol::Create { model, payload } = match create {
            Ok(create) => create,
            Err(refusal) => {
                self.fail(origin, refusal, None);
                return Ok(None);
            }
        };
        origin.previous_response_id = payload
            .get("previous_response_id")
            .and_then(Json::as_str)
            .map(str::to_owned);

        let graceful_interrupt = Arc::new(GracefulInterrupt::default());
        let started_at = self.client.environment().repo.now_ms();
        let services = self
            .client
            .services(identity, &message, started_at, graceful_interrupt.clone())?;
        drop(message);
        origin.services = Some(services.clone());

        let mut request = ResponsesRequest {
            payload: payload.clone().into(),
            action: ResponsesAction::Generate,
        };
        let state = match State::resolve(&services, &mut request.payload, Some(&self.memory)).await? {
            Ok(state) => state,
            Err(error) => {
                let (status, body) = error.describe();
                self.fail_and_record(origin, protocol::refused_by_upstream(&body, status), None, None);
                return Ok(None);
            }
        };
        let complete = Complete {
            defaults: ResourceDefaults::of(&payload, &services, state.writes_durable_state())?,
            services: services.clone(),
        };
        drop(payload);
        let committer = TurnCommitter::new(state, turn.response_id.clone());

        match Box::pin(ask(&services, &self.client.headers, model.clone(), request, true)).await {
            Ok(OperationOk { body, .. }) => Ok(Some(Started {
                model,
                events: serialized(&services, body),
                committer,
                complete,
                graceful_interrupt,
            })),
            Err(OperationError::Transport { error, .. } | OperationError::Internal(error)) => Err(error),
            Err(OperationError::Protocol { head, error }) => {
                self.fail_upstream(origin, &head, &error);
                Ok(None)
            }
            Err(OperationError::Raw { head, body }) => {
                self.fail_upstream(origin, &head, &protocol::error_of_body(body));
                Ok(None)
            }
        }
    }

    /// `emitFailedOperationOutcome`.
    fn fail_upstream(&self, origin: &Origin, head: &ResponseHead, error: &Json) {
        let refusal = protocol::refused_by_upstream(error, head.status);
        self.fail_and_record(origin, refusal, head.headers.get("retry-after"), None);
    }
}

/// What an event says the item is that it is about.
pub(super) fn item_id(event: &Json) -> Option<&str> {
    event.get("item").and_then(|item| text(item, "id"))
}
