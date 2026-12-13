//! Settle complete originals independently. Only an unavailable signed
//! predecessor keeps a record pending; a determined rejection cannot roll back
//! another original's valid authorization change.
use std::collections::{BTreeSet, HashMap, HashSet};

use p2panda_core::Hash;

use crate::management_auth::{
    AuthError, ManagementAuth, NetworkAnchor, RecordDecision, decode_complete,
};
use crate::service_protocol::ManagementRecords;

pub struct SettledHistory {
    pub auth: ManagementAuth,
    pub applied: ManagementRecords,
    pub pending: ManagementRecords,
}

pub fn settle(
    current: &ManagementAuth,
    anchor: NetworkAnchor,
    pending: ManagementRecords,
    incoming: ManagementRecords,
) -> Result<SettledHistory, AuthError> {
    if current.anchor() != anchor {
        return Err(AuthError::InvalidEnvelope);
    }
    let mut auth = current.clone();
    let mut seen = HashSet::new();
    let mut waiting = Vec::new();
    let mut dependents = HashMap::<Hash, Vec<usize>>::new();
    // Preserve the original left-to-right replay order. A waiter earlier
    // than its last predecessor becomes ready on the next pass.
    let mut ready = BTreeSet::new();
    for record in pending.into_iter().chain(incoming) {
        // A duplicate header does not authenticate its supplied body.
        let header = decode_complete(&record.0, record.1.as_deref(), anchor)?;
        let id = header.hash();
        if auth.contains_operation(id) || !seen.insert(id) {
            continue;
        }
        let index = waiting.len();
        let mut missing = 0usize;
        for parent in header
            .extensions
            .group
            .dependencies
            .iter()
            .chain(header.backlink.iter())
        {
            if !auth.contains_operation(*parent) {
                dependents.entry(*parent).or_default().push(index);
                missing += 1;
            }
        }
        if missing == 0 {
            ready.insert((0usize, index));
        }
        waiting.push((Some((record, header)), missing, false));
    }

    let mut applied = Vec::new();
    while let Some((pass, index)) = ready.pop_first() {
        let (item, _, rejected_parent) = &mut waiting[index];
        let Some((record, header)) = item.take() else {
            continue;
        };
        let id = header.hash();
        let rejected = if *rejected_parent {
            true
        } else {
            match auth.evaluate_decoded(&record.0, header)? {
                RecordDecision::Prepared(prepared) => {
                    auth.apply_prepared(prepared);
                    applied.push(record);
                    false
                }
                RecordDecision::Rejected(_) => true,
                RecordDecision::Pending => return Err(AuthError::MissingHistory),
            }
        };
        // One rejected dependency is definitive, even with other gaps.
        for child in dependents.remove(&id).unwrap_or_default() {
            let (item, missing, rejected_parent) = &mut waiting[child];
            if item.is_some() && !*rejected_parent {
                *missing -= 1;
                *rejected_parent = rejected;
                if rejected || *missing == 0 {
                    ready.insert((pass + usize::from(child < index), child));
                }
            }
        }
    }
    let pending = waiting
        .into_iter()
        .filter_map(|(item, _, _)| item.map(|(record, _)| record))
        .collect();
    Ok(SettledHistory {
        auth,
        applied,
        pending,
    })
}

/// Re-evaluate only local waiters against a newly verified bundle. Never
/// attribute their originals to the peer or its service-policy delta.
pub fn settle_after_bundle(
    verified: &ManagementAuth,
    pending: ManagementRecords,
) -> Result<SettledHistory, AuthError> {
    settle(verified, verified.anchor(), pending, Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management_auth::ManagementExtension;
    use p2panda_auth::{
        Access, GroupsExtensionArgs,
        group::{GroupAction, GroupMember},
    };
    use p2panda_core::{Header, SigningKey, VerifyingKey};

    fn signed(
        root: &SigningKey,
        author: &SigningKey,
        dependencies: Vec<Hash>,
        action: GroupAction<VerifyingKey>,
        log: u8,
    ) -> Vec<u8> {
        Header::<ManagementExtension>::builder()
            .build(
                author,
                ManagementExtension {
                    version: 1,
                    log_id: [log; 16],
                    group: GroupsExtensionArgs {
                        group_id: root.verifying_key(),
                        dependencies,
                        action,
                    },
                },
            )
            .encode()
    }

    fn genesis(root: &SigningKey, admin: VerifyingKey) -> (NetworkAnchor, Vec<u8>) {
        let create = signed(
            root,
            root,
            Vec::new(),
            GroupAction::Create {
                initial_members: vec![
                    (
                        GroupMember::Individual(root.verifying_key()),
                        Access::manage(),
                    ),
                    (GroupMember::Individual(admin), Access::manage()),
                ],
            },
            1,
        );
        let anchor = NetworkAnchor {
            root: root.verifying_key(),
            genesis: Hash::digest(&create),
        };
        (anchor, create)
    }

    #[test]
    fn rejected_waiters_do_not_roll_back_their_valid_predecessor_or_survive_reopen() {
        let root = SigningKey::from_bytes(&[1; 32]);
        let admin = SigningKey::from_bytes(&[2; 32]);
        let stranger = SigningKey::from_bytes(&[3; 32]);
        let member = SigningKey::from_bytes(&[4; 32]).verifying_key();
        let candidate = SigningKey::from_bytes(&[5; 32]).verifying_key();
        let (anchor, create) = genesis(&root, admin.verifying_key());
        let auth = ManagementAuth::replay(anchor, std::slice::from_ref(&create)).unwrap();
        let predecessor = signed(
            &root,
            &admin,
            vec![anchor.genesis],
            GroupAction::Add {
                member: GroupMember::Individual(member),
                access: Access::read(),
            },
            2,
        );
        let predecessor_id = Hash::digest(&predecessor);
        let policy = signed(
            &root,
            &admin,
            vec![predecessor_id],
            GroupAction::Add {
                member: GroupMember::Individual(candidate),
                access: Access::manage(),
            },
            3,
        );
        let group = signed(
            &root,
            &stranger,
            vec![predecessor_id],
            GroupAction::Add {
                member: GroupMember::Individual(candidate),
                access: Access::read(),
            },
            4,
        );
        let staged = settle(
            &auth,
            anchor,
            Vec::new(),
            vec![(policy.clone(), None), (group.clone(), None)],
        )
        .unwrap();
        assert_eq!(staged.pending.len(), 2);
        assert!(staged.applied.is_empty());
        let committed = settle(
            &staged.auth,
            anchor,
            staged.pending,
            vec![(predecessor.clone(), None)],
        )
        .unwrap();
        assert_eq!(committed.applied, vec![(predecessor.clone(), None)]);
        assert!(committed.pending.is_empty());
        assert!(committed.auth.nodes().contains(&(member, Access::read())));
        assert!(
            !committed
                .auth
                .nodes()
                .iter()
                .any(|(id, _)| *id == candidate)
        );
        let originals = vec![(create, None), (predecessor, None)];
        let reopened = ManagementAuth::replay_records(anchor, &originals).unwrap();
        let later = signed(
            &root,
            &root,
            reopened.tips(),
            GroupAction::Promote {
                member: GroupMember::Individual(member),
                access: Access::manage(),
            },
            5,
        );
        let after_retry = settle(
            &reopened,
            anchor,
            Vec::new(),
            vec![(policy, None), (group, None), (later.clone(), None)],
        )
        .unwrap();
        assert!(after_retry.pending.is_empty());
        assert_eq!(after_retry.applied, vec![(later, None)]);
        assert!(after_retry.auth.is_daily_administrator(member));
    }

    #[test]
    fn rejected_parent_retires_deep_waiters_but_not_unrelated_gaps() {
        let root = SigningKey::generate();
        let admin = SigningKey::generate();
        let (anchor, create) = genesis(&root, admin.verifying_key());
        let auth = ManagementAuth::replay(anchor, &[create]).unwrap();
        let add = |deps, log, access| {
            signed(
                &root,
                &admin,
                deps,
                GroupAction::Add {
                    member: GroupMember::Individual(SigningKey::generate().verifying_key()),
                    access,
                },
                log,
            )
        };
        let invalid = add(vec![anchor.genesis], 2, Access::manage());
        let unknown = Hash::digest(b"later");
        let child = add(vec![Hash::digest(&invalid), unknown], 3, Access::read());
        let leaf = add(vec![Hash::digest(&child)], 4, Access::read());
        let sibling = add(vec![unknown], 5, Access::read());
        let held = settle(
            &auth,
            anchor,
            vec![],
            vec![(leaf, None), (sibling.clone(), None), (child, None)],
        )
        .unwrap();
        assert_eq!(held.pending.len(), 3);
        let result = settle(&auth, anchor, held.pending, vec![(invalid, None)]).unwrap();
        assert_eq!(result.pending, vec![(sibling, None)]);
        assert!(result.applied.is_empty());
    }

    #[test]
    fn duplicate_waiters_apply_once_and_late_demotion_corrects_the_effective_view() {
        let root = SigningKey::generate();
        let admin = SigningKey::generate();
        let member = SigningKey::generate().verifying_key();
        let (anchor, create) = genesis(&root, admin.verifying_key());
        let auth = ManagementAuth::replay(anchor, &[create]).unwrap();
        let add = signed(
            &root,
            &admin,
            vec![anchor.genesis],
            GroupAction::Add {
                member: GroupMember::Individual(member),
                access: Access::read(),
            },
            2,
        );
        let parent = Hash::digest(&add);
        let remove = signed(
            &root,
            &admin,
            vec![parent],
            GroupAction::Remove {
                member: GroupMember::Individual(member),
            },
            3,
        );
        let remove_id = Hash::digest(&remove);
        let demote = signed(
            &root,
            &root,
            vec![parent],
            GroupAction::Demote {
                member: GroupMember::Individual(admin.verifying_key()),
                access: Access::read(),
            },
            4,
        );
        let held = settle(&auth, anchor, vec![], vec![(remove.clone(), None); 2]).unwrap();
        assert_eq!(held.pending, vec![(remove.clone(), None)]);
        assert!(held.applied.is_empty());
        let mut bundle = auth.clone();
        bundle.accept(&add).unwrap();
        let advanced = settle_after_bundle(&bundle, held.pending.clone()).unwrap();
        assert_eq!(advanced.applied, vec![(remove.clone(), None)]);
        assert!(advanced.pending.is_empty());
        let removed = settle(
            &held.auth,
            anchor,
            held.pending,
            vec![(remove.clone(), None), (add.clone(), None)],
        )
        .unwrap();
        assert_eq!(removed.applied, vec![(add, None), (remove.clone(), None)]);
        assert!(removed.pending.is_empty());
        assert!(removed.auth.known_removed(member));
        let corrected = settle(
            &removed.auth,
            anchor,
            vec![],
            vec![(remove, None), (demote.clone(), None)],
        )
        .unwrap();
        assert_eq!(corrected.applied, vec![(demote, None)]);
        assert!(corrected.pending.is_empty());
        assert!(corrected.auth.contains_operation(remove_id));
        assert!(corrected.auth.filtered_operation(remove_id));
        assert!(corrected.auth.nodes().contains(&(member, Access::read())));
        assert!(!corrected.auth.is_daily_administrator(admin.verifying_key()));
        assert!(removed.auth.known_removed(member));
    }

    #[test]
    fn a_log_backlink_waits_for_application_then_an_invalid_sequence_retires() {
        let root = SigningKey::from_bytes(&[11; 32]);
        let member = SigningKey::from_bytes(&[12; 32]).verifying_key();
        let admin = SigningKey::from_bytes(&[13; 32]).verifying_key();
        let (anchor, create) = genesis(&root, admin);
        let auth = ManagementAuth::replay(anchor, &[create]).unwrap();
        let predecessor = signed(
            &root,
            &root,
            vec![anchor.genesis],
            GroupAction::Add {
                member: GroupMember::Individual(member),
                access: Access::read(),
            },
            2,
        );
        let invalid = Header::<ManagementExtension>::builder()
            .seq_num(1)
            .backlink(Some(Hash::digest(&predecessor)))
            .build(
                &root,
                ManagementExtension {
                    version: 1,
                    log_id: [3; 16],
                    group: GroupsExtensionArgs {
                        group_id: anchor.root,
                        dependencies: vec![anchor.genesis],
                        action: GroupAction::Promote {
                            member: GroupMember::Individual(member),
                            access: Access::manage(),
                        },
                    },
                },
            )
            .encode();
        let held = settle(&auth, anchor, Vec::new(), vec![(invalid, None)]).unwrap();
        assert_eq!(held.pending.len(), 1);
        let ready = settle(
            &held.auth,
            anchor,
            held.pending,
            vec![(predecessor.clone(), None)],
        )
        .unwrap();
        assert!(ready.pending.is_empty());
        assert_eq!(ready.applied, vec![(predecessor, None)]);
        assert!(ready.auth.nodes().contains(&(member, Access::read())));
    }
}
