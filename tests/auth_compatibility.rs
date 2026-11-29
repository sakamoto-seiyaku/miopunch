use p2panda_auth::group::resolver::StrongRemove;
use p2panda_auth::group::{
    CheckedGroupCrdtError, GroupAction, GroupCrdt, GroupCrdtError, GroupMember,
};
use p2panda_auth::{Access, GroupsOperation};
use p2panda_core::{Hash, SigningKey, VerifyingKey};

type Resolver = StrongRemove<VerifyingKey, Hash, GroupsOperation, ()>;
type Crdt = GroupCrdt<VerifyingKey, Hash, GroupsOperation, (), Resolver>;

mod unchanged_original_consumer {
    include!("auth_consumers/original.rs");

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
