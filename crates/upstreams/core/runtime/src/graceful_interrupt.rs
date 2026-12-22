//! Port of `upstreams/core/runtime/src/graceful-interrupt.ts`: asks the turn a
//! client connection is on to end early without tearing its upstream
//! connection down.

use std::sync::{Mutex, PoisonError};

use tokio::sync::oneshot;

/// What the upstream says to being interrupted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptAnswer {
    /// It is on its way to a terminal event.
    Accepted,
    /// The turn has to be cancelled.
    Rejected,
}

/// Where a turn puts the answer. Dropped without one if the turn ends first.
pub type InterruptRequest = oneshot::Sender<InterruptAnswer>;

#[derive(Debug, Default)]
pub struct GracefulInterrupt {
    turn: Mutex<Option<oneshot::Sender<InterruptRequest>>>,
}

impl GracefulInterrupt {
    /// Takes the interrupt for a turn, until the turn drops the receiver.
    pub fn register(&self) -> oneshot::Receiver<InterruptRequest> {
        let (turn, request) = oneshot::channel();
        *self.turn.lock().unwrap_or_else(PoisonError::into_inner) = Some(turn);
        request
    }

    /// Interrupts the turn, or nothing if none can be interrupted now.
    pub fn trigger(&self) -> Option<oneshot::Receiver<InterruptAnswer>> {
        let turn = self.turn.lock().unwrap_or_else(PoisonError::into_inner).take()?;
        let (request, answer) = oneshot::channel();
        turn.send(request).ok()?;
        Some(answer)
    }
}
