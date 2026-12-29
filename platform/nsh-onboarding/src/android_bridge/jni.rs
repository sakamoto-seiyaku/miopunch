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

pub(crate) fn jni_system_accent_rgb() -> Option<(u8, u8, u8)> {
    let raw = with_bridge(|env, class| {
        env.call_static_method(class, "systemAccentRgb", "()I", &[])?
            .i()
    })
    .ok()?;
    if raw < 0 {
        return None;
    }
    let rgb = raw as u32;
    Some((
        ((rgb >> 16) & 0xff) as u8,
        ((rgb >> 8) & 0xff) as u8,
        (rgb & 0xff) as u8,
    ))
}

pub(crate) fn jni_set_system_bar_appearance(dark: bool) {
    if let Err(error) = with_bridge(|env, class| {
        env.call_static_method(
            class,
            "setSystemBarAppearance",
            "(Z)V",
            &[JValue::Bool(java_bool(dark))],
        )?
        .v()
    }) {
        eprintln!("无法更新 Android 系统栏外观：{error}");
    }
}

pub(crate) fn jni_open_browser_url(url: &str) -> bool {
    with_bridge(|env, class| {
        let url = env.new_string(url)?;
        env.call_static_method(
            class,
            "openBrowserUrl",
            "(Ljava/lang/String;)Z",
            &[JValue::Object(url.as_ref())],
        )?
        .z()
    })
    .unwrap_or(false)
}

// Keep the viewer reservation across Activity pauses, not just while focused.
#[cfg(feature = "host-runtime")]
static VIEWER_HANDLE: AtomicI64 = AtomicI64::new(0);

pub(crate) fn open_stream_viewer(
    session_handle: i64,
    peer_id: &str,
    peer_label: &str,
    codec: i32,
    width: i32,
    height: i32,
) -> Result<(), String> {
    #[cfg(feature = "host-runtime")]
    {
        VIEWER_HANDLE.store(session_handle, Ordering::Release);
        if crate::android_stream_host::busy() {
            return Err("请先结束本机屏幕共享。".into());
        }
    }
    let opened = with_bridge(|env, class| {
        let id = env.new_string(peer_id)?;
        let label = env.new_string(peer_label)?;
        env.call_static_method(
            class,
            "openStreamViewer",
            "(JLjava/lang/String;Ljava/lang/String;III)Z",
            &[
                JValue::Long(session_handle),
                JValue::Object(id.as_ref()),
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
use miocube_native::virtual_network::tun::android::{AndroidNetworkInventory, AndroidObservation};

#[cfg(feature = "host-runtime")]
fn parse_inventory(
    epoch: i64,
    sequence: i64,
    json: Option<&str>,
) -> Result<AndroidObservation, String> {
    if epoch < 0 || sequence <= 0 {
        return Err("Invalid inventory order".into());
    }
    let sample = json.map(|body| {
        let value: Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
        parse_snapshot(&value, epoch as u64)
    });
    Ok(AndroidObservation::from_sample(
        epoch as u64,
        sequence as u64,
        sample,
    ))
}

#[cfg(all(test, feature = "host-runtime"))]
#[test]
fn inventory_order_survives_absent_and_malformed_payloads() {
    for body in [None, Some("{"), Some("{}")] {
        let observation = parse_inventory(0, 7, body).unwrap();
        assert_eq!((observation.wifi_epoch, observation.sequence), (0, 7));
        assert!(observation.snapshot.is_none());
    }
    let empty = r#"{"physical_prefixes":[],"overlay_prefixes":[],"local_ips":[],"wifi_subnets":[],"interfaces":[]}"#;
    assert!(
        parse_inventory(0, 8, Some(empty))
            .unwrap()
            .snapshot
            .unwrap()
            .interfaces
            .is_empty()
    );
    assert!(parse_inventory(0, 0, None).is_err());
}

#[cfg(feature = "host-runtime")]
fn parse_snapshot(value: &Value, wifi_epoch: u64) -> Result<AndroidNetworkInventory, String> {
    use miocube_native::virtual_network::tun::TunRoute;
    use std::net::IpAddr;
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
        let (ip, bits) = prefix(ip, len.parse().map_err(|_| "Invalid prefix length")?)?;
        let cidr = format!("{ip}/{bits}");
        physical_prefixes.push(match ip {
            IpAddr::V4(_) => {
                TunRoute::V4(cidr.parse().map_err(|_| "Invalid physical IPv4 prefix")?)
            }
            IpAddr::V6(_) => {
                TunRoute::V6(cidr.parse().map_err(|_| "Invalid physical IPv6 prefix")?)
            }
        });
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
    // Never reconstruct a Network from links aggregated by interface name.
    let mut physical_subnets = Vec::new();
    for item in items("wifi_subnets")? {
        use miocube_native::virtual_network::tun::{
            AndroidExitBinding, ExitCandidate, PhysicalSubnetInfo,
        };
        let positive = |key: &str| {
            item[key]
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("Invalid Wi-Fi {key}"))
        };
        let network_generation = positive("network_generation")?;
        let network_handle = item["network_handle"]
            .as_i64()
            .filter(|h| *h != 0)
            .ok_or("Invalid Wi-Fi handle")? as u64;
        let (ip, len) = prefix(
            item["ip"].as_str().ok_or("Missing Wi-Fi address")?,
            positive("prefix")?,
        )?;
        let IpAddr::V4(local_ip) = ip else {
            return Err("Expected IPv4 Wi-Fi address".into());
        };
        if network_generation > wifi_epoch || !local_ips.contains(&ip) {
            return Err("Inconsistent Wi-Fi inventory".into());
        }
        let physical = PhysicalSubnetInfo {
            cidr: format!("{ip}/{len}")
                .parse()
                .map_err(|_| "Invalid Wi-Fi network")?,
            interface_name: item["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("Missing Wi-Fi interface")?
                .into(),
            interface_index: positive("index")?
                .try_into()
                .map_err(|_| "Invalid Wi-Fi index")?,
            local_ip,
            on_link: true,
            metric: 0,
        };
        physical_subnets.push(ExitCandidate {
            physical,
            android: Some(AndroidExitBinding {
                network_handle,
                network_generation,
            }),
        });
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
    Ok(AndroidNetworkInventory {
        physical_subnets,
        physical_prefixes,
        overlay_prefixes,
        local_ips,
        interfaces: links.into_values().collect(),
        identity,
    })
}

#[cfg(feature = "host-runtime")]
fn read_network_inventory() -> Result<AndroidObservation, String> {
    let (order, body) = with_bridge(|env, class| {
        let order = env.new_long_array(2)?;
        let value = env
            .call_static_method(
                class,
                "readNetworkInventory",
                "([J)Ljava/lang/String;",
                &[JValue::Object(order.as_ref())],
            )?
            .l()?;
        let mut stamp = [0; 2];
        env.get_long_array_region(&order, 0, &mut stamp)?;
        Ok((stamp, nullable_string(env, &JString::from(value))?))
    })?;
    parse_inventory(order[0], order[1], body.as_deref())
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
    serde_json::from_str(&reply).map_err(|error| error.to_string())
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
    request: i64,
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
    android_host_snapshot, android_host_state, downloads_export_snapshot,
    downloads_export_snapshot_for, request_host_start, request_host_stop, running_client, runtime,
    send_picked_file, with_running_client,
};

#[cfg(feature = "host-runtime")]
mod host {
    use super::*;
    use crate::android_stream_viewer::SESSIONS;
    use miocube_native::{
        client_host::HostLease,
        file_transfer::{FileError, FileFuture, FileSource},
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

    use super::super::{
        AndroidHostSnapshot, AndroidHostState,
        downloads::{
            self, ExportRecords, ExportViews, ExportWorker, MediaStore, PreparationError,
            Publication, media_text, media_uri,
        },
    };
    use miocube_native::virtual_network::tun::{TunRoute, android::*};
    use serde_json::json;
    use std::{
        io,
        sync::atomic::AtomicBool,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct VpnHost(i64);

    impl AndroidVpnHost for VpnHost {
        fn activation_ready(&self) -> bool {
            let snapshot = android_host_snapshot();
            snapshot.generation == self.0 && snapshot.client.is_some()
        }

        fn check_support(&self) -> io::Result<()> {
            // Consent is a member-only enable action, not a prerequisite for showing the control.
            app_data_dir()
                .map(|_| ())
                .ok_or_else(|| io::Error::other("Android host unavailable"))
        }
        fn reconfigure_tun(&self, spec: &AndroidTunSpec) -> io::Result<AndroidTunLease> {
            let snapshot = android_host_snapshot();
            if snapshot.generation != self.0
                || !snapshot
                    .client
                    .is_some_and(|client| client.android_vpn_member())
            {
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
        fn bind_lan_socket(
            &self,
            fd: std::os::fd::BorrowedFd<'_>,
            network: miocube_native::virtual_network::tun::AndroidExitBinding,
            vpn_lease_generation: u64,
        ) -> io::Result<()> {
            use std::os::fd::AsRawFd;
            if !self.activation_ready() {
                return Err(io::ErrorKind::NotConnected.into());
            }
            let status = with_bridge(|env, class| {
                env.call_static_method(
                    class,
                    "bindLanSocket",
                    "(IJJJ)I",
                    &[
                        JValue::Int(fd.as_raw_fd()),
                        JValue::Long(network.network_handle as jlong),
                        JValue::Long(network.network_generation as jlong),
                        JValue::Long(vpn_lease_generation as jlong),
                    ],
                )?
                .i()
            })
            .map_err(io::Error::other)?;
            match status {
                0 if self.activation_ready() => Ok(()),
                0 => Err(io::ErrorKind::NotConnected.into()),
                1 => Err(io::Error::new(
                    io::ErrorKind::AddrNotAvailable,
                    "Wi-Fi 已断开或更换",
                )),
                2 => Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "Android VPN 尚未就绪",
                )),
                3 => Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "系统拒绝局域网访问或 VPN 套接字保护",
                )),
                _ => Err(io::Error::other("无法绑定 Wi-Fi 套接字")),
            }
        }

        fn network_inventory(&self) -> io::Result<AndroidObservation> {
            read_network_inventory()
                .map_err(|error| io::Error::new(io::ErrorKind::WouldBlock, error))
        }

        fn publish_interfaces(
            &self,
            links: Option<Vec<miocube_native::native_client::AndroidLinkSnapshot>>,
        ) {
            NativeClient::publish_android_interfaces(links);
        }

        fn schedule_refresh(&self) {
            if let Some(client) = running_client() {
                runtime().spawn(async move {
                    if with_running_client(&client, || Ok(())).is_ok() {
                        client.android_network_changed().await;
                    }
                });
            }
        }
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

    struct AndroidDownloads;

    fn prepare_call(operation: &str, request: Value) -> Result<Value, PreparationError> {
        let reply = downloads_call(operation, request).map_err(PreparationError::Transient)?;
        if reply["ok"].as_bool() == Some(true) {
            return Ok(reply);
        }
        let reason = reply["error"]
            .as_str()
            .unwrap_or("Downloads 操作失败")
            .to_owned();
        if reply["outcome"].as_str() == Some("permanent_error") {
            Err(PreparationError::PermanentError(reason))
        } else {
            Err(PreparationError::Transient(reason))
        }
    }

    impl MediaStore for AndroidDownloads {
        fn reconcile(&mut self, keep: &[&str]) -> Result<(), String> {
            let reply = downloads_call("reconcile", json!({"kept_pending_uris": keep}))?;
            if reply["ok"].as_bool() == Some(true) {
                Ok(())
            } else {
                Err(reply["error"]
                    .as_str()
                    .unwrap_or("Downloads 对账失败")
                    .to_owned())
            }
        }

        fn reserve(&mut self, id: &str, name: &str) -> Result<(String, String), PreparationError> {
            let reply = prepare_call(
                "reserve",
                json!({"transfer_id": id, "display_name": name, "mime_type": export_mime(name)}),
            )?;
            Ok((
                media_uri(&reply["pending_uri"]).map_err(PreparationError::Transient)?,
                media_text(&reply["candidate_name"]).map_err(PreparationError::Transient)?,
            ))
        }

        fn copy(&mut self, uri: &str, path: &Path, bytes: u64) -> Result<u64, PreparationError> {
            let path = path.to_str().ok_or_else(|| {
                PreparationError::PermanentError("Private receipt path is not UTF-8".into())
            })?;
            let reply = prepare_call(
                "copy",
                json!({"pending_uri": uri, "staging_path": path, "expected_bytes": bytes}),
            )?;
            reply["bytes"]
                .as_u64()
                .ok_or_else(|| PreparationError::Transient("Missing Downloads byte count".into()))
        }

        fn publish(&mut self, uri: &str) -> Publication {
            Publication::from_reply(uri, downloads_call("publish", json!({"pending_uri": uri})))
        }

        fn notify_published(&mut self, uri: &str, display_name: &str, mime_type: Option<&str>) {
            let _ = downloads_call(
                "notify_published",
                json!({"uri": uri, "display_name": display_name, "mime_type": mime_type}),
            );
        }

        fn cleanup_pending(&mut self, uri: &str) {
            let _ = downloads_call("cleanup", json!({"pending_uri": uri}));
        }
    }

    fn export_time() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    // One owner serializes checkpoints, reservation and publication. Copies
    // alone run concurrently; retirement joins both before releasing the lease.
    async fn export_downloads(
        client: Arc<NativeClient>,
        profile: PathBuf,
        views: ExportViews,
        start: Arc<tokio::sync::Notify>,
        mut stop: oneshot::Receiver<()>,
    ) {
        tokio::select! {
            biased;
            _ = &mut stop => return,
            _ = start.notified() => {}
        }
        let Ok(mut worker) = tokio::task::spawn_blocking(move || {
            ExportWorker::new(
                &profile,
                app_data_dir(),
                views,
                &EXPORT_SHUTDOWN,
                &export_time,
            )
        })
        .await
        else {
            return;
        };
        let mut copies = tokio::task::JoinSet::new();
        let mut queued: Vec<downloads::CopyJob> = Vec::new();
        let mut completion = None;
        let mut oldest = true;
        while !EXPORT_SHUTDOWN.load(Ordering::Acquire) {
            let owner = client.clone();
            let result = tokio::task::spawn_blocking(move || {
                let mut store = AndroidDownloads;
                if let Some((job, result)) = completion {
                    worker.complete(&mut store, job, result);
                }
                let revision = worker.schedule_exports(&mut store, &owner, &mut queued);
                let retry = worker.retry_delay();
                (worker, queued, retry, revision)
            })
            .await;
            let Ok((owner, pending, retry, revision)) = result else {
                break;
            };
            worker = owner;
            queued = pending;
            completion = None;
            while copies.len() < 2 && !queued.is_empty() && !EXPORT_SHUTDOWN.load(Ordering::Acquire)
            {
                let index = if oldest {
                    0
                } else {
                    queued
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, job)| job.bytes)
                        .unwrap()
                        .0
                };
                oldest = !oldest;
                let job = queued.remove(index);
                copies.spawn_blocking(move || {
                    let result = AndroidDownloads.copy(&job.uri, &job.path, job.bytes);
                    (job, result)
                });
            }
            tokio::select! {
                biased;
                _ = &mut stop => break,
                done = copies.join_next(), if !copies.is_empty() => {
                    let Some(Ok(done)) = done else { break };
                    completion = Some(done);
                }
                next = client.file_receipts_changed_since(revision) => {
                    if next.is_none() { break; }
                }
                _ = tokio::time::sleep(Duration::from_secs(retry.unwrap_or_default())), if retry.is_some() => {}
            }
        }
        while copies.join_next().await.is_some() {}
    }

    pub(crate) fn downloads_export_snapshot_for(
        tasks: &[miocube_native::file_transfer::FileTaskStatus],
    ) -> ExportRecords {
        let views = HOST
            .lock()
            .unwrap()
            .running()
            .map(|host| host.export_views.clone());
        views.map_or_else(ExportRecords::new, |views| {
            downloads::snapshot(&views, tasks)
        })
    }

    pub(crate) fn downloads_export_snapshot() -> ExportRecords {
        let Some((client, views)) = HOST
            .lock()
            .unwrap()
            .running()
            .map(|host| (host.client.clone(), host.export_views.clone()))
        else {
            return ExportRecords::new();
        };
        downloads::snapshot(&views, &client.received_files().1)
    }

    struct Host {
        client: Arc<NativeClient>,
        lease: HostLease,
        start_exports: Arc<tokio::sync::Notify>,
        stop_exports: oneshot::Sender<()>,
        export_views: ExportViews,
        exports: tokio::task::JoinHandle<()>,
    }

    impl lease::Host for Host {
        type Client = Arc<NativeClient>;

        fn client(&self) -> Self::Client {
            self.client.clone()
        }

        fn directory(&self) -> &Path {
            self.lease.directory()
        }
    }

    static HOST: Mutex<lease::Lease<Host>> = Mutex::new(lease::Lease::new());

    pub(crate) fn android_host_snapshot() -> AndroidHostSnapshot<Arc<NativeClient>> {
        HOST.lock().unwrap().snapshot()
    }

    pub(crate) fn android_host_state() -> AndroidHostState {
        android_host_snapshot().phase
    }

    pub(super) fn is_host_stop_requested() -> bool {
        HOST.lock().unwrap().blocks_auto_start()
    }

    pub(super) fn observer(generation: i64) -> Option<String> {
        HOST.lock().unwrap().observer(generation)
    }

    pub(super) fn complete_stop(generation: i64) {
        HOST.lock().unwrap().complete_stop(generation, true);
    }

    pub(super) fn command(expected: i64, stop: bool) -> i64 {
        let mut lease = HOST.lock().unwrap();
        let generation = lease.service_command(expected, stop);
        if stop && lease.snapshot().phase == AndroidHostState::Stopping {
            EXPORT_SHUTDOWN.store(true, Ordering::Release);
        }
        generation
    }

    fn submit(method: &str, generation: i64) -> Result<bool, String> {
        with_bridge(|env, class| {
            env.call_static_method(class, method, "(J)Z", &[JValue::Long(generation)])?
                .z()
        })
    }

    pub(crate) fn request_host_start() -> AndroidHostState {
        let generation = HOST.lock().unwrap().start(true);
        if let Some(generation) = generation {
            let failure = match submit("ensureHostStarted", generation) {
                Ok(true) => None,
                Ok(false) => Some("Android 未能启动后台节点服务。".into()),
                Err(error) => Some(crate::sanitize_diagnostic_text(&error)),
            };
            if let Some(detail) = failure {
                HOST.lock().unwrap().dispatch_failed(generation, detail);
            }
        }
        android_host_state()
    }

    pub(crate) fn request_host_stop() -> AndroidHostState {
        let current = android_host_snapshot();
        if !matches!(
            current.phase,
            AndroidHostState::Running | AndroidHostState::Starting
        ) {
            return current.phase;
        }
        // Do not unpublish a live host if Android refuses the service intent.
        match submit("requestHostStop", current.generation) {
            Ok(true) => {
                command(current.generation, true);
                android_host_state()
            }
            Ok(false) => AndroidHostState::Failed("Android 未能提交停止节点请求。".into()),
            Err(error) => AndroidHostState::Failed(crate::sanitize_diagnostic_text(&error)),
        }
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

    pub(super) fn prepare(generation: i64, profile: Option<&Path>) {
        let plan = HOST.lock().unwrap().begin_open(generation);
        if plan == lease::Open::Stale {
            return;
        }
        let Some(profile) = profile.filter(|path| path.is_absolute()) else {
            HOST.lock()
                .unwrap()
                .opened(generation, Err("节点目录无效。".into()));
            return;
        };
        let directory = profile.join("node");
        let identity = plan.check_directory(&directory);
        if let lease::Open::Reuse(_) = plan {
            if let Err(detail) = identity {
                eprintln!("无法复用 Android 节点：{detail}");
            }
            return;
        }
        // Even a panicking open must hand control back to a racing stop before
        // its executor task runs; the looper may already discard this reply.
        let result = identity.and_then(|present| {
            if !present {
                return Ok(None);
            }
            catch_unwind(|| open(generation, profile, &directory))
                .unwrap_or_else(|_| Err("节点服务启动失败。".into()))
                .map(Some)
        });
        HOST.lock().unwrap().opened(generation, result);
    }

    pub(super) fn commit(generation: i64) -> bool {
        let client = {
            let mut lease = HOST.lock().unwrap();
            let Some(client) = lease.commit(generation) else {
                return false;
            };
            EXPORT_SHUTDOWN.store(false, Ordering::Release);
            lease.running().unwrap().start_exports.notify_one();
            client
        };
        client.android_vpn_host_ready();
        true
    }

    fn open(generation: i64, profile_dir: &Path, directory: &Path) -> Result<Host, String> {
        let profile = profile_dir.to_owned();
        // HostLifecycle serializes prepare on its lease executor. Do the
        // filesystem and synchronous platform calls here, before discovery.
        let lease = HostLease::acquire(directory.to_owned())
            .map_err(|error| crate::sanitize_diagnostic_text(&error.to_string()))?;
        register_android_vpn_host(Arc::new(VpnHost(generation)));
        if let Ok(observation) = read_network_inventory() {
            publish_android_observation(observation);
        }
        let result = runtime().block_on(async move {
            runtime()
                .spawn(async move {
                    clipboard::register_bridge(clipboard::ClipboardBridge {
                        session: clipboard_session,
                        read: read_clipboard_snapshot,
                        write: write_remote_clipboard,
                    });
                    let client =
                        Box::pin(NativeClient::open(lease.directory(), Ipv4Addr::UNSPECIFIED))
                            .await?;
                    if matches!(
                        tokio::task::spawn_blocking(is_vpn_prepared).await?,
                        Ok(false)
                    ) {
                        client.android_restore_vpn_authorization_required();
                    }
                    client.set_virtual_network_service_mode(false);
                    crate::node::backend::restore_android_stream(&client).await;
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
                    let export_views = ExportViews::default();
                    let start_exports = Arc::new(tokio::sync::Notify::new());
                    let exports = tokio::spawn(export_downloads(
                        client.clone(),
                        profile,
                        export_views.clone(),
                        start_exports.clone(),
                        stopped,
                    ));
                    Ok::<_, miocube_native::native_client::ClientError>(Host {
                        client,
                        start_exports,
                        stop_exports,
                        exports,
                        export_views,
                        lease,
                    })
                })
                .await?
        });
        result.map_err(|error| crate::sanitize_diagnostic_text(&error.to_string()))
    }

    pub(super) fn stop(generation: i64, by_user: bool) {
        let generation = if by_user {
            generation
        } else {
            // Destruction belongs to the service instance that opened this lease.
            let mut lease = HOST.lock().unwrap();
            let Some(stop) = lease.stop(generation) else {
                return;
            };
            EXPORT_SHUTDOWN.store(true, Ordering::Release);
            stop
        };
        let host = HOST.lock().unwrap().begin_retirement(generation);
        if let Some(host) = host {
            finish_retirement(generation, host);
        }
        if !by_user {
            HOST.lock().unwrap().complete_stop(generation, false);
        }
    }

    pub(super) fn abort(generation: i64, message: &str) {
        let detail = crate::sanitize_diagnostic_text(message);
        let host = HOST.lock().unwrap().begin_abort(generation, detail);
        if let Some(host) = host {
            EXPORT_SHUTDOWN.store(true, Ordering::Release);
            finish_retirement(generation, host);
        }
    }

    fn finish_retirement(generation: i64, host: Host) {
        // VPN teardown can wait for the main looper. Never hold HOST while retiring.
        let result = catch_unwind(AssertUnwindSafe(|| retire(host)))
            .unwrap_or_else(|_| Err("节点服务停止失败。".into()));
        HOST.lock().unwrap().retired(generation, result);
    }

    fn retire(host: Host) -> Result<(), String> {
        crate::android_stream_host::stop_active();
        PICKS.lock().unwrap().clear();
        suspend_data_plane();
        host.client.android_stop_clipboard_session();
        unregister_android_vpn_host();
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
    }

    pub(crate) fn running_client() -> Option<Arc<NativeClient>> {
        android_host_snapshot().client
    }

    pub(crate) fn with_running_client<T>(
        client: &Arc<NativeClient>,
        f: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let host = HOST.lock().unwrap();
        if !host
            .running()
            .is_some_and(|host| Arc::ptr_eq(&host.client, client))
        {
            return Err("MioCube 节点已停止。".into());
        }
        f()
    }

    pub(crate) async fn send_picked_file(intent: FilePick) -> Result<(), String> {
        let snapshot = android_host_snapshot();
        let client = snapshot.client.ok_or("MioCube 节点未运行。")?;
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
        let source = StagedSource {
            file,
            picked,
            cursor: Some(0),
            generation: snapshot.generation,
            renewed: None,
            size,
        };
        match intent {
            FilePick::Send(peer) => {
                let name = source.picked.display_name.clone();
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
        cursor: Option<u64>,
        generation: i64,
        renewed: Option<std::time::Instant>,
        size: u64,
    }

    fn send_work(generation: i64, request: i64, active: bool) {
        let _ = with_bridge(|env, class| {
            env.call_static_method(
                class,
                "hostWork",
                "(JJZ)V",
                &[
                    JValue::Long(generation),
                    JValue::Long(request),
                    JValue::Bool(java_bool(active)),
                ],
            )?
            .v()
        });
    }

    impl Drop for StagedSource {
        fn drop(&mut self) {
            if self.renewed.is_some() {
                let (generation, request) = (self.generation, self.picked.request);
                runtime().spawn_blocking(move || send_work(generation, request, false));
            }
        }
    }

    impl FileSource for StagedSource {
        fn read_at(&mut self, offset: u64, length: usize) -> FileFuture<'_, Vec<u8>> {
            Box::pin(async move {
                // An interrupted or failed read leaves the real cursor unknown.
                if self.cursor.take() != Some(offset) {
                    self.file
                        .seek(SeekFrom::Start(offset))
                        .await
                        .map_err(|_| FileError::SourceFailed)?;
                }
                let mut bytes = vec![0; length];
                self.file
                    .read_exact(&mut bytes)
                    .await
                    .map_err(|_| FileError::SourceFailed)?;
                self.cursor = offset.checked_add(length as u64);
                let active = self.cursor.is_some_and(|end| end < self.size);
                if (active
                    && self
                        .renewed
                        .is_none_or(|at| at.elapsed() >= Duration::from_secs(6)))
                    || (!active && self.renewed.is_some())
                {
                    let (generation, request) = (self.generation, self.picked.request);
                    self.renewed = active.then(std::time::Instant::now);
                    let _ =
                        tokio::task::spawn_blocking(move || send_work(generation, request, active))
                            .await;
                }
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
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeHostCommand(
    mut env: JNIEnv,
    _: JClass,
    expected: jlong,
    stop: jboolean,
) -> jlong {
    jni_boundary(&mut env, 0, |_| {
        #[cfg(feature = "host-runtime")]
        return Ok(host::command(expected, stop == JNI_TRUE));
        #[cfg(not(feature = "host-runtime"))]
        {
            let _ = (expected, stop);
            Ok(0)
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeHostState(
    mut env: JNIEnv,
    _: JClass,
    generation: jlong,
) -> jstring {
    jni_boundary(&mut env, ptr::null_mut(), |env| {
        #[cfg(feature = "host-runtime")]
        match host::observer(generation) {
            Some(reply) => jni_string(env, reply),
            None => Ok(ptr::null_mut()),
        }
        #[cfg(not(feature = "host-runtime"))]
        {
            let _ = generation;
            jni_string(env, "failed:此版本不支持后台节点。")
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativePrepareHost(
    mut env: JNIEnv,
    _: JClass,
    generation: jlong,
    data_dir: JString,
) -> jboolean {
    jni_boundary(&mut env, JNI_FALSE, |env| {
        let profile = nullable_string(env, &data_dir)?;
        #[cfg(feature = "host-runtime")]
        host::prepare(generation, profile.as_deref().map(Path::new));
        #[cfg(not(feature = "host-runtime"))]
        let _ = (generation, profile);
        Ok(JNI_TRUE)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeCommitHost(
    mut env: JNIEnv,
    _: JClass,
    generation: jlong,
) -> jboolean {
    jni_boundary(&mut env, JNI_FALSE, |_| {
        #[cfg(feature = "host-runtime")]
        return Ok(java_bool(host::commit(generation)));
        #[cfg(not(feature = "host-runtime"))]
        {
            let _ = generation;
            Ok(JNI_FALSE)
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeStopHost(
    mut env: JNIEnv,
    _: JClass,
    generation: jlong,
    by_user: jboolean,
) -> jboolean {
    jni_boundary(&mut env, JNI_FALSE, |_| {
        #[cfg(feature = "host-runtime")]
        host::stop(generation, by_user == JNI_TRUE);
        #[cfg(not(feature = "host-runtime"))]
        let _ = (generation, by_user);
        Ok(JNI_TRUE)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeHostStoppedByUser(
    mut env: JNIEnv,
    _: JClass,
    generation: jlong,
) {
    jni_boundary(&mut env, (), |_| {
        #[cfg(feature = "host-runtime")]
        host::complete_stop(generation);
        #[cfg(not(feature = "host-runtime"))]
        let _ = generation;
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
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeAbortHost(
    mut env: JNIEnv,
    _: JClass,
    generation: jlong,
    detail: JString,
) {
    jni_boundary(&mut env, (), |env| {
        #[cfg(not(feature = "host-runtime"))]
        let _ = (env, generation, detail);
        #[cfg(feature = "host-runtime")]
        if let Some(detail) = nullable_string(env, &detail)? {
            host::abort(generation, &detail);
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
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeOnWifiChanged(
    mut env: JNIEnv,
    _: JClass,
    handle: jlong,
    epoch: jlong,
) {
    jni_boundary(&mut env, (), |_| {
        #[cfg(not(feature = "host-runtime"))]
        let _ = (handle, epoch);
        #[cfg(feature = "host-runtime")]
        if epoch > 0 {
            use miocube_native::virtual_network::tun;
            tun::android::on_wifi_changed(handle as u64, epoch as u64);
            // HostService callbacks can finish before the process Wi-Fi callback.
            // Refill a still-stale inventory even without a VPN or viewer.
            if let Some(client) = running_client() {
                runtime().spawn_blocking(move || {
                    if with_running_client(&client, || Ok(())).is_ok() {
                        let _ = tun::probe_host_network_inventory();
                    }
                });
            }
        }
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeOnNetworkChanged(
    mut env: JNIEnv,
    _: JClass,
    epoch: jlong,
    sequence: jlong,
    json: JString,
) {
    jni_boundary(&mut env, (), |env| {
        #[cfg(not(feature = "host-runtime"))]
        let _ = (env, epoch, sequence, json);
        #[cfg(feature = "host-runtime")]
        {
            let body = nullable_string(env, &json)?;
            if let Ok(observation) = parse_inventory(epoch, sequence, body.as_deref()) {
                miocube_native::virtual_network::tun::android::publish_android_observation(
                    observation,
                );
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
                request: request_id,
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

#[cfg(feature = "host-runtime")]
pub(crate) use projection::*;

#[cfg(feature = "host-runtime")]
mod projection {
    use super::*;
    use crate::android_stream_host as host;

    pub(crate) fn projection_codecs() -> Result<i32, String> {
        with_bridge(|env, class| env.call_static_method(class, "hostCodecs", "()I", &[])?.i())
    }

    pub(crate) fn projection_profile(
        codec: i32,
        width: i32,
        height: i32,
        fps: i32,
        bitrate: i32,
    ) -> bool {
        with_bridge(|env, class| {
            env.call_static_method(
                class,
                "hostProfile",
                "(IIIII)Z",
                &[
                    JValue::Int(codec),
                    JValue::Int(width),
                    JValue::Int(height),
                    JValue::Int(fps),
                    JValue::Int(bitrate),
                ],
            )?
            .z()
        })
        .unwrap_or(false)
    }

    pub(crate) fn projection_options() -> Result<(), String> {
        with_bridge(|env, class| {
            env.call_static_method(class, "hostOptions", "()V", &[])?
                .v()
        })
    }

    pub(crate) fn start_projection(id: i64, plan: [i32; 5], audio: bool) -> Result<(), String> {
        start_projection_plan(id, plan, audio, audio, true)
    }

    pub(crate) fn start_projection_plan(
        id: i64,
        plan: [i32; 5],
        opus: bool,
        audio: bool,
        constant: bool,
    ) -> Result<(), String> {
        if SESSIONS
            .get(VIEWER_HANDLE.load(Ordering::Acquire))
            .is_some()
        {
            return Err("请先结束本机的远程观看。".into());
        }
        let peer = running_client()
            .and_then(|client| client.desktop_stream_status().viewer)
            .ok_or("当前没有已授权的观看设备。")?;
        with_bridge(|env, class| {
            let label = env.new_string(peer.to_string())?;
            env.call_static_method(
                class,
                "startProjection",
                "(JIIIIIZZZLjava/lang/String;)V",
                &[
                    JValue::Long(id),
                    JValue::Int(plan[0]),
                    JValue::Int(plan[1]),
                    JValue::Int(plan[2]),
                    JValue::Int(plan[3]),
                    JValue::Int(plan[4]),
                    JValue::Bool(java_bool(opus)),
                    JValue::Bool(java_bool(audio)),
                    JValue::Bool(java_bool(constant)),
                    JValue::Object(label.as_ref()),
                ],
            )?
            .v()
        })
    }

    pub(crate) fn update_projection(
        id: i64,
        revision: i64,
        plan: [i32; 5],
        audio: bool,
    ) -> Result<(), String> {
        update_projection_plan(id, revision, plan, audio, true)
    }

    pub(crate) fn update_projection_plan(
        id: i64,
        revision: i64,
        plan: [i32; 5],
        audio: bool,
        constant: bool,
    ) -> Result<(), String> {
        let queued = with_bridge(|env, class| {
            env.call_static_method(
                class,
                "updateProjection",
                "(JJIIIIIZZ)Z",
                &[
                    JValue::Long(id),
                    JValue::Long(revision),
                    JValue::Int(plan[0]),
                    JValue::Int(plan[1]),
                    JValue::Int(plan[2]),
                    JValue::Int(plan[3]),
                    JValue::Int(plan[4]),
                    JValue::Bool(java_bool(audio)),
                    JValue::Bool(java_bool(constant)),
                ],
            )?
            .z()
        })?;
        queued
            .then_some(())
            .ok_or_else(|| "屏幕采集已结束。".into())
    }

    pub(crate) fn projection_keyframe(id: i64) -> Result<(), String> {
        with_bridge(|env, class| {
            env.call_static_method(class, "hostKeyframe", "(J)V", &[JValue::Long(id)])?
                .v()
        })
    }

    pub(crate) fn stop_projection(id: i64) {
        if let Err(error) = with_bridge(|env, class| {
            env.call_static_method(class, "stopProjection", "(J)V", &[JValue::Long(id)])?
                .v()
        }) {
            eprintln!("停止屏幕共享失败：{error}");
        }
    }

    pub(crate) fn projection_control(id: i64) -> bool {
        with_bridge(|env, class| {
            env.call_static_method(class, "hostControl", "(J)Z", &[JValue::Long(id)])?
                .z()
        })
        .unwrap_or(false)
    }

    pub(crate) fn projection_input(id: i64, json: &str) -> bool {
        with_bridge(|env, class| {
            let event = env.new_string(json)?;
            env.call_static_method(
                class,
                "hostInput",
                "(JLjava/lang/String;)Z",
                &[JValue::Long(id), JValue::Object(event.as_ref())],
            )?
            .z()
        })
        .unwrap_or(false)
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeProjectionCurrent(
        mut env: JNIEnv,
        _: JClass,
        id: jlong,
    ) -> jboolean {
        jni_boundary(&mut env, JNI_FALSE, |_| Ok(java_bool(host::is_current(id))))
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeProjectionConsent(
        mut env: JNIEnv,
        _: JClass,
        id: jlong,
        granted: jboolean,
    ) -> jboolean {
        jni_boundary(&mut env, JNI_FALSE, |_| {
            Ok(java_bool(host::consent(id, granted == JNI_TRUE)))
        })
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeProjectionBudget(
        mut env: JNIEnv,
        _: JClass,
        id: jlong,
        revision: jlong,
        width: jint,
        height: jint,
        max_fps: jint,
        min_kbps: jint,
        max_kbps: jint,
    ) -> jlong {
        jni_boundary(&mut env, 0, |_| {
            let limits = [width, height, max_fps, min_kbps, max_kbps];
            Ok(host::budget(id, revision, limits).map_or(0, |(kbps, fps)| {
                (i64::from(fps.as_u32()) << 32) | i64::from(kbps)
            }))
        })
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeProjectionApplied(
        mut env: JNIEnv,
        _: JClass,
        id: jlong,
        revision: jlong,
        codec: jint,
        width: jint,
        height: jint,
        fps: jint,
        rotation: jint,
        kbps: jint,
        encoder: JString,
    ) -> jboolean {
        jni_boundary(&mut env, JNI_FALSE, |env| {
            Ok(java_bool(host::applied(
                id,
                revision,
                [codec, width, height, fps, rotation, kbps],
                nullable_string(env, &encoder)?,
            )))
        })
    }

    // Kotlin lends a direct buffer starting at offset zero until this call returns.
    fn payload(
        env: &JNIEnv,
        buffer: &JByteBuffer,
        len: jint,
        limit: usize,
    ) -> JniResult<Option<Vec<u8>>> {
        if buffer.is_null() || len <= 0 || len as usize > limit {
            return Ok(None);
        }
        let size = len as usize;
        if size > env.get_direct_buffer_capacity(buffer)? {
            return Ok(None);
        }
        let ptr = env.get_direct_buffer_address(buffer)?;
        // SAFETY: size is bounded by the direct allocation; no address escapes JNI.
        Ok(Some(
            unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec(),
        ))
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeProjectionVideo(
        mut env: JNIEnv,
        _: JClass,
        id: jlong,
        pts: jlong,
        flags: jint,
        buffer: JByteBuffer,
        len: jint,
    ) -> jint {
        jni_boundary(&mut env, -1, |env| {
            if buffer.is_null()
                || !(1..=4 * 1024 * 1024).contains(&len)
                || len as usize > env.get_direct_buffer_capacity(&buffer)?
            {
                return Ok(-1);
            }
            let ptr = env.get_direct_buffer_address(&buffer)?;
            // SAFETY: codec output remains leased until this synchronous call returns.
            let data = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
            Ok(host::codec_video(id, pts as u64, flags, data))
        })
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeProjectionAudio(
        mut env: JNIEnv,
        _: JClass,
        id: jlong,
        generation: jlong,
        pts: jlong,
        buffer: JByteBuffer,
        len: jint,
    ) -> jboolean {
        jni_boundary(&mut env, JNI_FALSE, |env| {
            if generation <= 0 || pts < 0 {
                return Ok(JNI_FALSE);
            }
            if len == 0 && buffer.is_null() {
                return Ok(java_bool(host::audio(
                    id,
                    generation as u64,
                    pts as u64,
                    Vec::new(),
                )));
            }
            let limit = miocube_native::desktop_stream::MAX_AUDIO_FRAME_BYTES;
            let Some(data) = payload(env, &buffer, len, limit)? else {
                return Ok(JNI_FALSE);
            };
            Ok(java_bool(host::audio(
                id,
                generation as u64,
                pts as u64,
                data,
            )))
        })
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeProjectionSound(
        mut env: JNIEnv,
        _: JClass,
        id: jlong,
        generation: jlong,
        active: jboolean,
    ) {
        jni_boundary(&mut env, (), |_| {
            if generation > 0 {
                host::audio_state(id, generation as u64, active == JNI_TRUE);
            }
            Ok(())
        });
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeProjectionInputLost(
        mut env: JNIEnv,
        _: JClass,
        id: jlong,
    ) {
        jni_boundary(&mut env, (), |_| {
            host::input_lost(id);
            Ok(())
        });
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn Java_org_miocube_onboarding_NativeAndroidBridge_nativeProjectionStopped(
        mut env: JNIEnv,
        _: JClass,
        id: jlong,
        reason: JString,
    ) {
        jni_boundary(&mut env, (), |env| {
            let reason = nullable_string(env, &reason)?.unwrap_or_default();
            host::stopped(id, reason);
            Ok(())
        });
    }
}
