//! JNI boundary for the Android service and activities.
#[cfg(feature = "host-runtime")]
use super::lease;
#[cfg(feature = "host-runtime")]
use crate::shares::FilePick;
use nsh::jni::{
    JNIEnv, JavaVM,
    errors::{Error as JniError, Result as JniResult},
    objects::{GlobalRef, JByteBuffer, JClass, JLongArray, JObject, JString, JValue},
    sys::{JNI_FALSE, JNI_TRUE, jboolean, jint, jlong, jstring},
};
#[cfg(feature = "host-runtime")]
use serde_json::Value;
#[cfg(feature = "host-runtime")]
use std::sync::atomic::{AtomicI64, Ordering};
use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    ptr,
    sync::{LazyLock, Mutex, OnceLock},
};
use tokio::sync::oneshot;

#[cfg(not(feature = "host-runtime"))]
use crate::android_stream_viewer::CLOSED;
use crate::android_stream_viewer::ERROR;

struct AppContext {
    vm: JavaVM,
    class: GlobalRef,
    files: PathBuf,
    #[cfg(feature = "host-runtime")]
    _application: GlobalRef,
}

static APP: OnceLock<AppContext> = OnceLock::new();

pub(crate) fn app_data_dir() -> Option<&'static Path> {
    APP.get().map(|app| app.files.as_path())
}

pub(crate) fn nullable_string(env: &mut JNIEnv, value: &JString) -> JniResult<Option<String>> {
    if env.exception_check()? {
        return Err(JniError::JavaException);
    }
    if value.is_null() {
        return Ok(None);
    }
    Ok(Some(env.get_string(value)?.into()))
}

fn java_bool(value: bool) -> jboolean {
    if value { JNI_TRUE } else { JNI_FALSE }
}

/// Java owns pending exceptions. Return the type's JNI sentinel on error or
/// panic; do not clear a pending exception or read further JNI arguments.
pub(crate) fn jni_boundary<'local, T>(
    env: &mut JNIEnv<'local>,
    fallback: T,
    body: impl FnOnce(&mut JNIEnv<'local>) -> JniResult<T>,
) -> T {
    let run = || -> JniResult<T> {
        if env.exception_check()? {
            return Err(JniError::JavaException);
        }
        let value = body(env)?;
        if env.exception_check()? {
            return Err(JniError::JavaException);
        }
        Ok(value)
    };
    catch_unwind(AssertUnwindSafe(run))
        .ok()
        .and_then(Result::ok)
        .unwrap_or(fallback)
}

pub(crate) fn jni_string(env: &mut JNIEnv<'_>, value: impl AsRef<str>) -> JniResult<jstring> {
    if env.exception_check()? {
        return Err(JniError::JavaException);
    }
    Ok(env.new_string(value.as_ref())?.into_raw())
}

fn with_bridge<T>(f: impl FnOnce(&mut JNIEnv, &GlobalRef) -> JniResult<T>) -> Result<T, String> {
    let app = APP.get().ok_or("Android 应用尚未初始化。")?;
    let mut env = app
        .vm
        .attach_current_thread()
        .map_err(|error| error.to_string())?;
    if env.exception_check().map_err(|error| error.to_string())? {
        return Err("Android 已有未处理异常。".into());
    }
    let result = env.with_local_frame(16, |env| f(env, &app.class));
    if env.exception_check().map_err(|error| error.to_string())? {
        // This is a Rust-owned call; there is no Java caller to receive the exception.
        env.exception_clear().map_err(|error| error.to_string())?;
        return Err("Android 操作失败。".into());
    }
    result.map_err(|error| error.to_string())
}

pub(crate) fn mounting_view_id() -> i32 {
    with_bridge(|env, class| {
        env.call_static_method(class, "mountingViewId", "()I", &[])?
            .i()
    })
    .unwrap_or_else(|error| {
        eprintln!("无法读取 Android 视图标识：{error}");
        -1 // View.NO_ID
    })
}

pub(crate) fn back_availability_changed(view_id: i32, can_consume_back: bool) {
    if let Err(error) = with_bridge(|env, class| {
        env.call_static_method(
            class,
            "onBackAvailabilityChanged",
            "(IZ)V",
            &[
                JValue::Int(view_id),
                JValue::Bool(java_bool(can_consume_back)),
            ],
        )?
        .v()
    }) {
        eprintln!("无法更新 Android 返回手势：{error}");
    }
}

pub(crate) fn open_stream_viewer(
    session_handle: i64,
    peer_label: &str,
    codec: i32,
    width: i32,
    height: i32,
) -> Result<(), String> {
    let opened = with_bridge(|env, class| {
        let label = env.new_string(peer_label)?;
        env.call_static_method(
            class,
            "openStreamViewer",
            "(JLjava/lang/String;III)Z",
            &[
                JValue::Long(session_handle),
                JValue::Object(label.as_ref()),
                JValue::Int(codec),
                JValue::Int(width),
                JValue::Int(height),
            ],
        )?
        .z()
    })?;
    if opened {
        Ok(())
    } else {
        Err("无法打开远程桌面窗口。".into())
    }
}

#[cfg(feature = "host-runtime")]
use miocube_native::native_client::android_clipboard as clipboard;

#[cfg(feature = "host-runtime")]
fn clipboard_session(generation: u64, active: bool) {
    let _ = with_bridge(|env, class| {
        env.call_static_method(
            class,
            "setClipboardSession",
            "(JZ)V",
            &[
                JValue::Long(generation as jlong),
                JValue::Bool(java_bool(active)),
            ],
        )?
        .v()
    });
}

#[cfg(feature = "host-runtime")]
pub(crate) fn read_clipboard_snapshot(generation: u64) -> clipboard::ClipboardSnapshot {
    let result = with_bridge(|env, class| {
        let reply = env
            .call_static_method(
                class,
                "readClipboardSnapshot",
                "(J)Ljava/lang/String;",
                &[JValue::Long(generation as jlong)],
            )?
            .l()?;
        let reply = JString::from(reply);
        Ok(String::from(env.get_string(&reply)?))
    });
    result
        .and_then(|json| serde_json::from_str(&json).map_err(|e| e.to_string()))
        .unwrap_or_else(|_| clipboard::ClipboardSnapshot::Unreadable {
            reason: "Android clipboard unavailable".into(),
        })
}

#[cfg(feature = "host-runtime")]
pub(crate) fn write_remote_clipboard(
    generation: u64,
    text: &str,
    expected_item_id: Option<&str>,
) -> clipboard::ClipboardWriteResult {
    let result = with_bridge(|env, class| {
        let text = env.new_string(text)?;
        let expected = expected_item_id
            .map(|id| env.new_string(id))
            .transpose()?
            .unwrap_or_default();
        let reply = env
            .call_static_method(
                class,
                "writeRemoteClipboard",
                "(JLjava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
                &[
                    JValue::Long(generation as jlong),
                    JValue::Object(text.as_ref()),
                    JValue::Object(expected.as_ref()),
                ],
            )?
            .l()?;
        let reply = JString::from(reply);
        Ok(String::from(env.get_string(&reply)?))
    });
    result
        .and_then(|json| serde_json::from_str(&json).map_err(|e| e.to_string()))
        .unwrap_or_else(|_| clipboard::ClipboardWriteResult::Failed {
            reason: "Android clipboard unavailable".into(),
        })
}

pub(crate) fn write_secret_clipboard_text(text: &str) -> bool {
    with_bridge(|env, class| {
        let text = env.new_string(text)?;
        env.call_static_method(
            class,
            "writeSecretClipboardText",
            "(Ljava/lang/String;)Z",
            &[JValue::Object(text.as_ref())],
        )?
        .z()
    })
    .unwrap_or(false)
}

pub(crate) fn is_vpn_prepared() -> Result<bool, String> {
    with_bridge(|env, class| {
        env.call_static_method(class, "isVpnPrepared", "()Z", &[])?
            .z()
    })
}

pub(crate) fn auto_start_on_boot() -> Result<bool, String> {
    with_bridge(|env, class| {
        env.call_static_method(class, "autoStartOnBoot", "()Z", &[])?
            .z()
    })
}

pub(crate) fn set_auto_start_on_boot(enabled: bool) -> Result<(), String> {
    let written = with_bridge(|env, class| {
        env.call_static_method(
            class,
            "setAutoStartOnBoot",
            "(Z)Z",
            &[JValue::Bool(java_bool(enabled))],
        )?
        .z()
    })?;
    written
        .then_some(())
        .ok_or_else(|| "无法保存开机启动设置。".into())
}

static CONSENT: Mutex<Option<oneshot::Sender<bool>>> = Mutex::new(None);

pub(crate) async fn request_vpn_consent() -> Result<bool, String> {
    let (sender, receiver) = oneshot::channel();
    {
        let mut pending = CONSENT.lock().unwrap();
        if pending.is_some() {
            return Err("VPN consent request already pending".into());
        }
        *pending = Some(sender);
    }
    let started = tokio::task::spawn_blocking(|| {
        with_bridge(|env, class| {
            env.call_static_method(class, "requestVpnConsent", "()Z", &[])?
                .z()
        })
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r);
    if !matches!(started, Ok(true)) {
        CONSENT.lock().unwrap().take();
        return Err(started
            .err()
            .unwrap_or_else(|| "Android host unavailable".into()));
    }
    // Even if this future is cancelled, keep the slot until the Activity's result:
    // an untagged result from an earlier dialog must never satisfy a later request.
    receiver
        .await
        .map_err(|_| "VPN consent request cancelled".into())
}

#[cfg(feature = "host-runtime")]
fn reconfigure_vpn(
    spec: &miocube_native::virtual_network::tun::android::AndroidTunSpec,
    routes_json: &str,
) -> Result<std::os::fd::OwnedFd, String> {
    use std::os::fd::{FromRawFd, OwnedFd};
    with_bridge(|env, class| {
        let v4 = spec.addresses.ipv4.map(|ip| env.new_string(ip.to_string())).transpose()?.unwrap_or_default();
        let v6 = spec.addresses.ipv6.map(|ip| env.new_string(ip.to_string())).transpose()?.unwrap_or_default();
        let pool = spec.pool.map(|pool| env.new_string(pool.ipv6_ula.to_string())).transpose()?.unwrap_or_default();
        let routes = env.new_string(routes_json)?;
        let session = env.new_string(&spec.session_name)?;
        let raw = env.call_static_method(
            class, "reconfigureVpn",
            "(JILjava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I",
            &[
                JValue::Long(spec.lease_generation as jlong), JValue::Int(spec.mtu.into()),
                JValue::Object(v4.as_ref()), JValue::Object(v6.as_ref()),
                JValue::Object(routes.as_ref()), JValue::Object(pool.as_ref()),
                JValue::Object(session.as_ref()),
            ],
        )?.i()?;
        // SAFETY: the primitive result is returned immediately after a one-time detachFd().
        // Own it inside the frame, before any possible JNI/metadata failure.
        Ok((raw >= 0).then(|| unsafe { OwnedFd::from_raw_fd(raw) }))
    })?.ok_or_else(|| "Android VPN establishment failed".into())
}

#[cfg(feature = "host-runtime")]
fn close_vpn(generation: u64) -> Result<(), String> {
    if with_bridge(|env, class| {
        env.call_static_method(
            class,
            "closeVpn",
            "(J)Z",
            &[JValue::Long(generation as jlong)],
        )?
        .z()
    })? {
        Ok(())
    } else {
        Err("Android VPN service did not retire".into())
    }
}

#[cfg(feature = "host-runtime")]
#[derive(Clone, Debug)]
struct VpnInventory {
    pub physical_prefixes: Vec<(std::net::IpAddr, u8)>,
    pub overlay_prefixes: Vec<(String, std::net::IpAddr, u8)>,
    pub local_ips: Vec<std::net::IpAddr>,
    interfaces: Vec<miocube_native::native_client::AndroidLinkSnapshot>,
    identity: Option<(u64, String, u32)>,
}

#[cfg(feature = "host-runtime")]
fn parse_inventory(json: &str) -> Result<VpnInventory, String> {
    use std::net::IpAddr;
    let value: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let items = |key: &str| {
        value[key]
            .as_array()
            .ok_or_else(|| format!("Missing inventory field {key}"))
    };
    fn prefix(ip: &str, length: u64) -> Result<(IpAddr, u8), String> {
        let ip: IpAddr = ip.parse().map_err(|_| "Invalid inventory address")?;
        if length > if ip.is_ipv4() { 32 } else { 128 } {
            return Err("Invalid inventory prefix length".into());
        }
        Ok((ip, length as u8))
    }
    let mut physical_prefixes = Vec::new();
    for item in items("physical_prefixes")? {
        let (ip, len) = item
            .as_str()
            .and_then(|s| s.split_once('/'))
            .ok_or("Invalid physical prefix")?;
        physical_prefixes.push(prefix(
            ip,
            len.parse().map_err(|_| "Invalid prefix length")?,
        )?);
    }
    let mut overlay_prefixes = Vec::new();
    for item in items("overlay_prefixes")? {
        let iface = item["iface"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("Missing overlay interface")?;
        let (ip, len) = prefix(
            item["ip"].as_str().ok_or("Missing overlay address")?,
            item["prefix"].as_u64().ok_or("Invalid overlay prefix")?,
        )?;
        overlay_prefixes.push((iface.to_owned(), ip, len));
    }
    let mut local_ips = Vec::new();
    for item in items("local_ips")? {
        local_ips.push(
            item.as_str()
                .ok_or("Missing local address")?
                .parse()
                .map_err(|_| "Invalid local address")?,
        );
    }
    let mut links = std::collections::BTreeMap::new();
    for item in items("interfaces")? {
        use miocube_native::native_client::AndroidLinkSnapshot;
        let name = item["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .ok_or("Missing interface name")?;
        let index = item["index"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0);
        let is_default = item["default"]
            .as_bool()
            .ok_or("Missing default network flag")?;
        let overlay = item["overlay"].as_bool().ok_or("Missing overlay flag")?;
        let addresses = item["addresses"]
            .as_array()
            .ok_or("Missing interface addresses")?;
        let entry = links.entry(name).or_insert_with(|| AndroidLinkSnapshot {
            name: name.into(),
            index,
            is_default,
            overlay,
            addresses: Vec::new(),
        });
        entry.is_default |= is_default;
        entry.overlay |= overlay;
        entry.index = entry.index.or(index);
        for address in addresses {
            entry.addresses.push(prefix(
                address["ip"].as_str().ok_or("Missing interface address")?,
                address["prefix"]
                    .as_u64()
                    .ok_or("Missing interface prefix")?,
            )?);
        }
    }
    let identity = &value["vpn_identity"];
    let identity = if identity.is_null() {
        None
    } else {
        Some((
            identity["generation"]
                .as_u64()
                .filter(|n| *n != 0)
                .ok_or("Missing VPN generation")?,
            identity["name"]
                .as_str()
                .filter(|name| !name.is_empty())
                .ok_or("Missing VPN name")?
                .into(),
            identity["index"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0)
                .ok_or("Missing VPN index")?,
        ))
    };
    Ok(VpnInventory {
        physical_prefixes,
        overlay_prefixes,
        local_ips,
        interfaces: links.into_values().collect(),
        identity,
    })
}

#[cfg(feature = "host-runtime")]
fn read_network_inventory() -> Result<VpnInventory, String> {
    let json: String = with_bridge(|env, class| {
        let value = env
            .call_static_method(
                class,
                "readNetworkInventoryJson",
                "()Ljava/lang/String;",
                &[],
            )?
            .l()?;
        Ok(env.get_string(&JString::from(value))?.into())
    })?;
    parse_inventory(&json)
}

#[cfg(feature = "host-runtime")]
fn downloads_call(operation: &str, request: Value) -> Result<Value, String> {
    let reply: String = with_bridge(|env, class| {
        let op = env.new_string(operation)?;
        let request = env.new_string(request.to_string())?;
        let reply = env
            .call_static_method(
                class,
                "downloadsExport",
                "(Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;",
                &[
                    JValue::Object(op.as_ref()),
                    JValue::Object(request.as_ref()),
                ],
            )?
            .l()?;
        let reply = JString::from(reply);
        Ok(env.get_string(&reply)?.into())
    })?;
    let value: Value = serde_json::from_str(&reply).map_err(|e| e.to_string())?;
    match value["ok"].as_bool() {
        Some(true) => Ok(value),
        Some(false) => Err(value["error"]
            .as_str()
            .unwrap_or("Downloads 操作失败")
            .to_owned()),
        None => Err("Invalid Downloads response".into()),
    }
}

type PickResult = Result<PickedFile, String>;
static PICKS: LazyLock<Mutex<HashMap<i64, oneshot::Sender<PickResult>>>> =
    LazyLock::new(Default::default);

#[cfg(feature = "host-runtime")]
struct PickRequest(i64);

#[cfg(feature = "host-runtime")]
impl Drop for PickRequest {
    fn drop(&mut self) {
        PICKS.lock().unwrap().remove(&self.0);
    }
}

struct PickedFile {
    path: PathBuf,
    display_name: String,
}

impl Drop for PickedFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(feature = "host-runtime")]
async fn request_pick_file_for_send(intent: FilePick) -> Result<(FilePick, PickedFile), String> {
    static NEXT_PICK: AtomicI64 = AtomicI64::new(1);
    let id = NEXT_PICK
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map_err(|_| "文件选择请求编号已用尽。")?;
    let (sender, receiver) = oneshot::channel();
    PICKS.lock().unwrap().insert(id, sender);
    let _request = PickRequest(id);
    let opened = tokio::task::spawn_blocking(move || {
        with_bridge(|env, class| {
            env.call_static_method(class, "requestPickFileForSend", "(J)Z", &[JValue::Long(id)])?
                .z()
        })
    })
    .await
    .map_err(|error| error.to_string())??;
    if !opened {
        return Err("无法打开系统文件选择器。".into());
    }
    intent.receive(receiver).await
}

fn owned_picker_path(path: PathBuf) -> Option<PathBuf> {
    let root = app_data_dir()?.join("send-staging");
    let name = path.file_name()?.to_str()?;
    (path.parent() == Some(root.as_path())
        && name.starts_with("miocube-send-")
        && name.ends_with(".tmp"))
    .then_some(path)
}

#[cfg(feature = "host-runtime")]
pub(crate) use host::{
    android_host_state, downloads_export_snapshot, request_host_start, request_host_stop,
    running_client, runtime, send_picked_file, with_running_client,
};

#[cfg(feature = "host-runtime")]
mod host {
    use super::*;
    use crate::android_stream_viewer::SESSIONS;
    use miocube_native::{
        client_host::HostLease,
        file_transfer::{FileError, FileFuture, FileSource, is_basename},
        native_client::NativeClient,
    };
    use std::{
        io::SeekFrom,
        net::{IpAddr, Ipv4Addr},
        sync::Arc,
        time::Duration,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncSeekExt},
        runtime::Runtime,
    };

    use super::super::{AndroidHostState, DownloadExportStage, DownloadExportState};
    use miocube_native::virtual_network::tun::{TunRoute, android::*};
    use serde_json::json;
    use std::{
        collections::BTreeMap,
        fs,
        io::{self, Write},
        sync::atomic::AtomicBool,
    };

    struct VpnHost;

    impl TryFrom<VpnInventory> for AndroidNetworkInventory {
        type Error = io::Error;
        fn try_from(inv: VpnInventory) -> io::Result<Self> {
            let physical_prefixes = inv
                .physical_prefixes
                .into_iter()
                .map(|(ip, bits)| {
                    let cidr = format!("{ip}/{bits}");
                    match ip {
                        IpAddr::V4(_) => cidr.parse().map(TunRoute::V4),
                        IpAddr::V6(_) => cidr.parse().map(TunRoute::V6),
                    }
                    .map_err(io::Error::other)
                })
                .collect::<io::Result<_>>()?;
            Ok(Self {
                physical_prefixes,
                overlay_prefixes: inv.overlay_prefixes,
                local_ips: inv.local_ips,
            })
        }
    }

    impl AndroidVpnHost for VpnHost {
        fn check_support(&self) -> io::Result<()> {
            // Consent is a member-only enable action, not a prerequisite for showing the control.
            app_data_dir()
                .map(|_| ())
                .ok_or_else(|| io::Error::other("Android host unavailable"))
        }
        fn reconfigure_tun(&self, spec: &AndroidTunSpec) -> io::Result<AndroidTunLease> {
            if !running_client().is_some_and(|client| client.android_vpn_member()) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Android VPN requires membership",
                ));
            }
            if !is_vpn_prepared().map_err(io::Error::other)? {
                on_vpn_revoked(spec.lease_generation);
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Android VPN authorization required",
                ));
            }
            let routes = spec.routes.iter().map(|route| {
                use miocube_native::virtual_network::tun::TunRouteIntent;
                let (intent, address, prefix) = match route {
                    TunRouteIntent::L1PeerHost(TunRoute::V4(cidr)) =>
                        ("l1_host", IpAddr::V4(cidr.addr()), cidr.prefix_len()),
                    TunRouteIntent::L1PeerHost(TunRoute::V6(cidr)) =>
                        ("l1_host", IpAddr::V6(cidr.addr()), cidr.prefix_len()),
                    TunRouteIntent::L3Via6Subnet(cidr) =>
                        ("l3_via6_subnet", IpAddr::V6(cidr.addr()), cidr.prefix_len()),
                    TunRouteIntent::L3BareSubnet(_) => unreachable!("validated Android routes"),
                };
                serde_json::json!({ "intent": intent, "address": address.to_string(), "prefix": prefix })
            }).collect::<Vec<_>>();
            let fd = reconfigure_vpn(spec, &Value::Array(routes).to_string())
                .map_err(io::Error::other)?;
            Ok(AndroidTunLease { fd })
        }
        fn close_tun(&self, generation: u64) -> io::Result<()> {
            close_vpn(generation).map_err(io::Error::other)
        }
        fn network_inventory(&self) -> io::Result<AndroidNetworkInventory> {
            read_network_inventory()
                .map_err(|error| io::Error::new(io::ErrorKind::WouldBlock, error))?
                .try_into()
        }
    }

    pub(super) fn publish_inventory(inventory: Option<VpnInventory>) {
        NativeClient::publish_android_interfaces(
            inventory.as_ref().map(|inv| inv.interfaces.clone()),
        );
        if let Some((generation, name, index)) =
            inventory.as_ref().and_then(|inv| inv.identity.clone())
        {
            update_interface_identity(generation, name, index);
        }
        notify_android_network_changed(inventory.and_then(|inv| inv.try_into().ok()));
    }

    fn export_mime(name: &str) -> &'static str {
        match Path::new(name)
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "txt" | "log" | "md" | "json" | "csv" => "text/plain",
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "pdf" => "application/pdf",
            "zip" => "application/zip",
            _ => "application/octet-stream",
        }
    }

    pub(super) static EXPORT_SHUTDOWN: AtomicBool = AtomicBool::new(true);

    type ExportRecords = BTreeMap<String, DownloadExportState>;
    type ExportViews = Arc<Mutex<ExportRecords>>;

    impl DownloadExportStage {
        fn name(self) -> &'static str {
            match self {
                Self::ReadSource => "read_source",
                Self::Reserve => "reserve",
                Self::Copy => "copy",
                Self::Publish => "publish",
                Self::Journal => "journal",
            }
        }

        fn parse(value: &Value) -> Result<Self, String> {
            for stage in [
                Self::ReadSource,
                Self::Reserve,
                Self::Copy,
                Self::Publish,
                Self::Journal,
            ] {
                if value.as_str() == Some(stage.name()) {
                    return Ok(stage);
                }
            }
            Err("invalid export stage".into())
        }
    }

    fn media_uri(value: &Value) -> Result<String, String> {
        value
            .as_str()
            .filter(|uri| uri.starts_with("content://media/"))
            .map(str::to_owned)
            .ok_or_else(|| "invalid MediaStore URI".into())
    }

    fn media_text(value: &Value) -> Result<String, String> {
        value
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| "missing MediaStore metadata".into())
    }

    impl DownloadExportState {
        fn to_json(&self) -> Value {
            match self {
                Self::PrivateReceived => json!({"state": "private_received"}),
                Self::Reserved {
                    pending_uri,
                    candidate_name,
                } => {
                    json!({"state": "reserved", "pending_uri": pending_uri, "candidate_name": candidate_name})
                }
                Self::Copied {
                    pending_uri,
                    candidate_name,
                    bytes,
                } => {
                    json!({"state": "copied", "pending_uri": pending_uri, "candidate_name": candidate_name, "bytes": bytes})
                }
                Self::Published {
                    uri,
                    display_name,
                    relative_path,
                } => {
                    json!({"state": "published", "uri": uri, "display_name": display_name, "relative_path": relative_path})
                }
                Self::Failed {
                    stage,
                    error,
                    pending_uri,
                    cleanup_attempted,
                } => {
                    json!({"state": "failed", "stage": stage.name(), "error": error, "pending_uri": pending_uri,
                        "cleanup_attempted": cleanup_attempted})
                }
            }
        }

        fn from_json(value: &Value) -> Result<Self, String> {
            match value["state"].as_str() {
                Some("reserved") => Ok(Self::Reserved {
                    pending_uri: media_uri(&value["pending_uri"])?,
                    candidate_name: media_text(&value["candidate_name"])?,
                }),
                Some("copied") => Ok(Self::Copied {
                    pending_uri: media_uri(&value["pending_uri"])?,
                    candidate_name: media_text(&value["candidate_name"])?,
                    bytes: value["bytes"].as_u64().ok_or("missing copied byte count")?,
                }),
                Some("published") => Ok(Self::Published {
                    uri: media_uri(&value["uri"])?,
                    display_name: media_text(&value["display_name"])?,
                    relative_path: media_text(&value["relative_path"])?,
                }),
                Some("failed") => Ok(Self::Failed {
                    stage: DownloadExportStage::parse(&value["stage"])?,
                    error: media_text(&value["error"])?,
                    pending_uri: if value["pending_uri"].is_null() {
                        None
                    } else {
                        Some(media_uri(&value["pending_uri"])?)
                    },
                    cleanup_attempted: value["cleanup_attempted"]
                        .as_bool()
                        .ok_or("missing cleanup status")?,
                }),
                _ => Err("invalid export journal state".into()),
            }
        }

        fn unfinished_uri(&self) -> Option<&str> {
            match self {
                Self::Reserved { pending_uri, .. } | Self::Copied { pending_uri, .. } => {
                    Some(pending_uri)
                }
                _ => None,
            }
        }
    }

    fn read_export_journal(journal: &Path) -> io::Result<ExportRecords> {
        let bytes = match fs::read(journal) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(error) => return Err(error),
        };
        let parsed = serde_json::from_slice::<Value>(&bytes).ok();
        let mut records = BTreeMap::new();
        let mut damaged = false;
        match parsed.as_ref().and_then(Value::as_object) {
            Some(entries) => {
                for (id, value) in entries {
                    match DownloadExportState::from_json(value) {
                        Ok(state) => {
                            records.insert(id.clone(), state);
                        }
                        Err(_) => damaged = true,
                    }
                }
            }
            None => damaged = true,
        }
        if damaged {
            // Reserve a new backup name exclusively; never overwrite another recovery copy.
            let mut suffix = 0u32;
            loop {
                let backup = journal.with_extension(format!("corrupt-{suffix}.json"));
                match fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&backup)
                {
                    Ok(mut file) => {
                        file.write_all(&bytes)?;
                        file.sync_all()?;
                        write_export_journal(journal, &records)?;
                        eprintln!(
                            "MioCube Downloads index recovered; original: {}",
                            backup.display()
                        );
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => suffix += 1,
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(records)
    }

    fn write_export_journal(journal: &Path, records: &ExportRecords) -> io::Result<()> {
        let tmp = journal.with_extension("tmp");
        let mut file = fs::File::create(&tmp)?;
        let records = records
            .iter()
            .map(|(id, state)| (id.clone(), state.to_json()))
            .collect::<serde_json::Map<String, Value>>();
        serde_json::to_writer(&mut file, &records)?;
        file.sync_all()?;
        fs::rename(tmp, journal)
    }

    fn checkpoint(
        journal: &Path,
        records: &mut ExportRecords,
        views: &ExportViews,
        id: &str,
        next: DownloadExportState,
    ) -> io::Result<()> {
        let previous = records.insert(id.to_owned(), next.clone());
        if let Err(error) = write_export_journal(journal, records) {
            let pending_uri = next.unfinished_uri().map(str::to_owned).or_else(|| {
                previous
                    .as_ref()
                    .and_then(|state| state.unfinished_uri().map(str::to_owned))
            });
            views.lock().unwrap().insert(
                id.to_owned(),
                DownloadExportState::Failed {
                    stage: DownloadExportStage::Journal,
                    error: crate::sanitize_diagnostic_text(&error.to_string()),
                    pending_uri,
                    cleanup_attempted: false,
                },
            );
            match previous {
                Some(previous) => {
                    records.insert(id.to_owned(), previous);
                }
                None => {
                    records.remove(id);
                }
            }
            return Err(error);
        }
        views.lock().unwrap().insert(id.to_owned(), next);
        Ok(())
    }

    struct ExportJob<'a> {
        id: &'a str,
        journal: &'a Path,
        records: &'a mut ExportRecords,
        views: &'a ExportViews,
    }

    impl ExportJob<'_> {
        fn checkpoint(&mut self, next: DownloadExportState) -> bool {
            checkpoint(self.journal, self.records, self.views, self.id, next).is_ok()
        }

        fn fail(&mut self, stage: DownloadExportStage, error: &str, uri: Option<String>) {
            let cleanup_attempted = uri.is_some();
            if let Some(uri) = &uri {
                let _ = downloads_call("cleanup", json!({"pending_uri": uri}));
            }
            self.checkpoint(DownloadExportState::Failed {
                stage,
                error: crate::sanitize_diagnostic_text(error),
                pending_uri: uri,
                cleanup_attempted,
            });
        }

        fn run(
            &mut self,
            name: &str,
            bytes: u64,
            source: impl FnOnce() -> Result<PathBuf, String>,
        ) {
            use DownloadExportStage as Stage;
            use DownloadExportState as State;
            let prior = self.records.get(self.id).cloned();
            if matches!(prior, Some(State::Published { .. } | State::Failed { .. })) {
                return;
            }
            if bytes > i64::MAX as u64 {
                self.fail(
                    Stage::ReadSource,
                    "Export size exceeds Android Long",
                    prior
                        .as_ref()
                        .and_then(|state| state.unfinished_uri().map(str::to_owned)),
                );
                return;
            }
            let mut copied = false;
            let source = if let Some(State::Copied {
                bytes: count,
                pending_uri,
                ..
            }) = &prior
            {
                if bytes != *count {
                    self.fail(
                        Stage::Copy,
                        "Copied byte count differs from receipt",
                        Some(pending_uri.clone()),
                    );
                    return;
                }
                copied = true;
                None
            } else {
                match source() {
                    Ok(source) => Some(source),
                    Err(error) => {
                        self.fail(
                            Stage::ReadSource,
                            &error,
                            prior
                                .as_ref()
                                .and_then(|state| state.unfinished_uri().map(str::to_owned)),
                        );
                        return;
                    }
                }
            };
            let (pending_uri, candidate_name) = match prior {
                Some(
                    State::Reserved {
                        pending_uri,
                        candidate_name,
                    }
                    | State::Copied {
                        pending_uri,
                        candidate_name,
                        ..
                    },
                ) => (pending_uri, candidate_name),
                _ => {
                    let reserved = downloads_call(
                        "reserve",
                        json!({"transfer_id": self.id,
                        "display_name": name, "mime_type": export_mime(name)}),
                    );
                    let value = match reserved {
                        Ok(value) => value,
                        Err(error) => {
                            self.fail(Stage::Reserve, &error, None);
                            return;
                        }
                    };
                    let uri = match media_uri(&value["pending_uri"]) {
                        Ok(uri) => uri,
                        Err(error) => {
                            self.fail(Stage::Reserve, &error, None);
                            return;
                        }
                    };
                    let candidate = match media_text(&value["candidate_name"]) {
                        Ok(candidate) => candidate,
                        Err(error) => {
                            self.fail(Stage::Reserve, &error, Some(uri));
                            return;
                        }
                    };
                    if !self.checkpoint(State::Reserved {
                        pending_uri: uri.clone(),
                        candidate_name: candidate.clone(),
                    }) {
                        let _ = downloads_call("cleanup", json!({"pending_uri": uri}));
                        return;
                    }
                    (uri, candidate)
                }
            };
            if let Some(path) = source {
                if EXPORT_SHUTDOWN.load(Ordering::Acquire) {
                    return;
                }
                let Some(path) = path.to_str() else {
                    self.fail(
                        Stage::ReadSource,
                        "Private receipt path is not UTF-8",
                        Some(pending_uri),
                    );
                    return;
                };
                let reply = downloads_call(
                    "copy",
                    json!({
                        "pending_uri": pending_uri, "staging_path": path, "expected_bytes": bytes,
                    }),
                );
                if EXPORT_SHUTDOWN.load(Ordering::Acquire) {
                    // Keep the durable reservation. Recovery truncates before recopying.
                    return;
                }
                match reply {
                    Ok(value) if value["bytes"].as_u64() == Some(bytes) => {}
                    Ok(_) => {
                        self.fail(
                            Stage::Copy,
                            "Copied byte count differs from receipt",
                            Some(pending_uri),
                        );
                        return;
                    }
                    Err(error) => {
                        self.fail(Stage::Copy, &error, Some(pending_uri));
                        return;
                    }
                }
                copied = self.checkpoint(State::Copied {
                    pending_uri: pending_uri.clone(),
                    candidate_name,
                    bytes,
                });
            }
            if !copied || EXPORT_SHUTDOWN.load(Ordering::Acquire) {
                return;
            }
            let result =
                downloads_call("publish", json!({"pending_uri": pending_uri})).and_then(|value| {
                    Ok(State::Published {
                        uri: media_uri(&value["uri"])?,
                        display_name: media_text(&value["display_name"])?,
                        relative_path: media_text(&value["relative_path"])?,
                    })
                });
            match result {
                Ok(published) => {
                    self.checkpoint(published);
                }
                Err(error) => self.fail(Stage::Publish, &error, Some(pending_uri)),
            }
        }
    }

    fn is_download_task(task: &miocube_native::file_transfer::FileTaskStatus) -> bool {
        task.direction == "receive"
            && !task.directory
            && task.state == miocube_native::file_transfer::FileState::Complete
            && task.receipt.is_some()
    }

    // The blocking worker owns the journal and all media operations for a host lease.
    fn export_downloads(
        client: Arc<NativeClient>,
        profile: PathBuf,
        views: ExportViews,
        handle: tokio::runtime::Handle,
        mut stop: oneshot::Receiver<()>,
    ) {
        let journal = profile.join("android-download-exports.json");
        let mut records = None;
        let mut reconciled = false;
        let private = app_data_dir().and_then(|path| path.canonicalize().ok());
        while !EXPORT_SHUTDOWN.load(Ordering::Acquire) {
            if records.is_none() {
                match read_export_journal(&journal) {
                    Ok(loaded) => {
                        *views.lock().unwrap() = loaded.clone();
                        records = Some(loaded);
                    }
                    Err(error) => {
                        let error = crate::sanitize_diagnostic_text(&error.to_string());
                        let mut views = views.lock().unwrap();
                        for task in client.file_tasks().into_iter().filter(is_download_task) {
                            views.insert(
                                task.id,
                                DownloadExportState::Failed {
                                    stage: DownloadExportStage::Journal,
                                    error: error.clone(),
                                    pending_uri: None,
                                    cleanup_attempted: false,
                                },
                            );
                        }
                    }
                }
            }
            if let Some(records) = &mut records {
                if !reconciled {
                    let keep: Vec<_> = records
                        .values()
                        .filter_map(DownloadExportState::unfinished_uri)
                        .collect();
                    match downloads_call("reconcile", json!({"kept_pending_uris": keep})) {
                        Ok(_) => reconciled = true,
                        Err(error) => {
                            eprintln!("MioCube Downloads startup reconciliation: {error}")
                        }
                    }
                }
                let tasks: Vec<_> = client
                    .file_tasks()
                    .into_iter()
                    .filter(is_download_task)
                    .collect();
                let ids: std::collections::BTreeSet<_> =
                    tasks.iter().map(|task| task.id.clone()).collect();
                let unfinished: Vec<_> = records
                    .iter()
                    .filter(|(id, state)| !ids.contains(*id) && state.unfinished_uri().is_some())
                    .map(|(id, state)| (id.clone(), state.clone()))
                    .collect();
                for (id, state) in unfinished {
                    if EXPORT_SHUTDOWN.load(Ordering::Acquire) {
                        break;
                    }
                    let mut job = ExportJob {
                        id: &id,
                        journal: &journal,
                        records,
                        views: &views,
                    };
                    match state {
                        DownloadExportState::Copied {
                            candidate_name,
                            bytes,
                            ..
                        } => {
                            job.run(&candidate_name, bytes, || {
                                Err("Missing private receipt path".into())
                            });
                        }
                        DownloadExportState::Reserved { pending_uri, .. } => {
                            job.fail(
                                DownloadExportStage::ReadSource,
                                "Private receipt is no longer available",
                                Some(pending_uri),
                            );
                        }
                        _ => unreachable!("unfinished export"),
                    }
                }
                for task in tasks {
                    if EXPORT_SHUTDOWN.load(Ordering::Acquire) {
                        break;
                    }
                    let receipt = task.receipt.expect("complete task receipt");
                    let mut job = ExportJob {
                        id: &task.id,
                        journal: &journal,
                        records,
                        views: &views,
                    };
                    job.run(&task.name, receipt.size, || {
                        if !is_basename(&receipt.saved_name) {
                            return Err("Invalid receipt file name".into());
                        }
                        let path = task.local_path.ok_or("Missing private receipt path")?;
                        if path.file_name().and_then(|s| s.to_str())
                            != Some(receipt.saved_name.as_str())
                            || !path
                                .symlink_metadata()
                                .map_err(|e| e.to_string())?
                                .is_file()
                        {
                            return Err("Invalid private receipt path".into());
                        }
                        let path = path.canonicalize().map_err(|e| e.to_string())?;
                        if !private.as_ref().is_some_and(|root| path.starts_with(root)) {
                            return Err("Receipt path outside private files".into());
                        }
                        Ok(path)
                    });
                }
            }
            // Host retirement closes the channel independently of any filesystem/MediaStore locks.
            let stopped = handle.block_on(async {
                tokio::select! {
                    _ = &mut stop => true,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => false,
                }
            });
            if stopped {
                return;
            }
        }
    }

    pub(crate) fn downloads_export_snapshot() -> BTreeMap<String, DownloadExportState> {
        let Some((client, views)) = HOST
            .lock()
            .unwrap()
            .as_ref()
            .map(|host| (host.client.clone(), host.export_views.clone()))
        else {
            return BTreeMap::new();
        };
        let mut snapshot = views.lock().unwrap().clone();
        for task in client.file_tasks().into_iter().filter(is_download_task) {
            snapshot
                .entry(task.id)
                .or_insert(DownloadExportState::PrivateReceived);
        }
        snapshot
    }

    struct Host {
        client: Arc<NativeClient>,
        lease: HostLease,
        stop_exports: oneshot::Sender<()>,
        export_views: ExportViews,
        exports: tokio::task::JoinHandle<()>,
    }

    static HOST: Mutex<Option<Host>> = Mutex::new(None);
    // HostService calls start/stop on its lease executor. Serialize transitions
    // without holding the published-client mutex through IO or shutdown.
    static TRANSITION: Mutex<()> = Mutex::new(());

    enum HostLifecycle {
        Idle,
        Starting,
        Running,
        Stopping,
        StoppedByUser,
        Failed(String),
    }

    static LIFECYCLE: Mutex<HostLifecycle> = Mutex::new(HostLifecycle::Idle);

    pub(super) fn record_failure(message: &str) {
        let error = crate::sanitize_diagnostic_text(message);
        *LIFECYCLE.lock().unwrap() = HostLifecycle::Failed(error);
    }

    pub(crate) fn android_host_state() -> AndroidHostState {
        match &*LIFECYCLE.lock().unwrap() {
            HostLifecycle::Idle | HostLifecycle::StoppedByUser => AndroidHostState::Stopped,
            HostLifecycle::Starting => AndroidHostState::Starting,
            HostLifecycle::Running => AndroidHostState::Running,
            HostLifecycle::Stopping => AndroidHostState::Stopping,
            HostLifecycle::Failed(detail) => AndroidHostState::Failed(detail.clone()),
        }
    }

    pub(crate) fn request_host_start() -> AndroidHostState {
        if android_host_state() != AndroidHostState::Stopping {
            ensure_host_started();
        }
        android_host_state()
    }

    pub(super) fn mark_stopping() {
        let mut lifecycle = LIFECYCLE.lock().unwrap();
        *lifecycle = HostLifecycle::Stopping;
        EXPORT_SHUTDOWN.store(true, Ordering::Release);
    }

    pub(super) fn is_host_stop_requested() -> bool {
        matches!(
            *LIFECYCLE.lock().unwrap(),
            HostLifecycle::Stopping | HostLifecycle::StoppedByUser
        )
    }

    pub(super) fn mark_stopped_by_user() {
        let mut lifecycle = LIFECYCLE.lock().unwrap();
        if matches!(*lifecycle, HostLifecycle::Stopping) {
            *lifecycle = HostLifecycle::StoppedByUser;
        }
    }

    pub(crate) fn request_host_stop() -> AndroidHostState {
        {
            let mut lifecycle = LIFECYCLE.lock().unwrap();
            match &*lifecycle {
                HostLifecycle::Stopping => return AndroidHostState::Stopping,
                HostLifecycle::Idle | HostLifecycle::StoppedByUser => {
                    return AndroidHostState::Stopped;
                }
                _ => *lifecycle = HostLifecycle::Stopping,
            }
        }
        match with_bridge(|env, class| {
            env.call_static_method(class, "requestHostStop", "()Z", &[])?
                .z()
        }) {
            Ok(true) => {}
            Ok(false) => {
                record_failure("Android 未能提交停止节点请求。");
            }
            Err(error) => {
                record_failure(&error);
            }
        }
        android_host_state()
    }

    fn ensure_host_started() {
        if running_client().is_some() {
            return;
        }
        {
            let mut lifecycle = LIFECYCLE.lock().unwrap();
            if matches!(*lifecycle, HostLifecycle::Stopping) {
                return;
            }
            *lifecycle = HostLifecycle::Starting;
        }
        let result = with_bridge(|env, class| {
            env.call_static_method(class, "ensureHostStarted", "()Z", &[])?
                .z()
        });
        let error = match result {
            Ok(true) => return,
            Ok(false) => "Android 未能启动后台节点服务。".into(),
            Err(error) => error,
        };
        record_failure(&error);
    }

    pub(crate) fn runtime() -> &'static Runtime {
        static RUNTIME: OnceLock<Runtime> = OnceLock::new();
        RUNTIME.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("miocube-android")
                .thread_stack_size(8 * 1024 * 1024)
                .enable_all()
                .build()
                .expect("MioCube Android runtime")
        })
    }

    pub(super) fn start(profile_dir: &Path) -> lease::Start {
        let _transition = TRANSITION.lock().unwrap();
        let directory = profile_dir.join("node");
        let active = HOST
            .lock()
            .unwrap()
            .as_ref()
            .map(|host| host.lease.directory().to_owned());
        let result = lease::start(&directory, active.as_deref(), || {
            open(profile_dir, &directory)
        });
        let mut lifecycle = LIFECYCLE.lock().unwrap();
        if !matches!(*lifecycle, HostLifecycle::Stopping) {
            match &result {
                lease::Start::MissingIdentity => *lifecycle = HostLifecycle::Idle,
                lease::Start::StartFailed(error) if active.is_none() => {
                    *lifecycle = HostLifecycle::Failed(error.clone());
                }
                _ => {}
            }
        }
        result
    }

    fn open(profile_dir: &Path, directory: &Path) -> Result<(), String> {
        {
            let mut lifecycle = LIFECYCLE.lock().unwrap();
            if !matches!(*lifecycle, HostLifecycle::Stopping) {
                *lifecycle = HostLifecycle::Starting;
            }
        }
        let profile = profile_dir.to_owned();
        let directory = directory.to_owned();
        // block_on polls its own future on the JNI caller. Only wait for the worker here.
        let result = runtime().block_on(async move {
            runtime()
                .spawn(async move {
                    let lease = HostLease::acquire(directory)?;
                    register_android_vpn_host(Arc::new(VpnHost));
                    publish_inventory(read_network_inventory().ok());
                    clipboard::register_bridge(clipboard::ClipboardBridge {
                        session: clipboard_session,
                        read: read_clipboard_snapshot,
                        write: write_remote_clipboard,
                    });
                    let client =
                        Box::pin(NativeClient::open(lease.directory(), Ipv4Addr::UNSPECIFIED))
                            .await?;
                    if matches!(is_vpn_prepared(), Ok(false)) {
                        client.android_restore_vpn_authorization_required();
                    }
                    client.set_virtual_network_service_mode(false);
                    // Android's SystemDownloads has no filesystem path. A corrupt
                    // preference is a real error; don't silently replace it.
                    if let Err(error) = client.file_receive_folder() {
                        if !error
                            .downcast_ref::<io::Error>()
                            .is_some_and(|err| err.kind() == io::ErrorKind::NotFound)
                        {
                            return Err(error);
                        }
                        let staging = profile.join("received");
                        tokio::fs::create_dir_all(&staging).await?;
                        let folder =
                            miocube_native::native_client::FileReceiveFolder::ChosenDirectory(
                                staging,
                            );
                        client.set_file_receive_folder(folder).await?;
                    }
                    let client = Arc::new(client);
                    let (stop_exports, stopped) = oneshot::channel();
                    let export_views = Arc::new(Mutex::new(BTreeMap::new()));
                    {
                        let lifecycle = LIFECYCLE.lock().unwrap();
                        if !matches!(*lifecycle, HostLifecycle::Stopping) {
                            EXPORT_SHUTDOWN.store(false, Ordering::Release);
                        }
                    }
                    let export_client = client.clone();
                    let views = export_views.clone();
                    let handle = tokio::runtime::Handle::current();
                    let exports = tokio::task::spawn_blocking(move || {
                        export_downloads(export_client, profile, views, handle, stopped)
                    });
                    Ok::<_, miocube_native::native_client::ClientError>(Host {
                        client,
                        stop_exports,
                        exports,
                        export_views,
                        lease,
                    })
                })
                .await?
        });
        let host = result.map_err(|error| crate::sanitize_diagnostic_text(&error.to_string()))?;
        let client = host.client.clone();
        *HOST.lock().unwrap() = Some(host);
        client.android_vpn_host_ready();
        let mut lifecycle = LIFECYCLE.lock().unwrap();
        if !matches!(*lifecycle, HostLifecycle::Stopping) {
            *lifecycle = HostLifecycle::Running;
        }
        Ok(())
    }

    pub(super) fn stop(by_user: bool) -> lease::Stop {
        let _transition = TRANSITION.lock().unwrap();
        mark_stopping();
        let host = HOST.lock().unwrap().take();
        let result = lease::stop(host, |host| {
            PICKS.lock().unwrap().clear();
            suspend_data_plane();
            host.client.android_stop_clipboard_session();
            NativeClient::publish_android_interfaces(None);
            notify_android_network_changed(None);
            let result = runtime().block_on(async move {
                runtime()
                    .spawn(async move {
                        let _ = host.stop_exports.send(());
                        let exports = host.exports.await;
                        SESSIONS.close_all().await;
                        let retired = host.client.retire_runtime().await;
                        drop(host.lease);
                        retired?;
                        exports?;
                        Ok::<_, miocube_native::native_client::ClientError>(())
                    })
                    .await?
            });
            result.map_err(|error| crate::sanitize_diagnostic_text(&error.to_string()))
        });
        match &result {
            lease::Stop::Failed(error) => record_failure(error),
            // The Kotlin service publishes StoppedByUser only after unbinding
            // the observers and releasing its started lifetime on the main looper.
            _ if by_user => {}
            _ => *LIFECYCLE.lock().unwrap() = HostLifecycle::Idle,
        }
        result
    }

    pub(crate) fn running_client() -> Option<Arc<NativeClient>> {
        HOST.lock()
            .unwrap()
            .as_ref()
            .map(|host| host.client.clone())
    }

    pub(crate) fn with_running_client<T>(
        client: &Arc<NativeClient>,
        f: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let host = HOST.lock().unwrap();
        if !host
            .as_ref()
            .is_some_and(|host| Arc::ptr_eq(&host.client, client))
        {
            return Err("MioCube 节点已停止。".into());
        }
        f()
    }

    pub(crate) async fn send_picked_file(intent: FilePick) -> Result<(), String> {
        let client = running_client().ok_or("MioCube 节点未运行。")?;
        let (intent, picked) = request_pick_file_for_send(intent).await?;
        let file = tokio::fs::File::open(&picked.path)
            .await
            .map_err(|error| error.to_string())?;
        let metadata = file.metadata().await.map_err(|error| error.to_string())?;
        if !metadata.is_file() {
            return Err("无法读取所选文件。".into());
        }
        with_running_client(&client, || Ok(()))?;
        let size = metadata.len();
        // Keep the staging object owned by the send job across transfer and resume.
        let source = StagedSource { file, picked };
        match intent {
            FilePick::Send(peer) => {
                let name = source.picked.display_name.clone();
                if !is_basename(&name) {
                    return Err("所选文件的名称不受支持。".into());
                }
                client
                    .start_file(peer, name, size, source)
                    .await
                    .map(|_| ())
            }
            FilePick::Reselect(task) => client.continue_file_from_source(&task, size, source).await,
        }
        .map_err(|error| error.to_string())
    }

    struct StagedSource {
        file: tokio::fs::File,
        picked: PickedFile,
    }

    impl FileSource for StagedSource {
        fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>> {
            Box::pin(async move {
                self.file
                    .seek(SeekFrom::Start(offset))
                    .await
                    .map_err(|_| FileError::SourceFailed)?;
                let mut bytes = vec![0; length];
                self.file
                    .read_exact(&mut bytes)
                    .await
                    .map_err(|_| FileError::SourceFailed)?;
                Ok(bytes)
            })
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeInitAppContext(
    mut env: JNIEnv,
    class: JClass,
    application: JObject,
    data_dir: JString,
) {
    static INIT: Mutex<()> = Mutex::new(());
    let initialized = jni_boundary(&mut env, false, |env| {
        let _init = INIT.lock().unwrap();
        if APP.get().is_some() {
            return Ok(true);
        }
        let files = nullable_string(env, &data_dir)?
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or(JniError::NullPtr("Android files directory"))?;
        let vm = env.get_java_vm()?;
        let class = env.new_global_ref(&class)?;
        #[cfg(feature = "host-runtime")]
        let application = {
            if application.is_null() {
                return Err(JniError::NullPtr("Android application context"));
            }
            let application = env.new_global_ref(&application)?;
            // SAFETY: both VM and application global reference outlive the host runtime.
            unsafe {
                miocube_native::native_client::NativeClient::install_android_jni_context(
                    vm.get_java_vm_pointer().cast(),
                    application.as_obj().as_raw().cast(),
                );
            }
            application
        };
        #[cfg(not(feature = "host-runtime"))]
        let _ = application;
        Ok(APP
            .set(AppContext {
                vm,
                class,
                files,
                #[cfg(feature = "host-runtime")]
                _application: application,
            })
            .is_ok())
    });
    if !initialized {
        let _ = jni_boundary(&mut env, (), |env| {
            env.throw_new(
                "java/lang/IllegalStateException",
                "MioCube JNI initialization failed",
            )
        });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeStartHost(
    mut env: JNIEnv,
    _: JClass,
    data_dir: JString,
) -> jstring {
    jni_boundary(&mut env, ptr::null_mut(), |env| {
        let profile = nullable_string(env, &data_dir)?;
        #[cfg(feature = "host-runtime")]
        let outcome = match profile {
            Some(profile) if Path::new(&profile).is_absolute() => host::start(Path::new(&profile)),
            _ => lease::Start::StartFailed("节点目录无效。".into()),
        };
        #[cfg(feature = "host-runtime")]
        let reply = match outcome {
            lease::Start::Started => "started".into(),
            lease::Start::AlreadyRunning => "alreadyRunning".into(),
            lease::Start::MissingIdentity => "missingIdentity".into(),
            lease::Start::StartFailed(detail) => format!("startFailed:{detail}"),
        };
        #[cfg(not(feature = "host-runtime"))]
        let reply = {
            let _ = profile;
            "startFailed:此版本不支持后台节点。"
        };
        jni_string(env, reply)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeStopHost(
    mut env: JNIEnv,
    _: JClass,
    by_user: jboolean,
) -> jstring {
    jni_boundary(&mut env, ptr::null_mut(), |env| {
        #[cfg(feature = "host-runtime")]
        let reply = match host::stop(by_user == JNI_TRUE) {
            lease::Stop::AlreadyStopped => "alreadyStopped".into(),
            lease::Stop::Released => "released".into(),
            lease::Stop::Failed(error) => format!("stopFailed:{error}"),
        };
        #[cfg(not(feature = "host-runtime"))]
        let reply = {
            let _ = by_user;
            "alreadyStopped"
        };
        jni_string(env, reply)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeHostStopping(
    mut env: JNIEnv,
    _: JClass,
) {
    jni_boundary(&mut env, (), |_| {
        #[cfg(feature = "host-runtime")]
        host::mark_stopping();
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeHostStoppedByUser(
    mut env: JNIEnv,
    _: JClass,
) {
    jni_boundary(&mut env, (), |_| {
        #[cfg(feature = "host-runtime")]
        host::mark_stopped_by_user();
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeIsHostStopRequested(
    mut env: JNIEnv,
    _: JClass,
) -> jboolean {
    jni_boundary(&mut env, JNI_TRUE, |_| {
        #[cfg(feature = "host-runtime")]
        return Ok(java_bool(host::is_host_stop_requested()));
        #[cfg(not(feature = "host-runtime"))]
        Ok(JNI_FALSE)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeReportHostFailure(
    mut env: JNIEnv,
    _: JClass,
    detail: JString,
) {
    jni_boundary(&mut env, (), |env| {
        #[cfg(not(feature = "host-runtime"))]
        let _ = (env, detail);
        #[cfg(feature = "host-runtime")]
        if let Some(detail) = nullable_string(env, &detail)? {
            host::record_failure(&detail);
        }
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_isExportShutdownRequested(
    mut env: JNIEnv,
    _: JClass,
) -> jboolean {
    jni_boundary(&mut env, JNI_TRUE, |_| {
        #[cfg(feature = "host-runtime")]
        return Ok(java_bool(host::EXPORT_SHUTDOWN.load(Ordering::Acquire)));
        #[cfg(not(feature = "host-runtime"))]
        Ok(JNI_TRUE)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeIsHostRunning(
    mut env: JNIEnv,
    _: JClass,
) -> jboolean {
    jni_boundary(&mut env, JNI_FALSE, |_| {
        #[cfg(feature = "host-runtime")]
        return Ok(java_bool(running_client().is_some()));
        #[cfg(not(feature = "host-runtime"))]
        Ok(JNI_FALSE)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeIsVpnMember(
    mut env: JNIEnv,
    _: JClass,
) -> jboolean {
    jni_boundary(&mut env, JNI_FALSE, |_| {
        #[cfg(feature = "host-runtime")]
        return Ok(java_bool(
            running_client().is_some_and(|client| client.android_vpn_member()),
        ));
        #[cfg(not(feature = "host-runtime"))]
        Ok(JNI_FALSE)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeOnVpnRevoked(
    mut env: JNIEnv,
    _: JClass,
    generation: jlong,
) {
    jni_boundary(&mut env, (), |_| {
        #[cfg(not(feature = "host-runtime"))]
        let _ = generation;
        #[cfg(feature = "host-runtime")]
        if generation > 0 {
            miocube_native::virtual_network::tun::android::on_vpn_revoked(generation as u64);
        }
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeOnVpnDestroyed(
    mut env: JNIEnv,
    _: JClass,
    generation: jlong,
) {
    jni_boundary(&mut env, (), |_| {
        #[cfg(not(feature = "host-runtime"))]
        let _ = generation;
        #[cfg(feature = "host-runtime")]
        if generation > 0 {
            miocube_native::virtual_network::tun::android::on_vpn_destroyed(generation as u64);
        }
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeDisableVpn(
    mut env: JNIEnv,
    _: JClass,
    generation: jlong,
) {
    jni_boundary(&mut env, (), |_| {
        #[cfg(not(feature = "host-runtime"))]
        let _ = generation;
        #[cfg(feature = "host-runtime")]
        if generation > 0
            && let Some(client) = running_client()
        {
            runtime().spawn(async move {
                if with_running_client(&client, || Ok(())).is_ok()
                    && let Err(error) = client
                        .disable_virtual_network_for_android_lease(generation as u64)
                        .await
                {
                    eprintln!("关闭虚拟组网失败：{error}");
                }
            });
        }
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeOnVpnConsentResult(
    mut env: JNIEnv,
    _: JClass,
    granted: jboolean,
) {
    jni_boundary(&mut env, (), |_| {
        if let Some(sender) = CONSENT.lock().unwrap().take() {
            #[cfg(feature = "host-runtime")]
            if granted != JNI_FALSE {
                miocube_native::virtual_network::tun::android::clear_revocation();
            }
            let _ = sender.send(granted != JNI_FALSE);
        }
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeOnNetworkChanged(
    mut env: JNIEnv,
    _: JClass,
    json: JString,
) {
    jni_boundary(&mut env, (), |env| {
        #[cfg(not(feature = "host-runtime"))]
        let _ = (env, json);
        #[cfg(feature = "host-runtime")]
        {
            let inventory = nullable_string(env, &json)?.and_then(|s| parse_inventory(&s).ok());
            host::publish_inventory(inventory);
            if let Some(client) = running_client() {
                runtime().spawn(async move {
                    if with_running_client(&client, || Ok(())).is_ok() {
                        client.android_network_changed().await;
                    }
                });
            }
        }
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeOnClipboardChanged(
    mut env: JNIEnv,
    _: JClass,
    generation: jlong,
) {
    jni_boundary(&mut env, (), |_| {
        #[cfg(not(feature = "host-runtime"))]
        let _ = generation;
        #[cfg(feature = "host-runtime")]
        if generation > 0 {
            clipboard::notify_changed(generation as u64);
        }
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeIsClipboardSessionCurrent(
    mut env: JNIEnv,
    _: JClass,
    generation: jlong,
) -> jboolean {
    jni_boundary(&mut env, JNI_FALSE, |_| {
        #[cfg(not(feature = "host-runtime"))]
        let _ = generation;
        #[cfg(feature = "host-runtime")]
        return Ok(java_bool(
            generation > 0 && clipboard::is_current(generation as u64),
        ));
        #[cfg(not(feature = "host-runtime"))]
        Ok(JNI_FALSE)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeStreamPollEvent(
    mut env: JNIEnv,
    _: JClass,
    session_handle: jlong,
    payload_buffer: JByteBuffer,
    out_meta: JLongArray,
) -> jint {
    jni_boundary(&mut env, ERROR, |env| {
        if payload_buffer.is_null() || out_meta.is_null() || env.get_array_length(&out_meta)? < 8 {
            return Ok(ERROR);
        }
        let capacity = env.get_direct_buffer_capacity(&payload_buffer)?;
        let address = env.get_direct_buffer_address(&payload_buffer)?;
        if capacity > isize::MAX as usize {
            return Ok(ERROR);
        }
        let mut meta = [0; 8];
        #[cfg(feature = "host-runtime")]
        let code = {
            use crate::android_stream_viewer::{POLL_TIMEOUT, SESSIONS};
            // StreamDecoder's single worker owns this writable allocateDirect buffer.
            // This slice never outlives the JNI call or escapes to the producer.
            let dst = unsafe { std::slice::from_raw_parts_mut(address, capacity) };
            SESSIONS.poll_event(session_handle, dst, &mut meta, POLL_TIMEOUT)
        };
        #[cfg(not(feature = "host-runtime"))]
        let code = {
            let _ = (session_handle, address, &mut meta);
            CLOSED
        };
        env.set_long_array_region(&out_meta, 0, &meta)?;
        Ok(code)
    })
}

#[cfg(feature = "host-runtime")]
use crate::android_stream_viewer::SESSIONS;
#[cfg(feature = "host-runtime")]
use miocube_native::desktop_stream::{KeyframeReason, MouseButton};

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeStreamReportPresented(
    mut env: JNIEnv,
    _: JClass,
    session_handle: jlong,
    epoch: jlong,
    sequence: jlong,
) {
    jni_boundary(&mut env, (), |_| {
        #[cfg(feature = "host-runtime")]
        if let Some(session) = SESSIONS.get(session_handle) {
            session.report_presented(epoch as u64, sequence as u64);
        }
        #[cfg(not(feature = "host-runtime"))]
        let _ = (session_handle, epoch, sequence);
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeStreamRequestKeyframe(
    mut env: JNIEnv,
    _: JClass,
    session_handle: jlong,
    epoch: jlong,
    reason: jint,
) {
    jni_boundary(&mut env, (), |_| {
        #[cfg(feature = "host-runtime")]
        {
            let reason = match reason {
                0 => KeyframeReason::SequenceGap,
                1 => KeyframeReason::DecoderError,
                2 => KeyframeReason::EpochMismatch,
                3 => KeyframeReason::Explicit,
                _ => return Ok(()),
            };
            if let Some(session) = SESSIONS.get(session_handle) {
                session.request_keyframe(epoch as u64, reason);
            }
        }
        #[cfg(not(feature = "host-runtime"))]
        let _ = (session_handle, epoch, reason);
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeStreamSendPointer(
    mut env: JNIEnv,
    _: JClass,
    session_handle: jlong,
    norm_x: jint,
    norm_y: jint,
    reliable: jboolean,
) {
    jni_boundary(&mut env, (), |_| {
        #[cfg(feature = "host-runtime")]
        if let (Ok(x), Ok(y), Some(session)) = (
            u16::try_from(norm_x),
            u16::try_from(norm_y),
            SESSIONS.get(session_handle),
        ) {
            session.send_pointer(x, y, reliable != JNI_FALSE);
        }
        #[cfg(not(feature = "host-runtime"))]
        let _ = (session_handle, norm_x, norm_y, reliable);
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeStreamSendMouseButton(
    mut env: JNIEnv,
    _: JClass,
    session_handle: jlong,
    button: jint,
    down: jboolean,
    norm_x: jint,
    norm_y: jint,
) {
    jni_boundary(&mut env, (), |_| {
        #[cfg(feature = "host-runtime")]
        {
            let button = match button {
                0 => MouseButton::Left,
                1 => MouseButton::Right,
                _ => return Ok(()),
            };
            if let (Ok(x), Ok(y), Some(session)) = (
                u16::try_from(norm_x),
                u16::try_from(norm_y),
                SESSIONS.get(session_handle),
            ) {
                session.send_mouse_button(button, down != JNI_FALSE, x, y);
            }
        }
        #[cfg(not(feature = "host-runtime"))]
        let _ = (session_handle, button, down, norm_x, norm_y);
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeStreamSendWheel(
    mut env: JNIEnv,
    _: JClass,
    session_handle: jlong,
    delta_x: jint,
    delta_y: jint,
) {
    jni_boundary(&mut env, (), |_| {
        #[cfg(feature = "host-runtime")]
        if let (Ok(y), Some(session)) = (i16::try_from(delta_y), SESSIONS.get(session_handle)) {
            session.send_wheel(delta_x, y);
        }
        #[cfg(not(feature = "host-runtime"))]
        let _ = (session_handle, delta_x, delta_y);
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeStreamSendKey(
    mut env: JNIEnv,
    _: JClass,
    session_handle: jlong,
    hid_usage: jint,
    down: jboolean,
) {
    jni_boundary(&mut env, (), |_| {
        #[cfg(feature = "host-runtime")]
        if let (Ok(usage @ 1..=0xff), Some(session)) =
            (u16::try_from(hid_usage), SESSIONS.get(session_handle))
        {
            session.send_key(usage, down != JNI_FALSE);
        }
        #[cfg(not(feature = "host-runtime"))]
        let _ = (session_handle, hid_usage, down);
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeStreamReleaseInput(
    mut env: JNIEnv,
    _: JClass,
    session_handle: jlong,
) {
    jni_boundary(&mut env, (), |_| {
        #[cfg(feature = "host-runtime")]
        if let Some(session) = SESSIONS.get(session_handle) {
            session.release_input();
        }
        #[cfg(not(feature = "host-runtime"))]
        let _ = session_handle;
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeStreamClose(
    mut env: JNIEnv,
    _: JClass,
    session_handle: jlong,
) {
    jni_boundary(&mut env, (), |_| {
        #[cfg(feature = "host-runtime")]
        SESSIONS.close(session_handle);
        #[cfg(not(feature = "host-runtime"))]
        let _ = session_handle;
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeStreamLastError(
    mut env: JNIEnv,
    _: JClass,
    session_handle: jlong,
) -> jstring {
    jni_boundary(&mut env, ptr::null_mut(), |_env| {
        #[cfg(feature = "host-runtime")]
        if let Some(error) = SESSIONS.last_error(session_handle) {
            return jni_string(_env, error);
        }
        #[cfg(not(feature = "host-runtime"))]
        let _ = session_handle;
        Ok(ptr::null_mut())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeDeliverPickedFile(
    mut env: JNIEnv,
    _: JClass,
    request_id: jlong,
    staging_path: JString,
    display_name: JString,
    error: JString,
) {
    jni_boundary(&mut env, (), |env| {
        let sender = PICKS.lock().unwrap().remove(&request_id);
        let converted = (|| -> JniResult<PickResult> {
            let path = nullable_string(env, &staging_path)?
                .map(PathBuf::from)
                .and_then(owned_picker_path);
            let picked = path.map(|path| PickedFile {
                path,
                display_name: String::new(),
            });
            if let Some(error) = nullable_string(env, &error)? {
                return Ok(Err(error));
            }
            match (picked, nullable_string(env, &display_name)?) {
                (Some(mut picked), Some(display_name)) => {
                    picked.display_name = display_name;
                    Ok(Ok(picked))
                }
                _ => Ok(Err("未收到所选文件。".into())),
            }
        })()
        .unwrap_or_else(|_| Err("无法读取所选文件。".into()));
        if let Some(sender) = sender {
            let _ = sender.send(converted);
        }
        // Unclaimed results drop their staging file here.
        Ok(())
    });
}
