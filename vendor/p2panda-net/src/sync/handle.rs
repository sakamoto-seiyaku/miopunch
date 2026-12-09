// SPDX-License-Identifier: MIT OR Apache-2.0

use std::fmt::Debug;
use std::sync::{Arc, OnceLock};

use futures_util::future::{FutureExt, Shared};
use futures_util::{Stream, StreamExt};
use p2panda_core::Topic;
use p2panda_sync::FromSync;
use ractor::{ActorRef, call};
use thiserror::Error;
use tokio::sync::{broadcast, oneshot};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;

use crate::sync::actors::{ToSyncManager, ToTopicManager};

type CloseRequest<M, E> =
    Result<Shared<oneshot::Receiver<()>>, Arc<ractor::MessagingErr<ToSyncManager<M, E>>>>;

/// Handle to a sync stream.
///
/// The stream can be used to publish messages or to request a subscription.
#[derive(Debug)]
pub struct SyncHandle<M, E>
where
    M: Clone + Send + 'static,
    E: Clone + Send + 'static,
{
    topic: Topic,
    manager_ref: ActorRef<ToSyncManager<M, E>>,
    topic_manager_ref: ActorRef<ToTopicManager<M, E>>,
    close_request: OnceLock<CloseRequest<M, E>>,
}

impl<M, E> SyncHandle<M, E>
where
    M: Clone + Send + 'static,
    E: Clone + Send + 'static,
{
    pub(crate) fn new(
        topic: Topic,
        manager_ref: ActorRef<ToSyncManager<M, E>>,
        topic_manager_ref: ActorRef<ToTopicManager<M, E>>,
    ) -> Self {
        Self {
            topic,
            manager_ref,
            topic_manager_ref,
            close_request: OnceLock::new(),
        }
    }

    fn ensure_open(&self) -> Result<(), SyncHandleError<M, E>> {
        if self.close_request.get().is_some() {
            return Err(SyncHandleError::Closed);
        }
        Ok(())
    }

    /// Publishes a message to the stream.
    pub fn publish(&self, data: M) -> Result<(), SyncHandleError<M, E>> {
        self.ensure_open()?;

        // This would likely be a critical failure for this stream handle, since we are unable to
        // send messages to the sync manager.
        self.topic_manager_ref
            .send_message(ToTopicManager::Publish(data))
            .map_err(Box::new)?;
        Ok(())
    }

    /// Subscribes to the stream.
    ///
    /// The returned `SyncSubscription` provides a means of receiving messages from
    /// the stream.
    pub async fn subscribe(&self) -> Result<SyncSubscription<E>, SyncHandleError<M, E>> {
        self.ensure_open()?;

        if let Some(stream) = call!(
            self.manager_ref,
            ToSyncManager::Subscribe,
            self.topic_manager_ref.get_id()
        )
        .map_err(Box::new)?
        {
            Ok(SyncSubscription::<E>::new(self.topic, stream))
        } else {
            Err(SyncHandleError::StreamNotFound)
        }
    }

    /// Returns the topic of the stream.
    pub fn topic(&self) -> Topic {
        self.topic
    }

    /// Manually starts sync session with given node.
    ///
    /// If there's no transport information for this node this action will fail.
    // TODO: Consider making this public, for this we would need to decide if we want to receive
    // the sync session events and status directly as a stream from the return type?
    #[cfg(test)]
    pub fn initiate_session(&self, node_id: crate::NodeId) {
        self.manager_ref
            .send_message(ToSyncManager::InitiateSync(self.topic, node_id))
            .unwrap();
    }

    /// Release this handle and gracefully close all sync sessions for this topic if it was the
    /// last one.
    ///
    /// This is the same as dropping the handle, except that it can be awaited to ensure that all
    /// sync-related state has been cleaned up.
    pub async fn close(&self) -> Result<(), SyncHandleError<M, E>> {
        // Keep the receiver even if the caller that sent the request stops waiting.
        // Shared retains the completion result for concurrent and later callers.
        self.close_request
            .get_or_init(|| {
                let (reply, reply_rx) = oneshot::channel();
                self.manager_ref
                    .send_message(ToSyncManager::ReleaseHandle(
                        self.topic_manager_ref.get_id(),
                        reply,
                    ))
                    .map_err(Arc::new)?;
                Ok(reply_rx.shared())
            })
            .clone()?
            .await?;
        Ok(())
    }
}

impl<M, E> Drop for SyncHandle<M, E>
where
    M: Clone + Send + 'static,
    E: Clone + Send + 'static,
{
    fn drop(&mut self) {
        if self.close_request.get_mut().is_none() {
            let (reply, _reply_rx) = oneshot::channel();

            // Ignore error here as the actor might already be dropped.
            let _ = self.manager_ref.send_message(ToSyncManager::ReleaseHandle(
                self.topic_manager_ref.get_id(),
                reply,
            ));
        }
    }
}

/// Handle to a sync subscription.
///
/// The stream can be used to receive messages from the stream.
pub struct SyncSubscription<E> {
    topic: Topic,
    // Messages sent directly from the topic manager.
    from_sync_rx: BroadcastStream<FromSync<E>>,
}

impl<E> SyncSubscription<E>
where
    E: Clone + Send + 'static,
{
    pub(crate) fn new(topic: Topic, from_sync_rx: broadcast::Receiver<FromSync<E>>) -> Self {
        Self {
            topic,
            from_sync_rx: BroadcastStream::new(from_sync_rx),
        }
    }

    /// Returns the topic of the stream.
    pub fn topic(&self) -> Topic {
        self.topic
    }
}

impl<E> Stream for SyncSubscription<E>
where
    E: Clone + Send + 'static,
{
    type Item = Result<FromSync<E>, BroadcastStreamRecvError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.from_sync_rx.poll_next_unpin(cx)
    }
}

#[derive(Debug, Error)]
pub enum SyncHandleError<M, E> {
    /// Messaging with internal actor via RPC failed.
    #[error(transparent)]
    ActorRpc(#[from] Box<ractor::RactorErr<ToSyncManager<M, E>>>),

    #[error(transparent)]
    Publish(#[from] Box<ractor::MessagingErr<ToTopicManager<M, E>>>),

    #[error("no stream exists for the given topic")]
    StreamNotFound,

    #[error("sync handle was closed")]
    Closed,

    #[error(transparent)]
    Close(#[from] Arc<ractor::MessagingErr<ToSyncManager<M, E>>>),

    #[error("sync manager stopped before confirming close")]
    CloseUnconfirmed(#[from] oneshot::error::RecvError),
}

#[cfg(test)]
mod tests {
    use ractor::thread_local::{ThreadLocalActor, ThreadLocalActorSpawner};
    use ractor::{ActorCell, ActorId, ActorProcessingErr};
    use tokio::sync::mpsc;

    use super::*;

    #[derive(Default)]
    struct CaptureRelease;

    impl ThreadLocalActor for CaptureRelease {
        type Msg = ToSyncManager<(), ()>;
        type Arguments = mpsc::UnboundedSender<(ActorId, oneshot::Sender<()>)>;
        type State = Self::Arguments;

        async fn pre_start(
            &self,
            _myself: ActorRef<Self::Msg>,
            args: Self::Arguments,
        ) -> Result<Self::State, ActorProcessingErr> {
            Ok(args)
        }

        async fn handle(
            &self,
            _myself: ActorRef<Self::Msg>,
            message: Self::Msg,
            releases: &mut Self::State,
        ) -> Result<(), ActorProcessingErr> {
            if let ToSyncManager::ReleaseHandle(id, reply) = message {
                releases.send((id, reply)).unwrap();
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn concurrent_close_shares_confirmation_even_if_the_first_caller_cancels() {
        for confirm in [true, false] {
            let (releases, mut requests) = mpsc::unbounded_channel();
            let (manager, task) =
                CaptureRelease::spawn(None, releases, ThreadLocalActorSpawner::new())
                    .await
                    .unwrap();

            let topic_manager: ActorRef<ToTopicManager<(), ()>> =
                ActorCell::from(manager.clone()).into();
            let topic_manager_id = topic_manager.get_id();
            let handle = SyncHandle::new(Topic::random(), manager.clone(), topic_manager);
            let mut first = Box::pin(handle.close());
            let mut second = Box::pin(handle.close());
            let mut third = Box::pin(handle.close());

            assert!(futures_util::poll!(&mut first).is_pending());
            let (id, reply) =
                tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(id, topic_manager_id);
            assert!(futures_util::poll!(&mut second).is_pending());
            assert!(futures_util::poll!(&mut third).is_pending());
            drop(first);

            if confirm {
                reply.send(()).unwrap();
            } else {
                drop(reply);
            }

            for result in [second.await, third.await, handle.close().await] {
                if confirm {
                    result.unwrap();
                } else {
                    assert!(matches!(result, Err(SyncHandleError::CloseUnconfirmed(_))));
                }
            }

            drop(handle);
            manager.drain_and_wait(None).await.unwrap();
            task.await.unwrap();
            assert!(
                requests.try_recv().is_err(),
                "close sent more than one release"
            );
        }
    }
}
