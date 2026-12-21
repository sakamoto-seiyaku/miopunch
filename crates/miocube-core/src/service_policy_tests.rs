mod policy_tests {
    //! Public signed-service SDK regressions. Actual hosts, network traffic, file
    //! approval and independent saved reads are qualified by the runtime drivers.
    use std::collections::BTreeSet;

    use crate::file_transfer::{FileError, FileOffer, FileTasks};
    use crate::{
        management_auth::{ManagementAuth, ManagementExtension, NetworkAnchor},
        service_policy::{
            Service, ServiceAccess, ServiceAction, ServiceDeniedReason, ServiceLedger, ServiceRule,
        },
    };
    use p2panda_auth::{
        Access, GroupsExtensionArgs,
        group::{GroupAction, GroupMember},
    };
    use p2panda_core::{Hash, Header, SigningKey};

    async fn file_connections() -> (
        iroh::Endpoint,
        iroh::Endpoint,
        iroh::endpoint::Connection,
        iroh::endpoint::Connection,
    ) {
        let server = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .alpns(vec![b"file-approval-regression".to_vec()])
            .bind_addr("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap())
            .unwrap()
            .bind()
            .await
            .unwrap();
        let client = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .bind_addr("127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap())
            .unwrap()
            .bind()
            .await
            .unwrap();
        let connecting = client.connect(server.addr(), b"file-approval-regression");
        let accepting = async { server.accept().await.unwrap().await.unwrap() };
        let (outgoing, incoming) = tokio::join!(connecting, accepting);
        (client, server, outgoing.unwrap(), incoming)
    }

    fn file_offer() -> FileOffer {
        FileOffer {
            selected_destination: false,
            tree_entries: None,
            id: "ab".repeat(16),
            name: "guest.bin".into(),
            size: 11,
            sha256: "cd".repeat(32),
        }
    }

    #[test]
    fn cancellation_during_initial_reservation_never_leaves_an_ownerless_task() {
        use std::sync::{Arc, Barrier};
        // Only public operations and actual competing threads; no scheduler hook
        // or interposed mutex. Each case has independent bounded task storage.
        let cases: Vec<_> = (0..2048).map(|_| Arc::new(FileTasks::default())).collect();
        let barrier = Arc::new(Barrier::new(2));
        std::thread::scope(|scope| {
            let cancelling_barrier = barrier.clone();
            let cancelling_cases = &cases;
            scope.spawn(move || {
                for tasks in cancelling_cases {
                    cancelling_barrier.wait();
                    while tasks.cancel(&file_offer().id) == Err(FileError::UnknownTask) {
                        std::hint::spin_loop();
                    }
                    cancelling_barrier.wait();
                }
            });
            for tasks in &cases {
                barrier.wait();
                drop(tasks.begin_receive(&file_offer(), "guest"));
                barrier.wait();
            }
        });
        let ownerless: Vec<_> = cases
            .iter()
            .enumerate()
            .filter_map(|(number, tasks)| {
                let task = tasks.status().pop().unwrap();
                (!task.state.terminal()).then_some((number, task.state))
            })
            .collect();
        assert!(
            ownerless.is_empty(),
            "cancelled reservations without a terminal owner: {ownerless:?}"
        );
    }

    #[tokio::test]
    async fn one_approved_guest_offer_has_exactly_one_preparation_owner() {
        let (client, server, out, incoming) = file_connections().await;
        let tasks = FileTasks::default();
        let offer = file_offer();
        let first = tasks.begin_guest_receive(&offer, "guest").unwrap();
        let mut approval = Box::pin(first.wait_for_approval(&incoming));
        assert!(futures_util::poll!(approval.as_mut()).is_pending());
        assert!(tasks.decide_file(&offer.id, true).unwrap());
        assert_eq!(approval.await, Ok(()));
        let duplicate = tasks.begin_receive(&offer, "guest");
        out.close(0u32.into(), b"done");
        incoming.close(0u32.into(), b"done");
        client.close().await;
        server.close().await;
        assert_eq!(
            duplicate.err(),
            Some(FileError::Busy),
            "a second open must not share the approved receive token"
        );
    }

    #[tokio::test]
    async fn dropping_an_approved_reservation_before_storage_preparation_releases_its_slot() {
        let (client, server, out, incoming) = file_connections().await;
        let tasks = FileTasks::default();
        for number in 0..8 {
            let mut offer = file_offer();
            offer.id = format!("{number:032x}");
            let reservation = tasks.begin_guest_receive(&offer, "guest").unwrap();
            let mut approval = Box::pin(reservation.wait_for_approval(&incoming));
            assert!(futures_util::poll!(approval.as_mut()).is_pending());
            assert!(tasks.decide_file(&offer.id, true).unwrap());
            approval.await.unwrap();
            // An early platform refusal owns no sink. Dropping this reservation
            // must make the bounded slot terminal without a separate cleanup job.
            drop(reservation);
            let task = tasks
                .status()
                .into_iter()
                .find(|task| task.id == offer.id)
                .unwrap();
            assert!(task.state.terminal());
            assert_eq!(task.receipt, None);
            assert_eq!(task.bytes, 0);
        }
        out.close(0u32.into(), b"done");
        incoming.close(0u32.into(), b"done");
        client.close().await;
        server.close().await;
    }

    #[tokio::test]
    async fn a_duplicate_waiter_cannot_join_or_mutate_the_pending_approval() {
        let (client, server, out, incoming) = file_connections().await;
        let tasks = FileTasks::default();
        let offer = file_offer();
        let reservation = tasks.begin_guest_receive(&offer, "guest").unwrap();
        let mut first = Box::pin(reservation.wait_for_approval(&incoming));
        assert!(futures_util::poll!(first.as_mut()).is_pending());
        let duplicate_result = tasks.begin_guest_receive(&offer, "guest").err();
        let state = tasks.status()[0].state;
        tasks.decide_file(&offer.id, false).unwrap();
        let _ = first.await;
        out.close(0u32.into(), b"done");
        incoming.close(0u32.into(), b"done");
        client.close().await;
        server.close().await;
        assert_eq!(state, crate::file_transfer::FileState::AwaitingApproval);
        assert!(
            duplicate_result == Some(FileError::Busy),
            "duplicate waiters must be rejected before changing the task"
        );
    }

    struct Network {
        root: SigningKey,
        admin: SigningKey,
        provider: SigningKey,
        caller: SigningKey,
        anchor: NetworkAnchor,
        auth: ManagementAuth,
    }
    impl Network {
        fn new() -> Self {
            let root = SigningKey::generate();
            let admin = SigningKey::generate();
            let provider = SigningKey::generate();
            let caller = SigningKey::generate();
            let create = Header::builder().build(
                &root,
                ManagementExtension {
                    version: 1,
                    log_id: [0; 16],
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
                                    GroupMember::Individual(admin.verifying_key()),
                                    Access::manage(),
                                ),
                            ],
                        },
                    },
                },
            );
            let anchor = NetworkAnchor {
                root: root.verifying_key(),
                genesis: create.hash(),
            };
            let mut auth = ManagementAuth::new(anchor);
            auth.accept(&create.encode()).unwrap();
            let mut network = Self {
                root,
                admin,
                provider,
                caller,
                anchor,
                auth,
            };
            for node in [
                network.provider.verifying_key(),
                network.caller.verifying_key(),
            ] {
                network.management(
                    false,
                    GroupAction::Add {
                        member: GroupMember::Individual(node),
                        access: Access::read(),
                    },
                );
            }
            network
        }
        fn management(&mut self, root: bool, action: GroupAction<p2panda_core::VerifyingKey, ()>) {
            let key = if root { &self.root } else { &self.admin };
            let header = Header::builder().build(
                key,
                ManagementExtension {
                    version: 1,
                    log_id: *SigningKey::generate()
                        .as_bytes()
                        .first_chunk::<16>()
                        .unwrap(),
                    group: GroupsExtensionArgs {
                        group_id: self.anchor.root,
                        dependencies: self.auth.tips(),
                        action,
                    },
                },
            );
            self.auth.accept(&header.encode()).unwrap();
        }
        fn append(
            &self,
            ledger: &mut ServiceLedger,
            author: &SigningKey,
            action: ServiceAction,
        ) -> Hash {
            let bytes = ledger
                .author(self.anchor, &self.auth, author, action)
                .unwrap();
            let id = Hash::digest(&bytes);
            *ledger = ledger.merge(self.anchor, &self.auth, &[bytes]).unwrap();
            id
        }
        fn enable_guest_sharing(&self, ledger: &mut ServiceLedger) {
            let provider = self.provider.verifying_key();
            let current = ledger.rule(provider, Service::Files);
            self.append(
                ledger,
                &self.provider,
                ServiceAction::SetRule {
                    provider,
                    service: Service::Files,
                    previous: current.revision,
                    rule: ServiceRule {
                        guests: true,
                        ..current.rule
                    },
                },
            );
        }
        fn invite(&self, ledger: &mut ServiceLedger, guest: &SigningKey) -> (Hash, [u8; 32]) {
            self.enable_guest_sharing(ledger);
            let token = *SigningKey::generate().as_bytes();
            let id = self.append(
                ledger,
                &self.admin,
                ServiceAction::InviteGuest {
                    provider: self.provider.verifying_key(),
                    service: Service::Files,
                    token_hash: Hash::digest(token),
                    created: 100,
                    expires: 200,
                },
            );
            assert!(
                ledger
                    .redeem(id, &token, guest.verifying_key(), &self.auth, 150)
                    .unwrap()
            );
            self.append(
                ledger,
                &self.admin,
                ServiceAction::BindGuest {
                    invitation: id,
                    guest: guest.verifying_key(),
                },
            );
            (id, token)
        }
    }

    #[test]
    fn every_service_requires_an_enabled_provider_and_a_device_grant() {
        let n = Network::new();
        let provider = n.provider.verifying_key();
        let caller = n.caller.verifying_key();
        let guest = SigningKey::generate().verifying_key();
        let mut access = ServiceAccess {
            local: provider,
            auth: n.auth.clone(),
            ledger: ServiceLedger::default(),
        };
        for service in [
            Service::Files,
            Service::Clipboard,
            Service::TcpForward,
            Service::UdpForward,
            Service::Web,
            Service::Terminal,
            Service::DesktopInput,
            Service::DesktopStream,
        ] {
            let policy = access.ledger.rule(provider, service);
            assert!(policy.revision.is_none() && !policy.rule.members && !policy.rule.guests);
            assert!(access.ledger.declaration(provider, service).is_none());
            for peer in [caller, guest, n.admin.verifying_key()] {
                assert_eq!(
                    access.check_service_access(service, peer, false),
                    Err(ServiceDeniedReason::Disabled)
                );
                assert_eq!(
                    access.check_service_access(service, peer, true),
                    Err(ServiceDeniedReason::PeerNotAuthorized)
                );
            }
            // All-member policy (`members: true`) grants every formal network member
            // unless explicitly subtracted in `denied`; the `guests` scope bit alone
            // still never grants an unbound guest access.
            let revision = n.append(
                &mut access.ledger,
                &n.provider,
                ServiceAction::SetRule {
                    provider,
                    service,
                    previous: None,
                    rule: ServiceRule {
                        members: true,
                        guests: true,
                        allowed: BTreeSet::from([caller]),
                        ..Default::default()
                    },
                },
            );
            let policy = access.ledger.rule(provider, service);
            assert_eq!(policy.revision, Some(revision));
            assert!(policy.rule.members);
            assert_eq!(access.check_service_access(service, caller, true), Ok(()));
            assert_eq!(
                access.check_service_access(service, n.admin.verifying_key(), true),
                Ok(())
            );
            assert_eq!(
                access.check_service_access(service, caller, false),
                Err(ServiceDeniedReason::Disabled)
            );
            // Guest remains strictly denied without a signed guest binding.
            assert_eq!(
                access.check_service_access(service, guest, true),
                Err(ServiceDeniedReason::PeerNotAuthorized)
            );
            // Explicit subtraction (`denied`) overrides `members: true`.
            let denied_rev = n.append(
                &mut access.ledger,
                &n.provider,
                ServiceAction::SetRule {
                    provider,
                    service,
                    previous: Some(revision),
                    rule: ServiceRule {
                        members: true,
                        guests: true,
                        allowed: BTreeSet::from([caller]),
                        denied: BTreeSet::from([n.admin.verifying_key()]),
                    },
                },
            );
            assert_eq!(access.ledger.rule(provider, service).revision, Some(denied_rev));
            assert_eq!(access.check_service_access(service, caller, true), Ok(()));
            assert_eq!(
                access.check_service_access(service, n.admin.verifying_key(), true),
                Err(ServiceDeniedReason::PeerNotAuthorized)
            );
        }
    }

    #[test]
    fn concurrent_member_rules_intersect_members_and_union_denied() {
        let mut n = Network::new();
        let provider = n.provider.verifying_key();
        let caller = n.caller.verifying_key();
        let admin = n.admin.verifying_key();
        let mut ledger = ServiceLedger::default();
        let _base = n.append(
            &mut ledger,
            &n.provider,
            ServiceAction::SetRule {
                provider,
                service: Service::Files,
                previous: None,
                rule: ServiceRule::all_members(),
            },
        );
        let base_rev = ledger.rule(provider, Service::Files).revision;
        // Concurrent head 1: keeps `members: true` and subtracts `caller`.
        let head_deny_caller = ledger
            .author(
                n.anchor,
                &n.auth,
                &n.provider,
                ServiceAction::SetRule {
                    provider,
                    service: Service::Files,
                    previous: base_rev,
                    rule: ServiceRule {
                        members: true,
                        denied: BTreeSet::from([caller]),
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        // Concurrent head 2: flips `members: false` with only `admin` allowed.
        let head_restrict = ledger
            .author(
                n.anchor,
                &n.auth,
                &n.admin,
                ServiceAction::SetRule {
                    provider,
                    service: Service::Files,
                    previous: base_rev,
                    rule: ServiceRule {
                        members: false,
                        allowed: BTreeSet::from([admin]),
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        let (merged, error) = ledger.reconcile(n.anchor, &n.auth, &[head_deny_caller, head_restrict]);
        assert!(error.is_none());
        let effective = merged.rule(provider, Service::Files).rule;
        assert!(!effective.members);
        assert!(effective.denied.contains(&caller));
        assert!(!effective.allows_member(caller));
        assert!(!effective.allows_member(admin));
    }

    #[test]
    fn closing_cost_and_closes_rule_access_guard_members_flag() {
        let n = Network::new();
        let provider = n.provider.verifying_key();
        let caller = n.caller.verifying_key();
        let mut ledger = ServiceLedger::default();
        let _r1 = n.append(
            &mut ledger,
            &n.provider,
            ServiceAction::SetRule {
                provider,
                service: Service::Files,
                previous: None,
                rule: ServiceRule {
                    members: false,
                    guests: true,
                    allowed: BTreeSet::from([caller]),
                    denied: BTreeSet::new(),
                },
            },
        );
        // Opening `members: true` while closing `guests` must never be treated as a tightening closure.
        let prev = ledger.rule(provider, Service::Files).revision;
        let widen_members = ledger
            .author(
                n.anchor,
                &n.auth,
                &n.provider,
                ServiceAction::SetRule {
                    provider,
                    service: Service::Files,
                    previous: prev,
                    rule: ServiceRule {
                        members: true,
                        guests: false,
                        allowed: BTreeSet::new(),
                        denied: BTreeSet::new(),
                    },
                },
            )
            .unwrap();
        let merged = ledger
            .merge(n.anchor, &n.auth, &[widen_members])
            .unwrap();
        assert!(merged.rule(provider, Service::Files).rule.members);
        // Revoking `members: true -> false` strictly shrinks access.
        let prev2 = merged.rule(provider, Service::Files).revision;
        let close_members = merged
            .author(
                n.anchor,
                &n.auth,
                &n.provider,
                ServiceAction::SetRule {
                    provider,
                    service: Service::Files,
                    previous: prev2,
                    rule: ServiceRule::default(),
                },
            )
            .unwrap();
        let closed = merged
            .merge(n.anchor, &n.auth, &[close_members])
            .unwrap();
        assert!(!closed.rule(provider, Service::Files).rule.members);
        assert!(!closed.rule(provider, Service::Files).rule.allows_member(caller));
    }

    #[test]
    fn a_guest_needs_opt_in_and_a_signed_binding_and_cannot_reuse_it_as_a_member() {
        let mut n = Network::new();
        let provider = n.provider.verifying_key();
        let guest = SigningKey::generate().verifying_key();
        let token = [42; 32];
        let mut ledger = ServiceLedger::default();
        let invitation = n.append(
            &mut ledger,
            &n.provider,
            ServiceAction::InviteGuest {
                provider,
                service: Service::Files,
                token_hash: Hash::digest(token),
                created: 100,
                expires: 200,
            },
        );
        assert!(
            ledger
                .redeem(invitation, &token, guest, &n.auth, 150)
                .is_err()
        );
        n.enable_guest_sharing(&mut ledger);
        assert!(
            ledger
                .redeem(invitation, &token, guest, &n.auth, 150)
                .unwrap()
        );
        assert!(!ledger.allows(provider, Service::Files, guest, &n.auth, 150));
        n.append(
            &mut ledger,
            &n.provider,
            ServiceAction::BindGuest { invitation, guest },
        );
        assert!(ledger.allows(provider, Service::Files, guest, &n.auth, 150));
        n.management(
            false,
            GroupAction::Add {
                member: GroupMember::Individual(guest),
                access: Access::read(),
            },
        );
        assert!(!ledger.allows(provider, Service::Files, guest, &n.auth, 150));
        n.management(
            false,
            GroupAction::Remove {
                member: GroupMember::Individual(guest),
            },
        );
        assert!(n.auth.known_removed(guest));
        assert!(!ledger.allows(provider, Service::Files, guest, &n.auth, 150));
        assert!(
            ledger
                .redeem(invitation, &token, guest, &n.auth, 150)
                .is_err()
        );
    }

    #[test]
    fn administrator_and_provider_edit_one_effective_rule_and_other_members_cannot() {
        let n = Network::new();
        let mut ledger = ServiceLedger::default();
        let previous = n.append(
            &mut ledger,
            &n.provider,
            ServiceAction::SetRule {
                provider: n.provider.verifying_key(),
                service: Service::Files,
                previous: None,
                rule: ServiceRule {
                    allowed: BTreeSet::from([n.caller.verifying_key()]),
                    ..Default::default()
                },
            },
        );
        let deny = ServiceRule {
            denied: BTreeSet::from([n.caller.verifying_key()]),
            ..Default::default()
        };
        let action = ServiceAction::SetRule {
            provider: n.provider.verifying_key(),
            service: Service::Files,
            previous: Some(previous),
            rule: deny.clone(),
        };
        assert!(
            ledger
                .author(n.anchor, &n.auth, &n.caller, action.clone())
                .is_err()
        );
        assert!(ledger.allows(
            n.provider.verifying_key(),
            Service::Files,
            n.caller.verifying_key(),
            &n.auth,
            150
        ));
        let revision = n.append(&mut ledger, &n.admin, action);
        assert!(!ledger.allows(
            n.provider.verifying_key(),
            Service::Files,
            n.caller.verifying_key(),
            &n.auth,
            150
        ));
        assert_eq!(
            ledger.rule(n.provider.verifying_key(), Service::Files).rule,
            deny
        );
        n.append(
            &mut ledger,
            &n.provider,
            ServiceAction::SetRule {
                provider: n.provider.verifying_key(),
                service: Service::Files,
                previous: Some(revision),
                rule: ServiceRule {
                    allowed: BTreeSet::from([n.caller.verifying_key()]),
                    ..Default::default()
                },
            },
        );
        assert!(ledger.allows(
            n.provider.verifying_key(),
            Service::Files,
            n.caller.verifying_key(),
            &n.auth,
            150
        ));
    }

    #[test]
    fn changed_signature_or_network_cannot_change_the_effective_rule() {
        let n = Network::new();
        let ledger = ServiceLedger::default();
        let action = ServiceAction::SetRule {
            provider: n.provider.verifying_key(),
            service: Service::Files,
            previous: None,
            rule: ServiceRule {
                allowed: BTreeSet::from([n.caller.verifying_key()]),
                ..Default::default()
            },
        };
        let record = ledger.author(n.anchor, &n.auth, &n.admin, action).unwrap();
        let mut changed = record.clone();
        let last = changed.len() - 1;
        changed[last] ^= 1;
        assert!(ledger.merge(n.anchor, &n.auth, &[changed]).is_err());
        let other = Network::new();
        assert!(ledger.merge(other.anchor, &other.auth, &[record]).is_err());
        assert!(!ledger.allows(
            n.provider.verifying_key(),
            Service::Files,
            n.caller.verifying_key(),
            &n.auth,
            150
        ));
    }

    #[test]
    fn one_invitation_binds_one_guest_without_ordinary_membership_and_has_one_deadline() {
        let n = Network::new();
        let mut ledger = ServiceLedger::default();
        let guest = SigningKey::generate();
        let (invitation, token) = n.invite(&mut ledger, &guest);
        assert!(
            !n.auth
                .nodes()
                .iter()
                .any(|(id, _)| *id == guest.verifying_key())
        );
        assert!(
            !ledger
                .redeem(invitation, &token, guest.verifying_key(), &n.auth, 199)
                .unwrap()
        );
        assert!(
            ledger
                .redeem(
                    invitation,
                    &token,
                    SigningKey::generate().verifying_key(),
                    &n.auth,
                    199
                )
                .is_err()
        );
        assert!(ledger.guest_access(
            n.provider.verifying_key(),
            Service::Files,
            guest.verifying_key(),
            &n.auth,
            199
        ));
        assert!(!ledger.guest_access(
            n.provider.verifying_key(),
            Service::Files,
            guest.verifying_key(),
            &n.auth,
            200
        ));
        assert!(
            ledger
                .redeem(invitation, &token, guest.verifying_key(), &n.auth, 200)
                .is_err()
        );
        let bytes = serde_json::to_vec(ledger.records()).unwrap();
        let records: Vec<Vec<u8>> = serde_json::from_slice(&bytes).unwrap();
        let reopened = ServiceLedger::replay(n.anchor, &n.auth, &records).unwrap();
        assert_eq!(reopened.guests()[0].expires, 200);
        assert!(!reopened.guest_access(
            n.provider.verifying_key(),
            Service::Files,
            guest.verifying_key(),
            &n.auth,
            200
        ));
    }

    #[test]
    fn guests_cannot_expand_the_invited_node_service_or_effective_acl() {
        let n = Network::new();
        let mut ledger = ServiceLedger::default();
        let guest = SigningKey::generate();
        n.invite(&mut ledger, &guest);
        assert!(!ledger.guest_access(
            n.admin.verifying_key(),
            Service::Files,
            guest.verifying_key(),
            &n.auth,
            150
        ));
        assert!(!ledger.guest_access(
            n.provider.verifying_key(),
            Service::Web,
            guest.verifying_key(),
            &n.auth,
            150
        ));
        let restrict = ServiceAction::SetRule {
            provider: n.provider.verifying_key(),
            service: Service::Files,
            previous: ledger
                .rule(n.provider.verifying_key(), Service::Files)
                .revision,
            rule: ServiceRule {
                guests: true,
                denied: BTreeSet::from([guest.verifying_key()]),
                ..Default::default()
            },
        };
        assert!(
            ledger
                .author(n.anchor, &n.auth, &guest, restrict.clone())
                .is_err()
        );
        n.append(&mut ledger, &n.admin, restrict);
        assert!(!ledger.guest_access(
            n.provider.verifying_key(),
            Service::Files,
            guest.verifying_key(),
            &n.auth,
            150
        ));
        let provider = n.provider.verifying_key();
        let previous = ledger.rule(provider, Service::Files).revision;
        n.append(
            &mut ledger,
            &n.provider,
            ServiceAction::SetRule {
                provider,
                service: Service::Files,
                previous,
                rule: ServiceRule::default(),
            },
        );
        assert!(!ledger.guest_access(
            provider,
            Service::Files,
            guest.verifying_key(),
            &n.auth,
            150
        ));
    }

    #[test]
    fn guest_exit_is_signed_by_the_bound_identity_and_remains_ended_after_replay() {
        let n = Network::new();
        let mut ledger = ServiceLedger::default();
        let guest = SigningKey::generate();
        let (invitation, token) = n.invite(&mut ledger, &guest);
        let exit = ServiceAction::EndGuest { invitation };
        assert!(
            ledger
                .author(n.anchor, &n.auth, &SigningKey::generate(), exit.clone())
                .is_err()
        );
        let exit_id = n.append(&mut ledger, &guest, exit);
        n.enable_guest_sharing(&mut ledger);
        let reopened = ServiceLedger::replay(n.anchor, &n.auth, ledger.records()).unwrap();
        assert_eq!(
            Hash::digest(reopened.guest_end_record(invitation).unwrap()),
            exit_id
        );
        assert!(!reopened.guest_access(
            n.provider.verifying_key(),
            Service::Files,
            guest.verifying_key(),
            &n.auth,
            150
        ));
        assert!(
            reopened
                .redeem(invitation, &token, guest.verifying_key(), &n.auth, 150)
                .is_err()
        );
    }

    #[test]
    fn restoring_administrator_status_does_not_revive_its_old_guest_invitation() {
        let mut n = Network::new();
        let mut ledger = ServiceLedger::default();
        let guest = SigningKey::generate();
        n.invite(&mut ledger, &guest);
        let admin = GroupMember::Individual(n.admin.verifying_key());
        n.management(
            true,
            GroupAction::Demote {
                member: admin.clone(),
                access: Access::read(),
            },
        );
        let demoted = ServiceLedger::replay(n.anchor, &n.auth, ledger.records()).unwrap();
        assert!(!demoted.guest_access(
            n.provider.verifying_key(),
            Service::Files,
            guest.verifying_key(),
            &n.auth,
            150
        ));
        n.management(
            true,
            GroupAction::Promote {
                member: admin,
                access: Access::manage(),
            },
        );
        let restored = ServiceLedger::replay(n.anchor, &n.auth, ledger.records()).unwrap();
        assert!(!restored.guest_access(
            n.provider.verifying_key(),
            Service::Files,
            guest.verifying_key(),
            &n.auth,
            150
        ));
    }

    #[test]
    fn a_stale_revision_cannot_overwrite_a_new_effective_rule() {
        let n = Network::new();
        let mut ledger = ServiceLedger::default();
        let stale = ledger
            .author(
                n.anchor,
                &n.auth,
                &n.admin,
                ServiceAction::SetRule {
                    provider: n.provider.verifying_key(),
                    service: Service::Files,
                    previous: None,
                    rule: ServiceRule {
                        allowed: BTreeSet::from([n.caller.verifying_key()]),
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        n.append(
            &mut ledger,
            &n.provider,
            ServiceAction::SetRule {
                provider: n.provider.verifying_key(),
                service: Service::Files,
                previous: None,
                rule: ServiceRule {
                    members: false,
                    ..Default::default()
                },
            },
        );
        assert!(ledger.merge(n.anchor, &n.auth, &[stale]).is_err());
        assert!(!ledger.allows(
            n.provider.verifying_key(),
            Service::Files,
            n.caller.verifying_key(),
            &n.auth,
            150
        ));
    }

    #[test]
    fn offline_acl_heads_converge_and_one_edit_resolves_the_observed_set() {
        use crate::service_policy::{Extension, PolicyError};
        use crate::service_protocol::ServiceBundle;

        let n = Network::new();
        let provider = n.provider.verifying_key();
        let caller = n.caller.verifying_key();
        let common = n.admin.verifying_key();
        let service = Service::DesktopStream;
        let action = |previous, rule| ServiceAction::SetRule {
            provider,
            service,
            previous,
            rule,
        };
        let mut base = ServiceLedger::default();
        let root = n.append(&mut base, &n.provider, action(None, ServiceRule::default()));
        let grant = ServiceRule {
            guests: true,
            allowed: BTreeSet::from([caller, common, provider]),
            ..Default::default()
        };
        let deny = ServiceRule {
            allowed: BTreeSet::from([common, caller]),
            denied: BTreeSet::from([caller]),
            ..Default::default()
        };
        let mut a = base.clone();
        let mut b = base.clone();
        assert!(std::ptr::eq(a.records(), base.records()));
        let a_id = n.append(&mut a, &n.provider, action(Some(root), grant.clone()));
        let b_id = n.append(&mut b, &n.admin, action(Some(root), deny.clone()));
        assert!(a.allows(provider, service, caller, &n.auth, 150));
        let bundle = |ledger: &ServiceLedger| ServiceBundle {
            management: n
                .auth
                .headers()
                .iter()
                .cloned()
                .map(|h| (h, None))
                .collect(),
            services: ledger.records().to_vec(),
        };
        let sync = |local: &ServiceLedger, remote: &ServiceLedger| {
            bundle(local)
                .merged(n.anchor, &bundle(remote))
                .unwrap()
                .verify(n.anchor)
                .unwrap()
                .1
        };
        let mut left = sync(&a, &b);
        let right = sync(&b, &a);
        let mut records = left.records().to_vec();
        records.reverse();
        records.extend_from_slice(b.records());
        let third = ServiceLedger::replay(n.anchor, &n.auth, &records).unwrap();
        let revision = left.rule(provider, service).revision.unwrap();
        assert_ne!(revision, a_id);
        assert_ne!(revision, b_id);
        for copy in [&left, &right, &third] {
            assert_eq!(copy.records(), left.records());
            let status = copy.rule(provider, service);
            assert_eq!(status.revision, Some(revision));
            assert_eq!(status.rule.allowed, BTreeSet::from([common]));
            for peer in [provider, caller, common] {
                assert_eq!(
                    copy.allows(provider, service, peer, &n.auth, 150),
                    status.rule.allows_member(peer)
                );
            }
            assert_eq!(status.rule.denied, BTreeSet::from([caller]));
            assert!(!status.rule.guests);
            assert!(!copy.allows(provider, service, caller, &n.auth, 150));
            assert!(copy.allows(provider, service, common, &n.auth, 150));
            assert!(matches!(
                copy.author(
                    n.anchor,
                    &n.auth,
                    &n.provider,
                    action(Some(a_id), grant.clone())
                ),
                Err(PolicyError::StaleRevision)
            ));
        }

        let resolved = n.append(&mut left, &n.provider, action(Some(revision), deny));
        let child = left
            .records()
            .iter()
            .find(|r| Hash::digest(r) == resolved)
            .unwrap();
        let header = Header::<Extension>::decode(child).unwrap();
        let mut expected = [a_id, b_id];
        expected.sort();
        assert_eq!(header.extensions.parents().collect::<Vec<_>>(), expected);
        let (waiting, error) = b.reconcile(n.anchor, &n.auth, std::slice::from_ref(child));
        assert!(matches!(error, Some(PolicyError::History)));
        assert_eq!(waiting.records(), b.records());
        let unrelated = waiting
            .author(
                n.anchor,
                &n.auth,
                &n.provider,
                ServiceAction::SetRule {
                    provider,
                    service: Service::Clipboard,
                    previous: None,
                    rule: ServiceRule::default(),
                },
            )
            .unwrap();
        assert!(waiting.merge(n.anchor, &n.auth, &[unrelated]).is_ok());
        let (caught_up, error) = waiting.reconcile(n.anchor, &n.auth, a.records());
        assert!(error.is_none());
        for copy in [sync(&right, &left), sync(&third, &left), caught_up] {
            let copy = sync(&copy, &a);
            assert_eq!(copy.rule(provider, service).revision, Some(resolved));
            assert!(!copy.allows(provider, service, caller, &n.auth, 150));
            assert_eq!(copy.signed_record_count(), 4);
        }
    }

    #[test]
    fn resolution_requires_canonical_real_parents_and_management_coverage_of_each() {
        use crate::service_policy::Extension;
        let mut n = Network::new();
        let provider = n.provider.verifying_key();
        let action = |previous| ServiceAction::SetRule {
            provider,
            service: Service::Files,
            previous,
            rule: ServiceRule::default(),
        };
        let mut a = ServiceLedger::default();
        let mut b = a.clone();
        n.append(&mut a, &n.provider, action(None));
        let earlier = n.auth.tips();
        n.management(
            false,
            GroupAction::Add {
                member: GroupMember::Individual(SigningKey::generate().verifying_key()),
                access: Access::read(),
            },
        );
        n.append(&mut b, &n.admin, action(None));
        let (fork, error) = a.reconcile(n.anchor, &n.auth, b.records());
        assert!(error.is_none());
        let revision = fork.rule(provider, Service::Files).revision;
        let resolution = fork
            .author(n.anchor, &n.auth, &n.provider, action(revision))
            .unwrap();
        let ext = Header::<Extension>::decode(&resolution).unwrap().extensions;
        let mut uncovered = ext.clone();
        uncovered.management = earlier;
        let mut unsorted = ext.clone();
        unsorted.dependencies.reverse();
        let mut synthetic = ext.clone();
        synthetic.dependencies = vec![revision.unwrap()];
        let mut missing = ext;
        missing.management = vec![Hash::digest(b"unseen management")];
        let unrelated = a
            .author(
                n.anchor,
                &n.auth,
                &n.provider,
                ServiceAction::SetRule {
                    provider,
                    service: Service::Web,
                    previous: None,
                    rule: ServiceRule::default(),
                },
            )
            .unwrap();
        for invalid in [uncovered, unsorted, synthetic, missing] {
            let signed = Header::builder().build(&n.provider, invalid).encode();
            let (next, error) = fork.reconcile(n.anchor, &n.auth, &[signed, unrelated.clone()]);
            assert!(error.is_some());
            assert_eq!(next.rule(provider, Service::Files).revision, revision);
            assert_eq!(
                next.rule(provider, Service::Web).revision,
                Some(Hash::digest(&unrelated))
            );
        }
    }

    #[test]
    fn capability_declarations_belong_to_the_provider_and_do_not_enable_a_service() {
        let n = Network::new();
        let mut ledger = ServiceLedger::default();
        let declare = ServiceAction::Declare {
            provider: n.provider.verifying_key(),
            service: Service::Files,
            previous: None,
            capable: true,
            enabled: false,
        };
        assert!(
            ledger
                .author(n.anchor, &n.auth, &n.admin, declare.clone())
                .is_err()
        );
        n.append(&mut ledger, &n.provider, declare);
        let declaration = ledger
            .declaration(n.provider.verifying_key(), Service::Files)
            .unwrap();
        assert!(declaration.capable && !declaration.enabled);
    }

    #[test]
    fn an_explicit_member_allow_does_not_admit_an_unknown_identity_or_override_a_deny() {
        let n = Network::new();
        let mut ledger = ServiceLedger::default();
        let unknown = SigningKey::generate();
        let rule = ServiceRule {
            members: false,
            allowed: BTreeSet::from([n.caller.verifying_key(), unknown.verifying_key()]),
            ..Default::default()
        };
        let revision = n.append(
            &mut ledger,
            &n.admin,
            ServiceAction::SetRule {
                provider: n.provider.verifying_key(),
                service: Service::Files,
                previous: None,
                rule,
            },
        );
        assert!(ledger.allows(
            n.provider.verifying_key(),
            Service::Files,
            n.caller.verifying_key(),
            &n.auth,
            150
        ));
        assert!(!ledger.allows(
            n.provider.verifying_key(),
            Service::Files,
            n.admin.verifying_key(),
            &n.auth,
            150
        ));
        assert!(!ledger.allows(
            n.provider.verifying_key(),
            Service::Files,
            unknown.verifying_key(),
            &n.auth,
            150
        ));
        n.append(
            &mut ledger,
            &n.provider,
            ServiceAction::SetRule {
                provider: n.provider.verifying_key(),
                service: Service::Files,
                previous: Some(revision),
                rule: ServiceRule {
                    allowed: BTreeSet::from([n.caller.verifying_key()]),
                    denied: BTreeSet::from([n.caller.verifying_key()]),
                    ..Default::default()
                },
            },
        );
        assert!(!ledger.allows(
            n.provider.verifying_key(),
            Service::Files,
            n.caller.verifying_key(),
            &n.auth,
            150
        ));
    }

    #[test]
    fn an_ordinary_provider_can_issue_a_guest_for_its_own_service() {
        let n = Network::new();
        let mut ledger = ServiceLedger::default();
        let guest = SigningKey::generate();
        let token = *SigningKey::generate().as_bytes();
        let action = ServiceAction::InviteGuest {
            provider: n.provider.verifying_key(),
            service: Service::Files,
            token_hash: Hash::digest(token),
            created: 100,
            expires: 200,
        };
        assert!(
            ledger
                .author(n.anchor, &n.auth, &n.caller, action.clone())
                .is_err()
        );
        n.enable_guest_sharing(&mut ledger);
        let invitation = n.append(&mut ledger, &n.provider, action);
        assert!(
            ledger
                .redeem(invitation, &token, guest.verifying_key(), &n.auth, 150)
                .unwrap()
        );
        n.append(
            &mut ledger,
            &n.provider,
            ServiceAction::BindGuest {
                invitation,
                guest: guest.verifying_key(),
            },
        );
        assert!(ledger.guest_access(
            n.provider.verifying_key(),
            Service::Files,
            guest.verifying_key(),
            &n.auth,
            150
        ));
    }

    #[test]
    fn a_demoted_remote_author_cannot_use_old_heads_to_extend_the_current_rule() {
        let mut n = Network::new();
        let old_auth = n.auth.clone();
        let mut ledger = ServiceLedger::default();
        n.management(
            true,
            GroupAction::Demote {
                member: GroupMember::Individual(n.admin.verifying_key()),
                access: Access::read(),
            },
        );
        let restricted = n.append(
            &mut ledger,
            &n.provider,
            ServiceAction::SetRule {
                provider: n.provider.verifying_key(),
                service: Service::Files,
                previous: None,
                rule: ServiceRule {
                    members: false,
                    ..Default::default()
                },
            },
        );
        let stale = ledger.author(
            n.anchor,
            &old_auth,
            &n.admin,
            ServiceAction::SetRule {
                provider: n.provider.verifying_key(),
                service: Service::Files,
                previous: Some(restricted),
                rule: ServiceRule {
                    allowed: BTreeSet::from([n.caller.verifying_key()]),
                    ..Default::default()
                },
            },
        );
        if let Ok(record) = stale {
            assert!(
                ledger.merge(n.anchor, &n.auth, &[record]).is_err(),
                "lost remote authority must not reopen actual member access"
            );
        }
        assert!(!ledger.allows(
            n.provider.verifying_key(),
            Service::Files,
            n.caller.verifying_key(),
            &n.auth,
            150
        ));
    }

    #[test]
    fn current_role_loss_rejects_a_new_incoming_effect_even_if_the_previous_rule_predates_it() {
        let mut n = Network::new();
        let mut ledger = ServiceLedger::default();
        let restricted = n.append(
            &mut ledger,
            &n.provider,
            ServiceAction::SetRule {
                provider: n.provider.verifying_key(),
                service: Service::Files,
                previous: None,
                rule: ServiceRule {
                    members: false,
                    ..Default::default()
                },
            },
        );
        let old_auth = n.auth.clone();
        n.management(
            true,
            GroupAction::Demote {
                member: GroupMember::Individual(n.admin.verifying_key()),
                access: Access::read(),
            },
        );
        let stale = ledger
            .author(
                n.anchor,
                &old_auth,
                &n.admin,
                ServiceAction::SetRule {
                    provider: n.provider.verifying_key(),
                    service: Service::Files,
                    previous: Some(restricted),
                    rule: ServiceRule {
                        allowed: BTreeSet::from([n.caller.verifying_key()]),
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        assert!(
            ledger.merge(n.anchor, &n.auth, &[stale]).is_err(),
            "a retained signing snapshot does not restore current daily authority"
        );
        let replayed = ServiceLedger::replay(n.anchor, &n.auth, ledger.records()).unwrap();
        assert!(!replayed.allows(
            n.provider.verifying_key(),
            Service::Files,
            n.caller.verifying_key(),
            &n.auth,
            150
        ));
    }

    #[test]
    fn an_authorized_successor_can_carry_historical_service_dependencies_after_role_loss() {
        let mut n = Network::new();
        let mut ledger = ServiceLedger::default();
        let old = n.append(
            &mut ledger,
            &n.admin,
            ServiceAction::SetRule {
                provider: n.provider.verifying_key(),
                service: Service::Files,
                previous: None,
                rule: ServiceRule {
                    allowed: BTreeSet::from([n.caller.verifying_key()]),
                    ..Default::default()
                },
            },
        );
        n.management(
            true,
            GroupAction::Demote {
                member: GroupMember::Individual(n.admin.verifying_key()),
                access: Access::read(),
            },
        );
        let replayed = ServiceLedger::replay(n.anchor, &n.auth, ledger.records()).unwrap();
        assert!(replayed.allows(
            n.provider.verifying_key(),
            Service::Files,
            n.caller.verifying_key(),
            &n.auth,
            150
        ));
        n.append(
            &mut ledger,
            &n.provider,
            ServiceAction::SetRule {
                provider: n.provider.verifying_key(),
                service: Service::Files,
                previous: Some(old),
                rule: ServiceRule {
                    members: false,
                    ..Default::default()
                },
            },
        );
        let merged = ServiceLedger::default()
            .merge(n.anchor, &n.auth, ledger.records())
            .unwrap();
        assert!(!merged.allows(
            n.provider.verifying_key(),
            Service::Files,
            n.caller.verifying_key(),
            &n.auth,
            150
        ));
    }

    #[test]
    fn restoring_a_role_does_not_authorize_an_incoming_rule_signed_with_its_old_episode() {
        let mut n = Network::new();
        let mut ledger = ServiceLedger::default();
        let restricted = n.append(
            &mut ledger,
            &n.provider,
            ServiceAction::SetRule {
                provider: n.provider.verifying_key(),
                service: Service::Files,
                previous: None,
                rule: ServiceRule {
                    members: false,
                    ..Default::default()
                },
            },
        );
        let old_auth = n.auth.clone();
        n.management(
            true,
            GroupAction::Demote {
                member: GroupMember::Individual(n.admin.verifying_key()),
                access: Access::read(),
            },
        );
        n.management(
            true,
            GroupAction::Promote {
                member: GroupMember::Individual(n.admin.verifying_key()),
                access: Access::manage(),
            },
        );
        let old = ledger
            .author(
                n.anchor,
                &old_auth,
                &n.admin,
                ServiceAction::SetRule {
                    provider: n.provider.verifying_key(),
                    service: Service::Files,
                    previous: Some(restricted),
                    rule: ServiceRule {
                        allowed: BTreeSet::from([n.caller.verifying_key()]),
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        assert!(ledger.merge(n.anchor, &n.auth, &[old]).is_err());
        n.append(
            &mut ledger,
            &n.admin,
            ServiceAction::SetRule {
                provider: n.provider.verifying_key(),
                service: Service::Files,
                previous: Some(restricted),
                rule: ServiceRule {
                    allowed: BTreeSet::from([n.caller.verifying_key()]),
                    ..Default::default()
                },
            },
        );
        assert!(ledger.allows(
            n.provider.verifying_key(),
            Service::Files,
            n.caller.verifying_key(),
            &n.auth,
            150
        ));
    }

    #[test]
    fn stale_management_heads_cannot_bind_or_end_a_newer_guest_offer() {
        let mut n = Network::new();
        let old_auth = n.auth.clone();
        let mut ledger = ServiceLedger::default();
        n.management(
            true,
            GroupAction::Demote {
                member: GroupMember::Individual(n.admin.verifying_key()),
                access: Access::read(),
            },
        );
        n.management(
            true,
            GroupAction::Promote {
                member: GroupMember::Individual(n.admin.verifying_key()),
                access: Access::manage(),
            },
        );
        n.enable_guest_sharing(&mut ledger);
        let token = *SigningKey::generate().as_bytes();
        let invitation = n.append(
            &mut ledger,
            &n.admin,
            ServiceAction::InviteGuest {
                provider: n.provider.verifying_key(),
                service: Service::Files,
                token_hash: Hash::digest(token),
                created: 100,
                expires: 200,
            },
        );
        let guest = SigningKey::generate();
        assert!(
            ledger
                .author(
                    n.anchor,
                    &old_auth,
                    &n.admin,
                    ServiceAction::BindGuest {
                        invitation,
                        guest: guest.verifying_key()
                    }
                )
                .is_err()
        );
        n.append(
            &mut ledger,
            &n.admin,
            ServiceAction::BindGuest {
                invitation,
                guest: guest.verifying_key(),
            },
        );
        assert!(
            ledger
                .author(
                    n.anchor,
                    &old_auth,
                    &n.admin,
                    ServiceAction::EndGuest { invitation }
                )
                .is_err()
        );
        assert!(ledger.guest_access(
            n.provider.verifying_key(),
            Service::Files,
            guest.verifying_key(),
            &n.auth,
            150
        ));
        n.append(&mut ledger, &guest, ServiceAction::EndGuest { invitation });
        assert!(!ledger.guest_access(
            n.provider.verifying_key(),
            Service::Files,
            guest.verifying_key(),
            &n.auth,
            150
        ));
    }

    #[test]
    fn retained_service_history_does_not_block_a_valid_strong_remove_correction() {
        use crate::service_protocol::ServiceBundle;
        let mut n = Network::new();
        let common = n.auth.clone();
        let removed_provider = SigningKey::generate();
        n.management(
            false,
            GroupAction::Add {
                member: GroupMember::Individual(removed_provider.verifying_key()),
                access: Access::read(),
            },
        );
        let grant = n.auth.tips()[0];
        let mut ledger = ServiceLedger::default();
        n.append(
            &mut ledger,
            &removed_provider,
            ServiceAction::Declare {
                provider: removed_provider.verifying_key(),
                service: Service::Files,
                previous: None,
                capable: true,
                enabled: true,
            },
        );
        let retained = ServiceBundle {
            management: n
                .auth
                .headers()
                .iter()
                .cloned()
                .map(|header| (header, None))
                .collect(),
            services: ledger.records().to_vec(),
        };
        let demotion = Header::builder()
            .build(
                &n.root,
                ManagementExtension {
                    version: 1,
                    log_id: [93; 16],
                    group: GroupsExtensionArgs {
                        group_id: n.anchor.root,
                        dependencies: common.tips(),
                        action: GroupAction::Demote {
                            member: GroupMember::Individual(n.admin.verifying_key()),
                            access: Access::read(),
                        },
                    },
                },
            )
            .encode();
        let mut corrected = common;
        corrected.accept(&demotion).unwrap();
        let incoming = ServiceBundle {
            management: corrected
                .headers()
                .iter()
                .cloned()
                .map(|header| (header, None))
                .collect(),
            services: vec![],
        };
        let merged = retained.merged(n.anchor, &incoming).expect(
            "retained service declaration must not prevent receipt of the valid management correction",
        );
        let (auth, _) = merged.verify(n.anchor).unwrap();
        assert!(auth.filtered_operation(grant));
        assert!(
            !auth
                .nodes()
                .iter()
                .any(|(id, _)| *id == removed_provider.verifying_key())
        );
        assert!(
            !auth
                .nodes()
                .contains(&(n.admin.verifying_key(), Access::manage()))
        );
        // The obsolete declaration may also arrive for the first time with the
        // correction. Its rejection must not withhold verified management.
        let mut full = n.auth.clone();
        full.accept(&demotion).unwrap();
        let obsolete = ServiceBundle {
            management: full
                .headers()
                .iter()
                .cloned()
                .map(|header| (header, None))
                .collect(),
            services: retained.services.clone(),
        };
        let fresh = ServiceBundle {
            management: incoming.management,
            services: vec![],
        };
        let outcome = fresh.reconcile(n.anchor, &obsolete).unwrap();
        assert!(outcome.policy_error.is_some());
        let (auth, ledger) = outcome.bundle.verify(n.anchor).unwrap();
        assert!(auth.filtered_operation(grant));
        assert!(
            !auth
                .nodes()
                .iter()
                .any(|(id, _)| *id == removed_provider.verifying_key())
        );
        assert!(ledger.records().is_empty());
    }

    #[test]
    fn repeated_guest_end_records_are_idempotent_and_cannot_exhaust_ledger_capacity() {
        let n = Network::new();
        let guest = SigningKey::generate();
        let outsider = SigningKey::generate();
        let mut ledger = ServiceLedger::default();
        let (invitation, _) = n.invite(&mut ledger, &guest);
        let before_end = ledger.records().len();

        let first_end = ledger
            .author(
                n.anchor,
                &n.auth,
                &guest,
                ServiceAction::EndGuest { invitation },
            )
            .unwrap();
        ledger = ledger.merge(n.anchor, &n.auth, &[first_end]).unwrap();
        assert_eq!(ledger.records().len(), before_end + 1);
        assert!(
            ledger
                .guests()
                .iter()
                .find(|g| g.invitation == invitation)
                .unwrap()
                .ended
        );

        // Repeatedly signing distinct EndGuest records (different nonces/IDs)
        // for the already-ended invitation must never grow the ledger.
        for _ in 0..64 {
            let duplicate_end = ledger
                .author(
                    n.anchor,
                    &n.auth,
                    &guest,
                    ServiceAction::EndGuest { invitation },
                )
                .unwrap();
            ledger = ledger.merge(n.anchor, &n.auth, &[duplicate_end]).unwrap();
            assert_eq!(ledger.records().len(), before_end + 1);
        }

        // Unauthorized third parties are still rejected on an already-ended invitation.
        assert!(
            ledger
                .author(
                    n.anchor,
                    &n.auth,
                    &outsider,
                    ServiceAction::EndGuest { invitation },
                )
                .is_err()
        );

        // Ledger remains cleanly replayable and open for subsequent ACL/revocation updates.
        let replayed = ServiceLedger::replay(n.anchor, &n.auth, ledger.records()).unwrap();
        assert_eq!(replayed.records().len(), before_end + 1);
        assert!(replayed.guest_end_record(invitation).is_some());
        assert!(
            replayed
                .guests()
                .iter()
                .find(|g| g.invitation == invitation)
                .unwrap()
                .ended
        );

        let mut next = replayed;
        let previous = next
            .rule(n.provider.verifying_key(), Service::Files)
            .revision;
        n.append(
            &mut next,
            &n.provider,
            ServiceAction::SetRule {
                provider: n.provider.verifying_key(),
                service: Service::Files,
                previous,
                rule: ServiceRule {
                    members: false,
                    guests: false,
                    ..Default::default()
                },
            },
        );
        assert!(
            !next
                .rule(n.provider.verifying_key(), Service::Files)
                .rule
                .guests
        );
    }

    #[test]
    fn concurrent_guest_and_manager_end_records_converge_deterministically() {
        let mut n = Network::new();
        let guest = SigningKey::generate();
        let bystander = SigningKey::generate();
        let mut base = ServiceLedger::default();
        let (invitation, _) = n.invite(&mut base, &guest);

        // Guest authors exit at earlier management heads (covering BindGuest).
        let end_guest = base
            .author(
                n.anchor,
                &n.auth,
                &guest,
                ServiceAction::EndGuest { invitation },
            )
            .unwrap();

        // Management advances before the provider concurrently revokes the same invitation.
        n.management(
            true,
            GroupAction::Add {
                member: GroupMember::Individual(bystander.verifying_key()),
                access: Access::read(),
            },
        );
        let end_manager = base
            .author(
                n.anchor,
                &n.auth,
                &n.provider,
                ServiceAction::EndGuest { invitation },
            )
            .unwrap();
        assert_ne!(Hash::digest(&end_guest), Hash::digest(&end_manager));

        let replica_a = base.merge(n.anchor, &n.auth, &[end_guest.clone()]).unwrap();
        let replica_b = base
            .merge(n.anchor, &n.auth, &[end_manager.clone()])
            .unwrap();

        let converged_a = replica_a
            .merge(n.anchor, &n.auth, replica_b.records())
            .unwrap();
        let converged_b = replica_b
            .merge(n.anchor, &n.auth, replica_a.records())
            .unwrap();

        assert_eq!(converged_a.records(), converged_b.records());
        assert_eq!(converged_a.records().len(), base.records().len() + 1);
        let expected_id = [Hash::digest(&end_guest), Hash::digest(&end_manager)]
            .into_iter()
            .min_by_key(|id| *id.as_bytes())
            .unwrap();
        assert_eq!(
            Hash::digest(converged_a.guest_end_record(invitation).unwrap()),
            expected_id
        );
        let replayed = ServiceLedger::replay(n.anchor, &n.auth, converged_a.records()).unwrap();
        assert_eq!(replayed.records(), converged_a.records());
        assert!(
            replayed
                .guests()
                .iter()
                .find(|g| g.invitation == invitation)
                .unwrap()
                .ended
        );
    }

    #[test]
    fn reconcile_isolates_obsolete_or_invalid_service_records_while_committing_valid_acl_and_revocation()
     {
        use crate::service_protocol::ServiceBundle;

        let mut n = Network::new();
        let provider = n.provider.verifying_key();
        let caller = n.caller.verifying_key();
        let removed_provider = SigningKey::generate();
        let guest = SigningKey::generate();

        // Start with a shared active declaration, per-device ACL, and live bound guest.
        let mut base = ServiceLedger::default();
        n.append(
            &mut base,
            &n.provider,
            ServiceAction::Declare {
                provider,
                service: Service::Files,
                previous: None,
                capable: true,
                enabled: true,
            },
        );
        let open_rule = n.append(
            &mut base,
            &n.provider,
            ServiceAction::SetRule {
                provider,
                service: Service::Files,
                previous: None,
                rule: ServiceRule {
                    allowed: BTreeSet::from([caller]),
                    guests: true,
                    ..Default::default()
                },
            },
        );
        let invitation = n.append(
            &mut base,
            &n.provider,
            ServiceAction::InviteGuest {
                provider,
                service: Service::Files,
                token_hash: Hash::digest([7; 32]),
                created: 100,
                expires: 200,
            },
        );
        n.append(
            &mut base,
            &n.provider,
            ServiceAction::BindGuest {
                invitation,
                guest: guest.verifying_key(),
            },
        );
        assert!(base.allows(provider, Service::Files, caller, &n.auth, 150));
        assert!(base.allows(
            provider,
            Service::Files,
            guest.verifying_key(),
            &n.auth,
            150
        ));

        // Concurrent StrongRemove bubble: admin admits removed_provider while root demotes admin.
        let before_bubble = n.auth.tips();
        let grant_header = Header::builder().build(
            &n.admin,
            ManagementExtension {
                version: 1,
                log_id: [11; 16],
                group: GroupsExtensionArgs {
                    group_id: n.anchor.root,
                    dependencies: before_bubble.clone(),
                    action: GroupAction::Add {
                        member: GroupMember::Individual(removed_provider.verifying_key()),
                        access: Access::read(),
                    },
                },
            },
        );
        let demotion_header = Header::builder().build(
            &n.root,
            ManagementExtension {
                version: 1,
                log_id: [12; 16],
                group: GroupsExtensionArgs {
                    group_id: n.anchor.root,
                    dependencies: before_bubble,
                    action: GroupAction::Demote {
                        member: GroupMember::Individual(n.admin.verifying_key()),
                        access: Access::read(),
                    },
                },
            },
        );

        // Before seeing the demotion, removed_provider signs an obsolete declaration.
        let mut stale_auth = n.auth.clone();
        stale_auth.accept(&grant_header.encode()).unwrap();
        let obsolete_decl = ServiceLedger::default()
            .author(
                n.anchor,
                &stale_auth,
                &removed_provider,
                ServiceAction::Declare {
                    provider: removed_provider.verifying_key(),
                    service: Service::Files,
                    previous: None,
                    capable: true,
                    enabled: true,
                },
            )
            .unwrap();

        // After the StrongRemove correction, provider's guest and caller still
        // have access under `base`, and provider tightens ACL and revokes guest.
        n.auth.accept(&grant_header.encode()).unwrap();
        n.auth.accept(&demotion_header.encode()).unwrap();
        assert!(base.allows(provider, Service::Files, caller, &n.auth, 150));
        assert!(base.allows(
            provider,
            Service::Files,
            guest.verifying_key(),
            &n.auth,
            150
        ));
        let tighten_rule = base
            .author(
                n.anchor,
                &n.auth,
                &n.provider,
                ServiceAction::SetRule {
                    provider,
                    service: Service::Files,
                    previous: Some(open_rule),
                    rule: ServiceRule {
                        members: false,
                        guests: false,
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        let revoke_guest = base
            .author(
                n.anchor,
                &n.auth,
                &n.provider,
                ServiceAction::EndGuest { invitation },
            )
            .unwrap();

        let corrupt_record = b"not-a-signed-service-record".to_vec();
        let management: Vec<_> = n
            .auth
            .headers()
            .iter()
            .cloned()
            .map(|header| (header, None))
            .collect();
        let local = ServiceBundle {
            management: management.clone(),
            services: base.records().to_vec(),
        };
        let mut incoming_services = base.records().to_vec();
        incoming_services.push(obsolete_decl.clone());
        incoming_services.push(corrupt_record.clone());
        incoming_services.push(tighten_rule.clone());
        incoming_services.push(revoke_guest.clone());
        let incoming = ServiceBundle {
            management,
            services: incoming_services.clone(),
        };

        // Strict merge still rejects a mixed batch.
        assert!(base.merge(n.anchor, &n.auth, &incoming_services).is_err());

        // Reconcile isolates obsolete/corrupt records while committing the valid
        // ACL tightening and guest revocation.
        let outcome = local.reconcile(n.anchor, &incoming).unwrap();
        assert!(outcome.policy_error.is_some());
        let (auth, ledger) = outcome.bundle.verify(n.anchor).unwrap();
        assert!(!ledger.allows(provider, Service::Files, caller, &auth, 150));
        assert!(!ledger.allows(provider, Service::Files, guest.verifying_key(), &auth, 150));
        assert!(
            !ledger
                .rule(provider, Service::Files)
                .rule
                .allows_member(caller)
        );
        assert!(
            ledger
                .guests()
                .iter()
                .find(|g| g.invitation == invitation)
                .unwrap()
                .ended
        );
        assert!(
            ledger
                .declaration(removed_provider.verifying_key(), Service::Files)
                .is_none()
        );
        assert!(!ledger.records().contains(&obsolete_decl));
        assert!(!ledger.records().contains(&corrupt_record));
    }

    #[test]
    fn reconcile_same_stream_rejects_unverified_records_without_dropping_valid_rule_or_end() {
        let mut n = Network::new();
        let provider = n.provider.verifying_key();
        let guest = SigningKey::generate();
        let mut base = ServiceLedger::default();
        let (invitation, _) = n.invite(&mut base, &guest);

        let previous = base.rule(provider, Service::Files).revision;

        // Before demotion, admin authors a rule update and a guest revocation.
        let stale_rule = base
            .author(
                n.anchor,
                &n.auth,
                &n.admin,
                ServiceAction::SetRule {
                    provider,
                    service: Service::Files,
                    previous,
                    rule: ServiceRule {
                        allowed: BTreeSet::from([n.caller.verifying_key()]),
                        guests: true,
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        let stale_end = base
            .author(
                n.anchor,
                &n.auth,
                &n.admin,
                ServiceAction::EndGuest { invitation },
            )
            .unwrap();

        // Root demotes admin.
        n.management(
            true,
            GroupAction::Demote {
                member: GroupMember::Individual(n.admin.verifying_key()),
                access: Access::read(),
            },
        );

        // Provider authors a competing valid tightening rule and
        // a valid guest revocation after admin's demotion.
        let valid_rule = base
            .author(
                n.anchor,
                &n.auth,
                &n.provider,
                ServiceAction::SetRule {
                    provider,
                    service: Service::Files,
                    previous,
                    rule: ServiceRule {
                        members: false,
                        guests: false,
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        let valid_end = base
            .author(
                n.anchor,
                &n.auth,
                &n.provider,
                ServiceAction::EndGuest { invitation },
            )
            .unwrap();

        // Even when the demoted admin's records appear first in the same stream,
        // reconcile discards them and lands the provider's valid rule and revocation.
        let (converged, error) = base.reconcile(
            n.anchor,
            &n.auth,
            &[
                stale_rule.clone(),
                valid_rule.clone(),
                stale_end.clone(),
                valid_end.clone(),
            ],
        );
        assert!(error.is_some());
        assert_eq!(
            converged.rule(provider, Service::Files).revision,
            Some(Hash::digest(&valid_rule))
        );
        assert!(!converged.rule(provider, Service::Files).rule.guests);
        assert_eq!(
            Hash::digest(converged.guest_end_record(invitation).unwrap()),
            Hash::digest(&valid_end)
        );
        assert!(!converged.records().contains(&stale_rule));
        assert!(!converged.records().contains(&stale_end));
        assert!(ServiceLedger::replay(n.anchor, &n.auth, converged.records()).is_ok());
    }
}

mod guest_projection_tests {
    //! Public signed-ledger projection only. Fresh in-memory fixture identities;
    //! no transport, OS clipboard, old credentials, capsules or clock manipulation.
    use crate::{
        management_auth::{ManagementAuth, ManagementExtension, NetworkAnchor},
        service_policy::{self, Service, ServiceAccess, ServiceAction, ServiceLedger, ServiceRule},
    };
    use p2panda_auth::{
        Access, GroupsExtensionArgs,
        group::{GroupAction, GroupMember},
    };
    use p2panda_core::{Hash, Header, SigningKey, VerifyingKey};

    struct Fixture {
        issuer: SigningKey,
        other_provider: SigningKey,
        guest: SigningKey,
        anchor: NetworkAnchor,
        auth: ManagementAuth,
        ledger: ServiceLedger,
        observed: u64,
    }
    impl Fixture {
        fn new() -> Self {
            let root = SigningKey::generate();
            let issuer = SigningKey::generate();
            let other_provider = SigningKey::generate();
            let header = Header::builder().build(
                &root,
                ManagementExtension {
                    version: 1,
                    log_id: [0; 16],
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
                                    GroupMember::Individual(issuer.verifying_key()),
                                    Access::manage(),
                                ),
                            ],
                        },
                    },
                },
            );
            let anchor = NetworkAnchor {
                root: root.verifying_key(),
                genesis: header.hash(),
            };
            let mut auth = ManagementAuth::new(anchor);
            auth.accept(&header.encode()).unwrap();
            // Ordinary members are admitted through Add, not the creator's
            // administrator-only initial Create contract.
            let admitted = Header::builder().build(
                &issuer,
                ManagementExtension {
                    version: 1,
                    log_id: *SigningKey::generate()
                        .as_bytes()
                        .first_chunk::<16>()
                        .unwrap(),
                    group: GroupsExtensionArgs {
                        group_id: anchor.root,
                        dependencies: auth.tips(),
                        action: GroupAction::Add {
                            member: GroupMember::Individual(other_provider.verifying_key()),
                            access: Access::read(),
                        },
                    },
                },
            );
            auth.accept(&admitted.encode()).unwrap();
            Self {
                issuer,
                other_provider,
                guest: SigningKey::generate(),
                anchor,
                auth,
                ledger: ServiceLedger::default(),
                observed: service_policy::now(),
            }
        }
        fn append(&mut self, action: ServiceAction) -> Hash {
            let record = self
                .ledger
                .author(self.anchor, &self.auth, &self.issuer, action)
                .unwrap();
            let id = Hash::digest(&record);
            self.ledger = self
                .ledger
                .merge(self.anchor, &self.auth, &[record])
                .unwrap();
            id
        }
        fn grant(&mut self, provider: VerifyingKey, service: Service, expires: u64) -> Hash {
            let current = self.ledger.rule(provider, service);
            if !current.rule.guests {
                self.append(ServiceAction::SetRule {
                    provider,
                    service,
                    previous: current.revision,
                    rule: ServiceRule {
                        guests: true,
                        ..current.rule
                    },
                });
            }
            let token = *SigningKey::generate().as_bytes();
            let id = self.append(ServiceAction::InviteGuest {
                provider,
                service,
                token_hash: Hash::digest(token),
                created: self.observed - 120,
                expires,
            });
            self.append(ServiceAction::BindGuest {
                invitation: id,
                guest: self.guest.verifying_key(),
            });
            id
        }
        fn pairs(&self, local: VerifyingKey, service: Service) -> Vec<([u8; 32], u64)> {
            ServiceAccess {
                local,
                auth: self.auth.clone(),
                ledger: self.ledger.clone(),
            }
            .guest_pairs_for(service)
        }
        fn expect_both_roles(&self, service: Service, expires: Option<u64>) {
            let provider = self.issuer.verifying_key();
            let guest = self.guest.verifying_key();
            assert_eq!(
                self.pairs(provider, service),
                expires
                    .map(|deadline| vec![(*guest.as_bytes(), deadline)])
                    .unwrap_or_default()
            );
            assert_eq!(
                self.pairs(guest, service),
                expires
                    .map(|deadline| vec![(*provider.as_bytes(), deadline)])
                    .unwrap_or_default()
            );
        }
    }

    #[test]
    fn clipboard_short_grant_cannot_borrow_longer_files_deadline() {
        let mut fixture = Fixture::new();
        let provider = fixture.issuer.verifying_key();
        let short = fixture.observed + 120;
        let long = fixture.observed + 600;
        fixture.grant(provider, Service::Clipboard, short);
        fixture.grant(provider, Service::Files, long);
        fixture.expect_both_roles(Service::Clipboard, Some(short));
        fixture.expect_both_roles(Service::Files, Some(long));
    }

    #[test]
    fn files_short_grant_cannot_borrow_longer_clipboard_deadline() {
        let mut fixture = Fixture::new();
        let provider = fixture.issuer.verifying_key();
        let short = fixture.observed + 120;
        let long = fixture.observed + 600;
        fixture.grant(provider, Service::Files, short);
        fixture.grant(provider, Service::Clipboard, long);
        fixture.expect_both_roles(Service::Files, Some(short));
        fixture.expect_both_roles(Service::Clipboard, Some(long));
    }

    #[test]
    fn ended_longer_same_service_grant_cannot_extend_live_short_grant() {
        for service in [Service::Clipboard, Service::Files] {
            let mut fixture = Fixture::new();
            let provider = fixture.issuer.verifying_key();
            let short = fixture.observed + 120;
            let long = fixture.observed + 600;
            fixture.grant(provider, service, short);
            let ended = fixture.grant(provider, service, long);
            fixture.append(ServiceAction::EndGuest { invitation: ended });
            fixture.expect_both_roles(service, Some(short));
        }
    }

    #[test]
    fn independently_live_same_service_grants_keep_the_longest_exact_deadline() {
        for service in [Service::Clipboard, Service::Files] {
            let mut fixture = Fixture::new();
            let provider = fixture.issuer.verifying_key();
            fixture.grant(provider, service, fixture.observed + 120);
            let long = fixture.observed + 600;
            fixture.grant(provider, service, long);
            fixture.expect_both_roles(service, Some(long));
        }
    }

    #[test]
    fn ended_and_expired_grants_project_no_pair() {
        for service in [Service::Clipboard, Service::Files] {
            let mut fixture = Fixture::new();
            let provider = fixture.issuer.verifying_key();
            let ended = fixture.grant(provider, service, fixture.observed + 600);
            fixture.append(ServiceAction::EndGuest { invitation: ended });
            fixture.grant(provider, service, fixture.observed - 60);
            fixture.expect_both_roles(service, None);
        }
    }

    #[test]
    fn current_denial_filters_only_the_requested_service_and_unrelated_local_has_no_pair() {
        let mut fixture = Fixture::new();
        let provider = fixture.issuer.verifying_key();
        let deadline = fixture.observed + 120;
        fixture.grant(provider, Service::Clipboard, deadline);
        fixture.grant(provider, Service::Files, deadline);
        let current = fixture.ledger.rule(provider, Service::Clipboard);
        let mut rule = current.rule;
        rule.denied.insert(fixture.guest.verifying_key());
        fixture.append(ServiceAction::SetRule {
            provider,
            service: Service::Clipboard,
            previous: current.revision,
            rule,
        });
        fixture.expect_both_roles(Service::Clipboard, None);
        fixture.expect_both_roles(Service::Files, Some(deadline));
        assert!(
            fixture
                .pairs(fixture.other_provider.verifying_key(), Service::Files)
                .is_empty()
        );
    }

    #[test]
    fn different_providers_do_not_share_a_deadline_for_the_same_guest() {
        let mut fixture = Fixture::new();
        let provider = fixture.issuer.verifying_key();
        let other = fixture.other_provider.verifying_key();
        let short = fixture.observed + 120;
        let long = fixture.observed + 600;
        fixture.grant(provider, Service::Clipboard, short);
        fixture.grant(other, Service::Clipboard, long);
        let mut expected = vec![(*provider.as_bytes(), short), (*other.as_bytes(), long)];
        expected.sort();
        assert_eq!(
            fixture.pairs(fixture.guest.verifying_key(), Service::Clipboard),
            expected
        );
    }
}
