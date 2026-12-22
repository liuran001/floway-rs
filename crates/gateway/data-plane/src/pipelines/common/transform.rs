//! Streams of events made from streams of events: the `createStream` bodies of
//! the TypeScript stages.

use std::collections::VecDeque;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use floway_json::Json;
use floway_upstream_runtime::StreamFailure;
use floway_upstream_runtime::ops::EventStream;
use futures_util::{Stream, StreamExt};

/// Makes other events of a stream's events.
pub trait Transform<T = Json>: Send + 'static {
    /// Adds what `event` becomes to `out`. A failure ends the stream after
    /// what is in `out`.
    fn event(&mut self, event: T, out: &mut Vec<T>) -> Result<(), StreamFailure>;

    /// The stream ended without a failure.
    fn end(&mut self, _out: &mut Vec<T>) -> Result<(), StreamFailure> {
        Ok(())
    }

    /// The stream failed, but Floway did not. What is added to `out` goes
    /// before the failure.
    fn broke_off(&mut self, _out: &mut Vec<T>) -> Result<(), StreamFailure> {
        Ok(())
    }

    /// What else comes means nothing. It is still read, so that whoever
    /// measures the stream sees its end.
    fn is_finished(&self) -> bool {
        false
    }
}

struct Transformed<T, X> {
    /// Absent once the stream failed.
    events: Option<EventStream<T>>,
    by: X,
    made: Vec<T>,
    ready: VecDeque<T>,
    failure: Option<StreamFailure>,
}

pub fn transform<T: Send + 'static>(events: EventStream<T>, by: impl Transform<T>) -> EventStream<T> {
    Box::pin(Transformed {
        events: Some(events),
        by,
        made: Vec::new(),
        ready: VecDeque::new(),
        failure: None,
    })
}

// Nothing in it is pinned.
impl<T, X> Unpin for Transformed<T, X> {}

impl<T, X: Transform<T>> Stream for Transformed<T, X> {
    type Item = Result<T, StreamFailure>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if let Some(event) = this.ready.pop_front() {
                return Poll::Ready(Some(Ok(event)));
            }
            if let Some(failure) = this.failure.take() {
                return Poll::Ready(Some(Err(failure)));
            }
            let Some(events) = &mut this.events else {
                return Poll::Ready(None);
            };
            let is_finished = this.by.is_finished();
            let made = match ready!(events.poll_next_unpin(cx)) {
                Some(Ok(event)) if !is_finished => this.by.event(event, &mut this.made),
                Some(Err(failure @ StreamFailure::Internal(_))) if !is_finished => Err(failure),
                Some(Err(failure)) if !is_finished => this.by.broke_off(&mut this.made).and(Err(failure)),
                Some(_) => Ok(()),
                None => {
                    this.events = None;
                    if is_finished {
                        Ok(())
                    } else {
                        this.by.end(&mut this.made)
                    }
                }
            };
            this.ready.extend(this.made.drain(..));
            if let Err(failure) = made {
                this.failure = Some(failure);
                this.events = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;
    use futures_util::stream;

    use super::*;

    /// Says every number twice until it is told to stop or to fail.
    struct Echo {
        stops_at: u32,
        fails_at: u32,
        saw: u32,
    }

    impl Transform<u32> for Echo {
        fn event(&mut self, event: u32, out: &mut Vec<u32>) -> Result<(), StreamFailure> {
            self.saw = event;
            out.extend([event, event]);
            if event == self.fails_at {
                return Err(StreamFailure::Internal(anyhow!("failed at {event}")));
            }
            Ok(())
        }

        fn end(&mut self, out: &mut Vec<u32>) -> Result<(), StreamFailure> {
            out.push(100);
            Ok(())
        }

        fn is_finished(&self) -> bool {
            self.saw >= self.stops_at
        }
    }

    async fn run(events: Vec<Result<u32, &'static str>>, stops_at: u32, fails_at: u32) -> Vec<Result<u32, String>> {
        let events = stream::iter(events).map(|event| event.map_err(|error| StreamFailure::Internal(anyhow!(error))));
        let echo = Echo {
            stops_at,
            fails_at,
            saw: 0,
        };
        let made = transform(Box::pin(events), echo);
        made.map(|event| event.map_err(|error| error.to_string()))
            .collect()
            .await
    }

    #[tokio::test]
    async fn makes_events_until_the_stream_ends_or_fails() {
        assert_eq!(run(vec![Ok(1), Ok(2)], 9, 9).await, [1, 1, 2, 2, 100].map(Ok));
        let broken = run(vec![Ok(1), Err("gone"), Ok(2)], 9, 9).await;
        assert_eq!(broken, [Ok(1), Ok(1), Err("gone".to_owned())]);
        let failed = run(vec![Ok(1), Ok(2)], 9, 1).await;
        assert_eq!(failed, [Ok(1), Ok(1), Err("failed at 1".to_owned())]);
    }

    #[tokio::test]
    async fn reads_on_after_it_is_finished() {
        assert_eq!(run(vec![Ok(1), Ok(2), Err("gone")], 1, 9).await, [1, 1].map(Ok));
    }
}
