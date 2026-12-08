use crate::data_stream::DataStream;
use crate::device_name::DeviceNames;
use crate::management_auth::{ManagementAuth, NetworkAnchor};
use crate::service_protocol::*;
use p2panda_core::Hash;
use std::io;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn transfer(sync: &MemberSync, anchor: NetworkAnchor) -> io::Result<MemberSync> {
    let (mut sending, mut wire, _unused) = DataStream::local(128 * 1024);
    let (mut receiving, _unused, mut input) = DataStream::local(128 * 1024);
    let writer = async {
        sync.write(&mut sending).await?;
        sending.finish()
    };
    let relay = async {
        tokio::io::copy(&mut wire, &mut input).await?;
        input.shutdown().await
    };
    let (_, _, received) =
        tokio::try_join!(writer, relay, MemberSync::read(&mut receiving, anchor))?;
    Ok(received)
}

async fn transfer_resuming<F, Fut>(
    sync: &MemberSync,
    anchor: NetworkAnchor,
    local: ManagementRecords,
    persist: F,
) -> io::Result<MemberSync>
where
    F: FnMut(ManagementRecords) -> Fut,
    Fut: std::future::Future<Output = io::Result<()>>,
{
    let (mut sending, mut outgoing, mut sender_input) = DataStream::local(128 * 1024);
    let (mut receiving, mut feedback, mut receiver_input) = DataStream::local(128 * 1024);
    let sender = async {
        sync.write_resuming(&mut sending).await?;
        sending.finish()
    };
    let up = async {
        tokio::io::copy(&mut outgoing, &mut receiver_input).await?;
        receiver_input.shutdown().await
    };
    let down = async {
        tokio::io::copy(&mut feedback, &mut sender_input).await?;
        sender_input.shutdown().await
    };
    let receiver = async {
        let result = MemberSync::read_resuming(
            &mut receiving,
            anchor,
            local.clone(),
            ManagementAuth::replay_records(anchor, &local).unwrap(),
            persist,
        )
        .await?;
        receiving.finish()?;
        Ok::<_, io::Error>(result)
    };
    let (_, _, _, result) = tokio::try_join!(sender, up, down, receiver)?;
    Ok(result)
}

#[tokio::test]
async fn member_sync_pages_encoded_bytes_and_preserves_signed_records() {
    use crate::management_auth::ManagementExtension;
    use p2panda_auth::{
        Access, GroupsExtensionArgs,
        group::{GroupAction, GroupMember},
    };
    use p2panda_core::{Header, SigningKey};
    let root = SigningKey::generate();
    let member = SigningKey::generate();
    let administrator = SigningKey::generate();
    let body = vec![255; 2_200_000];
    let genesis = Header::builder()
        .body(&body)
        .build(
            &root,
            ManagementExtension {
                version: 1,
                log_id: [1; 16],
                group: GroupsExtensionArgs {
                    group_id: root.verifying_key(),
                    dependencies: vec![],
                    action: GroupAction::Create {
                        initial_members: vec![
                            (
                                GroupMember::Individual(root.verifying_key()),
                                Access::manage(),
                            ),
                            (
                                GroupMember::Individual(administrator.verifying_key()),
                                Access::manage(),
                            ),
                        ],
                    },
                },
            },
        )
        .encode();
    let anchor = NetworkAnchor {
        root: root.verifying_key(),
        genesis: Hash::digest(&genesis),
    };
    let grant = Header::builder()
        .body(&body)
        .build(
            &root,
            ManagementExtension {
                version: 1,
                log_id: [2; 16],
                group: GroupsExtensionArgs {
                    group_id: root.verifying_key(),
                    dependencies: vec![anchor.genesis],
                    action: GroupAction::Add {
                        member: GroupMember::Individual(member.verifying_key()),
                        access: Access::read(),
                    },
                },
            },
        )
        .encode();
    let records = vec![(genesis, Some(body.clone())), (grant, Some(body))];
    let sync = MemberSync::new(
        ServiceBundle {
            management: records.clone(),
            services: vec![],
        },
        DeviceNames::default(),
        MemberSyncMode::Management,
    );
    assert!(serde_json::to_vec(&sync).unwrap().len() > TEST_MAX_BUNDLE_BYTES);
    let received = transfer(&sync, anchor).await.unwrap();
    assert_eq!(received.bundle.management, records);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("prefix.sqlite");
    let saved = tokio::sync::Mutex::new(
        crate::management_store::ManagementStore::open(&path, anchor)
            .await
            .unwrap(),
    );
    let interrupted = transfer_resuming(&sync, anchor, Vec::new(), |page| {
        let saved = &saved;
        async move {
            saved
                .lock()
                .await
                .apply_batch(&page)
                .await
                .map_err(|error| io::Error::other(error.to_string()))?;
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "lost page acknowledgement",
            ))
        }
    })
    .await;
    assert!(interrupted.is_err());
    saved.into_inner().close().await;
    let reopened = crate::management_store::ManagementStore::open(&path, anchor)
        .await
        .unwrap();
    let retained: ManagementRecords = reopened
        .applied_records()
        .await
        .unwrap()
        .into_iter()
        .map(|record| (record.header, record.body))
        .collect();
    assert_eq!(retained, records[..1]);
    let durable_ids: std::collections::BTreeSet<_> = retained
        .iter()
        .map(|(header, _)| Hash::digest(header))
        .collect();
    let saved = tokio::sync::Mutex::new(reopened);
    let resumed = transfer_resuming(&sync, anchor, retained, |page| {
        assert!(
            page.iter()
                .all(|(header, _)| !durable_ids.contains(&Hash::digest(header))),
            "an already durable record was transmitted again"
        );
        let saved = &saved;
        async move {
            saved
                .lock()
                .await
                .apply_batch(&page)
                .await
                .map_err(|error| io::Error::other(error.to_string()))
        }
    })
    .await
    .unwrap();
    saved.into_inner().close().await;
    assert_eq!(resumed.bundle.management, records);
    assert!(received.mode() == MemberSyncMode::Management);
    let wrong_network = NetworkAnchor {
        root: member.verifying_key(),
        genesis: anchor.genesis,
    };
    assert!(transfer(&sync, wrong_network).await.is_err());
    let merged = ServiceBundle::default()
        .reconcile(anchor, &received.bundle)
        .unwrap();
    let (auth, _) = merged.bundle.verify(anchor).unwrap();
    assert!(
        auth.nodes()
            .iter()
            .any(|(id, _)| *id == member.verifying_key())
    );
    let first_page = test_continuing_page(MemberSync::new(
        ServiceBundle {
            management: records[..1].to_vec(),
            services: vec![],
        },
        DeviceNames::default(),
        MemberSyncMode::Management,
    ));
    let (mut receiving, _unused, mut input) = DataStream::local(128 * 1024);
    let truncated = async {
        for chunk in first_page.chunks(crate::data_stream::CHUNK_BYTES) {
            input.write_u32(chunk.len() as u32).await.unwrap();
            input.write_all(chunk).await.unwrap();
        }
        input.write_u32(0).await.unwrap();
        input.shutdown().await.unwrap();
    };
    let (_, result) = tokio::join!(truncated, MemberSync::read(&mut receiving, anchor));
    assert!(
        result.is_err(),
        "a verified prefix is not a complete history"
    );
}
