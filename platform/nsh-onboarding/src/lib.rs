mod clipboard;
mod cross_v3;
#[cfg(any(windows, test, not(feature = "host-runtime")))]
mod desktop_input;
#[cfg(any(windows, test, not(feature = "host-runtime")))]
mod desktop_stream;
mod device_detail_v3;
mod device_services_v3;
mod devices_v3;
mod diagnostics;
pub use diagnostics::sanitize_diagnostic_text;
#[cfg(any(windows, test, not(feature = "host-runtime")))]
mod file_picker;
#[cfg(any(windows, test, not(feature = "host-runtime")))]
pub mod launch;
#[cfg(any(windows, test, not(feature = "host-runtime")))]
mod links;
mod network_v3;
mod node;
mod onboarding_v3;
mod recovery_v3;
mod settings_v3;
pub use node::{RuntimeMode, WorkerOptions, configure_worker_options};
#[cfg(any(windows, test, not(feature = "host-runtime")))]
mod shares;
mod ui_icons;
mod ui_kit;
#[cfg(any(windows, test))]
mod ui_preferences;
#[cfg(test)]
mod ui_refresh_tests;
#[cfg(all(windows, feature = "host-runtime"))]
pub mod windows_share;
#[cfg(any(test, all(windows, feature = "host-runtime")))]
pub(crate) use miocube_share_ipc as windows_share_ipc;

use devices_v3::{DeviceDetailTab, DevicesHomeState, InboundFileOffer};
use network_v3::NetworkTab;
use node::{Action, Snapshot, Stage, Worker, worker};
use nsh_base::{button, theme};
use nsh_core::{
    Color,
    element::{self, AnyElement, ImageSrc, dynamic, next_url_scheme_open, when},
    prelude::*,
};
use onboarding_v3::QrCallbacks;
use qrcodegen::{QrCode, QrCodeEcc};
use std::{path::PathBuf, rc::Rc, time::Duration};
use ui_icons::{UiIcon, icon_view};
use ui_kit::{ButtonVariant, UiPalette, action_button, inline_note, modal_backdrop_card};

pub const APP_ID: &str = "org.miocube.onboarding";
const DEFAULT_CLOSE_TO_TRAY: bool = true;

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

#[derive(Clone, Copy)]
pub(crate) struct Ui {
    worker: &'static Worker,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    owner: Owner,
    state: Signal<Snapshot>,
    message: Signal<String>,
    route: Signal<Route>,
    cross_tab: Signal<cross_v3::CrossTab>,
    network_tab: Signal<NetworkTab>,
    detail_tab: Signal<DeviceDetailTab>,
    devices_home: DevicesHomeState,
    delivered_join_link: Signal<Option<String>>,
    pending_deep_link: Signal<Option<String>>,
    pairing_draft: Signal<String>,
    confirm_entry: Signal<bool>,
    overlay: Signal<Option<Overlay>>,
    close_to_tray: Signal<bool>,
    netcheck_expanded: Signal<bool>,
    #[cfg(windows)]
    preferences: Signal<Option<ui_preferences::UiPreferencesStore>>,
    #[cfg(windows)]
    external_share: Signal<Option<PendingExternalShare>>,
    #[cfg(windows)]
    quitting: Signal<bool>,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    desktop_input: desktop_input::Panel,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    desktop_stream: desktop_stream::Panel,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    links: links::Panel,
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct PendingExternalShare {
    previous_selection: Option<u64>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum Route {
    #[default]
    Devices,
    Device(String),
    Cross,
    Network,
    Settings,
    Diagnostics,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    Files(Option<String>),
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    Stream,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    Links,
}

#[derive(Clone, Copy, PartialEq)]
enum Overlay {
    AddOrShare,
    Invite,
    AlreadyJoined,
}

fn confirms_entry(stage: &Stage) -> bool {
    matches!(
        stage,
        Stage::New
            | Stage::Recovery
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
        Self {
            worker,
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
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
                search: signal(String::new()),
                scroll_offset: signal(Default::default()),
            },
            delivered_join_link: signal(None),
            pending_deep_link: signal(None),
            pairing_draft: signal(String::new()),
            overlay: signal(None),
            close_to_tray: signal(DEFAULT_CLOSE_TO_TRAY),
            netcheck_expanded: signal(false),
            #[cfg(windows)]
            preferences: signal(None),
            #[cfg(windows)]
            external_share: signal(None),
            #[cfg(windows)]
            quitting: signal(false),
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            desktop_input: desktop_input::Panel::new(),
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            desktop_stream: desktop_stream::Panel::new(),
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            links: links::Panel::new(),
        }
    }

    fn send(&self, action: Action) {
        self.message.set(String::new());
        if self.worker.sender.send(action).is_err() {
            self.message.set("后台节点未响应。".into());
        }
    }

    fn apply_snapshot(self, next: Snapshot) {
        if self.state.with_untracked(|current| current == &next) {
            return;
        }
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
            if stage_changed && confirms_entry(&next.stage) {
                self.confirm_entry.set(true);
            }
            if stage_changed && matches!(next.stage, Stage::Removed | Stage::GuestEnded) {
                self.navigate(Route::Devices);
                self.delivered_join_link.set(None);
            }
            self.state.set(next);
            self.route_deep_link();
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
                    element::desktop::main_window().focus();
                }
            }
        });
    }

    fn close_overlay(self) {
        self.overlay.set(None);
        self.pairing_draft.set(String::new());
    }

    fn navigate(self, route: Route) {
        element::batch(|| {
            self.close_overlay();
            if self.route.with_untracked(|current| current != &route) {
                self.route.set(route);
            }
        });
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

    #[cfg(any(windows, test, not(feature = "host-runtime")))]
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
            self.message.set("请提供完整邀请链接、访客链接或配对码。".into());
            return;
        }
        self.pending_deep_link.set(Some(link));
        self.route_deep_link();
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
        let join_link = link.starts_with("miopunch://invite/") || is_guest_link(&link);
        if stage == Stage::New && join_link {
            self.delivered_join_link.set(Some(link));
        } else if ready && !self.confirm_entry.get_untracked() {
            if is_guest_link(&link) {
                self.message.set("本机已在私有网中。请在支持访客访问的客户端中打开访客链接。".into());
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

    fn screen_region(self) -> AnyElement {
        let gallery = computed(move || {
            self.confirm_entry.get() || self.state.with(onboarding_v3::needs_onboarding)
        });
        when(gallery, move || {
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
                UiPalette::light(),
            )
        })
        .otherwise(move || self.workbench())
        .into_element()
    }

    fn workbench(self) -> AnyElement {
        let p = UiPalette::light();
        let routes = [
            ("设备", UiIcon::Devices, Route::Devices),
            ("跨屏", UiIcon::CrossScreen, Route::Cross),
            ("网络", UiIcon::Network, Route::Network),
            ("设置", UiIcon::Settings, Route::Settings),
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            ("文件传输", UiIcon::Folder, Route::Files(None)),
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            ("桌面串流", UiIcon::Monitor, Route::Stream),
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            ("链路信息", UiIcon::Link, Route::Links),
        ];
        let rail = routes.into_iter().enumerate().fold(
            view().flex_col().gap(px(4.0)).p(px(5.0)),
            |rail, (index, (label, icon, route))| {
                let target = route.clone();
                let selected = move || {
                    self.route.with(|active| match (active, &target) {
                        (Route::Device(_), Route::Devices)
                        | (Route::Diagnostics, Route::Settings) => true,
                        #[cfg(any(windows, test, not(feature = "host-runtime")))]
                        (Route::Files(_), Route::Files(_)) => true,
                        _ => active == &target,
                    })
                };
                rail.child((index == 4).then(|| view().h(px(1.0)).my_1().bg(p.border)))
                    .child(
                        button()
                            .accessibility_label(Some(SharedString::from(label)))
                            .selected(selected.clone())
                            .on_press(move || self.navigate(route.clone()))
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .w_full()
                            .h(px(48.0))
                            .gap(px(3.0))
                            .rounded(px(9.0))
                            .bg({
                                let selected = selected.clone();
                                move || {
                                    if selected() {
                                        p.bg_card
                                    } else {
                                        Color::TRANSPARENT
                                    }
                                }
                            })
                            .text_color(move || if selected() { p.accent } else { p.text_2 })
                            .hover(move |style| style.bg(p.bg_hover).text_color(p.text_1))
                            .focus_visible(move |style| {
                                style.outline(px(2.0)).outline_color(p.accent)
                            })
                            .child(icon_view(icon, 19.0, p.text_2).stroke_current())
                            .child(text(label).text_size(px(11.0))),
                    )
            },
        );
        let body = view()
            .flex_row()
            .flex_1()
            .min_h(px(0.0))
            .child(
                scroll()
                    .flex_shrink_0()
                    .w(px(ui_kit::RAIL_WIDTH))
                    .bg(p.bg_rail)
                    .border_r_1()
                    .border_r_color(p.border)
                    .child(rail),
            )
            .child(
                view()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .bg(p.bg_canvas)
                    .child(diagnostics::strip(self))
                    .child(dynamic(move || self.route_page(self.route.get(), p))),
            );
        view()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .child(body)
            .child(dynamic(move || {
                self.overlay
                    .get()
                    .map(|overlay| self.overlay_view(overlay, p))
            }))
            .into_element()
    }

    fn route_page(self, route: Route, p: UiPalette) -> AnyElement {
        match route {
            Route::Devices => {
                let inbound: Memo<Option<InboundFileOffer>> = computed(move || {
                    #[cfg(any(windows, test, not(feature = "host-runtime")))]
                    return self.state.with(|state| state.files.inbound_offer());
                    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
                    None
                });
                devices_v3::devices_view(
                    self.state,
                    self.devices_home,
                    inbound,
                    devices_v3::DevicesCallbacks {
                        actions: self.device_actions(),
                        open_detail: Rc::new(move |id, tab| self.open_detail(id, tab)),
                        show_inbound_offer: Rc::new(move |_offer| {
                            #[cfg(any(windows, test, not(feature = "host-runtime")))]
                            self.open_files(Some(_offer.peer_id.clone()));
                        }),
                        add_or_share: Some(Rc::new(move || {
                            self.overlay.set(Some(Overlay::AddOrShare))
                        })),
                    },
                    p,
                )
            }
            Route::Device(id) => device_detail_v3::device_detail_view(
                self.state,
                id,
                device_detail_v3::DeviceDetailMode::Member,
                self.detail_tab,
                device_detail_v3::DeviceDetailCallbacks {
                    actions: self.device_actions(),
                    back: Rc::new(move || self.navigate(Route::Devices)),
                    files: Rc::new(move |_id, mode| {
                        #[cfg(any(windows, test, not(feature = "host-runtime")))]
                        if matches!(mode, device_detail_v3::DeviceDetailMode::Member) {
                            return shares::peer_files_view(self, _id);
                        }
                        let _ = mode;
                        ui_kit::empty_state("文件不可用", "此会话未提供文件工作台。", p)
                            .into_element()
                    }),
                    diagnostics: Rc::new(move |_| diagnostics::diagnostics_panel(self)),
                    links: Rc::new(move |_id| {
                        #[cfg(any(windows, test, not(feature = "host-runtime")))]
                        return links::peer_links_view(self, _id.to_owned());
                        #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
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
            Route::Diagnostics => self.scrolling_page(diagnostics::diagnostics_panel(self)),
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            Route::Files(peer) => {
                let panel = match peer {
                    Some(peer) => shares::peer_files_view(self, peer),
                    None => shares::panel(self),
                };
                self.scrolling_page(panel)
            }
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            Route::Stream => self.scrolling_page(self.desktop_stream.render(self)),
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            Route::Links => self.scrolling_page(self.links.render(self)),
        }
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

    fn overlay_view(self, overlay: Overlay, p: UiPalette) -> AnyElement {
        let close = move || self.close_overlay();
        match overlay {
            Overlay::AddOrShare => modal_backdrop_card("添加设备或分享", close, p)
                .child(when(
                    move || self.state.with(|state| state.administrator),
                    move || view()
                        .flex_row()
                        .flex_wrap()
                        .gap_2()
                        .child(action_button("邀请新设备", ButtonVariant::Primary, true, move || {
                            self.show_invitation(String::new());
                        }, p))
                        .child(action_button("入网码与访客", ButtonVariant::Secondary, true, move || {
                            self.open_network(NetworkTab::Invites);
                        }, p)),
                ))
                .child(action_button("成员与审批", ButtonVariant::Secondary, true, move || {
                    self.open_network(NetworkTab::Members);
                }, p).self_start())
                .child({
                    #[cfg(any(windows, test, not(feature = "host-runtime")))]
                    let files = Some(action_button("发送文件", ButtonVariant::Secondary, true, move || {
                        self.open_files(None);
                    }, p).self_start());
                    #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
                    let files = None::<nsh_base::ButtonElement>;
                    files
                })
                .into_element(),
            Overlay::Invite => when(
                move || self.state.with(|state| state.administrator),
                move || network_v3::invitation_dialog(
                    self.state, self.dispatch(), QR, self.pairing_draft, close, p,
                ),
            ).into_element(),
            Overlay::AlreadyJoined => modal_backdrop_card("本机已在私有网中", close, p)
                .child(inline_note(
                    "本机已加入一个私有网，不能直接使用其他网络的邀请。请先在网络设置中确认是否需要退出当前私有网。",
                    ui_kit::Tone::Neutral,
                    p,
                ))
                .child(action_button("安全与恢复", ButtonVariant::Secondary, true, move || {
                    self.open_network(NetworkTab::Recovery);
                }, p).self_start())
                .into_element(),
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
                #[cfg(windows)]
                close_interface: Some(Rc::new(move || self.close_interface())),
                #[cfg(not(windows))]
                close_interface: None,
                #[cfg(windows)]
                quit: Some(Rc::new(move || self.quit())),
                #[cfg(not(windows))]
                quit: None,
                open_logs: Rc::new(move || diagnostics::open_log(self)),
                open_diagnostics: Rc::new(move || self.navigate(Route::Diagnostics)),
                open_safety: Rc::new(move || self.open_network(NetworkTab::Recovery)),
            },
            self.close_to_tray,
            self.netcheck_expanded,
        )
    }

    #[cfg(windows)]
    fn set_close_to_tray(self, enabled: bool) {
        let Some(store) = self.preferences.get_untracked() else {
            self.message.set("应用设置目录不可用。".into());
            return;
        };
        let prefs = ui_preferences::UiPreferences { close_to_tray: enabled };
        match store.save(&prefs) {
            Ok(()) => self.close_to_tray.set(enabled),
            Err(error) => self.message.set(format!(
                "无法保存窗口设置：{}",
                sanitize_diagnostic_text(&error.to_string())
            )),
        }
    }

    #[cfg(windows)]
    fn close_interface(self) {
        if self.close_to_tray.get_untracked() {
            element::desktop::main_window().hide();
        } else {
            self.quit();
        }
    }

    #[cfg(windows)]
    fn quit(self) {
        if self.quitting.get_untracked() {
            return;
        }
        let (done, closed) = tokio::sync::oneshot::channel();
        self.quitting.set(true);
        self.send(Action::Quit(done));
        self.owner.run(|| {
            spawn(async move {
                match closed.await {
                    Ok(Ok(())) => element::desktop::quit(),
                    result => {
                        self.quitting.set(false);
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

fn normalize_link(link: &str) -> String {
    let link = link.trim();
    for kind in ["invite/", "pair/", "guest/"] {
        if let Some(payload) = link
            .strip_prefix("miocube-onboarding://")
            .and_then(|path| path.strip_prefix(kind))
        {
            return format!("miopunch://{kind}{payload}");
        }
    }
    link.to_owned()
}

fn valid_link(link: &str) -> bool {
    ["miopunch://invite/", "miopunch://pair/", "miopunch://guest/"]
        .iter()
        .any(|prefix| {
            link.strip_prefix(*prefix)
                .is_some_and(|payload| !payload.is_empty())
        })
}

fn is_guest_link(link: &str) -> bool {
    ["miopunch://guest/", "miocube-onboarding://guest/"]
        .iter()
        .any(|prefix| link.trim().strip_prefix(*prefix).is_some_and(|payload| !payload.is_empty()))
}

fn short_id(value: &str) -> &str {
    value.get(..12).unwrap_or(value)
}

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

#[component]
pub fn App() -> impl IntoElement {
    #[cfg(target_os = "android")]
    {
        static STARTUP_CLEANUP: std::sync::Once = std::sync::Once::new();
        STARTUP_CLEANUP.call_once(|| {
            if let Some(directory) = element::data_dir().or_else(platform_data) {
                recovery_staging::cleanup_stale_staging_files(&directory);
            }
        });
    }
    #[cfg(feature = "host-runtime")]
    let Some(base) = element::data_dir().or_else(platform_data) else {
        return view().child(text("应用数据目录不可用。"));
    };
    #[cfg(feature = "host-runtime")]
    let worker = worker(base);
    #[cfg(not(feature = "host-runtime"))]
    let worker = worker();
    let ui = Ui::new(worker, Snapshot::default());
    ui_kit::apply_v3_theme(false);
    effect(move || ui.devices_home.width.set(element::window().width.0));
    #[cfg(all(windows, feature = "host-runtime"))]
    if let Err(error) = windows_share::start_receiver(ui.worker.sender.clone()) {
        ui.message.set(error);
    }
    #[cfg(windows)]
    {
        if let Some(path) = element::data_dir()
            .map(|dir| dir.join("ui-preferences.json"))
            .or_else(ui_preferences::default_user_prefs_path)
        {
            let store = ui_preferences::UiPreferencesStore::new(path);
            ui.close_to_tray.set(store.load().close_to_tray);
            ui.preferences.set(Some(store));
        }
        keep_window_background(ui);
        let background_controls = computed(move || {
            ui.state
                .with(|state| state.runtime_mode.background_service_controls())
        });
        effect(move || apply_tray_menu(ui, background_controls.get()));
    }
    element::set_interval(Duration::from_millis(300), move || {
        let next = ui
            .worker
            .state
            .lock()
            .expect("onboarding view state")
            .clone();
        ui.apply_snapshot(next);
        #[cfg(target_os = "android")]
        if let Some(scanned) = android::take() {
            ui.load_link(&scanned);
        }
    });
    spawn(async move {
        loop {
            let url = next_url_scheme_open().await;
            if url.starts_with("miocube-onboarding://") || is_guest_link(&url) {
                ui.load_link(&url);
            }
        }
    });

    let p = UiPalette::light();
    let feedback = computed(move || {
        let local = ui.message.get();
        if local.is_empty() {
            ui.state.with(|state| state.message.clone())
        } else {
            local
        }
    });
    view()
        .flex_1()
        .min_h(px(0.0))
        .p_safe_area()
        .bg(p.bg_canvas)
        .text_color(p.text_1)
        .text_size(px(13.5))
        .child(ui.screen_region())
        .child(when(
            move || !feedback.with(String::is_empty),
            move || {
                view()
                    .flex_shrink_0()
                    .px(px(18.0))
                    .py(px(7.0))
                    .border_t_1()
                    .border_t_color(p.border)
                    .bg(p.bg_card)
                    .child(
                        text(move || sanitize_diagnostic_text(&feedback.get()))
                            .text_color(p.text_2),
                    )
            },
        ))
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayMenuAction {
    Open,
    StartService,
    StopService,
    Quit,
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
pub fn tray_menu_descriptors(background_controls: bool) -> Vec<(&'static str, TrayMenuAction)> {
    if background_controls {
        vec![
            ("打开 MioCube", TrayMenuAction::Open),
            ("启动后台服务（需要管理员）", TrayMenuAction::StartService),
            ("停止后台服务（需要管理员）", TrayMenuAction::StopService),
            ("退出界面（保持后台服务运行）", TrayMenuAction::Quit),
        ]
    } else {
        vec![
            ("打开 MioCube", TrayMenuAction::Open),
            ("退出 MioCube", TrayMenuAction::Quit),
        ]
    }
}

#[cfg(any(windows, test, not(feature = "host-runtime")))]
pub fn tray_menu_labels(background_controls: bool) -> Vec<&'static str> {
    tray_menu_descriptors(background_controls)
        .into_iter()
        .map(|(label, _)| label)
        .collect()
}

#[cfg(windows)]
fn keep_window_background(ui: Ui) {
    use element::desktop::main_window;
    use nsh_core::desktop::WindowAttributes;

    let window = main_window();
    let mut attributes = WindowAttributes::default();
    attributes.close_on_press = Some(false);
    window.set(attributes);
    window.on_close_press(move |_| ui.close_interface());
}

#[cfg(windows)]
fn apply_tray_menu(ui: Ui, background_controls: bool) {
    use element::desktop::{MenuItem, main_window, set_tray, tray};

    let items: Vec<MenuItem> = tray_menu_descriptors(background_controls)
        .into_iter()
        .map(|(label, action)| match action {
            TrayMenuAction::Open => MenuItem::new(label).on_select(|| main_window().focus()),
            TrayMenuAction::StartService => MenuItem::new(label)
                .on_select(move || ui.send(crate::node::Action::ControlBackgroundService(true))),
            TrayMenuAction::StopService => MenuItem::new(label)
                .on_select(move || ui.send(crate::node::Action::ControlBackgroundService(false))),
            TrayMenuAction::Quit => MenuItem::new(label).on_select(move || ui.quit()),
        })
        .collect();
    let tooltip = if background_controls {
        "MioCube（服务模式）"
    } else {
        "MioCube"
    };
    set_tray(
        tray()
            .tooltip(tooltip)
            .on_click(|_| main_window().focus())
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
fn platform_data() -> Option<PathBuf> {
    #[cfg(target_os = "android")]
    return Some(PathBuf::from("/data/user/0/org.miocube.onboarding/files"));
    #[cfg(not(target_os = "android"))]
    std::env::var_os("LOCALAPPDATA").map(|path| PathBuf::from(path).join(APP_ID))
}

pub fn root() -> element::Root {
    element::Root::of::<App>().app_id(APP_ID)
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

#[cfg(target_os = "android")]
mod android {
    use super::{Action, Signal, element, recovery_staging, recovery_v3::Dispatch, spawn};
    use nsh_platform_android::jni::{
        JNIEnv,
        objects::{JByteArray, JClass},
        sys::{jboolean, jint, jstring},
    };
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };
    use tokio::sync::oneshot;

    static REQUESTED: AtomicBool = AtomicBool::new(false);
    static VALUE: Mutex<Option<String>> = Mutex::new(None);
    static SAVE_PATH: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);
    static SAVE_RESULT: Mutex<Option<oneshot::Sender<bool>>> = Mutex::new(None);

    pub(super) fn scan(error: Signal<String>) {
        REQUESTED.store(true, Ordering::Release);
        spawn(async move {
            if !element::open_url("miocube-onboarding-scan://open").await {
                REQUESTED.store(false, Ordering::Release);
                let _ = error.try_set("无法打开相机。".into());
            }
        });
    }

    pub(super) async fn save_recovery_card(
        send: Dispatch,
        passphrase: miocube_types::host_ipc::LocalApiSecret,
    ) -> Result<(), String> {
        let directory = element::data_dir()
            .or_else(super::platform_data)
            .ok_or("无法打开应用文件目录。")?;
        recovery_staging::remove_legacy_card(&directory);
        let path = recovery_staging::next_staging_path(&directory);
        let (done, written) = oneshot::channel();
        send(Action::ExportRecovery {
            path: path.clone(),
            passphrase,
            receipt: Some(done),
        });
        if !matches!(written.await, Ok(Ok(()))) {
            let _ = std::fs::remove_file(path);
            return Err("无法导出恢复卡。".into());
        }

        let (done, saved) = oneshot::channel();
        *SAVE_RESULT.lock().expect("recovery export result") = Some(done);
        *SAVE_PATH.lock().expect("recovery export path") = Some(path.clone());
        if !element::open_url("miocube-onboarding-save://open").await {
            SAVE_RESULT.lock().expect("recovery export result").take();
            SAVE_PATH.lock().expect("recovery export path").take();
            let _ = std::fs::remove_file(path);
            return Err("无法打开系统保存窗口。".into());
        }
        if matches!(saved.await, Ok(true)) {
            Ok(())
        } else {
            Err("恢复卡尚未保存。".into())
        }
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_org_miocube_onboarding_SaveActivity_requestedFile(
        env: JNIEnv,
        _: JClass,
    ) -> jstring {
        let Some(path) = SAVE_PATH.lock().expect("recovery export path").take() else {
            return std::ptr::null_mut();
        };
        match env.new_string(path.to_string_lossy()) {
            Ok(value) => value.into_raw(),
            Err(_) => {
                let _ = std::fs::remove_file(&path);
                if let Some(done) = SAVE_RESULT.lock().expect("recovery export result").take() {
                    let _ = done.send(false);
                }
                std::ptr::null_mut()
            }
        }
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_org_miocube_onboarding_SaveActivity_completed(
        _: JNIEnv,
        _: JClass,
        saved: jboolean,
    ) {
        if let Some(done) = SAVE_RESULT.lock().expect("recovery export result").take() {
            let _ = done.send(saved != 0);
        }
    }

    pub fn take() -> Option<String> {
        VALUE.lock().expect("scanner result").take()
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_org_miocube_onboarding_ScanActivity_requested(
        _: JNIEnv,
        _: JClass,
    ) -> jboolean {
        REQUESTED.swap(false, Ordering::AcqRel) as jboolean
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_org_miocube_onboarding_ScanActivity_decode(
        env: JNIEnv,
        _: JClass,
        image: JByteArray,
        width: jint,
        height: jint,
    ) -> jstring {
        let result = env.convert_byte_array(&image).ok().and_then(|bytes| {
            let (width, height) = (width as usize, height as usize);
            super::decode_qr(width, height, bytes.get(..width.checked_mul(height)?)?)
        });
        let Some(code) = result else {
            return std::ptr::null_mut();
        };
        if !super::valid_link(&super::normalize_link(&code)) {
            return std::ptr::null_mut();
        }
        *VALUE.lock().expect("scanner result") = Some(code.clone());
        env.new_string(code)
            .map(|s| s.into_raw())
            .unwrap_or_default()
    }
}

#[cfg(target_os = "android")]
nsh_platform_android::ui_sets!(vec![nsh_base::registry()]);
#[cfg(target_os = "android")]
nsh_platform_android::main!(root());
