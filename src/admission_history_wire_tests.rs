use crate::admission_history_wire::test_fixtures::signed_history;
use crate::admission_history_wire::*;
use crate::management_auth::ManagementAuth;
use iroh::endpoint::{ControlExchange, ControlMessageFormat};
use p2panda_core::Hash;
use std::io;

#[tokio::test]
async fn verified_prefix_survives_reopen_and_resumes_only_the_remaining_originals() {
    use crate::management_store::ManagementStore;
    use iroh::{
        Endpoint, EndpointAddr,
        endpoint::{Connection, presets},
    };
    use std::{net::Ipv4Addr, time::Duration};
    let (anchor, records, _, _) = signed_history();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("staging.sqlite");
    let store = ManagementStore::open(&path, anchor).await.unwrap();
    let bind = || async {
        Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .alpns(vec![b"admission-history-test".to_vec()])
            .bind()
            .await
            .unwrap()
    };
    let (client, server) = tokio::join!(bind(), bind());
    let address = EndpointAddr::new(server.id()).with_addrs(server.addr().addrs);
    let (outgoing, incoming) =
        tokio::join!(client.connect(address, b"admission-history-test"), async {
            server.accept().await.unwrap().await
        });
    let (outgoing, incoming) = (outgoing.unwrap(), incoming.unwrap());
    let binding = HistoryBinding {
        anchor,
        provider: *server.id().as_bytes(),
        request: [7; 16],
        generation: 0,
    };

    async fn transfer(
        outgoing: &Connection,
        incoming: &Connection,
        store: &ManagementStore,
        binding: HistoryBinding,
        previous: Option<HistoryCheckpoint>,
        records: &Records,
        stop: bool,
    ) -> io::Result<(Hash, Records, Option<ManagementAuth>)> {
        let sending = async {
            let (send, recv) = outgoing.open_bi().await.map_err(io::Error::other)?;
            let exchange = ControlExchange::from_streams(send, recv);
            let result = History::paged(binding.anchor.genesis, records)?
                .send(&exchange)
                .await;
            if result.is_ok() {
                exchange
                    .send_message(ControlMessageFormat::Fixed { length: 1 }, &[1])
                    .await?;
                exchange.finish_send().await?;
            }
            result
        };
        let receiving = async {
            let (send, recv) = incoming.accept_bi().await.map_err(io::Error::other)?;
            let exchange = ControlExchange::from_streams(send, recv);
            let result = receive(
                &exchange,
                PAGED_HISTORY,
                binding,
                previous,
                move |checkpoint| async move {
                    store
                        .save_admission_history(&checkpoint)
                        .await
                        .map_err(io::Error::other)?;
                    if stop {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    Ok(())
                },
            )
            .await;
            if result.is_ok() {
                // Production retains this exchange for AUTH/secret delivery.
                // Keep its final page ACK live until the sender consumes it.
                exchange
                    .recv_message(ControlMessageFormat::Fixed { length: 1 })
                    .await?;
            }
            result
        };
        let (sent, received) = tokio::join!(sending, receiving);
        if stop {
            assert!(sent.is_err());
        } else {
            sent?;
        }
        received
    }
    let stopped = tokio::time::timeout(
        Duration::from_secs(8),
        transfer(&outgoing, &incoming, &store, binding, None, &records, true),
    )
    .await
    .unwrap();
    assert!(stopped.is_err());
    let saved = store.admission_history_checkpoint().await.unwrap().unwrap();
    assert_eq!(saved.records.to_vec(), records[..TEST_TARGET_RECORDS]);
    assert!(!saved.complete);
    assert_eq!(
        store.applied_count(),
        0,
        "staged authorization is not an active member view"
    );
    store.close().await;
    let store = ManagementStore::open(&path, anchor).await.unwrap();
    let previous = store.admission_history_checkpoint().await.unwrap().unwrap();
    assert_eq!(previous.binding, binding);
    assert_eq!(previous.records.to_vec(), saved.records.to_vec());
    let received = tokio::time::timeout(
        Duration::from_secs(8),
        transfer(
            &outgoing,
            &incoming,
            &store,
            binding,
            Some(previous),
            &records,
            false,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(received.1, records);
    let verified_auth = received.2.unwrap();
    assert_eq!(verified_auth.headers().len(), records.len());
    let completed = store.admission_history_checkpoint().await.unwrap().unwrap();
    assert!(completed.complete);
    assert_eq!(completed.records.to_vec(), records);
    assert_eq!(
        completed.test_prepared_count(),
        Some(records.len()),
        "completing paged receive must retain the verified cache for secret-stage retries"
    );
    // Also verify seeding a cold checkpoint from an already-applied ManagementAuth.
    let cold = HistoryCheckpoint::new(binding, binding.anchor.genesis, records.clone(), true);
    assert!(cold.test_prepared_count().is_none());
    cold.seed_verified(&verified_auth);
    assert_eq!(cold.test_prepared_count(), Some(records.len()));
    assert_eq!(store.applied_count(), 0);
    store.clear_admission_history().await.unwrap();
    assert!(
        store
            .admission_history_checkpoint()
            .await
            .unwrap()
            .is_none()
    );
    store.close().await;
    client.close().await;
    server.close().await;
}
