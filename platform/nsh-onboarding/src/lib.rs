mod clipboard;
#[cfg(any(windows, test, not(feature = "host-runtime")))]
mod desktop_input;
#[cfg(any(windows, test, not(feature = "host-runtime")))]
mod desktop_stream;
mod diagnostics;
pub use diagnostics::sanitize_diagnostic_text;
#[cfg(any(windows, test, not(feature = "host-runtime")))]
mod file_picker;
#[cfg(any(windows, test, not(feature = "host-runtime")))]
pub mod launch;
#[cfg(any(windows, test, not(feature = "host-runtime")))]
mod links;
mod node;
pub use node::{RuntimeMode, WorkerOptions, configure_worker_options};
#[cfg(any(windows, test, not(feature = "host-runtime")))]
mod shares;
#[cfg(test)]
mod ui_refresh_tests;
#[cfg(all(windows, feature = "host-runtime"))]
pub mod windows_share;
#[cfg(any(test, all(windows, feature = "host-runtime")))]
pub(crate) use miocube_share_ipc as windows_share_ipc;

use miocube_types::device::DeviceAction;
use node::{Action, Snapshot, Stage, Worker, worker};
use nsh_base::{button, input, theme};
use nsh_core::{
    element::{self, AnyElement, ImageSrc, dynamic, each, next_url_scheme_open, pick_paths, when},
    file_dialog::{FileFilter, OpenDialog},
    prelude::*,
};
use qrcodegen::{QrCode, QrCodeEcc};
use std::{path::PathBuf, time::Duration};

pub const APP_ID: &str = "org.miocube.onboarding";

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

#[derive(Clone, Copy)]
struct Ui {
    worker: &'static Worker,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    owner: Owner,
    state: Signal<Snapshot>,
    draft: Signal<String>,
    initial_alias: Signal<String>,
    alias_edit: Signal<Option<String>>,
    message: Signal<String>,
    tab: Signal<Tab>,
    confirmation: Signal<Option<(String, DeviceAction)>>,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    desktop_input: desktop_input::Panel,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    desktop_stream: desktop_stream::Panel,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    links: links::Panel,
    #[cfg(target_os = "android")]
    recovery_exported: Signal<bool>,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Tab {
    #[default]
    Devices,
    Add,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    Share,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    DesktopInput,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    DesktopStream,
    Clipboard,
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    Links,
}

impl Ui {
    fn send(&self, action: Action) {
        self.message.set(String::new());
        let _ = self.worker.sender.send(action);
    }

    fn current_alias_input(self) -> String {
        self.alias_edit.get().unwrap_or_else(|| {
            self.state.with(|state| {
                if state.has_device_alias {
                    state.display_name.clone().unwrap_or_default()
                } else {
                    String::new()
                }
            })
        })
    }

    fn edit_alias(self) -> AnyElement {
        view()
            .gap_2()
            .child(
                input()
                    .value(move || self.current_alias_input())
                    .placeholder("设备别名")
                    .on_change(move |value: &str| self.alias_edit.set(Some(value.to_owned()))),
            )
            .child(control("保存别名", move || {
                self.send(Action::SaveAlias(self.current_alias_input()))
            }))
            .child(when(
                move || self.state.with(|state| state.has_device_alias),
                move || {
                    control("使用机器名", move || {
                        self.alias_edit.set(None);
                        self.send(Action::UseSystemName);
                    })
                },
            ))
            .into_element()
    }

    fn load_link(&self, link: String) {
        let link = normalize_link(link.trim());
        if !valid_link(&link) {
            self.message.set("请提供完整邀请或配对二维码。".into());
            return;
        }
        self.draft.set(link);
        if self.state.get().stage == Stage::Ready {
            self.tab.set(Tab::Add);
        }
    }

    fn recovery(self) -> AnyElement {
        let passphrase = signal(String::new());
        view()
            .gap_3()
            .child(text("保存恢复卡").text_size(px(23.0)))
            .child(text("如果以后丢失管理员设备，可以用恢复卡找回网络管理权。"))
            .child(text("请设置口令以加密恢复卡，找回管理权时需要此口令。"))
            .child(
                input()
                    .masked(true)
                    .value(move || passphrase.get())
                    .placeholder("恢复卡加密口令")
                    .on_change(move |value: &str| passphrase.set(value.to_owned())),
            )
            .child(control("导出恢复卡", move || {
                let value = passphrase.get();
                if value.is_empty() {
                    self.message.set(node::RECOVERY_PASSPHRASE_REQUIRED.into());
                    return;
                }
                passphrase.set(String::new());
                self.export_recovery(value);
            }))
            .child(control("我已妥善保存", move || {
                #[cfg(target_os = "android")]
                if !self.recovery_exported.get() {
                    self.message.set("请先用系统保存窗口导出恢复卡。".into());
                    return;
                }
                self.send(Action::RecoverySaved)
            }))
            .into_element()
    }

    #[cfg(not(target_os = "android"))]
    fn export_recovery(self, passphrase: String) {
        spawn(async move {
            let dialog = nsh_core::file_dialog::SaveDialog::new()
                .file_name("MioCube-恢复卡.txt")
                .title("保存恢复卡");
            match element::pick_save_path(dialog).await {
                Ok(Some(path)) => self.send(Action::ExportRecovery {
                    path,
                    passphrase,
                    receipt: None,
                }),
                Ok(None) => (),
                Err(_) => self.message.set("无法打开保存窗口。".into()),
            }
        });
    }

    #[cfg(target_os = "android")]
    fn export_recovery(self, passphrase: String) {
        let Some(directory) = element::data_dir().or_else(platform_data) else {
            self.message.set("无法打开应用文件目录。".into());
            return;
        };
        spawn(async move {
            recovery_staging::remove_legacy_card(&directory);
            let filename = recovery_staging::next_staging_path(&directory);
            let (done, saved) = tokio::sync::oneshot::channel();
            self.send(Action::ExportRecovery {
                path: filename.clone(),
                passphrase,
                receipt: Some(done),
            });
            if !matches!(saved.await, Ok(Ok(()))) {
                let _ = std::fs::remove_file(&filename);
                self.message.set("无法导出恢复卡。".into());
                return;
            }
            if let Some(previous) = android::SAVE_PATH
                .lock()
                .expect("recovery export path")
                .replace(filename.clone())
            {
                let _ = std::fs::remove_file(previous);
            }
            if !element::open_url("miocube-onboarding-save://open").await {
                let mut guard = android::SAVE_PATH.lock().expect("recovery export path");
                if guard.as_ref() == Some(&filename) {
                    guard.take();
                }
                drop(guard);
                let _ = std::fs::remove_file(&filename);
                self.message.set("无法打开系统保存窗口。".into());
            }
        });
    }

    fn edit_code(self, live_admin: bool) -> AnyElement {
        #[cfg_attr(not(target_os = "android"), allow(unused_mut))]
        let mut buttons = view()
            .gap_2()
            .child(
                input()
                    .value(move || self.draft.get())
                    .placeholder("粘贴完整邀请链接或配对信息")
                    .on_change(move |value: &str| self.draft.set(value.to_owned())),
            )
            .child(control("从剪贴板粘贴", move || {
                spawn(async move {
                    self.load_link(element::clipboard_string().await);
                });
            }))
            .child(control("从二维码图片读取", move || {
                spawn(async move {
                    let dialog = OpenDialog::files()
                        .filter(FileFilter::new("二维码图片", ["png", "jpg", "jpeg"]));
                    if let Ok(Some(paths)) = pick_paths(dialog).await
                        && let Some(path) = paths.first()
                    {
                        match ::image::open(path).ok().and_then(|picture| {
                            let gray = picture.into_luma8();
                            decode_qr(gray.width() as usize, gray.height() as usize, gray.as_raw())
                        }) {
                            Some(value) => self.load_link(value),
                            None => self.message.set("图片里没有读到二维码。".into()),
                        }
                    }
                });
            }));
        #[cfg(target_os = "android")]
        {
            buttons = buttons.child(control("用相机扫描", move || {
                android::REQUESTED.store(true, std::sync::atomic::Ordering::Release);
                spawn(async move {
                    if !element::open_url("miocube-onboarding-scan://open").await {
                        android::REQUESTED.store(false, std::sync::atomic::Ordering::Release);
                        self.message.set("无法打开相机。".into());
                    }
                });
            }));
        }
        buttons
            .child(control(
                if live_admin {
                    "向这个设备发送邀请"
                } else {
                    "申请加入"
                },
                move || {
                    let code = normalize_link(self.draft.get().trim());
                    if live_admin {
                        self.send(Action::Deliver(code));
                    } else {
                        self.send(Action::Join(code, self.initial_alias.get()));
                    }
                },
            ))
            .into_element()
    }

    fn show_code(self, code: &str, label: &str) -> AnyElement {
        let code = code.replacen("miopunch://invite/", "miocube-onboarding://invite/", 1);
        let mut section = view().gap_2().child(text(label.to_owned()));
        if let Some(image_src) = code_image(&code) {
            section = section.child(image(image_src).w(px(268.0)).h(px(268.0)));
        }
        section
            .child(control("复制完整链接", move || {
                element::set_clipboard(code.clone());
                self.message.set("已复制。请只发给准备加入的设备。".into());
            }))
            .into_element()
    }

    fn ready(self) -> AnyElement {
        let tabs = view()
            .flex_row()
            .gap_2()
            .child(control("设备", move || self.tab.set(Tab::Devices)))
            .child(when(
                move || self.state.with(|state| state.administrator),
                move || control("添加设备", move || self.tab.set(Tab::Add)),
            ));
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        let tabs = tabs.child(control("分享文件", move || self.tab.set(Tab::Share)));
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        let tabs = tabs.child(control("键鼠共享", move || {
            self.tab.set(Tab::DesktopInput);
            self.state
                .with(|state| self.desktop_input.open(self, state));
        }));
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        let tabs = tabs.child(control("桌面串流", move || {
            self.tab.set(Tab::DesktopStream)
        }));
        let tabs = tabs
            .flex_wrap()
            .child(control("剪贴板", move || self.tab.set(Tab::Clipboard)));
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        let tabs = tabs.child(control("链路信息", move || self.tab.set(Tab::Links)));
        let active_tab = computed(move || {
            let tab = self.tab.get();
            if tab == Tab::Add && !self.state.with(|state| state.administrator) {
                Tab::Devices
            } else {
                tab
            }
        });
        view()
            .gap_3()
            .child(tabs)
            .child(diagnostics::strip(self))
            .child(dynamic(move || self.ready_page(active_tab.get())))
            .into_element()
    }

    fn ready_page(self, tab: Tab) -> AnyElement {
        match tab {
            Tab::Devices => self.devices(),
            Tab::Add => {
                let code = computed(move || self.state.with(|state| state.code.clone()));
                view()
                    .gap_3()
                    .child(control("显示邀请二维码", move || {
                        self.send(Action::Invite)
                    }))
                    .child(dynamic(move || {
                        code.with(|code| {
                            (!code.is_empty())
                                .then(|| self.show_code(code, "让新设备扫此码，或复制完整邀请。"))
                        })
                    }))
                    .child(text("也可以扫描新设备出示的配对码。"))
                    .child(self.edit_code(true))
                    .into_element()
            }
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            Tab::Share => shares::panel(self),
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            Tab::DesktopInput => self.desktop_input.render(self),
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            Tab::DesktopStream => self.desktop_stream.render(self),
            Tab::Clipboard => clipboard::panel(self),
            #[cfg(any(windows, test, not(feature = "host-runtime")))]
            Tab::Links => self.links.render(self),
        }
    }

    fn devices(self) -> AnyElement {
        let requests = computed(move || self.state.with(|state| state.requests.clone()));
        let devices = computed(move || self.state.with(|state| state.devices.clone()));
        view()
            .gap_3()
            .child(each(
                requests,
                |pending| (pending.applicant.clone(), pending.id.clone()),
                move |pending, _| self.pending_request(pending),
            ))
            .child(each(
                devices,
                |device| device.id.clone(),
                move |device, _| self.device_row(device),
            ))
            .child(dynamic(move || {
                let (device, action) = self.confirmation.get()?;
                let named_device = device.clone();
                let description = move || {
                    devices.with(|devices| {
                        let display_name = devices
                            .iter()
                            .find(|entry| entry.id == named_device)
                            .and_then(|entry| entry.display_name.as_deref());
                        format!(
                            "确认{} {}？",
                            action_label(action),
                            name_and_short_id(&named_device, display_name)
                        )
                    })
                };
                Some(
                    view().gap_2().child(text(description)).child(
                        view()
                            .flex_row()
                            .gap_2()
                            .child(control("确认", move || {
                                self.confirmation.set(None);
                                self.send(Action::Manage(device.clone(), action));
                            }))
                            .child(control("取消", move || self.confirmation.set(None))),
                    ),
                )
            }))
            .into_element()
    }

    fn pending_request(self, pending: ReadSignal<node::PendingRequest>) -> AnyElement {
        // `each` keys this row by applicant and request ID, which stay fixed for these actions.
        let decision = move |allow| {
            pending.with_untracked(|request| {
                self.send(Action::Decide(
                    request.applicant.clone(),
                    request.id.clone(),
                    allow,
                ));
            });
        };
        view()
            .p_3()
            .gap_2()
            .rounded(px(8.0))
            .bg(move || theme().muted)
            .child(text(move || {
                pending.with(|pending| {
                    let label =
                        name_and_short_id(&pending.applicant, pending.display_name.as_deref());
                    format!("设备 {label} 请求加入")
                })
            }))
            .child(text(move || {
                pending.with(|pending| format!("节点 ID：{}", pending.applicant))
            }))
            .child(
                view()
                    .flex_row()
                    .gap_2()
                    .child(control("允许加入", move || decision(true)))
                    .child(control("拒绝", move || decision(false))),
            )
            .into_element()
    }

    fn device_row(self, device: ReadSignal<node::Device>) -> AnyElement {
        let manage = move |action| {
            let id = device.with_untracked(|device| device.id.clone());
            control(action_label(action), move || {
                self.confirmation.set(Some((id.clone(), action)));
            })
        };
        let remote = move || device.with(|device| !device.own);
        let administrator = move || device.with(|device| device.administrator);
        view()
            .p_3()
            .gap_2()
            .rounded(px(8.0))
            .bg(move || theme().muted)
            .child(text(move || {
                device.with(|device| {
                    let role = if device.administrator {
                        "管理员"
                    } else {
                        "成员"
                    };
                    let name = if device.own {
                        "本机"
                    } else {
                        "已加入设备"
                    };
                    let label = name_and_short_id(&device.id, device.display_name.as_deref());
                    format!("{name} {label} · {role}")
                })
            }))
            .child(text(move || {
                device.with(|device| format!("节点 ID：{}", device.id))
            }))
            .child(when(move || !remote(), move || self.edit_alias()))
            .child(when(
                move || {
                    remote()
                        && self
                            .state
                            .with(|state| state.administrator && state.holds_genesis)
                },
                move || {
                    when(administrator, move || {
                        manage(DeviceAction::DemoteAdministrator)
                    })
                    .otherwise(move || manage(DeviceAction::AppointAdministrator))
                },
            ))
            .child(when(
                move || {
                    remote()
                        && self.state.with(|state| {
                            state.administrator && (state.holds_genesis || !administrator())
                        })
                },
                move || manage(DeviceAction::RemoveMember),
            ))
            .into_element()
    }

    fn screen(self, stage: Stage) -> AnyElement {
        match stage {
            Stage::Starting => text("正在打开节点…").into_element(),
            Stage::Unavailable => text("无法打开节点。").into_element(),
            Stage::Down => text("节点已停止。请运行 miocube up 重新上线。").into_element(),
            Stage::New => view()
                .gap_3()
                .child(
                    input()
                        .value(move || self.initial_alias.get())
                        .placeholder("设备别名（可选）")
                        .on_change(move |value: &str| self.initial_alias.set(value.to_owned())),
                )
                .child(control("创建我的网络", move || {
                    self.send(Action::Create(self.initial_alias.get()))
                }))
                .child(text("加入已有网络").text_size(px(23.0)))
                .child(self.edit_code(false))
                .child(control("显示配对二维码", move || {
                    self.send(Action::Pair(self.initial_alias.get()))
                }))
                .into_element(),
            Stage::Recovery => self.recovery(),
            Stage::Pairing => {
                let code = computed(move || self.state.with(|state| state.code.clone()));
                view()
                    .gap_3()
                    .child(dynamic(move || {
                        code.with(|code| self.show_code(code, "请管理员设备扫这个二维码。"))
                    }))
                    .child(control("取消配对", move || {
                        self.send(Action::CancelPair)
                    }))
                    .into_element()
            }
            Stage::Contacting | Stage::AwaitingApproval | Stage::Saving => view()
                .gap_3()
                .child(text(match stage {
                    Stage::Contacting => "正在联系邀请设备…",
                    Stage::AwaitingApproval => "已提交申请，等待管理员批准…",
                    Stage::Saving => "已批准，正在保存入网资料。",
                    _ => unreachable!(),
                }))
                .child(self.edit_alias())
                .into_element(),
            Stage::Rejected => view()
                .gap_3()
                .child(text("这次加入申请已被拒绝。"))
                .child(control("重新申请", move || self.send(Action::Retry)))
                .into_element(),
            Stage::Ready => self.ready(),
            Stage::Removed => text("本机已被移出网络。").into_element(),
            Stage::GuestEnded => text("来宾访问已结束。").into_element(),
        }
    }

    fn screen_region(self) -> AnyElement {
        let stage = computed(move || self.state.with(|state| state.stage.clone()));
        dynamic(move || self.screen(stage.get()))
    }
}

fn normalize_link(link: &str) -> String {
    link.replacen("miocube-onboarding://invite/", "miopunch://invite/", 1)
}

fn valid_link(link: &str) -> bool {
    link.starts_with("miopunch://invite/") || link.starts_with("miopunch://pair/")
}

fn action_label(action: DeviceAction) -> &'static str {
    match action {
        DeviceAction::AppointAdministrator => "设为管理员",
        DeviceAction::DemoteAdministrator => "撤销管理员",
        DeviceAction::RemoveMember => "移除设备",
        DeviceAction::Leave => "退出网络",
    }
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
    let ui = Ui {
        #[cfg(feature = "host-runtime")]
        worker: worker(base),
        #[cfg(not(feature = "host-runtime"))]
        worker: worker(),
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        owner: Owner::current(),
        state: signal(Snapshot::default()),
        draft: signal(String::new()),
        initial_alias: signal(String::new()),
        alias_edit: signal(None),
        message: signal(String::new()),
        tab: signal(Tab::Devices),
        confirmation: signal(None),
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        desktop_input: desktop_input::Panel::new(),
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        desktop_stream: desktop_stream::Panel::new(),
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        links: links::Panel::new(),
        #[cfg(target_os = "android")]
        recovery_exported: signal(false),
    };
    #[cfg(all(windows, feature = "host-runtime"))]
    if let Err(error) = windows_share::start_receiver(ui.worker.sender.clone()) {
        ui.message.set(error);
    }
    #[cfg(windows)]
    keep_window_background(ui);
    #[cfg(windows)]
    let tray_background_controls = signal(false);
    element::set_interval(Duration::from_millis(300), move || {
        let next = ui
            .worker
            .state
            .lock()
            .expect("onboarding view state")
            .clone();
        if next != ui.state.get() {
            #[cfg(windows)]
            {
                if next.external_share != ui.state.with(|state| state.external_share) {
                    ui.tab.set(Tab::Share);
                    element::desktop::main_window().focus();
                }
                let background_controls = next.runtime_mode.background_service_controls();
                if background_controls != tray_background_controls.get() {
                    tray_background_controls.set(background_controls);
                    apply_tray_menu(ui, background_controls);
                }
            }
            ui.state.set(next);
        }
        #[cfg(target_os = "android")]
        {
            if let Some(scanned) = android::take() {
                ui.load_link(scanned);
            }
            if let Some(saved) = android::SAVE_RESULT
                .lock()
                .expect("recovery export result")
                .take()
            {
                if saved {
                    ui.recovery_exported.set(true);
                    ui.message.set("恢复卡已写入你选的位置。".into());
                } else {
                    ui.message.set("恢复卡尚未保存。".into());
                }
            }
        }
    });
    spawn(async move {
        loop {
            let url = next_url_scheme_open().await;
            if url.starts_with("miocube-onboarding://invite/") {
                ui.load_link(url);
            }
        }
    });
    let content = move || {
        scroll().flex_1().child(
            view()
                .p_5()
                .gap_4()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .child(text("MioCube").text_size(px(32.0)))
                        .child(
                            view()
                                .px_2()
                                .py_1()
                                .rounded(px(6.0))
                                .bg(move || theme().muted)
                                .child(text(move || {
                                    ui.state.with(|state| state.runtime_mode.badge_label())
                                })),
                        ),
                )
                .child(ui.screen_region())
                .child(
                    text(move || {
                        let message = ui.message.get();
                        if message.is_empty() {
                            ui.state.get().message
                        } else {
                            message
                        }
                    })
                    .text_color(move || theme().muted_foreground),
                ),
        )
    };
    #[cfg(windows)]
    let content = {
        // Keep the OLE drop destination mounted while the share page refreshes.
        let sharing = computed(move || {
            ui.tab.get() == Tab::Share && ui.state.with(|s| s.stage == Stage::Ready)
        });
        dynamic(move || {
            let page = content();
            if sharing.get() {
                page.on_file_drop(move |event: &element::FileDropEvent| {
                    shares::accept_drop(ui, event)
                })
            } else {
                page
            }
        })
    };
    #[cfg(not(windows))]
    let content = content();
    view()
        .flex_1()
        .p_safe_area()
        .bg(move || theme().background)
        .text_color(move || theme().foreground)
        .child(content)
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
    window.on_close_press(|_| main_window().hide());
    let background_controls = ui
        .state
        .with_untracked(|state| state.runtime_mode.background_service_controls());
    apply_tray_menu(ui, background_controls);
}

#[cfg(windows)]
fn apply_tray_menu(ui: Ui, background_controls: bool) {
    use element::desktop::{MenuItem, main_window, quit, set_tray, tray};

    let items: Vec<MenuItem> = tray_menu_descriptors(background_controls)
        .into_iter()
        .map(|(label, action)| match action {
            TrayMenuAction::Open => MenuItem::new(label).on_select(|| main_window().focus()),
            TrayMenuAction::StartService => MenuItem::new(label)
                .on_select(move || ui.send(crate::node::Action::ControlBackgroundService(true))),
            TrayMenuAction::StopService => MenuItem::new(label)
                .on_select(move || ui.send(crate::node::Action::ControlBackgroundService(false))),
            TrayMenuAction::Quit => MenuItem::new(label).on_select(move || {
                let (done, closed) = tokio::sync::oneshot::channel();
                ui.send(crate::node::Action::Quit(done));
                ui.owner.run(|| {
                    spawn(async move {
                        match closed.await {
                            Ok(Ok(())) => quit(),
                            Ok(Err(error)) => ui.message.set(error),
                            Err(_) => ui.message.set("界面未能正常退出。".into()),
                        }
                    });
                });
            }),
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
    use nsh::jni::{
        JNIEnv,
        objects::{JByteArray, JClass},
        sys::{jboolean, jint, jstring},
    };
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };

    pub static REQUESTED: AtomicBool = AtomicBool::new(false);
    static VALUE: Mutex<Option<String>> = Mutex::new(None);
    pub static SAVE_PATH: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);
    pub static SAVE_RESULT: Mutex<Option<bool>> = Mutex::new(None);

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
        *SAVE_RESULT.lock().expect("recovery export result") = Some(saved != 0);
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
nsh::ui_sets!(vec![nsh_base::registry()]);
#[cfg(target_os = "android")]
nsh::main!(root());
