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
