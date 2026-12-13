use super::*;
use crate::management_auth::ManagementExtension;
use crate::management_record::{MAX_PAGE_BYTES, MAX_PAGE_RECORDS};
use p2panda_auth::{
    Access, GroupsExtensionArgs,
    group::{GroupAction, GroupMember},
};
use p2panda_core::{Header, SigningKey};

fn promotion(
    root: &SigningKey,
    admin: &SigningKey,
    dependency: Hash,
    log: [u8; 16],
    body: Option<&[u8]>,
) -> ManagementRecord {
    let mut builder = Header::<ManagementExtension>::builder();
    if let Some(body) = body {
        builder = builder.body(body);
    }
    ManagementRecord::new(
        builder
            .build(
                root,
                ManagementExtension {
                    version: 1,
                    log_id: log,
                    group: GroupsExtensionArgs {
                        group_id: root.verifying_key(),
                        dependencies: vec![dependency],
                        action: GroupAction::Promote {
                            member: GroupMember::Individual(admin.verifying_key()),
                            access: Access::manage(),
                        },
                    },
                },
            )
            .encode(),
        body,
    )
}

#[tokio::test]
async fn pending_count_survives_legacy_open_and_a_ready_predecessor_unlocks_a_full_budget() {
    let root = SigningKey::generate();
    let admin = SigningKey::generate();
    let (anchor, original) = super::tests::genesis(&root, &admin);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("pending.sqlite");
    let mut store = ManagementStore::open(&path, anchor).await.unwrap();
    store.ingest(&original).await.unwrap();
    store.apply_ready().await.unwrap();
    let parent = promotion(&root, &admin, anchor.genesis, [255; 16], None);
    let parent_id = Hash::digest(parent.header());
    for index in 0..MAX_PAGE_RECORDS {
        store
            .ingest(&promotion(
                &root,
                &admin,
                parent_id,
                (index as u128).to_be_bytes(),
                None,
            ))
            .await
            .unwrap();
    }
    let overflow = promotion(
        &root,
        &admin,
        parent_id,
        (MAX_PAGE_RECORDS as u128).to_be_bytes(),
        None,
    );
    assert!(matches!(
        store.ingest(&overflow).await,
        Err(StoreError::PendingBudget)
    ));
    assert_eq!(store.applied_count(), 1);
    store.close().await;

    // The old unlimited store could save one more original. Preserve it when
    // backfilling a database that has no dependency index yet.
    let db = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    sqlx::query("INSERT INTO management_records(id,header,body) VALUES(?,?,?)")
        .bind(Hash::digest(overflow.header()).as_bytes().as_slice())
        .bind(overflow.header())
        .bind(overflow.body())
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DROP TABLE management_requirements")
        .execute(&db)
        .await
        .unwrap();
    db.close().await;
    let mut store = ManagementStore::open(&path, anchor).await.unwrap();
    let held: i64 = sqlx::query_scalar("SELECT count(*) FROM management_records WHERE applied_order IS NULL AND rejected_reason IS NULL")
        .fetch_one(&store.pool).await.unwrap();
    assert_eq!(held, MAX_PAGE_RECORDS as i64 + 1);
    let additional = promotion(
        &root,
        &admin,
        parent_id,
        ((MAX_PAGE_RECORDS + 1) as u128).to_be_bytes(),
        None,
    );
    assert!(matches!(
        store.ingest(&additional).await,
        Err(StoreError::PendingBudget)
    ));
    assert_eq!(store.apply_ready().await.unwrap(), 0);
    store.ingest(&parent).await.unwrap();
    assert!(matches!(
        store
            .apply_ready_inner(|point| point == Checkpoint::AfterGroupsCommit)
            .await,
        Err(StoreError::Interrupted)
    ));
    assert_eq!(
        store.applied_count(),
        2,
        "only the newly arrived predecessor committed"
    );
    // All earlier children are now ready, so their count is no longer a blocked
    // history budget. Ready/complete history has no global record-count ceiling.
    let budget: (i64, i64) =
        sqlx::query_as("SELECT records,bytes FROM management_pending_budget WHERE singleton=1")
            .fetch_one(&store.pool)
            .await
            .unwrap();
    assert_eq!(budget, (0, 0), "unblocked records release both budgets");
    store.ingest(&additional).await.unwrap();
    assert!(
        store
            .get_record(Hash::digest(additional.header()))
            .await
            .unwrap()
            .is_none()
    );
    let held: i64 = sqlx::query_scalar("SELECT count(*) FROM management_records WHERE applied_order IS NULL AND rejected_reason IS NULL")
        .fetch_one(&store.pool).await.unwrap();
    assert_eq!(held, MAX_PAGE_RECORDS as i64 + 2);
    eprintln!(
        "PENDING_BUDGET count_limit={} legacy_originals={} ready_predecessor_admitted=true applied_only=2 ready_queue={held}",
        MAX_PAGE_RECORDS,
        MAX_PAGE_RECORDS + 1
    );
    store.close().await;
}

#[tokio::test]
async fn pending_byte_budget_is_exact_and_complete_history_remains_unbounded() {
    let root = SigningKey::generate();
    let admin = SigningKey::generate();
    let (anchor, original) = super::tests::genesis(&root, &admin);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("bytes.sqlite");
    let mut store = ManagementStore::open(&path, anchor).await.unwrap();
    store.ingest(&original).await.unwrap();
    store.apply_ready().await.unwrap();
    let parent = promotion(&root, &admin, anchor.genesis, [255; 16], None);
    let parent_id = Hash::digest(parent.header());
    let mut body = vec![7; MAX_PAGE_BYTES - 1024];
    let full = loop {
        let record = promotion(&root, &admin, parent_id, [2; 16], Some(&body));
        let size = record.header().len() + body.len();
        if size == MAX_PAGE_BYTES {
            break record;
        }
        body.resize(MAX_PAGE_BYTES - record.header().len(), 7);
    };
    let full_id = store.ingest(&full).await.unwrap();
    assert_eq!(
        store.ingest(&full).await.unwrap(),
        full_id,
        "duplicates consume no additional budget"
    );
    let sibling = promotion(
        &root,
        &admin,
        parent_id,
        [3; 16],
        Some(b"one more signed original"),
    );
    assert!(matches!(
        store.ingest(&sibling).await,
        Err(StoreError::PendingBudget)
    ));
    store.close().await;
    let mut store = ManagementStore::open(&path, anchor).await.unwrap();
    assert!(matches!(
        store.ingest(&sibling).await,
        Err(StoreError::PendingBudget)
    ));
    store.ingest(&parent).await.unwrap();
    assert_eq!(store.apply_ready().await.unwrap(), 2);
    assert_eq!(store.get_record(full_id).await.unwrap(), Some(full.clone()));
    store.ingest(&sibling).await.unwrap();
    assert_eq!(store.apply_ready().await.unwrap(), 1);
    let bytes: i64 = sqlx::query_scalar("SELECT sum(length(header)+coalesce(length(body),0)) FROM management_records WHERE applied_order IS NOT NULL")
        .fetch_one(&store.pool).await.unwrap();
    assert!(bytes > MAX_PAGE_BYTES as i64);
    eprintln!(
        "PENDING_BUDGET byte_limit={MAX_PAGE_BYTES} exact_limit_saved=true overflow_rollback=true ready_predecessor_admitted=true applied_bytes={bytes}"
    );
    store.close().await;
}

#[tokio::test]
async fn legacy_terminal_history_is_pruned_on_reopen_and_allows_portable_export() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("node");
    let node = crate::native_network::NativeNetwork::create(&path)
        .await
        .unwrap();
    let applicant = node.status().node_id;
    let old_token = [0x11u8; 32];
    let recent_token = [0x22u8; 32];
    let active_token = [0x33u8; 32];
    let recent_request = [0x55u8; 16];
    let active_request = [0x66u8; 16];
    let auth = node.anchor.genesis;
    let limit = MAX_PAGE_RECORDS as i64;
    let mut tx = node.store.pool.begin().await.unwrap();
    sqlx::query(
        "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<=?)
        INSERT INTO admission_deliveries
        SELECT ?,CAST(printf('%016x',n) AS BLOB),?,3 FROM seq",
    )
    .bind(limit)
    .bind(applicant.as_bytes().as_slice())
    .bind(auth.as_bytes().as_slice())
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("INSERT INTO precodes VALUES (?,?,?,NULL,?,1,0)")
        .bind(old_token.as_slice())
        .bind(auth.as_bytes().as_slice())
        .bind(unix_now_secs() + 3600)
        .bind(limit + 1)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO precode_redemptions SELECT ?,applicant,request_id FROM admission_deliveries",
    )
    .bind(old_token.as_slice())
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO admission_material_generations SELECT request_id,1 FROM admission_deliveries",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    for (token, request, phase) in [
        (recent_token, recent_request, 3i64),
        (active_token, active_request, 2i64),
    ] {
        sqlx::query("INSERT INTO precodes VALUES (?,?,?,1,1,1,0)")
            .bind(token.as_slice())
            .bind(auth.as_bytes().as_slice())
            .bind(unix_now_secs() + 3600)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO admission_deliveries VALUES (?,?,?,?)")
            .bind(applicant.as_bytes().as_slice())
            .bind(request.as_slice())
            .bind(auth.as_bytes().as_slice())
            .bind(phase)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO precode_redemptions VALUES (?,?,?)")
            .bind(token.as_slice())
            .bind(applicant.as_bytes().as_slice())
            .bind(request.as_slice())
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO admission_material_generations VALUES (?,2)")
        .bind(active_request.as_slice())
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<=?)
        INSERT INTO management_records(id,header,body,rejected_reason)
        SELECT CAST(printf('%032x',n) AS BLOB),X'01',X'0203','legacy rejection' FROM seq",
    )
    .bind(limit)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM admission_deliveries")
            .fetch_one(&node.store.pool)
            .await
            .unwrap(),
        limit + 3,
    );
    node.close().await;

    let node = crate::native_network::NativeNetwork::open(&path)
        .await
        .unwrap();
    let (tombstones, payloads): (i64, i64) = sqlx::query_as(
        "SELECT count(*), coalesce(sum(length(header)+coalesce(length(body),0)),0)
         FROM management_records WHERE rejected_reason IS NOT NULL",
    )
    .fetch_one(&node.store.pool)
    .await
    .unwrap();
    assert_eq!(
        tombstones,
        management_orderer::MAX_REJECTED_MANAGEMENT_TOMBSTONES
    );
    assert_eq!(payloads, 0);
    assert_eq!(node.store.applied_count(), 1);
    let (admission, _) = crate::native_control_backup::export(&node).await.unwrap();
    admission
        .verify_history(applicant, &node.store.authorization())
        .unwrap();
    assert_eq!(admission.codes.len(), 2);
    assert!(!admission.codes.iter().any(|code| code.token == old_token));
    assert_eq!(admission.approvals.len(), 2);
    assert!(admission.material_generations.len() <= MAX_RETAINED_MATERIAL_GENERATIONS as usize + 1);
    assert!(admission.approvals.iter().any(|entry| {
        entry.request == recent_request && entry.code == Some(recent_token) && entry.complete
    }));
    assert!(admission.approvals.iter().any(|entry| {
        entry.request == active_request
            && entry.code == Some(active_token)
            && entry.delivery_phase == Some(2)
    }));
    assert!(
        admission
            .material_generations
            .iter()
            .any(|entry| { entry.request == active_request && entry.generation == 2 })
    );
    node.close().await;
}

#[tokio::test]
async fn lost_done_retries_after_the_exhausted_precode_and_delivery_are_pruned() {
    use crate::admission_gate::ProtocolScope;
    use crate::admission_progress::{AdmissionReceipt, RECEIPT_DONE, RECEIPT_PROVE};
    use crate::connection_coordinator::ADMISSION_RECEIPT_ALPN;
    use crate::control_protocol::{AuthenticatedControl, OwnedControl};
    use crate::manual_admission::serve_admission_receipt;
    use crate::native_network::NativeNetwork;
    use iroh::endpoint::ControlMessageFormat;
    use std::{net::Ipv4Addr, sync::Arc};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("approver");
    let mut approver = NativeNetwork::create(&path).await.unwrap();
    let old = approver
        .issue_precode((unix_now_secs() + 3600) as u64, Some(1))
        .await
        .unwrap();
    let token: [u8; 32] = old.encode()[96..].try_into().unwrap();
    let mut applicant = NativeNetwork::join(directory.path().join("applicant"), old.invitation())
        .await
        .unwrap();
    let base_request_id = applicant.join.unwrap().request_id;
    let request = AdmissionRequest {
        applicant: applicant.node_key.verifying_key(),
        request_id: old.request_id(base_request_id),
    };
    let approved = approver.redeem_precode(token, &request).await.unwrap();
    assert_eq!(approver.precode_usage(&old).await.unwrap(), 1);
    approver
        .store
        .advance_admission_delivery(&approved, AdmissionStage::PendingMaterials)
        .await
        .unwrap();
    let receipt = AdmissionReceipt {
        genesis: approver.anchor.genesis,
        request_id: request.request_id,
        authorization: approved.authorization,
    };
    for record in approver.store.applied_records().await.unwrap() {
        applicant
            .ingest_management_record(record.header(), record.body())
            .await
            .unwrap();
    }
    applicant
        .store
        .save_local_admission_progress(request.request_id, ApplicationProgress::Authorized)
        .await
        .unwrap();
    applicant
        .store
        .save_local_admission_authorization(request.request_id, receipt.authorization)
        .await
        .unwrap();
    let contact = iroh::EndpointAddr::new(old.invitation().contact);
    applicant
        .commit_admission_material(
            approver.scope.clone(),
            approver.secret.clone().unwrap(),
            Some(LocalAdmissionDelivery {
                receipt,
                contact: &contact,
                base_request_id,
            }),
        )
        .await
        .unwrap();
    // Apply retention pressure only when Complete can retire the exhausted code.
    sqlx::query(
        "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<?)
         INSERT INTO precodes (token, origin, expires, stopped)
         SELECT CAST(printf('%032x',n) AS BLOB), origin, expires, 1
         FROM seq CROSS JOIN precodes WHERE token=?",
    )
    .bind(MAX_RETAINED_TERMINAL_PRECODES)
    .bind(token.as_slice())
    .execute(&approver.store.pool)
    .await
    .unwrap();
    // The applicant has saved material and its receipt. Commit the approver's
    // side, but drop the final DONE before the applicant can observe it.
    approver
        .store
        .advance_admission_delivery(&approved, AdmissionStage::Complete)
        .await
        .unwrap();
    assert!(approver.precode_usage(&old).await.is_err());
    assert!(
        approver
            .store
            .approved_admission(&request)
            .await
            .unwrap()
            .is_none()
    );
    approver.close().await;

    let approver = NativeNetwork::open(&path).await.unwrap();
    let applied = approver.store.applied_count();
    let (receipt, _) = applicant
        .store
        .pending_admission_receipts()
        .await
        .unwrap()
        .pop()
        .unwrap();
    let scope = applicant.scope.clone();
    let secret = applicant.secret.clone().unwrap();
    for node in [&approver, &applicant] {
        node.gate
            .register_protocol(ADMISSION_RECEIPT_ALPN, ProtocolScope::AdmissionRequest);
    }
    let server = approver.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    server.set_alpns(vec![ADMISSION_RECEIPT_ALPN.to_vec()]);
    let client = applicant.bind_endpoint(Ipv4Addr::LOCALHOST).await.unwrap();
    let approver = tokio::sync::Mutex::new(approver);
    let target = iroh::EndpointAddr::new(server.id()).with_addrs(server.addr().addrs);
    let (outgoing, incoming) = tokio::join!(
        client.connect_control(target, ADMISSION_RECEIPT_ALPN),
        async {
            server
                .accept()
                .await
                .unwrap()
                .accept_control()
                .unwrap()
                .await
        },
    );
    let outgoing = Arc::new(outgoing.unwrap()).retain_control();
    let incoming = Arc::new(incoming.unwrap()).retain_control();
    let ((), served) = tokio::join!(
        async {
            let exchange = outgoing.open_control_exchange().await.unwrap();
            let wire = receipt.encode();
            exchange
                .send_message(ControlMessageFormat::Fixed { length: wire.len() }, &wire)
                .await
                .unwrap();
            exchange.finish_send().await.unwrap();
            let reply = ControlMessageFormat::Fixed { length: 4 };
            assert_eq!(
                exchange.recv_message(reply).await.unwrap().as_slice(),
                RECEIPT_PROVE
            );
            let _proof = crate::admission_proof::prove_client(&outgoing, &scope, &secret)
                .await
                .unwrap();
            let done = exchange
                .recv_message(ControlMessageFormat::EndTerminated { maximum: 4 })
                .await
                .unwrap();
            assert_eq!(done.as_slice(), RECEIPT_DONE);
            outgoing.close(0u32.into(), b"receipt completed");
        },
        serve_admission_receipt(&approver, &incoming)
    );
    served.unwrap();
    assert_eq!(approver.lock().await.store.applied_count(), applied);
    client.close().await;
    server.close().await;
    applicant.close().await;
    approver.into_inner().close().await;
}
