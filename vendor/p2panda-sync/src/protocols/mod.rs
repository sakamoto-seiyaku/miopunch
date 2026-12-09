// SPDX-License-Identifier: MIT OR Apache-2.0

//! Implementations of the `Protocol` trait for two-party topic handshake and sync.
mod log_sync;
mod topic_handshake;
mod topic_log_sync;

pub use log_sync::*;
pub use topic_handshake::*;
pub use topic_log_sync::*;

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use futures_util::Sink;

/// One outbound message, with completion data retained across cancelled select polls.
struct PendingSend<M, C>(Option<(Option<M>, C)>);

struct PendingFlush<'a, M, C, S> {
    pending: &'a mut PendingSend<M, C>,
    sink: &'a mut S,
}

impl<M, C, S> Unpin for PendingFlush<'_, M, C, S> {}

impl<M, C, S: Sink<M> + Unpin> Future for PendingFlush<'_, M, C, S> {
    type Output = Result<C, S::Error>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let Some((message, _)) = &mut this.pending.0 else {
            return Poll::Pending;
        };
        let mut sink = Pin::new(&mut *this.sink);
        if message.is_some() {
            ready!(sink.as_mut().poll_ready(cx))?;
            if let Some(message) = message.take() {
                sink.as_mut().start_send(message)?;
            }
        }
        ready!(sink.poll_flush(cx))?;
        match this.pending.0.take() {
            Some((_, completion)) => Poll::Ready(Ok(completion)),
            None => Poll::Pending,
        }
    }
}

impl<M, C> PendingSend<M, C> {
    fn new() -> Self {
        Self(None)
    }

    fn is_pending(&self) -> bool {
        self.0.is_some()
    }

    fn queue(&mut self, message: M, completion: C) {
        self.0 = Some((Some(message), completion));
    }

    fn flush<'a, S: Sink<M> + Unpin>(&'a mut self, sink: &'a mut S) -> PendingFlush<'a, M, C, S> {
        PendingFlush {
            pending: self,
            sink,
        }
    }
}
