use crate::management_auth::{
    AuthError, GenesisConfirmation, ManagementAuth, ManagementExtension, NetworkAnchor,
};
use p2panda_auth::group::resolver::StrongRemove;
use p2panda_auth::group::{
    CheckedGroupCrdtError, GroupAction, GroupCrdt, GroupCrdtError, GroupMember,
};
use p2panda_auth::{Access, GroupsExtensionArgs, GroupsOperation};
use p2panda_core::{Hash, Header, SigningKey, VerifyingKey};

#[test]
fn genesis_confirmation_checks_canonical_network_and_exact_operation() {
    let author = SigningKey::generate();
    let network = NetworkAnchor {
        root: author.verifying_key(),
        genesis: Hash::digest(b"original Create"),
    };
    let other_create = NetworkAnchor {
        genesis: Hash::digest(b"different Create"),
        ..network
    };
    let original = Hash::digest(b"appoint the first administrator");
    let different = Hash::digest(b"appoint the second administrator");
    let wrong = SigningKey::generate();
    assert!(GenesisConfirmation::new(network, original, wrong).is_none());
    let confirmation = GenesisConfirmation::new(network, original, author).unwrap();
    assert!(confirmation.matches(network, original));
    assert!(!confirmation.matches(other_create, original));
    assert!(confirmation.consume(network, different).is_none());
}

fn individual(key: &SigningKey) -> GroupMember<VerifyingKey> {
    GroupMember::Individual(key.verifying_key())
}

fn signed(
    author: &SigningKey,
    root: VerifyingKey,
    action: GroupAction<VerifyingKey>,
    dependencies: Vec<Hash>,
    log_id: u8,
) -> Vec<u8> {
    Header::<ManagementExtension>::builder()
        .build(
            author,
            ManagementExtension {
                version: 1,
                log_id: [log_id; 16],
                group: GroupsExtensionArgs {
                    group_id: root,
                    action,
                    dependencies,
                },
            },
        )
        .encode()
}

fn genesis(root: &SigningKey, admin: &SigningKey) -> (NetworkAnchor, Vec<u8>) {
    let bytes = signed(
        root,
        root.verifying_key(),
        GroupAction::Create {
            initial_members: vec![
                (individual(root), Access::manage()),
                (individual(admin), Access::manage()),
            ],
        },
        vec![],
        1,
    );
    (
        NetworkAnchor {
            root: root.verifying_key(),
            genesis: Hash::digest(&bytes),
        },
        bytes,
    )
}

#[test]
fn signed_daily_approval_succeeds_but_admin_appointment_is_rejected() {
    let root = SigningKey::generate();
    let admin = SigningKey::generate();
    let ordinary = SigningKey::generate();
    let candidate_admin = SigningKey::generate();
    let (anchor, create) = genesis(&root, &admin);
    let mut auth = ManagementAuth::new(anchor);
    let create_id = auth.accept(&create).unwrap();

    let ordinary_add = signed(
        &admin,
        anchor.root,
        GroupAction::Add {
            member: individual(&ordinary),
            access: Access::read(),
        },
        vec![create_id],
        2,
    );
    let ordinary_id = auth.accept(&ordinary_add).unwrap();
    assert!(
        auth.nodes()
            .iter()
            .any(|(id, access)| { *id == ordinary.verifying_key() && *access == Access::read() })
    );
    assert!(!auth.nodes().iter().any(|(id, _)| *id == anchor.root));

    let appoint = signed(
        &admin,
        anchor.root,
        GroupAction::Add {
            member: individual(&candidate_admin),
            access: Access::manage(),
        },
        vec![ordinary_id],
        3,
    );
    assert!(matches!(
        auth.accept(&appoint),
        Err(AuthError::PolicyRejected(_))
    ));
    assert!(
        !auth
            .nodes()
            .iter()
            .any(|(id, _)| *id == candidate_admin.verifying_key())
    );
    assert_eq!(auth.headers().len(), 2);
}

#[test]
fn concurrent_root_demote_filters_daily_remove_in_both_arrival_orders() {
    let root = SigningKey::generate();
    let admin = SigningKey::generate();
    let target = SigningKey::generate();
    let (anchor, create) = genesis(&root, &admin);
    let create_id = Hash::digest(&create);
    let approve = signed(
        &admin,
        anchor.root,
        GroupAction::Add {
            member: individual(&target),
            access: Access::read(),
        },
        vec![create_id],
        2,
    );
    let approve_id = Hash::digest(&approve);
    let demote = signed(
        &root,
        anchor.root,
        GroupAction::Demote {
            member: individual(&admin),
            access: Access::read(),
        },
        vec![approve_id],
        3,
    );
    let demote_id = Hash::digest(&demote);
    let remove = signed(
        &admin,
        anchor.root,
        GroupAction::Remove {
            member: individual(&target),
        },
        vec![approve_id],
        4,
    );
    let remove_id = Hash::digest(&remove);

    for concurrent in [[&remove, &demote], [&demote, &remove]] {
        let mut auth = ManagementAuth::new(anchor);
        auth.accept(&create).unwrap();
        auth.accept(&approve).unwrap();
        let before = auth.revision();
        assert_eq!(
            auth.target_access(target.verifying_key()),
            Some(Access::read())
        );
        auth.accept(concurrent[0]).unwrap();
        assert_ne!(before, auth.revision());
        assert_eq!(
            auth.known_removed(target.verifying_key()),
            concurrent[0] == &remove
        );
        auth.accept(concurrent[1]).unwrap();
        assert!(!auth.known_removed(target.verifying_key()));
        assert!(!auth.removed_nodes().contains(&target.verifying_key()));
        assert!(auth.contains_operation(remove_id));
        assert!(auth.filtered_operation(remove_id));
        assert!(
            auth.nodes()
                .iter()
                .any(|(id, access)| { *id == target.verifying_key() && *access == Access::read() })
        );
        assert!(
            auth.nodes()
                .iter()
                .any(|(id, access)| { *id == admin.verifying_key() && *access == Access::read() })
        );

        let replayed = ManagementAuth::replay(anchor, auth.headers()).unwrap();
        assert!(replayed.filtered_operation(remove_id));
        assert_eq!(replayed.nodes().len(), 2);

        let reappoint = signed(
            &root,
            anchor.root,
            GroupAction::Promote {
                member: individual(&admin),
                access: Access::manage(),
            },
            vec![demote_id, remove_id],
            5,
        );
        let reappoint_id = auth.accept(&reappoint).unwrap();
        let new_remove = signed(
            &admin,
            anchor.root,
            GroupAction::Remove {
                member: individual(&target),
            },
            vec![reappoint_id],
            6,
        );
        auth.accept(&new_remove).unwrap();
        assert!(
            !auth
                .nodes()
                .iter()
                .any(|(id, _)| *id == target.verifying_key())
        );
    }
}

#[test]
fn daily_manager_cannot_change_admins_or_exit_without_root_authority() {
    let root = SigningKey::generate();
    let admin = SigningKey::generate();
    let ordinary = SigningKey::generate();
    let (anchor, create) = genesis(&root, &admin);
    let mut auth = ManagementAuth::new(anchor);
    let create_id = auth.accept(&create).unwrap();
    let add = signed(
        &admin,
        anchor.root,
        GroupAction::Add {
            member: individual(&ordinary),
            access: Access::read(),
        },
        vec![create_id],
        2,
    );
    let add_id = auth.accept(&add).unwrap();

    for (tag, action) in [
        (
            3,
            GroupAction::Promote {
                member: individual(&ordinary),
                access: Access::manage(),
            },
        ),
        (
            4,
            GroupAction::Demote {
                member: individual(&admin),
                access: Access::read(),
            },
        ),
        (
            5,
            GroupAction::Remove {
                member: individual(&admin),
            },
        ),
        (
            6,
            GroupAction::Remove {
                member: individual(&root),
            },
        ),
    ] {
        let bytes = signed(&admin, anchor.root, action, vec![add_id], tag);
        assert!(matches!(
            auth.accept(&bytes),
            Err(AuthError::PolicyRejected(_))
        ));
    }
    assert_eq!(auth.headers().len(), 2);

    let remove_ordinary = signed(
        &admin,
        anchor.root,
        GroupAction::Remove {
            member: individual(&ordinary),
        },
        vec![add_id],
        7,
    );
    auth.accept(&remove_ordinary).unwrap();
    assert!(
        !auth
            .nodes()
            .iter()
            .any(|(id, _)| *id == ordinary.verifying_key())
    );
}

#[test]
fn alternate_create_wrong_root_and_tampered_signature_never_enter_graph() {
    let root = SigningKey::generate();
    let admin = SigningKey::generate();
    let other = SigningKey::generate();
    let (anchor, create) = genesis(&root, &admin);
    let mut auth = ManagementAuth::new(anchor);
    let create_id = auth.accept(&create).unwrap();

    let alternate = signed(
        &root,
        anchor.root,
        GroupAction::Create {
            initial_members: vec![
                (individual(&root), Access::manage()),
                (individual(&other), Access::manage()),
            ],
        },
        vec![],
        8,
    );
    assert!(matches!(
        auth.accept(&alternate),
        Err(AuthError::PolicyRejected(_))
    ));

    let wrong_root = signed(
        &other,
        anchor.root,
        GroupAction::Add {
            member: individual(&other),
            access: Access::manage(),
        },
        vec![create_id],
        9,
    );
    assert!(auth.accept(&wrong_root).is_err());

    let mut tampered = signed(
        &admin,
        anchor.root,
        GroupAction::Add {
            member: individual(&other),
            access: Access::read(),
        },
        vec![create_id],
        10,
    );
    let last = tampered.len() - 1;
    tampered[last] ^= 1;
    assert!(matches!(auth.accept(&tampered), Err(AuthError::Header(_))));
    assert_eq!(auth.headers().len(), 1);
    assert_eq!(auth.nodes().len(), 1);
}

#[test]
fn restored_root_uses_new_author_log_without_old_device_tail() {
    let root = SigningKey::generate();
    let restored_root = SigningKey::from_bytes(root.as_bytes());
    let admin = SigningKey::generate();
    let member = SigningKey::generate();
    let (anchor, create) = genesis(&root, &admin);
    let mut auth = ManagementAuth::new(anchor);
    let create_id = auth.accept(&create).unwrap();

    let first_root_action = signed(
        &root,
        anchor.root,
        GroupAction::Add {
            member: individual(&member),
            access: Access::read(),
        },
        vec![create_id],
        11,
    );
    let first_id = auth.accept(&first_root_action).unwrap();
    let restored_action = signed(
        &restored_root,
        anchor.root,
        GroupAction::Promote {
            member: individual(&member),
            access: Access::manage(),
        },
        vec![first_id],
        12,
    );
    auth.accept(&restored_action).unwrap();
    assert!(
        auth.nodes()
            .iter()
            .any(|(id, access)| { *id == member.verifying_key() && *access == Access::manage() })
    );

    let colliding_log = signed(
        &restored_root,
        anchor.root,
        GroupAction::Demote {
            member: individual(&member),
            access: Access::read(),
        },
        vec![Hash::digest(&restored_action)],
        11,
    );
    assert!(matches!(
        auth.accept(&colliding_log),
        Err(AuthError::InvalidLog)
    ));
    assert_eq!(
        ManagementAuth::replay(anchor, auth.headers())
            .unwrap()
            .nodes()
            .len(),
        2
    );
}

#[test]
fn same_author_log_requires_contiguous_sequence_and_backlink() {
    let root = SigningKey::generate();
    let admin = SigningKey::generate();
    let member = SigningKey::generate();
    let (anchor, create) = genesis(&root, &admin);
    let mut auth = ManagementAuth::new(anchor);
    let create_id = auth.accept(&create).unwrap();

    let extension = |action, dependencies| ManagementExtension {
        version: 1,
        log_id: [1; 16],
        group: GroupsExtensionArgs {
            group_id: anchor.root,
            action,
            dependencies,
        },
    };
    let add = Header::<ManagementExtension>::builder()
        .chain(1, create_id)
        .build(
            &root,
            extension(
                GroupAction::Add {
                    member: individual(&member),
                    access: Access::read(),
                },
                vec![create_id],
            ),
        )
        .encode();
    let add_id = auth.accept(&add).unwrap();

    let wrong_backlink = Header::<ManagementExtension>::builder()
        .chain(2, create_id)
        .build(
            &root,
            extension(
                GroupAction::Promote {
                    member: individual(&member),
                    access: Access::manage(),
                },
                vec![add_id],
            ),
        )
        .encode();
    assert!(matches!(
        auth.accept(&wrong_backlink),
        Err(AuthError::InvalidLog)
    ));

    let promote = Header::<ManagementExtension>::builder()
        .chain(2, add_id)
        .build(
            &root,
            extension(
                GroupAction::Promote {
                    member: individual(&member),
                    access: Access::manage(),
                },
                vec![add_id],
            ),
        )
        .encode();
    auth.accept(&promote).unwrap();
    assert!(
        auth.nodes()
            .iter()
            .any(|(id, access)| { *id == member.verifying_key() && *access == Access::manage() })
    );
}

#[test]
fn same_log_backlink_must_also_be_a_causal_predecessor() {
    let root = SigningKey::generate();
    let admin = SigningKey::generate();
    let bridge_member = SigningKey::generate();
    let (anchor, create) = genesis(&root, &admin);
    let mut auth = ManagementAuth::new(anchor);
    let create_id = auth.accept(&create).unwrap();

    let extension = |dependencies| ManagementExtension {
        version: 1,
        log_id: [1; 16],
        group: GroupsExtensionArgs {
            group_id: anchor.root,
            action: GroupAction::Promote {
                member: individual(&admin),
                access: Access::manage(),
            },
            dependencies,
        },
    };
    let demote = Header::<ManagementExtension>::builder()
        .chain(1, create_id)
        .build(
            &root,
            ManagementExtension {
                version: 1,
                log_id: [1; 16],
                group: GroupsExtensionArgs {
                    group_id: anchor.root,
                    action: GroupAction::Demote {
                        member: individual(&admin),
                        access: Access::read(),
                    },
                    dependencies: vec![create_id],
                },
            },
        )
        .encode();
    let demote_id = auth.accept(&demote).unwrap();

    let stale_promotion = Header::<ManagementExtension>::builder()
        .chain(2, demote_id)
        .build(&root, extension(vec![create_id]))
        .encode();
    assert!(matches!(
        auth.accept(&stale_promotion),
        Err(AuthError::InvalidCausality)
    ));
    assert!(
        auth.nodes()
            .iter()
            .any(|(id, access)| { *id == admin.verifying_key() && *access == Access::read() })
    );

    let bridge = signed(
        &root,
        anchor.root,
        GroupAction::Add {
            member: individual(&bridge_member),
            access: Access::read(),
        },
        vec![demote_id],
        14,
    );
    let bridge_id = auth.accept(&bridge).unwrap();
    let valid_promotion = Header::<ManagementExtension>::builder()
        .chain(2, demote_id)
        .build(&root, extension(vec![bridge_id]))
        .encode();
    auth.accept(&valid_promotion).unwrap();
    assert!(
        auth.nodes()
            .iter()
            .any(|(id, access)| { *id == admin.verifying_key() && *access == Access::manage() })
    );
}

type Resolver = StrongRemove<VerifyingKey, Hash, GroupsOperation, ()>;
type Crdt = GroupCrdt<VerifyingKey, Hash, GroupsOperation, (), Resolver>;

mod unchanged_original_consumer {
    use p2panda_auth::group::resolver::StrongRemove;
    use p2panda_auth::group::{
        GroupAction, GroupCrdt, GroupCrdtError, GroupCrdtState, GroupMember,
    };
    use p2panda_auth::{Access, GroupsOperation};
    use p2panda_core::{Hash, SigningKey, VerifyingKey};

    type Resolver = StrongRemove<VerifyingKey, Hash, GroupsOperation, ()>;
    type Crdt = GroupCrdt<VerifyingKey, Hash, GroupsOperation, (), Resolver>;
    type State = GroupCrdtState<VerifyingKey, Hash, GroupsOperation, ()>;
    type Error = GroupCrdtError<VerifyingKey, Hash, GroupsOperation, (), Resolver>;

    fn classify(error: Error) -> &'static str {
        match error {
            Error::Inner(_) => "inner",
            Error::DuplicateOperation(_, _) => "duplicate",
            Error::GroupCycle(_, _, _) => "cycle",
            Error::StateChangeError(_, _) => "state-change",
            Error::ManagerGroupsNotAllowed(_) => "manager-group",
            Error::Resolver(_) => "resolver",
        }
    }

    fn main() {
        let old_process: fn(State, &GroupsOperation) -> Result<State, Error> = Crdt::process;
        let root = SigningKey::from_bytes(&[1; 32]).verifying_key();
        let operation = GroupsOperation {
            id: Hash::digest(b"unchanged ordinary auth consumer"),
            author: root,
            dependencies: vec![],
            group_id: root,
            action: GroupAction::Create {
                initial_members: vec![(GroupMember::Individual(root), Access::manage())],
            },
        };
        let state = old_process(Crdt::init(), &operation).expect("original process succeeds");
        assert_eq!(state.inner.operations.len(), 1);
        let duplicate = old_process(state, &operation).expect_err("duplicate fails");
        assert_eq!(classify(duplicate), "duplicate");
        println!("unchanged original process and exhaustive error match passed");
    }

    #[test]
    fn old_process_and_exhaustive_match() {
        main();
    }
}

#[test]
fn checked_rejection_and_original_group_error_stay_distinct() {
    let root = SigningKey::generate().verifying_key();
    let create = GroupsOperation {
        id: Hash::digest(b"create"),
        author: root,
        dependencies: vec![],
        group_id: root,
        action: GroupAction::Create {
            initial_members: vec![(GroupMember::Individual(root), Access::manage())],
        },
    };
    let empty = Crdt::init();
    let rejected = Crdt::process_checked(empty.clone(), &create, |previous, _| {
        assert!(previous.is_none());
        false
    });
    assert!(matches!(rejected, Err(CheckedGroupCrdtError::PolicyRejected(id)) if id == create.id));
    assert!(empty.inner.operations.is_empty() && empty.inner.graph.node_count() == 0);

    let accepted = Crdt::process_checked(empty, &create, |_, _| true).unwrap();
    let duplicate = Crdt::process_checked(accepted, &create, |_, _| {
        panic!("duplicate must fail the original validation before policy")
    });
    assert!(matches!(
        duplicate,
        Err(CheckedGroupCrdtError::Group(GroupCrdtError::DuplicateOperation(id, group)))
            if id == create.id && group == root
    ));
}

#[test]
fn checked_policy_observes_causal_predecessor_before_insertion() {
    let root = SigningKey::generate().verifying_key();
    let admin = SigningKey::generate().verifying_key();
    let candidate = SigningKey::generate().verifying_key();
    let create = GroupsOperation {
        id: Hash::digest(b"causal-create"),
        author: root,
        dependencies: vec![],
        group_id: root,
        action: GroupAction::Create {
            initial_members: vec![
                (GroupMember::Individual(root), Access::manage()),
                (GroupMember::Individual(admin), Access::manage()),
            ],
        },
    };
    let state = Crdt::process(Crdt::init(), &create).unwrap();
    let demote = GroupsOperation {
        id: Hash::digest(b"concurrent-demote"),
        author: root,
        dependencies: vec![create.id],
        group_id: root,
        action: GroupAction::Demote {
            member: GroupMember::Individual(admin),
            access: Access::read(),
        },
    };
    let state = Crdt::process(state, &demote).unwrap();
    assert!(state.members(root).contains(&(admin, Access::read())));
    let grant = GroupsOperation {
        id: Hash::digest(b"concurrent-grant"),
        author: admin,
        dependencies: vec![create.id],
        group_id: root,
        action: GroupAction::Add {
            member: GroupMember::Individual(candidate),
            access: Access::read(),
        },
    };
    let mut called = false;
    let result = Crdt::process_checked(state.clone(), &grant, |previous, _| {
        called = true;
        assert!(
            previous
                .unwrap()
                .managers()
                .contains(&GroupMember::Individual(admin))
        );
        false
    });
    assert!(called);
    assert!(matches!(result, Err(CheckedGroupCrdtError::PolicyRejected(id)) if id == grant.id));
    assert!(!state.inner.operations.contains_key(&grant.id));
    assert!(!state.inner.graph.contains_node(grant.id));
    assert_eq!(state.inner.operations.len(), 2);

    let mut mutable = state.clone();
    let before = p2panda_core::cbor::encode_cbor(&mutable).unwrap();
    let result = Crdt::process_checked_mut(&mut mutable, &grant, |previous, _| {
        assert!(
            previous
                .unwrap()
                .managers()
                .contains(&GroupMember::Individual(admin))
        );
        false
    });
    assert!(matches!(result, Err(CheckedGroupCrdtError::PolicyRejected(id)) if id == grant.id));
    assert_eq!(p2panda_core::cbor::encode_cbor(&mutable).unwrap(), before);
    Crdt::process_checked_mut(&mut mutable, &grant, |_, _| true).unwrap();
    assert!(mutable.inner.ignore.contains(&grant.id));
    assert!(!mutable.members(root).iter().any(|(id, _)| *id == candidate));
}

#[test]
fn checked_mut_preserves_state_on_group_and_resolver_errors() {
    use p2panda_auth::group::GroupCrdtInnerState;
    use p2panda_auth::traits::Resolver as ResolverTrait;

    #[derive(Debug)]
    struct FailingResolver;
    impl ResolverTrait<VerifyingKey, Hash, GroupsOperation, ()> for FailingResolver {
        type State = GroupCrdtInnerState<VerifyingKey, Hash, GroupsOperation, ()>;
        type Error = &'static str;

        fn rebuild_required(_: &Self::State, op: &GroupsOperation) -> Result<bool, Self::Error> {
            Ok(op.id == Hash::digest(b"resolver-failure"))
        }

        fn process(mut state: Self::State) -> Result<Self::State, Self::Error> {
            // Exercise failure after a consuming custom resolver changed every
            // component, rather than only failure in its preflight query.
            state.graph.clear();
            state.operations.clear();
            state.states.clear();
            state.ignore.clear();
            state.mutual_removes.clear();
            Err("resolver changed its temporary state")
        }
    }
    type Failing = GroupCrdt<VerifyingKey, Hash, GroupsOperation, (), FailingResolver>;
    let root = SigningKey::generate().verifying_key();
    let candidate = SigningKey::generate().verifying_key();
    let create = GroupsOperation {
        id: Hash::digest(b"mutable-create"),
        author: root,
        dependencies: vec![],
        group_id: root,
        action: GroupAction::Create {
            initial_members: vec![(GroupMember::Individual(root), Access::manage())],
        },
    };
    let mut state = Failing::process(Failing::init(), &create).unwrap();
    let mut next = GroupsOperation {
        id: Hash::digest(b"resolver-failure"),
        author: root,
        dependencies: vec![create.id],
        group_id: root,
        action: GroupAction::Add {
            member: GroupMember::Individual(candidate),
            access: Access::read(),
        },
    };
    let before = p2panda_core::cbor::encode_cbor(&state).unwrap();
    let result = Failing::process_checked_mut(&mut state, &next, |_, _| true);
    assert!(matches!(
        result,
        Err(CheckedGroupCrdtError::Group(GroupCrdtError::Resolver(_)))
    ));
    assert_eq!(p2panda_core::cbor::encode_cbor(&state).unwrap(), before);

    next.id = Hash::digest(b"invalid-remove");
    next.action = GroupAction::Remove {
        member: GroupMember::Individual(candidate),
    };
    let result = Failing::process_checked_mut(&mut state, &next, |_, _| true);
    assert!(matches!(
        result,
        Err(CheckedGroupCrdtError::Group(
            GroupCrdtError::StateChangeError(..)
        ))
    ));
    assert_eq!(p2panda_core::cbor::encode_cbor(&state).unwrap(), before);

    let result =
        Failing::process_checked_mut(&mut state, &create, |_, _| panic!("duplicate policy"));
    assert!(matches!(
        result,
        Err(CheckedGroupCrdtError::Group(
            GroupCrdtError::DuplicateOperation(..)
        ))
    ));
    assert_eq!(p2panda_core::cbor::encode_cbor(&state).unwrap(), before);

    next.action = GroupAction::Add {
        member: GroupMember::Individual(candidate),
        access: Access::read(),
    };
    Failing::process_checked_mut(&mut state, &next, |_, _| true).unwrap();
    assert!(state.members(root).contains(&(candidate, Access::read())));
}

#[test]
fn prepared_preview_and_publication_preserve_unconsumed_heads() {
    use p2panda_auth::{group::GroupCrdtInnerState, traits::Resolver};
    #[derive(Debug)]
    struct KeepState;
    impl Resolver<VerifyingKey, Hash, GroupsOperation, ()> for KeepState {
        type State = GroupCrdtInnerState<VerifyingKey, Hash, GroupsOperation, ()>;
        type Error = &'static str;
        fn rebuild_required(_: &Self::State, _: &GroupsOperation) -> Result<bool, Self::Error> {
            Ok(false)
        }
        fn process(state: Self::State) -> Result<Self::State, Self::Error> {
            Ok(state)
        }
    }
    type Incremental = GroupCrdt<VerifyingKey, Hash, GroupsOperation, (), KeepState>;
    let root = SigningKey::generate().verifying_key();
    let create = GroupsOperation {
        id: Hash::digest(b"prepared-create"),
        author: root,
        dependencies: vec![],
        group_id: root,
        action: GroupAction::Create {
            initial_members: vec![(GroupMember::Individual(root), Access::manage())],
        },
    };
    let mut state = Incremental::process(Incremental::init(), &create).unwrap();
    for index in 0..2 {
        let operation = GroupsOperation {
            id: Hash::digest(&[index]),
            author: root,
            dependencies: vec![create.id],
            group_id: root,
            action: GroupAction::Add {
                member: GroupMember::Individual(SigningKey::generate().verifying_key()),
                access: Access::read(),
            },
        };
        let before = p2panda_core::cbor::encode_cbor(&state).unwrap();
        let prepared = Incremental::prepare_checked(&state, &operation, |_, _| true).unwrap();
        assert_eq!(p2panda_core::cbor::encode_cbor(&state).unwrap(), before);
        let mut preview = prepared.members(root);
        preview.sort_by_key(|(id, _)| *id.as_bytes());
        Incremental::apply_prepared(&mut state, prepared);
        let mut published = state.members(root);
        published.sort_by_key(|(id, _)| *id.as_bytes());
        assert_eq!(preview, published);
        assert_eq!(published.len(), index as usize + 2);
    }
}

#[test]
fn two_sequential_concurrent_bubbles_preserve_historical_authorization_validity() {
    let root = SigningKey::generate();
    let admin1 = SigningKey::generate();
    let admin2 = SigningKey::generate();
    let alice = SigningKey::generate();
    let bob = SigningKey::generate();
    let charlie = SigningKey::generate();
    let dave = SigningKey::generate();

    let (anchor, create) = genesis(&root, &admin1);
    let mut auth = ManagementAuth::new(anchor);
    let create_id = auth.accept(&create).unwrap();

    let alice_grant = auth
        .accept(&signed(
            &admin1,
            anchor.root,
            GroupAction::Add {
                member: individual(&alice),
                access: Access::read(),
            },
            vec![create_id],
            2,
        ))
        .unwrap();
    let admin2_grant = auth
        .accept(&signed(
            &root,
            anchor.root,
            GroupAction::Add {
                member: individual(&admin2),
                access: Access::manage(),
            },
            vec![alice_grant],
            3,
        ))
        .unwrap();

    // Bubble 1: root demotes admin1 concurrently with admin1 removing alice and adding bob.
    let demote1_id = auth
        .accept(&signed(
            &root,
            anchor.root,
            GroupAction::Demote {
                member: individual(&admin1),
                access: Access::read(),
            },
            vec![admin2_grant],
            4,
        ))
        .unwrap();
    let filtered_remove_alice_id = auth
        .accept(&signed(
            &admin1,
            anchor.root,
            GroupAction::Remove {
                member: individual(&alice),
            },
            vec![admin2_grant],
            5,
        ))
        .unwrap();
    let filtered_add_bob_id = auth
        .accept(&signed(
            &admin1,
            anchor.root,
            GroupAction::Add {
                member: individual(&bob),
                access: Access::read(),
            },
            vec![admin2_grant],
            6,
        ))
        .unwrap();

    // Bridge: root validly admits bob after Bubble 1.
    let valid_bob_grant = auth
        .accept(&signed(
            &root,
            anchor.root,
            GroupAction::Add {
                member: individual(&bob),
                access: Access::read(),
            },
            vec![demote1_id, filtered_remove_alice_id, filtered_add_bob_id],
            7,
        ))
        .unwrap();

    // Bubble 2: root demotes admin2 concurrently with admin2 adding charlie.
    let demote2_id = auth
        .accept(&signed(
            &root,
            anchor.root,
            GroupAction::Demote {
                member: individual(&admin2),
                access: Access::read(),
            },
            vec![valid_bob_grant],
            8,
        ))
        .unwrap();
    let filtered_add_charlie_id = auth
        .accept(&signed(
            &admin2,
            anchor.root,
            GroupAction::Add {
                member: individual(&charlie),
                access: Access::read(),
            },
            vec![valid_bob_grant],
            9,
        ))
        .unwrap();

    let assert_consistent = |view: &ManagementAuth, charlie_valid_grant: Option<Hash>| {
        assert!(view.filtered_operation(filtered_remove_alice_id));
        assert!(view.filtered_operation(filtered_add_bob_id));
        assert!(view.filtered_operation(filtered_add_charlie_id));
        assert!(view.membership_authorization_valid(alice_grant, alice.verifying_key()));
        assert!(!view.membership_authorization_valid(filtered_add_bob_id, bob.verifying_key()));
        assert!(view.membership_authorization_valid(valid_bob_grant, bob.verifying_key()));
        assert!(
            !view.membership_authorization_valid(filtered_add_charlie_id, charlie.verifying_key())
        );
        if let Some(grant) = charlie_valid_grant {
            assert!(view.membership_authorization_valid(grant, charlie.verifying_key()));
        }
    };

    assert_consistent(&auth, None);

    // Bubble 3: concurrent non-removal adds (empty filter) must also preserve prior filters.
    let _dave_grant = auth
        .accept(&signed(
            &root,
            anchor.root,
            GroupAction::Add {
                member: individual(&dave),
                access: Access::read(),
            },
            vec![demote2_id, filtered_add_charlie_id],
            10,
        ))
        .unwrap();
    let valid_charlie_grant = auth
        .accept(&signed(
            &root,
            anchor.root,
            GroupAction::Add {
                member: individual(&charlie),
                access: Access::read(),
            },
            vec![demote2_id, filtered_add_charlie_id],
            11,
        ))
        .unwrap();

    assert_consistent(&auth, Some(valid_charlie_grant));
    let replayed = ManagementAuth::replay(anchor, auth.headers()).unwrap();
    assert_consistent(&replayed, Some(valid_charlie_grant));
}
