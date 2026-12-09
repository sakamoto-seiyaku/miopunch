// SPDX-License-Identifier: MIT OR Apache-2.0

use p2panda_store::{SqliteStore, SqliteStoreBuilder};
use ractor::thread_local::{ThreadLocalActor, ThreadLocalActorSpawner};

use crate::address_book::actor::AddressBookActor;
use crate::address_book::{AddressBook, AddressBookError};

pub struct Builder {
    pub(crate) store: Option<SqliteStore>,
}

impl Builder {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self { store: None }
    }

    pub fn store(mut self, store: SqliteStore) -> Self {
        self.store = Some(store);
        self
    }

    pub(super) async fn into_store(self) -> Result<SqliteStore, AddressBookError> {
        // Use in-memory address book store by default.
        Ok(match self.store {
            Some(store) => store,
            None => SqliteStoreBuilder::new().build().await?,
        })
    }

    pub async fn spawn(self) -> Result<AddressBook, AddressBookError> {
        let store = self.into_store().await?;

        let (actor_ref, _) = {
            let thread_pool = ThreadLocalActorSpawner::new();
            let args = (store.clone(),);
            AddressBookActor::spawn(None, args, thread_pool).await?
        };

        Ok(AddressBook::new(Some(actor_ref), store))
    }
}
