use std::{
    fs,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use clap::{CommandFactory, Parser};
use miocube_native::{
    local_api::{LocalApiConnectionContext, LocalApiServer},
    windows_service::{
        BinaryChannelKind, FrameKind, FrameReader, IpcFrame, WRITE_TIMEOUT,
        ipc::{write_binary_frame_with_timeout, write_json_frame_with_timeout},
    },
};
use miocube_types::{
    DigestId, NetworkId, NodeId, VerifyingKeyId,
    files::FileReceipt,
    host_ipc::{
        FileStateDto, FileTaskStatusDto, LocalApiAccessTier, LocalApiEnvelope, LocalApiErrorCode,
        LocalApiEvent, LocalApiHostMode, LocalApiRequest, LocalApiResponse, LocalApiServerMessage,
        LocalApiStreamSpec, MemberPingDto, StreamOpenMeta,
    },
    virtual_network::{
        OverlayProbeState, PeerVirtualIpDto, SubnetAcceptMode, SubnetOfferApproval, SubnetOfferDto,
        SubnetRouteBlockReason, SubnetRouteBlockerDto, SubnetRoutePreflightDto, SubnetRouteViewDto,
        SubnetRuleDto, VirtualIpRuleDto, VirtualNetworkAclSnapshotDto, VirtualNetworkPoolDto,
        VirtualNetworkProto, VirtualNetworkRuleEffect, VirtualNetworkSelectorDto,
        VirtualNetworkStatusDto,
    },
};
use tokio::io::{AsyncReadExt as _, DuplexStream};

pub(super) static SECRET_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

use crate::{
    Cli, Offer, Peer, acl_rule_request,
    cli::{
        Acl, Command, Endpoint, ForwardAction, OfferSelection, Protocol, RecoveryCard, Route,
        RouteMode, Switch,
    },
    dispatch_request,
    file_stream::{Upload, UploadTarget},
    offer_selection,
    output::{CliError, Exit, Output},
    parse_virtual_acl_rule, peer_selector, set_request,
};

pub(crate) struct Scratch(PathBuf);

impl Scratch {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let suffix = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("miocube-cli-tests-{}-{suffix}", std::process::id()));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("create test directory: {error}"),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn parse(line: &str) -> std::result::Result<Cli, clap::Error> {
    Cli::try_parse_from(std::iter::once("miocube").chain(line.split_whitespace()))
}

#[test]
fn command_tree_accepts_all_commands_and_global_json() {
    Cli::command().debug_assert();
    let cases = [
        "up",
        "down",
        "init --alias office",
        "join credential --precode --alias office",
        "pair --alias office",
        "pair --cancel",
        "set --alias office",
        "set --operator 1000",
        "set --clear-operator",
        "set --vnet on",
        "set --vnet off",
        "set --vnet-pool 100.64.0.0/10",
        "set --vnet-pool 100.64.0.0/10 --vnet-ula fd12:3456:789a::/48",
        "set --claim-vip 100.64.0.12 --claim-vip6 fd12:3456:789a::12",
        "set --claim-vip6 fd12:3456:789a::12",
        "set --vnet-claim-ipv4-salt 81",
        "set --vnet-claim-ipv6-salt 81",
        "set --vnet-claim-ipv4-salt 81 --vnet-claim-ipv6-salt 81",
        "invite",
        "invite --precode --uses 3 --ttl 900",
        "requests",
        "leave --yes",
        "reapply",
        "status",
        "peers",
        "ping office -c 2",
        "netcheck",
        "links",
        "links office --throughput",
        "logs --max-bytes 1024",
        "ssh office --workspace work",
        "serve list",
        "serve add 127.0.0.1:8080 --label web --allow office --allow guest",
        "serve remove 127.0.0.1:8080",
        "forward office 127.0.0.1:8080 127.0.0.1:80 --proto udp --bg",
        "forward ls",
        "forward rm forward-id",
        "file send office a.txt b.txt",
        "file recv task -o inbox",
        "file ls",
        "file approve task",
        "file reject task",
        "file cancel task",
        "file abandon task",
        "file resume task",
        "file resume task --source b.bin",
        "acl show",
        "acl service terminal on",
        "acl service terminal off",
        "acl peer office terminal deny",
        "acl vnet",
        "acl vnet --provider office",
        "acl vnet-set --rule allow:alice:tcp:22",
        "acl subnet-set --provider office --rule allow:alice:office:192.168.10.0/24:tcp:443",
        "route status",
        "route ls",
        "route list",
        "route advertise 192.168.10.0/24 --label office --route-id backup",
        "route advertise 192.168.10.0/24 --backup-for backup",
        "route withdraw office",
        "route withdraw office --provider alice",
        "route approve office",
        "route approve office --provider alice",
        "route accept office",
        "route accept office on --via6",
        "route accept office off",
        "route accept office --off",
        "route accept office --mode via6",
        "route accept office --provider alice",
        "route unaccept office",
        "backup export backup --passphrase-file pw",
        "backup import backup --passphrase-file pw",
        "recovery-card export recovery --paper-plaintext --confirm-plaintext-paper",
        "recovery-card export recovery --passphrase-file pw",
        "recovery-card verify recovery --passphrase-file -",
        "recovery-card ack",
        "admin role office administrator",
        "admin role office member",
        "admin remove office",
        "admin custody",
        "admin rotate",
        "admin rotate --trigger",
        "admin rotate --confirm 000102030405060708090a0b0c0d0e0f",
        "pair --current",
        "admin replace-export replacement --passphrase-file -",
        "admin replace-import replacement --passphrase-file pw",
        "admin replace-status",
        "admin replace-receipt receipt.json",
        "admin replace-finalize receipt.json",
    ];
    for case in cases {
        let parsed =
            parse(&format!("{case} --json")).unwrap_or_else(|error| panic!("{case}: {error}"));
        assert!(parsed.json, "{case}");
    }
    for case in [
        "--json forward ls",
        "forward --json ls",
        "forward ls --json",
    ] {
        let parsed = parse(case).unwrap_or_else(|error| panic!("{case}: {error}"));
        assert!(parsed.json);
        assert!(
            matches!(parsed.command, Command::Forward(args) if matches!(args.action, Some(ForwardAction::Ls)))
        );
    }
    #[cfg(unix)]
    {
        let cli = parse(
            "daemon --data-dir profiles/demo --socket /run/example.sock --operator-uid 1000 --json",
        )
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Daemon {
                operator_uid: Some(1000)
            }
        ));
        assert_eq!(
            cli.endpoint.data_dir.unwrap(),
            PathBuf::from("profiles/demo")
        );
        assert_eq!(
            cli.endpoint.socket.unwrap(),
            PathBuf::from("/run/example.sock")
        );
        assert!(cli.json);
    }
}

#[test]
fn admission_decisions_require_both_ids() {
    let applicant = "ab".repeat(32);
    let request_id = "0a".repeat(16);
    for command in ["approve", "reject"] {
        assert!(parse(&format!("{command} {request_id}")).is_err());
        assert!(parse(&format!("{command} {applicant}")).is_err());
        assert!(parse(&format!("{command} Laptop {request_id}")).is_err());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn admission_decisions_send_both_ids_in_one_local_api_request() {
    let scratch = Scratch::new();
    let socket = scratch.path().join("control.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let applicant = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c";
    let request_id = "0a".repeat(16);
    for command in ["approve", "reject"] {
        let cli = parse(&format!(
            "{command} {applicant} {request_id} --json --socket {}",
            socket.display()
        ))
        .unwrap();
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut out = Output::new(cli.json, &mut stdout, &mut stderr);
        let serve = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let envelope = read_envelope(&mut stream).await;
            assert_eq!(
                serde_json::to_value(&envelope.request).unwrap(),
                serde_json::json!({
                    "op": format!("{command}_request"),
                    "applicant": applicant,
                    "request_id": request_id,
                })
            );
            message(
                &mut stream,
                LocalApiServerMessage::Response {
                    request_id: envelope.request_id,
                    result: LocalApiResponse::Ok,
                },
            )
            .await;
        };
        let (exit, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(super::dispatch(cli, &mut out), serve)
        })
        .await
        .unwrap();
        assert_eq!(exit.unwrap(), 0);
    }
}

#[test]
fn important_flags_and_arguments_survive_parsing() {
    let ssh = parse("--json ssh peer -- ls -la --json").unwrap();
    assert!(ssh.json);
    assert!(matches!(ssh.command, Command::Ssh { peer, command, .. }
        if peer == "peer" && command == ["ls", "-la", "--json"]));
    let join = parse("join --precode token").unwrap();
    assert!(
        matches!(join.command, Command::Join { credential, precode: true, .. } if credential == "token")
    );
    let forward = parse("forward peer local remote --proto udp --bg").unwrap();
    assert!(
        matches!(forward.command, Command::Forward(args) if args.bg && matches!(args.proto, Some(Protocol::Udp)))
    );
    let card =
        parse("recovery-card export card --paper-plaintext --confirm-plaintext-paper").unwrap();
    assert!(matches!(
        card.command,
        Command::RecoveryCard(RecoveryCard::Export {
            paper_plaintext: true,
            confirm_plaintext_paper: true,
            ..
        })
    ));
    let set = parse("set --operator S-1-5-21-1").unwrap();
    assert!(
        matches!(set.command, Command::Set(args) if args.operator.as_deref() == Some("S-1-5-21-1"))
    );
    let endpoint = parse("status --pipe custom --service-name custom-service --socket /other.sock")
        .unwrap()
        .endpoint;
    assert_eq!(endpoint.pipe.as_deref(), Some("custom"));
    assert_eq!(endpoint.service_name.as_deref(), Some("custom-service"));
    assert_eq!(endpoint.socket.as_deref(), Some(Path::new("/other.sock")));
}

#[test]
fn malformed_or_incomplete_arguments_are_usage_errors() {
    for case in [
        "",
        "set",
        "set --alias office --operator 1000",
        "set --alias office --clear-operator",
        "set --operator 1000 --clear-operator",
        "set --alias office --vnet on",
        "set --alias office --vnet-pool 100.64.0.0/10",
        "set --operator 1000 --claim-vip 100.64.0.12",
        "set --clear-operator --claim-vip6 fd12:3456:789a::12",
        "set --vnet off --claim-vip6 fd12:3456:789a::12",
        "set --vnet-pool 100.64.0.0/10 --vnet on",
        "set --vnet-pool 100.64.0.0/10 --claim-vip 100.64.0.12",
        "set --vnet-ula fd12:3456:789a::/48",
        "set --alias office --vnet-ula fd12:3456:789a::/48",
        "set --operator 1000 --vnet-ula fd12:3456:789a::/48",
        "set --clear-operator --vnet-ula fd12:3456:789a::/48",
        "set --vnet on --vnet-ula fd12:3456:789a::/48",
        "set --claim-vip 100.64.0.12 --vnet-ula fd12:3456:789a::/48",
        "set --claim-vip6 fd12:3456:789a::12 --vnet-ula fd12:3456:789a::/48",
        "set --vnet-claim-ipv4-salt 1 --vnet-ula fd12:3456:789a::/48",
        "set --vnet-claim-ipv6-salt 1 --vnet-ula fd12:3456:789a::/48",
        "set --vnet enabled",
        "set --vnet-pool 100.64.0.0/33",
        "set --claim-vip 2001:db8::1",
        "set --vnet-claim-ipv4-salt 4294967296",
        "set --vnet-claim-ipv6-salt 1 --alias office",
        "set --vnet on --vnet-claim-ipv4-salt 1",
        "route advertise 192.168.10.0/33",
        "route revoke office",
        "route accept office on --off",
        "route accept office --mode automatic",
        "acl vnet-set --clear",
        "acl subnet-set",
        "acl vnet-set --rule allow:alice:tcp:22 --rule deny:bob:any",
        "join --precode",
        "pair --cancel --alias name",
        "pair --current --cancel",
        "pair --current --alias name",
        "admin rotate --confirm 0011",
        "admin rotate --confirm +00102030405060708090a0b0c0d0e0f",
        "admin rotate --trigger --confirm 000102030405060708090a0b0c0d0e0f",
        "forward",
        "forward office local",
        "forward rm",
        "forward office local remote --proto http",
        "invite --precode",
        "invite --ttl 300",
        "invite --guest --service files",
        "invite --guest --ttl 300",
        "invite --guest --precode",
        "recovery-card export card --paper-plaintext",
        "recovery-card export card --confirm-plaintext-paper",
        "recovery-card export card --paper-plaintext --confirm-plaintext-paper --passphrase-file pw",
        "ssh peer ls",
        "file send peer",
        "ping peer -c 0",
        "ping peer -c 11",
        "links --throughput",
    ] {
        match parse(case) {
            Ok(_) => panic!("accepted invalid case: {case}"),
            Err(error) => assert_eq!(error.exit_code(), Exit::Usage as i32, "{case}: {error}"),
        }
    }
}

#[tokio::test]
async fn set_builds_one_typed_request_per_edit() {
    let cases = [
        (
            "set --vnet on",
            serde_json::json!({"op":"set_virtual_network_enabled","enabled":true}),
        ),
        (
            "set --vnet off",
            serde_json::json!({"op":"set_virtual_network_enabled","enabled":false}),
        ),
        (
            "set --vnet-claim-ipv4-salt 0",
            serde_json::json!({"op":"claim_virtual_ip","ipv4_salt":0,"ipv6_salt":null}),
        ),
        (
            "set --vnet-claim-ipv4-salt 4294967295 --vnet-claim-ipv6-salt 4294967295",
            serde_json::json!({"op":"claim_virtual_ip","ipv4_salt":4294967295_u32,"ipv6_salt":4294967295_u32}),
        ),
        (
            "set --vnet-pool 100.64.0.0/10",
            serde_json::json!({"op":"set_virtual_network_pool","ipv4_cidr":"100.64.0.0/10","ipv6_ula_cidr":null}),
        ),
        (
            "set --vnet-pool 100.64.0.0/10 --vnet-ula=",
            serde_json::json!({"op":"set_virtual_network_pool","ipv4_cidr":"100.64.0.0/10","ipv6_ula_cidr":null}),
        ),
        (
            "set --vnet-pool 100.64.0.0/10 --vnet-ula fd12:3456:789a::/48",
            serde_json::json!({
                "op":"set_virtual_network_pool", "ipv4_cidr":"100.64.0.0/10",
                "ipv6_ula_cidr":"fd12:3456:789a::/48"
            }),
        ),
        (
            "set --alias office",
            serde_json::json!({"op":"set_config","edit":"set_alias","alias":"office"}),
        ),
        (
            "set --operator 1000",
            serde_json::json!({"op":"set_config","edit":"set_operator","operator":"1000"}),
        ),
        (
            "set --clear-operator",
            serde_json::json!({"op":"set_config","edit":"clear_operator"}),
        ),
    ];
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut out = Output::new(true, &mut stdout, &mut stderr);
    for (line, expected) in cases {
        let Cli {
            command: Command::Set(args),
            ..
        } = parse(line).unwrap()
        else {
            panic!("expected set for {line}");
        };
        let request = set_request(args, &mut out).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), expected);
    }

    let Cli {
        command: Command::Set(args),
        ..
    } = parse("set --claim-vip 100.64.0.12 --claim-vip6 fd12:3456:789a::12").unwrap()
    else {
        panic!("expected a parsed IP claim");
    };
    assert_eq!(args.claim_vip.unwrap().to_string(), "100.64.0.12");
    assert_eq!(args.claim_vip6.unwrap().to_string(), "fd12:3456:789a::12");
    let error = set_request(args, &mut out).unwrap_err();
    assert_eq!(error.exit, Exit::Usage);
    assert_eq!(
        error.to_string(),
        "claim by salt using --vnet-claim-ipv4-salt or --vnet-claim-ipv6-salt"
    );
    assert!(stdout.is_empty());
    let notice: serde_json::Value = serde_json::from_str(
        std::str::from_utf8(&stderr)
            .unwrap()
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(notice["event"], "notice");
    assert!(notice["message"].as_str().unwrap().contains("disconnect"));
}

#[test]
fn help_only_lists_supported_claim_and_provider_options() {
    let help = |args: &str| parse(args).err().unwrap().to_string();
    let set = help("set --help");
    assert!(!set.contains("--claim-vip"));
    assert!(set.contains("--vnet-claim-ipv4-salt"));
    assert!(!help("route accept --help").contains("--provider"));
    for command in ["route approve --help", "route withdraw --help"] {
        assert!(help(command).contains("--provider"));
    }
}

#[test]
fn subnet_route_arguments_keep_the_logical_route_and_mode() {
    assert!(matches!(
        parse("route status").unwrap().command,
        Command::Route(Route::Status)
    ));
    assert!(matches!(
        parse("route list").unwrap().command,
        Command::Route(Route::Ls)
    ));
    assert!(matches!(
        parse("route advertise 192.168.10.0/24 --label office --backup-for backup").unwrap().command,
        Command::Route(Route::Advertise { cidr, label: Some(label), backup_for: Some(backup_for), .. })
            if cidr.to_string() == "192.168.10.0/24" && label == "office" && backup_for == "backup"
    ));
    assert!(matches!(
        parse("route withdraw office --provider alice").unwrap().command,
        Command::Route(Route::Withdraw(OfferSelection { offer, provider: Some(provider) }))
            if offer == "office" && provider == "alice"
    ));
    assert!(matches!(
        parse("route accept office --mode via6").unwrap().command,
        Command::Route(Route::Accept { route_id, mode: Some(RouteMode::Via6), provider: None, .. })
            if route_id == "office"
    ));
    assert!(matches!(
        parse("route accept office on --via6").unwrap().command,
        Command::Route(Route::Accept {
            state: Some(Switch::On),
            via6: true,
            ..
        })
    ));
    assert!(matches!(
        parse("route accept office off").unwrap().command,
        Command::Route(Route::Accept {
            state: Some(Switch::Off),
            ..
        })
    ));
    assert!(matches!(
        parse("route accept office --off").unwrap().command,
        Command::Route(Route::Accept {
            state: None,
            off: true,
            ..
        })
    ));
    assert!(matches!(
        parse("route unaccept office").unwrap().command,
        Command::Route(Route::Unaccept { route_id }) if route_id == "office"
    ));
}

fn vnet_status_fixture() -> VirtualNetworkStatusDto {
    let alice = VerifyingKeyId::from_bytes([1; 32]);
    let bob = VerifyingKeyId::from_bytes([2; 32]);
    let make_offer = |id, provider, approval| SubnetOfferDto {
        offer_id: DigestId::from_bytes([id; 32]),
        provider,
        prefix: "192.168.10.0/24".into(),
        route_id: Some("office".into()),
        backup_for_route_id: None,
        site_id: None,
        priority: 100,
        label: None,
        approval,
        has_raw_approval: false,
        provider_online: true,
    };
    VirtualNetworkStatusDto {
        supported: false,
        unsupported_reason: Some("Driver unavailable".into()),
        enabled: true,
        running: false,
        interface_name: Some("mio0".into()),
        mtu: 1280,
        pool: VirtualNetworkPoolDto {
            ipv4_cidr: "100.64.0.0/10".into(),
            ipv6_ula_cidr: "fd12:3456:789a::/48".into(),
            is_custom: false,
        },
        local_ipv4: Some("100.64.0.1".into()),
        local_ipv6: Some("fd12:3456:789a::1".into()),
        local_conflict_unresolved: false,
        local_conflicts: Default::default(),
        peers: vec![
            PeerVirtualIpDto {
                peer: alice,
                alias: "alice".into(),
                ipv4: Some("100.64.0.2".into()),
                ipv6: Some("fd12:3456:789a::2".into()),
                conflict_unresolved: false,
                online: true,
            },
            PeerVirtualIpDto {
                peer: bob,
                alias: "bob".into(),
                ipv4: None,
                ipv6: None,
                conflict_unresolved: true,
                online: false,
            },
        ],
        routes: vec![SubnetRouteViewDto {
            route_id: "office".into(),
            site_id: 7,
            prefix: "192.168.10.0/24".into(),
            via6_prefix: "fd12:3456:789a:1:0:7::/96".into(),
            label: Some("Office".into()),
            primary_provider: None,
            active_provider: None,
            preferred_provider: None,
            offers: vec![
                make_offer(3, alice, SubnetOfferApproval::Pending),
                make_offer(4, bob, SubnetOfferApproval::Pending),
            ],
            local_accepted: false,
            accept_mode: None,
            installed: false,
            blocked_reason: Some(SubnetRouteBlockReason::NotApproved),
            overlapping_local_subnets: Vec::new(),
            bare_ipv4_preflight: SubnetRoutePreflightDto::Blocked {
                blockers: vec![SubnetRouteBlockerDto {
                    reason: SubnetRouteBlockReason::NotApproved,
                    conflicts: vec![],
                    detail: None,
                }],
            },
            via6_preflight: SubnetRoutePreflightDto::Blocked {
                blockers: vec![SubnetRouteBlockerDto {
                    reason: SubnetRouteBlockReason::NotApproved,
                    conflicts: vec![],
                    detail: None,
                }],
            },
        }],
        local_physical_subnets: Vec::new(),
        active_conntrack_flows: 0,
        active_snat_flows: 0,
        can_edit_pool: false,
        can_manage_routes: true,
        guarantees_physical_precedence: true,
        overlay_probe_state: OverlayProbeState::Checked,
        pool_overlay_warnings: Vec::new(),
        can_manage_local: true,
        can_manage_pool: false,
        can_approve_routes: false,
        can_edit_remote_acl: false,
    }
}

fn selected_offer(
    status: &VirtualNetworkStatusDto,
    offer: Offer,
    provider: Option<Peer>,
) -> Result<DigestId, LocalApiErrorCode> {
    let provider = provider
        .map(|selector| selector.resolve(status.peers.iter().map(|p| (p.peer, p.alias.as_str()))))
        .transpose()?;
    offer.resolve(
        provider,
        status.routes.iter().flat_map(|route| {
            route
                .offers
                .iter()
                .map(move |offer| miocube_types::host_ipc::SubnetOfferCandidate {
                    id: offer.offer_id,
                    route_id: offer.route_id.as_deref().unwrap_or(&route.route_id),
                    provider: offer.provider,
                    withdrawn: offer.approval == SubnetOfferApproval::Withdrawn,
                })
        }),
    )
}

#[test]
fn upload_preflight_caps_handles_and_rejects_replaced_sources() {
    use crate::file_stream::Selection;
    use miocube_types::host_ipc::LOCAL_API_MAX_FILE_BYTES;

    let dir = Scratch::new();
    let path = dir.path().join("file");
    let target = UploadTarget::Peer("bob");
    let mut pins = 0;
    let file = fs::File::create(&path).unwrap();
    file.set_len(LOCAL_API_MAX_FILE_BYTES).unwrap();
    assert!(Selection::check(&path, target, &mut pins).is_ok());
    file.set_len(LOCAL_API_MAX_FILE_BYTES + 1).unwrap();
    assert!(Selection::check(&path, target, &mut pins).is_err());
    assert!(Selection::check(&path, UploadTarget::Task("task"), &mut pins).is_err());
    drop(file);
    fs::write(&path, b"one").unwrap();
    let selected = Selection::check(&path, target, &mut pins).unwrap();
    fs::rename(&path, dir.path().join("old")).unwrap();
    fs::write(&path, b"two").unwrap();
    assert!(selected.reopen(target).is_err());
    let selected = Selection::check(&path, target, &mut pins).unwrap();
    fs::write(&path, b"longer").unwrap();
    assert!(selected.reopen(target).is_err());
}

#[test]
fn logical_route_and_exact_digest_share_one_provider_filter() {
    let mut status = vnet_status_fixture();
    let a = status.routes[0].offers[0].offer_id;
    let b = status.routes[0].offers[1].offer_id;
    status.routes[0].offers[1].route_id = Some(a.to_string());
    let select = |name: String, provider: Option<&str>| {
        let (offer, provider) = offer_selection(OfferSelection {
            offer: name,
            provider: provider.map(str::to_owned),
        })
        .unwrap();
        selected_offer(&status, offer, provider)
            .map_err(|code| CliError::remote(code, String::new()))
    };
    assert_eq!(select(a.to_string(), Some("bob")).unwrap(), b);
    assert_eq!(select(a.to_string(), Some("alice")).unwrap(), a);
    assert_eq!(
        select(a.to_string(), None).unwrap_err().exit,
        Exit::AmbiguousPeer
    );
    assert_eq!(
        select(a.to_string(), Some("unknown")).unwrap_err().exit,
        Exit::Failed
    );
    assert_eq!(
        select(format!("offer:{a}"), Some("bob")).unwrap_err().exit,
        Exit::Failed
    );
    assert_eq!(select(format!("offer:{a}"), None).unwrap(), a);
    assert_eq!(select(b.to_string(), None).unwrap(), b);

    let alice = status.peers[0].peer;
    status.routes[0].offers[1].provider = alice;
    let bare = || Offer::Bare(a.to_string());
    let by_alice = || Some(Peer::Key(alice));
    assert_eq!(
        selected_offer(&status, bare(), by_alice()),
        Err(LocalApiErrorCode::AmbiguousPeer)
    );
    status.routes[0].offers[0].approval = SubnetOfferApproval::Withdrawn;
    assert_eq!(selected_offer(&status, bare(), by_alice()), Ok(b));
}

#[cfg(unix)]
#[tokio::test]
async fn alias_acl_edit_and_route_reads_send_only_the_requested_rpc() {
    let dir = Scratch::new();
    let socket = dir.path().join("control.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let revision = DigestId::from_bytes([7; 32]);
    for (index, command) in [
        "acl vnet-set --provider alice --rule allow:bob:tcp:22".into(),
        "route ls".into(),
        format!("route conflicts office --reason remote_overlap --revision {revision} --offset 8"),
    ]
    .into_iter()
    .enumerate()
    {
        let cli = parse(&format!("{command} --socket {}", socket.display())).unwrap();
        let serve = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let env = read_envelope(&mut stream).await;
            match (index, env.request) {
                (
                    0,
                    LocalApiRequest::SetVirtualIpRuleBy {
                        provider: Some(Peer::Alias(provider)),
                        peer: Peer::Alias(peer),
                        ..
                    },
                ) => assert!(provider == "alice" && peer == "bob"),
                (1, LocalApiRequest::SubnetRoutes) => {}
                (2, LocalApiRequest::SubnetConflicts { query }) => {
                    assert_eq!(query.revision, revision);
                    assert_eq!(query.offset, 8);
                    assert_eq!(query.reason, SubnetRouteBlockReason::RemoteOverlap);
                }
                (_, other) => panic!("unexpected RPC: {other:?}"),
            }
            message(
                &mut stream,
                LocalApiServerMessage::Response {
                    request_id: env.request_id,
                    result: LocalApiResponse::Ok,
                },
            )
            .await;
            assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
        };
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut out = Output::new(false, &mut stdout, &mut stderr);
        let (exit, ()) = tokio::join!(super::dispatch(cli, &mut out), serve);
        assert_eq!(exit.unwrap(), 0);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn omitted_ula_sends_one_write_without_a_status_query() {
    let scratch = Scratch::new();
    let socket = scratch.path().join("control.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let cli = parse(&format!(
        "set --vnet-pool 10.1.0.0/16 --socket {}",
        socket.display()
    ))
    .unwrap();
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut out = Output::new(false, &mut stdout, &mut stderr);
    let serve = async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        drop(listener);
        let env = read_envelope(&mut stream).await;
        assert!(
            matches!(&env.request, LocalApiRequest::SetVirtualNetworkPool { ipv4_cidr, ula_prefix: None } if ipv4_cidr == "10.1.0.0/16")
        );
        message(
            &mut stream,
            LocalApiServerMessage::Response {
                request_id: env.request_id,
                result: LocalApiResponse::Ok,
            },
        )
        .await;
    };
    let (exit, ()) = tokio::join!(super::dispatch(cli, &mut out), serve);
    assert_eq!(exit.unwrap(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn offer_selection_writes_only_the_selected_digest() {
    let scratch = Scratch::new();
    let socket = scratch.path().join("control.sock");
    let mut status = vnet_status_fixture();
    let a = status.routes[0].offers[0].offer_id;
    let b = status.routes[0].offers[1].offer_id;
    status.routes[0].offers[1].route_id = Some(a.to_string());
    for (command, expected, selectors, error) in [
        (
            format!("route approve {a} --provider bob"),
            Some(b),
            1,
            None,
        ),
        (
            format!("route withdraw {a} --provider bob"),
            Some(b),
            1,
            None,
        ),
        (format!("route approve offer:{a}"), Some(a), 0, None),
        (
            format!("route approve {a}"),
            None,
            1,
            Some((5, "ambiguous_peer")),
        ),
        (
            "route approve no-such-site --provider bob".into(),
            None,
            1,
            Some((1, "not_found")),
        ),
        (
            format!("route withdraw {a} --provider unknown"),
            None,
            1,
            Some((1, "not_found")),
        ),
        (
            format!("route approve offer:{a} --provider bob"),
            None,
            1,
            Some((1, "not_found")),
        ),
        (
            "route accept office off --via6".into(),
            None,
            0,
            Some((2, "usage")),
        ),
        (
            "route accept office --off --via6".into(),
            None,
            0,
            Some((2, "usage")),
        ),
        (
            "route accept office off --mode via6".into(),
            None,
            0,
            Some((2, "usage")),
        ),
        (
            "route accept office --off --mode via6".into(),
            None,
            0,
            Some((2, "usage")),
        ),
    ] {
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut out = Output::new(true, &mut stdout, &mut stderr);
        let mut writes = Vec::new();
        let mut resolved = 0;
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let mut replacement = None;
        let cli = parse(&format!("{command} --socket {} --json", socket.display())).unwrap();
        let serve = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            loop {
                let env = read_envelope(&mut stream).await;
                let result = match env.request {
                    LocalApiRequest::ApproveSubnetRouteBy {
                        offer, provider, ..
                    }
                    | LocalApiRequest::WithdrawSubnetRouteBy { offer, provider } => {
                        resolved += 1;
                        fs::remove_file(&socket).unwrap();
                        replacement = Some(tokio::net::UnixListener::bind(&socket).unwrap());
                        match selected_offer(&status, offer, provider) {
                            Ok(digest) => {
                                writes.push(digest);
                                LocalApiResponse::Ok
                            }
                            Err(code) => LocalApiResponse::Error {
                                code,
                                message: "route selection failed".into(),
                            },
                        }
                    }
                    LocalApiRequest::ApproveSubnetRoute { offer_id, .. }
                        if command.starts_with("route approve") =>
                    {
                        writes.push(offer_id);
                        LocalApiResponse::SubnetRouteApproved {
                            route_id: "office".into(),
                            site_id: 7,
                        }
                    }
                    LocalApiRequest::WithdrawSubnetRoute { offer_id }
                        if command.starts_with("route withdraw") =>
                    {
                        writes.push(offer_id);
                        LocalApiResponse::Ok
                    }
                    other => panic!("unexpected write: {other:?}"),
                };
                message(
                    &mut stream,
                    LocalApiServerMessage::Response {
                        request_id: env.request_id,
                        result,
                    },
                )
                .await;
            }
        };
        let result = tokio::select! {
            result = super::dispatch(cli, &mut out) => result,
            () = serve => unreachable!(),
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("stalled: {command}"),
        };
        if let Some((exit, code)) = error {
            let err = result.unwrap_err();
            assert_eq!(err.exit as i32, exit, "{command}");
            out.error(&err);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&stderr).unwrap()["code"],
                code
            );
        } else {
            assert_eq!(result.unwrap(), 0, "{command}");
        }
        fs::remove_file(&socket).unwrap();
        assert_eq!(resolved, selectors, "{command}");
        if let Some(other) = replacement {
            assert!(
                tokio::time::timeout(Duration::from_millis(10), other.accept())
                    .await
                    .is_err()
            );
        }
        assert_eq!(
            writes,
            expected.into_iter().collect::<Vec<_>>(),
            "{command}"
        );
    }
}

#[test]
fn virtual_acl_rules_build_single_selector_requests() {
    let provider = VerifyingKeyId::from_bytes([1; 32]);
    let peer = VerifyingKeyId::from_bytes([2; 32]);
    let status = vnet_status_fixture();
    let resolve =
        |name| peer_selector(name).resolve(status.peers.iter().map(|p| (p.peer, p.alias.as_str())));
    assert_eq!(resolve("alice").unwrap(), provider);
    assert_eq!(resolve("bob").unwrap(), peer);
    assert_eq!(
        peer_selector("bob").resolve([(peer, "bob"), (peer, "bob")]),
        Err(LocalApiErrorCode::AmbiguousPeer)
    );
    assert!(matches!(
        parse("acl vnet --provider alice").unwrap().command, Command::Acl(Acl::Vnet { provider: Some(alias) })
            if alias == "alice"
    ));

    let Command::Acl(Acl::VnetSet { target, rule }) =
        parse(&format!("acl vnet-set --rule allow:{peer}:tcp:22"))
            .unwrap()
            .command
    else {
        panic!("expected virtual IP rule");
    };
    let request = acl_rule_request(target, &rule, false).unwrap();
    assert!(matches!(&request, LocalApiRequest::SetVirtualIpRule {
        provider: None,
        peer: actual,
        selector: VirtualNetworkSelectorDto {
            proto: Some(VirtualNetworkProto::Tcp), port_start: Some(22), port_end: Some(22)
        },
        effect: Some(VirtualNetworkRuleEffect::Allow),
    } if *actual == peer));

    let Command::Acl(Acl::SubnetSet { target, rule }) =
        parse(&format!("acl subnet-set --provider {provider} --rule deny:{peer}:office:192.168.10.0/24:udp:443-444 --clear"))
            .unwrap().command
    else {
        panic!("expected subnet rule");
    };
    let request = acl_rule_request(target, &rule, true).unwrap();
    assert!(matches!(&request, LocalApiRequest::SetSubnetRule {
        provider: Some(actual_provider), peer: actual_peer, route_id, sub_prefix: Some(prefix),
        selector: VirtualNetworkSelectorDto {
            proto: Some(VirtualNetworkProto::Udp), port_start: Some(443), port_end: Some(444)
        },
        effect: None,
    } if *actual_provider == provider && *actual_peer == peer && route_id == "office" && prefix == "192.168.10.0/24"));

    let rule = parse_virtual_acl_rule("deny:bob:office:any:any", true).unwrap();
    assert_eq!(rule.subnet, Some(("office", None)));
    assert_eq!(rule.selector.proto, None);
    assert_eq!(rule.effect, VirtualNetworkRuleEffect::Deny);
    let rule = parse_virtual_acl_rule("allow:alice:icmp", false).unwrap();
    assert_eq!(rule.selector.proto, Some(VirtualNetworkProto::Icmp));
    assert_eq!(rule.selector.port_start, None);
}

#[test]
fn invalid_virtual_acl_rules_report_usage_errors_before_lookup() {
    for (subnet, spec) in [
        (false, "permit:alice:tcp:22"),
        (false, "allow::tcp:22"),
        (false, "allow:all:icmp"),
        (false, "allow:alice:quic"),
        (false, "allow:alice:icmp:22"),
        (false, "allow:alice:any:22"),
        (false, "allow:alice:tcp:0"),
        (false, "allow:alice:tcp:65536"),
        (false, "allow:alice:tcp:443-80"),
        (false, "allow:alice:tcp:80-"),
        (false, "allow:alice:tcp:80:90"),
        (true, "allow:alice::any:tcp"),
        (true, "allow:alice:office:192.168.10.1:tcp"),
        (true, "deny:alice:office"),
        (true, "allow:all:office:any:tcp"),
    ] {
        let Err(error) = parse_virtual_acl_rule(spec, subnet) else {
            panic!("accepted invalid rule: {spec}");
        };
        assert_eq!(error.exit, Exit::Usage, "{spec}: {error}");
    }
}

#[tokio::test]
async fn route_accept_displays_reconciled_state_from_the_rpc_response() {
    for (enabled, via6, blocked, ipv6_overlap) in [
        (true, false, true, false),
        (true, false, true, true),
        (true, true, false, false),
        (false, false, false, false),
    ] {
        for json in [false, true] {
            let (mut client, mut daemon) = tokio::io::duplex(8192);
            let mut route = vnet_status_fixture().routes.remove(0);
            route.local_accepted = enabled;
            route.installed = via6;
            route.bare_ipv4_preflight = SubnetRoutePreflightDto::Available;
            route.via6_preflight = SubnetRoutePreflightDto::Available;
            if blocked {
                route.bare_ipv4_preflight.block(
                    SubnetRouteBlockReason::PhysicalPrecedenceUnavailable,
                    vec![],
                );
            }
            if ipv6_overlap {
                route.via6_preflight.block(
                    SubnetRouteBlockReason::LocalOverlap,
                    vec!["fd12:3456:789a::/48".into()],
                );
            }
            route.accept_mode = enabled.then_some(if via6 {
                SubnetAcceptMode::Via6
            } else {
                SubnetAcceptMode::BareIpv4
            });
            route.blocked_reason =
                blocked.then_some(SubnetRouteBlockReason::PhysicalPrecedenceUnavailable);
            let request = LocalApiRequest::AcceptSubnetRoute {
                route_id: route.route_id.clone(),
                enabled,
                via6,
            };
            let serve = async {
                let env = read_envelope(&mut daemon).await;
                assert!(
                    matches!(env.request, LocalApiRequest::AcceptSubnetRoute { enabled: e, via6: v, .. } if (e, v) == (enabled, via6))
                );
                message(
                    &mut daemon,
                    LocalApiServerMessage::Response {
                        request_id: env.request_id,
                        result: LocalApiResponse::SubnetRouteAcceptance { route },
                    },
                )
                .await;
            };
            let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
            let mut out = Output::new(json, &mut stdout, &mut stderr);
            let (result, ()) =
                tokio::join!(dispatch_request(&mut client, request, &mut out), serve);
            assert_eq!(result.unwrap(), Exit::Ok);
            if json {
                let value: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
                assert_eq!(value["route"]["local_accepted"], enabled);
                assert_eq!(value["route"]["installed"], via6);
                assert_eq!(
                    value["route"]["blocked_reason"].as_str(),
                    blocked.then_some("physical_precedence_unavailable")
                );
            } else {
                let text = String::from_utf8(stdout).unwrap();
                assert!(text.contains(&format!(
                    "local_accepted={enabled} installed={via6} blocked_reason="
                )));
                assert_eq!(text.contains("physical_precedence_unavailable"), blocked);
                assert_eq!(text.contains("--via6"), blocked && !ipv6_overlap);
                assert_eq!(
                    text.contains("local_overlap (fd12:3456:789a::/48)"),
                    ipv6_overlap
                );
                assert_eq!(text.contains("cancelled"), !enabled);
            }
        }
    }
}

#[test]
fn approval_conflict_exposes_only_permitted_actions_and_saved_consent() {
    let mut status = vnet_status_fixture();
    let route = &mut status.routes[0];
    route.blocked_reason = Some(SubnetRouteBlockReason::ApprovalConflict);
    route.accept_mode = Some(SubnetAcceptMode::Via6);
    for offer in &mut route.offers {
        offer.approval = SubnetOfferApproval::Conflicted;
        offer.has_raw_approval = true;
    }
    for preflight in [&mut route.bare_ipv4_preflight, &mut route.via6_preflight] {
        *preflight = SubnetRoutePreflightDto::Available;
        preflight.block(SubnetRouteBlockReason::ApprovalConflict, vec![]);
    }
    for admin in [false, true] {
        status.can_approve_routes = admin;
        let mut bytes = vec![];
        Output::new(false, &mut bytes, &mut vec![])
            .response(
                &LocalApiResponse::VirtualNetworkStatus {
                    status: status.clone(),
                },
                false,
            )
            .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("blocked(approval-conflict)"));
        assert!(text.contains("route unaccept office"));
        assert_eq!(text.matches("conflicted").count(), 2);
        assert_eq!(text.matches("revoke").count(), if admin { 2 } else { 0 });
        assert!(!text.contains("revoked"));
    }
}

#[test]
fn overlay_probe_failure_and_pool_warnings_are_visible_in_both_formats() {
    let mut status = vnet_status_fixture();
    status.overlay_probe_state = OverlayProbeState::Unavailable {
        reason: "interface scan failed".into(),
    };
    status.pool_overlay_warnings =
        vec!["enabled: wg0 overlaps 100.64.0.0/10; change the pool".into()];
    let response = LocalApiResponse::VirtualNetworkStatus { status };
    for json in [false, true] {
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        Output::new(json, &mut stdout, &mut stderr)
            .response(&response, false)
            .unwrap();
        if json {
            let value: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
            let status = &value["network_status"];
            assert_eq!(
                status["overlay_probe_state"],
                serde_json::json!({"state":"unavailable","reason":"interface scan failed"})
            );
            assert_eq!(
                status["pool_overlay_warnings"][0],
                "enabled: wg0 overlaps 100.64.0.0/10; change the pool"
            );
        } else {
            let text = String::from_utf8(stdout).unwrap();
            assert!(text.contains("Overlay probe: unavailable (interface scan failed)"));
            assert!(
                text.contains("Pool warning: enabled: wg0 overlaps 100.64.0.0/10; change the pool")
            );
        }
    }
}

#[tokio::test]
async fn dense_route_overview_and_full_conflict_page_leave_control_usable() {
    use LocalApiRequest as Request;
    use LocalApiResponse as Reply;
    use miocube_types::virtual_network::{SUBNET_CONFLICT_PAGE_BYTES, SubnetConflictQuery};

    let mut status = vnet_status_fixture();
    let revision = DigestId::from_bytes([6; 32]);
    let reason = SubnetRouteBlockReason::RemoteOverlap;
    let mut route = status.routes.pop().unwrap();
    route.bare_ipv4_preflight = SubnetRoutePreflightDto::Available;
    route
        .bare_ipv4_preflight
        .block_summary(reason, revision, 2047);
    route.blocked_reason = Some(reason);
    for id in 0..2048 {
        route.route_id = format!("{id:064}");
        status.routes.push(route.clone());
    }
    let query = SubnetConflictQuery {
        route_id: status.routes[0].route_id.clone(),
        revision,
        mode: SubnetAcceptMode::BareIpv4,
        reason,
        offset: 0,
    };
    let conflicts: Vec<_> = (1..2048).map(|id| format!("{id:064}")).collect();
    let page = query
        .page(revision, conflicts.iter().map(String::as_str))
        .unwrap();
    assert_eq!(page.next_offset, Some(page.conflicts.len()));
    let len = serde_json::to_vec(&page).unwrap().len();
    assert!((SUBNET_CONFLICT_PAGE_BYTES - 256..=SUBNET_CONFLICT_PAGE_BYTES).contains(&len));
    let (mut client, mut daemon) = tokio::io::duplex(8192);
    let serve = async {
        for result in [
            Reply::VirtualNetworkStatus { status },
            Reply::SubnetConflicts { page },
            Reply::Pong { seq: 42 },
        ] {
            let env = read_envelope(&mut daemon).await;
            message(
                &mut daemon,
                LocalApiServerMessage::Response {
                    request_id: env.request_id,
                    result,
                },
            )
            .await;
        }
    };
    let read = async {
        use crate::transport::call;
        let reply = call(&mut client, Request::VirtualNetworkStatus, |_| Ok(()))
            .await
            .unwrap();
        assert!(
            matches!(reply, Reply::VirtualNetworkStatus { status } if status.routes.len() == 2048)
        );
        let reply = call(&mut client, Request::SubnetConflicts { query }, |_| Ok(()))
            .await
            .unwrap();
        let Reply::SubnetConflicts { page } = reply else {
            panic!("expected conflict page")
        };
        assert_eq!(page.conflicts, conflicts[..page.next_offset.unwrap()]);
        let reply = call(&mut client, Request::Ping { seq: 42 }, |_| Ok(()))
            .await
            .unwrap();
        assert!(matches!(reply, Reply::Pong { seq: 42 }));
    };
    tokio::join!(serve, read);
}

#[test]
fn long_conflicts_are_escaped_once_without_widening_other_rows() {
    let mut status = vnet_status_fixture();
    let mut wide = status.routes.pop().unwrap();
    let mut narrow = wide.clone();
    narrow.bare_ipv4_preflight = SubnetRoutePreflightDto::Available;
    let mut ids: Vec<_> = (0..512).map(|id| format!("{id:064}")).collect();
    ids.push("line\nbreak".into());
    wide.bare_ipv4_preflight
        .block(SubnetRouteBlockReason::RemoteOverlap, ids);
    status.routes.push(wide);
    status.routes.extend(std::iter::repeat_n(narrow, 512));
    let mut text = Vec::new();
    Output::new(false, &mut text, &mut Vec::new())
        .subnet_routes(&status.routes)
        .unwrap();
    assert!(text.len() < 512 * 1024);
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains(&format!("{:064}", 511)));
    assert!(text.contains("513 conflicts"));
    assert!(!text.contains("line\nbreak"));
}

#[test]
fn virtual_network_outputs_show_routes_and_acl_without_changing_the_wire_shape() {
    let mut status = vnet_status_fixture();
    let mut blocked = status.routes[0].clone();
    blocked.route_id = "overlap".into();
    blocked.local_accepted = true;
    blocked.accept_mode = Some(SubnetAcceptMode::BareIpv4);
    blocked.blocked_reason = Some(SubnetRouteBlockReason::LocalOverlap);
    blocked.bare_ipv4_preflight = SubnetRoutePreflightDto::Available;
    blocked.bare_ipv4_preflight.block(
        SubnetRouteBlockReason::LocalOverlap,
        vec!["192.168.10.0/24".into()],
    );
    blocked.via6_preflight = SubnetRoutePreflightDto::Available;
    let mut active = blocked.clone();
    active.route_id = "connected".into();
    active.accept_mode = Some(SubnetAcceptMode::Via6);
    active.primary_provider = Some(status.peers[0].peer);
    active.active_provider = Some(status.peers[1].peer);
    active.installed = true;
    active.blocked_reason = None;
    let mut withdrawn = status.routes[0].clone();
    withdrawn.route_id = "old".into();
    for offer in &mut withdrawn.offers {
        offer.approval = SubnetOfferApproval::Withdrawn;
    }
    status.routes.extend([blocked, active, withdrawn]);
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    Output::new(false, &mut stdout, &mut stderr)
        .subnet_routes(&status.routes)
        .unwrap();
    let rows = String::from_utf8(std::mem::take(&mut stdout)).unwrap();
    let mut lines = rows.lines();
    assert!(lines.next().unwrap().contains("4VIA6 PREFIX"));
    assert!(lines.next().unwrap().contains("pending-approval"));
    let overlap = lines.next().unwrap();
    assert!(
        overlap.contains("blocked(local-overlap)")
            && overlap.contains("local_overlap (192.168.10.0/24)")
            && overlap.contains("available")
    );
    let active = lines.next().unwrap();
    assert!(active.contains("via6") && active.contains("active"));
    assert!(active.contains(&status.peers[0].peer.to_string()));
    assert!(active.contains(&status.peers[1].peer.to_string()));
    assert!(lines.next().unwrap().contains("withdrawn"));
    Output::new(true, &mut stdout, &mut stderr)
        .subnet_routes(&status.routes)
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&std::mem::take(&mut stdout)).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"status":"subnet_routes","routes":status.routes})
    );

    let vnet = LocalApiResponse::VirtualNetworkStatus { status };
    Output::new(false, &mut stdout, &mut stderr)
        .response(&vnet, false)
        .unwrap();
    let human = String::from_utf8(std::mem::take(&mut stdout)).unwrap();
    for fragment in [
        "Enabled: true",
        "Supported: false",
        "Driver unavailable",
        "mio0",
        "1280",
        "100.64.0.1",
        "fd12:3456:789a::1",
        "100.64.0.0/10",
        "Guarantees physical route precedence: yes",
        "alice",
        "100.64.0.2",
        "Overlay probe: checked",
        "Subnet routes:",
        "Subnet offers:",
    ] {
        assert!(human.contains(fragment), "missing {fragment}: {human}");
    }
    Output::new(true, &mut stdout, &mut stderr)
        .response(&vnet, false)
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&std::mem::take(&mut stdout)).unwrap();
    assert_eq!(json["status"], "virtual_network_status");
    assert_eq!(json["network_status"]["routes"][0]["route_id"], "office");
    assert_eq!(
        json["network_status"]["pool"]["ipv6_ula_cidr"],
        "fd12:3456:789a::/48"
    );

    let provider = VerifyingKeyId::from_bytes([1; 32]);
    let peer = VerifyingKeyId::from_bytes([2; 32]);
    let selector = VirtualNetworkSelectorDto {
        proto: Some(VirtualNetworkProto::Tcp),
        port_start: Some(443),
        port_end: Some(444),
    };
    let acl = LocalApiResponse::VirtualNetworkAcl {
        snapshot: VirtualNetworkAclSnapshotDto {
            provider,
            virtual_ip_rules: vec![VirtualIpRuleDto {
                provider,
                peer,
                selector: selector.clone(),
                effect: VirtualNetworkRuleEffect::Allow,
            }],
            subnet_rules: vec![SubnetRuleDto {
                provider,
                peer,
                route_id: "office".into(),
                sub_prefix: Some("192.168.10.0/24".into()),
                selector,
                effect: VirtualNetworkRuleEffect::Deny,
            }],
        },
    };
    Output::new(false, &mut stdout, &mut stderr)
        .response(&acl, false)
        .unwrap();
    let human = String::from_utf8(std::mem::take(&mut stdout)).unwrap();
    let (vip, subnet) = human.split_once("L3 Subnet ACL:").unwrap();
    assert!(vip.contains("L1 Virtual IP ACL:") && vip.contains("allow") && vip.contains("443-444"));
    assert!(
        subnet.contains("deny") && subnet.contains("office") && subnet.contains("192.168.10.0/24")
    );
    Output::new(true, &mut stdout, &mut stderr)
        .response(&acl, false)
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(json["status"], "virtual_network_acl");
    assert_eq!(json["snapshot"]["subnet_rules"][0]["effect"], "deny");
    assert!(stderr.is_empty());
}

#[test]
fn virtual_network_tables_escape_controls_without_changing_json() {
    let mut status = vnet_status_fixture();
    status.guarantees_physical_precedence = false;
    status.pool_overlay_warnings = vec!["Overlay\tconflict\u{1b}[2J".into()];
    status.peers[0].alias = "台北\u{1b}[31m".into();
    status.routes[0].route_id = "office\nsecond row".into();
    status.routes[0].label = Some("branch\u{7}".into());
    status.routes[0].offers[0].label = Some("offer\u{9b}c".into());
    let raw = serde_json::to_value(&status).unwrap();
    let response = LocalApiResponse::VirtualNetworkStatus { status };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());

    Output::new(false, &mut stdout, &mut stderr)
        .response(&response, false)
        .unwrap();
    let human = String::from_utf8(std::mem::take(&mut stdout)).unwrap();
    for escaped in [
        r"台北\u{1b}[31m",
        r"office\nsecond row",
        r"branch\u{7}",
        r"offer\u{9b}c",
        r"Pool warning: Overlay\tconflict\u{1b}[2J",
        "Guarantees physical route precedence: no",
    ] {
        assert!(
            human.contains(escaped),
            "missing {escaped:?} from {human:?}"
        );
    }
    assert!(!human.chars().any(|ch| ch != '\n' && ch.is_control()));

    Output::new(true, &mut stdout, &mut stderr)
        .response(&response, false)
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&stdout).unwrap(),
        serde_json::json!({"status":"virtual_network_status","network_status":raw}),
    );
}

#[test]
fn formatted_output_and_exit_codes_are_stable() {
    let peers = LocalApiResponse::Peers {
        peers: vec![
            miocube_types::host_ipc::LocalApiPeerDto {
                node_id: NodeId::from_bytes([1; 32]),
                alias: Some("office".into()),
                role: miocube_types::host_ipc::MemberRoleDto::Member,
                online: true,
                active_services: vec!["files".into()],
            },
            miocube_types::host_ipc::LocalApiPeerDto {
                node_id: NodeId::from_bytes([2; 32]),
                alias: Some("a".into()),
                role: miocube_types::host_ipc::MemberRoleDto::Administrator,
                online: false,
                active_services: vec![],
            },
        ],
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut output = Output::new(false, &mut stdout, &mut stderr);
    assert_eq!(output.response(&peers, false).unwrap(), Exit::Ok);
    let text = String::from_utf8(std::mem::take(&mut stdout)).unwrap();
    let lines: Vec<_> = text.lines().collect();
    assert!(lines[0].starts_with("ALIAS   NODE"));
    assert!(lines[1].starts_with("office  010101"));
    assert!(lines[2].starts_with("a       020202"));

    let mut output = Output::new(true, &mut stdout, &mut stderr);
    output.response(&peers, false).unwrap();
    output.error(&CliError::remote(
        LocalApiErrorCode::AmbiguousPeer,
        "office matches two peers".into(),
    ));
    let json: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(json["status"], "peers");
    assert_eq!(json["peers"][1]["online"], false);
    let error: serde_json::Value = serde_json::from_slice(&stderr).unwrap();
    assert_eq!(error["code"], "ambiguous_peer");
    assert_eq!(error["status"], "error");

    for (code, expected) in [
        (LocalApiErrorCode::Internal, 1),
        (LocalApiErrorCode::SavedApplyPending, 1),
        (LocalApiErrorCode::InvalidArgument, 2),
        (LocalApiErrorCode::ConfirmationRequired, 2),
        (LocalApiErrorCode::Unconfigured, 3),
        (LocalApiErrorCode::NotRunning, 3),
        (LocalApiErrorCode::PermissionDenied, 4),
        (LocalApiErrorCode::AmbiguousPeer, 5),
    ] {
        assert_eq!(Exit::from(code) as i32, expected);
    }
}

#[test]
fn probes_and_saved_serve_switches_are_visible_in_both_formats() {
    use miocube_types::host_ipc::{
        LocalApiHttpsObservationDto, LocalApiNetcheckDto, LocalApiNetcheckSummary,
        LocalApiRelayLatencyDto, LocalApiServeEntryDto, RelayProbeOutcome,
    };

    let render = |response: &LocalApiResponse, json| {
        let mut bytes = vec![];
        Output::new(json, &mut bytes, &mut vec![])
            .response(response, false)
            .unwrap();
        String::from_utf8(bytes).unwrap()
    };
    let relays = [
        RelayProbeOutcome::TimedOut,
        RelayProbeOutcome::Unreachable,
        RelayProbeOutcome::Reachable { rtt_ms: 0 },
        RelayProbeOutcome::TimedOut,
        RelayProbeOutcome::NotProbed,
    ]
    .into_iter()
    .enumerate()
    .map(|(i, probe)| LocalApiRelayLatencyDto {
        name: format!("relay{i}"),
        url: format!("https://relay{i}.example"),
        preferred: i == 2,
        probe,
        session_active: i == 2,
        cold_handshake_rtt_ms: None,
    })
    .collect();
    let check = LocalApiResponse::Netcheck {
        report: LocalApiNetcheckDto {
            captured_at_unix_ms: 1,
            udp_available: false,
            local_ipv4: None,
            local_ipv6: None,
            ipv4: None,
            ipv6: None,
            mapping_varies_by_dest_ip: None,
            hairpinning: None,
            upnp: None,
            nat_pmp: None,
            pcp: None,
            preferred_relay: Some("relay2".into()),
            relays,
            https_observations: vec![LocalApiHttpsObservationDto {
                url: "https://observe.jasper1024.com".into(),
                protocol: "udp_http3".into(),
                address: "203.0.113.42:41641".parse().unwrap(),
            }],
            captive_portal_suspected: None,
            summary_zh: String::new(),
            summary_code: LocalApiNetcheckSummary::RelayOnly,
            diagnostics_redacted: true,
        },
    };
    let text = render(&check, false);
    assert!(text.contains("HTTPS observations:"));
    assert!(text.contains("https://observe.jasper1024.com [udp_http3] -> 203.0.113.42:41641"));
    let json: serde_json::Value = serde_json::from_str(&render(&check, true)).unwrap();
    assert_eq!(
        json["report"]["https_observations"][0]["url"],
        "https://observe.jasper1024.com"
    );
    assert_eq!(
        json["report"]["https_observations"][0]["protocol"],
        "udp_http3"
    );
    assert_eq!(
        json["report"]["https_observations"][0]["address"],
        "203.0.113.42:41641"
    );
    let rows = &json["report"]["relays"];
    for (i, label) in [
        "timed_out",
        "unreachable",
        "reachable",
        "timed_out",
        "not_probed",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(rows[i]["probe"], label);
        let line = text
            .lines()
            .find(|line| line.starts_with(&format!("relay{i}")))
            .unwrap();
        assert_eq!(line.split_whitespace().nth(1), Some(label));
        assert_eq!(rows[i]["rtt_ms"].as_u64(), (i == 2).then_some(0));
    }
    for (enabled, master_enabled) in [(true, true), (false, true), (true, false)] {
        let rules = LocalApiResponse::Serve {
            entries: vec![LocalApiServeEntryDto {
                target: "127.0.0.1:8080".into(),
                label: None,
                enabled,
                master_enabled,
                allowed_peers: vec![],
            }],
        };
        let json: serde_json::Value = serde_json::from_str(&render(&rules, true)).unwrap();
        assert_eq!(json["entries"][0]["enabled"], enabled);
        assert_eq!(json["entries"][0]["master_enabled"], master_enabled);
        let text = render(&rules, false);
        let row: Vec<_> = text.lines().nth(1).unwrap().split_whitespace().collect();
        assert_eq!(row[1], enabled.to_string());
        assert_eq!(row[2], master_enabled.to_string());
    }
}

#[tokio::test]
async fn manual_stop_keeps_its_exit_code_and_identifies_the_receiver_evidence() {
    use miocube_types::{
        host_ipc::{LinkThroughputStopReasonDto, ThroughputProvenance, ThroughputResultDto},
        links::LinkThroughputMode,
    };
    for (source, label) in [
        (ThroughputProvenance::NoSample, "no_sample"),
        (ThroughputProvenance::LastTick, "last_tick"),
        (ThroughputProvenance::ConfirmedSummary, "confirmed_summary"),
    ] {
        let mut stdout = vec![];
        let mut stderr = vec![];
        let (mut client, mut host) = tokio::io::duplex(8192);
        let sampled = source != ThroughputProvenance::NoSample;
        let event = LocalApiEvent::ThroughputFinished {
            request_id: 1,
            peer: NodeId::from_bytes([8; 32]),
            result: ThroughputResultDto {
                mode: LinkThroughputMode::Channel1,
                streams: 1,
                bytes: if sampled { 123 } else { 0 },
                elapsed_ms: 100,
                mb_per_sec: 0.0,
                mbps: 0.0,
                observation: None,
                provenance: source,
                stop_reason: LinkThroughputStopReasonDto::ManualStop,
                failure: None,
                detail: None,
            },
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap()["result"]["provenance"],
            label
        );
        let serve = async {
            let env = read_envelope(&mut host).await;
            message(&mut host, LocalApiServerMessage::Event { event }).await;
            message(
                &mut host,
                LocalApiServerMessage::Response {
                    request_id: env.request_id,
                    result: LocalApiResponse::Ok,
                },
            )
            .await;
        };
        let mut out = Output::new(false, &mut stdout, &mut stderr);
        let req = LocalApiRequest::Links {
            peer: Some("peer".into()),
            throughput: true,
        };
        let (exit, ()) = tokio::join!(dispatch_request(&mut client, req, &mut out), serve);
        assert_eq!(exit.unwrap(), Exit::Ok);
        let text = String::from_utf8(stderr).unwrap();
        assert!(text.contains(&format!("source={label} stop=manual_stop")));
        assert_eq!(text.contains("123 bytes"), sampled);
    }
}

#[tokio::test]
async fn status_dispatch_uses_the_real_local_api_server() {
    let dir = Scratch::new();
    let server = LocalApiServer::unconfigured(
        dir.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        Default::default(),
    );
    let (mut client, daemon) = tokio::io::duplex(128);
    // Keep the full LocalAPI server future out of the test future's layout.
    let daemon: Pin<Box<dyn Future<Output = _>>> = Box::pin(server.serve_stream(
        daemon,
        |_| {
            Ok(LocalApiConnectionContext {
                tier: LocalApiAccessTier::ReadOnly,
                caller_id: "duplex-test".into(),
                transport_label: "duplex".into(),
            })
        },
        Default::default(),
    ));
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let call = async {
        let mut out = Output::new(true, &mut stdout, &mut stderr);
        let exit = dispatch_request(&mut client, LocalApiRequest::Status, &mut out).await;
        drop(client);
        exit
    };
    let (exit, result) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(call, daemon) })
            .await
            .expect("status exchange stalled");
    result.unwrap();
    assert_eq!(exit.unwrap(), Exit::Unavailable);
    let json: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(json["status"], "status");
    assert_eq!(json.as_object().unwrap().len(), 2);
    assert_eq!(json["snapshot"]["stage"], "unconfigured");
    assert_eq!(json["snapshot"]["access_tier"], "read_only");
    assert_eq!(
        json["snapshot"]["notifications"],
        serde_json::json!(miocube_types::host_ipc::NotificationHostStatus::default())
    );
    assert!(stderr.is_empty());
}

async fn read_envelope(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> LocalApiEnvelope {
    let (kind, body) = FrameReader::new().read_raw_frame(stream).await.unwrap();
    assert_eq!(kind, FrameKind::ControlJson);
    serde_json::from_slice(&body).unwrap()
}

async fn message(
    stream: &mut (impl tokio::io::AsyncWrite + Unpin),
    message: LocalApiServerMessage,
) {
    write_json_frame_with_timeout(stream, &message, WRITE_TIMEOUT)
        .await
        .unwrap();
}

#[tokio::test]
async fn dispatch_consumes_live_ping_events_and_keeps_stdout_one_json_value() {
    let (mut client, mut daemon) = tokio::io::duplex(128);
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let peer = NodeId::from_bytes([5; 32]);
    let reply = MemberPingDto {
        request_id: 1,
        total_time_us: 4_000,
        response_time_us: Some(1_250),
        failure: None,
        session_id: None,
        network: NetworkId {
            root: VerifyingKeyId::from_bytes([1; 32]),
            genesis: DigestId::from_bytes([2; 32]),
        },
    };
    let server = async {
        let envelope = read_envelope(&mut daemon).await;
        let request_id = envelope.request_id;
        assert!(
            matches!(&envelope.request, LocalApiRequest::PeerPing { peer, count: 1 } if peer == "office")
        );
        message(
            &mut daemon,
            LocalApiServerMessage::Event {
                event: LocalApiEvent::PingReply {
                    request_id,
                    peer,
                    reply: reply.clone(),
                },
            },
        )
        .await;
        message(
            &mut daemon,
            LocalApiServerMessage::Event {
                event: LocalApiEvent::Progress {
                    request_id: request_id + 1,
                    completed: 1,
                    total: None,
                    message: "unrelated".into(),
                },
            },
        )
        .await;
        message(
            &mut daemon,
            LocalApiServerMessage::Response {
                request_id,
                result: LocalApiResponse::PeerPing {
                    peer,
                    replies: vec![reply],
                },
            },
        )
        .await;
    };
    let mut out = Output::new(true, &mut stdout, &mut stderr);
    let call = dispatch_request(
        &mut client,
        LocalApiRequest::PeerPing {
            peer: "office".into(),
            count: 1,
        },
        &mut out,
    );
    let (exit, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(call, server) })
            .await
            .expect("ping exchange stalled");
    assert_eq!(exit.unwrap(), Exit::Ok);
    let event: serde_json::Value = serde_json::from_slice(&stderr).unwrap();
    assert_eq!(event["event"], "ping_reply");
    assert_eq!(event["reply"]["response_time_us"], 1250);
    let response: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(response["status"], "peer_ping");
    assert_eq!(response["replies"][0]["response_time_us"], 1250);
}

const HELLO_SHA256: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

#[tokio::test]
async fn download_requires_a_matching_receipt_and_a_complete_verified_stream() {
    for (body, receipt_id, digest, close_error, expected_error) in [
        (
            b"hello".as_slice(),
            Some("task-1"),
            HELLO_SHA256,
            None,
            None,
        ),
        (
            b"hell",
            Some("task-1"),
            HELLO_SHA256,
            None,
            Some("bytes missing"),
        ),
        (
            b"jello",
            Some("task-1"),
            HELLO_SHA256,
            None,
            Some("receipt SHA-256"),
        ),
        (
            b"helloo",
            Some("task-1"),
            HELLO_SHA256,
            None,
            Some("more data"),
        ),
        (b"hello", None, HELLO_SHA256, None, Some("return a receipt")),
        (
            b"hello",
            Some("other-task"),
            HELLO_SHA256,
            None,
            Some("return a receipt"),
        ),
        (
            b"hello",
            Some("task-1"),
            HELLO_SHA256,
            Some(LocalApiErrorCode::Conflict),
            Some("stream closed"),
        ),
    ] {
        let dir = Scratch::new();
        let task = FileTaskStatusDto {
            id: "task-1".into(),
            direction: "receive".into(),
            peer: "office".into(),
            name: "hello.txt".into(),
            directory: false,
            size: 5,
            bytes: 5,
            state: FileStateDto::Complete,
            attempts: 1,
            resumed_bytes: 0,
            receipt: None,
            local_path: None,
            error: None,
            can_check_saved: false,
            transport: None,
        };
        let (client, mut daemon) = tokio::io::duplex(128);
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let destination = dir.path().join("hello.txt");
        let server = async {
            let envelope = read_envelope(&mut daemon).await;
            assert!(matches!(&envelope.request, LocalApiRequest::OpenStream {
                stream: LocalApiStreamSpec::FileRecv { task_id }
            } if task_id == "task-1"));
            message(
                &mut daemon,
                LocalApiServerMessage::Response {
                    request_id: envelope.request_id,
                    result: LocalApiResponse::StreamOpened {
                        stream_id: 18,
                        meta: receipt_id.map_or(StreamOpenMeta::Upload, |id| {
                            StreamOpenMeta::Download {
                                receipt: FileReceipt {
                                    id: id.into(),
                                    size: 5,
                                    sha256: digest.into(),
                                    saved_name: "hello.txt".into(),
                                },
                            }
                        }),
                    },
                },
            )
            .await;
            if receipt_id != Some("task-1") {
                return;
            }
            write_binary_frame_with_timeout(
                &mut daemon,
                BinaryChannelKind::LocalApiStream,
                body,
                WRITE_TIMEOUT,
            )
            .await
            .unwrap();
            assert!(!destination.exists());
            if body.len() > 5 {
                return;
            }
            message(
                &mut daemon,
                LocalApiServerMessage::Event {
                    event: LocalApiEvent::StreamClosed {
                        stream_id: 18,
                        error: close_error,
                        exit_code: None,
                    },
                },
            )
            .await;
        };
        let mut out = Output::new(true, &mut stdout, &mut stderr);
        let recv = crate::file_stream::receive(client, &task, dir.path(), &mut out);
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(recv, server) })
                .await
                .expect("file download stalled");
        if let Some(expected) = expected_error {
            let error = result.unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        } else {
            assert_eq!(result.unwrap(), (destination.clone(), 5));
            assert_eq!(fs::read(destination).unwrap(), body);
        }
    }
}

async fn with_local_api<T>(
    server: &LocalApiServer,
    exchange: impl AsyncFnOnce(DuplexStream) -> T,
) -> T {
    with_local_api_as(server, LocalApiAccessTier::Admin, exchange).await
}

async fn with_local_api_as<T>(
    server: &LocalApiServer,
    tier: LocalApiAccessTier,
    exchange: impl AsyncFnOnce(DuplexStream) -> T,
) -> T {
    let (client, daemon) = tokio::io::duplex(128 * 1024);
    let daemon: Pin<Box<dyn Future<Output = _>>> = Box::pin(server.serve_stream(
        daemon,
        |_| {
            Ok(LocalApiConnectionContext {
                tier,
                caller_id: "file-cli-test".into(),
                transport_label: "duplex".into(),
            })
        },
        Default::default(),
    ));
    let (result, served) = tokio::join!(exchange(client), daemon);
    served.unwrap();
    result
}

#[tokio::test]
async fn set_reports_permission_denied_before_applying_an_edit() {
    use LocalApiAccessTier::{Operator, ReadOnly};

    let dir = Scratch::new();
    let server = LocalApiServer::unconfigured(
        dir.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        Default::default(),
    );
    for (tier, line) in [
        (ReadOnly, "set --alias office"),
        (ReadOnly, "set --operator 1000"),
        (ReadOnly, "set --clear-operator"),
        (Operator, "set --operator 1000"),
        (Operator, "set --clear-operator"),
    ] {
        let Command::Set(args) = parse(line).unwrap().command else {
            panic!("expected set for {line}");
        };
        with_local_api_as(&server, tier, async |mut client| {
            let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
            let mut out = Output::new(true, &mut stdout, &mut stderr);
            let request = set_request(args, &mut out).unwrap();
            let error = dispatch_request(&mut client, request, &mut out)
                .await
                .unwrap_err();
            assert_eq!(error.exit as i32, 4, "{tier:?}: {line}");
        })
        .await;
    }
    assert_eq!(LocalApiServer::load_operator(dir.path()).unwrap(), None);
}

async fn render_status(pipe: &mut DuplexStream) -> (String, serde_json::Value) {
    async fn render(pipe: &mut DuplexStream, json: bool) -> String {
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut out = Output::new(json, &mut stdout, &mut stderr);
        assert_eq!(
            dispatch_request(pipe, LocalApiRequest::Status, &mut out)
                .await
                .unwrap(),
            Exit::Ok
        );
        assert!(stderr.is_empty());
        String::from_utf8(stdout).unwrap()
    }

    let text = render(pipe, false).await;
    let json = serde_json::from_str(&render(pipe, true).await).unwrap();
    (text, json)
}

#[tokio::test]
async fn cli_leave_and_status_track_guest_delivery_expiry_and_membership() {
    use std::{net::Ipv4Addr, sync::Arc};

    use miocube_native::{
        client_commands::{Command as NativeCommand, dispatch},
        local_api::{
            LocalApiFileOperation, LocalApiHostFuture, LocalApiHostHooks, LocalApiHostNode,
            LocalApiLiveClient,
        },
        manual_admission::AdmissionStage,
        native_client::{MembershipStage, NativeClient},
        resources::{ResourceConfig, ResourceTable},
        service_policy::{Service, ServiceRule, now},
    };
    use miocube_types::host_ipc::{GuestPhase, LocalApiPendingAction, LocalApiStage};
    use serde_json::json;

    // The host owns redemption; serving a status request must not race it.
    struct Host(LocalApiLiveClient);
    impl LocalApiHostHooks for Host {
        fn node(&self) -> LocalApiHostNode {
            LocalApiHostNode::Running(self.0.clone())
        }

        fn lifecycle(self: Arc<Self>, _: &LocalApiRequest) -> LocalApiHostFuture<'_> {
            unreachable!()
        }

        fn set_service(&self, _: Service, _: bool) -> LocalApiHostFuture<'_> {
            unreachable!()
        }

        fn files<'a>(&'a self, _: LocalApiFileOperation<'a>) -> LocalApiHostFuture<'a> {
            unreachable!()
        }
    }

    async fn check(path: &Path, client: &Arc<NativeClient>, expected: MembershipStage) {
        let server = LocalApiServer::unconfigured(
            path.to_owned(),
            LocalApiHostMode::Standalone,
            None,
            Default::default(),
        )
        .with_host_hooks(Arc::new(Host(LocalApiLiveClient {
            run_id: miocube_types::host_ipc::NodeRunId([1; 16]),
            client: client.clone(),
            cancel: Default::default(),
        })));
        let status = Box::pin(dispatch(client, NativeCommand::Status))
            .await
            .unwrap();
        let state = Box::pin(dispatch(client, NativeCommand::StateSnapshot))
            .await
            .unwrap();
        assert_eq!(state["status"], status);
        with_local_api(&server, async |mut pipe| {
            let response = crate::transport::call(&mut pipe, LocalApiRequest::Status, |_| Ok(()))
                .await
                .unwrap();
            let (text, json) = render_status(&mut pipe).await;
            assert_eq!(json, serde_json::to_value(&response).unwrap());
            let LocalApiResponse::Status { snapshot } = response else {
                panic!("expected LocalAPI status");
            };
            assert_eq!(json["snapshot"]["node_id"], status["node"]);
            assert!(text.contains(&format!("Node:      {}", snapshot.node_id.unwrap())));
            if let MembershipStage::Guest(phase) = expected {
                assert_eq!(snapshot.guest_phase, Some(phase));
                let label = format!("{phase:?}").to_lowercase();
                assert_eq!(snapshot.stage, LocalApiStage::Running);
                assert!(snapshot.pending_actions.is_empty());
                assert_eq!(json["snapshot"]["guest_phase"], label);
                assert!(text.contains("State:     running"));
                assert!(text.contains(&format!("Guest:     {label}")));
                assert!(!text.contains("admission_approval"));
                assert_eq!(status["stage"], format!("Guest{phase:?}"));
                assert_eq!(status["guest"]["stage"], status["stage"]);
                assert_eq!(status["guest"]["scope"]["service"], "files");
            } else if expected == MembershipStage::Contacting {
                assert_eq!(status["admission_attempt"]["progress"], "Created");
                assert_eq!(snapshot.guest_phase, None);
                assert_eq!(snapshot.stage, LocalApiStage::Contacting);
                assert!(snapshot.pending_actions.is_empty());
                assert_eq!(json["snapshot"]["stage"], "contacting");
                assert_eq!(json["snapshot"]["pending_actions"], serde_json::json!([]));
                assert!(text.contains("State:     contacting"));
                assert!(!text.contains("Pending:"));
            } else {
                assert_eq!(expected, MembershipStage::AwaitingApproval);
                assert_eq!(status["admission_attempt"]["progress"], "Delivered");
                assert_eq!(snapshot.guest_phase, None);
                assert_eq!(snapshot.stage, LocalApiStage::WaitingApproval);
                assert_eq!(
                    snapshot.pending_actions,
                    [LocalApiPendingAction::AdmissionApproval]
                );
                assert!(text.contains("State:     waiting_approval"));
                assert!(text.contains("Pending:   admission_approval"));
                assert!(!text.contains("Guest:"));
                assert_eq!(status["stage"], "AwaitingApproval");
                assert!(status.get("guest").is_none());
            }
        })
        .await;
        server.shutdown().await;
    }

    fn serve(path: &Path, client: &Arc<NativeClient>) -> LocalApiServer {
        let mode = if cfg!(windows) {
            LocalApiHostMode::Standalone
        } else {
            LocalApiHostMode::UnixDaemon
        };
        LocalApiServer::with_client(
            client.clone(),
            path.to_owned(),
            mode,
            None,
            Default::default(),
        )
    }

    async fn leave_guest(
        server: &LocalApiServer,
        guest: &NativeClient,
        issuer: NodeId,
        provider: NodeId,
        provider_saved: bool,
    ) -> DigestId {
        let (exit, output) = run_local_cli(server, "leave --yes --json").await;
        assert_eq!(exit, 0);
        let response: LocalApiResponse = serde_json::from_str(&output).unwrap();
        let LocalApiResponse::GuestEnded(receipt) = &response else {
            panic!("expected guest departure, got {response:?}");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&output).unwrap(),
            json!({
                "status": "guest_ended",
                "ended_locally": true,
                "record": receipt.record,
                "delivery": [
                    {"target": "issuer", "node": issuer, "saved": true},
                    {"target": "provider", "node": provider, "saved": provider_saved}
                ]
            })
        );
        let mut text = Vec::new();
        Output::new(false, &mut text, &mut Vec::new())
            .response(&response, false)
            .unwrap();
        let text = String::from_utf8(text).unwrap();
        let saved = if provider_saved {
            "saved"
        } else {
            "unconfirmed"
        };
        assert!(text.contains("Guest session ended locally."));
        assert!(text.contains(&format!("Issuer {issuer}: saved")));
        assert!(text.contains(&format!("Provider {provider}: {saved}")));
        let state = guest.state_snapshot().await.unwrap();
        assert_eq!(state.guest.unwrap().phase, GuestPhase::Ended);
        assert_eq!(state.device_operations["operations"], json!([]));
        receipt.record
    }

    let dir = Scratch::new();
    let mut config = ResourceConfig::with_defaults(ResourceTable {
        revision: 2,
        resources: vec![],
    });
    config.udp_direct_disabled = true;
    config.tcp_listen = Some((Ipv4Addr::LOCALHOST, 0).into());
    config.maintenance.contact_timeout_ms = 15_000;
    let issuer = NativeClient::create_with_resources(
        dir.path().join("issuer"),
        Ipv4Addr::LOCALHOST,
        config.clone(),
    )
    .await
    .unwrap();
    {
        let _secret_guard = SECRET_TEST_LOCK.lock().await;
        issuer
            .export_recovery_card_to(dir.path().join("card"), Some("test-passphrase"))
            .await
            .unwrap();
    }
    issuer.acknowledge_recovery_saved().await.unwrap();
    // Keep the provider's advertised address valid after its offline interval.
    let provider_path = dir.path().join("provider");
    let code = issuer.issue_precode(now() + 300, Some(1)).await.unwrap();
    let mut provider_config = config.clone();
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    provider_config.tcp_listen = Some(listener.local_addr().unwrap());
    drop(listener);
    let mut provider = NativeClient::join_with_resources(
        &provider_path,
        &code,
        Ipv4Addr::LOCALHOST,
        provider_config,
    )
    .await
    .unwrap();
    assert_eq!(
        provider.request_admission(&code).await.unwrap(),
        AdmissionStage::Complete
    );
    provider
        .set_service_rule(
            provider.status().await.node.node_id,
            Service::Files,
            None,
            ServiceRule {
                guests: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    issuer.sync_services(provider.address()).await.unwrap();
    for (name, terminal, ttl) in [
        ("guest", GuestPhase::Ended, 180),
        ("short", GuestPhase::Expired, 15),
    ] {
        let path = dir.path().join(name);
        let expires = now() + ttl;
        let invitation = issuer
            .issue_guest(provider.address(), expires)
            .await
            .unwrap();
        let guest = Arc::new(
            NativeClient::join_guest_with_resources(
                &path,
                &invitation,
                Ipv4Addr::LOCALHOST,
                config.clone(),
            )
            .await
            .unwrap(),
        );
        check(&path, &guest, MembershipStage::Guest(GuestPhase::Pending)).await;
        guest.redeem_guest().await.unwrap();
        check(&path, &guest, MembershipStage::Guest(GuestPhase::Active)).await;
        let server = serve(&path, &guest);
        let issuer_id = miocube_native::protocol_types::node_id(invitation.issuer.id);
        let provider_id = miocube_native::protocol_types::node_id(invitation.provider.id);
        let departure = if terminal == GuestPhase::Ended {
            // The provider must have the binding before it can verify a guest's signature.
            provider.sync_services(issuer.address()).await.unwrap();
            provider.close().await.unwrap();
            let record = leave_guest(&server, &guest, issuer_id, provider_id, false).await;
            assert_eq!(
                issuer.service_status().await.unwrap()["guests"][0]["ended"],
                true
            );
            provider = NativeClient::open(&provider_path, Ipv4Addr::LOCALHOST)
                .await
                .unwrap();
            Some(record)
        } else {
            let deadline = std::time::UNIX_EPOCH + Duration::from_secs(expires);
            tokio::time::sleep(
                deadline
                    .duration_since(std::time::SystemTime::now())
                    .unwrap_or_default(),
            )
            .await;
            None
        };
        check(&path, &guest, MembershipStage::Guest(terminal)).await;
        server.shutdown().await;
        drop(guest);
        let reopened = Arc::new(
            NativeClient::open(&path, Ipv4Addr::LOCALHOST)
                .await
                .unwrap(),
        );
        check(&path, &reopened, MembershipStage::Guest(terminal)).await;
        if let Some(record) = departure {
            let server = serve(&path, &reopened);
            assert_eq!(
                provider.service_status().await.unwrap()["guests"][0]["ended"],
                false
            );
            assert_eq!(
                leave_guest(&server, &reopened, issuer_id, provider_id, true).await,
                record
            );
            assert_eq!(
                provider.service_status().await.unwrap()["guests"][0]["ended"],
                true
            );
            server.shutdown().await;
        } else {
            Arc::into_inner(reopened).unwrap().close().await.unwrap();
        }
    }
    let path = dir.path().join("applicant");
    let invitation = issuer.invitation().await.unwrap();
    let applicant = Arc::new(
        NativeClient::join_with_resources(&path, &invitation, Ipv4Addr::LOCALHOST, config)
            .await
            .unwrap(),
    );
    check(&path, &applicant, MembershipStage::Contacting).await;
    applicant.request_admission(&invitation).await.unwrap();
    check(&path, &applicant, MembershipStage::AwaitingApproval).await;
    Arc::into_inner(applicant).unwrap().close().await.unwrap();

    for (client, path, administrator) in [
        (provider, provider_path, false),
        (issuer, dir.path().join("issuer"), true),
    ] {
        let client = Arc::new(client);
        let server = serve(&path, &client);
        with_local_api(&server, async |mut pipe| {
            let error = crate::transport::call(
                &mut pipe,
                LocalApiRequest::LeaveNetwork { confirm: false },
                |_| Ok(()),
            )
            .await
            .unwrap_err();
            assert_eq!(error.exit, Exit::Usage);
        })
        .await;
        assert_eq!(
            client.device_operations().await.unwrap()["operations"],
            json!([])
        );
        let command = if administrator {
            "leave --yes --json"
        } else {
            "leave --yes"
        };
        let (exit, output) = run_local_cli(&server, command).await;
        assert_eq!(exit, 0);
        let operations = client.state_snapshot().await.unwrap().device_operations;
        let entries = operations["operations"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry["operation"]["description"]["action"], "leave");
        assert_eq!(entry["requires_genesis"], administrator);
        assert_eq!(entry["stage"], "confirmed");
        assert_eq!(entry["effective_locally"], true);
        let operation = entry["operation"]["id"].as_str().unwrap();
        if administrator {
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&output).unwrap(),
                json!({"status": "member_left", "operation": operation})
            );
        } else {
            assert_eq!(
                output,
                format!("Membership ended locally.\nOperation: {operation}\n")
            );
        }
        server.shutdown().await;
    }
}

async fn export_card(
    client: &mut DuplexStream,
    request: LocalApiRequest,
    path: &Path,
    out: &mut Output<'_>,
) -> crate::output::Result<Exit> {
    super::export_card_on(
        client,
        request,
        path,
        out,
        &mut crate::tty::Interrupt::new()?,
    )
    .await
}

#[tokio::test]
async fn recovery_card_publication_and_admin_confirmation_survive_reopen() {
    let _secret_guard = SECRET_TEST_LOCK.lock().await;
    use miocube_types::host_ipc::{
        LocalApiRequest as Request, LocalApiResponse as Response, LocalApiStage,
    };

    async fn ok(client: &mut DuplexStream, request: Request) {
        let response = crate::transport::call(client, request, |_| Ok(()))
            .await
            .unwrap();
        assert!(matches!(response, Response::Ok), "{response:?}");
    }

    async fn verify(path: &Path, passphrase: Option<&Path>, json: bool) -> (i32, String, String) {
        let mut args = vec![
            "miocube".into(),
            "--socket".into(),
            path.with_extension("missing.sock").into_os_string(),
            "recovery-card".into(),
            "verify".into(),
            path.as_os_str().to_owned(),
        ];
        if let Some(file) = passphrase {
            args.extend(["--passphrase-file".into(), file.as_os_str().to_owned()]);
        }
        if json {
            args.push("--json".into());
        }
        let cli = Cli::try_parse_from(args).unwrap();
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut out = Output::new(cli.json, &mut stdout, &mut stderr);
        let exit = super::dispatch(cli, &mut out)
            .await
            .unwrap_or_else(|error| {
                out.error(&error);
                error.exit as i32
            });
        (
            exit,
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    }

    async fn reopen(client: &mut DuplexStream, pending: Option<&str>) -> NetworkId {
        ok(client, Request::Up).await;
        let response = crate::transport::call(client, Request::Status, |_| Ok(()))
            .await
            .unwrap();
        let (text, json) = render_status(client).await;
        assert_eq!(json, serde_json::to_value(&response).unwrap());
        let Response::Status { snapshot } = response else {
            panic!("expected reopened node status")
        };
        assert_eq!(snapshot.stage, LocalApiStage::Running);
        assert_eq!(
            json["snapshot"]["pending_actions"],
            serde_json::json!(pending.as_slice())
        );
        assert!(text.contains("State:     running"));
        assert_eq!(
            text.lines()
                .find_map(|line| line.strip_prefix("Pending:   ")),
            pending
        );
        snapshot.network_id.unwrap()
    }

    for encrypted in [true, false] {
        let dir = Scratch::new();
        let server = LocalApiServer::unconfigured(
            dir.path().to_owned(),
            LocalApiHostMode::Standalone,
            None,
            Default::default(),
        );
        let paper = || Request::RecoveryCardExportPaper {
            confirm_plaintext_paper: true,
        };
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut out = Output::new(true, &mut stdout, &mut stderr);
        let path = dir.path().join("card");
        let password = dir.path().join("password");
        const PASSPHRASE: &str = "encrypted-test-passphrase";
        let rendered = with_local_api(&server, async |mut client| {
            ok(&mut client, Request::Init { alias: None }).await;
            let occupied = dir.path().join("existing");
            fs::write(&occupied, b"keep").unwrap();
            let error = export_card(&mut client, paper(), &occupied, &mut out)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("already exists"));
            assert_eq!(fs::read(&occupied).unwrap(), b"keep");
            let error = dispatch_request(&mut client, Request::AcknowledgeRecoverySaved, &mut out)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("export the recovery card first"));
            let Response::RecoveryCard { card_text, .. } =
                crate::transport::call(&mut client, paper(), |_| Ok(()))
                    .await
                    .unwrap()
            else {
                panic!("expected paper card")
            };
            ok(&mut client, Request::Down).await;
            card_text
        })
        .await;

        // A rendered card is not a recorded delivery. Even a successful verification
        // at the exact input limit must leave the export action pending on reopen.
        let padded = dir.path().join("padded");
        let mut bytes = zeroize::Zeroizing::new(vec![b' '; 16 * 1024 + 1]);
        bytes[..rendered.len()].copy_from_slice(rendered.as_bytes());
        fs::write(&padded, &bytes[..16 * 1024]).unwrap();
        let (exit, verified, stderr) = verify(&padded, None, false).await;
        assert_eq!(exit, 0);
        assert!(stderr.is_empty());
        fs::write(&padded, &bytes[..]).unwrap();
        let (exit, stdout, stderr) = verify(&padded, None, false).await;
        assert_eq!(exit, Exit::Usage as i32);
        assert!(stdout.is_empty());
        assert_eq!(stderr, "miocube: recovery card input is too large\n");

        let network = with_local_api(&server, async |mut client| {
            let network = reopen(&mut client, Some("recovery_card_export")).await;
            assert_eq!(
                verified,
                format!(
                    "Verified recovery card for {}/{}\n",
                    network.root, network.genesis
                )
            );
            let request = if encrypted {
                Request::RecoveryCardExport {
                    passphrase: PASSPHRASE.to_owned().into(),
                }
            } else {
                paper()
            };
            assert_eq!(
                export_card(&mut client, request, &path, &mut out)
                    .await
                    .unwrap(),
                Exit::Ok
            );
            ok(&mut client, Request::Down).await;
            network
        })
        .await;

        // No listener or open node: exercise the command parser and the real offline dispatch.
        let card = zeroize::Zeroizing::new(fs::read_to_string(&path).unwrap());
        assert_eq!(card.starts_with("miocube-recovery:1:"), !encrypted);
        if encrypted {
            fs::write(&password, PASSPHRASE).unwrap();
        }
        let passphrase_file = encrypted.then_some(password.as_path());
        let (exit, stdout, stderr) = verify(&path, passphrase_file, true).await;
        assert_eq!(exit, 0);
        assert!(stderr.is_empty());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&stdout).unwrap(),
            serde_json::json!({"status":"recovery_card_verified", "network_id":network})
        );
        if encrypted {
            fs::write(&password, "wrong passphrase").unwrap();
            let (exit, stdout, stderr) = verify(&path, passphrase_file, true).await;
            assert_eq!(exit, Exit::Usage as i32);
            assert!(stdout.is_empty());
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&stderr).unwrap(),
                serde_json::json!({
                    "status": "error",
                    "code": "invalid_argument",
                    "message": "invalid recovery card or passphrase",
                })
            );
        }

        with_local_api(&server, async |mut client| {
            // The delivery record is durable, but only a separate Admin ack unlocks use.
            assert_eq!(
                reopen(&mut client, Some("confirm_recovery_card")).await,
                network
            );
            assert_eq!(
                dispatch_request(&mut client, Request::AcknowledgeRecoverySaved, &mut out)
                    .await
                    .unwrap(),
                Exit::Ok
            );
            ok(&mut client, Request::Down).await;
            assert_eq!(reopen(&mut client, None).await, network);
        })
        .await;
        server.shutdown().await;
    }
}

#[tokio::test]
async fn lost_delivery_reply_reports_saved_card_and_retry_never_replaces_it() {
    use miocube_types::host_ipc::RecoveryExportOrigin;

    let dir = Scratch::new();
    let path = dir.path().join("card");
    let origin = RecoveryExportOrigin([9; 16]);
    for (retry, text) in [(false, "original"), (true, "replacement")] {
        let (mut client, mut daemon) = tokio::io::duplex(4096);
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut out = Output::new(true, &mut stdout, &mut stderr);
        let request = LocalApiRequest::RecoveryCardExportPaper {
            confirm_plaintext_paper: true,
        };
        let path = &path;
        let serve = async move {
            let envelope = read_envelope(&mut daemon).await;
            assert!(matches!(
                envelope.request,
                LocalApiRequest::RecoveryCardExportPaper {
                    confirm_plaintext_paper: true
                }
            ));
            message(
                &mut daemon,
                LocalApiServerMessage::Response {
                    request_id: envelope.request_id,
                    result: LocalApiResponse::RecoveryCard {
                        card_text: text.to_owned().into(),
                        origin,
                    },
                },
            )
            .await;
            if retry {
                // A failed no-replace publish must not send a receipt.
                assert_eq!(daemon.read(&mut [0]).await.unwrap(), 0);
            } else {
                let receipt = read_envelope(&mut daemon).await;
                assert!(matches!(
                    receipt.request,
                    LocalApiRequest::RecordRecoveryCardDelivery { origin: received } if received == origin
                ));
                assert_eq!(fs::read_to_string(path).unwrap(), "original");
                // Disconnect before replying.
            }
        };
        let run = async {
            let error = export_card(&mut client, request, path, &mut out)
                .await
                .unwrap_err();
            drop(client);
            out.error(&error);
        };
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(serve, run) })
            .await
            .expect("delivery exchange stalled");
        let error: serde_json::Value = serde_json::from_slice(&stderr).unwrap();
        let message = error["message"].as_str().unwrap();
        if retry {
            assert!(stdout.is_empty());
            assert!(message.contains("already exists"));
        } else {
            let saved: serde_json::Value = serde_json::from_slice(&stdout).unwrap();
            assert_eq!(saved["status"], "saved");
            assert_eq!(saved["path"].as_str().unwrap(), path.to_str().unwrap());
            assert_eq!(saved["delivery"], "unconfirmed");
            assert!(message.contains("delivery not confirmed"));
        }
        assert_eq!(fs::read_to_string(path).unwrap(), "original");
    }
}

async fn run_local_cli(server: &LocalApiServer, line: &str) -> (i32, String) {
    run_parsed_cli(server, parse(line).unwrap()).await
}

async fn run_parsed_cli(server: &LocalApiServer, cli: Cli) -> (i32, String) {
    let (exit, stdout, stderr) = run_cli_capture(server, cli).await;
    assert!(stderr.is_empty(), "{stderr}");
    (exit, stdout)
}

async fn run_cli_capture(server: &LocalApiServer, mut cli: Cli) -> (i32, String, String) {
    let scratch = Scratch::new();
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut out = Output::new(cli.json, &mut stdout, &mut stderr);
    #[cfg(unix)]
    let serve = {
        let socket = scratch.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        cli.endpoint.socket = Some(socket);
        async move {
            let (stream, _) = listener.accept().await.unwrap();
            Box::pin(server.serve_stream(
                stream,
                |_| {
                    Ok(LocalApiConnectionContext {
                        tier: LocalApiAccessTier::Admin,
                        caller_id: "cli-test".into(),
                        transport_label: "unix".into(),
                    })
                },
                Default::default(),
            ))
            .await
            .unwrap();
        }
    };
    #[cfg(windows)]
    let serve = {
        use miocube_native::windows_service::scm::StandaloneCliPipe;
        use miocube_types::host_ipc::CliPipeTarget;

        let profile = scratch.path().file_name().unwrap().to_str().unwrap();
        let mut listener = StandaloneCliPipe::bind(Some(profile)).unwrap();
        let sid = listener.owner_sid().to_owned();
        cli.endpoint.pipe = Some(CliPipeTarget::profile_path(&sid, profile).unwrap());
        async move {
            let pipe = listener.accept().await.unwrap();
            Box::pin(server.serve_stream(
                pipe,
                |pipe| StandaloneCliPipe::authenticate(pipe, &sid),
                Default::default(),
            ))
            .await
            .unwrap();
        }
    };
    let (exit, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(super::dispatch(cli, &mut out), serve)
    })
    .await
    .expect("CLI request stalled");
    let code = exit.unwrap_or_else(|error| {
        out.error(&error);
        error.exit as i32
    });
    (
        code,
        String::from_utf8(stdout).unwrap(),
        String::from_utf8(stderr).unwrap(),
    )
}

#[cfg(unix)]
miocube_native::with_native_test_hooks! {
    #[tokio::test]
    async fn vnet_cli_reads_saved_switch_over_uds_and_recovers_without_rewriting() {
        use miocube_native::{
            native_client::NativeClient,
            resources::{ResourceConfig, ResourceTable},
            virtual_network::tun::{InMemoryTun, TunConfig, TunDriver},
        };
        use std::{net::Ipv4Addr, sync::Arc};

        let dir = Scratch::new();
        let client = Arc::new(
            NativeClient::create_with_resources(
                dir.path().join("node"),
                Ipv4Addr::LOCALHOST,
                ResourceConfig::with_defaults(ResourceTable {
                    revision: 1,
                    resources: vec![],
                }),
            )
            .await
            .unwrap(),
        );
        {
            let _secret_guard = SECRET_TEST_LOCK.lock().await;
            client
                .export_recovery_card_to(dir.path().join("card"), Some("test-passphrase"))
                .await
                .unwrap();
        }
        client.acknowledge_recovery_saved().await.unwrap();
        let (closed, _) = InMemoryTun::new(TunConfig::default());
        closed.close().await.unwrap();
        client
            .install_test_virtual_network_tun(Arc::new(closed), false)
            .await;
        let server = LocalApiServer::with_client(
            client.clone(),
            dir.path().to_owned(),
            LocalApiHostMode::UnixDaemon,
            None,
            Default::default(),
        );
        let (exit, stdout, stderr) =
            run_cli_capture(&server, parse("--json set --vnet on").unwrap()).await;
        assert_eq!(exit, 1);
        assert!(stdout.is_empty());
        let error: serde_json::Value = serde_json::from_str(&stderr).unwrap();
        assert_eq!(error["status"], "error");
        assert_eq!(error["code"], "saved_apply_pending");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("saved") && message.contains("Re-read status"));
        assert!(!message.contains("TUN"));

        let read = async |running: bool| {
            let (exit, text) = run_local_cli(&server, "--json route status").await;
            assert_eq!(exit, 0);
            let reply: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(reply["network_status"]["enabled"], true);
            assert_eq!(reply["network_status"]["running"], running);
        };
        read(false).await;
        let (driver, _host) = InMemoryTun::new(TunConfig::default());
        client
            .install_test_virtual_network_tun(Arc::new(driver), false)
            .await;
        read(true).await;
        drop(client);
        server.shutdown().await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn portable_invitation_and_reapply_use_one_host_run() {
    use miocube_native::{native_client::NativeClient, resources::ResourceConfig};
    use serde_json::Value;

    async fn wait_for(server: &LocalApiServer, stage: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let (exit, output) = run_local_cli(server, "status --json").await;
                assert_eq!(exit, 0);
                let value: Value = serde_json::from_str(&output).unwrap();
                if value["snapshot"]["stage"] == stage {
                    return value["snapshot"].clone();
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap()
    }

    let dir = Scratch::new();
    let issuer = NativeClient::create_with_resources(
        dir.path().join("issuer"),
        std::net::Ipv4Addr::LOCALHOST,
        ResourceConfig {
            replacement: Some(vec![]),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    issuer.mark_recovery_exported().await.unwrap();
    issuer.acknowledge_recovery_saved().await.unwrap();
    let text = issuer.invitation().await.unwrap().text().unwrap();
    assert!(text.starts_with("miocube://invite/"));
    let applicant = dir.path().join("applicant");
    fs::create_dir(&applicant).unwrap();
    let host = LocalApiServer::unconfigured(
        applicant,
        LocalApiHostMode::Standalone,
        None,
        Default::default(),
    );
    let launcher = text.replacen("miocube://", "miocube-onboarding://", 1);
    for line in [format!("join {launcher}"), format!("join {text} --precode")] {
        assert_eq!(
            run_cli_capture(&host, parse(&line).unwrap()).await.0,
            Exit::Usage as i32
        );
    }
    assert_eq!(run_local_cli(&host, &format!("join {text}")).await.0, 0);
    let joined = wait_for(&host, "waiting_approval").await;
    assert!(!joined["run_id"].is_null());
    let first = issuer.requests().await.unwrap().remove(0);
    issuer.reject(&first).await.unwrap();
    wait_for(&host, "rejected").await;
    assert!(issuer.requests().await.unwrap().is_empty());
    assert_eq!(run_local_cli(&host, "reapply").await.0, 0);
    let next = wait_for(&host, "waiting_approval").await;
    assert_eq!(next["run_id"], joined["run_id"]);
    assert_eq!(next["node_id"], joined["node_id"]);
    let requests = issuer.requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].applicant, first.applicant);
    assert_ne!(requests[0].request_id, first.request_id);
    issuer.approve(&requests[0]).await.unwrap();
    wait_for(&host, "running").await;
    assert_eq!(run_local_cli(&host, "down").await.0, 0);
    assert!(wait_for(&host, "down").await["run_id"].is_null());
    host.shutdown().await;
    issuer.close().await.unwrap();
}

mod archives {
    use super::*;
    use miocube_core::{
        management_auth::ManagementAuth,
        node_backup::{MAX_NODE_BACKUP_FILE_LEN, NodeBackup},
        service_policy::{Service, ServiceAction, ServiceLedger, ServiceRule},
    };
    use miocube_native::{
        local_api::host_features, native_client::NativeClient, resources::ResourceConfig,
        windows_service::user_bridge::VerifyingKey,
    };
    use std::{net::Ipv4Addr, sync::Arc};

    const PASSWORD: &str = "portable archive test passphrase";

    fn command(action: &str, path: &Path, password: &Path) -> Cli {
        Cli::try_parse_from([
            "miocube".as_ref(),
            if action.starts_with("replace-") {
                "admin"
            } else {
                "backup"
            }
            .as_ref(),
            action.as_ref(),
            path.as_os_str(),
            "--passphrase-file".as_ref(),
            password.as_os_str(),
        ])
        .unwrap()
    }

    async fn signed_source(path: &Path) -> NodeBackup {
        let client = NativeClient::create_with_resources(
            path,
            Ipv4Addr::LOCALHOST,
            ResourceConfig {
                replacement: Some(Vec::new()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        client.mark_recovery_exported().await.unwrap();
        client.acknowledge_recovery_saved().await.unwrap();
        let seed = {
            let _secret_guard = super::SECRET_TEST_LOCK.lock().await;
            host_features::prepare_host_backup(&client, PASSWORD.to_owned().into())
                .await
                .unwrap()
        };
        client.close().await.unwrap();
        let mut backup = NodeBackup::import_encrypted(&seed, PASSWORD).unwrap();
        let node = &mut backup.node;
        let auth = ManagementAuth::replay_records(node.network, &node.history.records).unwrap();
        let key = node.key.into();
        let provider = node.identity();
        let mut ledger = ServiceLedger::replay(node.network, &auth, &node.services).unwrap();
        // Keep all signed revisions, not just the effective rule. Build offline
        // so the test does not rewrite a multi-MiB policy file for each edit.
        let denied = (0u32..)
            .filter_map(|index| {
                let mut bytes = [173; 32];
                bytes[..4].copy_from_slice(&index.to_le_bytes());
                VerifyingKey::from_bytes(&bytes).ok()
            })
            .take(256)
            .collect();
        let mut rule = ServiceRule {
            denied,
            ..Default::default()
        };
        for revision in 0..220 {
            rule.guests = revision % 2 == 0;
            let action = ServiceAction::SetRule {
                provider,
                service: Service::Files,
                previous: ledger.rule(provider, Service::Files).revision,
                rule: rule.clone(),
            };
            let record = ledger.author(node.network, &auth, &key, action).unwrap();
            ledger = ledger.merge(node.network, &auth, &[record]).unwrap();
        }
        node.services = ledger.records().to_vec();
        fs::write(
            path.join("services.records"),
            serde_json::to_vec(&node.services).unwrap(),
        )
        .unwrap();
        backup
    }

    fn verify(path: &Path, expected: &NodeBackup) -> NodeBackup {
        let text = fs::read_to_string(path).unwrap();
        assert!(text.len() > 8 * 1024 * 1024);
        let backup = NodeBackup::import_encrypted(&text, PASSWORD).unwrap();
        assert_eq!(backup.node.identity(), expected.node.identity());
        assert_eq!(backup.node.history.records, expected.node.history.records);
        assert!(backup.node.services == expected.node.services);
        backup
    }

    #[tokio::test]
    async fn cli_streams_signed_history_beyond_the_control_limit() {
        let dir = Scratch::new();
        let source = dir.path().join("source");
        let password = dir.path().join("password");
        fs::write(&password, PASSWORD).unwrap();
        let expected = signed_source(&source).await;
        let client = NativeClient::open(&source, Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let server = LocalApiServer::with_client(
            Arc::new(client),
            source.clone(),
            if cfg!(windows) {
                LocalApiHostMode::Standalone
            } else {
                LocalApiHostMode::UnixDaemon
            },
            None,
            Default::default(),
        );
        let file = dir.path().join("backup.miocube");
        {
            let _secret_guard = super::SECRET_TEST_LOCK.lock().await;
            assert_eq!(
                run_parsed_cli(&server, command("export", &file, &password))
                    .await
                    .0,
                0
            );
        }
        verify(&file, &expected);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o077, 0);
            interrupted_replacement(&server, &source, &password, &file, &expected).await;
        }
        server.shutdown().await;
        #[cfg(unix)]
        import_into_empty_daemon(dir.path(), &file, &password, &expected).await;
    }

    #[cfg(unix)]
    async fn interrupted_replacement(
        server: &LocalApiServer,
        source: &Path,
        password: &Path,
        occupied: &Path,
        expected: &NodeBackup,
    ) {
        use miocube_types::host_ipc::{ArchiveOperation, LocalApiStage};
        use tokio::net::UnixListener;

        let admin = LocalApiConnectionContext {
            tier: LocalApiAccessTier::Admin,
            caller_id: "cli-test".into(),
            transport_label: "unix".into(),
        };
        let stage = || async {
            let LocalApiResponse::Status { snapshot } =
                server.handle_request(&admin, LocalApiRequest::Status).await
            else {
                panic!("expected status");
            };
            snapshot.stage
        };
        let dir = occupied.parent().unwrap();
        let socket = dir.join("interrupt.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let export = async |path: &Path| {
            let mut cli = command("replace-export", path, password);
            cli.endpoint.socket = Some(socket.clone());
            let mut stdout = Vec::new();
            let result =
                crate::dispatch(cli, &mut Output::new(false, &mut stdout, &mut Vec::new())).await;
            assert!(result.is_err());
            assert!(stdout.is_empty());
        };
        // No listener is accepting yet: an RPC before preflight would stall.
        tokio::time::timeout(Duration::from_secs(2), export(occupied))
            .await
            .unwrap();
        assert_eq!(stage().await, LocalApiStage::Running);
        let marker = source.join("replacement.source");
        assert!(!marker.exists());

        let interrupted = dir.join("interrupted.miocube");
        let cut = async {
            let (mut cli, _) = listener.accept().await.unwrap();
            let request = read_envelope(&mut cli).await;
            assert!(matches!(
                request.request,
                LocalApiRequest::OpenArchive {
                    operation: ArchiveOperation::ReplacementExport,
                    ..
                }
            ));
            assert!(
                !serde_json::to_string(&request)
                    .unwrap()
                    .contains("interrupted.miocube")
            );
            let (mut relay, pipe) = tokio::io::duplex(8192);
            let forward = async move {
                write_json_frame_with_timeout(&mut relay, &request, WRITE_TIMEOUT)
                    .await
                    .unwrap();
                let mut prefix = [0; 4096];
                relay.read_exact(&mut prefix).await.unwrap();
                tokio::io::AsyncWriteExt::write_all(&mut cli, &prefix)
                    .await
                    .unwrap();
                // Drop both ends inside the first data frame.
            };
            let (_, result) = tokio::join!(
                forward,
                Box::pin(server.serve_stream(pipe, |_| Ok(admin.clone()), Default::default()))
            );
            assert!(result.is_err());
        };
        tokio::time::timeout(Duration::from_secs(30), async {
            let _secret_guard = super::SECRET_TEST_LOCK.lock().await;
            tokio::join!(export(&interrupted), cut);
        })
        .await
        .expect("replacement did not stop after the interrupted download");
        assert!(!interrupted.exists());
        assert!(!fs::read_dir(dir).unwrap().any(|e| {
            e.unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "partial")
        }));
        assert_eq!(stage().await, LocalApiStage::Down);
        let paused: serde_json::Value =
            serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
        let retry = dir.join("retry.miocube");
        {
            let _secret_guard = super::SECRET_TEST_LOCK.lock().await;
            assert_eq!(
                run_parsed_cli(server, command("replace-export", &retry, password))
                    .await
                    .0,
                0
            );
        }
        let backup = verify(&retry, expected);
        assert_eq!(
            serde_json::to_value(&backup.package).unwrap(),
            paused["package"]
        );
        assert_eq!(stage().await, LocalApiStage::Down);
        let id = DigestId::from_bytes(*backup.package.id.as_bytes());
        let abort = format!("admin replace-abort {id}");
        assert!(parse(&abort).is_err());
        let (exit, status) = run_local_cli(server, "admin replace-status --json").await;
        assert_eq!(exit, 0);
        let status: serde_json::Value = serde_json::from_str(&status).unwrap();
        assert_eq!(status["stage"], "source_paused");
        assert_eq!(status["package_id"], id.to_string());
        assert_eq!(
            run_local_cli(server, &format!("{abort} --target-not-activated"))
                .await
                .0,
            0
        );
        assert!(!marker.exists());
        assert!(source.join("node.key").exists());
        assert_eq!(stage().await, LocalApiStage::Down);
    }

    #[cfg(unix)]
    async fn import_into_empty_daemon(
        dir: &Path,
        path: &Path,
        password: &Path,
        expected: &NodeBackup,
    ) {
        use miocube_native::unix_local_api::{
            CancellationToken, UnixDaemonConfig, connect_unix_socket, run_unix_daemon,
        };

        let config = UnixDaemonConfig {
            data_dir: dir.join("empty"),
            socket_path: dir.join("run/control.sock"),
            operator_uid: None,
        };
        let stop = CancellationToken::new();
        let daemon = tokio::spawn(run_unix_daemon(config.clone(), stop.clone()));
        let mut caller = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(stream) = connect_unix_socket(&config.socket_path).await {
                    break stream;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let mut cli = command("import", path, password);
        cli.endpoint.socket = Some(config.socket_path.clone());
        let mut output = Vec::new();
        let result = {
            let _secret_guard = super::SECRET_TEST_LOCK.lock().await;
            crate::dispatch(cli, &mut Output::new(false, &mut output, &mut Vec::new())).await
        };
        assert_eq!(result.unwrap(), 0);
        let LocalApiResponse::Status { snapshot } =
            miocube_native::local_api::connect_and_call(&mut caller, LocalApiRequest::Status)
                .await
                .unwrap()
        else {
            panic!("missing imported identity")
        };
        assert_eq!(
            snapshot.node_id,
            Some(NodeId::from_bytes(*expected.node.identity().as_bytes()))
        );
        drop(caller);
        stop.cancel();
        daemon.await.unwrap().unwrap();
        let records: Vec<Vec<u8>> = serde_json::from_slice(
            &fs::read(config.data_dir.join("node/services.records")).unwrap(),
        )
        .unwrap();
        assert!(records == expected.node.services);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replacement_receipt_survives_target_restart_and_retires_only_its_source() {
        use miocube_native::unix_local_api::{
            CancellationToken, UnixDaemonConfig, connect_unix_socket, run_unix_daemon,
        };
        use serde_json::Value;

        async fn start(
            config: &UnixDaemonConfig,
        ) -> (
            CancellationToken,
            tokio::task::JoinHandle<Result<(), String>>,
        ) {
            let stop = CancellationToken::new();
            let task = tokio::spawn(run_unix_daemon(config.clone(), stop.clone()));
            tokio::time::timeout(Duration::from_secs(10), async {
                while connect_unix_socket(&config.socket_path).await.is_err() {
                    assert!(!task.is_finished(), "replacement daemon exited");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            (stop, task)
        }

        async fn invoke(config: &UnixDaemonConfig, mut cli: Cli) -> Result<Value, CliError> {
            cli.endpoint.socket = Some(config.socket_path.clone());
            cli.json = true;
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut out = Output::new(true, &mut stdout, &mut stderr);
            assert_eq!(crate::dispatch(cli, &mut out).await?, 0);
            assert!(stderr.is_empty());
            Ok(serde_json::from_slice(&stdout).unwrap())
        }

        let dir = Scratch::new();
        let config = |name: &str| UnixDaemonConfig {
            data_dir: dir.path().join(name),
            socket_path: dir.path().join(name).join("localapi.sock"),
            operator_uid: None,
        };
        let source = config("source");
        let target = config("target");
        let resource = ResourceConfig {
            replacement: Some(vec![]),
            ..Default::default()
        };
        let old = source.data_dir.join("node");
        let issuer =
            NativeClient::create_with_resources(&old, Ipv4Addr::LOCALHOST, resource.clone())
                .await
                .unwrap();
        issuer.mark_recovery_exported().await.unwrap();
        issuer.acknowledge_recovery_saved().await.unwrap();
        let invitation = issuer
            .issue_precode(miocube_native::service_policy::now() + 300, Some(1))
            .await
            .unwrap();
        let peer = NativeClient::join_with_resources(
            dir.path().join("peer"),
            &invitation,
            Ipv4Addr::LOCALHOST,
            resource,
        )
        .await
        .unwrap();
        assert_eq!(
            peer.request_admission(&invitation).await.unwrap(),
            miocube_native::manual_admission::AdmissionStage::Complete
        );
        let identity = NodeId::from_bytes(*issuer.status().await.node.node_id.as_bytes());
        issuer.close().await.unwrap();

        let password = dir.path().join("password");
        fs::write(&password, PASSWORD).unwrap();
        let archive = dir.path().join("replacement");
        let (stop_source, source_task) = start(&source).await;
        let (stop_target, target_task) = start(&target).await;
        {
            let _secret_guard = super::SECRET_TEST_LOCK.lock().await;
            invoke(&source, command("replace-export", &archive, &password))
                .await
                .unwrap();
        }
        let inspect = || parse("admin replace-status").unwrap();
        let paused = invoke(&source, inspect()).await.unwrap();
        assert_eq!(paused["stage"], "source_paused");
        let receipt = dir.path().join("receipt");
        let at = |action: &str| {
            Cli::try_parse_from([
                "miocube".as_ref(),
                "admin".as_ref(),
                action.as_ref(),
                receipt.as_os_str(),
            ])
            .unwrap()
        };
        assert!(invoke(&target, at("replace-receipt")).await.is_err());
        assert!(!receipt.exists());
        {
            let _secret_guard = super::SECRET_TEST_LOCK.lock().await;
            invoke(&target, command("replace-import", &archive, &password))
                .await
                .unwrap();
        }
        stop_target.cancel();
        target_task.await.unwrap().unwrap();
        assert!(old.join("node.key").is_file());
        assert!(!old.join("replacement.retired").exists());

        // Supply a deterministic loopback contact, not a discovery timing assumption.
        let restored = NativeClient::open(target.data_dir.join("node"), Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        assert_eq!(
            restored.status().await.node.node_id.as_bytes(),
            identity.as_bytes()
        );
        restored
            .complete_node_replacement(peer.address())
            .await
            .unwrap();
        let original = restored.replacement_receipt().await.unwrap();
        restored.close().await.unwrap();
        let (stop_target, target_task) = start(&target).await;
        let ready = invoke(&target, inspect()).await.unwrap();
        assert_eq!(ready["stage"], "target_ready");
        assert_eq!(ready["package_id"], paused["package_id"]);
        assert_eq!(ready.as_object().unwrap().len(), 3);
        invoke(&target, at("replace-receipt")).await.unwrap();
        assert!(invoke(&target, at("replace-receipt")).await.is_err());
        let bytes = fs::read(&receipt).unwrap();
        assert_eq!(
            serde_json::from_slice::<miocube_core::node_backup::ReplacementReceipt>(&bytes)
                .unwrap(),
            original
        );
        let mut wrong = original.clone();
        wrong.signature[0] ^= 1;
        fs::write(&receipt, serde_json::to_vec(&wrong).unwrap()).unwrap();
        assert!(invoke(&source, at("replace-finalize")).await.is_err());
        assert!(old.join("node.key").is_file());
        fs::write(&receipt, &bytes).unwrap();
        for _ in 0..2 {
            let retired = invoke(&source, at("replace-finalize")).await.unwrap();
            assert_eq!(retired["stage"], "source_retired");
            assert_eq!(retired["package_id"], paused["package_id"]);
            assert!(!old.join("node.key").exists());
            assert_eq!(fs::read(old.join("replacement.retired")).unwrap(), bytes);
        }
        let status = invoke(&target, parse("status").unwrap()).await.unwrap();
        assert_eq!(status["snapshot"]["node_id"], identity.to_string());
        stop_target.cancel();
        stop_source.cancel();
        target_task.await.unwrap().unwrap();
        source_task.await.unwrap().unwrap();
        peer.close().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn complete_download_of_a_truncated_envelope_is_not_published() {
        let _secret_guard = super::SECRET_TEST_LOCK.lock().await;
        let dir = Scratch::new();
        let password = dir.path().join("password");
        fs::write(&password, PASSWORD).unwrap();
        let path = dir.path().join("not-a-backup");
        let socket = dir.path().join("control.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let mut cli = command("export", &path, &password);
        cli.endpoint.socket = Some(socket);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut out = Output::new(false, &mut stdout, &mut stderr);
        let host = async {
            let (mut pipe, _) = listener.accept().await.unwrap();
            let request = read_envelope(&mut pipe).await;
            assert!(
                !serde_json::to_string(&request)
                    .unwrap()
                    .contains("not-a-backup")
            );
            message(
                &mut pipe,
                LocalApiServerMessage::Response {
                    request_id: request.request_id,
                    result: LocalApiResponse::ArchiveReady { length: 1 },
                },
            )
            .await;
            for chunk in [b"{".as_slice(), &[]] {
                write_binary_frame_with_timeout(
                    &mut pipe,
                    BinaryChannelKind::LocalApiStream,
                    chunk,
                    WRITE_TIMEOUT,
                )
                .await
                .unwrap();
            }
        };
        let (result, ()) = tokio::join!(crate::dispatch(cli, &mut out), host);
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("invalid encrypted node archive")
        );
        assert!(stdout.is_empty());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn oversized_input_is_rejected_before_connection() {
        let dir = Scratch::new();
        let path = dir.path().join("oversized");
        fs::File::create(&path)
            .unwrap()
            .set_len(MAX_NODE_BACKUP_FILE_LEN as u64 + 1)
            .unwrap();
        let cli = command("import", &path, &dir.path().join("absent"));
        let error = crate::dispatch(
            cli,
            &mut Output::new(false, &mut Vec::new(), &mut Vec::new()),
        )
        .await
        .unwrap_err();
        assert_eq!(error.exit, Exit::Usage);
        assert!(
            error
                .to_string()
                .contains(&MAX_NODE_BACKUP_FILE_LEN.to_string())
        );
    }
}

// A regular member's worker can advance this transient state before the next RPC.
#[test]
fn switched_before_departure_is_not_an_absent_migration() {
    use miocube_types::host_ipc::{
        LocalApiAdminResult, LocalApiMigrationPhase, LocalApiMigrationProgressDto,
        LocalApiSourceExit,
    };
    use serde_json::json;

    let destination = NetworkId {
        root: VerifyingKeyId::from_bytes([1; 32]),
        genesis: DigestId::from_bytes([2; 32]),
    };
    let response = LocalApiResponse::AdminAction {
        result: LocalApiAdminResult::MigrationStatus {
            progress: Some(LocalApiMigrationProgressDto {
                phase: LocalApiMigrationPhase::Switched,
                destination,
                source_exit: LocalApiSourceExit::NotStarted,
            }),
        },
    };
    for line in ["admin migrate", "admin migrate --json"] {
        let cli = parse(line).unwrap();
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut out = Output::new(cli.json, &mut stdout, &mut stderr);
        assert_eq!(out.response(&response, false).unwrap(), Exit::Ok);
        assert!(stderr.is_empty());
        if cli.json {
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&stdout).unwrap(),
                json!({
                    "status": "admin_action",
                    "result": {
                        "kind": "migration_status",
                        "progress": {
                            "phase": "Switched",
                            "destination": destination,
                            "source_exit": {"stage": "NotStarted"}
                        }
                    }
                })
            );
        } else {
            assert_eq!(
                String::from_utf8(stdout).unwrap(),
                format!(
                    "Migration: Switched\nDestination: {}/{}\nSource exit: NotStarted\n",
                    destination.root, destination.genesis
                )
            );
        }
    }
}

#[cfg(unix)]
mod migration {
    use super::*;
    use miocube_native::{
        device_operation::DeviceAction,
        manual_admission::{AdmissionRequest, AdmissionStage},
        native_client::{NativeClient, SourceExit},
        resources::{ResourceConfig, ResourceTable},
        service_policy::now,
    };
    use serde_json::{Value, json};
    use std::{net::Ipv4Addr, sync::Arc};
    use tokio::time::{sleep, timeout};

    const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;

    fn resources() -> ResourceConfig {
        let mut config = ResourceConfig::with_defaults(ResourceTable {
            revision: 1,
            resources: vec![],
        });
        config.udp_direct_disabled = true;
        config.tcp_listen = Some((LOCAL, 0).into());
        config
    }

    async fn create(path: &Path) -> NativeClient {
        let client = NativeClient::create_with_resources(path, LOCAL, resources())
            .await
            .unwrap();
        {
            let _secret_guard = super::SECRET_TEST_LOCK.lock().await;
            client
                .export_recovery_card(Some("test-passphrase"))
                .await
                .unwrap();
        }
        client.acknowledge_recovery_saved().await.unwrap();
        client
    }

    fn host(path: &Path, client: Arc<NativeClient>) -> LocalApiServer {
        LocalApiServer::with_client(
            client,
            path.to_owned(),
            LocalApiHostMode::Standalone,
            None,
            Default::default(),
        )
    }

    async fn check(server: &LocalApiServer, text: &str, progress: Value) {
        assert_eq!(
            run_local_cli(server, "admin migrate").await,
            (0, text.to_owned())
        );
        let (exit, json) = run_local_cli(server, "admin migrate --json").await;
        assert_eq!(exit, 0);
        assert_eq!(
            serde_json::from_str::<Value>(&json).unwrap(),
            json!({
                "status": "admin_action",
                "result": {"kind": "migration_status", "progress": progress}
            })
        );
    }

    async fn check_progress(
        server: &LocalApiServer,
        destination: NetworkId,
        phase: &str,
        exit_text: &str,
        source_exit: Value,
    ) {
        check(
            server,
            &format!(
                "Migration: {phase}\nDestination: {}/{}\nSource exit: {exit_text}\n",
                destination.root, destination.genesis
            ),
            json!({"phase": phase, "destination": destination, "source_exit": source_exit}),
        )
        .await;
    }

    async fn request_migration(mover: &NativeClient, target: &NativeClient) -> AdmissionRequest {
        mover
            .begin_network_migration(&target.invitation().await.unwrap())
            .await
            .unwrap();
        timeout(Duration::from_secs(20), async {
            loop {
                if let Some(request) = target.requests().await.unwrap().pop() {
                    break request;
                }
                sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("destination did not receive the migration request")
    }

    async fn wait_for_exit(client: &NativeClient, expected: SourceExit) {
        timeout(Duration::from_secs(30), async {
            while client.migration_progress().unwrap().source_exit != expected {
                sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "expected {expected:?}, got {:?}",
                client.migration_progress()
            )
        });
    }

    #[tokio::test]
    async fn admin_migrate_tracks_confirmation_offline_delivery_and_reopened_receipt() {
        let dir = Scratch::new();
        let path = dir.path().join("source");
        let peer_path = dir.path().join("peer");
        let mover = Arc::new(create(&path).await);
        let target = create(&dir.path().join("target")).await;
        let destination = target.status().await.node.anchor.into();

        // Keep the advertised listener stable across the old member's offline interval.
        let code = mover.issue_precode(now() + 300, Some(1)).await.unwrap();
        let mut config = resources();
        let listener = std::net::TcpListener::bind((LOCAL, 0)).unwrap();
        config.tcp_listen = Some(listener.local_addr().unwrap());
        drop(listener);
        let peer = NativeClient::join_with_resources(&peer_path, &code, LOCAL, config)
            .await
            .unwrap();
        assert_eq!(
            peer.request_admission(&code).await.unwrap(),
            AdmissionStage::Complete
        );
        let recipient = peer.status().await.node.node_id;
        mover.ping(peer.address()).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while !path.join("member.contacts.json").try_exists().unwrap() {
                sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("source peer contact was not saved");

        let server = host(&path, mover.clone());
        let request = request_migration(&mover, &target).await;
        target.approve(&request).await.unwrap();
        wait_for_exit(&mover, SourceExit::GenesisConfirmationRequired).await;
        check_progress(
            &server,
            destination,
            "Switched",
            "GenesisConfirmationRequired",
            json!({"stage": "GenesisConfirmationRequired"}),
        )
        .await;
        peer.close().await.unwrap();
        let confirmed = mover.confirm_migration_source_exit(None).await.unwrap();
        let SourceExit::PendingDelivery { record } = confirmed.source_exit else {
            panic!("offline peer cannot have acknowledged departure: {confirmed:?}");
        };
        let digest = DigestId::from_bytes(*record.as_bytes());
        check_progress(
            &server,
            destination,
            "Switched",
            &format!("PendingDelivery\nRecord: {digest}"),
            json!({"stage": "PendingDelivery", "record": digest}),
        )
        .await;
        let peer = NativeClient::open(&peer_path, LOCAL).await.unwrap();
        wait_for_exit(&mover, SourceExit::Delivered { record, recipient }).await;
        server.shutdown().await;
        drop(mover);
        peer.close().await.unwrap();
        target.close().await.unwrap();

        let server = host(
            &path,
            Arc::new(NativeClient::open(&path, LOCAL).await.unwrap()),
        );
        let recipient = VerifyingKeyId::from_bytes(*recipient.as_bytes());
        check_progress(
            &server,
            destination,
            "SourceExited",
            &format!("Delivered\nRecord: {digest}\nRecipient: {recipient}"),
            json!({"stage": "Delivered", "record": digest, "recipient": recipient}),
        )
        .await;
        server.shutdown().await;
    }

    #[tokio::test]
    async fn admin_migrate_distinguishes_absence_preparation_and_removal_without_delivery() {
        let dir = Scratch::new();
        let path = dir.path().join("source");
        let mover = Arc::new(create(&path).await);
        let target = create(&dir.path().join("target")).await;
        let destination = target.status().await.node.anchor.into();
        let server = host(&path, mover.clone());
        check(&server, "No migration.\n", Value::Null).await;
        let request = request_migration(&mover, &target).await;
        check_progress(
            &server,
            destination,
            "Preparing",
            "NotStarted",
            json!({"stage": "NotStarted"}),
        )
        .await;

        // A signed removal before the switch ends membership without a Leave receipt.
        let local = mover.status().await.node.node_id;
        let removal = mover
            .propose_device_operation(DeviceAction::RemoveMember, local)
            .await
            .unwrap();
        let id = serde_json::from_value(removal["operation"]["id"].clone()).unwrap();
        mover.confirm_device_operation(id).await.unwrap();
        target.approve(&request).await.unwrap();
        wait_for_exit(&mover, SourceExit::MembershipAlreadyEnded).await;
        check_progress(
            &server,
            destination,
            "SourceExited",
            "MembershipAlreadyEnded",
            json!({"stage": "MembershipAlreadyEnded"}),
        )
        .await;
        server.shutdown().await;
        target.close().await.unwrap();
    }
}

#[tokio::test]
async fn pair_current_reads_the_same_listener_and_does_not_open_another() {
    use miocube_native::invitation_pairing::PairingInfo;

    let dir = Scratch::new();
    let server = LocalApiServer::unconfigured(
        dir.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        Default::default(),
    );
    let absent = (0, "No active pairing.\n".to_owned());
    assert_eq!(run_local_cli(&server, "pair --current").await, absent);
    let (exit, code) = run_local_cli(&server, "pair").await;
    assert_eq!(exit, 0);
    let original = PairingInfo::decode(code.trim().as_bytes()).unwrap();
    let (exit, code) = run_local_cli(&server, "pair --current").await;
    assert_eq!(exit, 0);
    let current = PairingInfo::decode(code.trim().as_bytes()).unwrap();
    assert_eq!(original.session_id(), current.session_id());
    assert_eq!(run_local_cli(&server, "pair --cancel").await.0, 0);
    assert_eq!(run_local_cli(&server, "pair --current").await, absent);
    server.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn rotation_status_and_explicit_reconfirmation_use_the_same_round() {
    use miocube_types::host_ipc::{
        LocalApiAdminAction as Action, LocalApiAdminResult as AdminResult,
        LocalApiRotationConfirmation as Confirmation, LocalApiRotationPhase as Phase,
        LocalApiRotationProgressDto,
    };

    let dir = Scratch::new();
    let socket = dir.path().join("control.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let id = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    let id_hex = "000102030405060708090a0b0c0d0e0f";
    let initiator = VerifyingKeyId::from_bytes([7; 32]);
    let serve = async {
        for step in 0..5 {
            let (mut pipe, _) = listener.accept().await.unwrap();
            let envelope = read_envelope(&mut pipe).await;
            let LocalApiRequest::AdminAction { action } = envelope.request else {
                panic!("expected rotation action");
            };
            let result = match (step, action) {
                (0 | 1 | 4, Action::RotationStatus) => LocalApiResponse::AdminAction {
                    result: AdminResult::RotationStatus {
                        progress: Some(LocalApiRotationProgressDto {
                            id,
                            initiator,
                            pending_peers: vec![],
                            phase: if step == 4 {
                                Phase::Complete
                            } else {
                                Phase::Distributing
                            },
                            confirmation: if step == 4 {
                                Confirmation::NotApplicable
                            } else {
                                Confirmation::Required
                            },
                        }),
                    },
                },
                (2, Action::RotationTrigger) => LocalApiResponse::Error {
                    code: LocalApiErrorCode::Conflict,
                    message: "rotation in progress".into(),
                },
                (3, Action::RotationConfirm { id: actual }) => {
                    assert_eq!(actual, id);
                    LocalApiResponse::Ok
                }
                (_, action) => panic!("unexpected rotation action: {action:?}"),
            };
            message(
                &mut pipe,
                LocalApiServerMessage::Response {
                    request_id: envelope.request_id,
                    result,
                },
            )
            .await;
        }
    };
    let commands = async {
        for (step, line) in [
            "admin rotate",
            "admin rotate --json",
            "admin rotate --trigger",
            &format!("admin rotate --confirm {id_hex}"),
            "admin rotate",
        ]
        .into_iter()
        .enumerate()
        {
            let mut cli = parse(line).unwrap();
            cli.endpoint.socket = Some(socket.clone());
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let result =
                super::dispatch(cli, &mut Output::new(step == 1, &mut stdout, &mut stderr)).await;
            let text = String::from_utf8(stdout).unwrap();
            match step {
                0 => {
                    assert_eq!(result.unwrap(), 0);
                    assert!(text.contains("Peers pending: 0"));
                    assert!(text.contains(&format!("--confirm {id_hex}")));
                }
                1 => {
                    assert_eq!(result.unwrap(), 0);
                    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(value["result"]["progress"]["id"], serde_json::json!(id));
                    assert_eq!(value["result"]["progress"]["confirmation"], "required");
                }
                2 => assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("rotation in progress")
                ),
                3 => assert_eq!(result.unwrap(), 0),
                4 => {
                    assert_eq!(result.unwrap(), 0);
                    assert!(text.contains("Rotation: complete"));
                    assert!(!text.contains("--confirm"));
                }
                _ => unreachable!(),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(serve, commands)
    })
    .await
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn guest_cli_reports_each_scope_and_preserves_partial_success() {
    use std::{net::Ipv4Addr, sync::Arc};

    use miocube_native::{
        local_api::host_features::read_host_features,
        native_client::NativeClient,
        resources::{ResourceConfig, ResourceTable},
        service_policy::{GuestInvitation, Service, ServiceRule, now},
    };

    let dir = Scratch::new();
    let node_dir = dir.path().join("node");
    let client = Arc::new(
        NativeClient::create_with_resources(
            &node_dir,
            Ipv4Addr::LOCALHOST,
            ResourceConfig::with_defaults(ResourceTable {
                revision: 1,
                resources: vec![],
            }),
        )
        .await
        .unwrap(),
    );
    {
        let _secret_guard = SECRET_TEST_LOCK.lock().await;
        client
            .export_recovery_card_to(dir.path().join("card"), Some("test-passphrase"))
            .await
            .unwrap();
    }
    client.acknowledge_recovery_saved().await.unwrap();
    let provider = client.status().await.node.node_id;
    for service in [Service::Files, Service::Terminal] {
        client
            .set_service_rule(
                provider,
                service,
                None,
                ServiceRule {
                    guests: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    let server = LocalApiServer::with_client(
        client.clone(),
        dir.path().to_owned(),
        LocalApiHostMode::Standalone,
        None,
        Default::default(),
    );

    let before = now();
    let (exit, text) = run_local_cli(
        &server,
        "invite --guest --service files --ttl 300 --alias visitor",
    )
    .await;
    assert_eq!(exit, 0);
    let mut lines = text.lines();
    let header = lines.next().unwrap();
    let single = GuestInvitation::decode(lines.next().unwrap().as_bytes()).unwrap();
    assert!(lines.next().is_none());
    let details = single.details().unwrap();
    assert_eq!(details.service, Service::Files);
    assert!((before + 300..=now() + 300).contains(&details.expires));
    assert!(header.contains(&single.id().to_string()));
    assert!(header.contains(&(details.expires * 1000).to_string()));
    let guests = read_host_features(&client, false, false)
        .await
        .guests
        .unwrap();
    assert_eq!(guests.len(), 1);
    assert_eq!(guests[0].id.to_string(), single.id().to_string());
    assert_eq!(guests[0].alias.as_deref(), Some("visitor"));
    assert_eq!(guests[0].expires_at_unix_ms, details.expires * 1000);

    let (exit, json) = run_local_cli(
        &server,
        "invite --guest --service terminal --service files --ttl 900 --alias guest --json",
    )
    .await;
    assert_eq!(exit, 0);
    let batch: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(batch["status"], "guest_invitations");
    let items = batch["outcomes"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_ne!(items[0]["guest_id"], items[1]["guest_id"]);
    for (item, service) in items.iter().zip([Service::Terminal, Service::Files]) {
        assert_eq!(item["status"], "issued");
        assert_eq!(item["service"], serde_json::json!(service));
        let link = item["invitation_text"].as_str().unwrap();
        let invite = GuestInvitation::decode(link.as_bytes()).unwrap();
        let details = invite.details().unwrap();
        assert_eq!(details.service, service);
        assert_eq!(item["guest_id"], invite.id().to_string());
        assert_eq!(item["expires_at_unix_ms"], details.expires * 1000);
    }

    let (exit, json) = run_local_cli(
        &server,
        "invite --guest --service files --service clipboard --service notifications --ttl 120 --json",
    )
    .await;
    assert_eq!(exit, Exit::Failed as i32);
    let mixed: serde_json::Value = serde_json::from_str(&json).unwrap();
    let items = mixed["outcomes"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["status"], "issued");
    let link = items[0]["invitation_text"].as_str().unwrap();
    let issued = GuestInvitation::decode(link.as_bytes()).unwrap();
    assert_eq!(issued.details().unwrap().service, Service::Files);
    assert_eq!(items[0]["guest_id"], issued.id().to_string());
    assert_eq!(
        items[1],
        serde_json::json!({
            "service": "clipboard", "status": "rejected", "code": "permission_denied",
            "message": "guest sharing disabled by effective rule"
        })
    );
    assert_eq!(
        items[2],
        serde_json::json!({
            "service": "notifications", "status": "rejected", "code": "invalid_argument",
            "message": "this service does not support guest invitations"
        })
    );
    let (exit, text) =
        run_local_cli(&server, "invite --guest --service notifications --ttl 120").await;
    assert_eq!(exit, Exit::Failed as i32);
    assert!(text.contains(
        "notifications: rejected (invalid_argument): this service does not support guest invitations"
    ));
    let (exit, text) = run_local_cli(
        &server,
        "invite --guest --service clipboard --service web --ttl 120",
    )
    .await;
    assert_eq!(exit, Exit::Failed as i32);
    for service in ["clipboard", "web"] {
        assert!(text.contains(&format!(
            "{service}: rejected (permission_denied): guest sharing disabled by effective rule"
        )));
    }
    let guests = read_host_features(&client, false, false)
        .await
        .guests
        .unwrap();
    assert_eq!(guests.len(), 4);
    let grant = guests
        .iter()
        .find(|g| g.id.to_string() == issued.id().to_string())
        .unwrap();
    assert!(!grant.ended && grant.node.is_none() && grant.expires_at_unix_ms > now() * 1000);
    server.shutdown().await;
}

struct FilePair {
    provider: std::sync::Arc<miocube_native::native_client::NativeClient>,
    sender: std::sync::Arc<miocube_native::native_client::NativeClient>,
    download_server: LocalApiServer,
    upload_server: LocalApiServer,
    peer: String,
}

async fn file_pair(dir: &Scratch) -> FilePair {
    use std::{net::Ipv4Addr, sync::Arc};

    use miocube_native::{
        manual_admission::AdmissionStage,
        native_client::{FileReceiveFolder, NativeClient},
        resources::{ResourceConfig, ResourceTable},
        service_policy::{self, Service, ServiceRule},
    };

    let provider_path = dir.path().join("provider");
    let sender_path = dir.path().join("sender");
    let inbox = dir.path().join("inbox");
    fs::create_dir(&inbox).unwrap();
    let mut config = ResourceConfig::with_defaults(ResourceTable {
        revision: 1,
        resources: vec![],
    });
    config.business_channel.recovery_ms = 1_200;
    let provider = Arc::new(
        NativeClient::create_with_resources(&provider_path, Ipv4Addr::LOCALHOST, config.clone())
            .await
            .unwrap(),
    );
    let download_server = LocalApiServer::with_client(
        provider.clone(),
        provider_path,
        LocalApiHostMode::Standalone,
        None,
        Default::default(),
    );
    {
        let _secret_guard = SECRET_TEST_LOCK.lock().await;
        provider
            .export_recovery_card_to(dir.path().join("card"), Some("test-passphrase"))
            .await
            .unwrap();
    }
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut out = Output::new(true, &mut stdout, &mut stderr);
    with_local_api(&download_server, async |mut client| {
        assert_eq!(
            dispatch_request(
                &mut client,
                LocalApiRequest::AcknowledgeRecoverySaved,
                &mut out
            )
            .await
            .unwrap(),
            Exit::Ok,
        );
    })
    .await;

    let invitation = provider
        .issue_precode(service_policy::now() + 300, Some(1))
        .await
        .unwrap();
    let sender = Arc::new(
        NativeClient::join_with_resources(&sender_path, &invitation, Ipv4Addr::LOCALHOST, config)
            .await
            .unwrap(),
    );
    assert_eq!(
        sender.request_admission(&invitation).await.unwrap(),
        AdmissionStage::Complete
    );
    let provider_id = provider.status().await.node.node_id;
    provider
        .set_service_rule(
            provider_id,
            Service::Files,
            None,
            ServiceRule {
                allowed: [sender.status().await.node.node_id].into_iter().collect(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    provider
        .set_file_receive_folder(FileReceiveFolder::ChosenDirectory(inbox))
        .await
        .unwrap();
    provider.enable_preferred_files().await.unwrap();
    sender.sync_services(provider.address()).await.unwrap();
    let peer = NodeId::from_bytes(*provider_id.as_bytes()).to_string();
    let upload_server = LocalApiServer::with_client(
        sender.clone(),
        sender_path,
        LocalApiHostMode::Standalone,
        None,
        Default::default(),
    );
    FilePair {
        provider,
        sender,
        download_server,
        upload_server,
        peer,
    }
}

#[tokio::test]
async fn cli_invite_without_options_still_issues_a_one_time_code() {
    use miocube_native::{native_client::ClientInvitation, precode::Precode};

    let dir = Scratch::new();
    let pair = file_pair(&dir).await;
    let (exit, text) = run_local_cli(&pair.download_server, "invite").await;
    assert_eq!(exit, 0);
    let invitation = ClientInvitation::decode(text.trim().as_bytes()).unwrap();
    let code = invitation
        .precode_bytes()
        .unwrap()
        .expect("missing one-time code");
    Precode::decode(&code).expect("invalid one-time code");
    pair.download_server.shutdown().await;
    pair.upload_server.shutdown().await;
}

#[tokio::test]
async fn network_policy_prefs_and_daily_subprefs_round_trip_through_the_cli() {
    let dir = Scratch::new();
    let pair = file_pair(&dir).await;
    let server = &pair.upload_server;
    let peer = &pair.peer;

    let (exit, json) = run_local_cli(server, "network-policy show --json").await;
    assert_eq!(exit, 0, "network-policy show failed: {json}");
    let policy_val: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(policy_val["status"], "network_policy");
    assert!(policy_val["snapshot"]["data_relays"].is_array());
    assert!(policy_val["snapshot"]["signaling"].is_array());
    assert!(policy_val["snapshot"]["observation"].is_array());

    let (exit, json) = run_local_cli(
        server,
        "network-prefs set --pause-member-relay-on-metered off --json",
    )
    .await;
    assert_eq!(exit, 0, "network-prefs set failed: {json}");
    let prefs_val: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(prefs_val["status"], "network_prefs");
    assert_eq!(prefs_val["prefs"]["pause_member_relay_on_metered"], false);
    assert_eq!(prefs_val["prefs"]["egress_mode"], "physical_preferred");

    let (exit, json) = run_local_cli(
        server,
        "network-prefs set --egress-mode strict-system-tunnel --json",
    )
    .await;
    assert_eq!(exit, 0, "network-prefs set strict-system-tunnel failed: {json}");
    let prefs_val: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(prefs_val["status"], "network_prefs");
    assert_eq!(prefs_val["prefs"]["egress_mode"], "strict_system_tunnel");
    assert_eq!(prefs_val["prefs"]["pause_member_relay_on_metered"], false);

    let (exit, json) = run_local_cli(
        server,
        "network-prefs set --egress-mode physical-preferred --json",
    )
    .await;
    assert_eq!(exit, 0, "network-prefs set physical-preferred failed: {json}");
    let prefs_val: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(prefs_val["status"], "network_prefs");
    assert_eq!(prefs_val["prefs"]["egress_mode"], "physical_preferred");

    let (exit, text) = run_local_cli(server, "network-prefs show").await;
    assert_eq!(exit, 0, "network-prefs show failed: {text}");
    assert!(
        text.contains("egress_mode=physical_preferred"),
        "expected egress_mode in human output, got: {text}"
    );

    let (exit, json) = run_local_cli(
        server,
        "daily-subprefs set --clipboard-images off --notification-sound off --sync-lock-screen on --json",
    )
    .await;
    assert_eq!(exit, 0, "daily-subprefs set failed: {json}");
    let sub_val: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(sub_val["status"], "daily_subprefs");
    assert_eq!(sub_val["subprefs"]["clipboard_allow_images"], false);
    assert_eq!(sub_val["subprefs"]["notification_sound_enabled"], false);
    assert_eq!(sub_val["subprefs"]["desktop_input_sync_lock_screen"], true);

    let (exit, json) = run_local_cli(server, &format!("links reprobe {peer} --json")).await;
    assert_eq!(exit, 0, "links reprobe failed: {json}");
    let reprobe_val: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(reprobe_val["status"], "ok");

    pair.download_server.shutdown().await;
    pair.upload_server.shutdown().await;
}

#[tokio::test]
async fn notification_acl_and_status_round_trip_through_the_cli() {
    let dir = Scratch::new();
    let pair = file_pair(&dir).await;
    let server = &pair.upload_server;
    let peer = &pair.peer;
    for (state, rule) in [("on", "deny"), ("off", "allow")] {
        let (exit, text) =
            run_local_cli(server, &format!("acl service notifications {state}")).await;
        assert_eq!(exit, 0);
        assert_eq!(text.trim(), "OK");
        let (exit, json) = run_local_cli(
            server,
            &format!("acl peer {peer} notifications {rule} --json"),
        )
        .await;
        assert_eq!(exit, 0);
        let result: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(result["status"], "ok");

        let (exit, text) = run_local_cli(server, "acl show").await;
        assert_eq!(exit, 0);
        let row = text
            .lines()
            .find(|line| line.starts_with("notifications"))
            .unwrap();
        // Subtractive ACL (`members: true` when enabled via `acl service ... on`):
        // `deny` records an explicit exclusion; `allow` clears that exclusion without
        // storing a redundant explicit allow entry.
        let expected_rule = format!("{peer}:{rule}");
        if rule == "deny" {
            assert_eq!(
                row.split_whitespace().collect::<Vec<_>>(),
                ["notifications", state, expected_rule.as_str()]
            );
        } else {
            assert_eq!(
                row.split_whitespace().collect::<Vec<_>>(),
                ["notifications", state]
            );
        }
        let (exit, json) = run_local_cli(server, "acl show --json").await;
        assert_eq!(exit, 0);
        let acl: serde_json::Value = serde_json::from_str(&json).unwrap();
        let row = acl["services"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["service"] == "notifications")
            .unwrap();
        assert_eq!(row["enabled"], state == "on");
        if rule == "deny" {
            assert_eq!(row["peer_rules"][peer.as_str()], false);
        } else {
            assert!(row["peer_rules"].get(peer.as_str()).is_none());
        }

        let (exit, json) = run_local_cli(server, "status --json").await;
        assert_eq!(exit, 0);
        let status: serde_json::Value = serde_json::from_str(&json).unwrap();
        let notifications = &status["snapshot"]["notifications"];
        assert_eq!(notifications["enabled"], state == "on");
        let (exit, text) = run_local_cli(server, "status").await;
        assert_eq!(exit, 0);
        assert!(text.contains(&format!(
            "Notifications: {state}  capture: {}  receive: {}  active subscriptions: 0",
            notifications["capture"].as_str().unwrap(),
            notifications["receive"].as_str().unwrap()
        )));
    }
    server.shutdown().await;
    pair.download_server.shutdown().await;
}

async fn approve_upload(provider: &miocube_native::native_client::NativeClient, name: &str) {
    use miocube_native::file_transfer::FileState;

    loop {
        if let Some(task) = provider
            .file_tasks()
            .into_iter()
            .find(|task| task.name == name && task.direction == "receive")
        {
            if task.state == FileState::AwaitingApproval {
                assert!(provider.approve_file(&task.id).unwrap());
                return;
            }
            if task.state == FileState::Complete {
                return;
            }
            assert!(!task.state.terminal(), "receive failed: {task:?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn real_local_api_sends_and_receives_empty_and_nonempty_files() {
    use crate::output::{UploadReport, UploadResult};
    use miocube_native::file_transfer::FileState;
    use miocube_types::host_ipc::LocalApiUploadOutcome;

    let dir = Scratch::new();
    tokio::time::timeout(Duration::from_secs(60), async {
        let FilePair {
            provider,
            sender,
            download_server,
            upload_server,
            peer,
        } = file_pair(&dir).await;
        let download_dir = dir.path().join("download");
        fs::create_dir(&download_dir).unwrap();
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut out = Output::new(true, &mut stdout, &mut stderr);
        for (name, body, digest) in [
            ("empty.txt", b"".as_slice(), EMPTY_SHA256),
            ("hello.txt", b"hello".as_slice(), HELLO_SHA256),
        ] {
            let source = dir.path().join(name);
            fs::write(&source, body).unwrap();
            let mut report = UploadReport {
                path: source.to_string_lossy(),
                task_id: None,
                result: UploadResult::NotAttempted,
            };
            let send = with_local_api(&upload_server, async |host| {
                // Inspect the actual request and payload en route to LocalAPI.
                let (client, tap) = tokio::io::duplex(8192);
                let (mut requests, mut replies) = tokio::io::split(tap);
                let (mut from_host, mut to_host) = tokio::io::split(host);
                let forward = async {
                    let envelope = read_envelope(&mut requests).await;
                    let LocalApiRequest::OpenStream {
                        stream:
                            LocalApiStreamSpec::FileSend {
                                peer: target,
                                relative_name,
                                total_bytes,
                                sha256_hex,
                            },
                    } = &envelope.request
                    else {
                        panic!("expected FileSend");
                    };
                    assert_eq!(target, &peer);
                    assert_eq!(relative_name, name);
                    assert_eq!(*total_bytes, body.len() as u64);
                    assert_eq!(sha256_hex, digest);
                    write_json_frame_with_timeout(&mut to_host, &envelope, WRITE_TIMEOUT)
                        .await
                        .unwrap();
                    if !body.is_empty() {
                        let frame = FrameReader::new().read_frame(&mut requests).await.unwrap();
                        let IpcFrame::Binary(data) = frame else {
                            panic!("expected binary upload");
                        };
                        assert_eq!(data.channel, BinaryChannelKind::LocalApiStream);
                        assert_eq!(data.payload, body);
                        write_binary_frame_with_timeout(
                            &mut to_host,
                            data.channel,
                            &data.payload,
                            WRITE_TIMEOUT,
                        )
                        .await
                        .unwrap();
                    }
                    assert_eq!(
                        requests.read(&mut [0]).await.unwrap(),
                        0,
                        "unexpected trailer"
                    );
                };
                let (result, (), copied) = tokio::join!(
                    Upload::open(&source, UploadTarget::Peer(&peer))
                        .unwrap()
                        .send(
                            crate::file_stream::Destination::Peer(peer.parse().unwrap()),
                            client,
                            &mut out,
                            &mut report
                        ),
                    forward,
                    tokio::io::copy(&mut from_host, &mut replies),
                );
                result.unwrap();
                copied.unwrap();
            });
            tokio::join!(send, approve_upload(&provider, name));
            let task = provider
                .file_tasks()
                .into_iter()
                .find(|task| task.name == name && task.direction == "receive")
                .unwrap();
            assert_eq!(task.state, FileState::Complete);
            assert_eq!(task.receipt.as_ref().unwrap().sha256, digest);
            assert_eq!(report.task_id.as_ref(), Some(&task.id));
            let UploadResult::Transfer(LocalApiUploadOutcome::Completed { receipt }) =
                report.result
            else {
                panic!("expected confirmed save");
            };
            assert_eq!(Some(&receipt), task.receipt.as_ref());
            assert_eq!(fs::read(task.saved_receive_path().unwrap()).unwrap(), body);
            let (record, path, size) = with_local_api(&download_server, async |mut client| {
                let response =
                    crate::transport::call(&mut client, LocalApiRequest::FilesList, |event| {
                        out.event(event)
                    })
                    .await
                    .unwrap();
                let LocalApiResponse::Files { tasks } = response else {
                    panic!("expected file tasks");
                };
                let record = tasks.into_iter().find(|entry| entry.id == task.id).unwrap();
                let (path, size) =
                    crate::file_stream::receive(client, &record, &download_dir, &mut out)
                        .await
                        .unwrap();
                (record, path, size)
            })
            .await;
            assert_eq!(path, download_dir.join(name));
            assert_eq!(size, body.len() as u64);
            assert_eq!(fs::read(&path).unwrap(), body);

            if !body.is_empty() {
                let saved = task.saved_receive_path().unwrap();
                // The real server must reject both a same-length substitution and
                // a truncated source before it opens a receipt-backed stream.
                fs::remove_file(path).unwrap();
                for changed in [b"jello".as_slice(), b"hell".as_slice()] {
                    fs::write(saved, changed).unwrap();
                    let error = with_local_api(&download_server, async |client| {
                        crate::file_stream::receive(client, &record, &download_dir, &mut out).await
                    })
                    .await
                    .unwrap_err();
                    assert!(error.to_string().contains("receive receipt"), "{error}");
                    assert!(!download_dir.join(name).exists());
                    assert!(fs::read_dir(&download_dir).unwrap().all(|entry| {
                        !entry
                            .unwrap()
                            .file_name()
                            .to_string_lossy()
                            .ends_with(".partial")
                    }));
                }
            }
        }
        drop(sender);
        drop(provider);
        upload_server.shutdown().await;
        download_server.shutdown().await;
    })
    .await
    .expect("real LocalAPI file round trips stalled");
}

#[cfg(unix)]
mod upload_batch {
    use super::*;
    use miocube_native::{
        file_transfer::{FileState, FileTaskStatus},
        native_client::{FileReceiveFolder, NativeClient},
    };
    use serde_json::{Value, json};
    use std::{net::Ipv4Addr, sync::Arc};
    use tokio::net::UnixListener;

    async fn run(
        server: &LocalApiServer,
        mut cli: Cli,
        connections: usize,
    ) -> (i32, Value, String) {
        let scratch = Scratch::new();
        let socket = scratch.path().join("control.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        cli.endpoint.socket = Some(socket);
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut out = Output::new(cli.json, &mut stdout, &mut stderr);
        let serve = async move {
            for _ in 0..connections {
                let (stream, _) = listener.accept().await.unwrap();
                Box::pin(server.serve_stream(
                    stream,
                    |_| {
                        Ok(LocalApiConnectionContext {
                            tier: LocalApiAccessTier::Admin,
                            caller_id: "file-cli-test".into(),
                            transport_label: "unix".into(),
                        })
                    },
                    Default::default(),
                ))
                .await
                .unwrap();
            }
        };
        let (exit, ()) = tokio::join!(crate::dispatch(cli, &mut out), serve);
        (
            exit.unwrap(),
            serde_json::from_slice(&stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Second {
        Complete,
        Cancel,
        Cut,
        CutDisconnect,
        CutAbandon,
        CutRetained,
        LoseReceipt,
        LoseReceiptWithSource,
    }

    fn receiver(provider: &NativeClient, id: &str) -> FileTaskStatus {
        let tasks = provider.file_tasks();
        assert_eq!(tasks.len(), 2, "only A and B should be received");
        let mut matches = tasks.into_iter().filter(|task| task.name == "b.bin");
        let task = matches.next().unwrap();
        assert!(matches.next().is_none());
        assert_eq!(task.id, id);
        assert_eq!(task.direction, "receive");
        task
    }

    async fn listed(server: &LocalApiServer, id: &str) -> Value {
        let (exit, list, _) = run(server, parse("file ls --json").unwrap(), 1).await;
        assert_eq!(exit, 0);
        let tasks = list["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 2, "resume must not start another send");
        let mut matches = tasks.iter().filter(|row| row["name"] == "b.bin");
        let task = matches.next().unwrap();
        assert!(matches.next().is_none());
        assert_eq!(task["id"], id);
        assert_eq!(task["direction"], "send");
        task.clone()
    }

    fn resume_command(id: &str, path: &Path) -> Cli {
        Cli::try_parse_from([
            "miocube",
            "file",
            "resume",
            id,
            "--source",
            path.to_str().unwrap(),
            "--json",
        ])
        .unwrap()
    }

    async fn resume_source(server: &LocalApiServer, id: &str, path: &Path) -> (i32, Value) {
        let (exit, result, _) = run(server, resume_command(id, path), 1).await;
        let [outcome] = result["outcomes"].as_array().unwrap().as_slice() else {
            panic!("expected exactly one resume outcome: {result}");
        };
        assert_eq!(outcome["task_id"], id);
        (exit, outcome.clone())
    }

    // Give the host a one-byte output window at FileUploadStarted, after
    // accepting A's complete source but before it can read A's outcome.
    async fn overlapping_resumes(
        server: &LocalApiServer,
        sender: &NativeClient,
        id: &str,
        wrong: &Path,
        correct: &Path,
        disconnect: bool,
        check_paused: impl FnOnce(&Value),
    ) -> Value {
        use miocube_native::local_frame::{read_raw_frame, write_raw_frame};
        use tokio::io::AsyncWriteExt;

        let dir = Scratch::new();
        let socket = dir.path().join("late.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let mut cli = resume_command(id, wrong);
        cli.endpoint.socket = Some(socket);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut out = Output::new(true, &mut stdout, &mut stderr);
        let relay = async {
            let (mut client, _) = listener.accept().await.unwrap();
            let (mut input, host_read) = tokio::io::duplex(128 * 1024);
            let (host_write, mut output) = tokio::io::duplex(1);
            let host = Box::pin(server.serve_stream(
                tokio::io::join(host_read, host_write),
                |_| {
                    Ok(LocalApiConnectionContext {
                        tier: LocalApiAccessTier::Admin,
                        caller_id: "late-upload".into(),
                        transport_label: "unix".into(),
                    })
                },
                Default::default(),
            ));
            let drive = async {
                let (mut read, mut write) = client.split();
                let opening = async {
                    for _ in 0..2 {
                        let (kind, frame) = read_raw_frame(&mut output).await.unwrap();
                        write_raw_frame(&mut write, kind, &frame).await.unwrap();
                    }
                    output.read_u8().await.unwrap()
                };
                let first = tokio::select! {
                    byte = opening => byte,
                    result = tokio::io::copy(&mut read, &mut input) => panic!("A closed early: {result:?}"),
                };
                loop {
                    let task = listed(server, id).await;
                    if task["state"] == "paused" && task["error"] == "integrity_mismatch" {
                        check_paused(&task);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let next = resume_source(server, id, correct);
                let (exit, accepted) = if disconnect {
                    tokio::pin!(next);
                    tokio::select! {
                        result = &mut next => panic!("B finished before A disconnected: {result:?}"),
                        _ = async {
                            while !sender.file_tasks().iter().any(|t| t.id == id && t.state.active()) {
                                tokio::task::yield_now().await;
                            }
                        } => {}
                    }
                    drop(output);
                    next.await
                } else {
                    let result = next.await;
                    write.write_u8(first).await.unwrap();
                    tokio::io::copy(&mut output, &mut write).await.unwrap();
                    result
                };
                assert_eq!(exit, 0, "{accepted}");
                assert_eq!(accepted["status"], "completed");
                accepted
            };
            let (served, accepted) = tokio::join!(host, drive);
            assert_eq!(served.is_err(), disconnect);
            accepted
        };
        let (exit, accepted) = tokio::join!(crate::dispatch(cli, &mut out), relay);
        assert_ne!(exit.unwrap(), 0);
        let report: Value = serde_json::from_slice(&stdout).unwrap();
        let rejected = &report["outcomes"][0];
        assert_eq!(rejected["path"], wrong.to_str().unwrap());
        if disconnect {
            assert_eq!(rejected["status"], "unconfirmed");
        } else {
            assert_eq!(rejected["task_id"], id);
            assert_eq!(rejected["status"], "paused");
            assert_eq!(rejected["detail"], "integrity_mismatch");
        }
        accepted
    }

    async fn batch(second: Second) {
        let dir = Scratch::new();
        let FilePair {
            provider,
            mut sender,
            download_server,
            mut upload_server,
            peer,
        } = file_pair(&dir).await;
        let paths = ["a.txt", "b.bin", "c.txt"].map(|name| dir.path().join(name));
        fs::write(&paths[0], b"hello").unwrap();
        let cut = matches!(
            second,
            Second::Cut | Second::CutDisconnect | Second::CutAbandon | Second::CutRetained
        );
        let lost = matches!(second, Second::LoseReceipt | Second::LoseReceiptWithSource);
        let mut body = if cut || second == Second::Cancel {
            vec![0x92; 8 << 20]
        } else {
            vec![0x92; 23]
        };
        if cut {
            for (index, chunk) in body.chunks_mut(4096).enumerate() {
                chunk[..4].copy_from_slice(&(index as u32).to_le_bytes());
            }
        }
        fs::write(&paths[1], &body).unwrap();
        fs::write(&paths[2], b"never sent").unwrap();

        // The native test hooks belong to the dependency, not a CLI feature.
        let fault = match second {
            Second::Cut | Second::CutDisconnect | Second::CutAbandon | Second::CutRetained => {
                Some(json!({
                    "op": "file_cut_after", "name": "b.bin", "after": 262144, "permanent": true
                }))
            }
            Second::LoseReceipt | Second::LoseReceiptWithSource => Some(json!({
                "op": "file_drop_reply", "name": "b.bin", "reply": "hold_saved"
            })),
            _ => None,
        };
        if let Some(command) = fault {
            miocube_native::client_commands::dispatch(
                &provider,
                serde_json::from_value(command).expect("enable miocube-native/nat-lab-test-hooks"),
            )
            .await
            .unwrap();
        }

        let complete = second == Second::Complete;
        let inputs = &paths[..if complete { 2 } else { 3 }];
        let cli = Cli::try_parse_from(
            ["miocube", "file", "send", peer.as_str()]
                .into_iter()
                .chain(inputs.iter().map(|path| path.to_str().unwrap()))
                .chain(["--json"]),
        )
        .unwrap();
        let receive = async {
            approve_upload(&provider, "a.txt").await;
            // Members accept automatically. Cancel during sender preparation,
            // or wait for publication with the receiver's final reply held.
            if second == Second::Cancel {
                loop {
                    if let Some(task) = sender.file_tasks().into_iter().find(|t| t.name == "b.bin")
                    {
                        assert!(sender.cancel_file(&task.id).unwrap());
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            } else if lost {
                loop {
                    if let Some(task) = provider
                        .file_tasks()
                        .into_iter()
                        .find(|task| task.name == "b.bin" && task.state == FileState::Complete)
                    {
                        // When the saved reply is held, stop the sender before
                        // it can recover the receiver's receipt by lookup.
                        assert!(sender.cancel_file(&task.id).unwrap());
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        };
        let ((exit, batch, stderr), ()) = tokio::join!(run(&upload_server, cli, 2), receive);
        assert_eq!(exit == 0, complete);
        assert_eq!(batch["status"], "file_send");
        let outcomes = batch["outcomes"].as_array().unwrap();
        assert_eq!(outcomes.len(), inputs.len());
        for (entry, path) in outcomes.iter().zip(inputs) {
            assert_eq!(entry["path"], path.to_str().unwrap());
        }
        assert!(
            stderr.lines().any(|line| {
                serde_json::from_str::<Value>(line).unwrap()["event"] == "progress"
            })
        );
        let (exit, list, _) = run(&upload_server, parse("file ls --json").unwrap(), 1).await;
        assert_eq!(exit, 0);
        let tasks = list["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 2, "must not retry A or start C");
        let task = |name: &str| tasks.iter().find(|row| row["name"] == name).unwrap();
        let a = task("a.txt");
        assert_eq!(a["state"], "complete");
        assert_eq!(outcomes[0]["status"], "completed");
        assert_eq!(outcomes[0]["task_id"], a["id"]);
        assert_eq!(outcomes[0]["receipt"], a["receipt"]);
        assert_eq!(a["receipt"]["sha256"], HELLO_SHA256);
        assert_eq!(fs::read(dir.path().join("inbox/a.txt")).unwrap(), b"hello");

        let b = task("b.bin");
        assert_eq!(outcomes[1]["task_id"], b["id"]);
        let (status, state) = match second {
            Second::Complete => ("completed", "complete"),
            Second::Cancel => ("cancelled", "cancelled"),
            Second::Cut | Second::CutDisconnect | Second::CutAbandon | Second::CutRetained => {
                ("paused", "paused")
            }
            Second::LoseReceipt | Second::LoseReceiptWithSource => {
                ("unconfirmed", "result_unconfirmed")
            }
        };
        assert_eq!(b["state"], state);
        assert_eq!(outcomes[1]["status"], status);
        if complete || lost {
            assert_eq!(fs::read(dir.path().join("inbox/b.bin")).unwrap(), body);
        }
        if complete {
            assert_eq!(outcomes[1]["receipt"], b["receipt"]);
            assert_eq!(b["receipt"]["size"], body.len());
        } else {
            assert!(outcomes[1].get("receipt").is_none());
            assert!(b["receipt"].is_null());
            assert!(!outcomes[1]["detail"].as_str().unwrap().is_empty());
            assert_eq!(
                outcomes[2],
                json!({"path": paths[2], "status": "not_attempted"})
            );
            assert!(!dir.path().join("inbox/c.txt").exists());
        }
        if cut {
            let bytes = b["bytes"].as_u64().unwrap();
            assert!(bytes > 0 && bytes < body.len() as u64);
            assert!(!dir.path().join("inbox/b.bin").exists());
        }
        if cut || lost {
            let id = b["id"].as_str().unwrap();
            let saved = dir.path().join("inbox/b.bin");
            let before = loop {
                let task = receiver(&provider, id);
                if !task.state.active() {
                    break task;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            if cut {
                assert_eq!(before.state, FileState::Paused);
                assert!(before.bytes > 0 && before.bytes < body.len() as u64);
                let partial = before.local_path.as_ref().unwrap();
                assert_eq!(fs::read(partial).unwrap(), &body[..before.bytes as usize]);
            } else {
                assert_eq!(before.state, FileState::Complete);
                assert!(before.receipt.is_some());
            }

            let profile = dir.path().join("sender");
            let record = profile.join("file-tasks-v1").join(format!("{id}.json"));
            let journal: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
            assert_eq!(journal["source"]["path"], Value::Null);
            let offer = &journal["checkpoint"]["identity"]["offer"];
            assert_eq!(offer["id"], id);
            if second == Second::CutAbandon {
                provider.clear_file_partial(id).await.unwrap();
                let (exit, _) = run_local_cli(&upload_server, &format!("file resume {id}")).await;
                assert_eq!(exit, 0);
                while sender.file_tasks().iter().any(|task| task.state.active()) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert_eq!(
                    listed(&upload_server, id).await["error"],
                    "restart_required"
                );
                let abandon = format!("file abandon {id} --json");
                let (exit, _) = run_local_cli(&upload_server, &abandon).await;
                assert_eq!(exit, 0);
                assert!(!sender.file_tasks().iter().any(|task| task.id == id));
                assert!(!record.exists());
                let (exit, _, error) =
                    run_cli_capture(&upload_server, parse(&abandon).unwrap()).await;
                assert_ne!(exit, 0);
                assert_eq!(
                    serde_json::from_str::<Value>(&error).unwrap()["code"],
                    "not_found"
                );
                upload_server.shutdown().await;
                download_server.shutdown().await;
                return;
            }
            if !matches!(second, Second::Cut | Second::CutDisconnect) {
                // Neither the retained handle nor receipt lookup needs the caller's file.
                fs::remove_file(&paths[1]).unwrap();
            }
            if !matches!(second, Second::CutRetained | Second::CutDisconnect) {
                upload_server.shutdown().await;
                drop(upload_server);
                drop(sender);
                sender = Arc::new(
                    NativeClient::open(&profile, Ipv4Addr::LOCALHOST)
                        .await
                        .unwrap(),
                );
                sender.sync_services(provider.address()).await.unwrap();
                upload_server = LocalApiServer::with_client(
                    sender.clone(),
                    profile,
                    LocalApiHostMode::Standalone,
                    None,
                    Default::default(),
                );
                let restored = listed(&upload_server, id).await;
                assert_eq!(restored["state"], state);
                assert_eq!(restored["peer"], b["peer"]);
                assert_eq!(restored["bytes"], b["bytes"]);
                assert_eq!(restored["attempts"], b["attempts"]);
                assert!(restored["receipt"].is_null());
                assert_eq!(receiver(&provider, id), before);
                if cut {
                    assert_eq!(restored["error"], "source_failed");
                } else {
                    assert_eq!(restored["can_check_saved"], true);
                }
            }

            let resumed = if matches!(second, Second::Cut | Second::CutDisconnect) {
                // Changing the default folder must not move this task's partial.
                let other = dir.path().join("other");
                fs::create_dir(&other).unwrap();
                provider
                    .set_file_receive_folder(FileReceiveFolder::ChosenDirectory(other.clone()))
                    .await
                    .unwrap();
                let wrong = dir.path().join("changed/b.bin");
                fs::create_dir(wrong.parent().unwrap()).unwrap();
                let mut changed = body.clone();
                changed[0] ^= 1; // Only the already saved prefix differs.
                fs::write(&wrong, changed).unwrap();
                let accepted = overlapping_resumes(
                    &upload_server,
                    &sender,
                    id,
                    &wrong,
                    &paths[1],
                    second == Second::CutDisconnect,
                    |paused| {
                        assert_eq!(paused["bytes"], b["bytes"]);
                        assert_eq!(paused["attempts"], b["attempts"]);
                        assert!(paused["receipt"].is_null());
                        assert_eq!(receiver(&provider, id), before);
                        assert!(!saved.exists());
                    },
                )
                .await;
                assert_eq!(fs::read_dir(other).unwrap().count(), 0);
                Some(accepted)
            } else if second == Second::LoseReceiptWithSource {
                // A saved original wins even when the candidate could not possibly match.
                let (exit, accepted) = resume_source(&upload_server, id, &paths[2]).await;
                assert_eq!(exit, 0, "{accepted}");
                assert_eq!(accepted["status"], "completed");
                Some(accepted)
            } else {
                let cli = parse(&format!("file resume {id} --json")).unwrap();
                let (exit, response, _) = run(&upload_server, cli, 1).await;
                assert_eq!(exit, 0);
                assert_eq!(response["status"], "ok");
                // The ID-only RPC acknowledges scheduling, not completion.
                while sender.file_tasks().iter().any(|task| task.state.active()) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                None
            };

            let sent = listed(&upload_server, id).await;
            let received = receiver(&provider, id);
            assert_eq!(sent["state"], "complete", "{sent}");
            assert_eq!(sent["peer"], b["peer"]);
            assert_eq!(sent["bytes"], body.len());
            assert_eq!(received.state, FileState::Complete);
            assert_eq!(received.saved_receive_path(), Some(saved.as_path()));
            assert_eq!(fs::read(saved).unwrap(), body);
            assert_eq!(fs::read_dir(dir.path().join("inbox")).unwrap().count(), 2);
            let receipt = received.receipt.as_ref().unwrap();
            assert_eq!(receipt.id, id);
            assert_eq!(receipt.size, body.len() as u64);
            assert_eq!(receipt.saved_name, "b.bin");
            assert_eq!(offer["sha256"], receipt.sha256);
            assert_eq!(sent["receipt"], json!(receipt));
            if let Some(outcome) = resumed {
                assert_eq!(outcome["receipt"], sent["receipt"]);
            }
            if cut {
                assert_eq!(sent["resumed_bytes"], before.bytes);
                assert_eq!(received.resumed_bytes, before.bytes);
                assert_eq!(sent["attempts"], b["attempts"].as_u64().unwrap() + 1);
                assert_eq!(received.attempts, before.attempts + 1);
            } else {
                assert_eq!(received, before, "lookup must not reopen the receive");
                assert_eq!(sent["attempts"], b["attempts"]);
                assert_eq!(sent["resumed_bytes"], b["resumed_bytes"]);
            }
        }
        drop(sender);
        drop(provider);
        upload_server.shutdown().await;
        download_server.shutdown().await;
    }

    #[tokio::test]
    async fn batch_exits_zero_only_with_all_save_receipts() {
        for second in [Second::Complete, Second::Cancel] {
            tokio::time::timeout(Duration::from_secs(60), batch(second))
                .await
                .expect("batch upload stalled");
        }
    }

    #[tokio::test]
    #[ignore = "requires miocube-native/nat-lab-test-hooks"]
    async fn accepted_transfer_pauses_on_recovery_expiry_and_lost_receipt_is_unconfirmed() {
        for second in [
            Second::Cut,
            Second::CutDisconnect,
            Second::CutAbandon,
            Second::CutRetained,
            Second::LoseReceipt,
            Second::LoseReceiptWithSource,
        ] {
            tokio::time::timeout(Duration::from_secs(90), batch(second))
                .await
                .expect("batch recovery stalled");
        }
    }

    #[tokio::test]
    async fn file_send_rejects_rewrites_before_open_and_withholds_the_last_batch() {
        use miocube_types::host_ipc::{LocalApiPeerDto, MemberRoleDto};
        for (original, changed, after_open) in [
            (b"one".as_slice(), b"longer".as_slice(), false),
            (b"one".as_slice(), b"two".as_slice(), false),
            (b"".as_slice(), b"o".as_slice(), false),
            (b"one".as_slice(), b"longer".as_slice(), true),
            (b"one".as_slice(), b"two".as_slice(), true),
        ] {
            let dir = Scratch::new();
            let source = dir.path().join("selected.txt");
            fs::write(&source, original).unwrap();
            // The same-length rewrite must differ even on a filesystem with
            // coarse mtime resolution, without relying on a timing sleep.
            let file = fs::OpenOptions::new().write(true).open(&source).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(60))
                .unwrap();
            drop(file);
            let socket = dir.path().join("control.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let endpoint = Endpoint {
                socket: Some(socket),
                ..Default::default()
            };
            let paths = [source.clone()];
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut out = Output::new(true, &mut stdout, &mut stderr);
            let send = crate::send_files(
                crate::transport::Session::new(&endpoint),
                UploadTarget::Peer("office"),
                &paths,
                &mut out,
                std::future::pending(),
            );
            let serve = async {
                let (mut pipe, _) = listener.accept().await.unwrap();
                let peers = read_envelope(&mut pipe).await;
                assert!(matches!(peers.request, LocalApiRequest::Peers));
                if !after_open {
                    fs::write(&source, changed).unwrap();
                }
                let node_id = NodeId::from_bytes([2; 32]);
                message(
                    &mut pipe,
                    LocalApiServerMessage::Response {
                        request_id: peers.request_id,
                        result: LocalApiResponse::Peers {
                            peers: vec![LocalApiPeerDto {
                                node_id,
                                alias: Some("office".into()),
                                online: true,
                                role: MemberRoleDto::Member,
                                active_services: vec![],
                            }],
                        },
                    },
                )
                .await;
                if after_open {
                    let stream = read_envelope(&mut pipe).await;
                    assert!(matches!(
                        stream.request,
                        LocalApiRequest::OpenStream {
                            stream: LocalApiStreamSpec::FileSend { total_bytes: 3, .. },
                        }
                    ));
                    fs::write(&source, changed).unwrap();
                    message(
                        &mut pipe,
                        LocalApiServerMessage::Response {
                            request_id: stream.request_id,
                            result: LocalApiResponse::StreamOpened {
                                stream_id: 17,
                                meta: StreamOpenMeta::Upload,
                            },
                        },
                    )
                    .await;
                }
                assert_eq!(
                    pipe.read(&mut [0]).await.unwrap(),
                    0,
                    "no FileSend before validation, and no last-batch data after an in-stream rewrite"
                );
            };
            let (exit, ()) =
                tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(send, serve) })
                    .await
                    .unwrap();
            assert_eq!(exit.unwrap(), Exit::Failed as i32);
            let report: Value = serde_json::from_slice(&stdout).unwrap();
            assert_eq!(
                report["outcomes"][0]["status"],
                if after_open { "unconfirmed" } else { "failed" }
            );
            assert!(
                stdout
                    .windows(b"file changed after selection".len())
                    .any(|text| text == b"file changed after selection")
            );
        }
    }

    #[tokio::test]
    async fn validation_identifies_the_bad_path_before_any_connect() {
        let dir = Scratch::new();
        let paths = ["a", "missing", "c"].map(|name| dir.path().join(name));
        fs::write(&paths[0], b"a").unwrap();
        fs::write(&paths[2], b"c").unwrap();
        let endpoint = Endpoint {
            socket: Some(dir.path().join("no-server")),
            ..Default::default()
        };
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let exit = crate::send_files(
            crate::transport::Session::new(&endpoint),
            UploadTarget::Peer("office"),
            &paths,
            &mut Output::new(true, &mut stdout, &mut stderr),
            std::future::pending(),
        )
        .await
        .unwrap();
        assert_ne!(exit, 0);
        let batch: Value = serde_json::from_slice(&stdout).unwrap();
        let items = &batch["outcomes"];
        assert_eq!(items[0]["status"], "not_attempted");
        assert_eq!(items[1]["status"], "failed");
        assert_eq!(items[1]["path"], paths[1].to_str().unwrap());
        assert_eq!(items[2]["status"], "not_attempted");
        assert!(stderr.is_empty());
    }

    #[tokio::test]
    async fn missing_or_invalid_outcome_and_interrupt_preserve_the_first_receipt() {
        use miocube_types::host_ipc::LocalApiUploadOutcome;

        for fault in [
            "close",
            "wrong_hash",
            "paused",
            "unconfirmed",
            "interrupt",
            "node_changed",
            "network_changed",
            "source_changed",
        ] {
            let dir = Scratch::new();
            let paths = ["a", "b", "c"].map(|name| dir.path().join(name));
            for path in &paths {
                fs::write(path, b"").unwrap();
            }
            let socket = dir.path().join("upload.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let endpoint = Endpoint {
                socket: Some(socket),
                ..Default::default()
            };
            // Interrupt only once the CLI has consumed B's task ID and progress.
            let (signal, interrupted) = tokio::sync::oneshot::channel();
            struct Progress(Vec<u8>, Option<tokio::sync::oneshot::Sender<()>>);
            impl std::io::Write for Progress {
                fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                    self.0.extend_from_slice(data);
                    Ok(data.len())
                }

                fn flush(&mut self) -> std::io::Result<()> {
                    if let Some(signal) = self.1.take() {
                        signal.send(()).unwrap();
                    }
                    Ok(())
                }
            }
            let json = fault != "interrupt";
            let mut stdout = Vec::new();
            let mut stderr = Progress(Vec::new(), (!json).then_some(signal));
            let mut out = Output::new(json, &mut stdout, &mut stderr);
            let send = crate::send_files(
                crate::transport::Session::new(&endpoint),
                UploadTarget::Peer("office"),
                &paths,
                &mut out,
                async {
                    if interrupted.await.is_err() {
                        std::future::pending::<()>().await;
                    }
                },
            );
            let second_source = paths[1].clone();
            let serve = async move {
                for name in ["a", "b"] {
                    use miocube_types::host_ipc::{
                        LocalApiPeerDto, LocalApiStage, LocalApiStatusDto, MemberRoleDto,
                    };
                    let (mut pipe, _) = listener.accept().await.unwrap();
                    let status = read_envelope(&mut pipe).await;
                    assert!(matches!(status.request, LocalApiRequest::Status));
                    let changed_source = name == "b" && fault == "source_changed";
                    if changed_source {
                        fs::write(&second_source, b"rewritten after reopen").unwrap();
                    }
                    let changed_node = name == "b" && fault == "node_changed";
                    let changed_network = name == "b" && fault == "network_changed";
                    message(
                        &mut pipe,
                        LocalApiServerMessage::Response {
                            request_id: status.request_id,
                            result: LocalApiResponse::Status {
                                snapshot: LocalApiStatusDto {
                                    stage: LocalApiStage::Running,
                                    run_id: Some(miocube_types::host_ipc::NodeRunId([1; 16])),
                                    guest_phase: None,
                                    node_id: Some(NodeId::from_bytes(
                                        [if changed_node { 9 } else { 1 }; 32],
                                    )),
                                    network_id: Some(NetworkId {
                                        root: VerifyingKeyId::from_bytes([2; 32]),
                                        genesis: DigestId::from_bytes(
                                            [if changed_network { 9 } else { 3 }; 32],
                                        ),
                                    }),
                                    host_mode: LocalApiHostMode::UnixDaemon,
                                    access_tier: LocalApiAccessTier::Admin,
                                    operator: None,
                                    display_name: None,
                                    has_device_alias: false,
                                    active_services: vec![],
                                    notifications: Default::default(),
                                    port_mapping: None,
                                    pending_actions: vec![],
                                },
                            },
                        },
                    )
                    .await;
                    if changed_node || changed_network || changed_source {
                        assert_eq!(
                            tokio::io::AsyncReadExt::read(&mut pipe, &mut [0])
                                .await
                                .unwrap(),
                            0,
                            "no second stream"
                        );
                        break;
                    }
                    let recipient = NodeId::from_bytes([4; 32]);
                    let peer_row = |node_id, alias: &str| LocalApiPeerDto {
                        node_id,
                        alias: Some(alias.into()),
                        online: true,
                        role: MemberRoleDto::Member,
                        active_services: vec![],
                    };
                    let peers = if name == "a" {
                        vec![peer_row(recipient, "office")]
                    } else {
                        // The original selector now belongs to another device.
                        vec![
                            peer_row(recipient, "home"),
                            peer_row(NodeId::from_bytes([5; 32]), "office"),
                        ]
                    };
                    if name == "a" {
                        let query = read_envelope(&mut pipe).await;
                        assert!(matches!(query.request, LocalApiRequest::Peers));
                        message(
                            &mut pipe,
                            LocalApiServerMessage::Response {
                                request_id: query.request_id,
                                result: LocalApiResponse::Peers {
                                    peers: peers.clone(),
                                },
                            },
                        )
                        .await;
                    }
                    let envelope = read_envelope(&mut pipe).await;
                    let LocalApiRequest::OpenStream {
                        stream:
                            LocalApiStreamSpec::FileSend {
                                relative_name,
                                peer,
                                ..
                            },
                    } = &envelope.request
                    else {
                        panic!("expected upload");
                    };
                    assert_eq!(relative_name, name);
                    assert_eq!(peer, &recipient.to_string());
                    assert_eq!(
                        miocube_native::peer_selection::resolve_peer(&peers, peer).unwrap(),
                        recipient
                    );
                    let request_id = envelope.request_id;
                    let stream_id = 17;
                    message(
                        &mut pipe,
                        LocalApiServerMessage::Response {
                            request_id,
                            result: LocalApiResponse::StreamOpened {
                                stream_id,
                                meta: StreamOpenMeta::Upload,
                            },
                        },
                    )
                    .await;
                    let task_id = name.repeat(32);
                    let event = |event| LocalApiServerMessage::Event { event };
                    message(
                        &mut pipe,
                        event(LocalApiEvent::FileUploadStarted {
                            stream_id,
                            task_id: task_id.clone(),
                        }),
                    )
                    .await;
                    if name == "b" {
                        message(
                            &mut pipe,
                            event(LocalApiEvent::Progress {
                                request_id,
                                completed: 0,
                                total: Some(0),
                                message: "Sending file".into(),
                            }),
                        )
                        .await;
                        if fault == "interrupt" {
                            assert_eq!(
                                tokio::io::AsyncReadExt::read(&mut pipe, &mut [0])
                                    .await
                                    .unwrap(),
                                0
                            );
                            break;
                        }
                    }
                    let outcome = match (name, fault) {
                        ("b", "close") => None,
                        ("b", "paused") => Some(LocalApiUploadOutcome::Paused {
                            detail: "Transfer paused.".into(),
                        }),
                        ("b", "unconfirmed") => Some(LocalApiUploadOutcome::Unconfirmed {
                            detail: "Save not confirmed.".into(),
                        }),
                        _ => Some(LocalApiUploadOutcome::Completed {
                            receipt: FileReceipt {
                                id: task_id.clone(),
                                size: 0,
                                sha256: if name == "a" {
                                    EMPTY_SHA256
                                } else {
                                    HELLO_SHA256
                                }
                                .into(),
                                saved_name: name.into(),
                            },
                        }),
                    };
                    if let Some(outcome) = outcome {
                        message(
                            &mut pipe,
                            event(LocalApiEvent::FileUploadOutcome {
                                stream_id,
                                task_id,
                                outcome,
                            }),
                        )
                        .await;
                        if name == "b" && fault == "wrong_hash" {
                            break;
                        }
                    }
                    message(
                        &mut pipe,
                        event(LocalApiEvent::StreamClosed {
                            stream_id,
                            error: None,
                            exit_code: None,
                        }),
                    )
                    .await;
                }
            };
            let (exit, ()) =
                tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(send, serve) })
                    .await
                    .expect("upload did not stop");
            assert_ne!(exit.unwrap(), 0);
            if json {
                let result: Value = serde_json::from_slice(&stdout).unwrap();
                let items = &result["outcomes"];
                assert_eq!(items[0]["receipt"]["sha256"], EMPTY_SHA256);
                if matches!(fault, "node_changed" | "network_changed" | "source_changed") {
                    assert_eq!(items[1]["status"], "failed");
                    assert_eq!(items[2]["status"], "not_attempted");
                    continue;
                }
                assert_eq!(items[1]["task_id"], "b".repeat(32));
                let status = if fault == "paused" {
                    "paused"
                } else {
                    "unconfirmed"
                };
                assert_eq!(items[1]["status"], status);
                assert!(items[1].get("receipt").is_none());
                assert_eq!(items[2]["status"], "not_attempted");
            } else {
                let text = String::from_utf8(stdout).unwrap();
                let lines: Vec<_> = text.lines().collect();
                assert_eq!(lines.len(), 3);
                assert!(lines[0].contains("completed; saved as a"));
                assert!(lines[0].contains(EMPTY_SHA256));
                assert!(lines[1].contains(&format!("[task {}]: unconfirmed", "b".repeat(32))));
                assert!(lines[2].ends_with(": not_attempted"));
                assert_eq!(stderr.0, b"Sending file: 0/0\n");
            }
        }
    }

    #[test]
    fn set_port_mapping_flags_and_status_output() {
        use miocube_types::host_ipc::{
            ConfigEdit, LocalApiAccessTier, LocalApiHostMode, LocalApiRequest, LocalApiResponse,
            LocalApiStage, LocalApiStatusDto, PortMappingConfigDto, PortMappingProtocolDto,
            PortMappingStatusDto, PortMappingTransportStatusDto,
        };

        let mut stderr = Vec::new();
        let mut stdout = Vec::new();
        let mut out = Output::new(false, &mut stdout, &mut stderr);

        // Master switch expands to all three protocols.
        let cli = parse("set --port-mapping off").unwrap();
        let Command::Set(args) = cli.command else {
            panic!("expected set command");
        };
        let req = super::set_request(args, &mut out).unwrap();
        assert!(matches!(
            req,
            LocalApiRequest::SetConfig(ConfigEdit::SetPortMapping {
                upnp: Some(false),
                pcp: Some(false),
                nat_pmp: Some(false),
            })
        ));

        // Per-protocol flags compose freely and preserve omitted protocols as None.
        let cli = parse("set --port-mapping-upnp off --port-mapping-pcp on").unwrap();
        let Command::Set(args) = cli.command else {
            panic!("expected set command");
        };
        let req = super::set_request(args, &mut out).unwrap();
        assert!(matches!(
            req,
            LocalApiRequest::SetConfig(ConfigEdit::SetPortMapping {
                upnp: Some(false),
                pcp: Some(true),
                nat_pmp: None,
            })
        ));

        // Master switch composes with individual protocol overrides (master first, then specific overrides).
        let cli = parse("set --port-mapping off --port-mapping-pcp on").unwrap();
        let Command::Set(args) = cli.command else {
            panic!("expected set command");
        };
        let req = super::set_request(args, &mut out).unwrap();
        assert!(matches!(
            req,
            LocalApiRequest::SetConfig(ConfigEdit::SetPortMapping {
                upnp: Some(false),
                pcp: Some(true),
                nat_pmp: Some(false),
            })
        ));
        assert!(parse("set --port-mapping-pcp off --alias foo").is_err());

        // Status renders PortMap line clearly in text mode.
        let response = LocalApiResponse::Status {
            snapshot: LocalApiStatusDto {
                stage: LocalApiStage::Running,
                run_id: None,
                guest_phase: None,
                node_id: None,
                network_id: None,
                host_mode: LocalApiHostMode::UnixDaemon,
                access_tier: LocalApiAccessTier::Admin,
                operator: None,
                display_name: None,
                has_device_alias: false,
                active_services: vec![],
                notifications: Default::default(),
                port_mapping: Some(PortMappingStatusDto {
                    config: PortMappingConfigDto {
                        upnp: false,
                        pcp: true,
                        nat_pmp: true,
                    },
                    udp: PortMappingTransportStatusDto {
                        active_protocol: Some(PortMappingProtocolDto::Pcp),
                        external_addr: Some("203.0.113.8:51820".into()),
                    },
                    tcp: PortMappingTransportStatusDto::default(),
                }),
                pending_actions: vec![],
            },
        };
        let mut rendered = Vec::new();
        Output::new(false, &mut rendered, &mut Vec::new())
            .response(&response, false)
            .unwrap();
        let text = String::from_utf8(rendered).unwrap();
        assert!(
            text.contains(
                "PortMap:   upnp=off pcp=on nat-pmp=on  udp=pcp (203.0.113.8:51820)  tcp=none"
            ),
            "unexpected status output:\n{text}"
        );
    }
}
