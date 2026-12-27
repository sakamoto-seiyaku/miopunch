//! Active-console companion only. OS identifiers, activation nonces and
//! notification content are never published through the service snapshot.

#[cfg(windows)]
pub(crate) use desktop::{apply_drawer_recovery, start_companion};
#[cfg(windows)]
pub use desktop::{drain_drawer, drawer_session, submit};

/// Machine-wide identity written by the installer and read by the companion.
pub const TOAST_SHORTCUT_NAME: &str = "MioCube.lnk";
pub const TOAST_AUMID: &str = "MioCube.Desktop.Companion";
pub const TOAST_ACTIVATOR_CLSID: u128 = 0x742484b1_611b_4db4_b0cf_0ecb8e3fba79;

/// Canonical braced registry spelling of the COM class identifier.
pub fn toast_activator_clsid() -> String {
    let n = TOAST_ACTIVATOR_CLSID;
    format!(
        "{{{:08x}-{:04x}-{:04x}-{:04x}-{:012x}}}",
        (n >> 96) as u32,
        (n >> 80) as u16,
        (n >> 64) as u16,
        (n >> 48) as u16,
        n & 0xffff_ffff_ffff,
    )
}

pub fn matches_toast_shortcut(app_id: Option<&str>, activator: Option<u128>) -> bool {
    app_id == Some(TOAST_AUMID) && activator == Some(TOAST_ACTIVATOR_CLSID)
}

mod model {
    use miocube_core::notifications::{NotificationDrawer, NotificationOrigin, prepare_post};
    use miocube_types::{
        NodeId,
        notifications::{
            NotificationActionOutcomeDto as Outcome, NotificationCapabilityState as Capability,
            NotificationHostCommand as Command, NotificationHostEvent as Event, *,
        },
    };
    use std::{
        collections::{BTreeMap, HashMap},
        time::{Duration, Instant},
    };

    const SETTING_NOT_FOUND: i32 = 0x80070490_u32 as i32;

    pub(super) fn toast_permission(
        setting: Result<i32, i32>,
        switches: impl FnOnce() -> (Option<u32>, Option<u32>),
    ) -> Result<(), NotificationCapabilityState> {
        use NotificationCapabilityState::{PermissionRequired, Unsupported};
        match setting {
            Ok(0) => Ok(()),
            Ok(1..=4) => Err(PermissionRequired),
            // On a fresh unpackaged AUMID, Setting can be absent until the first Show.
            Err(SETTING_NOT_FOUND) => match switches() {
                (Some(0), _) | (_, Some(0)) => Err(PermissionRequired),
                _ => Ok(()),
            },
            Ok(_) | Err(_) => Err(Unsupported),
        }
    }

    // AUMID, creation time and ToastGeneric text cannot establish the
    // notification class, dismissibility, activity or privacy state.
    pub(super) fn toast_origin() -> NotificationOrigin {
        NotificationOrigin::default()
    }

    pub(super) fn allowed_app(app: &str) -> bool {
        let lower = app.to_ascii_lowercase();
        !lower.is_empty()
            && !lower.starts_with("windows.")
            && !lower.starts_with("microsoft.windows.")
            && ![
                "miocube",
                "mirror",
                "yourphone",
                "phonelink",
                "mobiledevices",
                "kdeconnect",
                "pushbullet",
                "intelunison",
                "windowsalarms",
                "windows.camera",
                "xboxgame",
                "zunemusic",
                "windowsmaps",
                "shellexperiencehost",
            ]
            .iter()
            .any(|name| lower.contains(*name))
    }

    pub(super) type Snapshot = BTreeMap<u32, (i64, Option<NotificationPostDto>)>;

    struct Record {
        created: i64,
        lifetime: NotificationCounter,
        revision: NotificationCounter,
        value: Option<NotificationPostDto>,
        baseline: bool,
    }

    #[derive(Default)]
    pub(super) struct Diff {
        baseline_seen: bool,
        next: u64,
        records: BTreeMap<u32, Record>,
    }

    impl Diff {
        // Never export the initial snapshot, even when a baseline key updates.
        pub(super) fn update(
            &mut self,
            user_session: NotificationCounter,
            snapshot: Snapshot,
        ) -> Vec<NotificationHostEvent> {
            let mut events = Vec::new();
            self.records.retain(|id, old| {
                let present = snapshot
                    .get(id)
                    .is_some_and(|(created, _)| old.created == *created);
                if !present && !old.baseline && old.revision.0 != 0 {
                    events.push(NotificationHostEvent::Remove {
                        user_session,
                        lifetime: old.lifetime,
                    });
                }
                present
            });
            for (id, (created, value)) in snapshot {
                let record = self.records.entry(id).or_insert_with(|| {
                    self.next += 1;
                    Record {
                        created,
                        lifetime: NotificationCounter(self.next),
                        revision: NotificationCounter(0),
                        value: None,
                        baseline: !self.baseline_seen,
                    }
                });
                if record.baseline {
                    continue;
                }
                let value = value.filter(|v| allowed_app(&v.app_id)).and_then(|mut v| {
                    v.lifetime = record.lifetime;
                    v.revision = NotificationCounter(1);
                    prepare_post(
                        v,
                        &NotificationPreferencesDto {
                            enabled: true,
                            ..Default::default()
                        },
                        true,
                        true,
                    )
                });
                if record.value == value {
                    continue;
                }
                record.value = value.clone();
                record.revision.0 += 1;
                // An ineligible update retracts content; it is not an OS removal.
                let mut post = value.unwrap_or_else(|| NotificationPostDto {
                    lifetime: record.lifetime,
                    revision: record.revision,
                    app_id: String::new(),
                    app_name: String::new(),
                    title: None,
                    preview: None,
                    source: NotificationSourceKind::Unknown,
                    ongoing: false,
                    foreground_service: false,
                    clearable: false,
                    private_or_hidden: true,
                    sensitive: true,
                    single_remote_input: false,
                });
                post.revision = record.revision;
                events.push(NotificationHostEvent::Post { user_session, post });
            }
            self.baseline_seen = true;
            events
        }

        pub(super) fn find(
            &self,
            lifetime: NotificationCounter,
            revision: NotificationCounter,
        ) -> Option<(u32, i64, &NotificationPostDto)> {
            self.records.iter().find_map(|(&id, row)| {
                if row.lifetime != lifetime || row.revision != revision {
                    return None;
                }
                Some((id, row.created, row.value.as_ref()?))
            })
        }
    }

    pub(super) fn tag_group(item: &NotificationFeedItemDto) -> (String, String) {
        let mut h = blake3::Hasher::new();
        h.update(item.origin_device_id.as_bytes());
        h.update(&item.epoch.0);
        h.update(&item.card.item_id.0);
        let id = h.finalize().to_hex();
        (id[..16].into(), id[16..32].into())
    }

    fn escape(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace(char::from(39), "&apos;")
    }

    // Windows may retain history. Only static labels and an ephemeral,
    // revision-specific opaque callback key are safe to put into this XML.
    pub(super) fn xml(key: &str, actions: &[NotificationActionDto], sound_enabled: bool) -> String {
        let key = escape(key);
        let mut body = format!(
            r#"<toast launch="click:{key}"><visual><binding template="ToastGeneric"><text>MioCube</text><text>收到一条跨设备通知</text></binding></visual>"#
        );
        if !sound_enabled {
            body.push_str(r#"<audio silent="true"/>"#);
        }
        body.push_str("<actions>");
        if actions
            .iter()
            .any(|a| a.kind == NotificationActionKind::Reply)
        {
            body.push_str(&format!(r#"<input id="reply" type="text" placeHolderContent="回复"/><action content="回复" arguments="reply:{key}" hint-inputId="reply"/>"#));
        }
        body.push_str(&format!(
            r#"<action content="仅在这里隐藏" arguments="hide:{key}"/>"#
        ));
        if actions
            .iter()
            .any(|a| a.kind == NotificationActionKind::Dismiss)
        {
            body.push_str(&format!(
                r#"<action content="在来源设备清除" arguments="dismiss:{key}"/>"#
            ));
        }
        body.push_str("</actions></toast>");
        body
    }

    pub(super) fn intent(
        verb: &str,
        text: Option<String>,
        actions: &[NotificationActionDto],
    ) -> Option<NotificationIntent> {
        let action = match verb {
            "click" => return Some(NotificationIntent::Click),
            "hide" => return Some(NotificationIntent::HideLocal),
            "dismiss" => NotificationAction::Dismiss,
            "reply" => {
                let text = text?;
                if text.trim().is_empty()
                    || text.len() > miocube_core::notifications::MAX_REPLY_BYTES
                    || miocube_core::notifications::is_sensitive(&text)
                {
                    return None;
                }
                NotificationAction::Reply { text }
            }
            _ => return None,
        };
        let action_id = actions.iter().find(|a| a.kind == action.kind())?.action_id;
        Some(NotificationIntent::Act { action_id, action })
    }

    pub(super) struct Activation {
        pub(super) args: String,
        pub(super) reply: Option<String>,
    }

    pub(super) trait ToastPort {
        fn permission(&self) -> Result<(), Capability>;
        fn show(&self, key: &(String, String), body: &str, popup: bool) -> Result<(), Capability>;
        fn remove(&self, key: &(String, String)) -> bool;
        fn unregister(&mut self) -> bool;
    }

    struct Card {
        item: NotificationFeedItemDto,
        nonce: Option<String>,
        presented: bool,
        expires: Instant,
        actions_until: Instant,
    }

    #[derive(Default)]
    pub(super) struct Presenter {
        pub(super) toasts: Option<Box<dyn ToastPort>>,
        cards: HashMap<(String, String), Card>,
        incomplete: bool,
    }

    impl Presenter {
        // Invalidate activation keys before entering COM. Keep failures
        // across Configure/lock edges until this lane is finally stopped.
        pub(super) fn retire(&mut self) {
            self.remove(|_| true);
            if let Some(mut port) = self.toasts.take() {
                self.incomplete |= !port.unregister();
            }
        }

        pub(super) fn refresh_popup(
            &mut self,
            open: impl FnOnce() -> Result<Box<dyn ToastPort>, Capability>,
        ) -> Capability {
            let result = if let Some(port) = &self.toasts {
                port.permission()
            } else {
                open().map(|port| self.toasts = Some(port))
            };
            match result {
                Ok(()) => Capability::Ready,
                Err(state) => {
                    self.retire();
                    state
                }
            }
        }

        pub(super) fn stop(self, lane: &crate::windows_service::collab_bridge::NotificationLane) {
            lane.stop();
            self.finish(|| lane.confirm_cleared());
        }

        pub(super) fn finish(mut self, cleared: impl FnOnce()) {
            self.retire();
            if !self.incomplete {
                cleared();
            }
        }

        fn remove(&mut self, matches: impl Fn(&NotificationFeedItemDto) -> bool) {
            self.cards.retain(|key, card| {
                if !matches(&card.item) {
                    return true;
                }
                card.nonce = None;
                if card.presented {
                    self.incomplete |= !self.toasts.as_ref().is_some_and(|port| port.remove(key));
                }
                false
            });
        }

        pub(super) fn apply(&mut self, command: &Command) -> bool {
            match command {
                Command::Show {
                    item,
                    popup,
                    sound_enabled,
                    ..
                } => {
                    let key = tag_group(item);
                    let replace = self.cards.get(&key).is_some_and(|c| c.presented);
                    let nonce = format!("{:032x}", rand::random::<u128>());
                    let now = Instant::now();
                    let mut card = Card {
                        item: item.clone(),
                        nonce: None,
                        presented: false,
                        expires: now + Duration::from_millis(item.remaining_ms.into()),
                        actions_until: now + Duration::from_millis(item.action_remaining_ms.into()),
                    };
                    let mut ok = true;
                    if let Some(toasts) = &self.toasts
                        && (*popup || replace)
                    {
                        ok = toasts
                            .show(&key, &xml(&nonce, &item.card.actions, *sound_enabled), *popup)
                            .is_ok();
                        if ok {
                            card.nonce = Some(nonce);
                            card.presented = true;
                        } else {
                            self.incomplete |= !toasts.remove(&key);
                        }
                    }
                    self.cards.insert(key, card);
                    return ok;
                }
                Command::Hide {
                    origin_device_id,
                    epoch,
                    item_id,
                    ..
                } => self.remove(|item| {
                    item.origin_device_id == *origin_device_id
                        && item.epoch == *epoch
                        && item.card.item_id == *item_id
                }),
                Command::ClearScope {
                    origin_device_id,
                    epoch,
                    ..
                } => self.remove(|item| {
                    item.origin_device_id == *origin_device_id && item.epoch == *epoch
                }),
                _ => (),
            }
            true
        }

        pub(super) fn expired(&self, session: NotificationCounter, now: Instant) -> Vec<Command> {
            self.cards
                .values()
                .filter(|card| card.expires <= now)
                .map(|card| Command::Hide {
                    user_session: session,
                    origin_device_id: card.item.origin_device_id,
                    epoch: card.item.epoch,
                    item_id: card.item.card.item_id,
                })
                .collect()
        }

        pub(super) fn activate(
            &mut self,
            user_session: NotificationCounter,
            activation: Activation,
        ) -> Option<Event> {
            let (verb, nonce) = activation.args.split_once(':')?;
            let card = self
                .cards
                .values_mut()
                .find(|c| c.nonce.as_deref() == Some(nonce))?;
            if Instant::now() >= card.expires {
                return None;
            }
            let item = &card.item;
            let intent = intent(verb, activation.reply, &item.card.actions)?;
            if matches!(intent, NotificationIntent::Act { .. })
                && Instant::now() >= card.actions_until
            {
                return None;
            }
            card.nonce = None;
            Some(Event::Intent {
                user_session,
                origin_device_id: item.origin_device_id,
                epoch: item.epoch,
                item_id: item.card.item_id,
                revision: item.card.revision,
                intent,
            })
        }
    }

    pub(super) struct DrawerProjection {
        user_session: NotificationCounter,
        visible: NotificationDrawer,
        events: Vec<NotificationDrawerEvent>,
    }

    impl DrawerProjection {
        pub(super) fn new(user_session: NotificationCounter) -> Self {
            Self {
                user_session,
                visible: NotificationDrawer::new(user_session),
                events: Vec::new(),
            }
        }

        pub(super) fn observe(&mut self, now_ms: u64, command: &Command) -> bool {
            if !self.visible.observe(now_ms, command) {
                return false;
            }
            if let Some(event) = NotificationDrawerEvent::from_command(self.user_session, command) {
                // Preserve receipt order around a clear, including a terminal
                // result for an action whose card is no longer visible.
                if self.events.len() >= 64 {
                    return false;
                }
                self.events.push(event);
            }
            true
        }

        /// Call once for the ordered, authoritative LiveSet handoff, even if
        /// empty. Incremental silent Show has no recovery-boundary semantics.
        pub(super) fn replace_scope(
            &mut self,
            now_ms: u64,
            user_session: NotificationCounter,
            origin_device_id: NodeId,
            epoch: NotificationId,
            items: Vec<NotificationFeedItemDto>,
        ) -> bool {
            self.visible
                .replace_scope(now_ms, user_session, origin_device_id, epoch, items)
        }

        pub(super) fn read(&mut self, now_ms: u64) -> NotificationDrawerSnapshot {
            NotificationDrawerSnapshot {
                user_session: self.user_session,
                items: self.visible.snapshot(now_ms),
                events: std::mem::take(&mut self.events),
            }
        }
    }

    pub(super) struct PendingInvocation {
        pub(super) key: NotificationInvocation,
        pub(super) deadline: Instant,
        pub(super) sent: Instant,
    }

    impl PendingInvocation {
        pub(super) fn permit(
            self,
            decision: NotificationInvocationDecision,
        ) -> Result<Instant, Outcome> {
            use NotificationInvocationDecision::*;
            match decision {
                Denied => Err(Outcome::Denied),
                Stale => Err(Outcome::Stale),
                Allowed { remaining_ms } => {
                    // Charge the full round trip; neither queue can extend
                    // the right handed to the original Invoke.
                    let deadline = self
                        .deadline
                        .min(self.sent + Duration::from_millis(remaining_ms.get().into()));
                    (Instant::now() < deadline)
                        .then_some(deadline)
                        .ok_or(Outcome::Stale)
                }
            }
        }
    }
}

#[cfg(windows)]
mod desktop {
    use super::{
        TOAST_ACTIVATOR_CLSID, TOAST_AUMID, TOAST_SHORTCUT_NAME, matches_toast_shortcut, model::*,
    };
    use crate::windows_service::{
        collab_bridge::NotificationLane, collab_proto::NotificationFrame as Frame,
        user_bridge::current_windows_session_id,
    };
    use miocube_types::NodeId;
    use miocube_types::notifications::{
        NotificationActionOutcomeDto as Outcome, NotificationCapabilityState as Capability,
        NotificationHostCommand as Command, NotificationHostEvent as Event, *,
    };
    use std::{
        ffi::c_void,
        ptr,
        sync::{
            Arc, Mutex,
            mpsc::{SyncSender, sync_channel},
        },
        time::{Duration, Instant},
    };
    use tokio_util::sync::CancellationToken;
    use windows::Win32::{
        Foundation::{
            CLASS_E_NOAGGREGATION, E_INVALIDARG, E_POINTER, E_UNEXPECTED, ERROR_FILE_NOT_FOUND,
            ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, HWND, LPARAM, LRESULT, PROPERTYKEY, WPARAM,
        },
        System::{
            Com::{
                CLSCTX_LOCAL_SERVER, CoRegisterClassObject, CoRevokeClassObject, CoTaskMemFree,
                IClassFactory, IClassFactory_Impl, REGCLS_MULTIPLEUSE,
                StructuredStorage::{
                    PROPVARIANT, PropVariantClear, PropVariantToGUID, PropVariantToStringAlloc,
                },
            },
            LibraryLoader::GetModuleHandleW,
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
            RemoteDesktop::*,
        },
        UI::{
            Shell::{
                CSIDL_COMMON_PROGRAMS, SHGetFolderPathW, SetCurrentProcessExplicitAppUserModelID,
            },
            WindowsAndMessaging::*,
        },
    };
    use windows_core::{
        BOOL, GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, PWSTR, Ref, implement,
        interface, w,
    };

    const ACTIVATOR: GUID = GUID::from_u128(TOAST_ACTIVATOR_CLSID);
    const POPUP_REFRESH: Duration = Duration::from_secs(5);

    // Only the Win32 projection is enabled in the workspace. These are the
    // WinRT ABI prefixes used below, in Windows.winmd order. Unused slots
    // occupy one pointer each. All returned references are owned on this MTA.
    type Raw = *mut c_void;
    type Get<T> = unsafe extern "system" fn(Raw, *mut Option<T>) -> HRESULT;
    type Create<T> = unsafe extern "system" fn(Raw, Raw, *mut Option<T>) -> HRESULT;
    type StringGetter = unsafe extern "system" fn(Raw, *mut HSTRING) -> HRESULT;
    type Set = unsafe extern "system" fn(Raw, Raw) -> HRESULT;
    type Number = unsafe extern "system" fn(Raw, *mut u32) -> HRESULT;
    type Indexed<T> = unsafe extern "system" fn(Raw, u32, *mut Option<T>) -> HRESULT;

    #[link(name = "runtimeobject")]
    unsafe extern "system" {
        fn RoInitialize(kind: u32) -> HRESULT;
        fn RoUninitialize();
        fn RoActivateInstance(name: Raw, object: *mut Option<IUnknown>) -> HRESULT;
        fn RoGetActivationFactory(name: Raw, id: *const GUID, factory: *mut Raw) -> HRESULT;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentPackageFullName(size: *mut u32, name: *mut u16) -> i32;
        fn OutputDebugStringW(message: PCWSTR);
    }
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetPropertyStoreFromParsingName(
            path: PCWSTR,
            context: Raw,
            flags: u32,
            iid: *const GUID,
            store: *mut Option<PropertyStore>,
        ) -> HRESULT;
    }

    macro_rules! winrt {
        ($name:ident, $table:ident, $iid:literal, $($field:ident: $ty:ty),+ $(,)?) => {
            windows_core::imp::define_interface!($name, $table, $iid);
            #[repr(C)]
            pub struct $table {
                base: windows_core::IInspectable_Vtbl,
                $($field: $ty,)+
            }
        };
    }

    windows_core::imp::define_interface!(
        PropertyStore,
        PropertyVtbl,
        0x886d8eeb_8cf2_4446_8d02_cdba1dbdcf99
    );
    #[repr(C)]
    pub struct PropertyVtbl {
        base: windows_core::IUnknown_Vtbl,
        skip: [usize; 2],
        value: unsafe extern "system" fn(Raw, *const PROPERTYKEY, *mut PROPVARIANT) -> HRESULT,
    }
    // windows 0.62.2: IInspectable occupies slots 0..=5. NotificationSetting is i32.
    winrt!(Manager, ManagerVtbl, 0x50ac103f_d235_4598_bbef_98fe4d1a3ad4,
        create_default:usize, for_app:Create<Notifier>, template:usize);
    winrt!(Manager2, Manager2Vtbl, 0x7ab93c52_0e48_4750_ba9d_1a4113981847,
        history: Get<History>);
    winrt!(History, HistoryVtbl, 0x5caddc63_01d3_4c97_986f_0533483fee14,
        remove_group:usize, remove_group_with_id:usize,
        remove_grouped_tag_with_id:unsafe extern "system" fn(Raw,Raw,Raw,Raw)->HRESULT,
        remove_grouped_tag:usize, remove:usize, clear:usize, clear_with_id:usize);
    winrt!(Notifier, NotifierVtbl, 0x75927b93_03f3_41ec_91d3_6e5bac1b38e7,
        show:Set, hide:Set, setting:unsafe extern "system" fn(Raw,*mut i32)->HRESULT,
        add_to_schedule:usize, remove_from_schedule:usize, scheduled:usize);
    winrt!(ToastFactory, ToastFactoryVtbl, 0x04124b20_82c6_4229_b109_fd9ed4662b53,
        create:Create<IUnknown>);
    winrt!(Toast2, Toast2Vtbl, 0x9dfb9fd1_143a_490e_90bf_b9fba7132de7,
        tag:Set, get_tag:usize, group:Set, get_group:usize,
        suppress:unsafe extern "system" fn(Raw,bool)->HRESULT, get_suppress:usize);
    winrt!(XmlIo, XmlIoVtbl, 0x6cd0e74e_ee65_4489_9ebf_ca43e87ba637,
        load:Set, load_with_settings:usize, save_to_file_async:usize);
    winrt!(XmlDoc, XmlDocVtbl, 0xf7f3a506_1e87_42d6_bcfb_b8c809fa5494, unused:[usize;17]);

    winrt!(ListenerStatics, ListenerStaticsVtbl, 0xff6123cf_4386_4aa3_b73d_b804e5b63b23,
        current:Get<Listener>);
    winrt!(Listener, ListenerVtbl, 0x62553e41_8a06_4cef_8215_6033a5be4b03,
        request:usize, access:Number, changes:[usize;2], list:Indexed<Operation>,
        single:Indexed<UserNotification>, clear:usize,
        remove:unsafe extern "system" fn(Raw,u32)->HRESULT);
    winrt!(AsyncInfo, AsyncInfoVtbl, 0x00000036_0000_0000_c000_000000000046,
        id:usize, status:Number, error:usize, cancel:unsafe extern "system" fn(Raw)->HRESULT);
    winrt!(UserNotification, UserNotificationVtbl, 0xadf7e52f_4e53_42d5_9c33_eb5ea515b23e,
        notification:Get<Notification>, app:Get<AppInfo>, id:Number,
        created:unsafe extern "system" fn(Raw,*mut i64)->HRESULT);
    winrt!(AppInfo, AppInfoVtbl, 0xcf7f59b3_6a09_4de8_a6c0_5792d56880d1,
        id:usize, app_id:StringGetter, display:Get<AppDisplay>);
    winrt!(AppDisplay, AppDisplayVtbl, 0x1aeb1103_e4d4_41aa_a4f6_c4a276e79eac, name:StringGetter);
    winrt!(Notification, NotificationVtbl, 0x108037fe_eb76_4f82_97bc_da07530a2e20,
        expiry:[usize;2], visual:Get<Visual>);
    winrt!(Visual, VisualVtbl, 0x68835b8e_aa56_4e11_86d3_5f9a6957bc5b,
        skip:[usize;3], binding:Create<Binding>);
    winrt!(Binding, BindingVtbl, 0xf29e4b85_0370_4ad3_b4ea_da9e35e7eabf,
        skip:[usize;5], texts:Get<View<Text>>);
    winrt!(Text, TextVtbl, 0x46d4a3be_609a_4326_a40b_bfde872034a3, value:StringGetter);

    // Parameterized ABI types are returned directly, never queried by IID.
    #[repr(transparent)]
    struct Operation(IUnknown);
    #[repr(C)]
    struct OperationVtbl {
        base: windows_core::IInspectable_Vtbl,
        completed: [usize; 2],
        results: Get<View<UserNotification>>,
    }
    #[repr(transparent)]
    struct View<T>(IUnknown, std::marker::PhantomData<T>);
    #[repr(C)]
    struct ViewVtbl<T> {
        base: windows_core::IInspectable_Vtbl,
        at: Indexed<T>,
        size: Number,
    }

    impl<T> View<T> {
        fn table(&self) -> &ViewVtbl<T> {
            // SAFETY: only IVectorView<T> outputs construct View<T>.
            unsafe { &**self.0.as_raw().cast::<*const ViewVtbl<T>>() }
        }
        fn len(&self) -> Option<u32> {
            number(&self.0, self.table().size)
        }
        fn at(&self, index: u32) -> Option<T> {
            let mut item = None;
            unsafe { (self.table().at)(self.0.as_raw(), index, &mut item) }
                .ok()
                .ok()?;
            item
        }
    }

    fn raw(value: &HSTRING) -> Raw {
        // HSTRING is a transparent handle; the caller retains ownership.
        unsafe { std::mem::transmute_copy(value) }
    }
    fn factory<T: Interface>(name: &str) -> windows_core::Result<T> {
        let mut object = ptr::null_mut();
        unsafe {
            RoGetActivationFactory(raw(&HSTRING::from(name)), &T::IID, &mut object).ok()?;
            if object.is_null() {
                return Err(E_POINTER.into());
            }
            Ok(T::from_raw(object))
        }
    }
    fn number(this: &impl Interface, getter: Number) -> Option<u32> {
        let mut n = 0;
        unsafe { getter(this.as_raw(), &mut n) }.ok().ok()?;
        Some(n)
    }
    fn string(this: &impl Interface, getter: StringGetter) -> Option<String> {
        let mut text = HSTRING::new();
        unsafe { getter(this.as_raw(), &mut text) }.ok().ok()?;
        String::from_utf16(&text).ok()
    }
    fn get<T>(this: &impl Interface, getter: Get<T>) -> Option<T> {
        let mut item = None;
        unsafe { getter(this.as_raw(), &mut item) }.ok().ok()?;
        item
    }
    fn create<T>(this: &impl Interface, method: Create<T>, input: Raw) -> Option<T> {
        let mut item = None;
        unsafe { method(this.as_raw(), input, &mut item) }
            .ok()
            .ok()?;
        item
    }

    fn shortcut() -> windows_core::Result<()> {
        let mut path = [0u16; 260];
        unsafe {
            SHGetFolderPathW(None, CSIDL_COMMON_PROGRAMS as i32, None, 0, &mut path)?;
            let end = path.iter().position(|v| *v == 0).ok_or(E_UNEXPECTED)?;
            let mut path = path[..end].to_vec();
            path.push(u16::from(b'\\'));
            path.extend(TOAST_SHORTCUT_NAME.encode_utf16());
            path.push(0);
            let mut store = None;
            SHGetPropertyStoreFromParsingName(
                PCWSTR(path.as_ptr()),
                ptr::null_mut(),
                0,
                &PropertyStore::IID,
                &mut store,
            )
            .ok()?;
            let store = store.ok_or(E_POINTER)?;
            let mut app_id = None;
            let mut activator = None;
            for pid in [5, 26] {
                let key = PROPERTYKEY {
                    fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
                    pid,
                };
                let mut value = PROPVARIANT::default();
                (store.vtable().value)(store.as_raw(), &key, &mut value).ok()?;
                if pid == 5 {
                    app_id = PropVariantToStringAlloc(&value).ok().and_then(|s| {
                        if s.is_null() {
                            return None;
                        }
                        let text = s.to_string().ok();
                        CoTaskMemFree(Some(s.0.cast()));
                        text
                    });
                } else {
                    activator = PropVariantToGUID(&value).ok().map(|guid| guid.to_u128());
                }
                PropVariantClear(&mut value)?;
            }
            if !matches_toast_shortcut(app_id.as_deref(), activator) {
                return Err(E_INVALIDARG.into());
            }
        }
        Ok(())
    }

    #[repr(C)]
    struct UserInput {
        key: PCWSTR,
        value: PCWSTR,
    }

    #[interface("53e31837-6600-4a81-9395-75cffe746f94")]
    unsafe trait INotificationActivationCallback: windows_core::IUnknown {
        fn Activate(
            &self,
            app: PCWSTR,
            args: PCWSTR,
            input: *const UserInput,
            count: u32,
        ) -> HRESULT;
    }

    #[implement(INotificationActivationCallback)]
    struct Activator(SyncSender<Activation>);

    impl INotificationActivationCallback_Impl for Activator_Impl {
        unsafe fn Activate(
            &self,
            app: PCWSTR,
            args: PCWSTR,
            input: *const UserInput,
            count: u32,
        ) -> HRESULT {
            if app.is_null() || args.is_null() || count > 1 || (count != 0 && input.is_null()) {
                return E_POINTER;
            }
            // The COM caller owns the marshalled strings until Activate returns.
            unsafe {
                if app.to_string().ok().as_deref() != Some(TOAST_AUMID) {
                    return HRESULT(1);
                }
                let Ok(args) = args.to_string() else {
                    return HRESULT(1);
                };
                if args.len() > 48 {
                    return HRESULT(1);
                }
                let reply = if count == 1
                    && !(*input).key.is_null()
                    && !(*input).value.is_null()
                    && (*input).key.to_string().ok().as_deref() == Some("reply")
                {
                    (*input)
                        .value
                        .to_string()
                        .ok()
                        .filter(|s| s.len() <= miocube_core::notifications::MAX_REPLY_BYTES)
                } else {
                    None
                };
                let _ = self.0.try_send(Activation { args, reply });
            }
            HRESULT(0)
        }
    }

    #[implement(IClassFactory)]
    struct ClassFactory(SyncSender<Activation>);
    impl IClassFactory_Impl for ClassFactory_Impl {
        fn CreateInstance(
            &self,
            outer: Ref<IUnknown>,
            iid: *const GUID,
            out: *mut Raw,
        ) -> windows_core::Result<()> {
            if out.is_null() || iid.is_null() {
                return Err(E_POINTER.into());
            }
            unsafe { *out = ptr::null_mut() };
            if !outer.is_null() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            let callback: INotificationActivationCallback = Activator(self.0.clone()).into();
            unsafe { callback.query(iid, out).ok() }
        }
        fn LockServer(&self, _: BOOL) -> windows_core::Result<()> {
            Ok(())
        }
    }

    struct Toasts {
        notifier: Notifier,
        history: History,
        factory: ToastFactory,
        cookie: Option<u32>,
    }

    fn toast_diagnostic(stage: &'static str, hr: HRESULT) {
        // The GUI companion has no console. Never format COM error messages or payloads.
        let line = format!("{stage} 0x{:08x}", hr.0);
        tracing::warn!("{line}");
        let message = HSTRING::from(line.as_str());
        unsafe { OutputDebugStringW(PCWSTR(message.as_ptr())) };
    }

    fn toast_step<T>(
        stage: &'static str,
        result: windows_core::Result<T>,
    ) -> Result<T, Capability> {
        result.map_err(|error| {
            toast_diagnostic(stage, error.code());
            Capability::Unsupported
        })
    }

    fn toast_object<T>(
        stage: &'static str,
        call: impl FnOnce(&mut Option<T>) -> HRESULT,
    ) -> Result<T, Capability> {
        let mut object = None;
        let hr = call(&mut object);
        toast_step(
            stage,
            hr.and_then(|| object.ok_or_else(|| E_POINTER.into())),
        )
    }

    fn toast_switch(stage: &'static str, path: &str, value: PCWSTR) -> Option<u32> {
        let mut data = 0u32;
        let mut size = size_of::<u32>() as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(path),
                value,
                RRF_RT_REG_DWORD,
                None,
                Some(ptr::addr_of_mut!(data).cast()),
                Some(&mut size),
            )
        };
        match status {
            ERROR_SUCCESS => (size == size_of::<u32>() as u32).then_some(data),
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => None,
            _ => {
                toast_diagnostic(stage, status.to_hresult());
                None
            }
        }
    }

    fn check_toast_setting(notifier: &Notifier) -> Result<(), Capability> {
        let mut value = 0;
        let hr = unsafe { (notifier.vtable().setting)(notifier.as_raw(), &mut value) };
        let setting = if hr.is_err() { Err(hr.0) } else { Ok(value) };
        let permission = toast_permission(setting, || {
            let global = toast_switch(
                "open.global",
                r"Software\Microsoft\Windows\CurrentVersion\PushNotifications",
                w!("ToastEnabled"),
            );
            let app = toast_switch(
                "open.app",
                &format!(
                    r"Software\Microsoft\Windows\CurrentVersion\Notifications\Settings\{TOAST_AUMID}"
                ),
                w!("Enabled"),
            );
            (global, app)
        });
        match permission {
            Err(Capability::PermissionRequired) => toast_diagnostic("open.setting.disabled", hr),
            Err(_) => toast_diagnostic("open.setting", hr),
            Ok(()) if hr.is_err() => toast_diagnostic("open.setting.fallback", hr),
            Ok(()) => (),
        }
        permission
    }

    impl Toasts {
        fn open(tx: SyncSender<Activation>) -> Result<Self, Capability> {
            toast_step("open.shortcut", shortcut())?;
            toast_step("open.aumid", unsafe {
                SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(TOAST_AUMID))
            })?;
            let manager: Manager = toast_step(
                "open.manager",
                factory("Windows.UI.Notifications.ToastNotificationManager"),
            )?;
            let notifier: Notifier = toast_object("open.notifier", |out| unsafe {
                (manager.vtable().for_app)(manager.as_raw(), raw(&HSTRING::from(TOAST_AUMID)), out)
            })?;
            check_toast_setting(&notifier)?;
            let manager2: Manager2 = toast_step("open.manager2", manager.cast())?;
            let history = toast_object("open.history", |out| unsafe {
                (manager2.vtable().history)(manager2.as_raw(), out)
            })?;
            let factory = toast_step(
                "open.factory",
                factory("Windows.UI.Notifications.ToastNotification"),
            )?;
            let class: IClassFactory = ClassFactory(tx).into();
            let cookie = toast_step("open.register", unsafe {
                CoRegisterClassObject(&ACTIVATOR, &class, CLSCTX_LOCAL_SERVER, REGCLS_MULTIPLEUSE)
            })?;
            Ok(Self {
                notifier,
                history,
                factory,
                cookie: Some(cookie),
            })
        }
    }

    impl ToastPort for Toasts {
        fn permission(&self) -> Result<(), Capability> {
            check_toast_setting(&self.notifier)
        }

        fn show(&self, key: &(String, String), body: &str, popup: bool) -> Result<(), Capability> {
            unsafe {
                let object: IUnknown = toast_object("show.activate", |out| {
                    RoActivateInstance(raw(&HSTRING::from("Windows.Data.Xml.Dom.XmlDocument")), out)
                })?;
                let doc: XmlDoc = toast_step("show.document", object.cast())?;
                let io: XmlIo = toast_step("show.xml_io", doc.cast())?;
                toast_step(
                    "show.load",
                    (io.vtable().load)(io.as_raw(), raw(&HSTRING::from(body))).ok(),
                )?;
                let toast: IUnknown = toast_object("show.create", |out| {
                    (self.factory.vtable().create)(self.factory.as_raw(), doc.as_raw(), out)
                })?;
                let options: Toast2 = toast_step("show.options", toast.cast())?;
                toast_step(
                    "show.tag",
                    (options.vtable().tag)(options.as_raw(), raw(&HSTRING::from(key.0.as_str())))
                        .ok(),
                )?;
                toast_step(
                    "show.group",
                    (options.vtable().group)(options.as_raw(), raw(&HSTRING::from(key.1.as_str())))
                        .ok(),
                )?;
                toast_step(
                    "show.suppress",
                    (options.vtable().suppress)(options.as_raw(), !popup).ok(),
                )?;
                toast_step(
                    "show.notify",
                    (self.notifier.vtable().show)(self.notifier.as_raw(), toast.as_raw()).ok(),
                )
            }
        }

        fn remove(&self, key: &(String, String)) -> bool {
            let hr = unsafe {
                (self.history.vtable().remove_grouped_tag_with_id)(
                    self.history.as_raw(),
                    raw(&HSTRING::from(key.0.as_str())),
                    raw(&HSTRING::from(key.1.as_str())),
                    raw(&HSTRING::from(TOAST_AUMID)),
                )
            };
            toast_step("remove.history", hr.ok()).is_ok()
        }

        fn unregister(&mut self) -> bool {
            let Some(cookie) = self.cookie else {
                return true;
            };
            if unsafe { CoRevokeClassObject(cookie) }.is_err() {
                return false;
            }
            self.cookie = None;
            true
        }
    }

    impl Drop for Toasts {
        fn drop(&mut self) {
            self.unregister();
        }
    }

    fn packaged() -> bool {
        let mut size = 0;
        unsafe {
            if GetCurrentPackageFullName(&mut size, ptr::null_mut()) != 122
                || !(2..=1024).contains(&size)
            {
                return false;
            }
            let mut name = vec![0; size as usize];
            GetCurrentPackageFullName(&mut size, name.as_mut_ptr()) == 0 && name[0] != 0
        }
    }

    fn extract(row: &UserNotification) -> Option<NotificationPostDto> {
        let origin = toast_origin();
        if !origin.eligible() {
            return None;
        }
        let app = get(row, row.vtable().app)?;
        let app_id = string(&app, app.vtable().app_id)?;
        if !allowed_app(&app_id) {
            return None;
        }
        let display = get(&app, app.vtable().display)?;
        let app_name = string(&display, display.vtable().name)?;
        if !allowed_app(&app_name) {
            return None;
        }
        let notification = get(row, row.vtable().notification)?;
        let visual = get(&notification, notification.vtable().visual)?;
        let binding = create(
            &visual,
            visual.vtable().binding,
            raw(&HSTRING::from("ToastGeneric")),
        )?;
        let texts = get(&binding, binding.vtable().texts)?;
        let count = texts.len()?;
        if !(1..=8).contains(&count) {
            return None;
        }
        let mut lines = Vec::new();
        for index in 0..count {
            let text = texts.at(index)?;
            let line = string(&text, text.vtable().value)?;
            if line.len() > 8192 {
                return None;
            }
            lines.push(line);
        }
        let title = lines.remove(0);
        miocube_core::notifications::prepare_post(
            crate::native_notifications::desktop_post(
                origin,
                app_id,
                app_name,
                title,
                (!lines.is_empty()).then(|| lines.join(" ")),
            )?,
            &NotificationPreferencesDto {
                enabled: true,
                ..Default::default()
            },
            true,
            true,
        )
    }

    fn created(row: &UserNotification) -> Option<i64> {
        let mut time = 0;
        unsafe { (row.vtable().created)(row.as_raw(), &mut time) }
            .ok()
            .ok()?;
        Some(time)
    }

    struct Enumeration {
        op: Operation,
        info: AsyncInfo,
        started: Instant,
    }

    impl Enumeration {
        fn poll(&self) -> Result<Option<Snapshot>, Capability> {
            let bad = Capability::Unsupported;
            match number(&self.info, self.info.vtable().status) {
                Some(0) if self.started.elapsed() < Duration::from_secs(2) => return Ok(None),
                Some(1) => (),
                _ => return Err(bad),
            }
            // SAFETY: GetNotificationsAsync returns IAsyncOperation<IVectorView<UserNotification>>.
            let table = unsafe { &**self.op.0.as_raw().cast::<*const OperationVtbl>() };
            let rows = get(&self.op.0, table.results).ok_or(bad)?;
            let count = rows.len().ok_or(bad)?;
            if count > 256 {
                return Err(bad);
            }
            let mut snapshot = Snapshot::new();
            for index in 0..count {
                let row = rows.at(index).ok_or(bad)?;
                let id = number(&row, row.vtable().id).ok_or(bad)?;
                if snapshot
                    .insert(id, (created(&row).ok_or(bad)?, extract(&row)))
                    .is_some()
                {
                    return Err(bad);
                }
            }
            Ok(Some(snapshot))
        }
    }
    impl Drop for Enumeration {
        fn drop(&mut self) {
            if number(&self.info, self.info.vtable().status) == Some(0) {
                unsafe {
                    (self.info.vtable().cancel)(self.info.as_raw());
                }
            }
        }
    }

    impl Listener {
        fn open() -> Result<Self, Capability> {
            if !packaged() {
                return Err(Capability::Unsupported);
            }
            let statics: ListenerStatics =
                factory("Windows.UI.Notifications.Management.UserNotificationListener")
                    .map_err(|_| Capability::Unsupported)?;
            let listener =
                get(&statics, statics.vtable().current).ok_or(Capability::PermissionRequired)?;
            listener.allowed()?;
            Ok(listener)
        }

        fn allowed(&self) -> Result<(), Capability> {
            // UserNotificationListenerAccessStatus::Allowed. Do not trigger a
            // permission dialog from a background worker.
            match number(self, self.vtable().access) {
                Some(1) => Ok(()),
                Some(2) => Err(Capability::Denied),
                _ => Err(Capability::PermissionRequired),
            }
        }

        fn enumerate(&self) -> Result<Enumeration, Capability> {
            self.allowed()?;
            let mut op = None;
            // NotificationKinds::Toast
            unsafe { (self.vtable().list)(self.as_raw(), 1, &mut op) }
                .ok()
                .map_err(|_| Capability::Unsupported)?;
            let op = op.ok_or(Capability::Unsupported)?;
            let info = op.0.cast().map_err(|_| Capability::Unsupported)?;
            Ok(Enumeration {
                op,
                info,
                started: Instant::now(),
            })
        }

        fn dismiss(
            &self,
            diff: &Diff,
            lifetime: NotificationCounter,
            revision: NotificationCounter,
            permitted: impl FnOnce() -> bool,
        ) -> Outcome {
            let Some((id, time, value)) = diff.find(lifetime, revision) else {
                return Outcome::Stale;
            };
            let mut row = None;
            if self.allowed().is_err() {
                return Outcome::Denied;
            }
            if unsafe { (self.vtable().single)(self.as_raw(), id, &mut row) }.is_err() {
                return Outcome::Stale;
            }
            let Some(row) = row else {
                return Outcome::Stale;
            };
            let Some(mut live) = extract(&row) else {
                return Outcome::Stale;
            };
            live.lifetime = lifetime;
            if created(&row) != Some(time) || &live != value {
                return Outcome::Stale;
            }
            if self.allowed().is_err() || !permitted() {
                return Outcome::Denied;
            }
            if unsafe { (self.vtable().remove)(self.as_raw(), id) }.is_ok() {
                Outcome::Dispatched // Only a subsequent diff confirms removal.
            } else {
                Outcome::Failed
            }
        }
    }

    fn medium_integrity() -> bool {
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            Security::{
                GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
                TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel,
            },
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        };
        // A mandatory label and SID fit in this aligned buffer. Fail closed
        // rather than falling back to an elevated desktop or service token.
        unsafe {
            let mut handle = ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) == 0 {
                return false;
            }
            let mut bytes = [0usize; 64];
            let mut len = 0;
            let ok = GetTokenInformation(
                handle,
                TokenIntegrityLevel,
                bytes.as_mut_ptr().cast(),
                std::mem::size_of_val(&bytes) as u32,
                &mut len,
            );
            CloseHandle(handle);
            if ok == 0 {
                return false;
            }
            let sid = (*bytes.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
            let count = *GetSidSubAuthorityCount(sid);
            count > 0 && (0x2000..0x3000).contains(&*GetSidSubAuthority(sid, u32::from(count - 1)))
        }
    }

    fn unlocked(session: u32) -> bool {
        unsafe {
            if WTSGetActiveConsoleSessionId() != session {
                return false;
            }
            let mut data = PWSTR::null();
            let mut len = 0;
            if WTSQuerySessionInformationW(None, session, WTSSessionInfoEx, &mut data, &mut len)
                .is_err()
                || data.is_null()
            {
                return false;
            }
            let valid = len as usize >= size_of::<WTSINFOEXW>() && {
                let info = &*data.0.cast::<WTSINFOEXW>();
                let state = &info.Data.WTSInfoExLevel1;
                info.Level == 1
                    && state.SessionId == session
                    && state.SessionState == WTSActive
                    && state.SessionFlags == WTS_SESSIONSTATE_UNLOCK as i32
            };
            WTSFreeMemory(data.0.cast());
            valid
        }
    }

    thread_local! { static RETIRE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
    unsafe extern "system" fn session_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        if msg == WM_WTSSESSION_CHANGE
            && matches!(
                w.0 as u32,
                WTS_SESSION_LOCK
                    | WTS_SESSION_LOGOFF
                    | WTS_CONSOLE_DISCONNECT
                    | WTS_REMOTE_DISCONNECT
            )
        {
            RETIRE.set(true);
        }
        unsafe { DefWindowProcW(hwnd, msg, w, l) }
    }
    struct Watch(HWND);
    impl Watch {
        fn register() -> Option<Self> {
            unsafe {
                let instance = GetModuleHandleW(None).ok()?.into();
                let class = w!("MioCube.NotificationSession");
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(session_proc),
                    hInstance: instance,
                    lpszClassName: class,
                    ..Default::default()
                });
                let watch = Self(
                    CreateWindowExW(
                        Default::default(),
                        class,
                        PCWSTR::null(),
                        WS_POPUP,
                        0,
                        0,
                        0,
                        0,
                        Some(HWND_MESSAGE),
                        None,
                        Some(instance),
                        None,
                    )
                    .ok()?,
                );
                WTSRegisterSessionNotification(watch.0, NOTIFY_FOR_THIS_SESSION).ok()?;
                Some(watch)
            }
        }

        fn active(&self, session: u32) -> bool {
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
            !RETIRE.replace(false) && unlocked(session)
        }
    }
    impl Drop for Watch {
        fn drop(&mut self) {
            unsafe {
                let _ = WTSUnRegisterSessionNotification(self.0);
                let _ = DestroyWindow(self.0);
            }
        }
    }

    // NSH reads a private, process-local visible set. Reading does not replay
    // events or consume cards, and no UI poll drives system side effects.
    struct Drawer {
        session: NotificationCounter,
        lane: Arc<NotificationLane>,
        generation: u64,
        console: u32,
        started: Instant,
        projection: DrawerProjection,
    }
    static DRAWER: Mutex<Option<Drawer>> = Mutex::new(None);

    impl Drawer {
        fn active(&self) -> bool {
            self.generation == self.lane.generation()
                && !self.lane.stopped.is_cancelled()
                && unlocked(self.console)
        }

        fn push(&mut self, command: &Command) {
            if !self
                .projection
                .observe(self.started.elapsed().as_millis() as u64, command)
            {
                self.lane.stop();
            }
        }
    }

    /// Discard the previous drawer and its actions whenever this lease changes.
    pub fn drawer_session() -> Option<NotificationCounter> {
        let drawer = DRAWER.lock().unwrap();
        let d = drawer.as_ref()?;
        d.active().then_some(d.session)
    }

    /// Read all current cards and drain only the one-shot events.
    pub fn drain_drawer(session: NotificationCounter) -> Option<NotificationDrawerSnapshot> {
        let mut drawer = DRAWER.lock().unwrap();
        let d = drawer.as_mut()?;
        (session == d.session && d.active())
            .then(|| d.projection.read(d.started.elapsed().as_millis() as u64))
    }

    /// Publish one reassembled private-bus recovery after its ordered ClearScope.
    /// Use the earliest receipt time of the batch to charge handoff delay.
    pub(crate) fn apply_drawer_recovery(
        generation: u64,
        received: Instant,
        user_session: NotificationCounter,
        origin_device_id: NodeId,
        epoch: NotificationId,
        items: Vec<NotificationFeedItemDto>,
    ) -> bool {
        let mut drawer = DRAWER.lock().unwrap();
        let Some(d) = drawer
            .as_mut()
            .filter(|d| d.generation == generation && d.session == user_session && d.active())
        else {
            return false;
        };
        let observed = received.saturating_duration_since(d.started).as_millis() as u64;
        let accepted =
            d.projection
                .replace_scope(observed, user_session, origin_device_id, epoch, items);
        if !accepted {
            d.lane.stop();
        }
        accepted
    }

    pub fn submit(event: Event) -> bool {
        match &event {
            Event::Preferences { preferences, .. } => {
                if preferences.enabled
                    && miocube_core::notifications::validate_notification_filters(preferences)
                        .is_err()
                {
                    return false;
                }
            }
            Event::Intent { .. } => {}
            _ => return false,
        }
        let frame = Frame::Event(event);
        let drawer = DRAWER.lock().unwrap();
        drawer.as_ref().is_some_and(|d| {
            frame.session() == Some(d.session) && d.active() && d.lane.send_at(d.generation, frame)
        })
    }

    #[derive(Default)]
    struct Capture {
        listener: Option<Listener>,
        pending: Option<Enumeration>,
        diff: Diff,
        next: Option<Instant>,
    }

    impl Capture {
        fn advance(&mut self) -> Result<Option<Snapshot>, Capability> {
            if let Some(op) = &self.pending {
                let listener = self.listener.as_ref().ok_or(Capability::Unsupported)?;
                listener.allowed()?;
                let snapshot = op.poll()?;
                if snapshot.is_some() {
                    listener.allowed()?;
                    self.pending = None;
                    self.next = Some(Instant::now() + Duration::from_secs(1));
                }
                return Ok(snapshot);
            }
            if self.next.is_some_and(|next| Instant::now() < next) {
                return Ok(None);
            }
            if self.listener.is_none() {
                self.listener = Some(Listener::open()?);
            }
            self.pending = Some(self.listener.as_ref().unwrap().enumerate()?);
            Ok(None)
        }
    }

    struct Companion {
        lane: Arc<NotificationLane>,
        cancel: CancellationToken,
        console: u32,
        session: Option<NotificationCounter>,
        presenter: Presenter,
        invocations: Vec<PendingInvocation>,
        capture: Capture,
        enabled: bool,
        status: Capability,
        popup: Capability,
        next_popup_probe: Option<Instant>,
        online: bool,
        generation: u64,
    }

    impl Companion {
        fn send(&self, frame: Frame) -> bool {
            self.lane.send_at(self.generation, frame)
        }

        fn detach(&mut self) {
            *DRAWER.lock().unwrap() = None;
            self.online = false;
            self.next_popup_probe = None;
            if let Some(user_session) = self.session.take() {
                self.send(Frame::Event(Event::Lost { user_session }));
            }
            self.capture = Capture::default();
            self.invocations.clear();
        }

        fn retire(&mut self) {
            self.detach();
            self.presenter.retire();
        }

        fn finish(mut self) {
            self.detach();
            self.presenter.stop(&self.lane);
        }

        fn advertise(&self) {
            self.send(Frame::Capabilities {
                capture: self.status,
                popup: self.popup,
            });
        }

        fn sample(&mut self) {
            if !self.enabled || !toast_origin().eligible() {
                return;
            }
            let result = self.capture.advance();
            let status = match result {
                Ok(Some(snapshot)) => {
                    if !unlocked(self.console) {
                        return self.retire();
                    }
                    if let Some(session) = self.session
                        && self.enabled
                    {
                        for event in self.capture.diff.update(session, snapshot) {
                            if !self.send(Frame::Event(event)) {
                                break;
                            }
                        }
                    }
                    Capability::Ready
                }
                Err(state) => {
                    self.capture = Capture {
                        next: Some(Instant::now() + Duration::from_secs(5)),
                        ..Default::default()
                    };
                    state
                }
                Ok(None) => return,
            };
            if status != self.status {
                if self.status == Capability::Ready {
                    self.retire();
                    return;
                }
                self.status = status;
                self.advertise();
            }
        }

        fn command(&mut self, mut command: Command, received: Instant) {
            if let Command::Show { item, .. } = &mut command {
                let elapsed = u32::try_from(received.elapsed().as_millis()).unwrap_or(u32::MAX);
                item.remaining_ms = item.remaining_ms.saturating_sub(elapsed);
                item.action_remaining_ms = item.action_remaining_ms.saturating_sub(elapsed);
                if item.remaining_ms == 0 {
                    return;
                }
                if item.action_remaining_ms == 0 {
                    item.card.actions.clear();
                }
            }
            if let Command::Invoke { remaining_ms, .. } = &command {
                let Some(
                    event @ Event::CheckInvocation {
                        invocation,
                        user_session,
                    },
                ) = command.invocation_check()
                else {
                    return;
                };
                let sent = Instant::now();
                self.invocations.retain(|p| p.deadline > sent);
                let deadline = received + Duration::from_millis((*remaining_ms).into());
                if deadline <= sent {
                    self.send(Frame::Event(Event::Outcome {
                        user_session,
                        epoch: invocation.epoch,
                        request_id: invocation.request_id,
                        outcome: Outcome::Stale,
                    }));
                    return;
                }
                if self.invocations.len() < miocube_core::notifications::MAX_RECORDS
                    && !self.invocations.iter().any(|p| p.key == invocation)
                    && self.send(Frame::Event(event))
                {
                    self.invocations.push(PendingInvocation {
                        key: invocation,
                        sent,
                        deadline,
                    });
                }
                return;
            }
            if let Command::InvocationChecked {
                user_session,
                invocation,
                decision,
            } = command
            {
                if self.session != Some(user_session) {
                    return;
                }
                let Some(index) = self.invocations.iter().position(|p| p.key == invocation) else {
                    return;
                };
                let outcome = match self.invocations.swap_remove(index).permit(decision) {
                    Err(outcome) => outcome,
                    Ok(deadline) => match (&self.capture.listener, invocation.kind) {
                        (Some(listener), NotificationActionKind::Dismiss)
                            if self.enabled && self.status == Capability::Ready =>
                        {
                            listener.dismiss(
                                &self.capture.diff,
                                invocation.lifetime,
                                invocation.revision,
                                || {
                                    !self.cancel.is_cancelled()
                                        && !self.lane.stopped.is_cancelled()
                                        && self.lane.generation() == self.generation
                                        && unlocked(self.console)
                                        && Instant::now() < deadline
                                },
                            )
                        }
                        _ => Outcome::Unsupported,
                    },
                };
                self.send(Frame::Event(Event::Outcome {
                    user_session,
                    epoch: invocation.epoch,
                    request_id: invocation.request_id,
                    outcome,
                }));
                return;
            }
            // The grant is independent of the capture listener and drawer.
            if let Command::Show { popup, .. } = &mut command {
                *popup &= self.popup == Capability::Ready;
            }
            if !self.presenter.apply(&command) {
                self.presenter.retire();
                if self.popup == Capability::Ready {
                    self.popup = Capability::Unsupported;
                    self.advertise();
                }
            }
            if let Some(drawer) = DRAWER.lock().unwrap().as_mut() {
                drawer.push(&command);
            }
        }
    }

    impl Companion {
        fn run(&mut self, watch: Watch) {
            let Some(mut incoming) = self.lane.take_receiver() else {
                return;
            };
            let (tx, rx) = sync_channel(16);
            while !self.cancel.is_cancelled() && !self.lane.stopped.is_cancelled() {
                let active = watch.active(self.console);
                if !active && self.online {
                    self.retire();
                }
                while let Ok((generation, received, frame)) = incoming.try_recv() {
                    if self.lane.stopped.is_cancelled() || self.cancel.is_cancelled() {
                        return;
                    }
                    if generation != self.lane.generation() {
                        continue;
                    }
                    let user = match &frame {
                        Frame::Command(Command::InvocationChecked { user_session, .. }) => {
                            Some(*user_session)
                        }
                        _ => frame.session(),
                    };
                    match frame {
                        Frame::Configure { enabled } => {
                            self.retire();
                            self.enabled = enabled;
                            self.generation = generation;
                        }
                        Frame::Start { user_session } if self.online && self.session.is_none() => {
                            self.session = Some(user_session);
                            *DRAWER.lock().unwrap() = Some(Drawer {
                                session: user_session,
                                lane: self.lane.clone(),
                                generation,
                                console: self.console,
                                started: Instant::now(),
                                projection: DrawerProjection::new(user_session),
                            });
                            self.send(Frame::Event(Event::Ready { user_session }));
                        }
                        Frame::Start { user_session } => {
                            self.send(Frame::Event(Event::Lost { user_session }));
                        }
                        Frame::Command(_) if user.is_none() || user != self.session => (),
                        Frame::Command(command) if self.online && unlocked(self.console) => {
                            self.command(command, received);
                        }
                        Frame::Command(_) => self.retire(),
                        Frame::Recovery { .. } if user != self.session => (),
                        Frame::Recovery {
                            user_session,
                            origin_device_id,
                            epoch,
                            items,
                        } if self.online && unlocked(self.console) => {
                            super::apply_drawer_recovery(
                                generation,
                                received,
                                user_session,
                                origin_device_id,
                                epoch,
                                items,
                            );
                        }
                        Frame::Recovery { .. } => self.retire(),
                        _ => return,
                    }
                }
                if active && self.generation != 0 && self.generation == self.lane.generation() {
                    if !self.online {
                        self.online = true;
                        self.status = if self.enabled && toast_origin().eligible() && packaged() {
                            Capability::PermissionRequired
                        } else {
                            Capability::Unsupported
                        };
                    }
                    let now = Instant::now();
                    if self.next_popup_probe.is_none_or(|next| now >= next)
                        && unlocked(self.console)
                    {
                        let first = self.next_popup_probe.is_none();
                        self.next_popup_probe = Some(now + POPUP_REFRESH);
                        let popup = self.presenter.refresh_popup(|| {
                            Toasts::open(tx.clone())
                                .map(|toasts| Box::new(toasts) as Box<dyn ToastPort>)
                        });
                        if first || self.popup != popup {
                            self.popup = popup;
                            self.advertise();
                        }
                    }
                    if let Some(session) = self.session {
                        self.sample();
                        if self.session != Some(session) {
                            continue;
                        }
                        let now = Instant::now();
                        for hide in self.presenter.expired(session, now) {
                            self.command(hide, now);
                        }
                        while let Ok(activation) = rx.try_recv() {
                            if self.cancel.is_cancelled() || self.lane.stopped.is_cancelled() {
                                return;
                            }
                            if !unlocked(self.console) {
                                self.retire();
                                break;
                            }
                            if let Some(event) = self.presenter.activate(session, activation) {
                                self.send(Frame::Event(event));
                            }
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }

    pub(crate) fn start_companion(
        lane: Arc<NotificationLane>,
        console: u32,
        cancel: CancellationToken,
    ) {
        static OWNER: Mutex<()> = Mutex::new(());
        let worker = lane.clone();
        let started = std::thread::Builder::new()
            .name("miocube-notifications".into())
            .spawn(move || {
                // Never register two class factories or let an old generation
                // erase a new generation's drawer on a fast reconnect.
                let _owner = OWNER.lock().unwrap();
                let lane = worker;
                if console == 0
                    || current_windows_session_id() != Some(console)
                    || !medium_integrity()
                    || cancel.is_cancelled()
                    || lane.stopped.is_cancelled()
                    || unsafe { RoInitialize(1) }.is_err()
                {
                    Presenter::default().stop(&lane);
                    return;
                }
                let mut companion = Companion {
                    lane,
                    cancel,
                    console,
                    session: None,
                    presenter: Presenter::default(),
                    invocations: Vec::new(),
                    capture: Capture::default(),
                    enabled: false,
                    status: Capability::Unsupported,
                    popup: Capability::Unsupported,
                    next_popup_probe: None,
                    online: false,
                    generation: 0,
                };
                if let Some(watch) = Watch::register() {
                    companion.run(watch);
                }
                companion.finish();
                unsafe {
                    RoUninitialize();
                }
            });
        if started.is_err() {
            Presenter::default().stop(&lane);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::model::*;
    use miocube_types::{NodeId, notifications::*};
    use std::{cell::RefCell, rc::Rc};

    #[test]
    fn toast_setting_is_authoritative_unless_not_found() {
        use NotificationCapabilityState::{PermissionRequired, Unsupported};
        fn no_registry() -> (Option<u32>, Option<u32>) {
            panic!("only ERROR_NOT_FOUND may consult HKCU")
        }
        assert_eq!(toast_permission(Ok(0), no_registry), Ok(()));
        for disabled in 1..=4 {
            assert_eq!(
                toast_permission(Ok(disabled), no_registry),
                Err(PermissionRequired)
            );
        }
        assert_eq!(toast_permission(Ok(5), no_registry), Err(Unsupported));
        assert_eq!(
            toast_permission(Err(0x80004005_u32 as i32), no_registry),
            Err(Unsupported)
        );
    }

    #[test]
    fn toast_missing_setting_respects_either_explicit_opt_out() {
        let missing = Err(0x80070490_u32 as i32);
        for global in [None, Some(0), Some(1)] {
            for app in [None, Some(0), Some(1)] {
                let expected = if global == Some(0) || app == Some(0) {
                    Err(NotificationCapabilityState::PermissionRequired)
                } else {
                    Ok(())
                };
                assert_eq!(
                    toast_permission(missing, || (global, app)),
                    expected,
                    "global={global:?} app={app:?}"
                );
            }
        }
    }

    fn row(app: &str, title: &str) -> NotificationPostDto {
        NotificationPostDto {
            lifetime: NotificationCounter(0),
            revision: NotificationCounter(0),
            app_id: app.into(),
            app_name: "Chat".into(),
            title: Some(title.into()),
            preview: None,
            source: NotificationSourceKind::Ordinary,
            ongoing: false,
            foreground_service: false,
            clearable: true,
            private_or_hidden: false,
            sensitive: false,
            single_remote_input: false,
        }
    }

    #[test]
    fn snapshot_baselines_filters_and_retires_reused_ids() {
        use NotificationHostEvent::{Post, Remove};
        let session = NotificationCounter(9);
        let mut diff = Diff::default();
        let initial = [(1, (10, Some(row("chat", "old"))))].into();
        assert!(diff.update(session, initial).is_empty());
        let mut snapshot = Snapshot::from([
            (1, (10, Some(row("chat", "old update")))),
            (2, (11, Some(row("MioCube.Desktop.Companion", "mirror")))),
            (3, (12, Some(row("Microsoft.YourPhone_123!App", "mirror")))),
            (4, (13, Some(row("chat", "new")))),
        ]);
        let first = diff.update(session, snapshot.clone());
        let [Post { post, .. }] = first.as_slice() else {
            panic!("only the new ordinary app qualifies")
        };
        let lifetime = post.lifetime;
        assert_eq!(post.revision, NotificationCounter(1));
        assert!(diff.update(session, snapshot.clone()).is_empty());
        snapshot.insert(4, (13, Some(row("chat", "updated"))));
        let update = diff.update(session, snapshot.clone());
        assert!(
            matches!(update.as_slice(),[Post {post,..}] if post.lifetime == lifetime && post.revision.0 == 2)
        );
        assert!(diff.find(lifetime, NotificationCounter(1)).is_none());
        assert!(diff.find(lifetime, NotificationCounter(2)).is_some());
        snapshot.insert(4, (13, None));
        let retract = diff.update(session, snapshot.clone());
        assert!(
            matches!(retract.as_slice(),[Post {post,..}] if post.private_or_hidden && post.title.is_none())
        );
        snapshot.insert(4, (14, Some(row("chat", "reposted"))));
        let replaced = diff.update(session, snapshot);
        assert!(
            matches!(replaced.as_slice(),[Remove {lifetime:old,..},Post {post,..}] if *old == lifetime && post.lifetime != lifetime)
        );
        assert!(matches!(
            diff.update(session, Snapshot::new()).as_slice(),
            [Remove { .. }]
        ));
    }

    #[test]
    fn text_binding_is_not_origin_evidence() {
        use miocube_core::notifications::NotificationOrigin;
        let known = NotificationOrigin {
            source: Some(NotificationSourceKind::Ordinary),
            ongoing: Some(false),
            foreground_service: Some(false),
            clearable: Some(true),
            private_or_hidden: Some(false),
        };
        let capture = |origin| {
            crate::native_notifications::desktop_post(
                origin,
                "chat".into(),
                "Chat".into(),
                "hello".into(),
                None,
            )
        };
        assert!(capture(toast_origin()).is_none());
        assert!(
            capture(NotificationOrigin {
                clearable: None,
                ..known
            })
            .is_none()
        );
        let mut diff = Diff::default();
        let user = NotificationCounter(3);
        diff.update(user, Snapshot::new());
        assert_eq!(
            diff.update(user, [(1, (5, capture(known)))].into()).len(),
            1
        );
        let private = capture(NotificationOrigin {
            private_or_hidden: Some(true),
            ..known
        });
        let effects = diff.update(user, [(1, (5, private))].into());
        assert!(
            matches!(effects.as_slice(), [NotificationHostEvent::Post { post, .. }]
            if post.title.is_none() && post.source == NotificationSourceKind::Unknown)
        );
    }

    #[test]
    fn checked_invocation_cannot_restart_either_deadline() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let pending = |sent, deadline| PendingInvocation {
            key: NotificationInvocation {
                recipient_device_id: NodeId::from_bytes([1; 32]),
                epoch: NotificationId([2; 16]),
                item_id: NotificationId([3; 16]),
                lifetime: NotificationCounter(1),
                revision: NotificationCounter(1),
                action_id: NotificationId([4; 16]),
                kind: NotificationActionKind::Dismiss,
                request_id: NotificationId([5; 16]),
            },
            sent,
            deadline,
        };
        let grant = NotificationInvocationDecision::Allowed {
            remaining_ms: std::num::NonZeroU32::new(5000).unwrap(),
        };
        let future = now + Duration::from_secs(2);
        let live = pending(now, future);
        assert_eq!(live.key.kind, NotificationActionKind::Dismiss);
        assert_eq!(live.permit(grant), Ok(future));
        assert_eq!(
            pending(now, now).permit(grant),
            Err(NotificationActionOutcomeDto::Stale)
        );
        assert_eq!(
            pending(now - Duration::from_secs(6), future).permit(grant),
            Err(NotificationActionOutcomeDto::Stale)
        );
    }

    struct Port {
        launch: Rc<RefCell<String>>,
        removed: bool,
        unregistered: bool,
    }

    impl ToastPort for Port {
        fn permission(&self) -> Result<(), NotificationCapabilityState> {
            Ok(())
        }

        fn show(
            &self,
            _: &(String, String),
            body: &str,
            _: bool,
        ) -> Result<(), NotificationCapabilityState> {
            *self.launch.borrow_mut() = body.split('"').nth(1).unwrap().to_owned();
            Ok(())
        }

        fn remove(&self, _: &(String, String)) -> bool {
            self.removed
        }

        fn unregister(&mut self) -> bool {
            self.unregistered
        }
    }

    fn popup_command(user: NotificationCounter) -> NotificationHostCommand {
        NotificationHostCommand::Show {
            user_session: user,
            popup: true,
            sound_enabled: true,
            item: NotificationFeedItemDto {
                origin_device_id: NodeId::from_bytes([2; 32]),
                epoch: NotificationId([3; 16]),
                card: NotificationCardDto {
                    item_id: NotificationId([4; 16]),
                    revision: NotificationCounter(1),
                    app_name: "App".into(),
                    title: None,
                    preview: None,
                    actions: vec![],
                },
                remaining_ms: 30000,
                action_remaining_ms: 0,
            },
        }
    }

    #[test]
    fn installer_identity_matches_the_companion_property_reader() {
        use super::{
            TOAST_ACTIVATOR_CLSID, TOAST_AUMID, matches_toast_shortcut, toast_activator_clsid,
        };

        assert_eq!(
            toast_activator_clsid(),
            "{742484b1-611b-4db4-b0cf-0ecb8e3fba79}"
        );
        assert!(matches_toast_shortcut(
            Some(TOAST_AUMID),
            Some(TOAST_ACTIVATOR_CLSID)
        ));
        assert!(!matches_toast_shortcut(
            Some("other"),
            Some(TOAST_ACTIVATOR_CLSID)
        ));
        assert!(!matches_toast_shortcut(
            Some(TOAST_AUMID),
            Some(TOAST_ACTIVATOR_CLSID + 1)
        ));
        assert!(!matches_toast_shortcut(None, Some(TOAST_ACTIVATOR_CLSID)));
        assert!(!matches_toast_shortcut(Some(TOAST_AUMID), None));
    }

    #[test]
    fn popup_recovers_independently_without_replaying_drawer_items() {
        use NotificationCapabilityState::{PermissionRequired, Ready, Unsupported};

        let user = NotificationCounter(7);
        let launch = Rc::new(RefCell::new(String::new()));
        let mut presenter = Presenter::default();
        let mut drawer = DrawerProjection::new(user);
        let new_port = || -> Result<Box<dyn ToastPort>, NotificationCapabilityState> {
            Ok(Box::new(Port {
                launch: launch.clone(),
                removed: true,
                unregistered: true,
            }))
        };

        assert_eq!(
            presenter.refresh_popup(|| Err(PermissionRequired)),
            PermissionRequired
        );
        let NotificationHostCommand::Show { item, .. } = popup_command(user) else {
            unreachable!()
        };
        let silent = NotificationHostCommand::Show {
            user_session: user,
            item,
            popup: false,
            sound_enabled: true,
        };
        assert!(drawer.observe(0, &silent));
        assert!(presenter.apply(&silent));
        assert_eq!(presenter.refresh_popup(new_port), Ready);
        assert!(launch.borrow().is_empty());
        assert!(presenter.apply(&popup_command(user)));
        let old_nonce = launch.borrow().clone();
        assert!(old_nonce.starts_with("click:"));
        presenter.retire(); // Same popup-only teardown as a Show failure.
        assert_eq!(presenter.refresh_popup(|| Err(Unsupported)), Unsupported);
        assert_eq!(presenter.refresh_popup(new_port), Ready);
        assert_eq!(*launch.borrow(), old_nonce);
        assert!(
            presenter
                .activate(
                    user,
                    Activation {
                        args: old_nonce,
                        reply: None
                    }
                )
                .is_none()
        );
        assert_eq!(drawer.read(1).items.len(), 1);
    }

    #[test]
    fn slow_drawer_reads_complete_recovery_including_empty() {
        let session = NotificationCounter(7);
        let NotificationHostCommand::Show { item, .. } = popup_command(session) else {
            unreachable!()
        };
        let (peer, epoch) = (item.origin_device_id, item.epoch);
        for size in [0, 63, 64] {
            for read_after_clear in [false, true] {
                let mut drawer = DrawerProjection::new(session);
                assert!(drawer.observe(0, &popup_command(session)));
                let initial = drawer.read(0);
                assert_eq!(initial.items.len(), 1);
                assert!(drawer.observe(
                    1,
                    &NotificationHostCommand::ClearScope {
                        user_session: session,
                        origin_device_id: peer,
                        epoch,
                    }
                ));
                if read_after_clear {
                    let cleared = drawer.read(1);
                    assert!(cleared.items.is_empty());
                    assert!(matches!(
                        cleared.events.as_slice(),
                        [NotificationDrawerEvent::ClearScope { .. }]
                    ));
                }
                let recovered: Vec<_> = (0..size)
                    .map(|n| {
                        let mut item = item.clone();
                        item.card.item_id = NotificationId([n + 10; 16]);
                        item
                    })
                    .collect();
                assert!(drawer.replace_scope(2, session, peer, epoch, recovered.clone()));
                assert!(drawer.replace_scope(3, NotificationCounter(6), peer, epoch, vec![]));
                let snapshot = drawer.read(3);
                assert_eq!(snapshot.items.len(), recovered.len());
                assert_eq!(snapshot.events.len(), usize::from(!read_after_clear));
                assert!(
                    snapshot
                        .items
                        .iter()
                        .all(|i| i.card.actions.is_empty() && i.remaining_ms == 29999)
                );
                assert!(drawer.read(4).events.is_empty());
                let next = NotificationHostCommand::Hide {
                    user_session: session,
                    origin_device_id: peer,
                    epoch,
                    item_id: NotificationId([10; 16]),
                };
                assert!(drawer.observe(5, &next));
                assert_eq!(
                    drawer.read(5).items.len(),
                    recovered.len().saturating_sub(1)
                );
                assert!(
                    DrawerProjection::new(NotificationCounter(8))
                        .read(6)
                        .items
                        .is_empty()
                );
            }
        }
    }

    #[test]
    fn receipt_and_reply_revocation_update_the_same_revision_without_rearming() {
        let session = NotificationCounter(7);
        let NotificationHostCommand::Show { mut item, .. } = popup_command(session) else {
            unreachable!()
        };
        let dismiss = NotificationActionDto {
            kind: NotificationActionKind::Dismiss,
            action_id: NotificationId([5; 16]),
        };
        let reply = NotificationActionDto {
            kind: NotificationActionKind::Reply,
            action_id: NotificationId([6; 16]),
        };
        item.card.actions = vec![dismiss.clone(), reply];
        item.action_remaining_ms = 10000;
        let (peer, epoch, revision, item_id) = (
            item.origin_device_id,
            item.epoch,
            item.card.revision,
            item.card.item_id,
        );
        let show = |item: NotificationFeedItemDto| NotificationHostCommand::Show {
            user_session: session,
            item,
            popup: false,
            sound_enabled: true,
        };
        let mut drawer = DrawerProjection::new(session);
        assert!(drawer.observe(0, &show(item.clone())));
        let request_id = NotificationId([9; 16]);
        assert!(drawer.observe(
            1,
            &NotificationHostCommand::Pending {
                user_session: session,
                origin_device_id: peer,
                epoch,
                item_id,
                revision,
                request_id,
            }
        ));
        assert!(drawer.observe(
            1,
            &NotificationHostCommand::Result {
                user_session: session,
                origin_device_id: peer,
                epoch,
                request_id,
                outcome: NotificationActionOutcomeDto::Denied,
            }
        ));
        let rejected = drawer.read(1);
        assert_eq!(rejected.items[0].card.actions.len(), 2);
        assert_eq!(rejected.events.len(), 2);
        let mut revoked = item.clone();
        revoked.card.revoke_reply();
        assert!(drawer.observe(2, &show(revoked)));
        assert!(drawer.observe(3, &show(item)));
        let snapshot = drawer.read(3);
        assert_eq!(snapshot.items[0].card.revision, revision);
        assert_eq!(snapshot.items[0].card.actions, vec![dismiss]);
        assert!(snapshot.events.is_empty());
    }

    // On non-Windows the real Conn #3 harness includes this module.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn lane_stop_waits_for_the_toast_owner_and_keeps_clipboard_live() {
        use super::super::{
            CAP_CLIPBOARD_V1, CancellationToken, CollabHub, CountingSubsystem,
            connect_collab_with_caps, publish_clipboard_baseline,
        };
        use crate::windows_service::collab_proto::CAP_NOTIFICATIONS_V1;
        use std::{sync::Arc, time::Duration};
        for removed in [false, true] {
            let hub = Arc::new(CollabHub::new());
            hub.register_handler(CountingSubsystem::new());
            let cancel = CancellationToken::new();
            let (client, _inbox, server) = connect_collab_with_caps(
                hub.clone(),
                cancel.clone(),
                vec![CAP_NOTIFICATIONS_V1.into(), CAP_CLIPBOARD_V1.into()],
            )
            .await;
            let remote = client.conn().notification_lane().unwrap();
            let mut presenter = Presenter::default();
            presenter.toasts = Some(Box::new(Port {
                launch: Rc::default(),
                removed,
                unregistered: true,
            }));
            assert!(presenter.apply(&popup_command(NotificationCounter(7))));
            let lane = hub.set_notifications_suspended(true).unwrap();
            tokio::time::timeout(Duration::from_secs(2), remote.stopped.cancelled())
                .await
                .unwrap();
            presenter.stop(&remote);
            publish_clipboard_baseline(&hub, &client, 1).await;
            assert_eq!(lane.wait_cleared().await.is_ok(), removed);
            cancel.cancel();
            server.await.unwrap();
        }
    }

    #[test]
    fn retire_invalidates_callbacks_and_only_confirms_complete_cleanup() {
        let user = NotificationCounter(7);
        let command = popup_command(user);
        for (removed, unregistered) in [(true, true), (true, false), (false, true)] {
            let launch = Rc::new(RefCell::new(String::new()));
            let mut presenter = Presenter::default();
            presenter.toasts = Some(Box::new(Port {
                launch: launch.clone(),
                removed,
                unregistered,
            }));
            assert!(presenter.apply(&command));
            let old = launch.borrow().clone();
            assert!(old.starts_with("click:"));
            presenter.retire();
            presenter.toasts = Some(Box::new(Port {
                launch: launch.clone(),
                removed: true,
                unregistered: true,
            }));
            assert!(presenter.apply(&command));
            assert!(
                presenter
                    .expired(user, std::time::Instant::now())
                    .is_empty()
            );
            let click = |args| Activation { args, reply: None };
            assert!(presenter.activate(user, click(old)).is_none());
            let current = launch.borrow().clone();
            assert!(presenter.activate(user, click(current.clone())).is_some());
            assert!(presenter.activate(user, click(current)).is_none());
            let mut cleared = false;
            presenter.finish(|| cleared = true);
            assert_eq!(cleared, removed && unregistered);
        }
    }

    #[test]
    fn toast_keys_are_scoped_and_actions_require_current_offers() {
        let actions = vec![
            NotificationActionDto {
                action_id: NotificationId([1; 16]),
                kind: NotificationActionKind::Dismiss,
            },
            NotificationActionDto {
                action_id: NotificationId([2; 16]),
                kind: NotificationActionKind::Reply,
            },
        ];
        let mut item = NotificationFeedItemDto {
            origin_device_id: NodeId::from_bytes([1; 32]),
            epoch: NotificationId([3; 16]),
            card: NotificationCardDto {
                item_id: NotificationId([4; 16]),
                revision: NotificationCounter(1),
                app_name: "private".into(),
                title: None,
                preview: None,
                actions: actions.clone(),
            },
            remaining_ms: 1000,
            action_remaining_ms: 1000,
        };
        let key = tag_group(&item);
        assert_eq!((key.0.len(), key.1.len()), (16, 16));
        item.card.revision.0 += 1;
        assert_eq!(key, tag_group(&item));
        item.epoch = NotificationId([5; 16]);
        assert_ne!(key, tag_group(&item));
        let body = xml("<&\"", &actions, true);
        assert!(body.contains("&lt;&amp;&quot;") && !body.contains("private") && !body.contains("silent=\"true\""));
        let muted = xml("mute", &actions, false);
        assert!(muted.contains("<audio silent=\"true\"/>"));
        assert_eq!(intent("click", None, &[]), Some(NotificationIntent::Click));
        assert_eq!(
            intent("hide", None, &[]),
            Some(NotificationIntent::HideLocal)
        );
        assert_eq!(intent("dismiss", None, &[]), None);
        assert!(matches!(
            intent("dismiss", None, &actions),
            Some(NotificationIntent::Act {
                action: NotificationAction::Dismiss,
                ..
            })
        ));
        assert!(matches!(
            intent("reply", Some("ok".into()), &actions),
            Some(NotificationIntent::Act {
                action: NotificationAction::Reply { .. },
                ..
            })
        ));
        assert_eq!(intent("reply", Some(" ".into()), &actions), None);
    }
}
