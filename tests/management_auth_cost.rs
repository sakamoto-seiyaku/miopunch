//! Reproducible allocation/elapsed measurements, deliberately outside ordinary tests.
//! cargo test --test management_auth_cost -- --ignored --nocapture --test-threads=1
use miopunch_native_probe::management_auth::{ManagementAuth, ManagementExtension, NetworkAnchor};
use miopunch_native_probe::management_store::{ManagementRecord, ManagementStore};
use p2panda_auth::group::{GroupAction, GroupMember};
use p2panda_auth::{Access, GroupsExtensionArgs};
use p2panda_core::{Hash, Header, SigningKey};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use miopunch_native_probe::{management_auth, service_policy, service_protocol};
#[path = "../src/management_record/stored_records.rs"]
pub(crate) mod stored_records;
mod management_record { pub(crate) use crate::stored_records; }
#[path = "../src/applied_history.rs"]
mod applied_history;
#[path = "../browser-probe/src/saved_services.rs"]
mod saved_services;

struct Allocations;
static BYTES: AtomicU64 = AtomicU64::new(0);
#[global_allocator]
static ALLOCATOR: Allocations = Allocations;

unsafe impl GlobalAlloc for Allocations {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        BYTES.fetch_add(size as u64, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, size) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc_zeroed(layout) }
    }
}

fn signed(
    root: &SigningKey,
    author: &SigningKey,
    action: GroupAction<p2panda_core::VerifyingKey>,
    dependencies: Vec<Hash>,
    tag: u128,
) -> Vec<u8> {
    Header::<ManagementExtension>::builder()
        .build(
            author,
            ManagementExtension {
                version: 1,
                log_id: tag.to_le_bytes(),
                group: GroupsExtensionArgs {
                    group_id: root.verifying_key(),
                    action,
                    dependencies,
                },
            },
        )
        .encode()
}

fn fixture(count: usize) -> (NetworkAnchor, Vec<Vec<u8>>, [Vec<u8>; 2], Hash) {
    let root = SigningKey::from_bytes(&[1; 32]);
    let admin = SigningKey::from_bytes(&[2; 32]);
    let target = GroupMember::Individual(SigningKey::from_bytes(&[3; 32]).verifying_key());
    let first = signed(
        &root,
        &root,
        GroupAction::Create {
            initial_members: vec![
                (
                    GroupMember::Individual(root.verifying_key()),
                    Access::manage(),
                ),
                (
                    GroupMember::Individual(admin.verifying_key()),
                    Access::manage(),
                ),
            ],
        },
        vec![],
        0,
    );
    let anchor = NetworkAnchor {
        root: root.verifying_key(),
        genesis: Hash::digest(&first),
    };
    let mut records = vec![first];
    // Stable membership cardinality isolates growth in retained operation history.
    for index in 1..count {
        let previous = Hash::digest(records.last().unwrap());
        let action = if index == 1 {
            GroupAction::Add {
                member: target,
                access: Access::read(),
            }
        } else if index % 2 == 0 {
            GroupAction::Promote {
                member: target,
                access: Access::manage(),
            }
        } else {
            GroupAction::Demote {
                member: target,
                access: Access::read(),
            }
        };
        records.push(signed(&root, &root, action, vec![previous], index as u128));
    }
    let dependency = Hash::digest(records.last().unwrap());
    let demote = signed(
        &root,
        &root,
        GroupAction::Demote {
            member: GroupMember::Individual(admin.verifying_key()),
            access: Access::read(),
        },
        vec![dependency],
        count as u128,
    );
    let remove = signed(
        &root,
        &admin,
        GroupAction::Remove { member: target },
        vec![dependency],
        count as u128 + 1,
    );
    let remove_id = Hash::digest(&remove);
    (anchor, records, [demote, remove], remove_id)
}

fn measurement(label: &str, count: usize, start: Instant, before: u64) {
    println!(
        "{label} n={count} elapsed_us={} allocated_bytes={}",
        start.elapsed().as_micros(),
        BYTES.load(Ordering::Relaxed) - before
    );
}

#[test]
#[ignore = "explicit browser permission-projection query cost comparison"]
fn browser_permission_queries_reuse_committed_views() {
    use service_policy::{Service, ServiceAction, ServiceAccess, ServiceLedger};
    use std::sync::Arc;

    for count in [128, 512] {
        let (anchor, originals, concurrent, remove_id) = fixture(count);
        let history = applied_history::AppliedHistory::from(
            originals.into_iter().map(|header| (header, None)).collect::<Vec<_>>(),
        );
        let admin = SigningKey::from_bytes(&[2; 32]);
        let peer = SigningKey::from_bytes(&[3; 32]).verifying_key();
        let local = admin.verifying_key();
        let auth = history.verified_arc(anchor).unwrap();
        let declaration = ServiceLedger::default().author(anchor, auth, &admin,
            ServiceAction::Declare { provider: local, service: Service::Files,
                previous: None, capable: true, enabled: true }).unwrap();
        let originals = vec![declaration];
        let services = saved_services::SavedServices::from(originals.clone());
        let prepared = services.access(&history, anchor, local, auth).unwrap();
        assert!(prepared.permits_service(Service::Files, peer));
        let before = BYTES.load(Ordering::Relaxed);
        let start = Instant::now();
        for _ in 0..128 {
            // The former browser chain cloned authorization in verify, replayed
            // the signed ledger there, then replayed it in service_access again.
            let auth = history.verified(anchor).unwrap().clone();
            ServiceLedger::replay(anchor, &auth, &originals).unwrap();
            let access = ServiceAccess { local, ledger: ServiceLedger::replay(anchor, &auth, &originals).unwrap(), auth };
            assert!(access.permits_service(Service::Files, peer));
        }
        let baseline = BYTES.load(Ordering::Relaxed) - before;
        measurement("browser_permission_queries_before", count, start, before);
        let before = BYTES.load(Ordering::Relaxed);
        let start = Instant::now();
        for _ in 0..128 {
            let auth = history.verified_arc(anchor).unwrap().clone();
            let access = services.access(&history, anchor, local, &auth).unwrap();
            assert!(Arc::ptr_eq(&prepared, &access));
            assert!(access.permits_service(Service::Files, peer));
        }
        let after = BYTES.load(Ordering::Relaxed) - before;
        measurement("browser_permission_queries_cached", count, start, before);
        assert!(after * 10 < baseline);

        // A tentative branch can prepare its own permissions without changing
        // the already committed history or an access view held by a reader.
        let root = SigningKey::from_bytes(&[1; 32]);
        let removed = signed(&root, &root, GroupAction::Remove {
            member: GroupMember::Individual(peer),
        }, auth.tips(), count as u128 + 10);
        let mut next_auth = auth.as_ref().clone();
        next_auth.accept(&removed).unwrap();
        let mut next = history.clone();
        next.push((removed, None));
        next.remember_verified(anchor, next_auth);
        let tentative = services.access(&next, anchor, local, next.verified_arc(anchor).unwrap()).unwrap();
        assert!(!tentative.member(peer));
        assert!(prepared.member(peer));
        let committed = services.access(&history, anchor, local, auth).unwrap();
        assert!(committed.member(peer));
        for order in [[0, 1], [1, 0]] {
            let mut corrected = history.clone();
            let mut view = auth.as_ref().clone();
            for operation in order {
                view.accept(&concurrent[operation]).unwrap();
                corrected.push((concurrent[operation].clone(), None));
                corrected.remember_verified(anchor, view.clone());
                let current = services.access(&corrected, anchor, local, corrected.verified_arc(anchor).unwrap()).unwrap();
                if operation == 1 && corrected.len() == history.len() + 1 {
                    assert!(!current.member(peer));
                }
            }
            let current = services.access(&corrected, anchor, local, corrected.verified_arc(anchor).unwrap()).unwrap();
            assert!(current.member(peer));
            assert!(current.auth.filtered_operation(remove_id));
        }
        assert_eq!(serde_json::to_string(&services).unwrap(), serde_json::to_string(&originals).unwrap());
    }
}

#[test]
#[ignore = "explicit identity-growth cost measurement"]
fn identity_growth_retains_historical_authorization() {
    let root = SigningKey::from_bytes(&[1; 32]);
    for count in [128, 512] {
        let (anchor, mut records, _, _) = fixture(1);
        let mut identities = Vec::new();
        for index in 1..count {
            let mut seed = [0u8; 32];
            seed[..8].copy_from_slice(&(index as u64 + 10).to_le_bytes());
            let identity = SigningKey::from_bytes(&seed).verifying_key();
            records.push(signed(
                &root,
                &root,
                GroupAction::Add {
                    member: GroupMember::Individual(identity),
                    access: Access::read(),
                },
                vec![Hash::digest(records.last().unwrap())],
                index as u128,
            ));
            identities.push(identity);
        }
        let mut auth = ManagementAuth::new(anchor);
        let before = BYTES.load(Ordering::Relaxed);
        let start = Instant::now();
        for bytes in &records {
            auth.accept(bytes).unwrap();
        }
        measurement("identity_growth_append", count, start, before);
        assert_eq!(auth.nodes().len(), count);
        let early = auth.nodes_at(&[Hash::digest(&records[1])]).unwrap();
        assert!(early.iter().any(|(id, _)| *id == identities[0]));
        assert!(
            !early
                .iter()
                .any(|(id, _)| *id == *identities.last().unwrap())
        );
        let before = BYTES.load(Ordering::Relaxed);
        let start = Instant::now();
        let reopened = ManagementAuth::replay(anchor, &records).unwrap();
        measurement("identity_growth_replay", count, start, before);
        assert_eq!(reopened.nodes().len(), count);
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "explicit cost measurement; see module command"]
async fn sequential_append_reopen_and_concurrent_strong_remove_cost() {
    for count in [128, 512] {
        let (anchor, records, concurrent, remove_id) = fixture(count);
        let mut auth = ManagementAuth::new(anchor);
        let before = BYTES.load(Ordering::Relaxed);
        let start = Instant::now();
        for bytes in &records {
            auth.accept(bytes).unwrap();
        }
        measurement("auth_append", count, start, before);
        for order in [[0, 1], [1, 0]] {
            let mut branch = auth.clone();
            let before = BYTES.load(Ordering::Relaxed);
            let start = Instant::now();
            for index in order {
                branch.accept(&concurrent[index]).unwrap();
            }
            measurement(&format!("concurrent_{order:?}"), count, start, before);
            assert!(branch.filtered_operation(remove_id));
            assert_eq!(branch.nodes().len(), 2);
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("management.sqlite");
        let mut store = ManagementStore::open(&path, anchor).await.unwrap();
        let before = BYTES.load(Ordering::Relaxed);
        let start = Instant::now();
        for bytes in &records {
            store
                .ingest(&ManagementRecord::new(bytes.clone(), None))
                .await
                .unwrap();
            assert_eq!(store.apply_ready().await.unwrap(), 1);
        }
        measurement("store_append", count, start, before);
        assert_eq!(store.applied_count(), count as i64);
        store.close().await;
        let before = BYTES.load(Ordering::Relaxed);
        let start = Instant::now();
        let reopened = ManagementStore::open(&path, anchor).await.unwrap();
        measurement("store_reopen", count, start, before);
        assert_eq!(reopened.applied_count(), count as i64);
        assert_eq!(reopened.nodes().len(), 2);
        reopened.close().await;
    }
}

#[test]
#[ignore = "explicit large offline history merge measurement"]
fn offline_history_merge_preserves_both_arrival_orders() {
    for count in [512, 2048] {
        let (anchor, records, concurrent, remove_id) = fixture(count);
        let mut common = ManagementAuth::new(anchor);
        for bytes in records {
            common.accept(&bytes).unwrap();
        }
        let mut results = Vec::new();
        for order in [[0, 1], [1, 0]] {
            let mut merged = common.clone();
            let before = BYTES.load(Ordering::Relaxed);
            let start = Instant::now();
            for index in order {
                merged.accept(&concurrent[index]).unwrap();
            }
            measurement(&format!("offline_merge_{order:?}"), count, start, before);
            assert!(merged.filtered_operation(remove_id));
            let mut nodes = merged.nodes();
            nodes.sort_by_key(|(id, _)| *id.as_bytes());
            let mut removed = merged.removed_nodes();
            removed.sort_by_key(|id| *id.as_bytes());
            let mut tips = merged.tips();
            tips.sort();
            results.push((nodes, removed, tips));
        }
        assert_eq!(results[0], results[1]);
    }
}
