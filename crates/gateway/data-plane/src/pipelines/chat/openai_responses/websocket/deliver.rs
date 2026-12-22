//! A response on its way over a client's WebSocket. Port of
//! `openai-responses/websocket/lib/stream.ts`.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Result, anyhow};
use floway_json::{Json, JsonObject, json, json_object};
use floway_protocols::common::Frame;
use floway_protocols::openai_responses::{MISSING_TERMINAL_MESSAGE, is_terminal_event};
use floway_upstream_runtime::graceful_interrupt::InterruptAnswer;
use futures_util::StreamExt;
use futures_util::future::OptionFuture;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until};

use super::super::kind;
use super::protocol::{self, KEEP_ALIVE, Refusal, Sequence};
use super::turn::{Origin, Started, item_id};
use super::{Session, Turn};
use crate::pipelines::common::errors::stream_error;
use crate::pipelines::common::sse::KEEP_ALIVE_INTERVAL;

/// How long an upstream that can end a response early may take to say that it
/// does.
const INTERRUPT_ACK_TIMEOUT: Duration = Duration::from_millis(1_500);
/// How long it may then take to end it.
const INTERRUPT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// The client is gone.
struct Gone;

/// How reading the upstream came to an end.
enum Reading {
    /// It said all it had to say.
    Finished,
    /// The client did not want more.
    Interrupted,
}

/// What reading an event more came to.
enum Step {
    Event(Json),
    End(Reading),
    KeepAlive,
    Interrupt(Option<String>),
    Answer(InterruptAnswer),
    Deadline,
}

pub(super) struct Delivery<'t> {
    session: &'t Session,
    turn: &'t Turn,
    origin: &'t Origin,
    started: Started,
    sequence: Sequence,
    /// The last event, which is sent when whoever measures the response saw
    /// its end.
    last_event: Option<JsonObject>,
    last_response: Option<JsonObject>,
    pending: BTreeMap<u64, String>,
    finished: BTreeMap<u64, Json>,
    has_sent: bool,
    has_failed: bool,
    interrupt_id: Option<String>,
    has_accepted_interrupt: bool,
}

impl<'t> Delivery<'t> {
    pub(super) fn new(session: &'t Session, turn: &'t Turn, origin: &'t Origin, started: Started) -> Self {
        Self {
            session,
            turn,
            origin,
            started,
            sequence: Sequence::default(),
            last_event: None,
            last_response: None,
            pending: BTreeMap::new(),
            finished: BTreeMap::new(),
            has_sent: false,
            has_failed: false,
            interrupt_id: None,
            has_accepted_interrupt: false,
        }
    }

    /// `deliverWebSocketTurnStream`.
    pub(super) async fn run(mut self, interrupted: mpsc::UnboundedReceiver<Option<String>>) {
        let client = &self.session.client;
        let services = self.started.complete.services.clone();
        let outcome = self.deliver(interrupted).await;
        // What is still open upstream is settled before the record is written.
        self.started.events = Box::pin(futures_util::stream::empty());
        let dump = services.dump.as_ref();
        let is_stopped = match outcome {
            Ok(Ok(())) => false,
            Ok(Err(Gone)) => true,
            Err(_) if client.gone.is_cancelled() => true,
            Err(error) => {
                let refusal = Refusal {
                    status: 500,
                    error: protocol::server_error(&error),
                };
                self.session.fail(self.origin, refusal, None);
                if let Some(dump) = dump {
                    dump.failed_with(&error);
                }
                client.record(&services, 500);
                return;
            }
        };
        let has_failed = is_stopped || self.has_failed;
        if has_failed {
            self.session.forget_previous(self.origin);
            if let Some(dump) = dump {
                let source = self.has_failed;
                dump.failed(format!(
                    "responses ws turn failed (stopped={is_stopped}, source-failed={source})"
                ));
            }
        }
        client.record(&services, if has_failed { 500 } else { 200 });
    }

    fn send(&self, event: JsonObject, event_id: Option<&str>) -> Result<Result<(), Gone>> {
        let text = protocol::serialize(event, event_id)?;
        let length = text.len() as u64;
        if !self.session.client.send(text) {
            return Ok(Err(Gone));
        }
        if let Some(dump) = &self.started.complete.services.dump {
            dump.record_sent_payload_bytes(length);
        }
        Ok(Ok(()))
    }

    /// Sends an event that belongs to the response.
    fn send_event(&self, event: JsonObject) -> Result<Result<(), Gone>> {
        self.send(event, self.origin.event_id.as_deref())
    }

    /// Writes an event down as the client gets it.
    fn written_down(&self, event: JsonObject) -> JsonObject {
        let Some(dump) = &self.started.complete.services.dump else {
            return event;
        };
        let frame = Frame::Event(event.into());
        dump.frame(&frame);
        match frame {
            Frame::Event(Json::Object(event)) => std::sync::Arc::unwrap_or_clone(event),
            _ => unreachable!("the frame was made of an object"),
        }
    }

    async fn deliver(&mut self, interrupted: mpsc::UnboundedReceiver<Option<String>>) -> Result<Result<(), Gone>> {
        let reading = match self.read(interrupted).await? {
            Ok(reading) => reading,
            Err(gone) => return Ok(Err(gone)),
        };
        let has_ended = self.turn.progress().has_ended;
        let is_interrupted = self.turn.progress().is_interrupted;
        if is_interrupted && !has_ended {
            return self.end_interrupted().await;
        }
        let Some(mut last) = self.last_event.take() else {
            if matches!(reading, Reading::Finished) && !self.has_failed {
                return Err(anyhow!(MISSING_TERMINAL_MESSAGE));
            }
            self.turn.progress().has_ended = true;
            return Ok(Ok(()));
        };
        if is_interrupted {
            self.accept_interrupt()?;
        }
        self.sequence.renumber(&mut last);
        self.send_event(last)
    }

    /// `emitInterruptAccepted`.
    fn accept_interrupt(&mut self) -> Result<()> {
        if !std::mem::replace(&mut self.has_accepted_interrupt, true) {
            let event = json_object! {
                "type": "response.interrupt.accepted",
                "response_id": self.turn.response_id.as_str(),
                "sequence_number": self.sequence.take(),
            };
            let _ = self.send(event, self.interrupt_id.as_deref())?;
        }
        Ok(())
    }

    /// Reads the response until it ends or the client does not want more of
    /// it.
    async fn read(
        &mut self,
        mut interrupted: mpsc::UnboundedReceiver<Option<String>>,
    ) -> Result<Result<Reading, Gone>> {
        let client = self.session.client.clone();
        let idle = sleep_until(Instant::now() + KEEP_ALIVE_INTERVAL);
        tokio::pin!(idle);
        let mut quiet_since = Instant::now();
        let mut answer: Option<oneshot::Receiver<InterruptAnswer>> = None;
        let mut deadline: Option<Instant> = None;
        loop {
            let asked: OptionFuture<_> = answer.as_mut().into();
            let late: OptionFuture<_> = deadline.map(sleep_until).into();
            let step = tokio::select! {
                biased;
                () = client.gone.cancelled() => return Ok(Err(Gone)),
                Some(event_id) = interrupted.recv() => Step::Interrupt(event_id),
                Some(answer) = asked => match answer {
                    Ok(answer) => Step::Answer(answer),
                    // The turn ended before it was asked to.
                    Err(_) => Step::Answer(InterruptAnswer::Rejected),
                },
                Some(()) = late => Step::Deadline,
                event = self.started.events.next() => match event {
                    None => Step::End(Reading::Finished),
                    Some(Ok(event)) => Step::Event(event),
                    Some(Err(_)) if self.turn.progress().is_interrupted => Step::End(Reading::Interrupted),
                    Some(Err(failure)) => return Err(stream_error(failure)),
                },
                () = &mut idle => Step::KeepAlive,
            };
            match step {
                Step::End(reading) => return Ok(Ok(reading)),
                Step::Event(event) => {
                    quiet_since = Instant::now();
                    if self.last_event.is_none()
                        && let Err(gone) = self.event(event).await?
                    {
                        return Ok(Err(gone));
                    }
                    if self.last_event.is_some() {
                        (answer, deadline) = (None, None);
                    }
                }
                Step::KeepAlive => {
                    let now = Instant::now();
                    let is_due = now >= quiet_since + KEEP_ALIVE_INTERVAL;
                    if is_due {
                        quiet_since = now;
                    }
                    idle.as_mut().reset(quiet_since + KEEP_ALIVE_INTERVAL);
                    if is_due && self.has_sent {
                        let event = json_object! { "type": KEEP_ALIVE, "sequence_number": self.sequence.take() };
                        if let Err(gone) = self.send_event(event)? {
                            return Ok(Err(gone));
                        }
                    }
                }
                Step::Interrupt(event_id) => {
                    self.interrupt_id = event_id;
                    answer = self.started.graceful_interrupt.trigger();
                    if answer.is_none() {
                        return Ok(Ok(Reading::Interrupted));
                    }
                    deadline = Some(Instant::now() + INTERRUPT_ACK_TIMEOUT);
                }
                Step::Answer(InterruptAnswer::Accepted) => {
                    self.accept_interrupt()?;
                    answer = None;
                    deadline = Some(Instant::now() + INTERRUPT_DRAIN_TIMEOUT);
                }
                // The upstream is hung up on.
                Step::Answer(InterruptAnswer::Rejected) | Step::Deadline => {
                    return Ok(Ok(Reading::Interrupted));
                }
            }
        }
    }

    async fn event(&mut self, event: Json) -> Result<Result<(), Gone>> {
        let (event, _) = self.started.committer.apply(event).await?;
        let Json::Object(event) = self.started.complete.complete(event) else {
            return Err(anyhow!("an event of a response is no object"));
        };
        let event = Json::from(self.written_down(std::sync::Arc::unwrap_or_clone(event)));

        if let Some(response) = event.get("response").and_then(Json::as_object) {
            self.last_response = Some(response.clone());
        }
        let index = event.get("output_index").and_then(Json::as_index).unwrap_or(0);
        match kind(&event) {
            "error" | "response.failed" => self.has_failed = true,
            "response.created" => self.turn.progress().is_created = true,
            "response.output_item.added" => {
                if let Some(id) = item_id(&event) {
                    self.pending.insert(index, id.to_owned());
                }
            }
            "response.output_item.done" => {
                self.pending.remove(&index);
                self.finished
                    .insert(index, event.get("item").cloned().unwrap_or(Json::Null));
            }
            "response.output_item.interrupted" => drop(self.pending.remove(&index)),
            _ => {}
        }

        let is_last = is_terminal_event(&event);
        let Json::Object(event) = event else {
            unreachable!("the event was made of an object")
        };
        let mut event = std::sync::Arc::unwrap_or_clone(event);
        if is_last {
            self.turn.progress().has_ended = true;
            self.last_event = Some(event);
            return Ok(Ok(()));
        }
        self.sequence.renumber(&mut event);
        self.has_sent = true;
        self.send_event(event)
    }

    /// Ends a response that its upstream did not end when it was interrupted.
    /// What was finished of it stays.
    /// <https://github.com/openai/codex/blob/12de0e395d3313bc564190d983cb4f5acf0be713/codex-rs/core/tests/suite/pending_input.rs#L1140-L1168>
    async fn end_interrupted(&mut self) -> Result<Result<(), Gone>> {
        self.accept_interrupt()?;
        // Hangs up on the upstream.
        self.started.events = Box::pin(futures_util::stream::empty());
        for (index, id) in std::mem::take(&mut self.pending) {
            let event = json_object! {
                "type": "response.output_item.interrupted",
                "response_id": self.turn.response_id.as_str(),
                "item_id": id,
                "output_index": index,
                "sequence_number": self.sequence.take(),
            };
            let event = self.written_down(event);
            if let Err(gone) = self.send_event(event)? {
                return Ok(Err(gone));
            }
        }
        self.started.committer.commit_interrupted().await?;

        let last = self.last_response.take().unwrap_or_default();
        let stated = |name: &str, otherwise: &str| {
            let stated = last.get(name).filter(|value| !value.is_null()).cloned();
            stated.unwrap_or_else(|| otherwise.into())
        };
        let output: Vec<Json> = std::mem::take(&mut self.finished).into_values().collect();
        let response = json_object! {
            ..&last,
            "id": self.turn.response_id.as_str(),
            "object": stated("object", "response"),
            "model": stated("model", &self.started.model),
            "status": "incomplete",
            "output": output,
            "error": Json::Null,
            "incomplete_details": json!({ "reason": "interrupted" }),
        };
        let complete = &mut self.started.complete;
        // Whatever the client said, its connection remembers it.
        complete.defaults.stored = true;
        let event = json_object! {
            "type": "response.incomplete",
            "sequence_number": self.sequence.take(),
            "response": complete.response(&response, true),
        };
        let event = self.written_down(event);
        self.turn.progress().has_ended = true;
        self.send_event(event)
    }
}
