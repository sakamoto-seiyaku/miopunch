use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime},
};

use miocube_types::clipboard::{ClipboardCapability, ClipboardStatus, Format};
#[cfg(feature = "host-runtime")]
use miocube_types::links::MemberPathKind;

#[cfg(not(feature = "host-runtime"))]
use miocube_types::desktop_input as input_values;
#[cfg(feature = "host-runtime")]
use miopunch_native_probe::desktop_input as input_values;

#[cfg(feature = "host-runtime")]
use miopunch_native_probe::{
    file_transfer::{FileError, FileState, FileTaskStatus},
    native_client::{
        FileShareItem, FileShareItemOutcome, FileShareStatus, LinkThroughputFailure,
        LinkThroughputMode, LinkThroughputResult, LinkThroughputSample, LinkThroughputStopReason,
        MemberAcquisition, MemberLink, MemberLinkPath, MemberLinkSession, MemberLinks,
        MemberPathQuality, MemberPing, MemberPingFailure, MemberPingStage,
    },
};
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, MountItem, Points, Size, time::Clock,
};
use tokio::sync::mpsc::UnboundedReceiver;

use super::*;

pub(super) fn with_local_member(mut snapshot: Snapshot) -> Snapshot {
    if !snapshot.devices.iter().any(|device| device.own) {
        snapshot.devices.push(node::Device {
            id: "local-fixture".into(),
            display_name: Some("Local fixture".into()),
            own: true,
            administrator: false,
        });
    }
    snapshot
}

fn clipboard_capability() -> ClipboardCapability {
    ClipboardCapability {
        backend: "windows".into(),
        read: true,
        write: true,
        reason: None,
        formats: vec!["text/plain".into()],
        max_text_bytes: 1024 * 1024,
    }
}

#[component]
fn ReadyDuringRefresh() -> impl IntoElement {
    let stage = Snapshot {
        stage: Stage::Ready,
        devices: vec![
            node::Device {
                id: "local-device".into(),
                display_name: Some("Local device".into()),
                own: true,
                administrator: true,
            },
            node::Device {
                id: "remote-device".into(),
                display_name: Some("Original peer".into()),
                own: false,
                administrator: false,
            },
        ],
        requests: vec![node::PendingRequest {
            applicant: "pending-device".into(),
            id: "pending-request".into(),
            display_name: None,
        }],
        administrator: true,
        holds_genesis: true,
        message: "Initial status".into(),
        ..Default::default()
    };
    static WORKER: OnceLock<Worker> = OnceLock::new();
    let ui = Ui::new(
        WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        }),
        stage,
    );
    element::set_interval(Duration::from_secs(2), move || {
        let mut next = ui.state.get_untracked();
        if next.message == "Initial status" {
            next.message = "Updated status".into();
        } else if next.devices.len() == 2 {
            next.devices[1].display_name = Some("Renamed peer".into());
            next.devices.push(node::Device {
                id: "another-device".into(),
                display_name: Some("New peer".into()),
                own: false,
                administrator: false,
            });
        }
        ui.apply_snapshot(next);
    });
    view()
        .child(ui.screen_region())
        .child(text(move || ui.state.with(|state| state.message.clone())))
}

fn find_all_press_nodes(items: &[MountItem], label: &str) -> Vec<u32> {
    let parents: BTreeMap<_, _> = items
        .iter()
        .filter_map(|item| match item {
            MountItem::Insert { parent, child, .. } => Some((*child, *parent)),
            _ => None,
        })
        .collect();
    let mut nodes = Vec::new();
    for item in items {
        let MountItem::Text { id, text, .. } = item else {
            continue;
        };
        if text.text != label {
            continue;
        }
        if let Some(press) = std::iter::successors(Some(*id), |node| parents.get(node).copied())
            .find(|node| {
                items.iter().any(|candidate| {
                    matches!(candidate, MountItem::Events { id, events } if id == node && events.contains(EventKind::Press))
                })
            })
            && !nodes.contains(&press)
        {
            nodes.push(press);
        }
    }
    nodes
}

pub(super) fn find_press_node(items: &[MountItem], label: &str) -> u32 {
    find_all_press_nodes(items, label)
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("original press node for {label}"))
}

fn find_accessible_view(items: &[MountItem], label: &str) -> u32 {
    items
        .iter()
        .find_map(|item| match item {
            MountItem::ViewProps { id, props, .. }
                if props.accessibility.label.as_deref() == Some(label) => Some(*id),
            MountItem::AccessibilityLabel { id, label: Some(name) }
                if name.as_ref() == label => Some(*id),
            _ => None,
        })
        .unwrap_or_else(|| panic!("view labeled {label}"))
}

fn find_input_config<'a>(items: &'a [MountItem], label: &str) -> (u32, &'a nsh_core::InputConfig) {
    let node = find_accessible_view(items, label);
    items
        .iter()
        .find_map(|item| match item {
            MountItem::Input { id, config } if *id == node => Some((*id, config.as_ref())),
            _ => None,
        })
        .unwrap_or_else(|| panic!("input config for {label}"))
}

#[test]
fn offline_recovery_verification_masks_the_pasted_card_and_dispatches_it_as_text() {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<Action>>> = Mutex::new(None);

    #[component]
    fn OfflineRecovery() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        Ui::new(worker, Snapshot { stage: Stage::New, ..Default::default() }).screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(720.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<OfflineRecovery>());
    let welcome = core.commit().expect("welcome gallery");
    let open = find_press_node(&welcome.items, "验证离线恢复卡");
    assert!(core.component_event(open, EventKind::Press, &EventPayload::None));
    let modal = core.commit().expect("recovery verification form");
    let (card, config) = find_input_config(&modal.items, "恢复卡内容");
    assert!(config.secure, "pasted cards must not be readable via UI Automation");
    // Path-like pasted text is still a payload, never a request to read a file.
    let payload = "C:\\fixture\\not-a-file.txt";
    assert!(core.component_event(card, EventKind::ChangeText, &EventPayload::Text {
        text: payload.into(), count: 1,
    }));
    let filled = core.commit().expect("recovery verification enabled");
    let verify = find_press_node(&filled.items, "验证恢复卡");
    assert!(core.component_event(verify, EventKind::Press, &EventPayload::None));
    assert!(matches!(
        ACTIONS.lock().unwrap().as_mut().unwrap().try_recv().unwrap(),
        Action::VerifyRecoveryCard {
            source: node::RecoveryCardSource::Pasted(card),
            passphrase: None,
        } if card.as_str() == payload
    ));
}

#[test]
fn recovery_export_requires_a_masked_passphrase() {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<Action>>> = Mutex::new(None);

    #[component]
    fn RecoveryScreen() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        Ui::new(
            worker,
            Snapshot {
                stage: Stage::Recovery,
                ..Default::default()
            },
        )
        .screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(480.0)));
    core.set_environment(Environment {
        file_requests: true,
        ..Default::default()
    });
    core.mount_root(&element::Root::of::<RecoveryScreen>());
    let mounted = core.commit().expect("recovery panel mounted");
    assert_eq!(
        mounted
            .items
            .iter()
            .filter(|item| matches!(
                item, MountItem::Input { config, .. } if config.secure
            ))
            .count(),
        2
    );
    assert!(mounted.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "导出加密恢复卡"
    )));
    assert!(find_all_press_nodes(&mounted.items, "导出加密恢复卡").is_empty());
    core.run_component_tasks();
    assert!(
        !core
            .commit()
            .is_some_and(|batch| batch.items.iter().any(|item| {
                matches!(
                    item,
                    MountItem::Command {
                        command: nsh_core::Command::FileRequest { .. },
                        ..
                    }
                )
            })),
        "empty passphrases must not open a save dialog"
    );
    assert!(matches!(
        ACTIONS.lock().unwrap().as_mut().unwrap().try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[test]
fn ready_screen_keeps_unchanged_controls_during_refresh() {
    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(480.0)));
    // Include the offline rows below the fold when checking keyed updates.
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<ReadyDuringRefresh>());
    let initial = core.commit().expect("ready screen mounted");
    let controls = ["跨屏", "管理服务 ›", "批准加入", "复制诊断摘要"]
        .map(|label| find_press_node(&initial.items, label));
    let detail_controls = find_all_press_nodes(&initial.items, "详情 ›");
    assert_eq!(detail_controls.len(), 2, "both devices have details");
    let peer_name = initial
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Text { id, text, .. } if text.text == "Original peer" => Some(*id),
            _ => None,
        })
        .expect("original offline peer name");

    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(2));
    core.run_component_tasks();
    let refreshed = core.commit().expect("status refresh applied");
    assert!(refreshed.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "Updated status")
    }));
    assert!(
        !refreshed
            .items
            .iter()
            .any(|item| matches!(
                item, MountItem::Delete { id } if controls.contains(id) || detail_controls.contains(id)
            )),
        "status refresh deleted unchanged controls"
    );

    clock.advance_to(clock.now() + Duration::from_secs(2));
    core.run_component_tasks();
    let refreshed = core.commit().expect("device refresh applied");
    assert!(
        refreshed.items.iter().any(|item| matches!(
            item, MountItem::Text { id, text, .. }
                if *id == peer_name && text.text == "Renamed peer"
        )),
        "peer name must update on the existing row"
    );
    assert!(
        refreshed.items.iter().any(|item| {
            matches!(item, MountItem::Text { text, .. } if text.text == "New peer")
        }),
        "a new offline peer must appear on the same refresh"
    );
    assert!(
        !refreshed.items.iter().any(|item| matches!(
            item, MountItem::Delete { id } if controls.contains(id) || detail_controls.contains(id)
        )),
        "device refresh deleted unchanged controls"
    );
    let [cross, manage_services, _, copy] = controls;
    assert!(core.component_event(manage_services, EventKind::Press, &EventPayload::None));
    let local = core.commit().expect("local device detail mounted");
    assert!(local.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.starts_with("默认拒绝未列入白名单"))
    }));
    let rename = find_press_node(&local.items, "修改名称");
    assert!(core.component_event(rename, EventKind::Press, &EventPayload::None));
    let editor = core.commit().expect("local device alias editor mounted");
    assert!(!find_all_press_nodes(&editor.items, "保存").is_empty());
    assert!(core.component_event(cross, EventKind::Press, &EventPayload::None));
    let navigated = core.commit().expect("cross-screen tabs mounted");
    let clipboard = find_press_node(&navigated.items, "剪贴板");
    assert!(core.component_event(clipboard, EventKind::Press, &EventPayload::None));
    let clipboard = core.commit().expect("clipboard panel mounted");
    assert!(clipboard.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "剪贴板状态暂不可用。")
    }));
    assert!(!clipboard.items.iter().any(|item| {
        matches!(item, MountItem::Delete { id } | MountItem::Remove { id } if *id == copy)
    }));
}

#[test]
fn devices_detail_round_trip_restores_search_and_scroll() {
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(480.0)));
    core.mount_root(&element::Root::of::<ReadyDuringRefresh>());
    let home = core.commit().expect("Devices home");
    let search = home
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Input { id, config, .. }
                if config.placeholder == "搜索设备名称或节点 ID" =>
            {
                Some(*id)
            }
            _ => None,
        })
        .expect("device search box");
    let devices_scroll = home
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Events { id, events } if events.contains(EventKind::Scroll) => Some(*id),
            _ => None,
        })
        .expect("Devices home scroll");
    let manage = find_press_node(&home.items, "管理服务 ›");
    let copy = find_press_node(&home.items, "复制诊断摘要");

    assert!(core.component_event(
        search,
        EventKind::ChangeText,
        &EventPayload::Text {
            text: "Local".into(),
            count: 1,
        }
    ));
    assert!(core.component_event(
        devices_scroll,
        EventKind::Scroll,
        &EventPayload::Scroll(point(px(0.0), px(82.0)))
    ));
    core.commit();
    assert!(core.component_event(manage, EventKind::Press, &EventPayload::None));
    let detail = core.commit().expect("local device detail");
    let back = find_press_node(&detail.items, "← 返回全部设备");
    assert!(core.component_event(back, EventKind::Press, &EventPayload::None));
    let returned = core.commit().expect("Devices home remounted");
    assert!(returned.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "Local device"
    )));
    assert!(!returned.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "Original peer"
    )));
    assert!(returned.items.iter().any(|item| matches!(
        item, MountItem::Command {
            command: nsh_core::Command::ScrollTo { x, y, animated: false }, ..
        } if *x == Points(0.0) && *y == Points(82.0)
    )));
    assert!(core.component_event(copy, EventKind::Press, &EventPayload::None));
}

#[test]
fn launch_deep_link_prefills_join_and_ready_waits_for_explicit_entry() {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<Action>>> = Mutex::new(None);

    #[component]
    fn JoiningGallery() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let ui = Ui::new(worker, Snapshot::default());
        ui.load_link("miocube-onboarding://invite/example-join");
        element::set_interval(Duration::from_secs(1), move || {
            let stage = ui.state.with_untracked(|state| match state.stage {
                Stage::Starting => Stage::New,
                Stage::New => Stage::Contacting,
                _ => Stage::Ready,
            });
            ui.apply_snapshot(with_local_member(Snapshot {
                stage,
                ..Default::default()
            }));
        });
        ui.screen_region()
    }

    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(960.0), Points(700.0)));
    core.mount_root(&element::Root::of::<JoiningGallery>());
    let starting = core.commit().expect("startup gallery");
    assert!(find_all_press_nodes(&starting.items, "跨屏").is_empty());
    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let welcome = core.commit().expect("join form after startup");
    let join = find_press_node(&welcome.items, "申请加入");
    assert!(core.component_event(join, EventKind::Press, &EventPayload::None));
    assert!(
        matches!(ACTIONS.lock().unwrap().as_mut().unwrap().try_recv().unwrap(),
        Action::Join { invitation, alias, precode: false }
            if invitation.as_str() == "miopunch://invite/example-join" && alias.is_empty())
    );
    core.commit();
    for _ in 0..2 {
        clock.advance_to(clock.now() + Duration::from_secs(1));
        core.run_component_tasks();
    }
    let ready = core.commit().expect("join completion");
    assert!(find_all_press_nodes(&ready.items, "跨屏").is_empty());
    let enter = find_press_node(&ready.items, "进入 MioCube 工作台");
    assert!(core.component_event(enter, EventKind::Press, &EventPayload::None));
    let workbench = core.commit().expect("explicitly entered workbench");
    for label in [
        "设备",
        "跨屏",
        "网络",
        "设置",
        "文件传输",
        "桌面串流",
        "链路信息",
        "复制诊断摘要",
    ] {
        assert_eq!(
            find_all_press_nodes(&workbench.items, label).len(),
            1,
            "{label}"
        );
    }
}

#[cfg(feature = "host-runtime")]
#[test]
fn pasting_an_invitation_link_preserves_precode_mode_and_requires_a_token() {
    use miopunch_native_probe::native_client::{ClientInvitation, EndpointId};

    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<Action>>> = Mutex::new(None);
    let mut key = [0x66; 32];
    key[0] = 0x58;
    let endpoint = EndpointId::from_bytes(&key).unwrap();
    let mut material = [42; 96];
    material[..32].copy_from_slice(&key);
    material[64..].copy_from_slice(&key);
    let mut token = [7; 128];
    token[..96].copy_from_slice(&material);
    let make_link = |precode| {
        ClientInvitation::new(material, endpoint.into(), precode, Default::default())
            .unwrap().text().unwrap()
    };

    #[component]
    fn PrecodeGallery() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        Ui::new(worker, Snapshot { stage: Stage::New, ..Default::default() }).screen_region()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(720.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<PrecodeGallery>());
    let welcome = core.commit().expect("welcome gallery");
    let join = find_press_node(&welcome.items, "加入网络");
    assert!(core.component_event(join, EventKind::Press, &EventPayload::None));
    let modes = core.commit().expect("join modes");
    let precode = find_press_node(&modes.items, "入网码");
    assert!(core.component_event(precode, EventKind::Press, &EventPayload::None));
    let form = core.commit().expect("precode form");
    let input = find_accessible_view(&form.items, "免审批入网码");
    // A mode change can relabel an existing input without remounting its config.
    assert!(form.items.iter().chain(&modes.items).any(|item| matches!(
        item, MountItem::Input { id, .. } if *id == input
    )));
    let redeem = find_accessible_view(&form.items, "兑换入网码");

    let precode_link = make_link(Some(token));
    for (count, link) in [(1, make_link(None)), (2, precode_link.clone())] {
        assert!(core.component_event(input, EventKind::ChangeText, &EventPayload::Text { text: link, count }));
        assert!(!core.commit().is_some_and(|edited| edited.items.iter().any(|item| matches!(
            item, MountItem::Delete { id } if *id == input || *id == redeem
        ))));
        assert!(core.component_event(redeem, EventKind::Press, &EventPayload::None));
        if count == 1 {
            let validation = core.commit().expect("missing-token feedback");
            assert!(validation.items.iter().any(|item| matches!(
                item, MountItem::Text { text, .. } if text.text.contains("不含有效的免审批入网码")
            )));
            assert!(ACTIONS.lock().unwrap().as_mut().unwrap().try_recv().is_err());
        }
    }
    assert!(matches!(
        ACTIONS.lock().unwrap().as_mut().unwrap().try_recv().unwrap(),
        Action::Join { invitation, alias, precode: true }
            if invitation.as_str() == precode_link.as_str() && alias.is_empty()
    ));
}

#[test]
fn paused_gallery_runs_netcheck_and_displays_the_result_without_resuming() {
    use miocube_types::host_ipc::LocalApiNetcheckSummary;

    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<Action>>> = Mutex::new(None);

    #[component]
    fn PausedGallery() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let ui = Ui::new(worker, Snapshot {
            stage: Stage::Down,
            network_paused: true,
            ..Default::default()
        });
        element::set_interval(Duration::from_secs(1), move || {
            ui.state.update(|state| {
                state.netcheck = node::NetcheckState::Ready(node::NetcheckReport {
                    captured_at_unix_ms: 1000,
                    udp_available: false,
                    local_ipv4: Some(true),
                    local_ipv6: None,
                    ipv4: None,
                    ipv6: None,
                    mapping_varies_by_dest_ip: None,
                    hairpinning: None,
                    upnp: None,
                    nat_pmp: None,
                    pcp: None,
                    preferred_relay: None,
                    relays: Vec::new(),
                    captive_portal_suspected: None,
                    summary_zh: "未观测到外网连接".into(),
                    summary_code: LocalApiNetcheckSummary::Offline,
                    diagnostics_redacted: true,
                });
            });
        });
        ui.screen_region()
    }

    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(720.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<PausedGallery>());
    let paused = core.commit().expect("paused gallery");
    let resume = find_press_node(&paused.items, "恢复联网");
    assert!(paused.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text.contains("不进行出站探测")
    )));
    let run = find_press_node(&paused.items, "运行网络体检");
    assert!(core.component_event(run, EventKind::Press, &EventPayload::None));
    assert!(matches!(
        ACTIONS.lock().unwrap().as_mut().unwrap().try_recv().unwrap(),
        Action::RunNetcheck
    ));

    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let result = core.commit().expect("netcheck refreshed on paused gallery");
    assert!(result.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text.starts_with("未观测到外网连接")
    )));
    find_press_node(&result.items, "复制脱敏详情");
    assert!(!result.items.iter().any(|item| matches!(item, MountItem::Delete { id } if *id == resume)));
}

#[cfg(windows)]
#[test]
fn explorer_selection_replaces_peer_scope_and_keeps_filename_anchor() {
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<UnboundedReceiver<Action>>> = Mutex::new(None);

    #[component]
    fn ExternalFiles() -> impl IntoElement {
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(feature = "host-runtime")]
                active_client: Default::default(),
            }
        });
        let mut initial = Snapshot {
            stage: Stage::Ready,
            devices: ["First peer", "Second peer"]
                .into_iter()
                .map(|name| node::Device {
                    id: name.to_owned(),
                    display_name: Some(name.to_owned()),
                    own: false,
                    administrator: false,
                })
                .collect(),
            files: shares::Snapshot::for_test(
                false,
                vec!["First peer".into(), "Second peer".into()],
                Vec::new(),
                Vec::new(),
                BTreeMap::new(),
            ),
            ..Default::default()
        };
        initial.files.set_test_selection(shares::SelectionRef {
            id: 40,
            names: vec!["Earlier draft.txt".into()],
        });
        let ui = Ui::new(worker, with_local_member(initial));
        ui.open_files(Some("First peer".into()));
        element::set_interval(Duration::from_secs(1), move || {
            let mut next = ui.state.get_untracked();
            if next.external_share == 0 {
                next.external_share = 1;
            } else {
                next.files.set_test_selection(shares::SelectionRef {
                    id: 41,
                    names: vec!["来自 Explorer.txt".into()],
                });
            }
            ui.apply_snapshot(next);
        });
        ui.screen_region()
    }

    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(960.0), Points(700.0)));
    core.set_tree_order_tracking(true);
    core.mount_root(&element::Root::of::<ExternalFiles>());
    let scoped = core.commit().expect("peer-scoped files panel");
    assert!(scoped.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "文件 · First peer"
    )));
    let old_send = find_press_node(&scoped.items, "发送给 First peer");
    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let waiting = core
        .commit()
        .expect("handoff arrived before the new file snapshot");
    assert!(waiting.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "正在准备 Explorer 选中的文件…"
    )));
    assert!(waiting.items.iter().any(|item| matches!(
        item, MountItem::Delete { id } | MountItem::Remove { id } if *id == old_send
    )));
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let selected = core.commit().expect("Explorer route and selection mounted");
    let order = selected
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::TreeOrder(order) => Some(order),
            _ => None,
        })
        .expect("mounted tree order");
    let labels = [
        "来自 Explorer.txt",
        "取消选择",
        "发送给 First peer",
        "发送给 Second peer",
    ];
    let positions = labels.map(|label| {
        let id = selected
            .items
            .iter()
            .find_map(|item| match item {
                MountItem::Text { id, text, .. } if text.text == label => Some(id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing {label}"));
        order.iter().position(|node| node == id).unwrap()
    });
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    let send = find_press_node(&selected.items, "发送给 Second peer");
    assert!(core.component_event(send, EventKind::Press, &EventPayload::None));
    assert!(
        matches!(ACTIONS.lock().unwrap().as_mut().unwrap().try_recv().unwrap(),
        Action::Files(shares::Action::Submit { selection: 41, peer }) if peer == "Second peer")
    );
}

#[cfg(feature = "host-runtime")]
static PING_ACTIONS: Mutex<Option<UnboundedReceiver<Action>>> = Mutex::new(None);
#[cfg(feature = "host-runtime")]
static PING_WORKER: OnceLock<Worker> = OnceLock::new();

#[cfg(feature = "host-runtime")]
#[component]
fn LinksPingDuringRefresh() -> impl IntoElement {
    let network = links::tests::test_network(0);
    let peer = links::tests::test_peer(1);
    let peer_id = peer.to_string();
    let initial_links = links::Snapshot::from_test_parts(
        Some(MemberLinks {
            network,
            peers: vec![MemberLink {
                peer,
                display_name: Some("u22sz".into()),
                session: None,
            }],
            member_data_relay_enabled: true,
            member_data_relay_available: true,
        }),
        Some(PathBuf::from("/tmp/miocube/logs/link-test-1.log")),
    );
    let initial = Snapshot {
        stage: Stage::Ready,
        code: "miopunch://invite/NEVER_EXPOSE_IN_DIAGNOSTICS".into(),
        devices: vec![
            node::Device {
                id: links::tests::test_peer(0).to_string(),
                display_name: Some("LAPTOP".into()),
                own: true,
                administrator: true,
            },
            node::Device {
                id: peer_id,
                display_name: Some("u22sz".into()),
                own: false,
                administrator: false,
            },
        ],
        administrator: true,
        links: initial_links,
        clipboard: Some(clipboard::Panel::from_test_status(ClipboardStatus {
            capability: clipboard_capability(),
            enabled: true,
            announced: 3,
            received: 2,
            installed: 2,
            served: 1,
            body_bytes: 512,
            rendered: 1,
            failed: 0,
            paste_rate_bytes_per_sec: 0,
            paste_active: false,
            current_formats: vec![Format::PlainUtf8],
            last_error: None,
        })),
        ..Default::default()
    };
    let worker = PING_WORKER.get_or_init(|| {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        *PING_ACTIONS.lock().expect("ping action receiver") = Some(receiver);
        Worker {
            sender,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        }
    });
    let ui = Ui::new(worker, with_local_member(initial));
    ui.navigate(Route::Links);
    let live_sample = LinkThroughputSample {
        mode: LinkThroughputMode::Channel4,
        streams: 4,
        elapsed_ms: 1000,
        interval_ms: 1000,
        interval_bytes: 55_000_000,
        total_bytes: 55_000_000,
        mb_per_sec: 55.0,
        mbps: 440.0,
        avg_mb_per_sec: 55.0,
        avg_mbps: 440.0,
        path_kind: Some(MemberPathKind::Relay),
        rtt: Some(Duration::from_micros(42_500)),
        lost_packets_delta: 1,
        path_switches: 0,
    };
    let probe_result = LinkThroughputResult {
        mode: LinkThroughputMode::Channel4,
        streams: 4,
        bytes: 412_000_000,
        elapsed_ms: 5000,
        mb_per_sec: 82.4,
        mbps: 659.2,
        path_kind: Some(MemberPathKind::Direct),
        rtt: Some(Duration::from_millis(3)),
        lost_packets_delta: 2,
        path_switches: 1,
        stop_reason: LinkThroughputStopReason::ManualStop,
        failure: None,
        detail: None,
    };
    let step = signal(0u32);
    element::set_interval(Duration::from_secs(1), move || {
        let next_step = step.get() + 1;
        step.set(next_step);
        ui.state.update(|snapshot| match next_step {
            1 => {
                assert!(snapshot.links.begin_throughput(
                    network,
                    peer,
                    1,
                    LinkThroughputMode::Channel4
                ));
                assert!(snapshot.links.update_throughput(
                    network,
                    peer,
                    1,
                    live_sample.clone()
                ));
                // Ping started -> round 1 completes over Relay path.
                snapshot.links.set_test_ping_running(peer, 1);
                let relay_links = MemberLinks {
                    network,
                    peers: vec![MemberLink {
                        peer,
                        display_name: Some("u22sz".into()),
                        session: Some(MemberLinkSession {
                            id: Some("sess-1".into()),
                            paths: vec![MemberLinkPath {
                                id: "p-relay".into(),
                                kind: MemberPathKind::Relay,
                                selected: true,
                                address_scope: None,
                                relay_via: None,
                                quality: MemberPathQuality {
                                    rtt_us: Some(42_500),
                                    lost_packets: Some(1),
                                },
                            }],
                        }),
                    }],
                    member_data_relay_enabled: true,
                    member_data_relay_available: true,
                };
                let ping1 = MemberPing {
                    request_id: 1,
                    network,
                    session_id: Some("sess-1".into()),
                    acquisition: Some(MemberAcquisition::Started {
                        local_attempt_id: Some(1),
                    }),
                    total_time: Duration::from_millis(54),
                    response_time: Some(Duration::from_millis(42)),
                    failure: None,
                };
                assert!(snapshot.links.apply_ping_round(network, peer, 1, ping1, 1, Some(relay_links)));
            }
            2 => {
                snapshot.links.finish_throughput(network, peer, 1, probe_result.clone());
                // Round 2 upgrades to Direct path and updates RTT synchronously.
                let direct_links = MemberLinks {
                    network,
                    peers: vec![MemberLink {
                        peer,
                        display_name: Some("u22sz".into()),
                        session: Some(MemberLinkSession {
                            id: Some("sess-1".into()),
                            paths: vec![
                                MemberLinkPath {
                                    id: "p-relay".into(),
                                    kind: MemberPathKind::Relay,
                                    selected: false,
                                    address_scope: None,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(42_500),
                                        lost_packets: Some(1),
                                    },
                                },
                                MemberLinkPath {
                                    id: "p-direct".into(),
                                    kind: MemberPathKind::Direct,
                                    selected: true,
                                    address_scope: None,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(3_200),
                                        lost_packets: Some(0),
                                    },
                                },
                            ],
                        }),
                    }],
                    member_data_relay_enabled: true,
                    member_data_relay_available: true,
                };
                let ping2 = MemberPing {
                    request_id: 2,
                    network,
                    session_id: Some("sess-1".into()),
                    acquisition: Some(MemberAcquisition::Reused),
                    total_time: Duration::from_millis(4),
                    response_time: Some(Duration::from_millis(3)),
                    failure: None,
                };
                assert!(snapshot.links.apply_ping_round(network, peer, 1, ping2, 2, Some(direct_links)));
            }
            3 => {
                assert!(snapshot.links.begin_throughput(
                    network,
                    peer,
                    2,
                    LinkThroughputMode::RawTcp4
                ));
                // Round 3 fails with a secret-tainted error; both Links tab and diagnostic strip must redact secrets.
                let current = MemberLinks {
                    network,
                    peers: vec![MemberLink {
                        peer,
                        display_name: Some("u22sz".into()),
                        session: Some(MemberLinkSession {
                            id: Some("sess-1".into()),
                            paths: vec![
                                MemberLinkPath {
                                    id: "p-relay".into(),
                                    kind: MemberPathKind::Relay,
                                    selected: false,
                                    address_scope: None,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(42_500),
                                        lost_packets: Some(1),
                                    },
                                },
                                MemberLinkPath {
                                    id: "p-direct".into(),
                                    kind: MemberPathKind::Direct,
                                    selected: true,
                                    address_scope: None,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(3_200),
                                        lost_packets: Some(0),
                                    },
                                },
                            ],
                        }),
                    }],
                    member_data_relay_enabled: true,
                    member_data_relay_available: true,
                };
                let ping3 = MemberPing {
                    request_id: 3,
                    network,
                    session_id: Some("sess-1".into()),
                    acquisition: Some(MemberAcquisition::Reused),
                    total_time: Duration::from_millis(500),
                    response_time: None,
                    failure: Some(MemberPingFailure {
                        stage: MemberPingStage::Response,
                        reason: "timeout token=SECRET_XYZ Authorization: Bearer SPACED_SECRET miopunch://invite/LEAK".into(),
                    }),
                };
                assert!(snapshot.links.apply_ping_round(network, peer, 1, ping3, 3, Some(current)));
            }
            4 => {
                assert!(snapshot.links.cancel_throughput(network, peer));
                // A completion queued just before Stop must not replace the stopped state.
                snapshot.links.finish_throughput(network, peer, 2, probe_result.clone());
            }
            5 => {
                assert!(snapshot.links.begin_throughput(
                    network,
                    peer,
                    3,
                    LinkThroughputMode::RawTcp1
                ));
                snapshot.links.finish_throughput(
                    network,
                    peer,
                    3,
                    LinkThroughputResult {
                        mode: LinkThroughputMode::RawTcp1,
                        streams: 1,
                        stop_reason: LinkThroughputStopReason::Failed,
                        failure: Some(LinkThroughputFailure::TcpUnreachable),
                        detail: Some("直连裸 TCP 端口不可达（192.0.2.10:4433: connection refused）".into()),
                        ..probe_result.clone()
                    },
                );
            }
            _ => {}
        });
    });

    view().child(ui.screen_region()).child(text(move || {
        let message = ui.message.get();
        if message.is_empty() {
            ui.state.with(|state| state.message.clone())
        } else {
            message
        }
    }))
}

#[cfg(feature = "host-runtime")]
#[test]
fn ping_and_throughput_refresh_links_without_remounting_controls() {
    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(720.0)));
    core.set_content_culling(false);
    core.mount_root(&element::Root::of::<LinksPingDuringRefresh>());
    let initial = core.commit().expect("links screen mounted");

    let copy_btn = find_press_node(&initial.items, "复制诊断摘要");
    let relay_btn = find_press_node(&initial.items, "成员数据中继已开启 · 关闭");
    let ping_btn = find_press_node(&initial.items, "Ping");
    let devices_tab = find_press_node(&initial.items, "设备");
    let cross_tab = find_press_node(&initial.items, "跨屏");
    let [ch1, ch4, tcp1, tcp4] = ["通道 1流", "通道 4流", "裸TCP 1流", "裸TCP 4流"]
        .map(|label| find_press_node(&initial.items, label));
    let preserved = [
        copy_btn,
        relay_btn,
        ping_btn,
        devices_tab,
        cross_tab,
        ch1,
        ch4,
        tcp1,
        tcp4,
    ];
    assert!(core.component_event(ch4, EventKind::Press, &EventPayload::None));
    assert!(matches!(
        PING_ACTIONS
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .try_recv()
            .unwrap(),
        Action::StartThroughput(_, _, LinkThroughputMode::Channel4)
    ));

    // Clicking Ping emits StartPing action for the peer.
    assert!(core.component_event(ping_btn, EventKind::Press, &EventPayload::None));
    {
        let mut rx_guard = PING_ACTIONS.lock().expect("ping action receiver");
        let rx = rx_guard.as_mut().expect("receiver present");
        let action = rx.try_recv().expect("StartPing action emitted");
        assert!(matches!(action, Action::StartPing(_, _)));
    }

    // Round 1: Relay path + RTT 42.5 ms appear immediately on both Links tab and diagnostic strip.
    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let round1 = core.commit().expect("round 1 applied");
    assert!(round1.items.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. }
            if text.text == "测速中(通道 4流)：55.0 MB/s (440.0 Mb/s) · 路径 中继 · RTT 42.5 ms · 丢包 +1 · 1s"
    )));
    assert!(
        !round1
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if preserved.contains(id))),
        "round 1 ping refresh deleted unchanged controls"
    );
    assert!(round1.items.iter().any(|item| match item {
        MountItem::AccessibilityLabel { id, label } => *id == ping_btn && label.as_deref() == Some("停止 Ping"),
        MountItem::ViewProps { id, props, .. } => *id == ping_btn && props.accessibility.label.as_deref() == Some("停止 Ping"),
        _ => false,
    }));
    for button in [ch1, ch4, tcp1, tcp4] {
        assert!(round1.items.iter().any(|item| matches!(
            item, MountItem::ViewProps { id, props, .. }
                if *id == button && props.accessibility.state.disabled
        )));
    }
    assert!(round1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("1 条会话 · 1 条数据路径 · 当前选中中继 · RTT 42.5 ms"))
    }));
    assert!(round1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("链路：会话 1/1 ·") && text.text.contains("中继 · RTT 42.5 ms · 丢包 1 包"))
    }));
    assert!(round1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("Ping #1 成功 · 新建会话"))
    }));

    // Click "展开路径" before Round 2 to verify expanded paths stay live and control is retained.
    let expand_btn = find_press_node(&round1.items, "展开路径");
    assert!(core.component_event(expand_btn, EventKind::Press, &EventPayload::None));
    let expanded = core.commit().expect("paths expanded");
    assert!(expanded.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("路径 p-relay · 中继 · 已选中 · RTT 42.5 ms · 累计丢包 1 包"))
    }));
    assert!(!expanded.items.iter().any(|item| matches!(
        item, MountItem::Delete { id } if *id == expand_btn
    )));
    assert!(expanded.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "收起路径"
    )));

    // Round 2: Direct upgrade + RTT 3.2 ms refresh synchronously without deleting any control.
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let round2 = core.commit().expect("round 2 applied");
    assert!(round2.items.iter().any(|item| matches!(
        item,
        MountItem::Text { text, .. }
            if text.text == "测速(通道 4流)：82.4 MB/s (659.2 Mb/s) · 路径 直连 · RTT 3.0 ms · 丢包 +2 · 5.0s · 412 MB · 切路 1 次 · 已手动停止"
    )));
    assert!(
        !round2.items.iter().any(|item| {
            matches!(item, MountItem::Delete { id } if preserved.contains(id) || *id == expand_btn)
        }),
        "round 2 ping refresh deleted unchanged controls"
    );
    assert!(round2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("1 条会话 · 2 条数据路径 · 当前选中直连 · RTT 3.2 ms"))
    }));
    assert!(round2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("路径 p-direct · 直连 · 已选中 · RTT 3.2 ms · 累计丢包 0 包"))
    }));
    assert!(round2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("链路：会话 1/1 ·") && text.text.contains("直连 · RTT 3.2 ms · 丢包 0 包"))
    }));
    assert!(core.component_event(tcp1, EventKind::Press, &EventPayload::None));
    assert!(matches!(
        PING_ACTIONS.lock().unwrap().as_mut().unwrap().try_recv().unwrap(),
        Action::StartThroughput(_, _, LinkThroughputMode::RawTcp1)
    ));

    // Round 3: Failure updates both diagnostic error line AND Links Ping row with all secrets redacted.
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let round3 = core.commit().expect("round 3 applied");
    assert!(round3.items.iter().any(
        |item| matches!(item, MountItem::Text { text, .. } if text.text == "测速中(裸TCP 4流)…")
    ));
    let error_line = round3
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Text { text, .. } if text.text.starts_with("最近错误：") => {
                Some(text.text.as_str())
            }
            _ => None,
        })
        .expect("diagnostic error line updated");
    assert!(error_line.contains("Ping #3 等待响应"));
    assert!(error_line.contains("token=[已隐藏]"));
    assert!(error_line.contains("Authorization: [已隐藏]"));
    assert!(error_line.contains("[已隐藏链接]"));
    for item in &round3.items {
        if let MountItem::Text { text, .. } = item {
            for forbidden in ["SECRET_XYZ", "SPACED_SECRET", "LEAK"] {
                assert!(
                    !text.text.contains(forbidden),
                    "secret `{forbidden}` leaked into UI text: {}",
                    text.text
                );
            }
        }
    }

    // Clicking the same Ping button (now labeled "停止 Ping") emits StopPing.
    assert!(core.component_event(ping_btn, EventKind::Press, &EventPayload::None));
    {
        let mut rx_guard = PING_ACTIONS.lock().expect("ping action receiver");
        let rx = rx_guard.as_mut().expect("receiver present");
        let action = rx.try_recv().expect("StopPing action emitted");
        assert!(matches!(action, Action::StopPing(_, _)));
    }

    let stop = find_press_node(&round3.items, "停止测速");
    assert!(core.component_event(stop, EventKind::Press, &EventPayload::None));
    assert!(matches!(
        PING_ACTIONS
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .try_recv()
            .unwrap(),
        Action::StopThroughput(_, _)
    ));
    for expected in [
        "测速(裸TCP 4流)已停止",
        "测速(裸TCP 1流)失败：直连裸 TCP 端口不可达（192.0.2.10:4433: connection refused）",
    ] {
        clock.advance_to(clock.now() + Duration::from_secs(1));
        core.run_component_tasks();
        let change = core.commit().expect("throughput changed");
        assert!(
            change
                .items
                .iter()
                .any(|item| matches!(item, MountItem::Text { text, .. } if text.text == expected))
        );
        assert!(
            !change
                .items
                .iter()
                .any(|item| matches!(item, MountItem::Delete { id } if preserved.contains(id)))
        );
    }

    // The diagnostic strip stays mounted through Devices → Cross → Clipboard.
    assert!(core.component_event(devices_tab, EventKind::Press, &EventPayload::None));
    let on_devices = core.commit().expect("switched to devices");
    assert!(
        !on_devices
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if *id == copy_btn)),
        "tab switch to Devices must keep cross-tab diagnostic strip mounted"
    );

    assert!(core.component_event(cross_tab, EventKind::Press, &EventPayload::None));
    let on_cross = core.commit().expect("switched to cross-screen workbench");
    assert!(!on_cross.items.iter().any(|item| matches!(
        item, MountItem::Delete { id } | MountItem::Remove { id } if *id == copy_btn
    )));
    let clipboard_tab = find_press_node(&on_cross.items, "剪贴板");
    assert!(core.component_event(clipboard_tab, EventKind::Press, &EventPayload::None));
    let on_clipboard = core.commit().expect("switched to clipboard");
    assert!(on_clipboard.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "通用剪贴板"
    )));
    assert!(
        !on_clipboard
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if *id == copy_btn)),
        "tab switch to Clipboard must keep cross-tab diagnostic strip mounted"
    );

    // Clicking "复制诊断摘要" emits clipboard command with secret-free summary and confirmation notice.
    assert!(core.component_event(copy_btn, EventKind::Press, &EventPayload::None));
    let copied = core.commit().expect("copied diagnostic summary");
    assert!(copied.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "已复制诊断摘要（不含敏感信息）。")
    }));
    let clipboard_cmd = copied
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Command { command, .. } => {
                let debug = format!("{command:?}");
                debug.contains("MioCube 诊断摘要").then_some(debug)
            }
            _ => None,
        })
        .expect("clipboard write command emitted");
    assert!(clipboard_cmd.contains("直连 · RTT 3.2 ms · 丢包 0 包"));
    assert!(!clipboard_cmd.contains("NEVER_EXPOSE_IN_DIAGNOSTICS"));
    assert!(!clipboard_cmd.contains("SECRET_XYZ"));
    assert!(!clipboard_cmd.contains("SPACED_SECRET"));
    assert!(!clipboard_cmd.contains("LEAK"));
}

#[cfg(feature = "host-runtime")]
#[test]
fn copied_diagnostics_redact_peer_display_names_on_both_link_lines() {
    let peer = links::tests::test_peer(1);
    let name = r"Office C:\Users\private-fixture /home/private-fixture token=PEER_TOKEN";
    let snapshot = Snapshot {
        devices: vec![node::Device {
            id: peer.to_string(),
            display_name: Some(name.into()),
            own: false,
            administrator: false,
        }],
        links: links::Snapshot::from_test_parts(
            Some(MemberLinks {
                network: links::tests::test_network(0),
                peers: vec![MemberLink {
                    peer,
                    display_name: Some(name.into()),
                    session: Some(MemberLinkSession {
                        id: None,
                        paths: vec![],
                    }),
                }],
                member_data_relay_enabled: true,
                member_data_relay_available: true,
            }),
            None,
        ),
        ..Default::default()
    };
    let text = diagnostics::Summary::from_snapshot(&snapshot).to_clipboard_text();
    let redacted = "Office [本地路径] [本地路径] token=[已隐藏]";
    assert!(text.contains(&format!("链路：会话 1/1 · {redacted}")));
    assert!(text.contains(&format!("- {redacted} · 1 会话")));
    assert!(!text.contains("private-fixture"));
    assert!(!text.contains("PEER_TOKEN"));
}

#[cfg(feature = "host-runtime")]
static FILES_ACTIONS: Mutex<Option<UnboundedReceiver<Action>>> = Mutex::new(None);
#[cfg(feature = "host-runtime")]
static FILES_WORKER: OnceLock<Worker> = OnceLock::new();

#[cfg(not(feature = "host-runtime"))]
use miocube_types::{
    files::FileError,
    host_ipc::{FileStateDto as FileState, FileTaskStatusDto as FileTaskStatus},
};

fn make_file_task(
    id: &str,
    direction: &str,
    peer: &str,
    name: &str,
    directory: bool,
    state: FileState,
    bytes: u64,
    size: u64,
    local_path: Option<&str>,
    error: Option<FileError>,
) -> FileTaskStatus {
    FileTaskStatus {
        id: id.into(),
        direction: direction.into(),
        peer: peer.into(),
        name: name.into(),
        directory,
        size,
        bytes,
        state,
        attempts: 1,
        resumed_bytes: 0,
        receipt: None,
        local_path: local_path.map(PathBuf::from),
        error,
        can_check_saved: false,
        transport: None,
    }
}

#[cfg(feature = "host-runtime")]
#[component]
fn FilesWorkbenchDuringRefresh() -> impl IntoElement {
    let network = links::tests::test_network(2);
    let local = links::tests::test_peer(10);
    let peer = links::tests::test_peer(11);
    let peer_id = peer.to_string();

    let relay_links = links::Snapshot::from_test_parts(
        Some(MemberLinks {
            network,
            peers: vec![MemberLink {
                peer,
                display_name: Some("u22sz".into()),
                session: Some(MemberLinkSession {
                    id: Some("sess-files-1".into()),
                    paths: vec![MemberLinkPath {
                        id: "p-relay".into(),
                        kind: MemberPathKind::Relay,
                        selected: true,
                        address_scope: None,
                        relay_via: None,
                        quality: MemberPathQuality {
                            rtt_us: Some(48_000),
                            lost_packets: Some(0),
                        },
                    }],
                }),
            }],
            member_data_relay_enabled: true,
            member_data_relay_available: true,
        }),
        None,
    );

    let initial_shares = vec![FileShareStatus {
        id: 1,
        peer: peer_id.clone(),
        items: vec![FileShareItem {
            entry_id: 1,
            task_id: "send-active".into(),
            name: "video.bin".into(),
            size: 4096,
            directory: false,
            outcome: FileShareItemOutcome::Task {
                status: Box::new(make_file_task(
                    "send-active",
                    "send",
                    &peer_id,
                    "video.bin",
                    false,
                    FileState::Transferring,
                    1024,
                    4096,
                    None,
                    None,
                )),
            },
        }],
    }];
    let initial_tasks = vec![
        make_file_task(
            "send-paused",
            "send",
            &peer_id,
            "bundle.tar",
            false,
            FileState::Paused,
            2048,
            8192,
            None,
            Some(FileError::Interrupted),
        ),
        make_file_task(
            "recv-paused",
            "receive",
            &peer_id,
            "partial.dat",
            false,
            FileState::Paused,
            512,
            4096,
            Some("/tmp/downloads/.partial.dat.part"),
            None,
        ),
        make_file_task(
            "recv-file-done",
            "receive",
            &peer_id,
            "report.pdf",
            false,
            FileState::Complete,
            4096,
            4096,
            Some("/tmp/downloads/report.pdf"),
            None,
        ),
        make_file_task(
            "recv-dir-done",
            "receive",
            &peer_id,
            "project-tree",
            true,
            FileState::Complete,
            8192,
            8192,
            Some("/tmp/downloads/project-tree"),
            None,
        ),
    ];
    let mut initial_rates = BTreeMap::new();
    initial_rates.insert("send-active".into(), 1_572_864); // 1.50 MB/s

    let initial = Snapshot {
        stage: Stage::Ready,
        code: "miopunch://invite/FILES_NEVER_LEAK".into(),
        devices: vec![
            node::Device {
                id: local.to_string(),
                display_name: Some("LAPTOP".into()),
                own: true,
                administrator: true,
            },
            node::Device {
                id: peer_id.clone(),
                display_name: Some("u22sz".into()),
                own: false,
                administrator: false,
            },
        ],
        administrator: true,
        links: relay_links,
        files: shares::Snapshot::for_test(
            true,
            vec![peer_id.clone()],
            initial_shares,
            initial_tasks,
            initial_rates,
        ),
        ..Default::default()
    };

    let worker = FILES_WORKER.get_or_init(|| {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        *FILES_ACTIONS.lock().expect("files action receiver") = Some(receiver);
        Worker {
            sender,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        }
    });
    let ui = Ui::new(worker, with_local_member(initial));
    ui.navigate(Route::Files(None));

    let step = signal(0u32);
    let peer_for_ticks = peer_id.clone();
    element::set_interval(Duration::from_secs(2), move || {
        let next_step = step.get() + 1;
        step.set(next_step);
        ui.state.update(|snapshot| match next_step {
            1 => {
                // Progress advances, rate changes, and link upgrades from Relay to Direct.
                snapshot.links = links::Snapshot::from_test_parts(
                    Some(MemberLinks {
                        network,
                        peers: vec![MemberLink {
                            peer,
                            display_name: Some("u22sz".into()),
                            session: Some(MemberLinkSession {
                                id: Some("sess-files-1".into()),
                                paths: vec![MemberLinkPath {
                                    id: "p-direct".into(),
                                    kind: MemberPathKind::Direct,
                                    selected: true,
                                    address_scope: None,
                                    relay_via: None,
                                    quality: MemberPathQuality {
                                        rtt_us: Some(3_500),
                                        lost_packets: Some(0),
                                    },
                                }],
                            }),
                        }],
                        member_data_relay_enabled: true,
                        member_data_relay_available: true,
                    }),
                    None,
                );
                let shares = vec![FileShareStatus {
                    id: 1,
                    peer: peer_for_ticks.clone(),
                    items: vec![FileShareItem {
                        entry_id: 1,
                        task_id: "send-active".into(),
                        name: "video.bin".into(),
                        size: 4096,
                        directory: false,
                        outcome: FileShareItemOutcome::Task {
                            status: Box::new(make_file_task(
                                "send-active",
                                "send",
                                &peer_for_ticks,
                                "video.bin",
                                false,
                                FileState::Transferring,
                                3072,
                                4096,
                                None,
                                None,
                            )),
                        },
                    }],
                }];
                let tasks = vec![
                    make_file_task(
                        "send-paused",
                        "send",
                        &peer_for_ticks,
                        "bundle.tar",
                        false,
                        FileState::Paused,
                        2048,
                        8192,
                        None,
                        Some(FileError::Interrupted),
                    ),
                    make_file_task(
                        "recv-paused",
                        "receive",
                        &peer_for_ticks,
                        "partial.dat",
                        false,
                        FileState::Paused,
                        512,
                        4096,
                        Some("/tmp/downloads/.partial.dat.part"),
                        None,
                    ),
                    make_file_task(
                        "recv-file-done",
                        "receive",
                        &peer_for_ticks,
                        "report.pdf",
                        false,
                        FileState::Complete,
                        4096,
                        4096,
                        Some("/tmp/downloads/report.pdf"),
                        None,
                    ),
                    make_file_task(
                        "recv-dir-done",
                        "receive",
                        &peer_for_ticks,
                        "project-tree",
                        true,
                        FileState::Complete,
                        8192,
                        8192,
                        Some("/tmp/downloads/project-tree"),
                        None,
                    ),
                ];
                let mut rates = BTreeMap::new();
                rates.insert("send-active".into(), 2_621_440); // 2.50 MB/s
                let mut next_files = shares::Snapshot::for_test(
                    true,
                    vec![peer_for_ticks.clone()],
                    shares,
                    tasks,
                    rates,
                );
                next_files.sync_error_from(&snapshot.files);
                snapshot.files = next_files;
            }
            2 => {
                // Receiver cleared partial and sender pressed Continue -> RestartRequired.
                let shares = vec![FileShareStatus {
                    id: 1,
                    peer: peer_for_ticks.clone(),
                    items: vec![FileShareItem {
                        entry_id: 1,
                        task_id: "send-active".into(),
                        name: "video.bin".into(),
                        size: 4096,
                        directory: false,
                        outcome: FileShareItemOutcome::Task {
                            status: Box::new(make_file_task(
                                "send-active",
                                "send",
                                &peer_for_ticks,
                                "video.bin",
                                false,
                                FileState::Transferring,
                                3584,
                                4096,
                                None,
                                None,
                            )),
                        },
                    }],
                }];
                let tasks = vec![
                    make_file_task(
                        "send-paused",
                        "send",
                        &peer_for_ticks,
                        "bundle.tar",
                        false,
                        FileState::Paused,
                        2048,
                        8192,
                        None,
                        Some(FileError::RestartRequired),
                    ),
                    make_file_task(
                        "recv-paused",
                        "receive",
                        &peer_for_ticks,
                        "partial.dat",
                        false,
                        FileState::Paused,
                        512,
                        4096,
                        Some("/tmp/downloads/.partial.dat.part"),
                        None,
                    ),
                    make_file_task(
                        "recv-file-done",
                        "receive",
                        &peer_for_ticks,
                        "report.pdf",
                        false,
                        FileState::Complete,
                        4096,
                        4096,
                        Some("/tmp/downloads/report.pdf"),
                        None,
                    ),
                    make_file_task(
                        "recv-dir-done",
                        "receive",
                        &peer_for_ticks,
                        "project-tree",
                        true,
                        FileState::Complete,
                        8192,
                        8192,
                        Some("/tmp/downloads/project-tree"),
                        None,
                    ),
                ];
                let mut rates = BTreeMap::new();
                rates.insert("send-active".into(), 2_621_440);
                let mut next_files = shares::Snapshot::for_test(
                    true,
                    vec![peer_for_ticks.clone()],
                    shares,
                    tasks,
                    rates,
                );
                next_files.sync_error_from(&snapshot.files);
                snapshot.files = next_files;
            }
            3 => {
                // Secret-tainted InvalidSource detail must be sanitized everywhere.
                let shares = vec![FileShareStatus {
                    id: 1,
                    peer: peer_for_ticks.clone(),
                    items: vec![FileShareItem {
                        entry_id: 1,
                        task_id: "send-invalid".into(),
                        name: "bad.bin".into(),
                        size: 0,
                        directory: false,
                        outcome: FileShareItemOutcome::InvalidSource {
                            detail:
                                "open failed token=SECRET_FILE_TOK miopunch://invite/SECRET_INVITE"
                                    .into(),
                        },
                    }],
                }];
                let tasks = vec![
                    make_file_task(
                        "recv-file-done",
                        "receive",
                        &peer_for_ticks,
                        "report.pdf",
                        false,
                        FileState::Complete,
                        4096,
                        4096,
                        Some("/tmp/downloads/report.pdf"),
                        None,
                    ),
                    make_file_task(
                        "recv-dir-done",
                        "receive",
                        &peer_for_ticks,
                        "project-tree",
                        true,
                        FileState::Complete,
                        8192,
                        8192,
                        Some("/tmp/downloads/project-tree"),
                        None,
                    ),
                ];
                let mut next_files = shares::Snapshot::for_test(
                    true,
                    vec![peer_for_ticks.clone()],
                    shares,
                    tasks,
                    BTreeMap::new(),
                );
                next_files.sync_error_from(&snapshot.files);
                snapshot.files = next_files;
            }
            _ => {}
        });
    });

    view().child(ui.screen_region()).child(text(move || {
        let message = ui.message.get();
        if message.is_empty() {
            ui.state.with(|state| state.message.clone())
        } else {
            message
        }
    }))
}

#[cfg(feature = "host-runtime")]
#[test]
fn files_workbench_keeps_controls_across_ticks_and_surfaces_live_diagnostics() {
    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
    core.mount_root(&element::Root::of::<FilesWorkbenchDuringRefresh>());
    let mut initial = core.commit().expect("files workbench mounted");

    // Diagnostics are mounted before scrolling through the transfer history.
    assert!(initial.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "文件传输诊断 · 接收：开 · 活动 1 / 总 5 · 速率 1.50 MB/s")
    }));
    assert!(initial.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "传输路径：u22sz 中继 48.0 ms")
    }));
    assert!(initial.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("文件 开(活动 1/总 5 · 1.50 MB/s)"))
    }));

    // Include offscreen history rows when checking their controls across ticks.
    core.set_content_culling(false);
    if let Some(history) = core.commit() {
        initial.items.extend(history.items);
    }
    assert!(initial.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "传输中 · 1024 / 4096 字节 · 1.50 MB/s · 中继 48.0 ms")
    }));

    // Completed file task exposes BOTH "打开文件" and "打开所在目录";
    // completed directory task exposes BOTH "打开文件夹" and "打开所在目录".
    let open_file_btn = find_press_node(&initial.items, "打开文件");
    let open_dir_btn = find_press_node(&initial.items, "打开文件夹");
    let open_parent_btns = find_all_press_nodes(&initial.items, "打开所在目录");
    assert_eq!(
        open_parent_btns.len(),
        2,
        "both completed file and completed directory tasks must render 打开所在目录"
    );

    let select_files_btn = find_press_node(&initial.items, "选择文件…");
    let select_folders_btn = find_press_node(&initial.items, "选择文件夹…");
    let select_recv_folder_btn = find_press_node(&initial.items, "选择接收文件夹…");
    let continue_btn = find_press_node(&initial.items, "继续");
    let abandon_btn = find_press_node(&initial.items, "放弃");
    let clear_partial_btn = find_press_node(&initial.items, "清理半文件");
    let copy_diag_btn = find_press_node(&initial.items, "复制诊断摘要");

    let preserved_tick1 = [
        select_files_btn,
        select_folders_btn,
        select_recv_folder_btn,
        continue_btn,
        abandon_btn,
        clear_partial_btn,
        open_file_btn,
        open_dir_btn,
        open_parent_btns[0],
        open_parent_btns[1],
        copy_diag_btn,
    ];

    // Tick 1 (+2s): progress, rate, and route update from Relay to Direct without recreating controls.
    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(2));
    core.run_component_tasks();
    let tick1 = core.commit().expect("tick 1 applied");
    assert!(
        !tick1
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if preserved_tick1.contains(id))),
        "2-second progress/rate/RTT refresh deleted unchanged interactive controls"
    );
    assert!(tick1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "传输中 · 3072 / 4096 字节 · 2.50 MB/s · 直连 3.5 ms")
    }));
    assert!(tick1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "文件传输诊断 · 接收：开 · 活动 1 / 总 5 · 速率 2.50 MB/s")
    }));
    assert!(tick1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "传输路径：u22sz 直连 3.5 ms")
    }));
    assert!(tick1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("文件 开(活动 1/总 5 · 2.50 MB/s)"))
    }));

    // Original press nodes remain interactive after refresh and emit exact actions.
    assert!(core.component_event(continue_btn, EventKind::Press, &EventPayload::None));
    assert!(core.component_event(abandon_btn, EventKind::Press, &EventPayload::None));
    assert!(core.component_event(clear_partial_btn, EventKind::Press, &EventPayload::None));
    {
        let mut rx_guard = FILES_ACTIONS.lock().expect("files action receiver");
        let rx = rx_guard.as_mut().expect("receiver present");
        assert!(matches!(
            rx.try_recv().expect("Continue action"),
            Action::Files(shares::Action::Continue { ref task, source: None }) if task == "send-paused"
        ));
        assert!(matches!(
            rx.try_recv().expect("Abandon action"),
            Action::Files(shares::Action::Abandon(ref task)) if task == "send-paused"
        ));
        assert!(matches!(
            rx.try_recv().expect("ClearPartial action"),
            Action::Files(shares::Action::ClearPartial(ref task)) if task == "recv-paused"
        ));
    }

    // Tick 2 (+2s): RestartRequired after receiver ClearPartial + sender Continue.
    clock.advance_to(clock.now() + Duration::from_secs(2));
    core.run_component_tasks();
    let tick2 = core.commit().expect("tick 2 applied");
    assert!(tick2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "接收端已清理半文件。请从头发送。")
    }));
    assert!(tick2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "最近文件错误：接收端已清理半文件。请从头发送。")
    }));
    assert!(tick2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "最近错误：接收端已清理半文件。请从头发送。")
    }));
    // Continue button is removed once RestartRequired is reported, while unrelated controls stay alive.
    assert!(
        tick2
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if *id == continue_btn)),
        "Continue button must disappear after RestartRequired"
    );
    let still_preserved = [
        select_files_btn,
        select_folders_btn,
        select_recv_folder_btn,
        abandon_btn,
        clear_partial_btn,
        open_file_btn,
        open_dir_btn,
        open_parent_btns[0],
        open_parent_btns[1],
        copy_diag_btn,
    ];
    assert!(
        !tick2
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if still_preserved.contains(id))),
        "RestartRequired transition deleted unrelated controls"
    );

    // Tick 3 (+2s): secret-tainted file failure is sanitized in both panel and diagnostic summary.
    clock.advance_to(clock.now() + Duration::from_secs(2));
    core.run_component_tasks();
    let tick3 = core.commit().expect("tick 3 applied");
    assert!(tick3.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("最近文件错误：源文件不可读 · open failed token=[已隐藏] [已隐藏链接]"))
    }));
    for item in &tick3.items {
        if let MountItem::Text { text, .. } = item {
            for forbidden in ["SECRET_FILE_TOK", "SECRET_INVITE", "FILES_NEVER_LEAK"] {
                assert!(
                    !text.text.contains(forbidden),
                    "secret `{forbidden}` leaked into UI text: {}",
                    text.text
                );
            }
        }
    }
    assert!(core.component_event(copy_diag_btn, EventKind::Press, &EventPayload::None));
    let copied = core.commit().expect("copied files diagnostic summary");
    let clipboard_cmd = copied
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Command { command, .. } => {
                let debug = format!("{command:?}");
                debug.contains("MioCube 诊断摘要").then_some(debug)
            }
            _ => None,
        })
        .expect("clipboard summary command");
    assert!(clipboard_cmd.contains("token=[已隐藏]"));
    assert!(!clipboard_cmd.contains("SECRET_FILE_TOK"));
    assert!(!clipboard_cmd.contains("SECRET_INVITE"));
    assert!(!clipboard_cmd.contains("FILES_NEVER_LEAK"));
}

#[cfg(feature = "host-runtime")]
#[component]
fn FilesErrorRecencyDuringRefresh() -> impl IntoElement {
    let local = links::tests::test_peer(20);
    let peer = links::tests::test_peer(21);
    let peer_id = peer.to_string();

    let old_paused = make_file_task(
        "old-persisted-paused",
        "send",
        &peer_id,
        "legacy.bin",
        false,
        FileState::Paused,
        512,
        4096,
        None,
        Some(FileError::Interrupted),
    );
    let initial = Snapshot {
        stage: Stage::Ready,
        devices: vec![
            node::Device {
                id: local.to_string(),
                display_name: Some("LAPTOP".into()),
                own: true,
                administrator: true,
            },
            node::Device {
                id: peer_id.clone(),
                display_name: Some("u22sz".into()),
                own: false,
                administrator: false,
            },
        ],
        administrator: true,
        files: shares::Snapshot::for_test(
            true,
            vec![peer_id.clone()],
            Vec::new(),
            vec![old_paused.clone()],
            BTreeMap::new(),
        ),
        ..Default::default()
    };

    static RECENCY_WORKER: OnceLock<Worker> = OnceLock::new();
    let ui = Ui::new(
        RECENCY_WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        }),
        with_local_member(initial),
    );
    ui.navigate(Route::Files(None));

    let step = signal(0u32);
    element::set_interval(Duration::from_secs(1), move || {
        let next_step = step.get() + 1;
        step.set(next_step);
        ui.state.update(|snapshot| {
            let invalid_share = FileShareStatus {
                id: 10,
                peer: peer_id.clone(),
                items: vec![FileShareItem {
                    entry_id: 1,
                    task_id: "share-invalid".into(),
                    name: "missing.bin".into(),
                    size: 0,
                    directory: false,
                    outcome: FileShareItemOutcome::InvalidSource {
                        detail: "unreadable source".into(),
                    },
                }],
            };
            let failed_share = FileShareStatus {
                id: 11,
                peer: peer_id.clone(),
                items: vec![FileShareItem {
                    entry_id: 1,
                    task_id: "share-restart".into(),
                    name: "retry.bin".into(),
                    size: 4096,
                    directory: false,
                    outcome: FileShareItemOutcome::Task {
                        status: Box::new(make_file_task(
                            "share-restart",
                            "send",
                            &peer_id,
                            "retry.bin",
                            false,
                            FileState::Paused,
                            1024,
                            4096,
                            None,
                            Some(FileError::RestartRequired),
                        )),
                    },
                }],
            };
            let (shares, tasks) = match next_step {
                1 => (vec![invalid_share], vec![old_paused.clone()]),
                2 => (vec![invalid_share, failed_share], vec![old_paused.clone()]),
                3 => {
                    let mut updated_task = old_paused.clone();
                    updated_task.error = Some(FileError::AccessRevoked);
                    (vec![invalid_share, failed_share], vec![updated_task])
                }
                _ => return,
            };
            let mut next_files = shares::Snapshot::for_test(
                true,
                vec![peer_id.clone()],
                shares,
                tasks,
                BTreeMap::new(),
            );
            next_files.sync_error_from(&snapshot.files);
            snapshot.files = next_files;
        });
    });

    ui.screen_region()
}

#[cfg(feature = "host-runtime")]
#[test]
fn newer_share_failures_are_not_shadowed_by_older_paused_task_errors_in_ui() {
    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(720.0)));
    core.mount_root(&element::Root::of::<FilesErrorRecencyDuringRefresh>());
    let initial = core.commit().expect("initial error recency mounted");

    assert!(initial.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "最近文件错误：暂时联系不到接收设备。")
    }));
    assert!(initial.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "最近错误：暂时联系不到接收设备。")
    }));

    // Tick 1: new grouped share InvalidSource overrides older paused task error in both surfaces.
    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let tick1 = core.commit().expect("tick 1 applied");
    assert!(tick1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "最近文件错误：源文件不可读 · unreadable source")
    }));
    assert!(tick1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "最近错误：源文件不可读 · unreadable source")
    }));

    // Tick 2: newer grouped share RestartRequired overrides both older task and earlier share errors.
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let tick2 = core.commit().expect("tick 2 applied");
    assert!(tick2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "最近文件错误：接收端已清理半文件。请从头发送。")
    }));
    assert!(tick2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "最近错误：接收端已清理半文件。请从头发送。")
    }));

    // Tick 3: older task changes to a newer error (AccessRevoked) and now takes precedence.
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let tick3 = core.commit().expect("tick 3 applied");
    assert!(tick3.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "最近文件错误：文件访问权限已撤销")
    }));
    assert!(tick3.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "最近错误：文件访问权限已撤销")
    }));
}

static CLIPBOARD_WORKER: OnceLock<Worker> = OnceLock::new();
static CLIPBOARD_ACTIONS: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<Action>>> =
    Mutex::new(None);

#[test]
fn repeated_clipboard_failure_becomes_latest_only_when_the_count_changes() {
    let clipboard_error = "剪贴板传输中断或超时";
    let file_error = "文件访问权限已撤销";
    let panel = |failed| {
        clipboard::Panel::from_test_status(ClipboardStatus {
            capability: clipboard_capability(),
            enabled: true,
            current_formats: vec![],
            announced: 0,
            received: 0,
            installed: 0,
            served: 0,
            body_bytes: 0,
            rendered: 0,
            failed,
            paste_rate_bytes_per_sec: 0,
            paste_active: false,
            last_error: Some(clipboard_error.into()),
        })
    };
    let mut snapshot = Snapshot {
        clipboard: Some(panel(1)),
        ..Default::default()
    };
    let latest = |snapshot: &Snapshot| diagnostics::Summary::from_snapshot(snapshot).last_error;
    assert_eq!(latest(&snapshot).as_deref(), Some(clipboard_error));

    snapshot.files = shares::Snapshot::for_test(
        true,
        vec!["peer".into()],
        vec![],
        vec![make_file_task(
            "revoked",
            "send",
            "peer",
            "file.txt",
            false,
            FileState::Paused,
            0,
            1,
            None,
            Some(FileError::AccessRevoked),
        )],
        BTreeMap::new(),
    );
    assert_eq!(latest(&snapshot).as_deref(), Some(file_error));

    let mut unchanged = panel(1);
    unchanged.sync_error_from(snapshot.clipboard.as_ref());
    snapshot.clipboard = Some(unchanged);
    assert_eq!(latest(&snapshot).as_deref(), Some(file_error));

    let mut repeated = panel(2);
    repeated.sync_error_from(snapshot.clipboard.as_ref());
    snapshot.clipboard = Some(repeated);
    assert_eq!(latest(&snapshot).as_deref(), Some(clipboard_error));
}

#[component]
fn ClipboardDuringRefresh() -> impl IntoElement {
    let peer_id = "2222222222222222222222222222222222222222222222222222222222222222".to_string();
    let initial = Snapshot {
        stage: Stage::Ready,
        devices: vec![
            node::Device {
                id: "1111111111111111111111111111111111111111111111111111111111111111".into(),
                display_name: Some("win11".into()),
                own: true,
                administrator: true,
            },
            node::Device {
                id: peer_id.clone(),
                display_name: Some("u22sz".into()),
                own: false,
                administrator: false,
            },
        ],
        administrator: true,
        clipboard: Some(clipboard::Panel::from_test_status_with_peers(
            ClipboardStatus {
                capability: clipboard_capability(),
                enabled: true,
                announced: 1,
                received: 1,
                installed: 1,
                served: 0,
                body_bytes: 0,
                rendered: 0,
                failed: 0,
                paste_rate_bytes_per_sec: 0,
                paste_active: false,
                current_formats: vec![Format::PlainUtf8],
                last_error: None,
            },
            vec![(peer_id.clone(), true)],
        )),
        ..Default::default()
    };
    let worker = CLIPBOARD_WORKER.get_or_init(|| {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        *CLIPBOARD_ACTIONS.lock().expect("clipboard action receiver") = Some(receiver);
        Worker {
            sender,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        }
    });
    let ui = Ui::new(worker, with_local_member(initial));
    ui.cross_tab.set(cross_v3::CrossTab::Clipboard);
    ui.navigate(Route::Cross);

    let tick = std::cell::Cell::new(0u8);
    let peer_for_tick = peer_id;
    set_interval(Duration::from_secs(1), move || {
        let next_tick = tick.get().saturating_add(1);
        tick.set(next_tick);
        ui.state.update(|snapshot| {
            let previous = snapshot.clipboard.as_ref();
            let mut next = match next_tick {
                1 => clipboard::Panel::from_test_status_with_peers(
                    ClipboardStatus {
                        capability: clipboard_capability(),
                        enabled: true,
                        announced: 2,
                        received: 2,
                        installed: 2,
                        served: 1,
                        body_bytes: 2048,
                        rendered: 1,
                        failed: 1,
                        paste_rate_bytes_per_sec: 12_500_000,
                        paste_active: true,
                        current_formats: vec![
                            Format::HtmlFragment,
                            Format::PlainUtf8,
                            Format::FileSelection,
                        ],
                        last_error: Some(
                            "clipboard fetch failed token=TOPSECRET miopunch://invite/LEAK".into(),
                        ),
                    },
                    vec![(peer_for_tick.clone(), true)],
                ),
                _ => clipboard::Panel::from_test_status_with_peers(
                    ClipboardStatus {
                        capability: clipboard_capability(),
                        enabled: false,
                        announced: 2,
                        received: 2,
                        installed: 2,
                        served: 1,
                        body_bytes: 2048,
                        rendered: 1,
                        failed: 1,
                        paste_rate_bytes_per_sec: 0,
                        paste_active: false,
                        current_formats: vec![Format::FileSelection],
                        last_error: None,
                    },
                    vec![(peer_for_tick.clone(), false)],
                ),
            };
            next.sync_error_from(previous);
            snapshot.clipboard = Some(next);
        });
    });

    ui.screen_region()
}

#[test]
fn clipboard_panel_refreshes_counters_formats_and_errors_without_destroying_controls() {
    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(720.0)));
    core.mount_root(&element::Root::of::<ClipboardDuringRefresh>());
    let initial = core.commit().expect("clipboard screen mounted");

    let toggle_btn = find_press_node(&initial.items, "关闭剪贴板接力");
    let peer_btn = find_press_node(&initial.items, "禁止 u22sz");
    let copy_btn = find_press_node(&initial.items, "复制诊断摘要");
    let clipboard_tab = find_press_node(&initial.items, "剪贴板");
    let preserved = [toggle_btn, peer_btn, copy_btn, clipboard_tab];

    assert!(initial.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "当前格式：纯文本")
    }));
    assert!(initial.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "公告 1 · 接收 1 · 安装 1 · 供数 0 · 正文 0 B · 呈现 0 · 失败 0")
    }));

    // Click peer access toggle before refresh: emits ClipboardAccess(..., false).
    assert!(core.component_event(peer_btn, EventKind::Press, &EventPayload::None));
    {
        let mut rx_guard = CLIPBOARD_ACTIONS.lock().expect("clipboard action receiver");
        let rx = rx_guard.as_mut().expect("receiver present");
        let action = rx.try_recv().expect("ClipboardAccess action emitted");
        assert!(matches!(action, Action::ClipboardAccess(_, false)));
    }

    // Tick 1: updated formats, all 7 counters, and redacted last_error appear without deleting controls.
    core.run_component_tasks();
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let tick1 = core.commit().expect("tick 1 applied");
    assert!(
        !tick1
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if preserved.contains(id))),
        "clipboard counter/error refresh deleted unchanged controls"
    );
    assert!(tick1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "当前格式：HTML 片段 · 纯文本 · 文件选区")
    }));
    let counter_id = tick1
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Text { id, text, .. }
                if text.text
                    == "公告 2 · 接收 2 · 安装 2 · 供数 1 · 正文 2.0 KiB · 呈现 1 · 失败 1" =>
            {
                Some(*id)
            }
            _ => None,
        })
        .expect("cumulative clipboard counters");
    assert!(tick1.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("剪贴板 开(公2/收2/装2/供1/呈1/败1) · 格式：HTML 片段 · 纯文本 · 文件选区"))
    }));
    let error_texts: Vec<&str> = tick1
        .items
        .iter()
        .filter_map(|item| match item {
            MountItem::Text { text, .. } if text.text.starts_with("最近错误：") => {
                Some(text.text.as_str())
            }
            _ => None,
        })
        .collect();
    assert!(
        error_texts.len() >= 2,
        "expected both diagnostic strip and clipboard panel error texts, got {error_texts:?}"
    );
    for text in error_texts {
        assert!(text.contains("clipboard fetch failed"));
        assert!(!text.contains("TOPSECRET"));
        assert!(!text.contains("LEAK"));
        assert!(text.contains("token=[已隐藏]"));
        assert!(text.contains("[已隐藏链接]"));
    }

    // Tick 2: disabling relay hides stale formats, not the cumulative counters.
    // The peer permission and its existing control can still be updated.
    clock.advance_to(clock.now() + Duration::from_secs(1));
    core.run_component_tasks();
    let tick2 = core.commit().expect("tick 2 applied");
    assert!(
        !tick2
            .items
            .iter()
            .any(|item| matches!(item, MountItem::Delete { id } if preserved.contains(id))),
        "peer toggle refresh deleted unchanged controls"
    );
    assert!(tick2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "当前格式：无")
    }));
    assert!(tick2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text.contains("剪贴板 关(公2/收2/装2/供1/呈1/败1) · 格式：无"))
    }));
    assert!(
        !tick2.items.iter().any(|item| match item {
            MountItem::Delete { id } => *id == counter_id,
            MountItem::Text { id, text, .. } =>
                *id == counter_id
                    && text.text
                        != "公告 2 · 接收 2 · 安装 2 · 供数 1 · 正文 2.0 KiB · 呈现 1 · 失败 1",
            _ => false,
        })
    );
    assert!(tick2.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "允许 u22sz")
    }));
    assert!(core.component_event(peer_btn, EventKind::Press, &EventPayload::None));
    {
        let mut rx_guard = CLIPBOARD_ACTIONS.lock().expect("clipboard action receiver");
        let rx = rx_guard.as_mut().expect("receiver present");
        let action = rx
            .try_recv()
            .expect("second ClipboardAccess action emitted");
        assert!(matches!(action, Action::ClipboardAccess(_, true)));
    }
}

#[test]
fn clipboard_paste_rate_displays_in_diagnostics_and_resets_when_idle() {
    let active = clipboard::Panel::from_test_status(ClipboardStatus {
        capability: clipboard_capability(),
        enabled: true,
        current_formats: vec![Format::FileSelection],
        announced: 1,
        received: 1,
        installed: 1,
        served: 0,
        body_bytes: 4 * 1024 * 1024,
        rendered: 0,
        failed: 0,
        paste_rate_bytes_per_sec: 25_600_000,
        paste_active: true,
        last_error: None,
    });
    assert!(
        active.diagnostic().slot.status.contains("粘贴 25.60 MB/s"),
        "unexpected active diagnostic: {}",
        active.diagnostic().slot.status
    );

    let idle = clipboard::Panel::from_test_status(ClipboardStatus {
        capability: clipboard_capability(),
        enabled: true,
        current_formats: vec![Format::FileSelection],
        announced: 1,
        received: 1,
        installed: 1,
        served: 0,
        body_bytes: 4 * 1024 * 1024,
        rendered: 1,
        failed: 0,
        paste_rate_bytes_per_sec: 0,
        paste_active: false,
        last_error: None,
    });
    assert!(
        !idle.diagnostic().slot.status.contains("粘贴"),
        "idle diagnostic should omit paste rate: {}",
        idle.diagnostic().slot.status
    );
    assert_eq!(clipboard::format_paste_rate(0), "0 B/s");
    assert_eq!(clipboard::format_paste_rate(850_000), "850.0 KB/s");
    assert_eq!(clipboard::format_paste_rate(12_500_000), "12.50 MB/s");
}

static INPUT_ACTIONS: Mutex<Option<UnboundedReceiver<Action>>> = Mutex::new(None);
static LAYOUT_ACTIONS: Mutex<Option<UnboundedReceiver<Action>>> = Mutex::new(None);

#[derive(Clone, PartialEq, Props)]
struct DesktopInputFixture {
    #[prop(default)]
    layout_drag: bool,
}

#[component]
fn DesktopInputDuringRefresh(props: DesktopInputFixture) -> impl IntoElement {
    use input_values::{
        Arrangement, DesktopDragStatus, DesktopInputEndReason, DesktopInputStatus, Placement,
        Point, Rect,
    };

    let ids = [
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
        "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
        "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
    ];
    let [here, left, right] = ids.map(|id| id.parse().unwrap());
    let monitors = vec![Rect::new(0, 0, 1600, 900)];
    let local_monitors = if props.layout_drag {
        vec![Rect::new(0, 0, 3840, 2160), Rect::new(3840, 0, 6400, 1440)]
    } else {
        monitors.clone()
    };
    let right_x = Rect::bounds(&local_monitors).unwrap().right;
    let arrangement = Arrangement::new(
        [(here, 0), (left, -1600), (right, right_x)]
            .into_iter()
            .map(|(node, x)| Placement {
                node,
                offset: Point::new(x, 0),
                monitors: if node == here {
                    local_monitors.clone()
                } else {
                    monitors.clone()
                },
            })
            .collect(),
    )
    .unwrap();
    let input = DesktopInputStatus {
        capable: true,
        enabled: true,
        available: true,
        standby: [left, right].into(),
        arrangement: Some(arrangement),
        layout_version: Some((1, here)),
        layout_pending_peers: Some(2),
        display_sizes: [(here, local_monitors)].into(),
        ..Default::default()
    };
    let initial = Snapshot {
        stage: Stage::Ready,
        devices: ids
            .into_iter()
            .zip(["本机", "左方设备", "右方设备"])
            .enumerate()
            .map(|(index, (id, name))| node::Device {
                id: id.into(),
                display_name: Some(name.into()),
                own: index == 0,
                administrator: false,
            })
            .collect(),
        desktop_input: desktop_input::ViewState::with_status(input.clone()),
        ..Default::default()
    };
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static LAYOUT_WORKER: OnceLock<Worker> = OnceLock::new();
    let (worker, actions) = if props.layout_drag {
        (&LAYOUT_WORKER, &LAYOUT_ACTIONS)
    } else {
        (&WORKER, &INPUT_ACTIONS)
    };
    let ui = Ui::new(
        worker.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *actions.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        }),
        initial,
    );
    ui.navigate(Route::Cross);

    let tick = std::cell::Cell::new(0u32);
    element::set_interval(Duration::from_secs(2), move || {
        tick.set(tick.get() + 1);
        let mut next = input.clone();
        match tick.get() {
            1 => {
                next.controlling = Some(right);
                next.drag = DesktopDragStatus::Hovering;
            }
            2 | 3 => {
                // The stream viewer suspends only the left-hand peer.
                next.standby.remove(&left);
                next.suspended_for_stream.insert(left);
                if tick.get() == 2 {
                    next.controlled_by = Some(right);
                    next.last_reason = Some(DesktopInputEndReason::AckTimeout);
                    next.drop_error =
                        Some(r"failed C:\private\desktop.txt token=SECRET_DROP".into());
                    next.drag = DesktopDragStatus::Transferring(1);
                }
            }
            _ => {}
        }
        next.display_sizes
            .insert(right, vec![Rect::new(0, 0, 1920, 1080)]);
        next.permitted_members.insert(right);
        ui.state.update(|snapshot| {
            snapshot.desktop_input = desktop_input::ViewState::with_status(next);
            snapshot.devices[2].display_name = Some("右方设备（已更新）".into());
        });
    });
    ui.screen_region()
}

#[test]
fn desktop_input_refresh_keeps_selection_offset_and_force_reclaim_live_across_tabs() {
    let clock = Clock::manual(SystemTime::UNIX_EPOCH);
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(760.0)));
    core.mount_root(&element::Root::new::<DesktopInputDuringRefresh>(|| {
        DesktopInputFixture { layout_drag: false }
    }));
    let initial = core.commit().expect("DesktopInput mounted");
    let [peer, right, force, edit, clipboard, copy, desktop_input] = [
        "右方设备",
        "右侧",
        "一键强制释放／归还键鼠",
        "编辑屏幕摆放",
        "剪贴板",
        "复制诊断摘要",
        "键鼠共享",
    ]
    .map(|label| find_press_node(&initial.items, label));
    let offset = initial
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Input { id, .. } => Some(*id),
            _ => None,
        })
        .expect("offset input");
    assert!(core.component_event(peer, EventKind::Press, &EventPayload::None));
    assert!(core.component_event(
        offset,
        EventKind::ChangeText,
        &EventPayload::Text {
            text: "37".into(),
            count: 1,
        }
    ));
    core.commit();
    core.run_component_tasks();
    for expected in [
        "正在控制对端 · 右方设备（已更新）",
        "正被对端控制 · 右方设备（已更新）",
    ] {
        clock.advance_to(clock.now() + Duration::from_secs(2));
        core.run_component_tasks();
        let refresh = core.commit().expect("status refresh");
        assert!(
            refresh.items.iter().any(|item| {
                matches!(item, MountItem::Text { text, .. } if text.text == expected)
            })
        );
        if expected.starts_with("正被") {
            assert!(refresh.items.iter().any(|item| matches!(
                item, MountItem::Text { text, .. } if text.text == "左方设备 · 已因桌面串流暂停"
            )));
            assert!(refresh.items.iter().any(|item| matches!(
                item, MountItem::Text { text, .. } if text.text.contains("1 台对端 · 已因桌面串流暂停")
            )));
        }
        assert!(!refresh.items.iter().any(|item| {
            matches!(item, MountItem::Delete { id } | MountItem::Remove { id }
                if [peer, right, force, edit, offset, copy].contains(id))
        }));
    }
    assert!(core.component_event(right, EventKind::Press, &EventPayload::None));
    assert!(core.component_event(force, EventKind::Press, &EventPayload::None));
    {
        let mut receiver = INPUT_ACTIONS.lock().unwrap();
        let receiver = receiver.as_mut().unwrap();
        assert!(
            matches!(
                receiver.try_recv().unwrap(),
                Action::DesktopInput(desktop_input::Action::Refresh(_))
            ),
            "opening the cross-screen workbench refreshes the initial peer"
        );
        let Action::DesktopInput(desktop_input::Action::Refresh(selected)) =
            receiver.try_recv().unwrap()
        else {
            panic!("selecting a peer should refresh its display");
        };
        assert!(matches!(receiver.try_recv().unwrap(),
            Action::DesktopInput(desktop_input::Action::Arrange { peer, edge: input_values::Edge::Right, offset: 37 }) if peer == selected));
        assert!(matches!(
            receiver.try_recv().unwrap(),
            Action::DesktopInput(desktop_input::Action::ForceRelease)
        ));
    }

    assert!(core.component_event(clipboard, EventKind::Press, &EventPayload::None));
    core.commit();
    assert!(core.component_event(copy, EventKind::Press, &EventPayload::None));
    let copied = core
        .commit()
        .expect("DesktopInput copied from Clipboard tab");
    let summary = copied
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Command { command, .. } => {
                let text = format!("{command:?}");
                text.contains("MioCube 诊断摘要").then_some(text)
            }
            _ => None,
        })
        .expect("copied diagnostic summary");
    for expected in [
        "正被对端控制",
        "1 台对端 · 已因桌面串流暂停",
        "正在投放 1 组文件",
        "输入确认超时",
        "文件投放失败",
    ] {
        assert!(summary.contains(expected), "{summary}");
    }
    for forbidden in [
        "desktop.txt",
        "SECRET_DROP",
        "private",
        "左方设备",
        "3d4017c3e843",
    ] {
        assert!(!summary.contains(forbidden), "{summary}");
    }

    assert!(core.component_event(desktop_input, EventKind::Press, &EventPayload::None));
    let active = core
        .commit()
        .expect("DesktopInput reopened while streaming");
    let suspension = active
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Text { id, text, .. } if text.text == "左方设备 · 已因桌面串流暂停" => {
                Some(*id)
            }
            _ => None,
        })
        .expect("only the left-hand peer is suspended");
    for ready in [1, 2] {
        clock.advance_to(clock.now() + Duration::from_secs(2));
        core.run_component_tasks();
        let refresh = core.commit().expect("DesktopInput standby refreshed");
        let label = format!("待命 · {ready} 台对端就绪");
        assert!(refresh.items.iter().any(|item| matches!(
            item, MountItem::Text { text, .. } if text.text == label
        )));
        let suspension_removed = refresh.items.iter().any(|item| {
            matches!(
                item, MountItem::Remove { id } | MountItem::Delete { id } if *id == suspension
            )
        });
        assert_eq!(suspension_removed, ready == 2);
    }
}

#[test]
fn desktop_input_layout_drag_releases_and_saves_the_moved_tile() {
    use nsh_core::{PointerType, ROOT_ID, TouchEvent, TouchPhase, TouchPoint};

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(950.0)));
    core.mount_root(&element::Root::new::<DesktopInputDuringRefresh>(|| {
        DesktopInputFixture { layout_drag: true }
    }));
    let initial = core.commit().expect("DesktopInput mounted");
    assert!(initial.items.iter().any(|item| matches!(
        item, MountItem::Text { text, .. } if text.text == "布局 v1 · 2 台待同步"
    )));
    let edit = find_press_node(&initial.items, "编辑屏幕摆放");
    assert!(core.component_event(edit, EventKind::Press, &EventPayload::None));
    let editor = core.commit().expect("layout editor mounted");
    let remote = editor
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Text { id, text, .. } if text.text == "右方设备" => Some(*id),
            _ => None,
        })
        .expect("right-hand tile label");
    let tile = editor
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Insert { parent, child, .. } if *child == remote => Some(*parent),
            _ => None,
        })
        .expect("right-hand tile");
    assert!(editor.items.iter().any(|item| matches!(
        item, MountItem::Events { id, events } if *id == tile && events.contains(EventKind::Touch)
    )));

    for (phase, dx, dy, timestamp) in [
        (TouchPhase::Start, 0.0, 0.0, 0.0),
        (TouchPhase::Move, 4.0, 0.0, 0.016),
        (TouchPhase::Move, 40.0, 12.0, 0.032),
        (TouchPhase::End, 60.0, 24.0, 0.048),
    ] {
        let payload = EventPayload::Touch(Box::new(TouchEvent {
            phase,
            timestamp,
            modifiers: Default::default(),
            activated: None,
            points: vec![TouchPoint {
                id: 1,
                target: tile,
                path: if phase == TouchPhase::Start {
                    vec![tile]
                } else {
                    Vec::new()
                },
                page: point(px(500.0 + dx), px(350.0 + dy)),
                location: point(px(20.0 + dx), px(20.0 + dy)),
                changed: true,
                pointer_type: PointerType::Mouse,
                pressure: TouchPoint::default_pressure(phase, true),
                tilt_x: 0.0,
                tilt_y: 0.0,
            }],
        }));
        core.component_event(ROOT_ID, EventKind::Touch, &payload);
    }
    core.run_component_tasks();
    let released = core.commit().expect("release updated the layout");
    let save = find_all_press_nodes(&released.items, "保存布局")
        .into_iter()
        .next()
        .unwrap_or_else(|| find_press_node(&editor.items, "保存布局"));
    assert!(core.component_event(save, EventKind::Press, &EventPayload::None));
    let mut actions = LAYOUT_ACTIONS.lock().unwrap();
    assert!(matches!(
        actions.as_mut().unwrap().try_recv().unwrap(),
        Action::DesktopInput(desktop_input::Action::Refresh(_))
    ));
    let Action::DesktopInput(desktop_input::Action::Save {
        placements,
        version,
        ..
    }) = actions
        .as_mut()
        .unwrap()
        .try_recv()
        .expect("save after dragging")
    else {
        panic!("layout was not submitted");
    };
    let [here, left, right] = placements
        .iter()
        .fold([None; 3], |mut devices, p| {
            let index = match p.node.to_string().as_str() {
                "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a" => 0,
                "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c" => 1,
                _ => 2,
            };
            devices[index] = Some(p);
            devices
        })
        .map(Option::unwrap);
    assert_eq!(version, Some((1, here.node)));
    assert_eq!(here.monitors.len(), 2);
    assert_eq!((here.offset.x, here.offset.y), (0, 0));
    assert_eq!((left.offset.x, left.offset.y), (-1600, 0));
    assert!(right.offset.x > 6400 && right.offset.y > 0, "{right:?}");
}

#[test]
fn sanitize_diagnostic_text_redacts_spaced_windows_and_unc_paths() {
    let raw = concat!(
        "open failed at C:\\Users\\Alice Smith\\Documents\\secret report.txt: access denied\n",
        "binary \"C:\\Program Files\\MioCube\\MioCube Onboarding.exe\" exited\n",
        "share \\\\fileserver\\My Shared Folder\\plan v2.docx failed\n",
        "bracketed C:\\work\\Project[Private]\\report.txt and (C:\\work\\dir (2026)\\final[v2].txt), ok\n",
        "  12: miocube::main at C:\\Users\\Bob Jones\\src\\main.rs:42:10\n",
    );
    let sanitized = crate::diagnostics::sanitize_diagnostic_text(raw);
    for forbidden in [
        "Alice",
        "Smith",
        "secret",
        "report.txt",
        "Program Files",
        "MioCube Onboarding.exe",
        "fileserver",
        "Shared Folder",
        "plan v2.docx",
        "Project",
        "Private",
        "final[v2]",
        "2026",
        "Bob",
        "Jones",
    ] {
        assert!(
            !sanitized.contains(forbidden),
            "sanitized output leaked {forbidden:?}: {sanitized}"
        );
    }
    assert!(sanitized.contains("[本地路径]"), "{sanitized}");
    assert!(sanitized.contains("([本地路径]), ok"), "{sanitized}");
    assert!(sanitized.contains("access denied"), "{sanitized}");
}

#[cfg(feature = "host-runtime")]
#[test]
fn links_snapshot_ignores_stale_member_links_seq_while_preserving_ping_round() {
    let network = links::tests::test_network(7);
    let peer = links::tests::test_peer(8);
    let make_links = |path_id: &str, kind: MemberPathKind| MemberLinks {
        network,
        peers: vec![MemberLink {
            peer,
            display_name: Some("peer-a".into()),
            session: Some(MemberLinkSession {
                id: Some("sess-1".into()),
                paths: vec![MemberLinkPath {
                    id: path_id.into(),
                    kind,
                    selected: true,
                    address_scope: None,
                    relay_via: None,
                    quality: MemberPathQuality {
                        rtt_us: Some(5_000),
                        lost_packets: Some(0),
                    },
                }],
            }),
        }],
        member_data_relay_enabled: true,
        member_data_relay_available: true,
    };

    let mut snap = links::Snapshot::default();
    let direct = make_links("p-direct", MemberPathKind::Direct);
    let stale_relay = make_links("p-relay-stale", MemberPathKind::Relay);
    let newer_direct = make_links("p-direct-2", MemberPathKind::Direct);

    snap.refresh(10, Some(direct.clone()), None);
    assert_eq!(
        snap.current_links().unwrap().peers[0]
            .session
            .as_ref()
            .unwrap()
            .paths[0]
            .id,
        "p-direct"
    );

    // Stale refresh (seq 8 < 10) must not overwrite newer snapshot.
    snap.refresh(8, Some(stale_relay.clone()), None);
    assert_eq!(
        snap.current_links().unwrap().peers[0]
            .session
            .as_ref()
            .unwrap()
            .paths[0]
            .id,
        "p-direct"
    );

    // Ping round carrying stale seq 9 must still record ping result without regressing links.
    snap.set_test_ping_running(peer, 1);
    let ping1 = MemberPing {
        request_id: 1,
        network,
        session_id: Some("sess-1".into()),
        acquisition: None,
        total_time: Duration::from_millis(20),
        response_time: Some(Duration::from_millis(12)),
        failure: None,
    };
    assert!(snap.apply_ping_round(network, peer, 1, ping1, 9, Some(stale_relay)));
    assert_eq!(
        snap.current_links().unwrap().peers[0]
            .session
            .as_ref()
            .unwrap()
            .paths[0]
            .id,
        "p-direct"
    );
    assert_eq!(snap.last_ping_request_id(&peer), Some(1));

    // Newer seq 11 updates both links and ping.
    let ping2 = MemberPing {
        request_id: 2,
        network,
        session_id: Some("sess-1".into()),
        acquisition: None,
        total_time: Duration::from_millis(15),
        response_time: Some(Duration::from_millis(8)),
        failure: None,
    };
    assert!(snap.apply_ping_round(network, peer, 1, ping2, 11, Some(newer_direct)));
    assert_eq!(
        snap.current_links().unwrap().peers[0]
            .session
            .as_ref()
            .unwrap()
            .paths[0]
            .id,
        "p-direct-2"
    );
    assert_eq!(snap.last_ping_request_id(&peer), Some(2));
}

#[test]
fn desktop_input_reconcile_saved_draft_clears_unchanged_and_rebases_edited_draft() {
    use input_values::{Placement, Point, Rect};

    let local = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        .parse()
        .unwrap();
    let v1 = (1u64, local);
    let v2 = (2u64, local);
    let v3 = (3u64, local);

    let placement = |x: i32| Placement {
        node: local,
        monitors: vec![Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }],
        offset: Point { x, y: 0 },
    };
    let submitted = desktop_input::LayoutDraft {
        edit_session_id: 1,
        version: Some(v1),
        placements: vec![placement(0)],
    };

    // Unchanged draft in the same edit session is cleared after save commits.
    let mut current = Some(submitted.clone());
    desktop_input::reconcile_saved_draft(&mut current, &submitted, v2);
    assert!(current.is_none());

    // Locally edited draft in the same edit session is kept and rebased to new_ver.
    let mut edited = Some(desktop_input::LayoutDraft {
        edit_session_id: 1,
        version: Some(v1),
        placements: vec![placement(640)],
    });
    desktop_input::reconcile_saved_draft(&mut edited, &submitted, v2);
    let rebased = edited.expect("edited draft preserved");
    assert_eq!(rebased.version, Some(v2));
    assert_eq!(rebased.placements[0].offset.x, 640);

    // Draft already based on another version keeps its own version.
    let mut other = Some(desktop_input::LayoutDraft {
        edit_session_id: 1,
        version: Some(v3),
        placements: vec![placement(1280)],
    });
    desktop_input::reconcile_saved_draft(&mut other, &submitted, v2);
    assert_eq!(other.unwrap().version, Some(v3));

    // A freshly reopened draft (new edit_session_id) while an older save is in
    // flight must neither be cleared nor silently rebased onto new_ver, even if
    // its version and placements match the older submitted draft.
    let mut reopened_same = Some(desktop_input::LayoutDraft {
        edit_session_id: 2,
        version: Some(v1),
        placements: vec![placement(0)],
    });
    desktop_input::reconcile_saved_draft(&mut reopened_same, &submitted, v2);
    let kept_same = reopened_same.expect("reopened draft must not be cleared");
    assert_eq!(kept_same.edit_session_id, 2);
    assert_eq!(kept_same.version, Some(v1));

    let mut reopened_edited = Some(desktop_input::LayoutDraft {
        edit_session_id: 2,
        version: Some(v1),
        placements: vec![placement(320)],
    });
    desktop_input::reconcile_saved_draft(&mut reopened_edited, &submitted, v2);
    let kept_edited = reopened_edited.expect("reopened edited draft preserved");
    assert_eq!(kept_edited.edit_session_id, 2);
    assert_eq!(kept_edited.version, Some(v1));
    assert_eq!(kept_edited.placements[0].offset.x, 320);
}

#[cfg(feature = "host-runtime")]
#[test]
fn external_share_timeout_preserves_existing_user_draft() {
    let dir = std::env::temp_dir().join(format!("miocube-ext-share-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let user_file = dir.join("user_draft.txt");
    let external_file = dir.join("explorer_share.txt");
    std::fs::write(&user_file, b"user").unwrap();
    std::fs::write(&external_file, b"explorer").unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut controller = node::backend::FileController::default();
    let user_selection = rt
        .block_on(node::backend::FileController::open_external_selection(
            vec![user_file],
        ))
        .unwrap();
    controller.set_selection(user_selection);
    assert_eq!(
        controller.selection_names(),
        Some(&["user_draft.txt".to_string()][..])
    );

    // Simulate caller timing out (dropping receiver) before commit_external_selection runs.
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    drop(done_rx);
    let external_selection = rt.block_on(node::backend::FileController::open_external_selection(
        vec![external_file.clone()],
    ));
    assert!(
        controller
            .commit_external_selection(external_selection, done_tx)
            .is_err()
    );
    assert_eq!(
        controller.selection_names(),
        Some(&["user_draft.txt".to_string()][..]),
        "timed-out external share must not overwrite existing user draft"
    );

    // When receiver is still waiting, commit succeeds and updates selection.
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let external_selection = rt.block_on(node::backend::FileController::open_external_selection(
        vec![external_file],
    ));
    controller
        .commit_external_selection(external_selection, done_tx)
        .unwrap();
    assert_eq!(done_rx.try_recv().unwrap(), Ok(()));
    assert_eq!(
        controller.selection_names(),
        Some(&["explorer_share.txt".to_string()][..])
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn launch_profile_keys_isolate_same_basename_distinct_dirs_and_keep_default_unchanged() {
    let default_cfg = crate::launch::LaunchConfig::parse(std::iter::empty::<&str>()).unwrap();
    assert_eq!(default_cfg.profile_name(), None);
    assert_eq!(
        crate::windows_share_ipc::pipe_name("S-1-5-21-100", default_cfg.profile_name()),
        r"\\.\pipe\MioCube.Share.S-1-5-21-100"
    );

    let root =
        std::env::temp_dir().join(format!("miocube-profile-key-test-{}", std::process::id()));
    let dir_a = root.join("alpha").join("work-1");
    let dir_b = root.join("beta").join("work-1");
    let key_a = crate::launch::profile_key_for_path(&dir_a, "work-1", false);
    let key_b = crate::launch::profile_key_for_path(&dir_b, "work-1", false);
    assert_ne!(
        key_a, key_b,
        "same basename in different dirs must not collide"
    );
    assert!(key_a.starts_with("work-1-"), "{key_a}");
    assert!(key_b.starts_with("work-1-"), "{key_b}");
    assert!(
        key_a
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    );
    assert!(
        key_b
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    );
    assert_ne!(
        crate::windows_share_ipc::pipe_name("S-1-5-21-100", Some(&key_a)),
        crate::windows_share_ipc::pipe_name("S-1-5-21-100", Some(&key_b)),
    );

    // Windows case-folding produces identical keys for paths differing only in case.
    let win_upper = crate::launch::profile_key_for_path(
        std::path::Path::new(r"C:\Users\Alice\Work-1"),
        "Work-1",
        true,
    );
    let win_lower = crate::launch::profile_key_for_path(
        std::path::Path::new(r"c:\users\alice\work-1"),
        "Work-1",
        true,
    );
    assert_eq!(win_upper, win_lower);
}

#[cfg(feature = "host-runtime")]
#[test]
fn onboarding_stages_distinguish_contacting_awaiting_approval_and_show_full_node_ids() {
    use miopunch_native_probe::{
        admission_progress::ApplicationProgress, manual_admission::AdmissionStage,
    };

    assert_eq!(
        node::stage_from_status(
            true,
            false,
            false,
            AdmissionStage::AwaitingApproval,
            Some(ApplicationProgress::Created),
        ),
        Stage::Contacting
    );
    assert_eq!(
        node::stage_from_status(
            true,
            false,
            false,
            AdmissionStage::AwaitingApproval,
            Some(ApplicationProgress::Delivered),
        ),
        Stage::AwaitingApproval
    );
    assert_eq!(
        node::stage_from_status(true, false, false, AdmissionStage::PendingMaterials, None,),
        Stage::Saving
    );
    assert_eq!(
        node::stage_from_status(true, false, false, AdmissionStage::Approved, None,),
        Stage::Saving
    );
    assert_eq!(
        node::stage_from_status(true, false, false, AdmissionStage::Complete, None,),
        Stage::Ready
    );

    const FULL_LOCAL: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    const FULL_MEMBER: &str = "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025";
    const FULL_PENDING: &str = "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c";

    fn build_stage_view(initial: Stage) -> impl IntoElement {
        static WORKER: OnceLock<Worker> = OnceLock::new();
        let snapshot = Snapshot {
            stage: initial,
            devices: vec![
                node::Device {
                    id: FULL_LOCAL.into(),
                    display_name: Some("Main PC".into()),
                    own: true,
                    administrator: true,
                },
                node::Device {
                    id: FULL_MEMBER.into(),
                    display_name: Some("Other PC".into()),
                    own: false,
                    administrator: false,
                },
            ],
            requests: vec![node::PendingRequest {
                applicant: FULL_PENDING.into(),
                id: "req-1".into(),
                display_name: Some("Guest Laptop".into()),
            }],
            administrator: true,
            holds_genesis: true,
            ..Default::default()
        };
        let ui = Ui::new(
            WORKER.get_or_init(|| Worker {
                sender: tokio::sync::mpsc::unbounded_channel().0,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }),
            snapshot,
        );
        view().child(ui.screen_region())
    }

    #[component]
    fn ContactingScreen() -> impl IntoElement {
        build_stage_view(Stage::Contacting)
    }

    #[component]
    fn AwaitingApprovalScreen() -> impl IntoElement {
        build_stage_view(Stage::AwaitingApproval)
    }

    #[component]
    fn ReadyFullIdsScreen() -> impl IntoElement {
        build_stage_view(Stage::Ready)
    }

    let collect_texts = |items: &[MountItem]| -> Vec<String> {
        items
            .iter()
            .filter_map(|item| match item {
                MountItem::Text { text, .. } => Some(text.text.clone()),
                _ => None,
            })
            .collect()
    };

    let mut contacting = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(480.0)));
    contacting.mount_root(&element::Root::of::<ContactingScreen>());
    let mounted = contacting.commit().expect("contacting mounted");
    let texts = collect_texts(&mounted.items);
    assert!(texts.iter().any(|t| t == "正在联系邀请设备"), "{texts:?}");

    let mut awaiting = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(480.0)));
    awaiting.mount_root(&element::Root::of::<AwaitingApprovalScreen>());
    let mounted = awaiting.commit().expect("awaiting mounted");
    let texts = collect_texts(&mounted.items);
    assert!(texts.iter().any(|t| t == "等待管理员批准"), "{texts:?}");

    let mut ready = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(480.0)));
    ready.set_content_culling(false);
    ready.mount_root(&element::Root::of::<ReadyFullIdsScreen>());
    let mounted = ready.commit().expect("ready mounted");
    let texts = collect_texts(&mounted.items);
    assert!(
        texts.iter().any(|t| {
            t.strip_prefix("节点 ID：")
                .is_some_and(|id| id.replace(' ', "") == FULL_PENDING)
        }),
        "pending request row must show full node ID: {texts:?}"
    );
    assert!(texts.iter().any(|t| t == "批准加入"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "拒绝"), "{texts:?}");

    let network = find_press_node(&mounted.items, "网络");
    assert!(ready.component_event(network, EventKind::Press, &EventPayload::None));
    let members = ready.commit().expect("network members and approvals mounted");
    let disclosures = find_all_press_nodes(&members.items, "展开完整节点 ID");
    assert_eq!(disclosures.len(), 3, "local, remote, and pending devices");
    let mut expanded_ids = Vec::new();
    for disclosure in disclosures {
        assert!(ready.component_event(disclosure, EventKind::Press, &EventPayload::None));
        let expanded = ready.commit().expect("full node ID revealed");
        expanded_ids.extend(collect_texts(&expanded.items));
    }
    for id in [FULL_LOCAL, FULL_MEMBER, FULL_PENDING] {
        assert!(
            expanded_ids.iter().any(|text| text.replace(' ', "") == id),
            "full ID {id} not displayed"
        );
    }
}

#[cfg(feature = "host-runtime")]
#[test]
fn desktop_stream_host_auto_mute_toggle_defaults_on_and_persists_across_reload() {
    use miocube_types::desktop_stream::{ViewerPrefs, ViewerPrefsPatch};
    use miopunch_native_probe::desktop_stream::ViewerPrefsStore;

    let dir =
        std::env::temp_dir().join(format!("miocube-host-mute-ui-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = ViewerPrefsStore::open(dir.clone());
    assert!(store.current().host_mute_enabled);

    static ACTIONS: Mutex<Option<UnboundedReceiver<Action>>> = Mutex::new(None);
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static INITIAL_PREFS: Mutex<Option<ViewerPrefs>> = Mutex::new(None);

    #[component]
    fn HostMutePanel() -> impl IntoElement {
        let mut snapshot = Snapshot {
            stage: Stage::Ready,
            ..Default::default()
        };
        if let Some(prefs) = *INITIAL_PREFS.lock().unwrap() {
            snapshot.desktop_stream.set_test_prefs(prefs);
        }
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let ui = Ui::new(worker, with_local_member(snapshot));
        ui.navigate(Route::Stream);
        ui.screen_region()
    }

    *INITIAL_PREFS.lock().unwrap() = Some(store.current());
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
    core.mount_root(&element::Root::of::<HostMutePanel>());
    let mounted = core.commit().expect("host mute panel mounted");
    let toggle = find_press_node(&mounted.items, "被观看时自动静音本机扬声器 · 已开启");
    assert!(core.component_event(toggle, EventKind::Press, &EventPayload::None));
    let toggled = core.commit().expect("host mute toggled");
    assert!(toggled.items.iter().any(|item| {
        matches!(
            item,
            MountItem::Text { text, .. } if text.text == "被观看时自动静音本机扬声器 · 已关闭"
        )
    }));

    let action = ACTIONS
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .try_recv()
        .expect("host mute action emitted");
    let patch = match action {
        Action::DesktopStream(desktop_stream::Action::UpdatePrefs(patch)) => patch,
        other => panic!("unexpected action: {:?}", std::mem::discriminant(&other)),
    };
    assert_eq!(patch, ViewerPrefsPatch::HostMuteEnabled(false));
    store.apply_patch(patch).expect("persist host mute toggle");
    drop(store);

    // Reopen prefs store from disk and mount a fresh panel to verify persistence across reload.
    let reloaded = ViewerPrefsStore::open(dir.clone());
    assert!(!reloaded.current().host_mute_enabled);
    *INITIAL_PREFS.lock().unwrap() = Some(reloaded.current());
    let mut core2 = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
    core2.mount_root(&element::Root::of::<HostMutePanel>());
    let remounted = core2.commit().expect("reloaded host mute panel mounted");
    assert!(remounted.items.iter().any(|item| {
        matches!(
            item,
            MountItem::Text { text, .. } if text.text == "被观看时自动静音本机扬声器 · 已关闭"
        )
    }));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "host-runtime")]
#[test]
fn desktop_stream_viewer_sound_and_volume_steps_default_and_persist_across_reload() {
    use miocube_types::desktop_stream::{ViewerPrefs, ViewerPrefsPatch};
    use miopunch_native_probe::desktop_stream::ViewerPrefsStore;

    let dir = std::env::temp_dir().join(format!(
        "miocube-viewer-audio-ui-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let store = ViewerPrefsStore::open(dir.clone());
    assert!(store.current().audio_enabled);
    assert_eq!(store.current().audio_volume_percent, 100);

    static ACTIONS: Mutex<Option<UnboundedReceiver<Action>>> = Mutex::new(None);
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static INITIAL_PREFS: Mutex<Option<ViewerPrefs>> = Mutex::new(None);

    #[component]
    fn ViewerAudioPanel() -> impl IntoElement {
        let mut snapshot = Snapshot {
            stage: Stage::Ready,
            ..Default::default()
        };
        if let Some(prefs) = *INITIAL_PREFS.lock().unwrap() {
            snapshot.desktop_stream.set_test_prefs(prefs);
        }
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let ui = Ui::new(worker, with_local_member(snapshot));
        ui.navigate(Route::Stream);
        ui.screen_region()
    }

    *INITIAL_PREFS.lock().unwrap() = Some(store.current());
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
    core.mount_root(&element::Root::of::<ViewerAudioPanel>());
    let mounted = core.commit().expect("viewer audio panel mounted");
    let sound_btn = find_press_node(&mounted.items, "声音：开");
    let vol_25 = find_press_node(&mounted.items, "25%");
    let vol_50 = find_press_node(&mounted.items, "50%");
    let vol_75 = find_press_node(&mounted.items, "75%");
    let _vol_100 = find_press_node(&mounted.items, "100% · 已选");
    assert_ne!(vol_25, vol_50);
    assert_ne!(vol_50, vol_75);

    assert!(core.component_event(vol_50, EventKind::Press, &EventPayload::None));
    assert!(core.component_event(sound_btn, EventKind::Press, &EventPayload::None));
    let updated = core.commit().expect("viewer audio updated");
    assert!(updated.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "50% · 已选")
    }));
    assert!(updated.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "声音：关")
    }));

    let mut rx = ACTIONS.lock().unwrap();
    let rx = rx.as_mut().unwrap();
    for expected in [
        ViewerPrefsPatch::AudioVolumePercent(50),
        ViewerPrefsPatch::AudioEnabled(false),
    ] {
        let patch = match rx.try_recv().expect("viewer audio patch") {
            Action::DesktopStream(desktop_stream::Action::UpdatePrefs(patch)) => patch,
            other => panic!("unexpected action: {:?}", std::mem::discriminant(&other)),
        };
        assert_eq!(patch, expected);
        store
            .apply_patch(patch)
            .expect("persist viewer audio patch");
    }
    drop(store);

    let reloaded = ViewerPrefsStore::open(dir.clone());
    assert!(!reloaded.current().audio_enabled);
    assert_eq!(reloaded.current().audio_volume_percent, 50);
    *INITIAL_PREFS.lock().unwrap() = Some(reloaded.current());
    let mut core2 = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
    core2.mount_root(&element::Root::of::<ViewerAudioPanel>());
    let remounted = core2.commit().expect("reloaded viewer audio panel mounted");
    assert!(remounted.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "声音：关")
    }));
    assert!(remounted.items.iter().any(|item| {
        matches!(item, MountItem::Text { text, .. } if text.text == "50% · 已选")
    }));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn desktop_stream_audio_degradation_and_host_mute_format_in_panel_and_diagnostics() {
    use miocube_types::desktop_stream::{AudioHostState, Codec, ViewerPhase, ViewerStatus};

    static TEST_SNAPSHOT: Mutex<Option<Snapshot>> = Mutex::new(None);
    static WORKER: OnceLock<Worker> = OnceLock::new();

    #[component]
    fn AudioStatusPanel() -> impl IntoElement {
        let snapshot = TEST_SNAPSHOT.lock().unwrap().clone().unwrap_or_default();
        let worker = WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        });
        let ui = Ui::new(worker, with_local_member(snapshot));
        ui.navigate(Route::Stream);
        ui.screen_region()
    }

    let collect_texts = |snapshot: Snapshot| -> Vec<String> {
        *TEST_SNAPSHOT.lock().unwrap() = Some(snapshot);
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
        core.mount_root(&element::Root::of::<AudioStatusPanel>());
        let mounted = core.commit().expect("audio status panel mounted");
        mounted
            .items
            .iter()
            .filter_map(|item| match item {
                MountItem::Text { text, .. } => Some(text.text.clone()),
                _ => None,
            })
            .collect()
    };

    // Case 1: ProcessLoopback with host speaker muted + active viewer audio metrics.
    let mut live_snap = Snapshot {
        stage: Stage::Ready,
        last_error: diagnostics::record_error(r"audio C:\secret\mute.json token=TOP_SECRET"),
        ..Default::default()
    };
    live_snap
        .desktop_stream
        .set_test_host_audio(Some(AudioHostState::ProcessLoopback), true);
    live_snap.desktop_stream.set_test_playback(ViewerStatus {
        phase: ViewerPhase::Live,
        codec: Some(Codec::H264),
        fps: 60,
        kbps: 8_000,
        decode_present_ms: Some(1),
        audio_state: AudioHostState::ProcessLoopback,
        audio_bitrate_kbps: 128,
        audio_buffer_ms: 40,
        audio_non_silent_frames: 150,
        audio_jitter_ms: 22,
        audio_underruns: 2,
        host_muted: true,
        audio_enabled: true,
        audio_volume_percent: 100,
        ..Default::default()
    });
    let live_texts = collect_texts(live_snap.clone());
    assert!(
        live_texts
            .iter()
            .any(|t| t == "音频：系统采音（已静音本机）"),
        "{live_texts:?}"
    );
    assert!(
        live_texts
            .iter()
            .any(|t| t.contains("音频：系统采音（主机已静音）")
                && t.contains("128 kbps")
                && t.contains("缓冲 40 ms")
                && t.contains("抖动 22 ms")
                && t.contains("欠载 2")
                && t.contains("解码帧 150")),
        "{live_texts:?}"
    );
    let diag_live = diagnostics::Summary::from_snapshot(&live_snap).to_clipboard_text();
    assert!(
        diag_live.contains("音频：系统采音（已静音本机）"),
        "{diag_live}"
    );
    assert!(
        diag_live.contains("音频：系统采音（主机已静音）"),
        "{diag_live}"
    );
    assert!(diag_live.contains("[本地路径]"), "{diag_live}");
    assert!(!diag_live.contains("TOP_SECRET"), "{diag_live}");
    assert!(!diag_live.contains("mute.json"), "{diag_live}");

    // Case 2: EndpointLoopback fallback (older OS / no host mute).
    let mut legacy_snap = Snapshot {
        stage: Stage::Ready,
        ..Default::default()
    };
    legacy_snap
        .desktop_stream
        .set_test_host_audio(Some(AudioHostState::EndpointLoopbackNoMute), false);
    legacy_snap.desktop_stream.set_test_playback(ViewerStatus {
        phase: ViewerPhase::Live,
        audio_state: AudioHostState::EndpointLoopbackNoMute,
        host_muted: false,
        audio_enabled: true,
        ..Default::default()
    });
    let legacy_texts = collect_texts(legacy_snap.clone());
    assert!(
        legacy_texts
            .iter()
            .any(|t| t == "音频：兼容回环（不静音本机）"),
        "{legacy_texts:?}"
    );
    let diag_legacy = diagnostics::Summary::from_snapshot(&legacy_snap).to_clipboard_text();
    assert!(
        diag_legacy.contains("音频：兼容回环（不静音本机）"),
        "{diag_legacy}"
    );

    // Case 3: No output device / audio unavailable (video-only degradation).
    let mut unavail_snap = Snapshot {
        stage: Stage::Ready,
        ..Default::default()
    };
    unavail_snap
        .desktop_stream
        .set_test_host_audio(Some(AudioHostState::Unavailable), false);
    unavail_snap.desktop_stream.set_test_playback(ViewerStatus {
        phase: ViewerPhase::Live,
        audio_state: AudioHostState::Unavailable,
        host_muted: false,
        audio_enabled: true,
        ..Default::default()
    });
    let unavail_texts = collect_texts(unavail_snap.clone());
    assert!(
        unavail_texts
            .iter()
            .any(|t| t == "音频：无输出设备（仅画面）"),
        "{unavail_texts:?}"
    );
    let diag_unavail = diagnostics::Summary::from_snapshot(&unavail_snap).to_clipboard_text();
    assert!(
        diag_unavail.contains("音频：无输出设备（仅画面）"),
        "{diag_unavail}"
    );

    // Case 4: Viewer-local audio playback failure stays distinct from remote host
    // audio state & host mute status while keeping video live.
    let mut local_err_snap = Snapshot {
        stage: Stage::Ready,
        ..Default::default()
    };
    local_err_snap
        .desktop_stream
        .set_test_host_audio(Some(AudioHostState::ProcessLoopback), true);
    local_err_snap
        .desktop_stream
        .set_test_playback(ViewerStatus {
            phase: ViewerPhase::Live,
            audio_state: AudioHostState::ProcessLoopback,
            audio_playback_error: Some("本地音频输出不可用".into()),
            host_muted: true,
            audio_enabled: true,
            ..Default::default()
        });
    let local_err_texts = collect_texts(local_err_snap.clone());
    assert!(
        local_err_texts
            .iter()
            .any(|t| t.contains("音频：本地播放异常（仅画面） · 主机已静音")),
        "{local_err_texts:?}"
    );
    let diag_local_err = diagnostics::Summary::from_snapshot(&local_err_snap).to_clipboard_text();
    assert!(
        diag_local_err.contains("音频：本地播放异常（仅画面） · 主机已静音"),
        "{diag_local_err}"
    );
}

#[test]
fn desktop_stream_ctrl_alt_del_button_only_visible_when_viewing_and_dispatches_action() {
    static TEST_SNAPSHOT: Mutex<Option<Snapshot>> = Mutex::new(None);
    static ACTIONS: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<Action>>> = Mutex::new(None);
    static WORKER: OnceLock<Worker> = OnceLock::new();

    #[component]
    fn CtrlAltDelPanel() -> impl IntoElement {
        let snapshot = TEST_SNAPSHOT.lock().unwrap().clone().unwrap_or_default();
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let ui = Ui::new(worker, with_local_member(snapshot));
        ui.navigate(Route::Stream);
        ui.screen_region()
    }

    // Closed state: button must not be shown.
    *TEST_SNAPSHOT.lock().unwrap() = Some(Snapshot {
        stage: Stage::Ready,
        ..Default::default()
    });
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
    core.mount_root(&element::Root::of::<CtrlAltDelPanel>());
    let closed_mounted = core.commit().expect("closed panel mounted");
    assert!(
        find_all_press_nodes(&closed_mounted.items, "发送 Ctrl+Alt+Del").is_empty(),
        "Send Ctrl+Alt+Del button must not be visible while closed"
    );

    // Viewing state: button appears and pressing it emits Action::SendCtrlAltDel.
    let mut open_snap = Snapshot {
        stage: Stage::Ready,
        ..Default::default()
    };
    open_snap
        .desktop_stream
        .set_test_viewing(Some("peer-remote-01".into()));
    *TEST_SNAPSHOT.lock().unwrap() = Some(open_snap);
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
    core.mount_root(&element::Root::of::<CtrlAltDelPanel>());
    let open_mounted = core.commit().expect("open panel mounted");
    let target = find_press_node(&open_mounted.items, "发送 Ctrl+Alt+Del");
    assert!(core.component_event(target, EventKind::Press, &EventPayload::None));

    let mut actions = ACTIONS.lock().unwrap();
    let rx = actions.as_mut().expect("action receiver");
    let dispatched = rx.try_recv().expect("SendCtrlAltDel action emitted");
    assert!(matches!(
        dispatched,
        Action::DesktopStream(desktop_stream::Action::SendCtrlAltDel)
    ));
}

#[test]
fn desktop_stream_ctrl_alt_del_policy_blocked_renders_guidance_without_disconnecting() {
    use miocube_types::desktop_stream::{
        CtrlAltDelFeedback, CtrlAltDelOutcome, IssueTime, ViewerPhase, ViewerStatus,
    };

    static TEST_SNAPSHOT: Mutex<Option<Snapshot>> = Mutex::new(None);
    static WORKER: OnceLock<Worker> = OnceLock::new();

    #[component]
    fn CtrlAltDelFeedbackPanel() -> impl IntoElement {
        let snapshot = TEST_SNAPSHOT.lock().unwrap().clone().unwrap_or_default();
        let worker = WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        });
        let ui = Ui::new(worker, with_local_member(snapshot));
        ui.navigate(Route::Stream);
        ui.screen_region()
    }

    let mut snap = Snapshot {
        stage: Stage::Ready,
        ..Default::default()
    };
    snap.desktop_stream
        .set_test_viewing(Some("peer-remote-01".into()));
    snap.desktop_stream.set_test_playback(ViewerStatus {
        phase: ViewerPhase::Live,
        ctrl_alt_del_feedback: Some(CtrlAltDelFeedback {
            outcome: CtrlAltDelOutcome::PolicyBlocked,
            detail: None,
            at: IssueTime::now(),
        }),
        ..Default::default()
    });
    *TEST_SNAPSHOT.lock().unwrap() = Some(snap);

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(640.0), Points(960.0)));
    core.mount_root(&element::Root::of::<CtrlAltDelFeedbackPanel>());
    let mounted = core.commit().expect("feedback panel mounted");
    let texts: Vec<String> = mounted
        .items
        .iter()
        .filter_map(|item| match item {
            MountItem::Text { text, .. } => Some(text.text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        texts
            .iter()
            .any(|t| t.contains("SoftwareSASGeneration") && t.contains("Ctrl+Alt+Del")),
        "expected policy guidance text, got {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("实时观看")),
        "stream should remain Live, got {texts:?}"
    );
    assert!(
        !find_all_press_nodes(&mounted.items, "关闭观看窗口").is_empty(),
        "close viewer button must remain active"
    );
}

#[test]
fn service_mode_vs_standalone_badge_diagnostics_strip_and_log_path() {
    static TEST_SNAPSHOT: Mutex<Option<Snapshot>> = Mutex::new(None);
    static WORKER: OnceLock<Worker> = OnceLock::new();

    #[component]
    fn HeaderAndDiagnosticsPanel() -> impl IntoElement {
        let snapshot = TEST_SNAPSHOT.lock().unwrap().clone().unwrap_or_default();
        let worker = WORKER.get_or_init(|| Worker {
            sender: tokio::sync::mpsc::unbounded_channel().0,
            state: Arc::new(Mutex::new(Snapshot::default())),
            #[cfg(all(windows, feature = "host-runtime"))]
            active_client: Default::default(),
        });
        let ui = Ui::new(worker, with_local_member(snapshot));
        let state = ui.state.get();
        let mode_badge = state.runtime_mode.badge_label().to_owned();
        view()
            .child(view().child(text("MioCube")).child(text(mode_badge)))
            .child(diagnostics::strip(ui))
            .child(diagnostics::diagnostics_panel(ui))
    }

    // 1. Standalone mode renders 独立模式 badge & summary.
    let mut standalone = Snapshot {
        stage: Stage::Ready,
        runtime_mode: node::RuntimeMode::Standalone,
        code: "miopunch://invite/SECRET_MUST_NOT_LEAK_STANDALONE".into(),
        ..Default::default()
    };
    standalone.links = links::Snapshot::from_test_parts(
        None,
        Some(PathBuf::from(
            "/var/local/miocube/link-2026-12-08-standalone.log",
        )),
    );
    *TEST_SNAPSHOT.lock().unwrap() = Some(standalone.clone());

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(720.0), Points(960.0)));
    core.mount_root(&element::Root::of::<HeaderAndDiagnosticsPanel>());
    let mounted = core.commit().expect("standalone mounted");
    let texts: Vec<String> = mounted
        .items
        .iter()
        .filter_map(|item| match item {
            MountItem::Text { text, .. } => Some(text.text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        texts.iter().any(|t| t == "独立模式"),
        "expected header 独立模式 badge, got {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("[独立模式]")),
        "expected diagnostics strip [独立模式] badge, got {texts:?}"
    );
    assert!(!find_all_press_nodes(&mounted.items, "打开本次日志").is_empty());

    // 2. The companion offers a redacted export instead of opening the machine log.
    // The copied summary still includes the log name without exposing its full path.
    let mut service = Snapshot {
        stage: Stage::Ready,
        runtime_mode: node::RuntimeMode::ServiceAttached {
            service_name: "MioCubeService".into(),
            pipe_connected: true,
            agent_active: true,
            agent_session_id: Some(1),
        },
        code: "miopunch://invite/SECRET_MUST_NOT_LEAK_SERVICE".into(),
        ..Default::default()
    };
    service.links.set_log_status(
        Some(links::LogAccess::Redacted(
            "link-2026-12-08-service.log".into(),
        )),
        None,
    );

    *TEST_SNAPSHOT.lock().unwrap() = Some(service.clone());
    let mut core = Core::new(ApproxTextEngine, Size::new(Points(720.0), Points(960.0)));
    core.mount_root(&element::Root::of::<HeaderAndDiagnosticsPanel>());
    let mounted = core.commit().expect("service mode mounted");
    let texts: Vec<String> = mounted
        .items
        .iter()
        .filter_map(|item| match item {
            MountItem::Text { text, .. } => Some(text.text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        texts.iter().any(|t| t == "服务模式"),
        "expected header 服务模式 badge, got {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("[服务模式]")),
        "expected diagnostics strip [服务模式] badge, got {texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|t| t.contains("服务模式（MioCubeService，已连接，桌面代理在线）")),
        "expected service runtime line in diagnostics strip, got {texts:?}"
    );
    assert!(
        !find_all_press_nodes(&mounted.items, "导出脱敏日志").is_empty(),
        "the companion must offer redacted log export"
    );
    assert!(find_all_press_nodes(&mounted.items, "打开本次日志").is_empty());

    let summary = diagnostics::Summary::from_snapshot(&service);
    assert_eq!(summary.mode_badge, "服务模式");
    assert_eq!(
        summary.log_name.as_deref(),
        Some("link-2026-12-08-service.log")
    );
    let copied = summary.to_clipboard_text();
    assert!(
        copied.contains("服务模式"),
        "copied summary must include mode: {copied}"
    );
    assert!(
        copied.contains("link-2026-12-08-service.log"),
        "copied summary should mention sanitized log filename: {copied}"
    );
    assert!(
        !copied.contains("SECRET_MUST_NOT_LEAK_SERVICE") && !copied.contains("ProgramData"),
        "copied summary must not leak secrets or raw directory paths: {copied}"
    );
}

#[test]
fn tray_menu_labels_distinguish_service_mode_from_standalone() {
    let service_labels = crate::tray_menu_labels(true);
    assert!(service_labels.contains(&"打开 MioCube"));
    assert!(service_labels.contains(&"退出界面（保持后台服务运行）"));
    assert!(service_labels.contains(&"启动后台服务（需要管理员）"));
    assert!(service_labels.contains(&"停止后台服务（需要管理员）"));
    assert!(
        !service_labels.contains(&"退出 MioCube"),
        "service mode must clarify that quitting UI keeps the background service running"
    );

    let standalone_labels = crate::tray_menu_labels(false);
    assert_eq!(standalone_labels, vec!["打开 MioCube", "退出 MioCube"]);
}

#[test]
fn service_attached_ctrl_alt_del_dispatch_and_service_mode_badge() {
    static TEST_SNAPSHOT: Mutex<Option<Snapshot>> = Mutex::new(None);
    static WORKER: OnceLock<Worker> = OnceLock::new();
    static ACTIONS: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<Action>>> = Mutex::new(None);

    #[component]
    fn ServiceStreamPanel() -> impl IntoElement {
        let snapshot = TEST_SNAPSHOT.lock().unwrap().clone().unwrap_or_default();
        let worker = WORKER.get_or_init(|| {
            let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
            *ACTIONS.lock().unwrap() = Some(receiver);
            Worker {
                sender,
                state: Arc::new(Mutex::new(Snapshot::default())),
                #[cfg(all(windows, feature = "host-runtime"))]
                active_client: Default::default(),
            }
        });
        let ui = Ui::new(worker, with_local_member(snapshot));
        ui.navigate(Route::Stream);
        ui.screen_region()
    }

    let mut snap = Snapshot {
        stage: Stage::Ready,
        runtime_mode: node::RuntimeMode::ServiceAttached {
            service_name: "MioCubeService".into(),
            pipe_connected: true,
            agent_active: true,
            agent_session_id: Some(1),
        },
        ..Default::default()
    };
    snap.desktop_stream
        .set_test_viewing(Some("peer-service-01".into()));
    *TEST_SNAPSHOT.lock().unwrap() = Some(snap);

    let mut core = Core::new(ApproxTextEngine, Size::new(Points(720.0), Points(960.0)));
    core.mount_root(&element::Root::of::<ServiceStreamPanel>());
    let mounted = core.commit().expect("service stream panel mounted");
    let texts: Vec<String> = mounted
        .items
        .iter()
        .filter_map(|item| match item {
            MountItem::Text { text, .. } => Some(text.text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        texts.iter().any(|t| t == "服务模式"),
        "expected 服务模式 in desktop stream diagnostics, got {texts:?}"
    );
    let target = find_press_node(&mounted.items, "发送 Ctrl+Alt+Del");
    assert!(core.component_event(target, EventKind::Press, &EventPayload::None));
    let mut actions = ACTIONS.lock().unwrap();
    let rx = actions.as_mut().expect("action receiver");
    assert!(matches!(
        rx.try_recv().expect("SendCtrlAltDel emitted"),
        Action::DesktopStream(desktop_stream::Action::SendCtrlAltDel)
    ));
}

#[cfg(feature = "host-runtime")]
#[test]
fn service_attached_worker_quit_keeps_service_running_and_supports_reattach() {
    use miocube_types::desktop_stream::{CtrlAltDelOutcome, StreamSettings, ViewerPrefsPatch};
    use miopunch_native_probe::desktop_stream::SasDispatcher;
    use miopunch_native_probe::windows_service::AgentBridgeHub;
    use miopunch_native_probe::windows_service::config::ServiceConfig;
    use miopunch_native_probe::windows_service::leases::LeaseRegistry;
    use miopunch_native_probe::windows_service::user_bridge::{
        ProxiedViewerSession, UserBridgeCancellationToken as CancellationToken, UserBridgeHub,
        UserControlBackend, UserViewerOpenFailure, UserViewerSessionOpener,
    };
    use miopunch_native_probe::windows_service::user_protocol::{
        DesktopStreamHostStatusDto, MemberRoleDto, ServiceDeviceDto, ServiceNodeStage,
        ServiceRuntimeSnapshot, ServiceUiSnapshot, UserControlRequest, UserControlResponse,
        UserControlServerMessage,
    };
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};

    use miopunch_native_probe::recovery_card::RecoveryCard;

    const PASSPHRASE: &str = "test recovery card passphrase";
    const REDACTED_LOG: &str = "link ready\n[redacted]\n";

    struct StubBackend {
        host_enabled: AtomicBool,
        host_mute_enabled: AtomicBool,
        card: RecoveryCard,
        return_plaintext: AtomicBool,
        mark_exported: AtomicBool,
        card_path: PathBuf,
    }

    impl UserControlBackend for StubBackend {
        fn handle_request<'a>(
            &'a self,
            request: UserControlRequest,
            runtime: ServiceRuntimeSnapshot,
            _event_tx: tokio::sync::mpsc::Sender<UserControlServerMessage>,
            _conn_cancel: CancellationToken,
        ) -> Pin<Box<dyn Future<Output = UserControlResponse> + Send + 'a>> {
            Box::pin(async move {
                match request {
                    UserControlRequest::GetUiSnapshot => UserControlResponse::UiSnapshot {
                        snapshot: Box::new(ServiceUiSnapshot {
                            runtime,
                            stage: ServiceNodeStage::Ready,
                            node_id: Some("local-service-node".into()),
                            network_anchor: None,
                            display_name: Some("Service PC".into()),
                            has_device_alias: true,
                            administrator: true,
                            holds_genesis: true,
                            pairing_code: None,
                            devices: vec![ServiceDeviceDto {
                                id: "local-service-node".into(),
                                name: Some("Service PC".into()),
                                current: true,
                                role: MemberRoleDto::Administrator,
                                online: true,
                            }],
                            requests: Vec::new(),
                            links: None,
                            files: None,
                            desktop_input: None,
                            desktop_stream: Some(DesktopStreamHostStatusDto {
                                enabled: self.host_enabled.load(Ordering::Acquire),
                                host_ready: true,
                                allowed: Vec::new(),
                                viewer: None,
                                encoder: None,
                                encoder_backend: None,
                                route: None,
                                audio_state: None,
                                host_muted: self.host_mute_enabled.load(Ordering::Acquire),
                                host_mute_enabled: self.host_mute_enabled.load(Ordering::Acquire),
                                last_issue: None,
                            }),
                            clipboard: None,
                            last_error: None,
                        }),
                    },
                    UserControlRequest::SetDesktopStreamHostEnabled { enabled } => {
                        self.host_enabled.store(enabled, Ordering::Release);
                        UserControlResponse::Ok
                    }
                    UserControlRequest::SetDesktopStreamHostMuteEnabled { enabled } => {
                        self.host_mute_enabled.store(enabled, Ordering::Release);
                        UserControlResponse::Ok
                    }
                    UserControlRequest::ExportRecoveryCard { passphrase } => {
                        assert_eq!(passphrase, PASSPHRASE);
                        let card_text = if self.return_plaintext.load(Ordering::Acquire) {
                            self.card.export_paper(
                                miopunch_native_probe::recovery_card::PlaintextPaperConfirmation::Confirmed,
                            ).to_string()
                        } else {
                            self.card.export_encrypted(&passphrase).unwrap()
                        };
                        UserControlResponse::RecoveryCard { card_text }
                    }
                    UserControlRequest::MarkRecoveryExported => {
                        assert!(
                            self.card_path.is_file(),
                            "mark must follow a successful write"
                        );
                        self.mark_exported.store(true, Ordering::Release);
                        UserControlResponse::Ok
                    }
                    UserControlRequest::ExportRedactedServiceLog { max_bytes } => {
                        assert_eq!(max_bytes, Some(256 * 1024));
                        UserControlResponse::RedactedLog {
                            text: REDACTED_LOG.into(),
                        }
                    }
                    _ => UserControlResponse::Ok,
                }
            })
        }

        fn force_release_desktop_input(&self) {}
    }

    struct NoopViewerOpener;
    impl UserViewerSessionOpener for NoopViewerOpener {
        fn open<'a>(
            &'a self,
            _peer: miopunch_native_probe::windows_service::user_bridge::VerifyingKey,
            _settings: StreamSettings,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<ProxiedViewerSession, UserViewerOpenFailure>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async {
                Err(UserViewerOpenFailure {
                    message: "unused in control test".to_owned(),
                    issue: None,
                    retryable: false,
                })
            })
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test tokio runtime");

    struct NoopSas;
    impl SasDispatcher for NoopSas {
        fn send_ctrl_alt_del(&self) -> (CtrlAltDelOutcome, Option<String>) {
            (CtrlAltDelOutcome::Sent, None)
        }
    }

    let service_log = PathBuf::from(r"C:\ProgramData\MioCube\logs\link-2026-12-08-reattach.log");
    let config = ServiceConfig::new(Some("MioCubeServiceTest".into()), None)
        .expect("valid test service config");
    let leases = LeaseRegistry::new();
    let agent_hub = AgentBridgeHub::new(Arc::new(NoopSas));
    let temp_dir =
        std::env::temp_dir().join(format!("miocube-nsh-service-test-{}", std::process::id()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let card_path = temp_dir.join("recovery-card-service.txt");
    let _ = std::fs::remove_file(&card_path);
    let backend = Arc::new(StubBackend {
        host_enabled: AtomicBool::new(false),
        host_mute_enabled: AtomicBool::new(false),
        card: RecoveryCard::new([7; 32], links::tests::test_network(0).genesis),
        return_plaintext: AtomicBool::new(false),
        mark_exported: AtomicBool::new(false),
        card_path: card_path.clone(),
    });
    let hub = UserBridgeHub::new(
        config,
        agent_hub,
        leases.clone(),
        Some(service_log.clone()),
        Arc::new(Mutex::new(None)),
        backend.clone(),
        Arc::new(NoopViewerOpener),
    );
    let service_shutdown = CancellationToken::new();

    // 1. Attach Companion UI #1 to background service over duplex pipe.
    let (control_1, server_task_1) = rt
        .block_on(hub.connect_control_duplex(5101, 1, service_shutdown.clone()))
        .expect("connect companion #1");

    let worker_1 = Worker::start_with_service_control_for_test(
        temp_dir.clone(),
        "MioCubeServiceTest".into(),
        control_1,
    );

    // Wait for initial service snapshot refresh.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let snap = worker_1.state.lock().unwrap().clone();
        if snap.stage == Stage::Ready
            && matches!(
                snap.runtime_mode,
                node::RuntimeMode::ServiceAttached {
                    pipe_connected: true,
                    ..
                }
            )
        {
            assert!(matches!(
                snap.links.log_access(),
                Some(links::LogAccess::Redacted(name)) if name == "link-2026-12-08-reattach.log"
            ));
            assert_eq!(snap.display_name.as_deref(), Some("Service PC"));
            assert!(
                snap.devices
                    .iter()
                    .any(|dev| dev.id == "local-service-node" && dev.own && dev.administrator),
                "MemberRoleDto::Administrator must map to Device::administrator == true"
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for companion #1 service snapshot, stage={:?} mode={:?}",
            snap.stage,
            snap.runtime_mode
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Toggle stream host via Companion UI #1 and confirm state persisted in background service.
    worker_1
        .sender
        .send(Action::DesktopStream(desktop_stream::Action::HostEnabled(
            true,
        )))
        .expect("send HostEnabled");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !backend.host_enabled.load(Ordering::Acquire) {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for HostEnabled RPC on service"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // The worker must reject empty input before requesting ciphertext, and must
    // only mark a successful write. The fake host uses the real encrypted format.
    let export = |path, passphrase: &str| {
        let (receipt, result) = tokio::sync::oneshot::channel();
        worker_1
            .sender
            .send(Action::ExportRecovery {
                path,
                passphrase: passphrase.to_owned().into(),
                receipt: Some(receipt),
            })
            .expect("send ExportRecovery");
        rt.block_on(async { tokio::time::timeout(Duration::from_secs(15), result).await })
            .expect("recovery export timeout")
            .expect("recovery export receipt")
    };
    assert_eq!(
        export(card_path.clone(), ""),
        Err(node::RECOVERY_PASSPHRASE_REQUIRED.into())
    );
    assert!(!card_path.exists());

    backend.return_plaintext.store(true, Ordering::Release);
    assert!(export(card_path.clone(), PASSPHRASE).is_err());
    assert!(!card_path.exists());
    assert!(!backend.mark_exported.load(Ordering::Acquire));
    backend.return_plaintext.store(false, Ordering::Release);

    assert!(export(temp_dir.clone(), PASSPHRASE).is_err());
    assert!(!backend.mark_exported.load(Ordering::Acquire));

    export(card_path.clone(), PASSPHRASE).unwrap();
    assert!(backend.mark_exported.load(Ordering::Acquire));
    let text = std::fs::read_to_string(&card_path).unwrap();
    assert!(RecoveryCard::import(&text, None).is_err());
    let card = RecoveryCard::import_encrypted(&text, PASSPHRASE).unwrap();
    assert_eq!(card.anchor(), backend.card.anchor());

    // Only the service can read the machine log. The companion writes the IPC
    // response to a user path; the advertised machine log need not exist here.
    let log_path = temp_dir.join("redacted.log");
    let (receipt, result) = tokio::sync::oneshot::channel();
    worker_1
        .sender
        .send(Action::ExportDiagnosticLog {
            path: log_path.clone(),
            receipt,
        })
        .expect("send log export");
    rt.block_on(async { tokio::time::timeout(Duration::from_secs(3), result).await })
        .expect("log export timeout")
        .expect("log export receipt")
        .expect("write redacted log");
    assert_eq!(std::fs::read_to_string(log_path).unwrap(), REDACTED_LOG);

    // Toggle host auto-mute via Companion UI #1: must propagate to Session 0 and NOT write
    // `host_mute_enabled` into per-user `%APPDATA%` ViewerPrefsStore.
    worker_1
        .sender
        .send(Action::DesktopStream(desktop_stream::Action::UpdatePrefs(
            ViewerPrefsPatch::HostMuteEnabled(true),
        )))
        .expect("send HostMuteEnabled");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !backend.host_mute_enabled.load(Ordering::Acquire) {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for SetDesktopStreamHostMuteEnabled RPC on service"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let local_prefs_path = temp_dir.join("desktop-stream-viewer-prefs.json");
    assert!(
        !local_prefs_path.exists(),
        "HostMuteEnabled in ServiceAttached mode must not persist into per-user ViewerPrefsStore"
    );

    // 2. Quit Companion UI #1 ("退出界面（保持后台服务运行）"):
    //    must cleanly release UserCompanion lease WITHOUT stopping background service!
    let (quit_tx, quit_rx) = tokio::sync::oneshot::channel();
    worker_1
        .sender
        .send(Action::Quit(quit_tx))
        .expect("send Quit #1");
    let quit_res = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(3), quit_rx).await })
        .expect("quit timeout")
        .expect("quit oneshot");
    assert_eq!(quit_res, Ok(()));
    let _ =
        rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), server_task_1).await });

    assert!(
        !service_shutdown.is_cancelled(),
        "quitting UI must NOT cancel or stop the background service"
    );
    assert_eq!(
        leases.active_user_companion(),
        None,
        "quitting UI must release its UserCompanion lease"
    );
    assert!(
        backend.host_enabled.load(Ordering::Acquire),
        "background service state must persist after UI exits"
    );

    // 3. Re-attach Companion UI #2 and verify immediate refresh sees preserved service state.
    let (control_2, server_task_2) = rt
        .block_on(hub.connect_control_duplex(5102, 1, service_shutdown.clone()))
        .expect("re-attach companion #2");
    let worker_2 = Worker::start_with_service_control_for_test(
        temp_dir.clone(),
        "MioCubeServiceTest".into(),
        control_2,
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let snap = worker_2.state.lock().unwrap().clone();
        if snap.stage == Stage::Ready && snap.desktop_stream.host_enabled() {
            assert!(matches!(
                snap.links.log_access(),
                Some(links::LogAccess::Redacted(name)) if name == "link-2026-12-08-reattach.log"
            ));
            assert_eq!(leases.active_user_companion(), Some((5102, 1)));
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for companion #2 re-attach snapshot, stage={:?} mode={:?}",
            snap.stage,
            snap.runtime_mode
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let (quit2_tx, quit2_rx) = tokio::sync::oneshot::channel();
    worker_2
        .sender
        .send(Action::Quit(quit2_tx))
        .expect("send Quit #2");
    let _ = rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), quit2_rx).await });
    service_shutdown.cancel();
    let _ =
        rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), server_task_2).await });
    let _ = std::fs::remove_dir_all(temp_dir);
}

#[test]
fn qr_invitation_round_trips_into_a_normalized_join_link() {
    let link = "miocube-onboarding://invite/example";
    let (size, pixels) = code_pixels(link).unwrap();
    let gray: Vec<_> = pixels.chunks_exact(4).map(|rgba| rgba[0]).collect();
    let decoded = decode_qr(size as usize, size as usize, &gray).unwrap();
    assert_eq!(decoded, link);
    let normalized = normalize_link(&decoded);
    assert_eq!(normalized, "miopunch://invite/example");
    assert!(valid_link(&normalized));
    assert!(valid_link(&normalize_link("miopunch://pair/example")));
    assert!(!valid_link("https://example.com/"));
}

#[test]
fn android_recovery_staging_paths_are_unique_and_cleanup_removes_stale_plaintext() {
    let dir = std::env::temp_dir().join(format!(
        "miocube-recovery-staging-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create staging test dir");

    let first = recovery_staging::next_staging_path(&dir);
    let second = recovery_staging::next_staging_path(&dir);
    assert_ne!(
        first, second,
        "each recovery export must use a unique staging path"
    );

    let legacy = dir.join("MioCube-恢复卡.txt");
    let unrelated = dir.join("keep.txt");
    std::fs::write(&legacy, "old-card").expect("write legacy card");
    std::fs::write(&first, "card-1").expect("write first staging card");
    std::fs::write(&second, "card-2").expect("write second staging card");
    std::fs::write(&unrelated, "keep").expect("write unrelated file");

    recovery_staging::remove_legacy_card(&dir);
    assert!(!legacy.exists(), "legacy recovery card must be removed");
    assert!(first.exists() && second.exists() && unrelated.exists());

    std::fs::write(&legacy, "old-card-again").expect("recreate legacy card");
    recovery_staging::cleanup_stale_staging_files(&dir);
    assert!(!legacy.exists(), "cleanup must remove legacy card");
    assert!(!first.exists(), "cleanup must remove first staging card");
    assert!(!second.exists(), "cleanup must remove second staging card");
    assert!(unrelated.exists(), "cleanup must preserve unrelated files");

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "host-runtime")]
#[test]
fn service_snapshot_refresh_does_not_reorder_stale_errors_or_clobber_local_errors() {
    use miocube_types::desktop_stream::{CtrlAltDelOutcome, StreamSettings};
    use miopunch_native_probe::desktop_stream::SasDispatcher;
    use miopunch_native_probe::windows_service::AgentBridgeHub;
    use miopunch_native_probe::windows_service::config::ServiceConfig;
    use miopunch_native_probe::windows_service::leases::LeaseRegistry;
    use miopunch_native_probe::windows_service::user_bridge::{
        ProxiedViewerSession, UserBridgeCancellationToken as CancellationToken, UserBridgeHub,
        UserControlBackend, UserViewerOpenFailure, UserViewerSessionOpener,
    };
    use miopunch_native_probe::windows_service::user_protocol::{
        MemberRoleDto, ServiceDeviceDto, ServiceNodeStage, ServiceRuntimeSnapshot,
        ServiceUiSnapshot, UserControlRequest, UserControlResponse, UserControlServerMessage,
    };
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct DiagnosticBackend {
        remote_error: Mutex<Option<String>>,
        fail_ack: AtomicBool,
        poll_count: AtomicUsize,
    }

    impl UserControlBackend for DiagnosticBackend {
        fn handle_request<'a>(
            &'a self,
            request: UserControlRequest,
            runtime: ServiceRuntimeSnapshot,
            _event_tx: tokio::sync::mpsc::Sender<UserControlServerMessage>,
            _conn_cancel: CancellationToken,
        ) -> Pin<Box<dyn Future<Output = UserControlResponse> + Send + 'a>> {
            Box::pin(async move {
                match request {
                    UserControlRequest::GetUiSnapshot => {
                        self.poll_count.fetch_add(1, Ordering::AcqRel);
                        UserControlResponse::UiSnapshot {
                            snapshot: Box::new(ServiceUiSnapshot {
                                runtime,
                                stage: ServiceNodeStage::Ready,
                                node_id: Some("local-service-node".into()),
                                network_anchor: None,
                                display_name: Some("Service PC".into()),
                                has_device_alias: true,
                                administrator: true,
                                holds_genesis: true,
                                pairing_code: None,
                                devices: vec![ServiceDeviceDto {
                                    id: "local-service-node".into(),
                                    name: Some("Service PC".into()),
                                    current: true,
                                    role: MemberRoleDto::Administrator,
                                    online: true,
                                }],
                                requests: Vec::new(),
                                links: None,
                                files: None,
                                desktop_input: None,
                                desktop_stream: None,
                                clipboard: None,
                                last_error: self.remote_error.lock().unwrap().clone(),
                            }),
                        }
                    }
                    UserControlRequest::AcknowledgeRecoverySaved => {
                        if self.fail_ack.load(Ordering::Acquire) {
                            UserControlResponse::Error {
                                message: "本地动作失败".into(),
                            }
                        } else {
                            UserControlResponse::Ok
                        }
                    }
                    _ => UserControlResponse::Ok,
                }
            })
        }

        fn force_release_desktop_input(&self) {}
    }

    struct NoopViewerOpener;
    impl UserViewerSessionOpener for NoopViewerOpener {
        fn open<'a>(
            &'a self,
            _peer: miopunch_native_probe::windows_service::user_bridge::VerifyingKey,
            _settings: StreamSettings,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<ProxiedViewerSession, UserViewerOpenFailure>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async {
                Err(UserViewerOpenFailure {
                    message: "unused".to_owned(),
                    issue: None,
                    retryable: false,
                })
            })
        }
    }

    struct NoopSas;
    impl SasDispatcher for NoopSas {
        fn send_ctrl_alt_del(&self) -> (CtrlAltDelOutcome, Option<String>) {
            (CtrlAltDelOutcome::Sent, None)
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("test tokio runtime");

    let config = ServiceConfig::new(Some("MioCubeDiagTest".into()), None)
        .expect("valid test service config");
    let leases = LeaseRegistry::new();
    let agent_hub = AgentBridgeHub::new(Arc::new(NoopSas));
    let log_error = Arc::new(Mutex::new(Some("远端日志旧错误".to_owned())));
    let backend = Arc::new(DiagnosticBackend {
        remote_error: Mutex::new(Some("远端服务旧错误".to_owned())),
        fail_ack: AtomicBool::new(true),
        poll_count: AtomicUsize::new(0),
    });
    let hub = UserBridgeHub::new(
        config,
        agent_hub,
        leases,
        None,
        log_error.clone(),
        backend.clone(),
        Arc::new(NoopViewerOpener),
    );
    let shutdown = CancellationToken::new();
    let (control, server_task) = rt
        .block_on(hub.connect_control_duplex(5201, 1, shutdown.clone()))
        .expect("connect diagnostic companion");

    let temp_dir =
        std::env::temp_dir().join(format!("miocube-nsh-diag-test-{}", std::process::id()));
    let worker = Worker::start_with_service_control_for_test(
        temp_dir.clone(),
        "MioCubeDiagTest".into(),
        control,
    );

    // 1. Wait for initial remote error + log error to appear.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let (initial_remote_seq, initial_log_seq) = loop {
        let snap = worker.state.lock().unwrap().clone();
        if let (Some(remote), Some(log_err)) = (
            snap.service_last_error.as_ref(),
            snap.links.diagnostic(&snap.devices).latest_error,
        ) {
            assert_eq!(remote.text, "远端服务旧错误");
            assert_eq!(log_err.text, "远端日志旧错误");
            break (remote.seq, log_err.seq);
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for initial service diagnostics"
        );
        std::thread::sleep(Duration::from_millis(20));
    };

    // 2. Trigger a newer local action error and wait for subsequent service polls.
    let polls_before = backend.poll_count.load(Ordering::Acquire);
    worker
        .sender
        .send(Action::RecoverySaved)
        .expect("send failing RecoverySaved");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let snap = worker.state.lock().unwrap().clone();
        let polls = backend.poll_count.load(Ordering::Acquire);
        if snap.last_error.as_ref().map(|e| e.text.as_str()) == Some("本地动作失败")
            && polls >= polls_before + 3
        {
            assert_eq!(
                snap.service_last_error.as_ref().map(|e| e.seq),
                Some(initial_remote_seq),
                "repeated remote snapshot error must not allocate a newer seq"
            );
            assert_eq!(
                snap.links
                    .diagnostic(&snap.devices)
                    .latest_error
                    .map(|e| e.seq),
                Some(initial_log_seq),
                "repeated service log error must not allocate a newer seq"
            );
            assert_eq!(
                diagnostics::Summary::from_snapshot(&snap)
                    .last_error
                    .as_deref(),
                Some("本地动作失败"),
                "stale service errors must not overtake newer local error"
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for local action error + repeated polls"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // 3. Clear remote snapshot error and log error (with path still None):
    //    both remote errors must clear while preserving the local action error.
    *backend.remote_error.lock().unwrap() = None;
    *log_error.lock().unwrap() = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let snap = worker.state.lock().unwrap().clone();
        if snap.service_last_error.is_none()
            && snap.links.diagnostic(&snap.devices).latest_error.is_none()
        {
            assert_eq!(
                diagnostics::Summary::from_snapshot(&snap)
                    .last_error
                    .as_deref(),
                Some("本地动作失败"),
                "clearing remote diagnostics must preserve local action error"
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for cleared remote diagnostics"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // 4. Succeeding local action clears local error so summary reports no error.
    backend.fail_ack.store(false, Ordering::Release);
    worker
        .sender
        .send(Action::RecoverySaved)
        .expect("send succeeding RecoverySaved");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let snap = worker.state.lock().unwrap().clone();
        if diagnostics::Summary::from_snapshot(&snap)
            .last_error
            .is_none()
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for local error clear"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let (quit_tx, quit_rx) = tokio::sync::oneshot::channel();
    worker
        .sender
        .send(Action::Quit(quit_tx))
        .expect("send Quit");
    let _ = rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), quit_rx).await });
    shutdown.cancel();
    let _ = rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), server_task).await });
    let _ = std::fs::remove_dir_all(&temp_dir);
}
