//! Settle complete originals independently. Only an unavailable signed
//! predecessor keeps a record pending; a determined rejection cannot roll back
//! another original's valid authorization change.
use std::collections::HashSet;

use p2panda_auth::group::GroupCrdtError;
use p2panda_core::Hash;

use crate::management_auth::{AuthError, ManagementAuth, NetworkAnchor, decode_complete};
use crate::service_protocol::ManagementRecords;

pub(crate) struct SettledHistory {
    pub(crate) auth: ManagementAuth,
    pub(crate) applied: ManagementRecords,
    pub(crate) pending: ManagementRecords,
}

pub(crate) fn settle(
    current: &ManagementAuth,
    anchor: NetworkAnchor,
    mut pending: ManagementRecords,
    incoming: ManagementRecords,
) -> Result<SettledHistory, AuthError> {
    let mut auth = current.clone();
    let mut known: HashSet<_> = pending.iter().map(|record| Hash::digest(&record.0)).collect();
    for record in incoming {
        let id = decode_complete(&record.0, record.1.as_deref(), anchor)?.hash();
        if !auth.contains_operation(id) && known.insert(id) {
            pending.push(record);
        }
    }
    let mut applied = Vec::new();
    loop {
        let mut progress = false;
        let mut waiting = Vec::new();
        for record in pending {
            let header = decode_complete(&record.0, record.1.as_deref(), anchor)?;
            if auth.contains_operation(header.hash()) {
                continue;
            }
            // Match the native readiness index: receipt alone never satisfies
            // a causal dependency or a signed author-log backlink.
            if header.extensions.group.dependencies.iter().chain(header.backlink.iter())
                .any(|id| !auth.contains_operation(*id))
            {
                waiting.push(record);
                continue;
            }
            match auth.accept_decoded_record(&record.0, header) {
                Ok(_) => {
                    applied.push(record);
                    progress = true;
                }
                Err(AuthError::Group(GroupCrdtError::Inner(error))) => {
                    return Err(AuthError::Group(GroupCrdtError::Inner(error)));
                }
                Err(AuthError::Group(_) | AuthError::PolicyRejected(_)
                    | AuthError::InvalidLog | AuthError::InvalidCausality) => {
                    // No consumer needs rejected originals. Retiring them in
                    // this same commit leaves the pending budget for records
                    // which can still become applicable.
                }
                Err(error) => return Err(error),
            }
        }
        pending = waiting;
        if !progress {
            break;
        }
    }
    Ok(SettledHistory { auth, applied, pending })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management_auth::ManagementExtension;
    use p2panda_auth::{Access, GroupsExtensionArgs, group::{GroupAction, GroupMember}};
    use p2panda_core::{Header, SigningKey};

    fn signed(root: &SigningKey, author: &SigningKey, dependencies: Vec<Hash>,
        action: GroupAction<p2panda_core::VerifyingKey>, log: u8) -> Vec<u8>
    {
        Header::<ManagementExtension>::builder().build(author, ManagementExtension {
            version: 1, log_id: [log; 16],
            group: GroupsExtensionArgs { group_id: root.verifying_key(), dependencies, action },
        }).encode()
    }

    #[test]
    fn rejected_waiters_do_not_roll_back_their_valid_predecessor_or_survive_reopen() {
        let root = SigningKey::from_bytes(&[1; 32]);
        let admin = SigningKey::from_bytes(&[2; 32]);
        let stranger = SigningKey::from_bytes(&[3; 32]);
        let member = SigningKey::from_bytes(&[4; 32]).verifying_key();
        let candidate = SigningKey::from_bytes(&[5; 32]).verifying_key();
        let create = signed(&root, &root, Vec::new(), GroupAction::Create {
            initial_members: vec![
                (GroupMember::Individual(root.verifying_key()), Access::manage()),
                (GroupMember::Individual(admin.verifying_key()), Access::manage()),
            ],
        }, 1);
        let anchor = NetworkAnchor { root: root.verifying_key(), genesis: Hash::digest(&create) };
        let auth = ManagementAuth::replay(anchor, &[create.clone()]).unwrap();
        let predecessor = signed(&root, &admin, vec![anchor.genesis], GroupAction::Add {
            member: GroupMember::Individual(member), access: Access::read(),
        }, 2);
        let predecessor_id = Hash::digest(&predecessor);
        let policy = signed(&root, &admin, vec![predecessor_id], GroupAction::Add {
            member: GroupMember::Individual(candidate), access: Access::manage(),
        }, 3);
        let group = signed(&root, &stranger, vec![predecessor_id], GroupAction::Add {
            member: GroupMember::Individual(candidate), access: Access::read(),
        }, 4);
        let staged = settle(&auth, anchor, Vec::new(), vec![(policy.clone(), None), (group.clone(), None)]).unwrap();
        assert_eq!(staged.pending.len(), 2);
        assert!(staged.applied.is_empty());
        let committed = settle(&staged.auth, anchor, staged.pending, vec![(predecessor.clone(), None)]).unwrap();
        assert_eq!(committed.applied, vec![(predecessor.clone(), None)]);
        assert!(committed.pending.is_empty());
        assert!(committed.auth.nodes().contains(&(member, Access::read())));
        assert!(!committed.auth.nodes().iter().any(|(id, _)| *id == candidate));
        let originals = vec![(create, None), (predecessor, None)];
        let reopened = ManagementAuth::replay_records(anchor, &originals).unwrap();
        let later = signed(&root, &root, reopened.tips(), GroupAction::Promote {
            member: GroupMember::Individual(member), access: Access::manage(),
        }, 5);
        let after_retry = settle(&reopened, anchor, Vec::new(), vec![(policy, None), (group, None), (later.clone(), None)]).unwrap();
        assert!(after_retry.pending.is_empty());
        assert_eq!(after_retry.applied, vec![(later, None)]);
        assert!(after_retry.auth.nodes().contains(&(member, Access::manage())));
    }

    #[test]
    fn a_log_backlink_waits_for_application_then_an_invalid_sequence_retires() {
        let root = SigningKey::from_bytes(&[11; 32]);
        let member = SigningKey::from_bytes(&[12; 32]).verifying_key();
        let admin = SigningKey::from_bytes(&[13; 32]).verifying_key();
        let create = signed(&root, &root, Vec::new(), GroupAction::Create {
            initial_members: vec![
                (GroupMember::Individual(root.verifying_key()), Access::manage()),
                (GroupMember::Individual(admin), Access::manage()),
            ],
        }, 1);
        let anchor = NetworkAnchor { root: root.verifying_key(), genesis: Hash::digest(&create) };
        let auth = ManagementAuth::replay(anchor, &[create]).unwrap();
        let predecessor = signed(&root, &root, vec![anchor.genesis], GroupAction::Add {
            member: GroupMember::Individual(member), access: Access::read(),
        }, 2);
        let invalid = Header::<ManagementExtension>::builder().seq_num(1).backlink(Some(Hash::digest(&predecessor)))
            .build(&root, ManagementExtension { version: 1, log_id: [3; 16], group: GroupsExtensionArgs {
                group_id: anchor.root, dependencies: vec![anchor.genesis],
                action: GroupAction::Promote { member: GroupMember::Individual(member), access: Access::manage() },
            }}).encode();
        let held = settle(&auth, anchor, Vec::new(), vec![(invalid, None)]).unwrap();
        assert_eq!(held.pending.len(), 1);
        let ready = settle(&held.auth, anchor, held.pending, vec![(predecessor.clone(), None)]).unwrap();
        assert!(ready.pending.is_empty());
        assert_eq!(ready.applied, vec![(predecessor, None)]);
        assert!(ready.auth.nodes().contains(&(member, Access::read())));
    }
}
