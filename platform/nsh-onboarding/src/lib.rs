#![recursion_limit = "256"]

pub(crate) mod android_bridge;
#[cfg(target_os = "android")]
pub mod android_stream_host;
#[cfg(any(target_os = "android", test))]
pub(crate) mod android_stream_viewer;
mod clipboard;
mod cross_v3;
mod daily_lens_v4;
mod daily_sheets_v4;
#[cfg(any(windows, test, not(feature = "host-runtime")))]
mod desktop_input;
#[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
#[cfg_attr(target_os = "android", allow(dead_code))]
mod desktop_stream;
mod dev_android_v4;
mod dev_lens_v4;
mod device_detail_v3;
mod device_services_v3;
mod devices_v3;
pub(crate) mod diag_slots;
mod diagnostics;
pub use diagnostics::sanitize_diagnostic_text;
#[cfg(any(windows, test, not(feature = "host-runtime")))]
mod file_picker;
pub(crate) mod inspector_win11_v4;
#[cfg(any(windows, test, not(feature = "host-runtime")))]
pub mod launch;
#[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
mod links;
mod mesh_lens_v4;
mod network_v3;
mod node;
mod notifications_v3;
mod onboarding_v3;
mod onboarding_v4;
mod recovery_v3;
pub(crate) mod settings_android_v4;
mod settings_sheet_v4;
mod settings_v3;
pub(crate) mod settings_win11_v4;
pub(crate) mod sheet_android_v4;
pub(crate) mod shell_android_v4;
mod shell_overlays_v4;
pub(crate) mod shell_win11_v4;
pub use node::{RuntimeMode, WorkerOptions, configure_worker_options};
#[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
mod shares;
mod terminal_launch;
pub(crate) mod theme_v4;
mod ui_icons;
mod ui_kit;
mod ui_preferences;
#[cfg(test)]
mod ui_refresh_tests;
#[cfg(test)]
mod win11_v4_tests;
#[cfg(test)]
mod android_v4_tests;
#[cfg(test)]
mod apple_v4_tests;
#[cfg(all(target_arch = "wasm32", feature = "web-host"))]
mod web_host;
#[cfg(all(windows, feature = "host-runtime"))]
pub mod windows_share;
#[cfg(any(test, all(windows, feature = "host-runtime")))]
pub(crate) use miocube_share_ipc as windows_share_ipc;

use devices_v3::{DeviceDetailTab, DevicesHomeState};
use network_v3::NetworkTab;
use node::{Action, Snapshot, Stage, Worker, worker};
use nsh_base::button;
#[cfg(any(test, all(windows, feature = "host-runtime")))]
use nsh_base::theme;
#[cfg(not(all(target_arch = "wasm32", feature = "web-host")))]
use nsh_core::element::next_url_scheme_open;
use nsh_core::{
    Color,
    element::{self, AnyElement, ImageSrc, dynamic, when},
    prelude::*,
};
use onboarding_v3::QrCallbacks;
use qrcodegen::{QrCode, QrCodeEcc};
use std::{path::PathBuf, rc::Rc};
use ui_icons::{UiIcon, icon_view};
use ui_kit::{ButtonVariant, UiPalette, action_button, inline_note, modal_backdrop_card};

pub const APP_ID: &str = "org.miocube.onboarding";
const DEFAULT_CLOSE_TO_TRAY: bool = true;

#[cfg(any(test, all(windows, feature = "host-runtime")))]
fn control(label: impl IntoReactive<SharedString>, action: impl Fn() + 'static) -> AnyElement {
    button()
        .px_4()
        .py_3()
        .rounded(px(8.0))
        .bg(move || theme().secondary)
        .active(|style| style.opacity(0.75))
        .on_press(action)
        .child(text(label).text_color(move || theme().foreground))
        .into_element()
}

fn code_image(code: &str) -> Option<ImageSrc> {
    let (size, rgba) = code_pixels(code)?;
    Some(ImageSrc::rgba(size, size, rgba))
}

fn code_pixels(code: &str) -> Option<(u32, Vec<u8>)> {
    let qr = QrCode::encode_text(code, QrCodeEcc::Low).ok()?;
    let pixels = ((qr.size() + 8) * 3) as u32;
    let mut rgba = Vec::with_capacity((pixels * pixels * 4) as usize);
    for y in 0..pixels {
        for x in 0..pixels {
            let color = if qr.get_module(x as i32 / 3 - 4, y as i32 / 3 - 4) {
                0
            } else {
                255
            };
            rgba.extend_from_slice(&[color, color, color, 255]);
        }
    }
    Some((pixels, rgba))
}

fn decode_qr(width: usize, height: usize, gray: &[u8]) -> Option<String> {
    let mut decoder = quircs::Quirc::default();
    decoder
        .identify(width, height, gray)
        .filter_map(Result::ok)
        .filter_map(|candidate| candidate.decode().ok())
        .find_map(|result| String::from_utf8(result.payload).ok())
}

const QR: QrCallbacks = QrCallbacks {
    image: Some(code_image),
    decode: Some(decode_qr),
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PolicySaveGuard {
    pub in_flight: bool,
    pub base_revision: u64,
    pub base_error: Option<String>,
}

impl PolicySaveGuard {
    #[allow(dead_code)]
    pub(crate) fn begin(&mut self, current_revision: u64, current_error: Option<String>) {
        self.in_flight = true;
        self.base_revision = current_revision;
        self.base_error = current_error;
    }

    #[allow(dead_code)]
    pub(crate) fn committed(&mut self, next_revision: u64) -> bool {
        if self.in_flight && next_revision > self.base_revision {
            self.in_flight = false;
            true
        } else {
            false
        }
    }

    #[allow(dead_code)]
    pub(crate) fn failed(&mut self, next_error: Option<&str>) -> bool {
        if self.in_flight && next_error.is_some() && next_error != self.base_error.as_deref() {
            self.in_flight = false;
            true
        } else {
            false
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Ui {
    pub(crate) worker: &'static Worker,
    pub(crate) scope: node::NodeEpoch,
    pub(crate) owner: Owner,
    pub(crate) state: Signal<Snapshot>,
    pub(crate) message: Signal<String>,
    pub(crate) route: Signal<Route>,
    cross_tab: Signal<cross_v3::CrossTab>,
    network_tab: Signal<NetworkTab>,
    detail_tab: Signal<DeviceDetailTab>,
    pub(crate) devices_home: DevicesHomeState,
    delivered_join_link: Signal<Option<String>>,
    pending_deep_link: Signal<Option<String>>,
    pub(crate) pairing_draft: Signal<String>,
    pub(crate) day0_join_open: Signal<bool>,
    pub(crate) confirm_entry: Signal<bool>,
    pub(crate) overlay: Signal<Option<Overlay>>,
    pub(crate) notifications: notifications_v3::Panel,
    pub(crate) close_to_tray: Signal<bool>,
    netcheck_expanded: Signal<bool>,
    pub(crate) developer_debug: Signal<bool>,
    pub(crate) dev_lens_enabled: Signal<bool>,
    pub(crate) mesh_lens_enabled: Signal<bool>,
    pub(crate) mesh_bookmarks: Signal<Vec<ui_preferences::MeshSiteBookmark>>,
    pub(crate) mesh_l1_guide_dismissed: Signal<bool>,
    pub(crate) mesh_rules_open_request: Signal<Option<Option<miocube_types::VerifyingKeyId>>>,
    pub(crate) preferred_terminal: Signal<String>,
    pub(crate) hidden_daily_cards: Signal<std::collections::BTreeSet<node::AclService>>,
    pending_hide_disable: Signal<std::collections::BTreeSet<node::AclService>>,
    toast_message: Signal<Option<String>>,
    toast_undo: Signal<Option<(node::AclService, bool)>>,
    toast_gen: Signal<u64>,
    preferences: Signal<Option<ui_preferences::UiPreferencesStore>>,
    pub(crate) theme_config: Signal<theme_v4::ThemeConfig>,
    pub(crate) system_dark: Signal<bool>,
    pub(crate) system_accent_rgb: Signal<Option<u32>>,
    pub(crate) skin_override: Signal<Option<theme_v4::PlatformSkin>>,
    pub(crate) selected_inspector_peer: Signal<Option<String>>,
    pub(crate) inspector_subpage: Signal<InspectorSubpage>,
    pub(crate) local_host_expanded: Signal<Option<node::AclService>>,
    pub(crate) dev_drawer: Signal<Option<DevDrawer>>,
    pub(crate) net_policy_dirty: Signal<bool>,
    pub(crate) pending_leave_route: Signal<Option<Route>>,
    pub(crate) dev_secondary_launcher: Signal<ui_preferences::DevSecondaryLauncher>,
    pub(crate) dev_web_bookmarks: Signal<Vec<ui_preferences::DevWebBookmark>>,
    pub(crate) diag_focus_peer: Signal<Option<String>>,
    pub(crate) dismissed_slow_peers: Signal<std::collections::BTreeSet<String>>,
    pub(crate) dismissed_capability_faults: Signal<std::collections::BTreeSet<String>>,
    pub(crate) dismissed_global_banners: Signal<std::collections::BTreeSet<String>>,
    #[allow(dead_code)]
    pub(crate) settings_appearance_expanded: Signal<bool>,
    #[allow(dead_code)]
    pub(crate) settings_runtime_expanded: Signal<bool>,
    #[allow(dead_code)]
    pub(crate) settings_editing_name: Signal<bool>,
    #[allow(dead_code)]
    pub(crate) settings_name_draft: Signal<String>,
    #[allow(dead_code)]
    pub(crate) settings_relay_return_route: Signal<Option<Route>>,
    one_shot_secret_cache: Signal<
        Option<(
            miocube_types::DigestId,
            node::OneShotSecretKind,
            miocube_types::host_ipc::LocalApiSecret,
        )>,
    >,
    #[cfg(windows)]
    external_share: Signal<Option<PendingExternalShare>>,
    #[cfg(windows)]
    quitting: Signal<bool>,
    #[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
    main_window_open: Signal<bool>,
    #[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
    main_window_ref: Signal<Option<element::desktop::WindowRef>>,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    pub(crate) desktop_input: desktop_input::Panel,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    pub(crate) desktop_stream: desktop_stream::Panel,
    last_stream_issue_at: Signal<Option<miocube_types::desktop_stream::IssueTime>>,
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    pub(crate) links: links::Panel,
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct PendingExternalShare {
    previous_selection: Option<u64>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum Route {
    #[default]
    Devices,
    LocalHost,
    Dev,
    Mesh,
    SettingsPage(SettingsSheetPage),
    Device(String),
    Cross,
    Network,
    Settings,
    Diagnostics,
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    Files(Option<String>),
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    Stream,
    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    Links,
}

#[cfg(all(target_arch = "wasm32", feature = "web-host"))]
const NAVIGATION: [(&str, UiIcon, Route); 3] = [
    ("设备", UiIcon::Devices, Route::Devices),
    ("网络", UiIcon::Network, Route::Network),
    ("设置", UiIcon::Settings, Route::Settings),
];

#[cfg(not(all(target_arch = "wasm32", feature = "web-host")))]
const NAVIGATION: [(&str, UiIcon, Route); 4] = [
    ("设备", UiIcon::Devices, Route::Devices),
    ("跨屏", UiIcon::CrossScreen, Route::Cross),
    ("网络", UiIcon::Network, Route::Network),
    ("设置", UiIcon::Settings, Route::Settings),
];

impl Route {
    pub(crate) fn root(&self) -> Self {
        match self {
            Self::Device(_) => Self::Devices,
            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            Self::Files(_) => Self::Devices,
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            Self::Stream => Self::Devices,
            Self::SettingsPage(sub) if *sub != SettingsSheetPage::Root => {
                Self::SettingsPage(SettingsSheetPage::Root)
            }
            Self::Diagnostics => Self::Settings,
            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            Self::Links => Self::Settings,
            root => root.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum InspectorSubpage {
    #[default]
    Main,
    Inbound,
    Governance,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum DevDrawer {
    Peer(String),
    NewSession(Option<String>),
    EditForward(Option<String>),
    EditBookmark(Option<String>),
    LocalTerminal,
    LocalPorts,
    LocalGuests,
    AllPeers,
    AllSessions,
    AllForwards,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettingsSheetPage {
    Root,
    LocalServices,
    Relay,
    RelayFromDiag,
    Backup,
    Advanced,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AddDeviceSheetPage {
    Root,
    Deliver,
    MoreInvites,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NotifSheetPage {
    Root,
    Recent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Overlay {
    Notifications,
    AddOrShare,
    Invite,
    AlreadyJoined,
    StatusPopover,
    Diag,
    Settings(SettingsSheetPage),
    AddDevice(AddDeviceSheetPage),
    DeskMat,
    RemoteDesktopOpts,
    ClipboardOpts,
    NotifOpts(NotifSheetPage),
    FilesOpts,
    DailyCardsCustomize,
    ConfirmHideDailyCard {
        service: node::AclService,
        reason: &'static str,
    },
    DeviceSheet { id: String, governance: bool },
    SendFile { peer: Option<String> },
    DevNewTerminal { peer: String },
    DevKillTmux { peer: String, workspace: String },
    DevAddForward,
    DevAddServe,
    MeshNetConfig,
    MeshPublishSubnet,
    MeshCalc4via6,
    MeshAddRule,
}

#[cfg(any(target_os = "android", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BackAction {
    CloseDay0Join,
    DismissPendingLeave,
    CloseDevDrawer,
    InspectorMain,
    CloseOverlay,
    RelayFromDiag,
    Navigate(Route),
    NetworkHome,
}

#[cfg(any(target_os = "android", test))]
impl Ui {
    pub(crate) fn back_action(self) -> Option<BackAction> {
        if self.shows_onboarding() {
            if self.day0_join_open.get() || self.state.with(|s| s.stage == Stage::Pairing) {
                return Some(BackAction::CloseDay0Join);
            }
            return None;
        }
        if self.pending_leave_route.with(Option::is_some) {
            return Some(BackAction::DismissPendingLeave);
        }
        if self.overlay.with(Option::is_some) {
            return Some(BackAction::CloseOverlay);
        }
        if self.dev_drawer.with(Option::is_some) {
            return Some(BackAction::CloseDevDrawer);
        }
        if self.inspector_subpage.get() != InspectorSubpage::Main {
            return Some(BackAction::InspectorMain);
        }
        let is_android_skin = self.skin() == theme_v4::PlatformSkin::Material3Android;
        self.route.with(|route| match route {
            Route::SettingsPage(SettingsSheetPage::LocalServices | SettingsSheetPage::Relay) => {
                Some(BackAction::Navigate(Route::SettingsPage(
                    SettingsSheetPage::Advanced,
                )))
            }
            Route::SettingsPage(SettingsSheetPage::RelayFromDiag) => {
                Some(BackAction::RelayFromDiag)
            }
            Route::SettingsPage(SettingsSheetPage::Backup | SettingsSheetPage::Advanced) => {
                Some(BackAction::Navigate(Route::SettingsPage(
                    SettingsSheetPage::Root,
                )))
            }
            Route::LocalHost
            | Route::Dev
            | Route::Mesh
            | Route::SettingsPage(SettingsSheetPage::Root) => {
                Some(BackAction::Navigate(Route::Devices))
            }
            Route::Network => {
                if self.network_tab.get() != NetworkTab::Members {
                    Some(BackAction::NetworkHome)
                } else if is_android_skin {
                    Some(BackAction::Navigate(Route::Devices))
                } else {
                    None
                }
            }
            Route::Cross | Route::Settings => {
                is_android_skin.then_some(BackAction::Navigate(Route::Devices))
            }
            _ => {
                let parent = route.root();
                (*route != parent).then_some(BackAction::Navigate(parent))
            }
        })
    }

    pub(crate) fn execute_back_action(self, action: Option<BackAction>) -> bool {
        match action {
            Some(BackAction::CloseDay0Join) => {
                let (scope, is_pairing) = self
                    .state
                    .with_untracked(|s| (s.scope, s.stage == Stage::Pairing));
                self.day0_join_open.set(false);
                if is_pairing {
                    Self { scope, ..self }.send(Action::CancelPair);
                }
            }
            Some(BackAction::DismissPendingLeave) => {
                self.pending_leave_route.set(None);
            }
            Some(BackAction::CloseDevDrawer) => {
                self.dev_drawer.set(None);
            }
            Some(BackAction::InspectorMain) => {
                self.inspector_subpage.set(InspectorSubpage::Main);
            }
            Some(BackAction::CloseOverlay) => match self.overlay.get_untracked() {
                Some(Overlay::AddDevice(
                    AddDeviceSheetPage::Deliver | AddDeviceSheetPage::MoreInvites,
                )) => {
                    self.overlay
                        .set(Some(Overlay::AddDevice(AddDeviceSheetPage::Root)));
                }
                Some(Overlay::NotifOpts(NotifSheetPage::Recent)) => {
                    self.overlay
                        .set(Some(Overlay::NotifOpts(NotifSheetPage::Root)));
                }
                Some(Overlay::Diag) if self.diag_focus_peer.with_untracked(Option::is_some) => {
                    self.diag_focus_peer.set(None);
                }
                _ => self.close_overlay(),
            },
            Some(BackAction::RelayFromDiag) => self.leave_relay_from_diag(),
            Some(BackAction::Navigate(route)) => self.navigate(route),
            Some(BackAction::NetworkHome) => self.network_tab.set(NetworkTab::Members),
            None => return false,
        }
        true
    }

    pub(crate) fn mount_back_navigation(
        self,
        view_id: i32,
        notify: impl Fn(i32, bool) + 'static,
    ) {
        let action = computed(move || self.back_action());
        let can_consume_back = computed(move || action.with(Option::is_some));
        effect(move || {
            let available = can_consume_back.get();
            if available {
                // Read the current step on commit: closing a dialog over a detail
                // changes the action without changing the registration.
                // When `available` becomes `false`, `effect` re-runs and drops the
                // prior `BackSubscription` cleanup before notifying the host.
                element::on_back_press(move || {
                    if !can_consume_back.get_untracked() {
                        return false;
                    }
                    self.execute_back_action(action.get_untracked())
                });
            }
            notify(view_id, available);
        });
    }
}

fn confirms_entry(stage: &Stage) -> bool {
    matches!(
        stage,
        Stage::New
            | Stage::Recovery
            | Stage::RestoringAuthorization
            | Stage::Pairing
            | Stage::Contacting
            | Stage::AwaitingApproval
            | Stage::Saving
            | Stage::Rejected
            | Stage::Removed
            | Stage::GuestEnded
    )
}

impl Ui {
    fn new(worker: &'static Worker, snapshot: Snapshot) -> Self {
        let initial_stream_issue_at = snapshot_stream_issue(&snapshot).0;
        let initial_one_shot_secret = snapshot
            .one_shot_secret
            .as_ref()
            .and_then(|receipt| receipt.take().map(|secret| (receipt.id, receipt.kind, secret)));
        Self {
            worker,
            scope: snapshot.scope,
            owner: Owner::current(),
            confirm_entry: signal(confirms_entry(&snapshot.stage)),
            state: signal(snapshot),
            message: signal(String::new()),
            route: signal(Route::Devices),
            cross_tab: signal(cross_v3::CrossTab::default()),
            network_tab: signal(NetworkTab::default()),
            detail_tab: signal(DeviceDetailTab::default()),
            devices_home: DevicesHomeState {
                width: signal(element::window().width.0),
                height: signal(element::window().height.0),
                search: signal(String::new()),
                scroll_offset: signal(Default::default()),
            },
            delivered_join_link: signal(None),
            pending_deep_link: signal(None),
            pairing_draft: signal(String::new()),
            day0_join_open: signal(false),
            overlay: signal(None),
            notifications: notifications_v3::Panel::new(),
            close_to_tray: signal(DEFAULT_CLOSE_TO_TRAY),
            netcheck_expanded: signal(false),
            developer_debug: signal(false),
            dev_lens_enabled: signal(false),
            mesh_lens_enabled: signal(false),
            mesh_bookmarks: signal(Vec::new()),
            mesh_l1_guide_dismissed: signal(false),
            mesh_rules_open_request: signal(None),
            preferred_terminal: signal("system".to_owned()),
            hidden_daily_cards: signal(std::collections::BTreeSet::new()),
            pending_hide_disable: signal(std::collections::BTreeSet::new()),
            toast_message: signal(None),
            toast_undo: signal(None),
            toast_gen: signal(0),
            preferences: signal(None),
            theme_config: signal(theme_v4::ThemeConfig::default()),
            system_dark: signal(theme_v4::detect_system_dark()),
            system_accent_rgb: signal(theme_v4::detect_system_accent_rgb()),
            skin_override: signal(None),
            selected_inspector_peer: signal(None),
            inspector_subpage: signal(InspectorSubpage::Main),
            local_host_expanded: signal(None),
            dev_drawer: signal(None),
            net_policy_dirty: signal(false),
            pending_leave_route: signal(None),
            dev_secondary_launcher: signal(ui_preferences::DevSecondaryLauncher::default()),
            dev_web_bookmarks: signal(Vec::new()),
            diag_focus_peer: signal(None),
            dismissed_slow_peers: signal(std::collections::BTreeSet::new()),
            dismissed_capability_faults: signal(std::collections::BTreeSet::new()),
            dismissed_global_banners: signal(std::collections::BTreeSet::new()),
            settings_appearance_expanded: signal(false),
            settings_runtime_expanded: signal(false),
            settings_editing_name: signal(false),
            settings_name_draft: signal(String::new()),
            settings_relay_return_route: signal(None),
            one_shot_secret_cache: signal(initial_one_shot_secret),
            #[cfg(windows)]
            external_share: signal(None),
            #[cfg(windows)]
            quitting: signal(false),
            #[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
            main_window_open: signal(!initial_window_hidden()),
            #[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
            main_window_ref: signal(None),
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            desktop_input: desktop_input::Panel::new(),
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            desktop_stream: desktop_stream::Panel::new(),
            last_stream_issue_at: signal(initial_stream_issue_at),
            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            links: links::Panel::new(),
        }
    }

    pub(crate) fn send(&self, action: Action) {
        #[cfg(windows)]
        if !matches!(&action, Action::Quit(_))
            && (self.quitting.get_untracked() || self.state.with_untracked(|s| s.exit_pending))
        {
            return;
        }
        if !self
            .state
            .with_untracked(|s| notifications_v3::permitted(s, &action))
        {
            self.message.set("通知同步仅限当前网络的成员设备。".into());
            return;
        }
        let pause = matches!(action, Action::PauseNetwork);
        if pause {
            self.suspend_notifications();
        }
        self.message.set(String::new());
        if self.worker.submit(self.scope, action).is_err() {
            if pause {
                self.notifications.suspended.set(false);
            }
            self.message.set("后台节点未响应。".into());
        }
    }

    fn apply_snapshot(self, next: Snapshot) {
        if self.state.with_untracked(|current| current == &next) {
            return;
        }
        let replaced = self
            .state
            .with_untracked(|current| current.scope != next.scope);
        let stage_changed = self
            .state
            .with_untracked(|current| current.stage != next.stage);
        #[cfg(windows)]
        let external_activation = self.state.with_untracked(|current| {
            (current.external_share != next.external_share).then(|| PendingExternalShare {
                previous_selection: current.files.selection_id(),
            })
        });
        #[cfg(windows)]
        let next_selection = next.files.selection_id();
        element::batch(|| {
            if replaced
                || !notifications_v3::active(&next)
                || matches!(
                    next.notifications.receive,
                    miocube_types::notifications::NotificationCapabilityState::Suspended
                        | miocube_types::notifications::NotificationCapabilityState::Detached
                )
            {
                self.clear_notifications(
                    replaced || next.guest_mode || next.stage == Stage::Removed,
                );
            }
            if replaced {
                self.message.set(String::new());
                self.close_overlay();
            }
            let resumed = self
                .state
                .with_untracked(|old| !notifications_v3::active(old));
            if (resumed || replaced || next.last_error.is_some()) && notifications_v3::active(&next)
            {
                #[cfg(windows)]
                let exiting = self.quitting.get_untracked();
                #[cfg(not(windows))]
                let exiting = false;
                if !exiting {
                    self.notifications.suspended.set(false);
                }
            }
            if stage_changed && confirms_entry(&next.stage) {
                self.confirm_entry.set(true);
            }
            if stage_changed && matches!(next.stage, Stage::Removed | Stage::GuestEnded) {
                self.net_policy_dirty.set(false);
                self.pending_leave_route.set(None);
                self.force_navigate(Route::Devices);
                self.delivered_join_link.set(None);
            }
            match next.one_shot_secret.as_ref() {
                None => {
                    if self.one_shot_secret_cache.with_untracked(Option::is_some) {
                        self.one_shot_secret_cache.set(None);
                    }
                }
                Some(receipt) => {
                    let already_cached = self.one_shot_secret_cache.with_untracked(|slot| {
                        slot.as_ref().is_some_and(|(id, _, _)| *id == receipt.id)
                    });
                    if !already_cached {
                        if let Some(secret) = receipt.take() {
                            self.one_shot_secret_cache
                                .set(Some((receipt.id, receipt.kind, secret)));
                        }
                    }
                }
            }
            let (issue_at, issue) = snapshot_stream_issue(&next);
            self.sync_stream_issue_toast(issue_at, issue);
            let scope = next.scope;
            self.state.set(next);
            self.sync_hidden_daily_cards_with_snapshot();
            diag_slots::reconcile_dismissals(self);
            Self { scope, ..self }.route_deep_link();
            #[cfg(windows)]
            {
                if let Some(activation) = external_activation {
                    self.external_share.set(Some(activation));
                }
                if self.state.with_untracked(|state| {
                    matches!(state.stage, Stage::Removed | Stage::GuestEnded)
                }) {
                    self.external_share.set(None);
                } else if next_selection.is_some()
                    && self.external_share.with_untracked(|pending| {
                        pending.is_some_and(|pending| pending.previous_selection != next_selection)
                    })
                {
                    // The handoff can arrive a poll before the file snapshot; never
                    // put an old draft in front of the user as the Explorer result.
                    self.external_share.set(None);
                    self.open_files(None);
                    self.present_main_window();
                }
            }
        });
    }

    #[allow(dead_code)]
    pub(crate) fn cached_one_shot_secret(
        self,
        kind: Option<node::OneShotSecretKind>,
    ) -> Option<(
        miocube_types::DigestId,
        node::OneShotSecretKind,
        miocube_types::host_ipc::LocalApiSecret,
    )> {
        self.one_shot_secret_cache
            .get()
            .filter(|(_, entry_kind, _)| kind.is_none_or(|expected| expected == *entry_kind))
    }

    #[allow(dead_code)]
    pub(crate) fn clear_one_shot_secret(self) {
        self.one_shot_secret_cache.set(None);
        self.send(Action::ClearOneShotSecret);
    }

    pub(crate) fn close_overlay(self) {
        let closing_add_device = matches!(
            self.overlay.get_untracked(),
            Some(Overlay::AddDevice(_))
        );
        self.overlay.set(None);
        self.pairing_draft.set(String::new());
        if closing_add_device && self.one_shot_secret_cache.with_untracked(Option::is_some) {
            self.clear_one_shot_secret();
        }
    }

    pub(crate) fn leave_relay_from_diag(self) {
        let target = self
            .settings_relay_return_route
            .get_untracked()
            .unwrap_or(Route::Devices);
        if self.net_policy_dirty.get_untracked() {
            self.settings_relay_return_route.set(Some(target.clone()));
            self.pending_leave_route.set(Some(target));
        } else {
            self.settings_relay_return_route.set(None);
            self.force_navigate(target);
            self.open_diag(None);
        }
    }

    pub(crate) fn navigate(self, route: Route) {
        let current = self.route.get_untracked();
        if current != route
            && self.net_policy_dirty.get_untracked()
            && matches!(
                current,
                Route::SettingsPage(SettingsSheetPage::Relay | SettingsSheetPage::RelayFromDiag)
            )
        {
            self.pending_leave_route.set(Some(route));
            return;
        }
        self.force_navigate(route);
    }

    #[allow(dead_code)]
    pub(crate) fn force_navigate(self, route: Route) {
        element::batch(|| {
            self.pending_leave_route.set(None);
            self.net_policy_dirty.set(false);
            self.close_overlay();
            if route != Route::Devices
                && self.inspector_subpage.get_untracked() != InspectorSubpage::Main
            {
                self.inspector_subpage.set(InspectorSubpage::Main);
            }
            if self.route.with_untracked(|current| current != &route) {
                self.route.set(route);
            }
        });
    }

    pub(crate) fn skin(self) -> theme_v4::PlatformSkin {
        self.skin_override
            .get()
            .unwrap_or_else(theme_v4::PlatformSkin::current)
    }

    pub(crate) fn palette_and_dark(self) -> (bool, UiPalette) {
        let skin = self.skin();
        let cfg = self.theme_config.get();
        cfg.resolve_palette(skin, self.system_dark.get(), self.system_accent_rgb.get())
    }

    pub(crate) fn palette(self) -> UiPalette {
        self.palette_and_dark().1
    }

    pub(crate) fn is_dark(self) -> bool {
        self.palette_and_dark().0
    }

    pub(crate) fn set_theme_config(self, next: theme_v4::ThemeConfig) {
        if self.theme_config.with_untracked(|current| *current == next) {
            return;
        }
        self.theme_config.set(next);
        let (dark, palette) = next.resolve_palette(
            self.skin(),
            self.system_dark.get_untracked(),
            self.system_accent_rgb.get_untracked(),
        );
        ui_kit::apply_v3_theme_with_palette(dark, palette);
        nsh_core::prelude::set_color_scheme(match next.appearance {
            theme_v4::AppearanceMode::System => nsh_core::prelude::Appearance::System,
            theme_v4::AppearanceMode::Light => nsh_core::prelude::Appearance::Light,
            theme_v4::AppearanceMode::Dark => nsh_core::prelude::Appearance::Dark,
        });
        theme_v4::sync_native_window_theme(dark);
        android_bridge::set_system_bar_appearance(dark);
        if self.preferences.with_untracked(Option::is_some) {
            self.save_preference(|prefs| {
                prefs.appearance_mode = next.appearance;
                prefs.accent_preset = next.accent;
                prefs.use_dynamic_system_accent = next.use_dynamic_system_accent;
            });
        }
    }

    pub(crate) fn open_diag(self, focus_peer: Option<String>) {
        self.diag_focus_peer.set(focus_peer);
        self.overlay.set(Some(Overlay::Diag));
        self.send(Action::RunNetcheck);
    }

    pub(crate) fn is_slow_peer_dismissed(self, peer_id: &str) -> bool {
        self.dismissed_slow_peers.with(|set| set.contains(peer_id))
    }

    pub(crate) fn dismiss_slow_peer(self, peer_id: String) {
        if peer_id.trim().is_empty() {
            return;
        }
        let mut changed = false;
        self.dismissed_slow_peers.update(|set| {
            changed = set.insert(peer_id.clone());
        });
        if changed && self.preferences.with_untracked(Option::is_some) {
            let next = self.dismissed_slow_peers.get_untracked();
            self.save_preference(|prefs| {
                prefs.dismissed_slow_peers = next;
            });
        }
    }

    pub(crate) fn clear_slow_peer_dismissal(self, peer_id: &str) {
        let mut changed = false;
        self.dismissed_slow_peers.update(|set| {
            changed = set.remove(peer_id);
        });
        if changed && self.preferences.with_untracked(Option::is_some) {
            let next = self.dismissed_slow_peers.get_untracked();
            self.save_preference(|prefs| {
                prefs.dismissed_slow_peers = next;
            });
        }
    }

    pub(crate) fn is_capability_fault_dismissed(self, key: &str) -> bool {
        self.dismissed_capability_faults
            .with(|set| set.contains(key))
    }

    pub(crate) fn dismiss_capability_fault(self, key: String) {
        if key.trim().is_empty() {
            return;
        }
        let mut changed = false;
        self.dismissed_capability_faults.update(|set| {
            changed = set.insert(key.clone());
        });
        if changed && self.preferences.with_untracked(Option::is_some) {
            let next = self.dismissed_capability_faults.get_untracked();
            self.save_preference(|prefs| {
                prefs.dismissed_capability_faults = next;
            });
        }
    }

    pub(crate) fn clear_capability_fault_dismissal(self, key: &str) {
        let mut changed = false;
        self.dismissed_capability_faults.update(|set| {
            changed = set.remove(key);
        });
        if changed && self.preferences.with_untracked(Option::is_some) {
            let next = self.dismissed_capability_faults.get_untracked();
            self.save_preference(|prefs| {
                prefs.dismissed_capability_faults = next;
            });
        }
    }

    pub(crate) fn is_global_banner_dismissed(self, key: &str) -> bool {
        self.dismissed_global_banners.with(|set| set.contains(key))
    }

    pub(crate) fn dismiss_global_banner(self, key: String) {
        self.dismissed_global_banners.update(|set| {
            set.insert(key);
        });
    }

    pub(crate) fn clear_global_banner_dismissal(self, key: &str) {
        self.dismissed_global_banners.update(|set| {
            set.remove(key);
        });
    }

    pub(crate) fn open_device_options(self, peer_id: String, governance: bool) {
        if self.skin() == theme_v4::PlatformSkin::FluentWin11 {
            let target_subpage = if governance {
                InspectorSubpage::Governance
            } else {
                InspectorSubpage::Main
            };
            let on_devices = self.route.with_untracked(|r| *r == Route::Devices);
            let same_peer = self
                .selected_inspector_peer
                .with_untracked(|cur| cur.as_deref() == Some(peer_id.as_str()));
            let same_subpage = self.inspector_subpage.get_untracked() == target_subpage;
            element::batch(|| {
                if !on_devices {
                    self.navigate(Route::Devices);
                } else {
                    self.close_overlay();
                }
                if on_devices && same_peer && same_subpage {
                    self.inspector_subpage.set(InspectorSubpage::Main);
                    self.selected_inspector_peer.set(None);
                } else {
                    self.inspector_subpage.set(target_subpage);
                    self.selected_inspector_peer.set(Some(peer_id));
                }
            });
        } else {
            self.overlay.set(Some(Overlay::DeviceSheet {
                id: peer_id,
                governance,
            }));
        }
    }

    #[allow(dead_code)]
    pub(crate) fn snapshot_files_active_count(self) -> usize {
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        {
            self.state.with(|s| s.files.active_transfer_count())
        }
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        {
            0
        }
    }

    #[allow(dead_code)]
    pub(crate) fn snapshot_files_receive_folder(self) -> Option<String> {
        #[cfg(all(
            not(target_os = "android"),
            any(windows, test, not(feature = "host-runtime"))
        ))]
        {
            self.state.with(|s| {
                s.files.receive_folder_info().map(|(_, path)| {
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .filter(|n| !n.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| path.display().to_string())
                })
            })
        }
        #[cfg(not(all(
            not(target_os = "android"),
            any(windows, test, not(feature = "host-runtime"))
        )))]
        {
            None
        }
    }

    #[allow(dead_code)]
    pub(crate) fn snapshot_desktop_stream_viewing_peer(self) -> Option<String> {
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        {
            self.state
                .with(|s| s.desktop_stream.viewing_peer().map(str::to_owned))
        }
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        {
            None
        }
    }

    #[allow(dead_code)]
    pub(crate) fn snapshot_desktop_stream_active_viewer(self) -> Option<String> {
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        {
            self.state
                .with(|s| s.desktop_stream.host_active_viewer().map(str::to_owned))
        }
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        {
            None
        }
    }

    #[allow(dead_code)]
    pub(crate) fn snapshot_desktop_input_enabled(self) -> bool {
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        {
            self.state.with(|s| s.desktop_input.status().enabled)
        }
        #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
        {
            false
        }
    }

    #[allow(dead_code)]
    pub(crate) fn snapshot_peer_route_label(self, peer_id: &str) -> Option<String> {
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        {
            let label = self
                .state
                .with(|s| s.links.peer_route_label(peer_id, &s.devices));
            (!label.is_empty()).then_some(label)
        }
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        {
            let _ = peer_id;
            None
        }
    }

    pub(crate) fn peer_stream_caps(
        self,
        peer_id: &str,
    ) -> miocube_types::desktop_stream::PeerStreamCaps {
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        {
            self.state.with(|s| s.desktop_stream.peer_caps(peer_id))
        }
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        {
            let _ = peer_id;
            miocube_types::desktop_stream::PeerStreamCaps::default()
        }
    }

    pub(crate) fn set_peer_stream_caps(
        self,
        peer_id: String,
        patch: miocube_types::desktop_stream::PeerStreamCapsPatch,
    ) {
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        {
            self.send(Action::DesktopStream(desktop_stream::Action::UpdatePeerCaps {
                peer: peer_id,
                patch,
            }));
        }
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        {
            let _ = (peer_id, patch);
        }
    }

    fn open_detail(self, id: String, tab: DeviceDetailTab) {
        element::batch(|| {
            self.detail_tab.set(tab);
            self.navigate(Route::Device(id));
        });
    }

    fn open_network(self, tab: NetworkTab) {
        element::batch(|| {
            self.network_tab.set(tab);
            self.navigate(Route::Network);
        });
    }

    #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
    fn open_files(self, peer: Option<String>) {
        self.navigate(Route::Files(peer));
    }

    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    fn view_desktop(self, peer: String) {
        self.desktop_stream.select_peer(peer);
        self.navigate(Route::Stream);
    }

    fn dispatch(self) -> Rc<dyn Fn(Action)> {
        Rc::new(move |action| self.send(action))
    }

    #[cfg(all(target_os = "android", feature = "host-runtime"))]
    fn device_actions(self) -> devices_v3::DeviceActions {
        devices_v3::DeviceActions {
            dispatch: self.dispatch(),
            view_desktop: Some(Rc::new(move |id| {
                let label = self
                    .state
                    .with_untracked(|state| peer_label(&state.devices, &id));
                device_services_v3::android_watch_desktop(id, label, self.message);
            })),
            send_files: Some(Rc::new(move |id| {
                device_services_v3::android_send_file(id, self.message);
            })),
        }
    }

    #[cfg(not(all(target_os = "android", feature = "host-runtime")))]
    fn device_actions(self) -> devices_v3::DeviceActions {
        devices_v3::DeviceActions {
            dispatch: self.dispatch(),
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            view_desktop: Some(Rc::new(move |id| self.view_desktop(id))),
            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
            view_desktop: None,
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            send_files: Some(Rc::new(move |id| self.open_files(Some(id)))),
            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
            send_files: None,
        }
    }

    fn load_link(self, link: &str) {
        let link = normalize_link(link);
        if !valid_link(&link) {
            self.message
                .set("请提供完整邀请链接、访客链接或配对码。".into());
            return;
        }
        self.pending_deep_link.set(Some(link));
        let scope = self.state.with_untracked(|state| state.scope);
        Self { scope, ..self }.route_deep_link();
    }

    fn route_deep_link(self) {
        let Some(link) = self.pending_deep_link.get_untracked() else {
            return;
        };
        let (stage, ready, administrator) = self.state.with_untracked(|state| {
            (
                state.stage.clone(),
                !onboarding_v3::needs_onboarding(state),
                state.administrator,
            )
        });
        let join_link = link.starts_with("miocube://invite/") || is_guest_link(&link);
        if stage == Stage::New && join_link {
            self.delivered_join_link.set(Some(link));
        } else if ready && !self.confirm_entry.get_untracked() {
            if is_guest_link(&link) {
                self.message
                    .set("本机已在私有网中。请在支持访客访问的客户端中打开访客链接。".into());
            } else if join_link {
                self.pairing_draft.set(String::new());
                self.overlay.set(Some(Overlay::AlreadyJoined));
            } else if administrator {
                self.show_invitation(link);
            } else {
                self.message
                    .set("只有管理员可以向配对设备发送邀请。".into());
            }
        } else if stage == Stage::New {
            self.message
                .set("请把配对码发给已有私有网的管理员。".into());
        } else {
            // Startup, reconnect and admission can temporarily have no input surface.
            return;
        }
        self.pending_deep_link.set(None);
    }

    fn show_invitation(self, pairing: String) {
        element::batch(|| {
            self.pairing_draft.set(pairing);
            self.overlay.set(Some(Overlay::Invite));
            self.send(Action::Invite);
        });
    }

    fn shows_onboarding(self) -> bool {
        #[cfg(target_os = "android")]
        if self.state.with(|state| {
            state.android_has_identity
                && (matches!(state.stage, Stage::Down | Stage::Starting)
                    || matches!(&state.android_host_state, node::AndroidHostState::Stopping))
        }) {
            return false;
        }
        self.confirm_entry.get() || self.state.with(onboarding_v3::needs_onboarding)
    }

    fn scoped_screen(self) -> AnyElement {
        // Remount only on owner replacement. All callbacks, including those
        // returning from a file picker, capture the revision of this mount.
        let scope = computed(move || self.state.with(|s| (s.scope, s.exit_pending)));
        dynamic(move || {
            let (scope, pending) = scope.get();
            let ui = Self { scope, ..self };
            #[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
            if pending {
                let p = ui.palette();
                return view()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .flex_1()
                    .gap(px(12.0))
                    .child(text("退出尚未完成").text_color(p.text_1))
                    .child(
                        text(move || ui.state.with(|s| sanitize_diagnostic_text(&s.message)))
                            .text_color(p.text_2),
                    )
                    .child(ui_kit::action_button_sm(
                        "继续退出",
                        ui_kit::ButtonVariant::Primary,
                        p,
                        move || ui.quit(),
                    ))
                    .into_element();
            }
            #[cfg(not(any(windows, all(target_os = "linux", feature = "linux-gui"))))]
            let _ = pending;
            ui.screen_region()
        })
        .into_element()
    }

    #[cfg(not(all(target_arch = "wasm32", feature = "web-host")))]
    fn screen_region(self) -> AnyElement {
        self.watch_stream_issues();
        self.watch_daily_card_ghosts();
        dynamic(move || {
            let p = self.palette();
            let skin = self.skin();
            let gallery = computed(move || self.shows_onboarding());
            if !gallery.get() {
                match skin {
                    theme_v4::PlatformSkin::FluentWin11 => {
                        return shell_win11_v4::render_screen(self, p);
                    }
                    theme_v4::PlatformSkin::Material3Android => {
                        return shell_android_v4::render_screen(self, p);
                    }
                    theme_v4::PlatformSkin::AppleDesktop => {}
                }
            } else if matches!(
                skin,
                theme_v4::PlatformSkin::FluentWin11 | theme_v4::PlatformSkin::Material3Android
            ) {
                let day0_body = onboarding_v3::onboarding_view(
                    self,
                    move || {
                        if !self.state.with_untracked(onboarding_v3::needs_onboarding) {
                            element::batch(|| {
                                self.delivered_join_link.set(None);
                                self.confirm_entry.set(false);
                                self.route_deep_link();
                            });
                        }
                    },
                    QR,
                    p,
                );
                let shell = match skin {
                    theme_v4::PlatformSkin::FluentWin11 => {
                        shell_win11_v4::render_day0_shell(self, day0_body)
                    }
                    theme_v4::PlatformSkin::Material3Android => {
                        shell_android_v4::render_day0_shell(self, day0_body)
                    }
                    theme_v4::PlatformSkin::AppleDesktop => unreachable!(),
                };
                return view()
                    .relative()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.0))
                    .bg(window_root_bg(skin, p))
                    .child(shell)
                    .child(self.floating_toast(p))
                    .child(dynamic(move || {
                        self.overlay
                            .get()
                            .map(|overlay| self.overlay_view(overlay, p))
                    }))
                    .into_element();
            }
            #[cfg(target_os = "android")]
            let compact =
                computed(move || ui_kit::compact_android(true, self.devices_home.width.get()));
            #[cfg(not(target_os = "android"))]
            let compact = computed(move || false);

            let main_area = when(gallery, move || {
                onboarding_v3::onboarding_view(
                    self,
                    move || {
                        if !self.state.with_untracked(onboarding_v3::needs_onboarding) {
                            element::batch(|| {
                                self.delivered_join_link.set(None);
                                self.confirm_entry.set(false);
                                self.route_deep_link();
                            });
                        }
                    },
                    QR,
                    p,
                )
            })
            .otherwise(move || {
                view()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_hidden()
                    .child(dynamic(move || self.route_page(self.route.get(), p)))
                    .into_element()
            });

            let body = view()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .min_h(px(0.0))
                .bg(if matches!(skin, theme_v4::PlatformSkin::FluentWin11) {
                    Color::TRANSPARENT
                } else {
                    p.bg_canvas
                })
                .child(self.unified_titlebar(gallery, p))
                .child(main_area)
                .child(when(
                    move || !gallery.get() && self.developer_debug.get(),
                    move || diagnostics::strip(self),
                ));

            view()
                .relative()
                .flex_col()
                .flex_1()
                .min_h(px(0.0))
                .bg(window_root_bg(skin, p))
                .child(body)
                .child(when(
                    move || {
                        !gallery.get()
                            && compact.get()
                            && (self.dev_lens_enabled.get() || self.mesh_lens_enabled.get())
                    },
                    move || self.adaptive_mobile_tabbar(p),
                ))
                .child(when(
                    move || !gallery.get(),
                    move || shell_overlays_v4::render_live_pill(self, p),
                ))
                .child(self.floating_toast(p))
                .child(self.global_privacy_layer(p))
                .child(dynamic(move || {
                    self.overlay
                        .get()
                        .map(|overlay| self.overlay_view(overlay, p))
                }))
                .into_element()
        })
        .into_element()
    }

    fn render_rail(self, p: UiPalette) -> View {
        let requests = computed(move || self.state.with(|s| s.requests.len()));
        let rail = NAVIGATION.into_iter().fold(
            view().flex_col().gap(px(4.0)),
            |rail, (label, icon, route)| {
                let network = route == Route::Network;
                let target = route.clone();
                let selected = computed(move || self.route.with(Route::root) == target);
                rail.child(
                    button()
                        .accessibility_label(Some(SharedString::from(label)))
                        .selected(selected)
                        .on_press(move || self.navigate(route.clone()))
                        .relative()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .w_full()
                        .h(px(54.0))
                        .flex_shrink_0()
                        .gap(px(4.0))
                        .rounded(px(9.0))
                        .bg(Color::TRANSPARENT)
                        .text_color(p.text_2)
                        .style_when(selected, |style| {
                            style
                                .bg(p.bg_card)
                                .text_color(p.accent)
                                .border_1()
                                .border_color(p.border)
                                .shadow([ui_kit::raised_pill(3.0)])
                        })
                        .hover(|style| {
                            style
                                .bg(move || {
                                    if selected.get() {
                                        p.bg_card
                                    } else {
                                        p.bg_hover
                                    }
                                })
                                .text_color(
                                    move || if selected.get() { p.accent } else { p.text_1 },
                                )
                        })
                        .focus_visible(move |style| style.outline(px(2.0)).outline_color(p.accent))
                        .child(icon_view(icon, 20.0, p.text_2).stroke_current())
                        .child(text(label).text_size(px(11.0)))
                        .child(network.then(|| {
                            when(
                                move || requests.get() > 0,
                                move || {
                                    view()
                                        .absolute()
                                        .top(px(4.0))
                                        .right(px(7.0))
                                        .min_w(px(16.0))
                                        .h(px(16.0))
                                        .px(px(4.0))
                                        .items_center()
                                        .justify_center()
                                        .rounded_full()
                                        .bg(p.red)
                                        .child(
                                            text(move || requests.get().to_string())
                                                .text_size(px(10.0))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(p.on_red),
                                        )
                                },
                            )
                        })),
                )
            },
        );
        let status = computed(move || {
            self.state.with(|s| {
                #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
                if s.web["offline"] == true {
                    return ("离线", p.red);
                }
                if s.network_paused {
                    ("暂停", p.amber)
                } else if devices_v3::host_ready(s) {
                    ("在线", p.green)
                } else {
                    ("离线", p.red)
                }
            })
        });
        view()
            .flex_col()
            .flex_shrink_0()
            .w(px(ui_kit::RAIL_WIDTH))
            .min_h(px(0.0))
            .bg(p.bg_rail)
            .border_r_1()
            .border_color(p.border)
            .py(px(12.0))
            .px(px(6.0))
            .gap(px(4.0))
            .child(scroll().min_h(px(0.0)).flex_1().child(rail))
            .child(
                view()
                    .self_center()
                    .flex_shrink_0()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .px(px(6.0))
                    .py(px(3.0))
                    .rounded(px(12.0))
                    .bg(p.bg_card)
                    .border_1()
                    .border_color(p.border)
                    .child(
                        view()
                            .size(px(7.0))
                            .rounded_full()
                            .bg(move || status.get().1),
                    )
                    .child(
                        text(move || status.get().0)
                            .text_size(px(10.5))
                            .text_color(p.text_2),
                    ),
            )
    }

    #[cfg(any(
        target_os = "android",
        test,
        all(target_arch = "wasm32", feature = "web-host")
    ))]
    fn compact_navigation(self, p: UiPalette) -> View {
        let has_extra =
            computed(move || self.dev_lens_enabled.get() || self.mesh_lens_enabled.get());
        view().child(when(
            move || has_extra.get(),
            move || {
                let daily_sel =
                    computed(move || self.route.with(Route::root) == Route::Devices);
                let dev_sel = computed(move || self.route.with(Route::root) == Route::Dev);
                let mesh_sel = computed(move || self.route.with(Route::root) == Route::Mesh);
                let tab_btn = move |label: &'static str,
                                    icon: UiIcon,
                                    selected: Memo<bool>,
                                    target: Route| {
                    button()
                        .accessibility_label(Some(SharedString::from(label)))
                        .selected(selected)
                        .on_press(move || self.navigate(target.clone()))
                        .flex_1()
                        .min_w(px(0.0))
                        .h(px(ui_kit::touch_height(true, 0.0)))
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .text_color(move || if selected.get() { p.accent } else { p.text_2 })
                        .style_when(selected, |style| style.bg(p.accent_soft))
                        .child(icon_view(icon, 19.0, p.text_2).stroke_current())
                        .child(text(label).text_size(px(11.0)))
                };
                view()
                    .flex_row()
                    .flex_shrink_0()
                    .bg(p.bg_rail)
                    .border_t_1()
                    .border_color(p.border)
                    .child(tab_btn("日常", UiIcon::Devices, daily_sel, Route::Devices))
                    .child(when(
                        move || self.dev_lens_enabled.get(),
                        move || tab_btn("开发", UiIcon::Terminal, dev_sel, Route::Dev),
                    ))
                    .child(when(
                        move || self.mesh_lens_enabled.get(),
                        move || tab_btn("私网", UiIcon::Network, mesh_sel, Route::Mesh),
                    ))
            },
        ))
    }

    fn workbench(self) -> AnyElement {
        self.watch_stream_issues();
        self.watch_daily_card_ghosts();
        dynamic(move || {
            let p = self.palette();
            match self.skin() {
                theme_v4::PlatformSkin::FluentWin11 => {
                    return shell_win11_v4::render_screen(self, p);
                }
                theme_v4::PlatformSkin::Material3Android => {
                    return shell_android_v4::render_screen(self, p);
                }
                theme_v4::PlatformSkin::AppleDesktop => {}
            }
            let never_gallery = computed(|| false);
            #[cfg(target_os = "android")]
            let compact =
                computed(move || ui_kit::compact_android(true, self.devices_home.width.get()));
            #[cfg(all(target_arch = "wasm32", feature = "web-host"))]
            let compact = computed(move || self.devices_home.width.get() < 600.0);
            #[cfg(not(any(
                target_os = "android",
                all(target_arch = "wasm32", feature = "web-host")
            )))]
            let compact = computed(move || false);

            let body = view()
                .flex_col()
                .flex_1()
                .min_w(px(0.0))
                .min_h(px(0.0))
                .bg(p.bg_canvas)
                .child(self.unified_titlebar(never_gallery, p))
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .min_h(px(0.0))
                        .overflow_hidden()
                        .child(dynamic(move || self.route_page(self.route.get(), p))),
                )
                .child(when(self.developer_debug, move || diagnostics::strip(self)));

            view()
                .relative()
                .flex_col()
                .flex_1()
                .min_h(px(0.0))
                .bg(p.bg_canvas)
                .child(body)
                .child(when(
                    move || {
                        compact.get() && (self.dev_lens_enabled.get() || self.mesh_lens_enabled.get())
                    },
                    move || self.adaptive_mobile_tabbar(p),
                ))
                .child(shell_overlays_v4::render_live_pill(self, p))
                .child(self.floating_toast(p))
                .child(self.global_privacy_layer(p))
                .child(dynamic(move || {
                    self.overlay
                        .get()
                        .map(|overlay| self.overlay_view(overlay, p))
                }))
                .into_element()
        })
        .into_element()
    }

    pub(crate) fn floating_toast(self, p: UiPalette) -> AnyElement {
        let active_text = computed(move || {
            let toast = self.toast_message.get();
            if let Some(msg) = toast.filter(|m| !m.trim().is_empty()) {
                return Some(msg);
            }
            let local = self.message.get();
            if !local.trim().is_empty() {
                return Some(sanitize_diagnostic_text(&local));
            }
            None
        });
        let lift_above_live_pill = computed(move || crate::shell_overlays_v4::live_pill_active(self));
        dynamic(move || {
            active_text.with(Option::is_some).then(|| {
                let bottom_offset = if lift_above_live_pill.get() {
                    px(82.0)
                } else {
                    px(18.0)
                };
                view()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom(bottom_offset)
                    .items_center()
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .px(px(14.0))
                            .py(px(8.0))
                            .rounded_full()
                            .bg(p.terminal_bg)
                            .border_1()
                            .border_color(p.terminal_border)
                            .shadow([nsh_core::BoxShadow {
                                offset_y: px(8.0),
                                blur: px(24.0),
                                color: Color::rgba(0, 0, 0, 52),
                                ..nsh_core::BoxShadow::default()
                            }])
                            .child(
                                text(move || active_text.get().unwrap_or_default())
                                    .text_size(px(12.5))
                                    .text_color(p.terminal_text),
                            )
                            .child(dynamic(move || {
                                let has_toast = self
                                    .toast_message
                                    .get()
                                    .is_some_and(|m| !m.trim().is_empty());
                                if !has_toast {
                                    return None;
                                }
                                self.toast_undo.get().map(|(service, prev_enabled)| {
                                    button()
                                        .accessibility_label(Some(SharedString::from("撤销隐藏卡片")))
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(6.0))
                                        .bg(Color::TRANSPARENT)
                                        .hover(|s| s.bg(Color::rgba(255, 255, 255, 24)))
                                        .on_press(move || {
                                            self.undo_hide_daily_card(service, prev_enabled);
                                        })
                                        .child(
                                            text("撤销")
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.accent),
                                        )
                                })
                            }))
                            .child(
                                button()
                                    .accessibility_label(Some(SharedString::from("关闭提示")))
                                    .px(px(4.0))
                                    .bg(Color::TRANSPARENT)
                                    .on_press(move || {
                                        self.clear_toast();
                                        self.message.set(String::new());
                                    })
                                    .child(text("×").text_size(px(13.0)).text_color(p.terminal_muted)),
                            ),
                    )
            })
        })
        .into_element()
    }

    pub(crate) fn global_privacy_layer(self, p: UiPalette) -> AnyElement {
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        {
            let active_viewer = computed(move || {
                // Desktop Win11 and Apple shells already render the authoritative active-viewer
                // red disconnect pill in their titlebars at every window width. Android has no
                // desktop titlebar pill, so show this floating privacy pill whenever viewed.
                if self.skin() != theme_v4::PlatformSkin::Material3Android {
                    return None;
                }
                self.state.with(|s| {
                    s.desktop_stream
                        .host_active_viewer()
                        .map(|peer| peer_label(&s.devices, peer))
                })
            });
            when(
                move || active_viewer.with(Option::is_some),
                move || {
                    view()
                        .absolute()
                        .top_0()
                        .pt_safe_area()
                        .left_0()
                        .right_0()
                        .items_center()
                        .child(
                            view()
                                .mt(px(8.0))
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .px(px(12.0))
                                .py(px(5.0))
                                .rounded_full()
                                .bg(p.terminal_bg)
                                .border_1()
                                .border_color(p.terminal_border)
                                .child(view().size(px(7.0)).rounded_full().bg(p.red))
                                .child(
                                    text(move || {
                                        format!(
                                            "{} 正在查看你的屏幕",
                                            active_viewer.get().unwrap_or_default()
                                        )
                                    })
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.terminal_text),
                                )
                                .child(
                                    button()
                                        .min_h(px(32.0))
                                        .px(px(10.0))
                                        .py(px(2.0))
                                        .rounded_full()
                                        .bg(p.red)
                                        .items_center()
                                        .justify_center()
                                        .on_press(move || {
                                            self.send(Action::DesktopStream(
                                                desktop_stream::Action::DisconnectViewer,
                                            ));
                                            self.show_toast("已断开远端桌面观看会话".into());
                                        })
                                        .child(
                                            text("断开")
                                                .text_size(px(11.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(p.on_red),
                                        ),
                                ),
                        )
                },
            )
            .into_element()
        }
        #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
        {
            let _ = p;
            view().into_element()
        }
    }

    fn unified_titlebar(self, in_onboarding: Memo<bool>, p: UiPalette) -> View {
        let requests = computed(move || self.state.with(|s| s.requests.len()));
        let top_title = computed(move || match self.route.with(Route::root) {
            Route::Dev => "远程开发",
            Route::Mesh => "虚拟私网",
            _ => "我的设备",
        });

        let status_info = computed(move || {
            if in_onboarding.get() {
                return self.state.with(|s| {
                    if matches!(s.stage, Stage::Removed) {
                        (
                            "已离开或被移出网络".to_owned(),
                            p.amber,
                            false,
                            diag_slots::DiagStepTone::Amber,
                        )
                    } else {
                        (
                            "仅本机".to_owned(),
                            p.dot_offline,
                            false,
                            diag_slots::DiagStepTone::Muted,
                        )
                    }
                });
            }
            let health = diag_slots::evaluate_topbar_health(self);
            if !health.has_blocking_fault {
                #[cfg(any(windows, test, not(feature = "host-runtime")))]
                if let Some(name) = self.state.with(|s| {
                    s.desktop_input
                        .status()
                        .controlling
                        .map(|target| peer_label(&s.devices, &target.to_string()))
                }) {
                    return (
                        format!("正在跨屏 · {name}"),
                        p.accent,
                        false,
                        diag_slots::DiagStepTone::BlueInfo,
                    );
                }
            }
            let dot_color = match health.tone {
                diag_slots::DiagStepTone::Green => p.green,
                diag_slots::DiagStepTone::BlueInfo => p.accent,
                diag_slots::DiagStepTone::Amber => p.amber,
                diag_slots::DiagStepTone::Red => p.red,
                diag_slots::DiagStepTone::Muted => p.dot_offline,
            };
            (
                health.pill_label,
                dot_color,
                health.has_blocking_fault,
                health.tone,
            )
        });

        let status_slot = dynamic(move || {
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            {
                let active_stream_viewer = self.state.with(|s| {
                    s.desktop_stream
                        .host_active_viewer()
                        .map(|peer| peer_label(&s.devices, peer))
                });
                if let Some(peer_name) = active_stream_viewer {
                    return view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .px(px(10.0))
                        .py(px(4.0))
                        .rounded_full()
                        .bg(p.terminal_bg)
                        .border_1()
                        .border_color(p.terminal_border)
                        .child(view().size(px(7.0)).rounded_full().bg(p.red))
                        .child(
                            text(format!("{peer_name} 正在查看屏幕"))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.terminal_text),
                        )
                        .child(
                            button()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded_full()
                                .bg(p.red)
                                .on_press(move || {
                                    self.send(Action::DesktopStream(
                                        desktop_stream::Action::DisconnectViewer,
                                    ));
                                    self.show_toast("已断开远端桌面观看会话".into());
                                })
                                .child(
                                    text("断开")
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.on_red),
                                ),
                        )
                        .into_element();
                }
            }

            let (label, dot_color, is_fault, tone) = status_info.get();
            let (pill_bg, pill_border, pill_text) = if is_fault {
                match tone {
                    diag_slots::DiagStepTone::Red => (p.red_soft, p.red_border, p.red),
                    _ => (p.amber_soft, p.amber_border, p.amber),
                }
            } else {
                (p.bg_subtle, p.border, p.text_2)
            };
            button()
                .accessibility_label(Some(SharedString::from("状态与快捷控制")))
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .px(px(10.0))
                .py(px(4.0))
                .rounded_full()
                .bg(pill_bg)
                .border_1()
                .border_color(pill_border)
                .on_press(move || {
                    if is_fault {
                        self.open_diag(None);
                    } else if self.overlay.get_untracked() == Some(Overlay::StatusPopover) {
                        self.overlay.set(None);
                    } else {
                        self.overlay.set(Some(Overlay::StatusPopover));
                    }
                })
                .child(view().size(px(7.0)).rounded_full().bg(dot_color))
                .child(
                    text(label)
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(pill_text),
                )
                .into_element()
        });

        let hidden_cards_pill = dynamic(move || {
            if in_onboarding.get() || self.route.with(Route::root) != Route::Devices {
                return None;
            }
            let hidden_count = self.hidden_daily_cards_count();
            if hidden_count == 0 {
                return None;
            }
            let compact_pill = self.devices_home.width.get() < 560.0;
            let pill_text = if compact_pill {
                format!("隐 {hidden_count}")
            } else {
                format!("已隐藏 {hidden_count} 项")
            };
            Some(
                button()
                    .accessibility_label(Some(SharedString::from("管理已隐藏的首页协作卡片")))
                    .flex_row()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(5.0))
                    .px(px(if compact_pill { 8.0 } else { 10.0 }))
                    .py(px(4.0))
                    .rounded_full()
                    .bg(p.bg_subtle)
                    .border_1()
                    .border_color(p.border)
                    .hover(|s| s.bg(p.bg_hover))
                    .on_press(move || {
                        self.overlay.set(Some(Overlay::DailyCardsCustomize));
                    })
                    .child(
                        text(pill_text)
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text_2),
                    ),
            )
        });

        let lens_switcher = dynamic(move || {
            if in_onboarding.get() {
                return view().into_element();
            }
            let show_dev = self.dev_lens_enabled.get();
            let show_mesh = self.mesh_lens_enabled.get();
            if !show_dev && !show_mesh {
                return view().into_element();
            }
            let mut seg = view()
                .flex_row()
                .items_center()
                .gap(px(2.0))
                .p(px(3.0))
                .rounded_full()
                .bg(p.bg_subtle)
                .border_1()
                .border_color(p.border);

            let mut lenses: Vec<(&'static str, Route)> = vec![("日常", Route::Devices)];
            if show_dev {
                lenses.push(("开发", Route::Dev));
            }
            if show_mesh {
                lenses.push(("私网", Route::Mesh));
            }
            for (label, target) in lenses {
                let target_sel = target.clone();
                let active = computed(move || self.route.with(Route::root) == target_sel);
                let dest = target.clone();
                seg = seg.child(
                    button()
                        .accessibility_label(Some(SharedString::from(label)))
                        .selected(active)
                        .px(px(14.0))
                        .py(px(4.0))
                        .rounded_full()
                        .bg(move || if active.get() { p.bg_card } else { Color::TRANSPARENT })
                        .border_1()
                        .border_color(move || {
                            if active.get() {
                                p.border
                            } else {
                                Color::TRANSPARENT
                            }
                        })
                        .on_press(move || self.navigate(dest.clone()))
                        .child(
                            text(label)
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(move || if active.get() { p.text_1 } else { p.text_2 }),
                        ),
                );
            }
            seg.into_element()
        });

        let right_actions = view()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(when(
                move || !in_onboarding.get(),
                move || {
                    button()
                        .accessibility_label(Some(SharedString::from("添加设备")))
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .h(px(30.0))
                        .px(px(11.0))
                        .rounded_full()
                        .bg(p.accent_soft)
                        .border_1()
                        .border_color(p.accent_border)
                        .on_press(move || {
                            self.overlay.set(Some(Overlay::AddDevice(AddDeviceSheetPage::Root)));
                            let can_invite = self.state.with_untracked(|s| {
                                s.administrator
                                    && !matches!(
                                        s.service_access_tier,
                                        Some(miocube_types::host_ipc::LocalApiAccessTier::ReadOnly)
                                    )
                            });
                            if can_invite {
                                self.send(Action::Invite);
                            }
                        })
                        .child(
                            text(move || {
                                let n = requests.get();
                                if n > 0 {
                                    format!("+ 添加设备 ({n})")
                                } else {
                                    "+ 添加设备".to_owned()
                                }
                            })
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.accent),
                        )
                },
            ))
            .child(
                button()
                    .accessibility_label(Some(SharedString::from("设置")))
                    .size(px(30.0))
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(p.bg_subtle)
                    .border_1()
                    .border_color(p.border)
                    .hover(|s| s.bg(p.bg_hover))
                    .on_press(move || {
                        self.overlay.set(Some(Overlay::Settings(SettingsSheetPage::Root)));
                    })
                    .child(icon_view(UiIcon::Settings, 15.0, p.text_2)),
            );

        #[cfg(windows)]
        let right_actions = right_actions.child(view().w(px(138.0)).h(px(1.0)));

        #[cfg(all(target_os = "linux", feature = "linux-gui"))]
        let right_actions = right_actions.child(
            view()
                .flex_row()
                .items_center()
                .ml(px(6.0))
                .pl(px(6.0))
                .border_l_1()
                .border_color(p.border)
                .gap(px(2.0))
                .child(
                    view()
                        .window_control(nsh_core::desktop::WindowControl::Minimize)
                        .size(px(30.0))
                        .items_center()
                        .justify_center()
                        .rounded(px(6.0))
                        .hover(|s| s.bg(p.bg_hover))
                        .child(text("—").text_size(px(11.0)).text_color(p.text_2)),
                )
                .child(
                    view()
                        .window_control(nsh_core::desktop::WindowControl::Maximize)
                        .size(px(30.0))
                        .items_center()
                        .justify_center()
                        .rounded(px(6.0))
                        .hover(|s| s.bg(p.bg_hover))
                        .child(text("□").text_size(px(12.0)).text_color(p.text_2)),
                )
                .child(
                    button()
                        .accessibility_label(Some(SharedString::from("关闭窗口")))
                        .size(px(30.0))
                        .items_center()
                        .justify_center()
                        .rounded(px(6.0))
                        .bg(Color::TRANSPARENT)
                        .hover(|s| s.bg(p.red_soft))
                        .on_press(move || self.close_interface())
                        .child(text("✕").text_size(px(12.0)).text_color(p.text_2)),
                ),
        );

        view()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .h(px(52.0))
            .px(px(18.0))
            .gap(px(10.0))
            .bg(p.bg_card)
            .border_b_1()
            .border_color(p.border)
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .min_w(px(0.0))
                    .gap(px(8.0))
                    .child(
                        text(move || top_title.get())
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text_1)
                            .truncate(),
                    )
                    .child(status_slot)
                    .child(hidden_cards_pill),
            )
            .child(
                view()
                    .flex_1()
                    .h_full()
                    .window_drag(true)
                    .items_center()
                    .justify_center()
                    .child(lens_switcher),
            )
            .child(right_actions)
    }

    fn adaptive_mobile_tabbar(self, p: UiPalette) -> View {
        let mut bar = view()
            .flex_row()
            .flex_shrink_0()
            .bg(p.bg_card)
            .border_t_1()
            .border_color(p.border);
        let mut items: Vec<(&'static str, UiIcon, Route)> =
            vec![("日常", UiIcon::Devices, Route::Devices)];
        if self.dev_lens_enabled.get_untracked() {
            items.push(("开发", UiIcon::Terminal, Route::Dev));
        }
        if self.mesh_lens_enabled.get_untracked() {
            items.push(("私网", UiIcon::Network, Route::Mesh));
        }
        for (label, icon, route) in items {
            let target = route.clone();
            let selected = computed(move || self.route.with(Route::root) == target);
            bar = bar.child(
                button()
                    .accessibility_label(Some(SharedString::from(label)))
                    .selected(selected)
                    .on_press(move || self.navigate(route.clone()))
                    .flex_1()
                    .min_w(px(0.0))
                    .h(px(ui_kit::touch_height(true, 0.0)))
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .text_color(move || if selected.get() { p.accent } else { p.text_2 })
                    .child(icon_view(icon, 19.0, p.text_2).stroke_current())
                    .child(text(label).text_size(px(11.0))),
            );
        }
        bar
    }

    fn live_activity_and_toast(self, p: UiPalette) -> View {
        view()
            .flex_col()
            .items_center()
            .gap(px(6.0))
            .child(dynamic(move || {
                #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
                let active_files = self.state.with(|s| s.files.active_transfer_count());
                #[cfg(not(any(
                    windows,
                    target_os = "android",
                    test,
                    not(feature = "host-runtime")
                )))]
                let active_files = 0usize;

                #[cfg(any(windows, test, not(feature = "host-runtime")))]
                let viewing_peer = self.state.with(|s| {
                    s.desktop_stream
                        .viewing_peer()
                        .map(|id| peer_label(&s.devices, id))
                });
                #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
                let viewing_peer: Option<String> = None;

                if active_files == 0 && viewing_peer.is_none() {
                    return None;
                }

                let mut pill = view()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .mb(px(8.0))
                    .px(px(14.0))
                    .py(px(7.0))
                    .rounded_full()
                    .bg(p.terminal_bg)
                    .border_1()
                    .border_color(p.terminal_border);

                if let Some(peer_name) = viewing_peer {
                    pill = pill.child(
                        button()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .bg(Color::TRANSPARENT)
                            .on_press(move || {
                                #[cfg(any(windows, test, not(feature = "host-runtime")))]
                                self.navigate(Route::Stream);
                            })
                            .child(view().size(px(7.0)).rounded_full().bg(p.green))
                            .child(
                                text(if self.skin() == theme_v4::PlatformSkin::Material3Android {
                                    format!("正在观看 {peer_name}")
                                } else {
                                    format!("正在观看 {peer_name} ›")
                                })
                                    .text_size(px(12.0))
                                    .text_color(p.terminal_text),
                            ),
                    );
                }
                if active_files > 0 {
                    pill = pill.child(
                        button()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .bg(Color::TRANSPARENT)
                            .on_press(move || {
                                #[cfg(any(
                                    windows,
                                    target_os = "android",
                                    test,
                                    not(feature = "host-runtime")
                                ))]
                                self.open_files(None);
                            })
                            .child(view().size(px(7.0)).rounded_full().bg(p.accent))
                            .child(
                                text(if self.skin() == theme_v4::PlatformSkin::Material3Android {
                                    format!("{active_files} 个文件传输中")
                                } else {
                                    format!("{active_files} 个文件传输中 ›")
                                })
                                    .text_size(px(12.0))
                                    .text_color(p.terminal_text),
                            ),
                    );
                }
                Some(pill)
            }))
            .child(dynamic(move || {
                self.toast_message.get().map(|msg| {
                    let undo = self.toast_undo.get();
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .mb(px(10.0))
                        .px(px(14.0))
                        .py(px(7.0))
                        .rounded_full()
                        .bg(p.terminal_bg)
                        .border_1()
                        .border_color(p.terminal_border)
                        .child(text(msg).text_size(px(12.0)).text_color(p.terminal_text))
                        .child(undo.map(|(service, prev_enabled)| {
                            button()
                                .accessibility_label(Some(SharedString::from("撤销隐藏卡片")))
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(6.0))
                                .bg(Color::TRANSPARENT)
                                .hover(|s| s.bg(Color::rgba(255, 255, 255, 24)))
                                .on_press(move || {
                                    self.undo_hide_daily_card(service, prev_enabled);
                                })
                                .child(
                                    text("撤销")
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.accent),
                                )
                        }))
                        .child(
                            button()
                                .bg(Color::TRANSPARENT)
                                .on_press(move || self.clear_toast())
                                .child(text("✕").text_size(px(11.0)).text_color(p.text_3)),
                        )
                })
            }))
    }

    #[cfg(not(all(target_arch = "wasm32", feature = "web-host")))]
    pub(crate) fn route_page(self, route: Route, p: UiPalette) -> AnyElement {
        match route {
            Route::Devices => daily_lens_v4::render(self, p),
            Route::LocalHost => match self.skin() {
                theme_v4::PlatformSkin::FluentWin11 => {
                    shell_win11_v4::render_local_host_page(self, p)
                }
                theme_v4::PlatformSkin::Material3Android => {
                    shell_android_v4::render_local_host_page(self, p)
                }
                theme_v4::PlatformSkin::AppleDesktop => daily_lens_v4::render(self, p),
            },
            Route::Dev => match self.skin() {
                theme_v4::PlatformSkin::Material3Android => dev_android_v4::render(self),
                theme_v4::PlatformSkin::FluentWin11 | theme_v4::PlatformSkin::AppleDesktop => {
                    dev_lens_v4::render(self, p)
                }
            },
            Route::Mesh => mesh_lens_v4::render(self, p),
            Route::SettingsPage(page) => match self.skin() {
                theme_v4::PlatformSkin::FluentWin11 => {
                    settings_win11_v4::render_page(self, page, p)
                }
                theme_v4::PlatformSkin::Material3Android => {
                    settings_android_v4::render_page(self, page, p)
                }
                theme_v4::PlatformSkin::AppleDesktop => settings_sheet_v4::render(self, page, p),
            },
            Route::Device(id) => device_detail_v3::device_detail_view(
                self.state,
                id,
                device_detail_v3::DeviceDetailMode::Member,
                self.detail_tab,
                device_detail_v3::DeviceDetailCallbacks {
                    actions: self.device_actions(),
                    developer_debug: self.developer_debug,
                    service_tools: Rc::new(move || self.service_tools(p)),
                    notifications: Rc::new(move |id| self.notification_device(id, p)),
                    back: Rc::new(move || self.navigate(Route::Devices)),
                    files: Rc::new(move |_id, mode| {
                        #[cfg(any(
                            windows,
                            target_os = "android",
                            test,
                            not(feature = "host-runtime")
                        ))]
                        if matches!(mode, device_detail_v3::DeviceDetailMode::Member) {
                            return shares::peer_files_view(self, _id);
                        }
                        let _ = mode;
                        ui_kit::empty_state("文件不可用", "此会话未提供文件工作台。", p)
                            .into_element()
                    }),
                    diagnostics: Rc::new(move |_| diagnostics::diagnostics_panel(self)),
                    links: Rc::new(move |_id| {
                        #[cfg(any(
                            windows,
                            target_os = "android",
                            test,
                            not(feature = "host-runtime")
                        ))]
                        return links::peer_links_view(self, _id.to_owned());
                        #[cfg(not(any(
                            windows,
                            target_os = "android",
                            test,
                            not(feature = "host-runtime")
                        )))]
                        ui_kit::empty_state("链路信息不可用", "此宿主未提供链路探测。", p)
                            .into_element()
                    }),
                },
                p,
            ),
            Route::Cross => self.scrolling_page(cross_v3::render(self, self.cross_tab)),
            Route::Network => self.scrolling_page(network_v3::network_view(
                self.state,
                self.network_tab,
                move |action| self.send(action),
                QR,
                p,
            )),
            Route::Settings => self.scrolling_page(self.settings()),
            Route::Diagnostics => {
                self.subpage(Route::Settings, diagnostics::diagnostics_panel(self), p)
            }
            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            Route::Files(peer) => {
                let panel = match peer {
                    Some(peer) => shares::peer_files_view(self, peer),
                    None => shares::panel(self),
                };
                self.subpage(Route::Devices, panel, p)
            }
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            Route::Stream => self.subpage(Route::Devices, self.desktop_stream.render(self), p),
            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            Route::Links => self.subpage(Route::Settings, self.links.render(self), p),
        }
    }

    fn service_tools(self, p: UiPalette) -> View {
        let tools = view().flex_row().flex_wrap().gap_2().text_color(p.text_2);
        #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
        let tools = tools.child(ui_kit::action_button_sm(
            "全部传输任务",
            ButtonVariant::Secondary,
            p,
            move || self.open_files(None),
        ));
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        let tools = tools.child(ui_kit::action_button_sm(
            "观看与串流设置",
            ButtonVariant::Secondary,
            p,
            move || self.navigate(Route::Stream),
        ));
        tools
    }

    fn subpage(self, parent: Route, body: AnyElement, p: UiPalette) -> AnyElement {
        let label = if parent == Route::Settings {
            "← 返回设置"
        } else {
            "← 返回全部设备"
        };
        let is_android = self.skin() == theme_v4::PlatformSkin::Material3Android;
        let header = view()
            .bg(p.bg_card)
            .when(is_android, |v| v.pt_safe_area())
            .child(
                view().px(px(24.0)).pt(px(8.0)).child(
                    ui_kit::link_button(label, p.accent, p, move || self.navigate(parent.clone()))
                        .self_start(),
                ),
            );
        view()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .child(header)
            .child(self.scrolling_page(body))
            .into_element()
    }

    fn scrolling_page(self, body: AnyElement) -> AnyElement {
        scroll()
            .flex_1()
            .min_h(px(0.0))
            .child(
                view()
                    .px(move || {
                        px(if self.devices_home.width.get() < 780.0 {
                            14.0
                        } else {
                            28.0
                        })
                    })
                    .py(px(18.0))
                    .child(body),
            )
            .into_element()
    }

    pub(crate) fn overlay_view(self, overlay: Overlay, p: UiPalette) -> AnyElement {
        let close = move || self.close_overlay();
        match overlay {
            Overlay::Notifications => self.notification_drawer(p),
            Overlay::AddOrShare | Overlay::Invite => {
                shell_overlays_v4::render_add_device_sheet(self, AddDeviceSheetPage::Root, QR, p)
            }
            Overlay::StatusPopover => shell_overlays_v4::render_status_popover(self, p),
            Overlay::Diag => shell_overlays_v4::render_diag_sheet(self, p),
            Overlay::Settings(page) => settings_sheet_v4::render(self, page, p),
            Overlay::AddDevice(page) => shell_overlays_v4::render_add_device_sheet(self, page, QR, p),
            Overlay::DeskMat => daily_sheets_v4::render_desk_mat_sheet(self, p),
            Overlay::RemoteDesktopOpts => daily_sheets_v4::render_remote_desktop_sheet(self, p),
            Overlay::ClipboardOpts => daily_sheets_v4::render_clip_sheet(self, p),
            Overlay::NotifOpts(page) => daily_sheets_v4::render_notif_sheet(self, page, p),
            Overlay::FilesOpts => daily_sheets_v4::render_files_sheet(self, p),
            Overlay::DailyCardsCustomize => {
                daily_sheets_v4::render_daily_cards_customize_sheet(self, p)
            }
            Overlay::ConfirmHideDailyCard { service, reason } => {
                daily_sheets_v4::render_confirm_hide_sheet(self, service, reason, p)
            }
            Overlay::DeviceSheet { id, governance } => match self.skin() {
                theme_v4::PlatformSkin::Material3Android => {
                    sheet_android_v4::render_device_bottom_sheet(self, id, governance, p)
                }
                theme_v4::PlatformSkin::FluentWin11 => {
                    let target_subpage = if governance {
                        InspectorSubpage::Governance
                    } else {
                        InspectorSubpage::Main
                    };
                    let peer_id = id;
                    effect(move || {
                        let pid = peer_id.clone();
                        element::batch(|| {
                            if self
                                .overlay
                                .with_untracked(|o| matches!(o, Some(Overlay::DeviceSheet { .. })))
                            {
                                self.close_overlay();
                            }
                            if self.route.with_untracked(|r| *r != Route::Devices) {
                                self.navigate(Route::Devices);
                            }
                            self.inspector_subpage.set(target_subpage);
                            self.selected_inspector_peer.set(Some(pid));
                        });
                    });
                    view().into_element()
                }
                theme_v4::PlatformSkin::AppleDesktop => {
                    daily_sheets_v4::render_device_sheet(self, id, governance, p)
                }
            },
            Overlay::SendFile { peer } => daily_sheets_v4::render_send_file_sheet(self, peer, p),
            Overlay::DevNewTerminal { peer } => dev_lens_v4::render_new_terminal_sheet(self, peer, p),
            Overlay::DevKillTmux { peer, workspace } => {
                dev_lens_v4::render_kill_tmux_sheet(self, peer, workspace, p)
            }
            Overlay::DevAddForward => dev_lens_v4::render_add_forward_sheet(self, p),
            Overlay::DevAddServe => dev_lens_v4::render_add_serve_sheet(self, p),
            Overlay::MeshNetConfig => mesh_lens_v4::render_net_config_sheet(self, p),
            Overlay::MeshPublishSubnet => mesh_lens_v4::render_publish_subnet_sheet(self, p),
            Overlay::MeshCalc4via6 => mesh_lens_v4::render_calc_4via6_sheet(self, p),
            Overlay::MeshAddRule => mesh_lens_v4::render_add_rule_sheet(self, p),
            Overlay::AlreadyJoined => {
                let open_backup = move || match self.skin() {
                    theme_v4::PlatformSkin::FluentWin11
                    | theme_v4::PlatformSkin::Material3Android => {
                        self.close_overlay();
                        self.navigate(Route::SettingsPage(SettingsSheetPage::Backup));
                    }
                    theme_v4::PlatformSkin::AppleDesktop => {
                        self.overlay
                            .set(Some(Overlay::Settings(SettingsSheetPage::Backup)));
                    }
                };
                match self.skin() {
                    theme_v4::PlatformSkin::FluentWin11 => ui_kit::fluent_content_dialog(
                        &p,
                        "本机已在私有网中",
                        inline_note(
                            "本机已加入一个私有网，不能直接使用其他网络的邀请。请先在网络设置中确认是否需要退出当前私有网。",
                            ui_kit::Tone::Neutral,
                            p,
                        )
                        .into_element(),
                        view()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .gap(px(8.0))
                            .child(action_button("关闭", ButtonVariant::Secondary, true, close, p))
                            .child(action_button(
                                "安全与恢复",
                                ButtonVariant::Primary,
                                true,
                                open_backup,
                                p,
                            ))
                            .into_element(),
                        close,
                    ),
                    theme_v4::PlatformSkin::Material3Android => ui_kit::m3_bottom_sheet(
                        &p,
                        Some("本机已在私有网中".to_owned()),
                        view()
                            .flex_col()
                            .gap(px(12.0))
                            .child(inline_note(
                                "本机已加入一个私有网，不能直接使用其他网络的邀请。请先在网络设置中确认是否需要退出当前私有网。",
                                ui_kit::Tone::Neutral,
                                p,
                            ))
                            .child(
                                action_button(
                                    "安全与恢复",
                                    ButtonVariant::Secondary,
                                    true,
                                    open_backup,
                                    p,
                                )
                                .self_start(),
                            )
                            .into_element(),
                        close,
                    ),
                    theme_v4::PlatformSkin::AppleDesktop => {
                        modal_backdrop_card("本机已在私有网中", close, p)
                            .child(inline_note(
                                "本机已加入一个私有网，不能直接使用其他网络的邀请。请先在网络设置中确认是否需要退出当前私有网。",
                                ui_kit::Tone::Neutral,
                                p,
                            ))
                            .child(
                                action_button(
                                    "安全与恢复",
                                    ButtonVariant::Secondary,
                                    true,
                                    open_backup,
                                    p,
                                )
                                .self_start(),
                            )
                            .into_element()
                    }
                }
            }
        }
    }

    fn settings(self) -> AnyElement {
        settings_v3::settings_page(
            self,
            settings_v3::SettingsCallbacks {
                #[cfg(windows)]
                set_close_to_tray: Some(Rc::new(move |enabled| self.set_close_to_tray(enabled))),
                #[cfg(not(windows))]
                set_close_to_tray: None,
                #[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
                close_interface: Some(Rc::new(move || self.close_interface())),
                #[cfg(not(any(windows, all(target_os = "linux", feature = "linux-gui"))))]
                close_interface: None,
                #[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
                quit: Some(Rc::new(move || self.quit())),
                #[cfg(not(any(windows, all(target_os = "linux", feature = "linux-gui"))))]
                quit: None,
                open_logs: Rc::new(move || diagnostics::open_log(self)),
                open_diagnostics: Rc::new(move || self.navigate(Route::Diagnostics)),
                open_safety: Rc::new(move || self.open_network(NetworkTab::Recovery)),
            },
            self.close_to_tray,
            self.netcheck_expanded,
        )
    }

    fn load_preferences(self, store: Option<ui_preferences::UiPreferencesStore>, debug_env: bool) {
        if let Some(store) = store {
            let prefs = store.load();
            self.notifications.preview.set(prefs.notification_preview);
            self.restore_notification_prefs(prefs.notif_allow_dismiss, prefs.notif_allow_reply);
            self.close_to_tray.set(prefs.close_to_tray);
            self.developer_debug.set(prefs.developer_debug || debug_env);
            self.dev_lens_enabled.set(prefs.dev_lens_enabled);
            self.mesh_lens_enabled.set(prefs.mesh_lens_enabled);
            self.mesh_bookmarks.set(prefs.mesh_bookmarks);
            self.mesh_l1_guide_dismissed
                .set(prefs.mesh_l1_guide_dismissed);
            self.preferred_terminal.set(prefs.preferred_terminal);
            self.dev_secondary_launcher
                .set(prefs.dev_secondary_launcher);
            self.dev_web_bookmarks.set(prefs.dev_web_bookmarks);
            self.hidden_daily_cards.set(prefs.hidden_daily_cards);
            self.dismissed_slow_peers.set(prefs.dismissed_slow_peers);
            self.dismissed_capability_faults
                .set(prefs.dismissed_capability_faults);
            let loaded_theme = theme_v4::ThemeConfig {
                appearance: prefs.appearance_mode,
                accent: prefs.accent_preset,
                use_dynamic_system_accent: prefs.use_dynamic_system_accent,
            };
            self.theme_config.set(loaded_theme);
            let (dark, palette) = loaded_theme.resolve_palette(
                self.skin(),
                self.system_dark.get_untracked(),
                self.system_accent_rgb.get_untracked(),
            );
            ui_kit::apply_v3_theme_with_palette(dark, palette);
            nsh_core::prelude::set_color_scheme(match loaded_theme.appearance {
                theme_v4::AppearanceMode::System => nsh_core::prelude::Appearance::System,
                theme_v4::AppearanceMode::Light => nsh_core::prelude::Appearance::Light,
                theme_v4::AppearanceMode::Dark => nsh_core::prelude::Appearance::Dark,
            });
            theme_v4::sync_native_window_theme(dark);
            android_bridge::set_system_bar_appearance(dark);
            self.preferences.set(Some(store));
            self.set_muted_until_ms(prefs.notif_muted_until_ms);
            self.sync_hidden_daily_cards_with_snapshot();
        } else {
            self.developer_debug.set(debug_env);
        }
    }

    fn clear_toast(self) {
        self.toast_gen.update(|g| *g = g.wrapping_add(1));
        self.toast_message.set(None);
        self.toast_undo.set(None);
    }

    pub(crate) fn show_toast(self, message: String) {
        let mut toast_seq = 0u64;
        self.toast_gen.update(|g| {
            *g = g.wrapping_add(1);
            toast_seq = *g;
        });
        self.toast_undo.set(None);
        self.toast_message.set(Some(message));
        self.owner.run(|| {
            let _ = element::set_timeout(std::time::Duration::from_secs(5), move || {
                if self.toast_gen.get_untracked() == toast_seq {
                    self.clear_toast();
                }
            });
        });
    }

    fn show_undo_toast(self, message: String, service: node::AclService, prev_enabled: bool) {
        let mut toast_seq = 0u64;
        self.toast_gen.update(|g| {
            *g = g.wrapping_add(1);
            toast_seq = *g;
        });
        self.toast_undo.set(Some((service, prev_enabled)));
        self.toast_message.set(Some(message));
        self.owner.run(|| {
            let _ = element::set_timeout(std::time::Duration::from_secs(4), move || {
                if self.toast_gen.get_untracked() == toast_seq {
                    self.clear_toast();
                }
            });
        });
    }

    pub(crate) fn daily_service_enabled(self, service: node::AclService) -> bool {
        let notif_suspended = self.notifications.suspended.get();
        self.state
            .with(|s| daily_service_enabled_in(s, notif_suspended, service))
    }

    pub(crate) fn daily_service_enabled_untracked(self, service: node::AclService) -> bool {
        let notif_suspended = self.notifications.suspended.get_untracked();
        self.state
            .with_untracked(|s| daily_service_enabled_in(s, notif_suspended, service))
    }

    pub(crate) fn is_daily_card_hidden(self, service: node::AclService) -> bool {
        let pref_hidden = self.hidden_daily_cards.with(|set| set.contains(&service));
        if !pref_hidden {
            return false;
        }
        let pending_disable = self
            .pending_hide_disable
            .with(|set| set.contains(&service));
        pending_disable || !self.daily_service_enabled(service)
    }

    pub(crate) fn hidden_daily_cards_count(self) -> usize {
        daily_cards_for_platform()
            .iter()
            .filter(|&&svc| self.is_daily_card_hidden(svc))
            .count()
    }

    pub(crate) fn set_daily_service_enabled(self, service: node::AclService, enabled: bool) {
        if enabled {
            self.pending_hide_disable.update(|set| {
                set.remove(&service);
            });
            if self.hidden_daily_cards.with_untracked(|s| s.contains(&service)) {
                self.hidden_daily_cards.update(|set| {
                    set.remove(&service);
                });
                if self.preferences.with_untracked(Option::is_some) {
                    let next = self.hidden_daily_cards.get_untracked();
                    self.save_preference(|prefs| prefs.hidden_daily_cards = next);
                }
            }
        }
        match service {
            node::AclService::DesktopInput => {
                #[cfg(any(windows, test, not(feature = "host-runtime")))]
                self.send(Action::DesktopInput(desktop_input::Action::Enable(enabled)));
                #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
                self.send(Action::SetLocalServiceEnabled {
                    service: node::AclService::DesktopInput,
                    enabled,
                });
            }
            node::AclService::DesktopStream => {
                #[cfg(any(windows, test, not(feature = "host-runtime")))]
                self.send(Action::DesktopStream(desktop_stream::Action::HostEnabled(
                    enabled,
                )));
                #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
                self.send(Action::SetLocalServiceEnabled {
                    service: node::AclService::DesktopStream,
                    enabled,
                });
            }
            node::AclService::Clipboard => {
                self.send(Action::ClipboardEnabled(enabled));
            }
            node::AclService::Notifications => {
                if enabled {
                    self.notifications.suspended.set(false);
                    self.send(Action::SetLocalServiceEnabled {
                        service: node::AclService::Notifications,
                        enabled: true,
                    });
                    self.refresh_notifications(None);
                } else {
                    self.suspend_notifications();
                    self.send(Action::SetLocalServiceEnabled {
                        service: node::AclService::Notifications,
                        enabled: false,
                    });
                }
            }
            node::AclService::Files => {
                self.send(Action::SetLocalServiceEnabled {
                    service: node::AclService::Files,
                    enabled,
                });
            }
            other => {
                self.send(Action::SetLocalServiceEnabled {
                    service: other,
                    enabled,
                });
            }
        }
    }

    pub(crate) fn daily_card_active_session_reason(
        self,
        service: node::AclService,
    ) -> Option<&'static str> {
        self.state.with_untracked(|#[allow(unused_variables)] s| match service {
            node::AclService::DesktopInput => {
                #[cfg(any(windows, test, not(feature = "host-runtime")))]
                {
                    let st = s.desktop_input.status();
                    if st.controlling.is_some() || st.controlled_by.is_some() {
                        return Some("当前正在跨屏控制键鼠，停用并隐藏会立即中断本次控制。");
                    }
                }
                None
            }
            node::AclService::DesktopStream => {
                #[cfg(any(windows, test, not(feature = "host-runtime")))]
                if s.desktop_stream.host_active_viewer().is_some() {
                    return Some("其他设备正在观看本机桌面，停用并隐藏会立即断开该观看会话。");
                }
                None
            }
            node::AclService::Files => {
                #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
                if s.files.active_transfer_count() > 0 || s.files.inbound_offer().is_some() {
                    return Some("当前存在进行中或待确认的文件传输，停用并隐藏会停止接收新文件。");
                }
                None
            }
            _ => None,
        })
    }

    pub(crate) fn request_hide_daily_card(self, service: node::AclService) {
        if let Some(reason) = self.daily_card_active_session_reason(service) {
            self.overlay
                .set(Some(Overlay::ConfirmHideDailyCard { service, reason }));
        } else {
            self.hide_daily_card(service);
        }
    }

    pub(crate) fn hide_daily_card(self, service: node::AclService) {
        if !daily_cards_for_platform().contains(&service) {
            return;
        }
        let was_enabled = self.daily_service_enabled_untracked(service);
        if was_enabled {
            self.pending_hide_disable.update(|set| {
                set.insert(service);
            });
            self.set_daily_service_enabled(service, false);
            self.owner.run(|| {
                let _ = element::set_timeout(std::time::Duration::from_secs(8), move || {
                    let mut expired = false;
                    self.pending_hide_disable.update(|set| {
                        expired = set.remove(&service);
                    });
                    if expired {
                        self.sync_hidden_daily_cards_with_snapshot();
                    }
                });
            });
        }
        let mut changed = false;
        self.hidden_daily_cards.update(|set| {
            changed = set.insert(service);
        });
        if changed && self.preferences.with_untracked(Option::is_some) {
            let next = self.hidden_daily_cards.get_untracked();
            self.save_preference(|prefs| prefs.hidden_daily_cards = next);
        }
        let should_close_overlay = matches!(
            self.overlay.get_untracked(),
            Some(
                Overlay::DeskMat
                    | Overlay::RemoteDesktopOpts
                    | Overlay::ClipboardOpts
                    | Overlay::NotifOpts(_)
                    | Overlay::FilesOpts
                    | Overlay::ConfirmHideDailyCard { .. }
            )
        );
        if should_close_overlay {
            self.close_overlay();
        }
        let label = daily_card_label(service);
        self.show_undo_toast(format!("已停用并隐藏「{label}」"), service, was_enabled);
    }

    pub(crate) fn restore_daily_card_fail_closed(self, service: node::AclService) {
        self.pending_hide_disable.update(|set| {
            set.remove(&service);
        });
        let mut changed = false;
        self.hidden_daily_cards.update(|set| {
            changed = set.remove(&service);
        });
        if changed && self.preferences.with_untracked(Option::is_some) {
            let next = self.hidden_daily_cards.get_untracked();
            self.save_preference(|prefs| prefs.hidden_daily_cards = next);
        }
        if self
            .toast_undo
            .with_untracked(|u| u.is_some_and(|(svc, _)| svc == service))
        {
            self.clear_toast();
        }
    }

    fn undo_hide_daily_card(self, service: node::AclService, prev_enabled: bool) {
        self.restore_daily_card_fail_closed(service);
        if prev_enabled {
            self.set_daily_service_enabled(service, true);
        }
        self.clear_toast();
    }

    fn sync_hidden_daily_cards_with_snapshot(self) {
        let pending_now = self.pending_hide_disable.get_untracked();
        if !pending_now.is_empty() {
            let confirmed_off: Vec<node::AclService> = self.state.with_untracked(|s| {
                pending_now
                    .iter()
                    .copied()
                    .filter(|&svc| !daily_service_backend_enabled_in(s, svc))
                    .collect()
            });
            if !confirmed_off.is_empty() {
                self.pending_hide_disable.update(|set| {
                    for svc in &confirmed_off {
                        set.remove(svc);
                    }
                });
            }
        }
        let hidden_now = self.hidden_daily_cards.get_untracked();
        if hidden_now.is_empty() {
            return;
        }
        let still_pending = self.pending_hide_disable.get_untracked();
        let notif_suspended = self.notifications.suspended.get_untracked();
        let re_enabled: Vec<node::AclService> = self.state.with_untracked(|s| {
            hidden_now
                .iter()
                .copied()
                .filter(|svc| !still_pending.contains(svc))
                .filter(|&svc| {
                    if svc == node::AclService::Notifications {
                        daily_service_backend_enabled_in(s, svc)
                            || !notif_suspended
                                && daily_service_enabled_in(s, notif_suspended, svc)
                    } else {
                        daily_service_enabled_in(s, notif_suspended, svc)
                    }
                })
                .collect()
        });
        if re_enabled.is_empty() {
            return;
        }
        if re_enabled.contains(&node::AclService::Notifications) {
            self.notifications.suspended.set(false);
        }
        self.hidden_daily_cards.update(|set| {
            for svc in &re_enabled {
                set.remove(svc);
            }
        });
        if self.preferences.with_untracked(Option::is_some) {
            let next = self.hidden_daily_cards.get_untracked();
            self.save_preference(|prefs| prefs.hidden_daily_cards = next);
        }
    }

    fn watch_daily_card_ghosts(self) {
        effect(move || {
            let notif_suspended = self.notifications.suspended.get();
            let _ = self.state.with(|s| {
                (
                    daily_service_enabled_in(s, notif_suspended, node::AclService::DesktopInput),
                    daily_service_enabled_in(s, notif_suspended, node::AclService::DesktopStream),
                    daily_service_enabled_in(s, notif_suspended, node::AclService::Clipboard),
                    daily_service_enabled_in(s, notif_suspended, node::AclService::Notifications),
                    daily_service_enabled_in(s, notif_suspended, node::AclService::Files),
                )
            });
            self.sync_hidden_daily_cards_with_snapshot();
        });
    }

    fn sync_stream_issue_toast(
        self,
        issue_at: Option<miocube_types::desktop_stream::IssueTime>,
        issue: Option<miocube_types::desktop_stream::StreamIssue>,
    ) {
        if let (Some(at), Some(issue)) = (issue_at, issue)
            && self.last_stream_issue_at.get_untracked() != Some(at)
        {
            self.last_stream_issue_at.set(Some(at));
            self.show_toast(stream_issue_toast_message(issue));
        }
    }

    fn watch_stream_issues(self) {
        effect(move || {
            let (issue_at, issue) = self.state.with(snapshot_stream_issue);
            self.sync_stream_issue_toast(issue_at, issue);
        });
    }

    pub(crate) fn set_dev_lens_enabled(self, enabled: bool) {
        self.dev_lens_enabled.set(enabled);
        if !enabled && self.route.get_untracked() == Route::Dev {
            self.navigate(Route::Devices);
        }
        if self.preferences.with_untracked(Option::is_some) {
            self.save_preference(|prefs| prefs.dev_lens_enabled = enabled);
        }
    }

    pub(crate) fn set_mesh_lens_enabled(self, enabled: bool) {
        self.mesh_lens_enabled.set(enabled);
        if !enabled && self.route.get_untracked() == Route::Mesh {
            self.navigate(Route::Devices);
        }
        if self.preferences.with_untracked(Option::is_some) {
            self.save_preference(|prefs| prefs.mesh_lens_enabled = enabled);
        }
    }

    pub(crate) fn jump_to_mesh_rules(self, provider: Option<miocube_types::VerifyingKeyId>) {
        if !self.mesh_lens_enabled.get_untracked() {
            self.set_mesh_lens_enabled(true);
        }
        self.close_overlay();
        self.mesh_rules_open_request.set(Some(provider));
        self.navigate(Route::Mesh);
    }

    pub(crate) fn save_mesh_bookmarks(self, bookmarks: Vec<ui_preferences::MeshSiteBookmark>) {
        self.mesh_bookmarks.set(bookmarks.clone());
        if self.preferences.with_untracked(Option::is_some) {
            self.save_preference(|prefs| prefs.mesh_bookmarks = bookmarks);
        }
    }

    pub(crate) fn set_mesh_l1_guide_dismissed(self, dismissed: bool) {
        self.mesh_l1_guide_dismissed.set(dismissed);
        if self.preferences.with_untracked(Option::is_some) {
            self.save_preference(|prefs| prefs.mesh_l1_guide_dismissed = dismissed);
        }
    }

    fn set_preferred_terminal(self, app: String) {
        self.preferred_terminal.set(app.clone());
        if self.preferences.with_untracked(Option::is_some) {
            self.save_preference(|prefs| prefs.preferred_terminal = app);
        }
        self.show_toast("已更新首选终端应用".into());
    }

    #[allow(dead_code)]
    pub(crate) fn set_dev_secondary_launcher(
        self,
        launcher: ui_preferences::DevSecondaryLauncher,
    ) {
        self.dev_secondary_launcher.set(launcher.clone());
        if self.preferences.with_untracked(Option::is_some) {
            self.save_preference(|prefs| prefs.dev_secondary_launcher = launcher);
        }
    }

    #[allow(dead_code)]
    pub(crate) fn save_dev_web_bookmarks(
        self,
        bookmarks: Vec<ui_preferences::DevWebBookmark>,
    ) {
        self.dev_web_bookmarks.set(bookmarks.clone());
        if self.preferences.with_untracked(Option::is_some) {
            self.save_preference(|prefs| prefs.dev_web_bookmarks = bookmarks);
        }
    }

    pub(crate) fn save_preference(
        self,
        update: impl FnOnce(&mut ui_preferences::UiPreferences),
    ) -> bool {
        let Some(store) = self.preferences.get_untracked() else {
            self.message.set("应用设置目录不可用。".into());
            return false;
        };
        // Do not persist a process-only Debug override when saving the tray setting.
        let mut prefs = store.load();
        update(&mut prefs);
        if let Err(error) = store.save(&prefs) {
            self.message.set(format!(
                "无法保存应用设置：{}",
                sanitize_diagnostic_text(&error.to_string())
            ));
            return false;
        }
        self.message.set(String::new());
        true
    }

    fn set_developer_debug(self, enabled: bool) {
        if self.save_preference(|prefs| prefs.developer_debug = enabled) {
            self.developer_debug.set(enabled);
        }
    }

    #[cfg(windows)]
    fn set_close_to_tray(self, enabled: bool) {
        if self.save_preference(|prefs| prefs.close_to_tray = enabled) {
            self.close_to_tray.set(enabled);
        }
    }

    #[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
    fn present_main_window(self) {
        #[cfg(windows)]
        node::TRAY_HIDDEN.store(false, std::sync::atomic::Ordering::Release);
        set_main_window_focused(true);
        wake_node_presentation();
        if !self.main_window_open.get_untracked() {
            self.main_window_open.set(true);
        } else if let Some(window) = self.main_window_ref.get_untracked() {
            window.focus();
        }
    }

    #[cfg(windows)]
    fn hide_main_window(self) {
        node::TRAY_HIDDEN.store(true, std::sync::atomic::Ordering::Release);
        set_main_window_focused(false);
        if let Some(window) = self.main_window_ref.get_untracked() {
            window.hide();
        }
    }

    #[cfg(all(target_os = "linux", feature = "linux-gui"))]
    fn close_interface(self) {
        if let Some(window) = self.main_window_ref.get_untracked() {
            window.minimize();
        }
    }

    #[cfg(all(target_os = "linux", feature = "linux-gui"))]
    fn quit(self) {
        self.suspend_notifications();
        node::linux::request_exit();
    }

    #[cfg(windows)]
    fn close_interface(self) {
        if self.quitting.get_untracked() || self.state.with_untracked(|s| s.exit_pending) {
            return;
        }
        if self.close_to_tray.get_untracked() {
            self.hide_main_window();
        } else if self
            .state
            .with(|state| state.runtime_mode.is_service_attached())
        {
            // Closing the window without a tray icon detaches the UI; only the
            // explicit Quit command suspends unattended access.
            element::desktop::quit();
        } else {
            self.quit();
        }
    }

    #[cfg(windows)]
    fn quit(self) {
        if self.quitting.get_untracked() {
            return;
        }
        if let Some(reason) = self.state.with_untracked(Snapshot::desktop_exit_blocker) {
            self.message.set(reason.into());
            return;
        }
        let (done, closed) = tokio::sync::oneshot::channel();
        self.suspend_notifications();
        self.quitting.set(true);
        self.send(Action::Quit(done));
        self.owner.run(|| {
            spawn(async move {
                match closed.await {
                    Ok(Ok(())) => element::desktop::quit(),
                    result => {
                        let next = self
                            .worker
                            .state
                            .lock()
                            .expect("onboarding view state")
                            .clone();
                        self.apply_snapshot(next);
                        self.quitting.set(false);
                        if !self.state.with_untracked(|s| s.exit_pending) {
                            self.notifications.suspended.set(false);
                        }
                        self.present_main_window();
                        self.message.set(match result {
                            Ok(Err(error)) => error,
                            _ => "界面未能正常退出。".into(),
                        });
                    }
                }
            });
        });
    }
}

pub(crate) fn daily_cards_for_platform() -> &'static [node::AclService] {
    #[cfg(target_os = "android")]
    {
        &[
            node::AclService::DesktopStream,
            node::AclService::Clipboard,
            node::AclService::Notifications,
            node::AclService::Files,
        ]
    }
    #[cfg(not(target_os = "android"))]
    {
        &[
            node::AclService::DesktopInput,
            node::AclService::DesktopStream,
            node::AclService::Clipboard,
            node::AclService::Notifications,
            node::AclService::Files,
        ]
    }
}

pub(crate) fn daily_card_label(service: node::AclService) -> &'static str {
    match service {
        node::AclService::DesktopInput => "共享键鼠",
        node::AclService::DesktopStream => "远程桌面",
        node::AclService::Clipboard => "通用剪贴板",
        node::AclService::Notifications => "跨设备通知",
        node::AclService::Files => "接收文件",
        other => other.as_str(),
    }
}

fn daily_service_backend_enabled_in(snapshot: &Snapshot, service: node::AclService) -> bool {
    if service == node::AclService::Notifications {
        return snapshot
            .host_features
            .as_ref()
            .and_then(|f| f.local_acl.as_ref())
            .and_then(|acl| {
                acl.services
                    .iter()
                    .find(|r| r.service == node::AclService::Notifications)
            })
            .is_some_and(|r| r.enabled);
    }
    daily_service_enabled_in(snapshot, false, service)
}

pub(crate) fn daily_service_enabled_in(
    snapshot: &Snapshot,
    notif_suspended: bool,
    service: node::AclService,
) -> bool {
    let acl_row = snapshot
        .host_features
        .as_ref()
        .and_then(|f| f.local_acl.as_ref())
        .and_then(|acl| acl.services.iter().find(|r| r.service == service));
    match service {
        node::AclService::DesktopInput => {
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            {
                snapshot.desktop_input.status().enabled
            }
            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
            {
                acl_row.map(|r| r.enabled).unwrap_or(false)
            }
        }
        node::AclService::DesktopStream => {
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            {
                acl_row
                    .map(|r| r.enabled)
                    .unwrap_or_else(|| snapshot.desktop_stream.host_enabled_state())
            }
            #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
            {
                acl_row.map(|r| r.enabled).unwrap_or(false)
            }
        }
        node::AclService::Clipboard => snapshot
            .clipboard
            .as_ref()
            .map(|c| c.enabled())
            .unwrap_or(false),
        node::AclService::Notifications => {
            acl_row.map(|r| r.enabled).unwrap_or(true) && !notif_suspended
        }
        node::AclService::Files => {
            #[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
            {
                acl_row
                    .map(|r| r.enabled)
                    .unwrap_or_else(|| snapshot.files.receiving_enabled())
            }
            #[cfg(not(any(windows, target_os = "android", test, not(feature = "host-runtime"))))]
            {
                acl_row.map(|r| r.enabled).unwrap_or(false)
            }
        }
        _ => acl_row.map(|r| r.enabled).unwrap_or(false),
    }
}

fn snapshot_stream_issue(
    snapshot: &Snapshot,
) -> (
    Option<miocube_types::desktop_stream::IssueTime>,
    Option<miocube_types::desktop_stream::StreamIssue>,
) {
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    {
        let playback = snapshot.desktop_stream.playback();
        (playback.last_issue_at, playback.last_issue)
    }
    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
    {
        let _ = snapshot;
        (None, None)
    }
}

pub(crate) fn stream_issue_toast_message(
    issue: miocube_types::desktop_stream::StreamIssue,
) -> String {
    use miocube_types::desktop_stream::StreamIssue;
    let reason = match issue {
        StreamIssue::Denied => {
            "桌面串流未获授权或权限已撤销，请确认对方已开启「远程桌面」并允许本机访问"
        }
        StreamIssue::Busy => "被控设备已有其他观看者，请稍后重试",
        StreamIssue::Interrupted => "桌面串流连接中断或超时",
        StreamIssue::Hardware => "所选编码的硬件路径不可用，请检查显卡、驱动或媒体组件",
        StreamIssue::InvalidMedia => "串流编码或首个关键帧无效，请重试或切换编码格式",
        StreamIssue::HostFailed => "被控设备采集或远控失败，请检查被控端桌面会话状态",
        StreamIssue::Connection => "无法连接到被控设备的桌面串流服务",
        StreamIssue::Window => "无法打开或绘制桌面观看窗口",
        StreamIssue::NoDisplay => "被控端当前没有可用的活动显示器",
    };
    format!("远程桌面连接失败：{reason}")
}

fn normalize_link(link: &str) -> String {
    let link = link.trim();
    for kind in ["invite/", "pair/", "guest/"] {
        if let Some(payload) = link
            .strip_prefix("miocube-onboarding://")
            .and_then(|path| path.strip_prefix(kind))
        {
            return format!("miocube://{kind}{payload}");
        }
    }
    link.to_owned()
}

fn valid_link(link: &str) -> bool {
    ["miocube://invite/", "miocube://pair/", "miocube://guest/"]
        .iter()
        .any(|prefix| {
            link.strip_prefix(*prefix)
                .is_some_and(|payload| !payload.is_empty())
        })
}

fn is_guest_link(link: &str) -> bool {
    ["miocube://guest/", "miocube-onboarding://guest/"]
        .iter()
        .any(|prefix| {
            link.trim()
                .strip_prefix(*prefix)
                .is_some_and(|payload| !payload.is_empty())
        })
}

fn short_id(value: &str) -> &str {
    value.get(..12).unwrap_or(value)
}

#[cfg(any(windows, target_os = "android", test, not(feature = "host-runtime")))]
fn name_and_short_id(id: &str, name: Option<&str>) -> String {
    let short = short_id(id);
    match name.filter(|name| *name != short) {
        Some(name) => format!("{name} · {short}"),
        None => short.to_owned(),
    }
}

fn peer_label(devices: &[node::Device], id: &str) -> String {
    let Some(name) = devices
        .iter()
        .find(|device| device.id == id)
        .and_then(|device| device.display_name.as_deref())
    else {
        return format!("未命名设备 · {}", short_id(id));
    };
    if devices.iter().any(|device| {
        device.id != id
            && device
                .display_name
                .as_deref()
                .is_some_and(|other| other.eq_ignore_ascii_case(name))
    }) {
        format!("{name} · {}", short_id(id))
    } else {
        name.to_owned()
    }
}

#[derive(Clone, PartialEq, Props)]
pub struct AppProps {
    #[cfg(target_os = "android")]
    view_id: i32,
}

#[component]
pub fn App(_props: AppProps) -> impl IntoElement {
    #[cfg(target_os = "android")]
    {
        static STARTUP_CLEANUP: std::sync::Once = std::sync::Once::new();
        STARTUP_CLEANUP.call_once(|| {
            if let Some(directory) = default_data_dir() {
                recovery_staging::cleanup_stale_staging_files(&directory);
            }
        });
    }
    #[cfg(feature = "host-runtime")]
    let Some(base) = default_data_dir() else {
        #[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
        {
            return element::desktop::window()
                .id("main")
                .title("MioCube")
                .content(|| view().child(text("应用数据目录不可用。")))
                .into_element();
        }
        #[cfg(not(any(windows, all(target_os = "linux", feature = "linux-gui"))))]
        {
            return view().child(text("应用数据目录不可用。")).into_element();
        }
    };
    #[cfg(feature = "host-runtime")]
    let worker = worker(base);
    #[cfg(not(feature = "host-runtime"))]
    let worker = worker();
    let ui = Ui::new(worker, Snapshot::default());
    #[cfg(feature = "host-runtime")]
    {
        let panel = computed(move || {
            let route = ui.route.get();
            (route == Route::Mesh
                || (route == Route::Network && ui.network_tab.get() == NetworkTab::VirtualNetwork))
                .then(|| {
                    ui.state
                        .with(|s| s.virtual_network_member().ok().map(|_| s.scope))
                })
                .flatten()
        });
        effect(move || {
            let scope = panel.get();
            node::VN_VISIBLE.store(scope.is_some(), std::sync::atomic::Ordering::Release);
            if let Some(scope) = scope {
                let _ = worker.submit(scope, Action::RefreshVirtualNetwork);
            }
        });
        element::cleanup(|| {
            node::VN_VISIBLE.store(false, std::sync::atomic::Ordering::Release);
        });
    }
    #[cfg(target_os = "android")]
    ui.mount_back_navigation(_props.view_id, android_bridge::back_availability_changed);
    #[cfg(target_os = "android")]
    effect(move || {
        ui.system_dark.set(element::dark());
        ui.system_accent_rgb.set(theme_v4::detect_system_accent_rgb());
    });
    effect(move || {
        let (dark, palette) = ui.palette_and_dark();
        let appearance = ui.theme_config.get().appearance;
        ui_kit::apply_v3_theme_with_palette(dark, palette);
        nsh_core::prelude::set_color_scheme(match appearance {
            theme_v4::AppearanceMode::System => nsh_core::prelude::Appearance::System,
            theme_v4::AppearanceMode::Light => nsh_core::prelude::Appearance::Light,
            theme_v4::AppearanceMode::Dark => nsh_core::prelude::Appearance::Dark,
        });
        theme_v4::sync_native_window_theme(dark);
        android_bridge::set_system_bar_appearance(dark);
    });
    #[cfg(not(any(windows, all(target_os = "linux", feature = "linux-gui"))))]
    effect(move || {
        let win = element::window();
        ui.devices_home.width.set(win.width.0);
        ui.devices_home.height.set(win.height.0);
    });
    #[cfg(all(windows, feature = "host-runtime"))]
    if let Err(error) = windows_share::start_receiver(ui.worker) {
        ui.message.set(error);
    }
    #[cfg(not(all(target_arch = "wasm32", feature = "web-host")))]
    ui.load_preferences(
        ui_preferences::UiPreferencesStore::for_current_user(),
        std::env::var("MIOCUBE_DEBUG_UI").as_deref() == Ok("1"),
    );
    #[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
    {
        element::desktop::set_quit_mode(nsh_core::desktop::QuitMode::Explicit);
        element::desktop::on_reopen(move || ui.present_main_window());
        #[cfg(all(target_os = "linux", feature = "linux-gui"))]
        element::desktop::on_quit_request(move || ui.quit());
    }
    #[cfg(windows)]
    {
        let tray_state = computed(move || {
            ui.state.with(|state| {
                (
                    state.scope,
                    state.runtime_mode.background_service_controls(),
                    state.network_paused,
                    state.desktop_exit_blocker().is_none() && !ui.quitting.get(),
                    state.exit_pending,
                )
            })
        });
        effect(move || {
            let (scope, background_controls, paused, can_quit, pending) = tray_state.get();
            apply_tray_menu(
                Ui { scope, ..ui },
                background_controls,
                paused,
                can_quit,
                pending,
            );
        });
    }
    ui.mount_notifications();
    let mut updates = node::view_updates().subscribe();
    spawn(async move {
        loop {
            updates.borrow_and_update();
            let dirty = ui.state.with_untracked(|current| {
                let published = ui.worker.state.lock().unwrap_or_else(|e| e.into_inner());
                current != &*published
            });
            if dirty {
                element::next_frame().await;
                updates.borrow_and_update();
                let next = ui.state.with_untracked(|current| {
                    let published = ui.worker.state.lock().unwrap_or_else(|e| e.into_inner());
                    (current != &*published).then(|| published.clone())
                });
                if let Some(next) = next {
                    ui.apply_snapshot(next);
                }
            }
            if updates.changed().await.is_err() {
                break;
            }
        }
    });
    #[cfg(any(target_os = "android", all(target_os = "linux", feature = "linux-gui")))]
    element::set_interval(std::time::Duration::from_millis(300), move || {
        #[cfg(all(target_os = "linux", feature = "linux-gui"))]
        if node::linux::exit_ready() {
            element::desktop::quit();
            return;
        }
        #[cfg(target_os = "android")]
        if let Some(scanned) = android::take() {
            ui.load_link(&scanned);
        }
    });
    #[cfg(not(all(target_arch = "wasm32", feature = "web-host")))]
    spawn(async move {
        loop {
            let url = next_url_scheme_open().await;
            if url.starts_with("miocube-onboarding://")
                || url.starts_with("miocube://")
                || is_guest_link(&url)
            {
                ui.load_link(&url);
            }
        }
    });

    #[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
    {
        use nsh_core::{
            Size,
            desktop::{WindowAttributes},
        };
        let mut attributes = WindowAttributes::default();
        attributes.close_on_press = Some(false);
        attributes.min_size = Some(Some(Size::new(Points(640.0), Points(480.0))));
        #[cfg(windows)]
        {
            use nsh_core::desktop::{Backdrop, TitleBarOptions, TitleBarStyle};
            // Unified Win11 Fluent 2 title bar: the app draws the 38pt chrome bar up to
            // the top edge while Windows keeps native caption controls & Snap Layouts.
            let mut title_bar = TitleBarOptions::default();
            title_bar.style = TitleBarStyle::Hidden;
            title_bar.height = Some(Points(38.0));
            attributes.title_bar = Some(title_bar);
            attributes.backdrop = Some(Backdrop::Window);
        }
        element::desktop::window()
            .id("main")
            .title("MioCube")
            .default_size(Size::new(Points(1240.0), Points(780.0)))
            .open(ui.main_window_open)
            .attributes(attributes)
            .on_close_press(move |_| {
                let scope = ui.state.with_untracked(|snapshot| snapshot.scope);
                Ui { scope, ..ui }.close_interface();
            })
            .content(move || {
                let win = element::desktop::current_window();
                ui.main_window_ref.set(Some(win.clone()));
                element::cleanup(move || {
                    ui.main_window_ref.try_set(None);
                });
                win.on_focus_change(move |focused| {
                    set_main_window_focused(focused);
                    if focused {
                        #[cfg(windows)]
                        node::TRAY_HIDDEN.store(false, std::sync::atomic::Ordering::Release);
                        wake_node_presentation();
                    }
                });
                #[cfg(windows)]
                {
                    theme_v4::sync_native_window_theme(ui.palette_and_dark().0);
                }
                let win_for_size = win.clone();
                effect(move || {
                    if let Some(state) = win_for_size.state() {
                        let bounds = state.bounds;
                        if bounds.size.width.0 > 0.0 && bounds.size.height.0 > 0.0 {
                            ui.devices_home.width.set(bounds.size.width.0);
                            ui.devices_home.height.set(bounds.size.height.0);
                        }
                    } else {
                        let size = element::window();
                        if size.width.0 > 0.0 && size.height.0 > 0.0 {
                            ui.devices_home.width.set(size.width.0);
                            ui.devices_home.height.set(size.height.0);
                        }
                    }
                });
                view()
                    .flex_1()
                    .flex_col()
                    .min_h(px(0.0))
                    .bg(move || window_root_bg(ui.skin(), ui.palette()))
                    .text_color(move || ui.palette().text_1)
                    .text_size(px(13.5))
                    .p_safe_area()
                    .child(ui.scoped_screen())
            })
            .into_element()
    }
    #[cfg(not(any(windows, all(target_os = "linux", feature = "linux-gui"))))]
    {
        let root = view()
            .flex_1()
            .flex_col()
            .min_h(px(0.0))
            .bg(move || window_root_bg(ui.skin(), ui.palette()))
            .text_color(move || ui.palette().text_1)
            .text_size(px(13.5))
            .child(ui.scoped_screen());
        #[cfg(not(target_os = "android"))]
        let root = root.p_safe_area();
        root.into_element()
    }
}

fn window_root_bg(skin: theme_v4::PlatformSkin, p: UiPalette) -> Color {
    if skin == theme_v4::PlatformSkin::FluentWin11 {
        #[cfg(windows)]
        {
            let _ = p;
            Color::TRANSPARENT
        }
        #[cfg(not(windows))]
        {
            p.bg_outer
        }
    } else {
        p.bg_canvas
    }
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayMenuAction {
    Open,
    OpenDiag,
    PauseNetwork,
    ResumeNetwork,
    StartService,
    StopService,
    Quit,
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
pub fn tray_menu_descriptors(
    background_controls: bool,
    paused: bool,
) -> Vec<(&'static str, TrayMenuAction)> {
    if background_controls {
        vec![
            ("打开 MioCube", TrayMenuAction::Open),
            ("连接体检", TrayMenuAction::OpenDiag),
            if paused {
                ("恢复节点（重新连接）", TrayMenuAction::ResumeNetwork)
            } else {
                ("暂停节点（断开连接）", TrayMenuAction::PauseNetwork)
            },
            ("启动后台服务（需要管理员）", TrayMenuAction::StartService),
            ("停止后台服务（需要管理员）", TrayMenuAction::StopService),
            ("退出应用（仅保持底层连接）", TrayMenuAction::Quit),
        ]
    } else {
        vec![
            ("打开 MioCube", TrayMenuAction::Open),
            ("连接体检", TrayMenuAction::OpenDiag),
            ("退出 MioCube", TrayMenuAction::Quit),
        ]
    }
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
pub fn tray_menu_labels(background_controls: bool, paused: bool) -> Vec<&'static str> {
    tray_menu_descriptors(background_controls, paused)
        .into_iter()
        .map(|(label, _)| label)
        .collect()
}

#[cfg(any(windows, test, all(target_os = "linux", feature = "linux-gui")))]
static MAIN_WINDOW_FOCUSED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

#[cfg(any(windows, test, all(target_os = "linux", feature = "linux-gui")))]
#[allow(dead_code)]
pub(crate) fn main_window_focused() -> bool {
    MAIN_WINDOW_FOCUSED.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(any(windows, test, all(target_os = "linux", feature = "linux-gui")))]
#[allow(dead_code)]
pub(crate) fn set_main_window_focused(focused: bool) {
    MAIN_WINDOW_FOCUSED.store(focused, std::sync::atomic::Ordering::Release);
}

#[cfg(feature = "host-runtime")]
pub(crate) fn presentation_wake() -> &'static tokio::sync::Notify {
    static WAKE: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();
    WAKE.get_or_init(tokio::sync::Notify::new)
}

#[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
fn wake_node_presentation() {
    #[cfg(feature = "host-runtime")]
    presentation_wake().notify_one();
}

#[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
static INITIAL_WINDOW_HIDDEN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(any(windows, all(target_os = "linux", feature = "linux-gui")))]
fn initial_window_hidden() -> bool {
    INITIAL_WINDOW_HIDDEN.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(windows)]
pub fn set_initial_window_hidden(hidden: bool) {
    INITIAL_WINDOW_HIDDEN.store(hidden, std::sync::atomic::Ordering::Release);
    node::TRAY_HIDDEN.store(hidden, std::sync::atomic::Ordering::Release);
    set_main_window_focused(!hidden);
}

#[cfg(windows)]
fn apply_tray_menu(ui: Ui, background_controls: bool, paused: bool, can_quit: bool, pending: bool) {
    use element::desktop::{MenuItem, set_tray, tray};

    let items: Vec<MenuItem> = tray_menu_descriptors(background_controls, paused)
        .into_iter()
        .filter(|(_, action)| {
            !pending || matches!(action, TrayMenuAction::Open | TrayMenuAction::Quit)
        })
        .map(|(label, action)| match action {
            TrayMenuAction::Open => {
                MenuItem::new(label).on_select(move || ui.present_main_window())
            }
            TrayMenuAction::OpenDiag => MenuItem::new(label).on_select(move || {
                ui.present_main_window();
                ui.open_diag(None);
            }),
            TrayMenuAction::PauseNetwork => {
                MenuItem::new(label).on_select(move || ui.send(Action::PauseNetwork))
            }
            TrayMenuAction::ResumeNetwork => {
                MenuItem::new(label).on_select(move || ui.send(Action::ResumeNetwork))
            }
            TrayMenuAction::StartService => MenuItem::new(label)
                .on_select(move || ui.send(crate::node::Action::ControlBackgroundService(true))),
            TrayMenuAction::StopService => MenuItem::new(label)
                .on_select(move || ui.send(crate::node::Action::ControlBackgroundService(false))),
            TrayMenuAction::Quit => MenuItem::new(if pending { "继续退出" } else { label })
                .disabled(!can_quit)
                .on_select(move || ui.quit()),
        })
        .collect();
    let tooltip = if background_controls {
        "MioCube（服务模式）"
    } else {
        "MioCube"
    };
    // Windows tray loads executable resource ID 1 (`miocube.ico`, generated from
    // ADR 0033 light/{16,24,master}.svg with crisp 16/24/32/48/256px frames) via
    // `LoadIconW(instance, 1)` because `nsh-core` intentionally disables `svg`/resvg.
    set_tray(
        tray()
            .tooltip(tooltip)
            .on_click(move |_| ui.present_main_window())
            .menu(items),
    );
}

#[cfg(windows)]
fn shell_path(path: &std::path::Path) -> PathBuf {
    use std::{
        ffi::OsString,
        path::{Component, Prefix},
    };

    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return path.to_owned();
    };
    // Windows canonicalization returns extended-length filesystem paths.
    // The shell's document opener expects the corresponding DOS or UNC path.
    let mut spelling = match prefix.kind() {
        Prefix::VerbatimDisk(drive) => OsString::from(format!("{}:", char::from(drive))),
        Prefix::VerbatimUNC(server, share) => {
            let mut spelling = OsString::from(r"\\");
            spelling.push(server);
            spelling.push(r"\");
            spelling.push(share);
            spelling
        }
        _ => return path.to_owned(),
    };
    spelling.push(parts.as_path());
    spelling.into()
}

#[cfg(all(not(windows), any(test, not(feature = "host-runtime"))))]
fn shell_path(path: &std::path::Path) -> PathBuf {
    path.to_owned()
}

#[cfg(any(feature = "host-runtime", target_os = "android"))]
fn default_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "android")]
    {
        if let Some(files) = android_bridge::app_data_dir() {
            // Same profile selection as HostService.profileDirectory.
            let profile = files.join("nsh").join(APP_ID);
            return Some(
                if !profile.join("node/node.key").is_file() && files.join("node/node.key").is_file()
                {
                    files.to_owned()
                } else {
                    profile
                },
            );
        }
        element::data_dir()
    }
    #[cfg(not(target_os = "android"))]
    element::data_dir()
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(|path| PathBuf::from(path).join(APP_ID)))
}

// The Linux distribution compiles this root as a bin as well as an rlib.
#[cfg(target_os = "linux")]
pub fn main() -> std::process::ExitCode {
    linux_main()
}

#[cfg(all(target_os = "linux", not(feature = "linux-gui")))]
pub fn linux_main() -> std::process::ExitCode {
    eprintln!(
        "MioCube 桌面客户端需要 GTK >= 4.14，请安装开发包并使用 --features linux-gui 重新构建。"
    );
    std::process::ExitCode::FAILURE
}

#[cfg(all(target_os = "linux", feature = "linux-gui"))]
pub fn linux_main() -> std::process::ExitCode {
    use nsh_platform_linux::{AppOptions, AppSource, gtk4, run_app, set_ui_sets};
    use std::process::ExitCode;

    let launch = match node::linux::LaunchOptions::parse(std::env::args_os().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    if gtk4::init().is_err() {
        eprintln!("MioCube 无法连接图形会话；无显示服务时请使用 miocube daemon 或 CLI。");
        return ExitCode::FAILURE;
    }
    let options = AppOptions {
        app_id: APP_ID.into(),
        title: "MioCube".into(),
        size: (1240, 780),
        single_instance: true,
        data_dir: Some(launch.base.clone()),
        schemes: vec!["miocube-onboarding".into(), "miocube".into()],
        ..Default::default()
    };
    if node::linux::OPTIONS.set(launch).is_err() {
        eprintln!("MioCube 桌面客户端已经启动。");
        return ExitCode::FAILURE;
    }
    set_ui_sets(vec![ui_registry()]);
    run_app(AppSource::Rust(root()), options).into()
}

/// Register only `nsh/base`'s core part (button, switch, progress, built-in
/// scrollbars, plus the always-on `Input`, `Dialog`, and theme tokens).
/// MioCube is a pure-Rust NSH app and leaves unused editor/plot/term/text-view
/// UI sets out of every platform binary.
pub fn ui_registry() -> nsh_core::element::Registry {
    nsh_base::registry_of([nsh_base::parts::core as nsh_base::parts::Part])
}

pub fn root() -> element::Root {
    #[cfg(target_os = "android")]
    let root = {
        let view_id = android_bridge::mounting_view_id();
        element::Root::new::<App>(move || AppProps { view_id })
    };
    #[cfg(not(target_os = "android"))]
    let root = element::Root::of::<App>();
    root.app_id(APP_ID)
        .url_schemes(["miocube-onboarding", "miocube"])
}

#[cfg(test)]
mod tests {
    #[test]
    fn root_registers_deep_link_schemes() {
        let root = super::root();
        let schemes = root.url_schemes_ref();
        assert!(schemes.iter().any(|scheme| scheme == "miocube-onboarding"));
        assert!(schemes.iter().any(|scheme| scheme == "miocube"));
    }
}

#[cfg(any(target_os = "android", test))]
pub(crate) mod recovery_staging {
    use std::{
        path::{Path, PathBuf},
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    const LEGACY_FILENAME: &str = "MioCube-恢复卡.txt";
    const STAGING_PREFIX: &str = "miocube-recovery-export-";
    const STAGING_SUFFIX: &str = ".tmp";
    static NEXT_STAGING_SEQ: AtomicU64 = AtomicU64::new(1);

    pub(crate) fn next_staging_path(directory: &Path) -> PathBuf {
        let seq = NEXT_STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        directory.join(format!(
            "{STAGING_PREFIX}{pid}-{nanos}-{seq}{STAGING_SUFFIX}"
        ))
    }

    pub(crate) fn remove_legacy_card(directory: &Path) {
        let _ = std::fs::remove_file(directory.join(LEGACY_FILENAME));
    }

    pub(crate) fn cleanup_stale_staging_files(directory: &Path) {
        remove_legacy_card(directory);
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.starts_with(STAGING_PREFIX) && name.ends_with(STAGING_SUFFIX) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(any(target_os = "android", all(test, feature = "host-runtime")))]
mod recovery_document {
    use super::{node::PreparedRecoveryFile, recovery_staging};
    use std::{
        io::Write,
        path::{Path, PathBuf},
    };
    use tokio::sync::oneshot;

    struct StagingPath(PathBuf);

    impl Drop for StagingPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    pub(super) struct Document {
        source: StagingPath,
        claimed: bool,
        #[cfg(target_os = "android")]
        payload: String,
        #[cfg(target_os = "android")]
        source_verified: bool,
        #[cfg(all(target_os = "android", feature = "host-runtime"))]
        android_client: std::sync::Weak<miocube_native::native_client::NativeClient>,
        #[cfg(target_os = "android")]
        registration_error: Option<String>,
        #[cfg(feature = "host-runtime")]
        origin: miocube_native::native_client::RecoveryExportOrigin,
        pub(super) receipt: oneshot::Sender<Result<(), String>>,
    }

    impl Document {
        pub(super) fn stage(
            directory: &Path,
            file: PreparedRecoveryFile,
            receipt: oneshot::Sender<Result<(), String>>,
        ) -> Result<Self, String> {
            #[cfg(feature = "host-runtime")]
            let origin = match file.origin {
                super::node::RecoveryFileOrigin::Standalone(origin) => origin,
                #[cfg(all(target_os = "linux", feature = "linux-gui"))]
                super::node::RecoveryFileOrigin::Uds(_) => {
                    return Err("系统文档保存需要本机节点。".into());
                }
                #[cfg(any(not(target_os = "android"), test))]
                super::node::RecoveryFileOrigin::Service { .. } => {
                    return Err("系统文档保存需要本机节点。".into());
                }
            };
            let path = recovery_staging::next_staging_path(directory);
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut out = options.open(&path).map_err(|error| error.to_string())?;
            let source = StagingPath(path);
            let written = out.write_all(file.ciphertext.as_bytes());
            drop(out);
            written.map_err(|error| error.to_string())?;
            Ok(Self {
                source,
                claimed: false,
                #[cfg(target_os = "android")]
                payload: file.ciphertext,
                #[cfg(target_os = "android")]
                source_verified: false,
                #[cfg(all(target_os = "android", feature = "host-runtime"))]
                android_client: file.android_client,
                #[cfg(target_os = "android")]
                registration_error: None,
                #[cfg(feature = "host-runtime")]
                origin,
                receipt,
            })
        }

        pub(super) fn key(&self) -> &str {
            self.source.0.file_name().unwrap().to_str().unwrap()
        }

        #[cfg(all(test, feature = "host-runtime"))]
        pub(super) async fn complete(
            self,
            saved: bool,
            current: Option<&miocube_native::native_client::NativeClient>,
        ) {
            drop(self.source);
            let result = if !saved {
                Err("恢复卡尚未保存。".into())
            } else if let Some(client) = current {
                client
                    .record_recovery_file_delivery(self.origin)
                    .await
                    .map_err(|error| error.to_string())
            } else {
                Err("节点已停止，未登记此次恢复卡导出。".into())
            };
            let _ = self.receipt.send(result);
        }

        #[cfg(all(target_os = "android", feature = "host-runtime"))]
        fn current_origin(
            &self,
        ) -> Option<std::sync::Arc<miocube_native::native_client::NativeClient>> {
            use super::android_bridge::{AndroidHostState, android_host_state, running_client};
            let original = self.android_client.upgrade()?;
            let current = running_client()?;
            (android_host_state() == AndroidHostState::Running
                && std::sync::Arc::ptr_eq(&original, &current))
            .then_some(original)
        }
    }

    pub(super) struct SaveSlot(Option<Document>);

    impl SaveSlot {
        pub(super) const fn new() -> Self {
            Self(None)
        }

        pub(super) fn open(&mut self, document: Document) -> Result<(), String> {
            if self.0.is_some() {
                return Err("已有恢复卡保存窗口打开。".into());
            }
            self.0 = Some(document);
            Ok(())
        }

        pub(super) fn claim(&mut self, key: &str) -> Option<&Path> {
            let doc = self.0.as_mut().filter(|d| d.key() == key && !d.claimed)?;
            doc.claimed = true;
            Some(&doc.source.0)
        }

        pub(super) fn cancel_unclaimed(&mut self, key: &str) {
            if self
                .0
                .as_ref()
                .is_some_and(|d| d.key() == key && !d.claimed)
            {
                drop(self.0.take());
            }
        }

        #[cfg(target_os = "android")]
        pub(super) fn validate_source(&mut self, key: &str, bytes: &[u8]) -> bool {
            let Some(doc) = self
                .0
                .as_mut()
                .filter(|doc| doc.key() == key && doc.claimed)
            else {
                return false;
            };
            #[cfg(feature = "host-runtime")]
            let current = doc.current_origin().is_some();
            #[cfg(not(feature = "host-runtime"))]
            let current = false;
            doc.source_verified = current && !bytes.is_empty() && bytes == doc.payload.as_bytes();
            doc.source_verified
        }

        #[cfg(target_os = "android")]
        pub(super) fn fail(&mut self, key: &str, message: String) -> bool {
            if !self.0.as_ref().is_some_and(|doc| doc.key() == key) {
                return false;
            }
            let doc = self.0.take().expect("matching document");
            let message = match doc.registration_error {
                Some(error) => format!("{message} {error}"),
                None => message,
            };
            let _ = doc.receipt.send(Err(message));
            true
        }

        #[cfg(target_os = "android")]
        pub(super) fn register_delivery(&mut self, key: &str) -> bool {
            let Some(doc) = self
                .0
                .as_mut()
                .filter(|doc| doc.key() == key && doc.claimed && doc.source_verified)
            else {
                return false;
            };
            #[cfg(feature = "host-runtime")]
            let result = if let Some(client) = doc.current_origin() {
                super::android_bridge::runtime()
                    .block_on(client.record_recovery_file_delivery(doc.origin))
                    .map_err(|error| super::sanitize_diagnostic_text(&error.to_string()))
            } else {
                Err("原节点已停止或更换。".to_owned())
            };
            #[cfg(not(feature = "host-runtime"))]
            let result: Result<(), String> = Err("节点尚未打开。".into());
            if let Err(error) = result {
                doc.registration_error = Some(error);
                return false;
            }
            let doc = self.completed(key).expect("matching verified document");
            let _ = doc.receipt.send(Ok(()));
            true
        }

        pub(super) fn completed(&mut self, key: &str) -> Option<Document> {
            self.0.as_ref().filter(|d| d.key() == key && d.claimed)?;
            self.0.take()
        }
    }
}

#[cfg(target_os = "android")]
mod android {
    use super::{Signal, element, node::PreparedRecoveryFile, recovery_document, spawn};
    use crate::android_bridge::{jni_boundary, jni_string, nullable_string};
    use nsh::jni::{
        JNIEnv,
        objects::{JByteArray, JClass, JString},
        sys::{JNI_FALSE, jboolean, jint, jstring},
    };
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };
    #[cfg(feature = "host-runtime")]
    use tokio::sync::oneshot;

    static REQUESTED: AtomicBool = AtomicBool::new(false);
    static VALUE: Mutex<Option<String>> = Mutex::new(None);
    static SAVE: Mutex<recovery_document::SaveSlot> =
        Mutex::new(recovery_document::SaveSlot::new());

    // If the form closes during launch, release only a document the Activity
    // hasn't claimed. After claim the JNI completion owns the entire operation.
    #[cfg(feature = "host-runtime")]
    struct Launch(String);
    #[cfg(feature = "host-runtime")]
    impl Drop for Launch {
        fn drop(&mut self) {
            SAVE.lock().unwrap().cancel_unclaimed(&self.0);
        }
    }

    pub(super) fn scan(error: Signal<String>) {
        if REQUESTED.swap(true, Ordering::AcqRel) {
            return;
        }
        spawn(async move {
            if !element::open_url("miocube-onboarding-scan://open").await {
                REQUESTED.store(false, Ordering::Release);
                let _ = error.try_set("无法打开相机。".into());
            }
        });
    }

    #[cfg(feature = "host-runtime")]
    pub(super) async fn save_recovery_card(file: PreparedRecoveryFile) -> Result<(), String> {
        let directory = super::default_data_dir().ok_or("无法打开应用文件目录。")?;
        let (receipt, result) = oneshot::channel();
        let document = tokio::task::spawn_blocking(move || {
            recovery_document::Document::stage(&directory, file, receipt)
        })
        .await
        .map_err(|error| error.to_string())??;
        let key = document.key().to_owned();
        SAVE.lock().unwrap().open(document)?;
        let launch = Launch(key);
        if !element::open_url(format!("miocube-onboarding-save://open/{}", launch.0)).await {
            return Err("无法打开系统保存窗口。".into());
        }
        let result = result.await.map_err(|_| "未收到恢复卡写入结果。")?;
        drop(launch);
        result
    }

    #[cfg(not(feature = "host-runtime"))]
    pub(super) async fn save_recovery_card(_: PreparedRecoveryFile) -> Result<(), String> {
        Err("节点尚未打开。".into())
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_org_miocube_onboarding_SaveActivity_requestedFile(
        mut env: JNIEnv,
        _: JClass,
        key: JString,
    ) -> jstring {
        jni_boundary(&mut env, std::ptr::null_mut(), |env| {
            let Some(key) = nullable_string(env, &key)? else {
                return Ok(std::ptr::null_mut());
            };
            let mut slot = SAVE.lock().unwrap();
            let Some(path) = slot.claim(&key) else {
                return Ok(std::ptr::null_mut());
            };
            let value = jni_string(env, path.to_string_lossy());
            if value.is_err() {
                slot.fail(&key, "无法打开暂存恢复卡。".into());
            }
            value
        })
    }

    const MAX_CARD_BYTES: i32 = 1024 * 1024;

    #[unsafe(no_mangle)]
    extern "system" fn Java_org_miocube_onboarding_SaveActivity_validateSource(
        mut env: JNIEnv,
        _: JClass,
        key: JString,
        source: JByteArray,
    ) -> jboolean {
        jni_boundary(&mut env, JNI_FALSE, |env| {
            let Some(key) = nullable_string(env, &key)? else {
                return Ok(JNI_FALSE);
            };
            if !(1..=MAX_CARD_BYTES).contains(&env.get_array_length(&source)?) {
                return Ok(JNI_FALSE);
            }
            let bytes = env.convert_byte_array(&source)?;
            Ok(SAVE.lock().unwrap().validate_source(&key, &bytes) as jboolean)
        })
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_org_miocube_onboarding_SaveActivity_completed(
        mut env: JNIEnv,
        _: JClass,
        key: JString,
        saved: jboolean,
    ) -> jboolean {
        jni_boundary(&mut env, JNI_FALSE, |env| {
            let Some(key) = nullable_string(env, &key)? else {
                return Ok(JNI_FALSE);
            };
            let mut slot = SAVE.lock().unwrap();
            let result = if saved == JNI_FALSE {
                slot.fail(&key, "恢复卡尚未保存。".into())
            } else {
                slot.register_delivery(&key)
            };
            Ok(result as jboolean)
        })
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_org_miocube_onboarding_SaveActivity_failed(
        mut env: JNIEnv,
        _: JClass,
        key: JString,
        message: JString,
    ) -> jboolean {
        jni_boundary(&mut env, JNI_FALSE, |env| {
            let Some(key) = nullable_string(env, &key)? else {
                return Ok(JNI_FALSE);
            };
            let Some(message) = nullable_string(env, &message)? else {
                return Ok(JNI_FALSE);
            };
            Ok(SAVE.lock().unwrap().fail(&key, message) as jboolean)
        })
    }

    pub fn take() -> Option<String> {
        VALUE.lock().expect("scanner result").take()
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_org_miocube_onboarding_ScanActivity_requested(
        mut env: JNIEnv,
        _: JClass,
    ) -> jboolean {
        jni_boundary(&mut env, JNI_FALSE, |_| {
            Ok(REQUESTED.swap(false, Ordering::AcqRel) as jboolean)
        })
    }

    const MAX_QR_PIXELS: jint = 1280 * 720;

    #[unsafe(no_mangle)]
    extern "system" fn Java_org_miocube_onboarding_ScanActivity_decode(
        mut env: JNIEnv,
        _: JClass,
        y_plane: JByteArray,
        width: jint,
        height: jint,
    ) -> jstring {
        jni_boundary(&mut env, std::ptr::null_mut(), |env| {
            let Some(expected) = width
                .checked_mul(height)
                .filter(|n| width > 0 && height > 0 && (1..=MAX_QR_PIXELS).contains(n))
            else {
                return Ok(std::ptr::null_mut());
            };
            if env.get_array_length(&y_plane)? != expected {
                return Ok(std::ptr::null_mut());
            }
            let bytes = env.convert_byte_array(&y_plane)?;
            match super::decode_qr(width as usize, height as usize, &bytes) {
                Some(code) if super::valid_link(&super::normalize_link(&code)) => {
                    jni_string(env, code)
                }
                _ => Ok(std::ptr::null_mut()),
            }
        })
    }

    // Decode is side-effect-free. Only the Activity's current generation may deliver.
    #[unsafe(no_mangle)]
    extern "system" fn Java_org_miocube_onboarding_ScanActivity_deliver(
        mut env: JNIEnv,
        _: JClass,
        code: JString,
    ) -> jboolean {
        jni_boundary(&mut env, JNI_FALSE, |env| {
            let Some(code) = nullable_string(env, &code)? else {
                return Ok(JNI_FALSE);
            };
            if !super::valid_link(&super::normalize_link(&code)) {
                return Ok(JNI_FALSE);
            }
            *VALUE.lock().expect("scanner result") = Some(code);
            Ok(1)
        })
    }
}

#[cfg(target_os = "android")]
nsh::ui_sets!(vec![ui_registry()]);
#[cfg(target_os = "android")]
nsh::main!(root());

#[cfg(test)]
mod icon_tests {
    #[test]
    fn windows_exe_ico_contains_all_adr_0033_frames() {
        let bytes = include_bytes!("../windows/miocube.ico");
        assert!(bytes.len() > 6, "miocube.ico header missing");
        let reserved = u16::from_le_bytes([bytes[0], bytes[1]]);
        let kind = u16::from_le_bytes([bytes[2], bytes[3]]);
        let count = u16::from_le_bytes([bytes[4], bytes[5]]);
        assert_eq!((reserved, kind, count), (0, 1, 5));
        let mut sizes = Vec::new();
        for idx in 0..count as usize {
            let entry = &bytes[6 + idx * 16..6 + (idx + 1) * 16];
            let width = if entry[0] == 0 {
                256u32
            } else {
                entry[0] as u32
            };
            let height = if entry[1] == 0 {
                256u32
            } else {
                entry[1] as u32
            };
            assert_eq!(width, height);
            sizes.push(width);
        }
        assert_eq!(sizes, vec![16, 24, 32, 48, 256]);
    }
}
