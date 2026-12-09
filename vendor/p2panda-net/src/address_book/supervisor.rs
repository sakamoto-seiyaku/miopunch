// SPDX-License-Identifier: MIT OR Apache-2.0

use ractor::ActorCell;
use ractor::thread_local::{ThreadLocalActor, ThreadLocalActorSpawner};

use crate::address_book::actor::AddressBookActor;
use crate::address_book::{AddressBook, AddressBookError, Builder};
use crate::supervisor::{ChildActor, ChildActorFut, Supervisor};

impl Builder {
    pub async fn spawn_linked(
        self,
        supervisor: &Supervisor,
    ) -> Result<AddressBook, AddressBookError> {
        let address_book = AddressBook::new(None, self.into_store().await?);
        supervisor.start_child_actor(address_book.clone()).await?;
        Ok(address_book)
    }
}

impl ChildActor for AddressBook {
    fn on_start(
        &self,
        supervisor: ActorCell,
        thread_pool: ThreadLocalActorSpawner,
    ) -> ChildActorFut<'_> {
        Box::pin(async move {
            // Spawn our actor as a child of the supervisor.
            let (actor_ref, _) = AddressBookActor::spawn_linked(
                None,
                (self.startup_store.clone(),),
                supervisor,
                thread_pool,
            )
            .await?;

            // Update the reference to our actor, we need this to send messages to it.
            let mut inner = self.inner.write().await;
            inner.actor_ref.replace(actor_ref.clone());

            Ok(actor_ref.into())
        })
    }
}

#[cfg(test)]
mod tests {
    use p2panda_store::SqliteStoreBuilder;

    use super::*;
    use crate::addrs::NodeInfo;
    use crate::test_utils::test_args_from_seed;

    #[tokio::test]
    async fn linked_address_book_accepts_default_and_supplied_stores() {
        let supervisor = Supervisor::builder().spawn().await.unwrap();
        let node_id = test_args_from_seed([19; 32]).verifying_key;

        let default_book = Builder::new().spawn_linked(&supervisor).await.unwrap();
        assert!(default_book.node_info(node_id).await.unwrap().is_none());

        let store = SqliteStoreBuilder::new().build().await.unwrap();
        let seed_book = Builder::new().store(store.clone()).spawn().await.unwrap();
        assert!(
            seed_book
                .insert_node_info(NodeInfo::new(node_id))
                .await
                .unwrap()
        );

        let linked_book = Builder::new()
            .store(store)
            .spawn_linked(&supervisor)
            .await
            .unwrap();
        assert!(linked_book.node_info(node_id).await.unwrap().is_some());
        assert!(default_book.node_info(node_id).await.unwrap().is_none());
    }
}
