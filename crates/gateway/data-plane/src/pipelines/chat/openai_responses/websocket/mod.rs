//! Responses over a client's own WebSocket: one turn after the other, any of
//! which the client may interrupt. Port of
//! `openai-responses/websocket/stages/session.ts`.

mod deliver;
mod protocol;
mod turn;

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Result, anyhow};
use bytes::Bytes;
use floway_http::BoxFuture;
use floway_json::Json;
use futures_util::FutureExt;
use tokio::sync::mpsc;
use tokio_util::task::TaskTracker;

use super::session::store::ConnectionMemory;
use super::text;
use crate::hosts::websocket::{Client, Messages, message_text};
use crate::pipelines::common::stamp::hex_id;
use protocol::Refusal;

/// What is known of a turn while it runs.
struct Turn {
    response_id: String,
    progress: Mutex<Progress>,
    /// Takes an interrupt, with the ID of the message that asked for it.
    interrupts: mpsc::UnboundedSender<Option<String>>,
}

#[derive(Default)]
struct Progress {
    /// The client knows the response's ID.
    is_created: bool,
    is_interrupted: bool,
    /// The response came to its end.
    has_ended: bool,
}

impl Turn {
    fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One connection.
struct Session {
    client: Arc<Client>,
    memory: ConnectionMemory,
    turns: Mutex<Turns>,
}

#[derive(Default)]
struct Turns {
    active: Option<Arc<Turn>>,
    /// The responses that ended, which are too late to interrupt.
    ended: HashSet<String>,
}

fn refuse(code: &str, message: &str) -> Refusal {
    Refusal {
        status: 400,
        error: floway_json::json_object! {
            "type": "invalid_request_error",
            "code": code,
            "message": message,
        },
    }
}

impl Session {
    fn turns(&self) -> MutexGuard<'_, Turns> {
        self.turns.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tells the client what went wrong. Also how many bytes that took, if
    /// it can still be told.
    fn refuse(&self, refusal: Refusal, event_id: Option<&str>, retry_after: Option<&str>) -> u64 {
        let event = protocol::error_event(refusal, retry_after);
        let sent = protocol::serialize(event, event_id).map(|text| {
            let length = text.len() as u64;
            if self.client.send(text) { length } else { 0 }
        });
        sent.unwrap_or_else(|error| {
            tracing::error!("an error of a WebSocket cannot be sent: {error:#}");
            0
        })
    }

    /// `handleInterruptMessage`.
    async fn interrupt(&self, message: &Json) -> Result<Option<Refusal>> {
        if let Err(failure) = self.client.authenticate().await? {
            return Ok(Some(failure.into()));
        }
        let id = text(message, "response_id").filter(|id| !id.is_empty());
        let (Some(id), Some("discard_partial_items")) = (id, text(message, "mode")) else {
            let message = "response.interrupt requires response_id and mode='discard_partial_items'.";
            return Ok(Some(refuse("invalid_request_error", message)));
        };
        let turns = self.turns();
        if turns.ended.contains(id) {
            return Ok(None);
        }
        let turn = turns.active.as_ref().filter(|turn| turn.response_id == id);
        if let Some(turn) = turn {
            let mut progress = turn.progress();
            if progress.is_interrupted || progress.has_ended {
                return Ok(None);
            }
            let event_id = text(message, "event_id").map(str::to_owned);
            if progress.is_created && turn.interrupts.send(event_id).is_ok() {
                progress.is_interrupted = true;
                return Ok(None);
            }
        }
        let message = "The response to interrupt is not active on this connection.";
        Ok(Some(refuse("response_not_found", message)))
    }

    async fn control(self: Arc<Self>, message: Json) {
        let refusal = match self.interrupt(&message).await {
            Ok(None) => return,
            Ok(Some(refusal)) => {
                self.refuse(refusal, text(&message, "event_id"), None);
                return;
            }
            Err(error) => Refusal {
                status: 500,
                error: protocol::server_error(&error),
            },
        };
        self.refuse(refusal, None, None);
    }

    async fn take_turn(&self, message: Bytes) {
        let (interrupts, interrupted) = mpsc::unbounded_channel();
        let turn = Arc::new(Turn {
            response_id: hex_id("resp_"),
            progress: Mutex::default(),
            interrupts,
        });
        self.turns().active = Some(turn.clone());
        let run = AssertUnwindSafe(self.run(&turn, interrupted, message)).catch_unwind();
        if let Err(panic) = run.await {
            let message = panic.downcast_ref::<String>().map(String::as_str);
            let message = message.or_else(|| panic.downcast_ref::<&str>().copied());
            let error = anyhow!("{}", message.unwrap_or("a turn panicked"));
            let error = protocol::server_error(&error);
            self.refuse(Refusal { status: 500, error }, None, None);
        }
        let mut turns = self.turns();
        turns.active = None;
        if turn.progress().has_ended {
            turns.ended.insert(turn.response_id.clone());
        }
    }
}

/// `openaiResponsesWebSocketSessionStage`: serves one connection.
pub fn openai_responses_websocket(client: Arc<Client>, mut messages: Messages) -> BoxFuture<'static, ()> {
    let session = Arc::new(Session {
        client,
        memory: ConnectionMemory::default(),
        turns: Mutex::default(),
    });
    Box::pin(async move {
        let (queue, mut queued) = mpsc::unbounded_channel();
        let controls = TaskTracker::new();
        let listen = async {
            while let Some(message) = messages.recv().await {
                // Interrupts do not wait for the turn they are about.
                match protocol::parse_interrupt(&message_text(&message)) {
                    Some(interrupt) => drop(controls.spawn(session.clone().control(interrupt))),
                    None => drop(queue.send(message)),
                }
            }
            drop(queue);
        };
        let respond = async {
            while let Some(message) = queued.recv().await {
                if !session.client.gone.is_cancelled() {
                    session.take_turn(message).await;
                }
            }
        };
        tokio::join!(listen, respond);
        controls.close();
        controls.wait().await;
    })
}
