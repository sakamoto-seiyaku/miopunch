//! Runtime orchestration, SQLite encrypted persistence, hot-reload projection,
//! and bounded control-plane synchronization for [`NetworkAccessPolicy`],
//! [`LocalNetworkPrefs`], and [`DailyServiceSubprefsDto`].

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{Ipv4Addr, SocketAddr},
    num::NonZeroU16,
    path::Path,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures_util::StreamExt as _;
use iroh::{EndpointAddr, EndpointId, RelayUrl, TransportAddr};
use n0_watcher::Watcher as _;
use miocube_core::{
    admission_proof::{AdmissionScope, AdmissionSecret},
    client_invitation::BootstrapSignaling,
    control_protocol::AuthenticatedControl,
    mqtt_datagram::SideChannelKey,
    network_policy::{NetworkPolicyRegister, SignedNetworkPolicy},
    path_selection::{RelayPriorityEntry, RelayPriorityPolicy},
};
use miocube_types::{
    NetworkId, NodeId, VerifyingKeyId,
    network_policy::{
        CustomNodeSpec, DailyServiceSubprefsDto, DataRelayRule, LocalNetworkPrefs,
        NetworkAccessPolicy, NetworkPolicySnapshotDto, OFFICIAL_CLOUDFLARE_STUN_URL,
        OFFICIAL_HTTPS_OBSERVER_URL, OFFICIAL_IROH_RELAY_URL, ObservationRule,
        ObservationTransportKind, SignalingRule, SignalingTransportKind,
    },
};
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use crate::{
    contact_listener::{
        ContactListenerConfig, ContactListenerControl, ContactListenerPhase,
        OrderedContactListener, SideChannelCircuitBreaker, SideChannelDialConfig,
        dial_ordered_side_channel_reply, resolve_side_channel_rules,
    },
    https_observation::{
        ObservedExternalAddr, OrderedObservationConfig, RecordedObservationSample,
        run_ordered_observation,
    },
    mqtt_discovery::{ContactMessageKind, ContactPayload},
    native_client::ClientError,
    native_files::write_private_atomic,
    native_network::NativeNetwork,
    policy_rescue::{
        POLICY_RESCUE_ALPN, POLICY_SYNC_ALPN, PolicyRescueError, exchange_policy_rescue,
        exchange_policy_sync, serve_policy_rescue_with_ingest, serve_policy_sync_with_ingest,
    },
    resources::{
        ContactClass, Resource, ResourceConfig, ResourceEndpoint, ResourceUse, SideChannelDialer,
    },
};

const LOCAL_NETWORK_PREFS_FILE: &str = "local-network-prefs.json";
const DAILY_SUBPREFS_FILE: &str = "daily-subprefs.json";

/// `0` = auto-detect OS metered status, `1` = force unmetered, `2` = force metered.
static METERED_OVERRIDE: AtomicU8 = AtomicU8::new(0);
static SIDE_CHANNEL_QUERY_NONCE: AtomicU64 = AtomicU64::new(1);

#[allow(dead_code)]
pub(crate) fn set_network_metered_override(metered: Option<bool>) {
    let code = match metered {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    METERED_OVERRIDE.store(code, Ordering::Relaxed);
}

pub(crate) fn is_local_network_metered() -> bool {
    match METERED_OVERRIDE.load(Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    #[cfg(windows)]
    {
        detect_windows_metered_connection()
    }
    #[cfg(target_os = "linux")]
    {
        detect_linux_cellular_default_route()
    }
    #[cfg(target_os = "android")]
    {
        detect_linux_cellular_default_route()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
    {
        false
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn is_cellular_interface_name(iface: &str) -> bool {
    let lower = iface.to_ascii_lowercase();
    lower.starts_with("rmnet")
        || lower.starts_with("ccmni")
        || lower.starts_with("wwan")
        || lower.starts_with("pdp")
        || lower.starts_with("clat")
        || lower.starts_with("usb0")
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn detect_linux_cellular_default_route() -> bool {
    if let Ok(routes) = std::fs::read_to_string("/proc/net/route") {
        for line in routes.lines().skip(1) {
            let mut cols = line.split_whitespace();
            let Some(iface) = cols.next() else {
                continue;
            };
            let Some(dest) = cols.next() else {
                continue;
            };
            if dest == "00000000" && is_cellular_interface_name(iface) {
                return true;
            }
        }
    }
    // Also inspect IPv6 default routes (`::/0`) so IPv6-only cellular links
    // are recognized as metered.
    if let Ok(v6_routes) = std::fs::read_to_string("/proc/net/ipv6_route") {
        for line in v6_routes.lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 10
                && cols[0] == "00000000000000000000000000000000"
                && cols[1] == "00"
                && is_cellular_interface_name(cols[9])
            {
                return true;
            }
        }
    }
    false
}

#[cfg(windows)]
fn detect_windows_metered_connection() -> bool {
    use windows_sys::Win32::{
        NetworkManagement::IpHelper::{
            GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
            GAA_FLAG_SKIP_UNICAST, GetAdaptersAddresses, GetBestInterfaceEx,
            IP_ADAPTER_ADDRESSES_LH,
        },
        Networking::WinSock::{AF_INET, SOCKADDR, SOCKADDR_IN},
    };
    // Probe default IPv4 route interface index via GetBestInterfaceEx(8.8.8.8:53).
    let mut dst = SOCKADDR_IN {
        sin_family: AF_INET,
        sin_port: 53u16.to_be(),
        ..unsafe { std::mem::zeroed() }
    };
    dst.sin_addr.S_un.S_addr = u32::from_ne_bytes([8, 8, 8, 8]);
    let mut best_if_index: u32 = 0;
    let rc = unsafe {
        GetBestInterfaceEx(
            (&raw const dst).cast::<SOCKADDR>(),
            &raw mut best_if_index,
        )
    };
    if rc != 0 || best_if_index == 0 {
        return false;
    }
    let flags = GAA_FLAG_SKIP_UNICAST
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;
    let mut buf_len: u32 = 16 * 1024;
    let mut buf = vec![0u8; buf_len as usize];
    let err = unsafe {
        GetAdaptersAddresses(
            AF_INET as u32,
            flags,
            std::ptr::null(),
            buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
            &raw mut buf_len,
        )
    };
    let err = if err == 111 && buf_len > 0 {
        buf.resize(buf_len as usize, 0);
        unsafe {
            GetAdaptersAddresses(
                AF_INET as u32,
                flags,
                std::ptr::null(),
                buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                &raw mut buf_len,
            )
        }
    } else {
        err
    };
    if err != 0 {
        return false;
    }
    let mut cur = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while !cur.is_null() {
        let adapter = unsafe { &*cur };
        let if_index = unsafe { adapter.Anonymous1.Anonymous.IfIndex };
        if if_index == best_if_index {
            // IF_TYPE_WWANPP = 243, IF_TYPE_WWANPP2 = 244 (Cellular WWAN).
            if adapter.IfType == 243 || adapter.IfType == 244 {
                return true;
            }
            if !adapter.AdapterName.is_null()
                && let Ok(guid_cstr) =
                    unsafe { std::ffi::CStr::from_ptr(adapter.AdapterName.cast()) }.to_str()
            {
                return windows_dusm_adapter_is_metered(guid_cstr);
            }
            return false;
        }
        cur = adapter.Next;
    }
    false
}

#[cfg(windows)]
fn windows_dusm_adapter_is_metered(adapter_guid: &str) -> bool {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_DWORD, RegCloseKey, RegEnumKeyExW,
        RegGetValueW, RegOpenKeyExW,
    };
    use windows::core::PCWSTR;

    let base_path: Vec<u16> = format!(
        "SOFTWARE\\Microsoft\\DusmSvc\\Profiles\\{adapter_guid}\0"
    )
    .encode_utf16()
    .collect();
    let mut hkey = HKEY::default();
    if unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(base_path.as_ptr()),
            Some(0),
            KEY_READ,
            &raw mut hkey,
        )
    }
    .is_err()
    {
        return false;
    }
    let mut metered = false;
    let value_name: Vec<u16> = "UserCost\0".encode_utf16().collect();
    for idx in 0..16u32 {
        let mut sub_buf = [0u16; 128];
        let mut sub_len = (sub_buf.len() - 1) as u32;
        if unsafe {
            RegEnumKeyExW(
                hkey,
                idx,
                Some( windows::core::PWSTR(sub_buf.as_mut_ptr()) ),
                &raw mut sub_len,
                None,
                None,
                None,
                None,
            )
        }
        .is_err()
        {
            break;
        }
        sub_buf[sub_len as usize] = 0;
        let mut cost: u32 = 0;
        let mut cost_size = std::mem::size_of::<u32>() as u32;
        if unsafe {
            RegGetValueW(
                hkey,
                PCWSTR(sub_buf.as_ptr()),
                PCWSTR(value_name.as_ptr()),
                RRF_RT_REG_DWORD,
                None,
                Some((&raw mut cost).cast()),
                Some(&raw mut cost_size),
            )
        }
        .is_ok()
            && cost >= 2
        {
            metered = true;
            break;
        }
    }
    let _ = unsafe { RegCloseKey(hkey) };
    metered
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct PersistedDailySubprefs {
    #[serde(default = "default_true")]
    pub clipboard_allow_images: bool,
    #[serde(default = "default_true")]
    pub notification_sound_enabled: bool,
    #[serde(default)]
    pub desktop_input_sync_lock_screen: bool,
}

const fn default_true() -> bool {
    true
}

impl Default for PersistedDailySubprefs {
    fn default() -> Self {
        Self {
            clipboard_allow_images: true,
            notification_sound_enabled: true,
            desktop_input_sync_lock_screen: false,
        }
    }
}

/// Projected runtime configuration produced from `(base_config, policy, local_prefs)`.
pub(crate) struct ProjectedNetworkConfig {
    pub resource_config: ResourceConfig,
    pub preferred_peers: Vec<EndpointId>,
    pub https_observers: Vec<String>,
    /// Whether this local device should act as a member data-relay provider
    /// (paused when `pause_member_relay_on_metered` is enabled on a metered link).
    pub member_relay_forwarding_enabled: bool,
}

type ResealedBroadcastHook = Arc<dyn Fn(SignedNetworkPolicy) + Send + Sync>;

/// Grace window before promoting a lower-ranked external signaling transport
/// (`Mqtt`/`Irc` or fallback `IrohRelay`) when all higher-ranked external
/// entries remain disconnected/unreachable.
const SIGNALING_FAILOVER_GRACE: Duration = Duration::from_secs(12);

/// Highest-ranked enabled external signaling transport in `policy.signaling`
/// (`MemberRelay` is peer-assisted over existing fused member sessions and is
/// excluded from external server residency).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TopExternalSignaling {
    IrohRelay,
    SideChannel,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExternalSignalingTopology {
    top: TopExternalSignaling,
    /// Normalized origins of enabled `IrohRelay` entries ranked ahead of the
    /// first enabled `Mqtt`/`Irc` entry.
    higher_iroh_origins: BTreeSet<String>,
    has_any_iroh: bool,
    has_any_side_channel: bool,
}

impl ExternalSignalingTopology {
    fn from_policy(policy: &NetworkAccessPolicy) -> Self {
        let custom_by_id: BTreeMap<&str, &CustomNodeSpec> = policy
            .custom_nodes
            .iter()
            .map(|n| (n.id.as_str(), n))
            .collect();
        let resolve_custom = |target: &str| -> Option<&CustomNodeSpec> {
            let trimmed = target.trim();
            custom_by_id.get(trimmed).copied().or_else(|| {
                let norm = normalize_relay_url_string(trimmed);
                policy.custom_nodes.iter().find(|n| {
                    n.url.trim().eq_ignore_ascii_case(trimmed)
                        || (norm.is_some() && normalize_relay_url_string(&n.url) == norm)
                })
            })
        };

        let mut top = TopExternalSignaling::None;
        let mut higher_iroh_origins = BTreeSet::new();
        let mut has_any_iroh = false;
        let mut has_any_side_channel = false;

        for rule in &policy.signaling {
            if !rule.enabled {
                continue;
            }
            match rule.kind {
                SignalingTransportKind::MemberRelay => {}
                SignalingTransportKind::IrohRelay => {
                    let raw = rule
                        .url
                        .as_deref()
                        .filter(|u| !u.trim().is_empty())
                        .unwrap_or(OFFICIAL_IROH_RELAY_URL);
                    let target = resolve_custom(raw).map_or(raw, |n| n.url.as_str());
                    let mut added_any = false;
                    for expanded in expand_policy_relay_targets(target) {
                        if let Some(canonical) = normalize_relay_url_string(&expanded)
                            && let Some(origin) = crate::resources::resource_origin(&canonical)
                        {
                            if !has_any_side_channel {
                                higher_iroh_origins.insert(origin);
                            }
                            added_any = true;
                        }
                    }
                    if added_any {
                        has_any_iroh = true;
                        if top == TopExternalSignaling::None {
                            top = TopExternalSignaling::IrohRelay;
                        }
                    }
                }
                SignalingTransportKind::Mqtt | SignalingTransportKind::Irc => {
                    let url_opt = rule
                        .url
                        .as_deref()
                        .and_then(resolve_custom)
                        .map(|n| n.url.as_str())
                        .or(rule.url.as_deref())
                        .map(str::trim)
                        .filter(|u| !u.is_empty());
                    if url_opt.is_some() {
                        has_any_side_channel = true;
                        if top == TopExternalSignaling::None {
                            top = TopExternalSignaling::SideChannel;
                        }
                    }
                }
            }
        }

        Self {
            top,
            higher_iroh_origins,
            has_any_iroh,
            has_any_side_channel,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExternalSignalingResidencyDecision {
    home_relay_signaling_enabled: bool,
    side_channel_residency_enabled: bool,
}

/// Pure protocol-neutral single-active external signaling residency state machine
/// (ADR-0039 / ADR-0040): keeps at most ONE external responder transport active
/// at steady state, holding lower-ranked transports at 0 TCP connections unless
/// all higher-ranked entries fail beyond `failover_grace`.
fn evaluate_external_signaling_residency(
    topology: &ExternalSignalingTopology,
    higher_iroh_connected: bool,
    side_channel_phase: Option<ContactListenerPhase>,
    unhealthy_since: &mut Option<Instant>,
    now: Instant,
    failover_grace: Duration,
) -> ExternalSignalingResidencyDecision {
    match topology.top {
        TopExternalSignaling::IrohRelay => {
            if !topology.has_any_side_channel {
                *unhealthy_since = None;
                return ExternalSignalingResidencyDecision {
                    home_relay_signaling_enabled: true,
                    side_channel_residency_enabled: false,
                };
            }
            if higher_iroh_connected {
                *unhealthy_since = None;
                ExternalSignalingResidencyDecision {
                    home_relay_signaling_enabled: true,
                    side_channel_residency_enabled: false,
                }
            } else {
                let since = *unhealthy_since.get_or_insert(now);
                let promote_side_channel = now.saturating_duration_since(since) >= failover_grace;
                ExternalSignalingResidencyDecision {
                    // Keep Home Relay enabled so iroh continues reconnecting and
                    // immediately demotes MQTT/IRC back to Idle on recovery.
                    home_relay_signaling_enabled: true,
                    side_channel_residency_enabled: promote_side_channel,
                }
            }
        }
        TopExternalSignaling::SideChannel => {
            if !topology.has_any_iroh {
                *unhealthy_since = None;
                return ExternalSignalingResidencyDecision {
                    home_relay_signaling_enabled: false,
                    side_channel_residency_enabled: true,
                };
            }
            if matches!(side_channel_phase, Some(ContactListenerPhase::Resident)) {
                *unhealthy_since = None;
                ExternalSignalingResidencyDecision {
                    home_relay_signaling_enabled: false,
                    side_channel_residency_enabled: true,
                }
            } else {
                let since = *unhealthy_since.get_or_insert(now);
                let promote_iroh = now.saturating_duration_since(since) >= failover_grace;
                ExternalSignalingResidencyDecision {
                    home_relay_signaling_enabled: promote_iroh,
                    side_channel_residency_enabled: true,
                }
            }
        }
        TopExternalSignaling::None => {
            *unhealthy_since = None;
            ExternalSignalingResidencyDecision {
                home_relay_signaling_enabled: false,
                side_channel_residency_enabled: false,
            }
        }
    }
}

fn any_higher_iroh_connected(
    endpoint: &iroh::endpoint::RestrictedEndpoint,
    higher_iroh_origins: &BTreeSet<String>,
) -> bool {
    if higher_iroh_origins.is_empty() {
        return false;
    }
    let home = endpoint.home_relay_status().get();
    if home.iter().any(|status| {
        status.is_connected()
            && crate::resources::resource_origin(status.url().as_str())
                .is_some_and(|origin| higher_iroh_origins.contains(&origin))
    }) {
        return true;
    }
    let statuses = endpoint.relay_statuses().get();
    statuses.values().any(|status| {
        status.is_connected()
            && crate::resources::resource_origin(status.url().as_str())
                .is_some_and(|origin| higher_iroh_origins.contains(&origin))
    })
}

fn policy_drives_ordered_observation(
    policy: &NetworkAccessPolicy,
    has_signed_policy: bool,
    official_bundled_relay: bool,
) -> bool {
    (has_signed_policy || official_bundled_relay)
        && policy.observation.iter().any(|rule| rule.enabled)
}

/// Live network-policy & local-preferences state attached to [`NativeClientRuntime`].
pub(crate) struct NetworkPolicyRuntime {
    register: Mutex<NetworkPolicyRegister>,
    local_prefs: RwLock<LocalNetworkPrefs>,
    daily_subprefs: RwLock<PersistedDailySubprefs>,
    contact_listener: Mutex<Option<(u64, ContactListenerControl)>>,
    residency_monitor: Mutex<Option<tokio::task::JoinHandle<()>>>,
    last_observation_records: RwLock<Option<(Instant, Vec<RecordedObservationSample>)>>,
    background_qad_cleared: AtomicBool,
    side_channel_breaker: Arc<SideChannelCircuitBreaker>,
    on_resealed_broadcast: std::sync::Mutex<Option<ResealedBroadcastHook>>,
    last_metered_state: AtomicBool,
    pending_generation_mismatch: AtomicBool,
}

pub(crate) async fn ensure_policy_table(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS signed_network_policy (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            revision INTEGER NOT NULL,
            secret_generation INTEGER NOT NULL,
            envelope_json BLOB NOT NULL
        )",
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub(crate) async fn load_signed_policy_from_db(
    pool: &SqlitePool,
) -> Result<Option<SignedNetworkPolicy>, ClientError> {
    ensure_policy_table(pool)
        .await
        .map_err(|err| io::Error::other(format!("init signed_network_policy table: {err}")))?;
    let row = sqlx::query("SELECT envelope_json FROM signed_network_policy WHERE singleton = 1")
        .fetch_optional(pool)
        .await
        .map_err(|err| io::Error::other(format!("query signed_network_policy: {err}")))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let raw: Vec<u8> = row.get(0);
    let signed: SignedNetworkPolicy = serde_json::from_slice(&raw)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Ok(Some(signed))
}

pub(crate) async fn save_signed_policy_to_db(
    pool: &SqlitePool,
    signed: &SignedNetworkPolicy,
) -> Result<bool, ClientError> {
    ensure_policy_table(pool)
        .await
        .map_err(|err| io::Error::other(format!("init signed_network_policy table: {err}")))?;
    let raw = serde_json::to_vec(signed).map_err(io::Error::other)?;
    let result = sqlx::query(
        "INSERT INTO signed_network_policy (singleton, revision, secret_generation, envelope_json)
         VALUES (1, ?, ?, ?)
         ON CONFLICT(singleton) DO UPDATE SET
             revision = excluded.revision,
             secret_generation = excluded.secret_generation,
             envelope_json = excluded.envelope_json
         WHERE excluded.revision > signed_network_policy.revision
            OR (excluded.revision = signed_network_policy.revision
                AND excluded.secret_generation > signed_network_policy.secret_generation)",
    )
    .bind(signed.revision as i64)
    .bind(signed.secret_generation as i64)
    .bind(&raw)
    .execute(pool)
    .await
    .map_err(|err| io::Error::other(format!("persist signed_network_policy: {err}")))?;
    Ok(result.rows_affected() > 0)
}

/// Re-seals a persisted [`SignedNetworkPolicy`] during `AdmissionSecret` rotation
/// when this device holds the Genesis root signing key.
pub(crate) async fn reseal_persisted_policy_on_rotation(
    pool: &SqlitePool,
    genesis_key: &p2panda_core::SigningKey,
    _old_scope: &AdmissionScope,
    old_secret: &AdmissionSecret,
    new_scope: &AdmissionScope,
    new_secret: &AdmissionSecret,
) -> Result<Option<SignedNetworkPolicy>, ClientError> {
    let Some(existing) = load_signed_policy_from_db(pool).await? else {
        return Ok(None);
    };
    if existing.secret_generation >= new_scope.secret_generation() {
        return Ok(Some(existing));
    }
    let resealed = existing
        .reseal_for_secret_rotation(
            genesis_key,
            old_secret,
            new_scope.secret_generation(),
            new_secret,
        )
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
    save_signed_policy_to_db(pool, &resealed).await?;
    Ok(Some(resealed))
}

pub(crate) fn load_local_network_prefs(dir: &Path) -> LocalNetworkPrefs {
    std::fs::read(dir.join(LOCAL_NETWORK_PREFS_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub(crate) fn save_local_network_prefs(
    dir: &Path,
    prefs: &LocalNetworkPrefs,
) -> io::Result<()> {
    let mut normalized = prefs.clone();
    if normalized.listen_port == Some(0) {
        normalized.listen_port = None;
    }
    let bytes = serde_json::to_vec(&normalized).map_err(io::Error::other)?;
    write_private_atomic(&dir.join(LOCAL_NETWORK_PREFS_FILE), &bytes)
}

pub(crate) fn load_persisted_daily_subprefs(dir: &Path) -> PersistedDailySubprefs {
    std::fs::read(dir.join(DAILY_SUBPREFS_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub(crate) fn save_persisted_daily_subprefs(
    dir: &Path,
    prefs: &PersistedDailySubprefs,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(prefs).map_err(io::Error::other)?;
    write_private_atomic(&dir.join(DAILY_SUBPREFS_FILE), &bytes)
}

fn network_id_for_node(node: &NativeNetwork) -> NetworkId {
    let anchor = node.anchor;
    NetworkId {
        root: VerifyingKeyId::from_bytes(*anchor.root.as_bytes()),
        genesis: miocube_types::DigestId::from_bytes(*anchor.genesis.as_bytes()),
    }
}

fn normalize_relay_url_string(raw: &str) -> Option<String> {
    raw.trim()
        .parse::<RelayUrl>()
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .map(|u| u.to_string())
}

fn expand_policy_relay_targets(raw: &str) -> Vec<String> {
    if miocube_types::network_policy::is_official_iroh_relay_handle(raw) {
        iroh::defaults::prod::default_relay_map()
            .urls::<Vec<_>>()
            .into_iter()
            .map(|url| url.to_string())
            .collect()
    } else {
        vec![raw.to_owned()]
    }
}

/// Projects `(base, policy, local_prefs, apply_network_policy)` into an executable
/// [`ProjectedNetworkConfig`]. When `apply_network_policy` is `false` (no
/// `SignedNetworkPolicy` has been sealed yet), `base`'s server table is preserved
/// untouched (protecting custom localhost test harnesses) while `local_prefs`
/// (`listen_port`, `pause_relay_on_metered`) are still applied.
pub(crate) fn project_network_config(
    base: &ResourceConfig,
    policy: &NetworkAccessPolicy,
    local_prefs: &LocalNetworkPrefs,
    apply_network_policy: bool,
) -> Result<ProjectedNetworkConfig, ClientError> {
    let mut cfg = base.clone();
    if let Some(port) = local_prefs.listen_port.and_then(NonZeroU16::new) {
        cfg.udp_listen_port = Some(port);
        let tcp_ip = cfg
            .tcp_listen
            .map_or(std::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED), |addr| addr.ip());
        cfg.tcp_listen = Some(SocketAddr::new(tcp_ip, port.get()));
    }

    let mut preferred_peers = Vec::new();
    let mut https_observers = Vec::new();

    let metered_pause = local_prefs.pause_member_relay_on_metered && is_local_network_metered();
    let member_relay_forwarding_enabled = !metered_pause;

    if !apply_network_policy {
        return Ok(ProjectedNetworkConfig {
            resource_config: cfg,
            preferred_peers,
            https_observers,
            member_relay_forwarding_enabled,
        });
    }

    let custom_by_id: BTreeMap<&str, &CustomNodeSpec> = policy
        .custom_nodes
        .iter()
        .map(|n| (n.id.as_str(), n))
        .collect();
    let resolve_custom = |target: &str| -> Option<&CustomNodeSpec> {
        let trimmed = target.trim();
        custom_by_id.get(trimmed).copied().or_else(|| {
            let norm = normalize_relay_url_string(trimmed);
            policy.custom_nodes.iter().find(|n| {
                n.url.trim().eq_ignore_ascii_case(trimmed)
                    || (norm.is_some() && normalize_relay_url_string(&n.url) == norm)
            })
        })
    };

    let mut ordered_urls: Vec<String> = Vec::new();
    let mut uses_by_url: BTreeMap<String, BTreeSet<ResourceUse>> = BTreeMap::new();
    let mut tokens_by_url: BTreeMap<String, Zeroizing<String>> = BTreeMap::new();

    let mut upsert_resource =
        |raw_url: &str, usage: ResourceUse, token: Option<&str>| -> Option<String> {
            let url = if usage == ResourceUse::Observation
                && (raw_url.starts_with("stun://") || raw_url.starts_with("stun+tcp://"))
            {
                raw_url.to_owned()
            } else {
                normalize_relay_url_string(raw_url)?
            };
            if !uses_by_url.contains_key(&url) {
                ordered_urls.push(url.clone());
            }
            uses_by_url.entry(url.clone()).or_default().insert(usage);
            if let Some(secret) = token.filter(|t| !t.is_empty()) {
                tokens_by_url.insert(url.clone(), Zeroizing::new(secret.to_owned()));
            }
            Some(url)
        };

    // 1. DataRelay table in strict priority order
    let mut any_preferred_peer_or_member_relay = false;
    let mut relay_priority_entries: Vec<RelayPriorityEntry> = Vec::new();
    for rule in &policy.data_relays {
        match rule {
            DataRelayRule::ExternalRelay { url, enabled } if *enabled => {
                let resolved = resolve_custom(url);
                let target = resolved
                    .map(|n| n.url.as_str())
                    .or_else(|| (!url.trim().is_empty()).then_some(url.as_str()))
                    .unwrap_or(OFFICIAL_IROH_RELAY_URL);
                let tok = resolved.and_then(|n| n.auth_token.as_ref().map(|s| s.as_str()));
                let expanded = expand_policy_relay_targets(target);
                let mut group = Vec::with_capacity(expanded.len());
                for item in expanded {
                    if let Some(canonical) = upsert_resource(&item, ResourceUse::DataRelay, tok)
                        && let Ok(parsed_url) = canonical.parse::<RelayUrl>()
                    {
                        group.push(parsed_url);
                    }
                }
                if group.len() > 1 {
                    relay_priority_entries.push(RelayPriorityEntry::ExternalRelayGroup(group));
                } else if let Some(single) = group.into_iter().next() {
                    relay_priority_entries.push(RelayPriorityEntry::ExternalRelay(single));
                }
            }
            DataRelayRule::PreferredPeer { peer, enabled } if *enabled => {
                any_preferred_peer_or_member_relay = true;
                if let Ok(ep_id) = EndpointId::from_bytes(peer.as_bytes()) {
                    if !preferred_peers.contains(&ep_id) {
                        preferred_peers.push(ep_id);
                    }
                    relay_priority_entries.push(RelayPriorityEntry::PreferredPeer(ep_id));
                }
            }
            DataRelayRule::MemberOpportunistic { enabled } if *enabled => {
                any_preferred_peer_or_member_relay = true;
                relay_priority_entries.push(RelayPriorityEntry::MemberOpportunistic);
            }
            _ => {}
        }
    }

    // 2. Signaling table in strict priority order
    let mut bootstrap_signaling = Vec::new();
    let mut any_member_signaling = false;
    let mut signaling_relay_groups: BTreeMap<String, usize> = BTreeMap::new();
    let mut first_side_channel_group: Option<usize> = None;
    let mut next_signaling_group = 0usize;
    let mut next_table_signaling_rank = 0usize;
    let mut member_signaling_table_rank: Option<usize> = None;
    let mut iroh_signaling_table_rank: Option<usize> = None;
    let mut side_channel_signaling_table_rank: Option<usize> = None;
    let mut signaling_relay_table_ranks: BTreeMap<String, usize> = BTreeMap::new();
    for rule in &policy.signaling {
        if !rule.enabled {
            continue;
        }
        match rule.kind {
            SignalingTransportKind::IrohRelay => {
                let raw = rule
                    .url
                    .as_deref()
                    .filter(|u| !u.trim().is_empty())
                    .unwrap_or(OFFICIAL_IROH_RELAY_URL);
                let resolved = resolve_custom(raw);
                let target = resolved.map_or(raw, |n| n.url.as_str());
                let matching_tok = resolved.and_then(|n| n.auth_token.as_ref().map(|s| s.as_str()));
                let group_idx = next_signaling_group;
                let table_idx = next_table_signaling_rank;
                let mut assigned_any = false;
                for expanded in expand_policy_relay_targets(target) {
                    if let Some(canonical) =
                        upsert_resource(&expanded, ResourceUse::Signaling, matching_tok)
                        && let Some(origin) = crate::resources::resource_origin(&canonical)
                    {
                        signaling_relay_groups.entry(origin.clone()).or_insert(group_idx);
                        signaling_relay_table_ranks.entry(origin).or_insert(table_idx);
                        assigned_any = true;
                    }
                }
                if assigned_any {
                    iroh_signaling_table_rank.get_or_insert(table_idx);
                    next_signaling_group = next_signaling_group.saturating_add(1);
                    next_table_signaling_rank = next_table_signaling_rank.saturating_add(1);
                }
            }
            SignalingTransportKind::MemberRelay => {
                any_member_signaling = true;
                member_signaling_table_rank.get_or_insert(next_table_signaling_rank);
                next_table_signaling_rank = next_table_signaling_rank.saturating_add(1);
            }
            SignalingTransportKind::Mqtt | SignalingTransportKind::Irc => {
                let resolved_node = rule
                    .url
                    .as_deref()
                    .and_then(resolve_custom);
                let url_opt = resolved_node
                    .map(|n| n.url.as_str())
                    .or(rule.url.as_deref())
                    .map(str::trim)
                    .filter(|u| !u.is_empty());
                if let Some(url) = url_opt {
                    first_side_channel_group.get_or_insert(next_signaling_group);
                    side_channel_signaling_table_rank.get_or_insert(next_table_signaling_rank);
                    next_signaling_group = next_signaling_group.saturating_add(1);
                    next_table_signaling_rank = next_table_signaling_rank.saturating_add(1);
                    let entry = if rule.kind == SignalingTransportKind::Mqtt {
                        BootstrapSignaling::Mqtt {
                            url: url.to_owned(),
                        }
                    } else {
                        BootstrapSignaling::Irc {
                            url: url.to_owned(),
                        }
                    };
                    bootstrap_signaling.push(entry);
                }
            }
        }
    }

    // 3. Observation table in strict priority order
    for rule in &policy.observation {
        if !rule.enabled {
            continue;
        }
        match rule.kind {
            ObservationTransportKind::HttpsObserve => {
                let resolved = resolve_custom(&rule.url);
                let url = resolved
                    .map(|n| n.url.as_str())
                    .or_else(|| (!rule.url.trim().is_empty()).then_some(rule.url.as_str()))
                    .unwrap_or(OFFICIAL_HTTPS_OBSERVER_URL);
                https_observers.push(url.to_owned());
            }
            ObservationTransportKind::IrohQad => {
                let resolved = resolve_custom(&rule.url);
                let target = resolved
                    .map(|n| n.url.as_str())
                    .or_else(|| (!rule.url.trim().is_empty()).then_some(rule.url.as_str()))
                    .unwrap_or(OFFICIAL_IROH_RELAY_URL);
                let tok = resolved.and_then(|n| n.auth_token.as_ref().map(|s| s.as_str()));
                for expanded in expand_policy_relay_targets(target) {
                    upsert_resource(&expanded, ResourceUse::Observation, tok);
                }
            }
            ObservationTransportKind::Stun => {
                let resolved = resolve_custom(&rule.url);
                let raw = resolved
                    .map(|n| n.url.as_str())
                    .or_else(|| (!rule.url.trim().is_empty()).then_some(rule.url.as_str()))
                    .unwrap_or(OFFICIAL_CLOUDFLARE_STUN_URL);
                let stun_url = normalize_stun_observer_url(raw);
                upsert_resource(&stun_url, ResourceUse::Observation, None);
            }
        }
    }

    let replacement: Vec<Resource> = ordered_urls
        .into_iter()
        .filter_map(|url| {
            let uses = uses_by_url.remove(&url)?;
            Some(Resource {
                url,
                uses,
                limitation: "network access policy projection".into(),
            })
        })
        .collect();

    cfg.replacement = Some(replacement);
    cfg.https_observers = https_observers.clone();
    cfg.disabled.clear();
    cfg.disabled_uses.remove(&ResourceUse::DataRelay);
    cfg.disabled_uses.remove(&ResourceUse::Signaling);
    cfg.disabled_uses.remove(&ResourceUse::Observation);
    cfg.relay_auth_tokens.clear();
    for (url, token) in tokens_by_url {
        cfg.set_relay_auth_token(&url, Some(token.as_str().to_owned()));
    }
    cfg.bootstrap_signaling = bootstrap_signaling;
    cfg.relay_priority = RelayPriorityPolicy::from_ordered_relays(relay_priority_entries);
    cfg.signaling_relay_groups = signaling_relay_groups;
    cfg.side_channel_signaling_rank = first_side_channel_group;
    cfg.member_signaling_table_rank = member_signaling_table_rank;
    cfg.iroh_signaling_table_rank = iroh_signaling_table_rank;
    cfg.side_channel_signaling_table_rank = side_channel_signaling_table_rank;
    cfg.signaling_relay_table_ranks = signaling_relay_table_ranks;
    // MemberRelay in `policy.signaling` and `policy.data_relay` remain strictly independent.
    cfg.member_signaling_disabled = !any_member_signaling;
    cfg.member_data_relay_disabled = !any_preferred_peer_or_member_relay;

    Ok(ProjectedNetworkConfig {
        resource_config: cfg,
        preferred_peers,
        https_observers,
        member_relay_forwarding_enabled,
    })
}

fn config_uses_official_bundled_relay(config: &ResourceConfig) -> bool {
    config.replacement.is_none()
        && config
            .defaults
            .resources
            .iter()
            .any(|r| r.url.contains("iroh.link"))
}

impl NetworkPolicyRuntime {
    /// Day-0 atomic seeding: validates `initial_policy`, seals revision 1 with
    /// the newly created Genesis credential and `AdmissionSecret`, and persists
    /// the encrypted `SignedNetworkPolicy` row into SQLite BEFORE the endpoint
    /// binds any network socket.
    pub(crate) async fn seed_initial_policy(
        node: &NativeNetwork,
        mut initial_policy: NetworkAccessPolicy,
    ) -> Result<(), ClientError> {
        initial_policy
            .validate()
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
        let genesis = node.saved_genesis_credential().map_err(|_| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "仅网络创建者（持有创始恢复凭证）可设置初始网络接入策略",
            )
        })?;
        let genesis_key = genesis.into_signing_key();
        let (generation, secret) = node.current_admission_secret().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "新节点尚未初始化有效准入密钥",
            )
        })?;
        let network_id = network_id_for_node(node);
        initial_policy.revision = 1;
        if initial_policy.updated_at_ms == 0 {
            initial_policy.updated_at_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(1);
        }
        let sealed = SignedNetworkPolicy::seal(
            network_id,
            &genesis_key,
            1,
            generation,
            &secret,
            &initial_policy,
        )
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
        save_signed_policy_to_db(node.management_pool(), &sealed).await?;
        Ok(())
    }

    /// Loads encrypted [`SignedNetworkPolicy`] (if any) from SQLite, verifies
    /// Genesis signature + `AdmissionSecret` decryption when admission material
    /// is present, and loads device-local network & daily sub-preferences.
    pub(crate) async fn load_for_startup(
        node: &NativeNetwork,
        base_config: &ResourceConfig,
    ) -> Result<(Arc<Self>, ProjectedNetworkConfig), ClientError> {
        let network_id = network_id_for_node(node);
        let genesis_root = network_id.root;
        let mut register = NetworkPolicyRegister::new(
            network_id,
            genesis_root,
            NetworkAccessPolicy::default_official(),
        )
        .map_err(|err| io::Error::other(err.to_string()))?;

        let mut generation_mismatch = false;
        if let Some(signed) = load_signed_policy_from_db(node.management_pool()).await? {
            if let Some((generation, secret)) = node.current_admission_secret() {
                match register.apply_if_newer(signed, generation, &secret) {
                    Ok(_) => {}
                    Err(miocube_core::network_policy::NetworkPolicyError::SecretGenerationMismatch {
                        ..
                    }) => {
                        generation_mismatch = true;
                        tracing::warn!(
                            "saved SignedNetworkPolicy uses an older admission secret generation; preserving DB row and awaiting peer sync"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(%err, "ignoring unverifiable saved SignedNetworkPolicy on startup");
                    }
                }
            }
        }

        let local_prefs = load_local_network_prefs(&node.directory);
        let daily_subprefs = load_persisted_daily_subprefs(&node.directory);
        let has_signed = register.signed().is_some();
        let initial_metered = is_local_network_metered();
        let projected =
            project_network_config(base_config, register.policy(), &local_prefs, has_signed)?;

        Ok((
            Arc::new(Self {
                register: Mutex::new(register),
                local_prefs: RwLock::new(local_prefs),
                daily_subprefs: RwLock::new(daily_subprefs),
                contact_listener: Mutex::new(None),
                residency_monitor: Mutex::new(None),
                last_observation_records: RwLock::new(None),
                background_qad_cleared: AtomicBool::new(false),
                side_channel_breaker: Arc::new(SideChannelCircuitBreaker::default()),
                on_resealed_broadcast: std::sync::Mutex::new(None),
                last_metered_state: AtomicBool::new(initial_metered),
                pending_generation_mismatch: AtomicBool::new(generation_mismatch),
            }),
            projected,
        ))
    }

    pub(crate) fn set_resealed_broadcast_hook(&self, hook: ResealedBroadcastHook) {
        *self
            .on_resealed_broadcast
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    pub(crate) async fn snapshot_dto(
        &self,
        holds_genesis: bool,
        relay_auth_error: Option<String>,
    ) -> NetworkPolicySnapshotDto {
        let reg = self.register.lock().await;
        let last_error = relay_auth_error.or_else(|| {
            self.pending_generation_mismatch
                .load(Ordering::Relaxed)
                .then(|| "等待从在线设备同步轮换后的网络策略".to_owned())
        });
        let mut dto = reg.snapshot_dto(holds_genesis, None);
        dto.relay_auth_error = last_error;
        dto
    }

    /// Re-evaluates the OS metered-network status when network connectivity
    /// changes and toggles local member relay forwarding without restarting
    /// the endpoint.
    pub(crate) async fn refresh_metered_forwarding(
        &self,
        node: &NativeNetwork,
        resources: &Arc<ResourceEndpoint>,
    ) -> Result<bool, ClientError> {
        let now_metered = is_local_network_metered();
        let prev = self
            .last_metered_state
            .swap(now_metered, Ordering::AcqRel);
        if prev == now_metered {
            return Ok(false);
        }
        let local_prefs = self.local_network_prefs();
        if !local_prefs.pause_member_relay_on_metered {
            return Ok(false);
        }
        self.apply_current_to_live(node, resources).await?;
        Ok(true)
    }

    pub(crate) fn local_network_prefs(&self) -> LocalNetworkPrefs {
        self.local_prefs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn persisted_daily_subprefs(&self) -> PersistedDailySubprefs {
        *self
            .daily_subprefs
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn update_persisted_daily_subprefs(
        &self,
        dir: &Path,
        update: impl FnOnce(&mut PersistedDailySubprefs),
    ) -> io::Result<PersistedDailySubprefs> {
        let next = {
            let mut guard = self
                .daily_subprefs
                .write()
                .unwrap_or_else(|e| e.into_inner());
            update(&mut guard);
            *guard
        };
        save_persisted_daily_subprefs(dir, &next)?;
        Ok(next)
    }

    /// Returns cached main-socket table-ordered observation records if captured
    /// within `max_age`.
    pub(crate) fn cached_observation_records(
        &self,
        max_age: Duration,
    ) -> Option<Vec<RecordedObservationSample>> {
        let guard = self
            .last_observation_records
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let (captured_at, records) = guard.as_ref()?;
        if captured_at.elapsed() <= max_age {
            Some(records.clone())
        } else {
            None
        }
    }

    /// Runs the active `policy.observation` table strictly in configured user
    /// order across `HttpsObserve`, `IrohQad`, and `Stun` independently for
    /// each bound IP family (IPv4 and IPv6) directly over `endpoint`'s real
    /// hole-punching QUIC UDP socket (never binding an ephemeral socket or
    /// letting IPv4 early-stop starve IPv6).
    pub(crate) async fn run_policy_observation_records_on_endpoint(
        &self,
        endpoint: &iroh::endpoint::RestrictedEndpoint,
    ) -> Vec<RecordedObservationSample> {
        let (policy, _) = self.current_policy_and_signed().await;
        let rules = materialize_observation_rules(&policy);
        if !rules.iter().any(|r| r.enabled) {
            return Vec::new();
        }
        let bound_sockets = endpoint.bound_sockets();
        let mut families = Vec::with_capacity(2);
        if bound_sockets.iter().any(|addr| addr.is_ipv4()) {
            families.push(crate::https_observation::ObservationAddressFamily::Ipv4);
        }
        if bound_sockets.iter().any(|addr| addr.is_ipv6()) {
            let has_loopback_v6_target = bound_sockets
                .iter()
                .any(|addr| addr.is_ipv6() && addr.ip().is_loopback())
                || rules.iter().any(|r| {
                    r.enabled
                        && (r.url.contains("localhost")
                            || r.url.contains("[::1]")
                            || r.url.trim_start_matches("stun://").starts_with("::1"))
                });
            if has_loopback_v6_target || endpoint.has_wan_ipv6_observation_interface() {
                families.push(crate::https_observation::ObservationAddressFamily::Ipv6);
            }
        }
        if families.is_empty() {
            return Vec::new();
        }
        let has_non_stun_rule = rules.iter().any(|r| {
            r.enabled
                && matches!(
                    r.kind,
                    miocube_types::network_policy::ObservationTransportKind::HttpsObserve
                        | miocube_types::network_policy::ObservationTransportKind::IrohQad
                )
        });
        if has_non_stun_rule {
            let stun_urls: Vec<iroh::RelayUrl> = rules
                .iter()
                .filter(|r| {
                    r.enabled
                        && r.kind == miocube_types::network_policy::ObservationTransportKind::Stun
                })
                .filter_map(|r| r.url.trim().parse::<iroh::RelayUrl>().ok())
                .collect();
            if stun_urls.len() >= 2 {
                endpoint.prime_main_socket_coherent_stun(&stun_urls).await;
            }
        }
        let mut records = Vec::new();
        for family in families {
            let cfg = policy_observation_config_for_endpoint(endpoint, family);
            match run_ordered_observation(&rules, &cfg).await {
                Ok(outcome) => records.extend(outcome.records),
                Err(err) => {
                    tracing::debug!(
                        ?family,
                        %err,
                        "ordered main-socket observation did not complete"
                    );
                }
            }
        }
        if !records.is_empty() {
            *self
                .last_observation_records
                .write()
                .unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), records.clone()));
        }
        records
    }

    /// Runs the active ordered observation rules directly over the live
    /// `endpoint`'s primary UDP socket (`exchange_main_socket_h3`, main-socket
    /// QAD, and main-socket STUN) per bound IP family, never touching TCP ports
    /// or mutating side-channel `ContactPayload.direct_addrs` (MIO-42 / MIO-83).
    pub(crate) async fn run_policy_https_observation_on_endpoint(
        &self,
        endpoint: &iroh::endpoint::RestrictedEndpoint,
    ) -> Vec<ObservedExternalAddr> {
        self.run_policy_observation_records_on_endpoint(endpoint)
            .await
            .into_iter()
            .map(|record| record.sample)
            .collect()
    }

    /// Probes active `policy.observation` rules in user table order over
    /// `endpoint`'s primary UDP socket and publishes main-socket UDP samples
    /// (`UdpHttp3`, `IrohQad`, `Stun`) into the endpoint's runtime
    /// `udp_observation` / `direct_addrs` state (never mixing TCP ports).
    pub(crate) async fn refresh_main_socket_https_observation(
        &self,
        endpoint: &iroh::endpoint::RestrictedEndpoint,
    ) -> usize {
        let samples = self.run_policy_https_observation_on_endpoint(endpoint).await;
        publish_main_socket_h3_samples(endpoint, &samples).await
    }

    pub(crate) async fn current_revision(&self) -> u64 {
        self.register.lock().await.current_revision()
    }

    pub(crate) async fn should_run_background_https_observation(
        &self,
        node: &NativeNetwork,
        resources: &ResourceEndpoint,
    ) -> bool {
        if resources
            .config()
            .disabled_uses
            .contains(&ResourceUse::Observation)
        {
            return false;
        }
        let (_, signed) = self.current_policy_and_signed().await;
        if signed.is_some() || !resources.config().https_observer_resources().is_empty() {
            return true;
        }
        node.resource_configuration()
            .is_ok_and(|base_cfg| config_uses_official_bundled_relay(&base_cfg))
    }

    /// Atomically re-seals the persisted [`SignedNetworkPolicy`] during
    /// `AdmissionSecret` rotation while holding the register mutex to avoid
    /// TOCTOU races against concurrent Genesis policy updates.
    pub(crate) async fn reseal_and_apply_on_rotation(
        &self,
        pool: &SqlitePool,
        genesis_key: &p2panda_core::SigningKey,
        old_scope: &AdmissionScope,
        old_secret: &AdmissionSecret,
        new_scope: &AdmissionScope,
        new_secret: &AdmissionSecret,
    ) -> Result<Option<SignedNetworkPolicy>, ClientError> {
        let mut reg = self.register.lock().await;
        let resealed = reseal_persisted_policy_on_rotation(
            pool,
            genesis_key,
            old_scope,
            old_secret,
            new_scope,
            new_secret,
        )
        .await?;
        if let Some(ref signed) = resealed {
            let _ = reg.apply_if_newer(
                signed.clone(),
                new_scope.secret_generation(),
                new_secret,
            );
        }
        Ok(resealed)
    }

    /// Updates the live in-memory register after `AdmissionSecret` rotation reseals
    /// the persisted `SignedNetworkPolicy` under `new_generation` and triggers
    /// immediate peer fanout when a broadcast hook is installed.
    pub(crate) async fn apply_resealed_on_rotation(
        &self,
        resealed: SignedNetworkPolicy,
        new_generation: u64,
        new_secret: &AdmissionSecret,
    ) {
        {
            let mut reg = self.register.lock().await;
            let _ = reg.apply_if_newer(resealed.clone(), new_generation, new_secret);
        }
        self.pending_generation_mismatch
            .store(false, Ordering::Release);
        let hook = self
            .on_resealed_broadcast
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook(resealed);
        }
    }

    pub(crate) async fn current_policy_and_signed(
        &self,
    ) -> (NetworkAccessPolicy, Option<SignedNetworkPolicy>) {
        let reg = self.register.lock().await;
        (reg.policy().clone(), reg.signed().cloned())
    }

    /// Reconciles local egress preference, ordered background observation
    /// ownership, and protocol-neutral single-active external signaling
    /// residency (`IrohRelay` vs `OrderedContactListener` MQTT/IRC).
    pub(crate) async fn reconcile_side_channel_listener(
        &self,
        node: &NativeNetwork,
        resources: &Arc<ResourceEndpoint>,
    ) {
        // Apply physical-NIC egress preference immediately on startup and policy updates.
        let local_prefs = self.local_network_prefs();
        resources
            .endpoint()
            .set_physical_egress_preferred(local_prefs.egress_mode.prefers_physical_uplink());

        let (policy, signed) = self.current_policy_and_signed().await;
        let base_cfg = match node.resource_configuration() {
            Ok(c) => c,
            Err(_) => return,
        };
        let official_bundled = config_uses_official_bundled_relay(&base_cfg);
        let should_run = signed.is_some() || official_bundled;

        if policy_drives_ordered_observation(&policy, signed.is_some(), official_bundled)
            && !self.background_qad_cleared.swap(true, Ordering::AcqRel)
        {
            resources
                .endpoint()
                .replace_observation_servers(iroh::RelayMap::empty())
                .await;
            if let Some(cached) = self.cached_observation_records(Duration::from_secs(60)) {
                let cached_samples: Vec<ObservedExternalAddr> =
                    cached.into_iter().map(|r| r.sample).collect();
                let _ = publish_main_socket_h3_samples(resources.endpoint(), &cached_samples).await;
            }
        }

        if !should_run {
            resources.config().live_override.set_side_channel_dialer(None);
            if let Some(handle) = self.residency_monitor.lock().await.take() {
                handle.abort();
            }
            if let Some((_, existing)) = self.contact_listener.lock().await.take() {
                existing.shutdown().await;
            }
            return;
        }

        let topology = ExternalSignalingTopology::from_policy(&policy);
        let initial_higher_iroh_connected =
            any_higher_iroh_connected(resources.endpoint(), &topology.higher_iroh_origins);
        let mut initial_unhealthy_since = None;
        let existing_phase = {
            let guard = self.contact_listener.lock().await;
            guard.as_ref().map(|(_, ctrl)| ctrl.status().phase)
        };
        let initial_decision = evaluate_external_signaling_residency(
            &topology,
            initial_higher_iroh_connected,
            existing_phase,
            &mut initial_unhealthy_since,
            Instant::now(),
            SIGNALING_FAILOVER_GRACE,
        );
        resources
            .endpoint()
            .set_home_relay_signaling_enabled(initial_decision.home_relay_signaling_enabled);

        let Some((scope, secret)) = node.current_admission_scope_and_secret() else {
            return;
        };
        let rules = materialize_signaling_rules(&policy);
        let custom_nodes = policy.custom_nodes.clone();
        if resolve_side_channel_rules(&rules, &custom_nodes).is_empty() {
            resources.config().live_override.set_side_channel_dialer(None);
            if let Some(handle) = self.residency_monitor.lock().await.take() {
                handle.abort();
            }
            if let Some((_, existing)) = self.contact_listener.lock().await.take() {
                existing.shutdown().await;
            }
            return;
        }

        let current_generation = scope.secret_generation();
        let key = SideChannelKey::from_admission(&scope, &secret);
        let local_node_id = NodeId::from_bytes(*node.local_verifying_key().as_bytes());
        let dial_rules = rules.clone();
        let dial_custom_nodes = custom_nodes.clone();
        let dial_key = key.clone();
        let dial_breaker = Arc::clone(&self.side_channel_breaker);
        let dial_resources = Arc::downgrade(resources);
        let side_dialer: SideChannelDialer = Arc::new(move |peer_ep: EndpointId, budget: Duration| {
            let rules = dial_rules.clone();
            let custom_nodes = dial_custom_nodes.clone();
            let key = dial_key.clone();
            let breaker = Arc::clone(&dial_breaker);
            let weak_res = dial_resources.clone();
            Box::pin(async move {
                let res = weak_res
                    .upgrade()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "endpoint closed"))?;
                let target_node = NodeId::from_bytes(*peer_ep.as_bytes());
                let local_addr = res.endpoint().addr();
                drop(res);
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let seq = SIDE_CHANNEL_QUERY_NONCE.fetch_add(1, Ordering::Relaxed);
                let mut nonce = [0u8; 16];
                nonce[..8].copy_from_slice(&now_ms.to_le_bytes());
                nonce[8..].copy_from_slice(&seq.to_le_bytes());
                let query = build_side_channel_contact_payload(
                    ContactMessageKind::Query,
                    local_node_id,
                    Some(target_node),
                    &local_addr,
                    nonce,
                    now_ms,
                );
                let dial_cfg = SideChannelDialConfig::default();
                let (reply, _) = dial_ordered_side_channel_reply(
                    &rules,
                    &custom_nodes,
                    &key,
                    Some(target_node),
                    &query,
                    budget,
                    &breaker,
                    &dial_cfg,
                )
                .await?;
                let home_relay = reply
                    .relay_urls
                    .iter()
                    .find_map(|raw| raw.parse::<RelayUrl>().ok());
                Ok((reply.direct_addrs, home_relay))
            })
        });
        resources
            .config()
            .live_override
            .set_side_channel_dialer(Some(side_dialer));

        let control = {
            let mut guard = self.contact_listener.lock().await;
            if let Some((bound_generation, existing)) = guard.as_ref() {
                if *bound_generation == current_generation {
                    let _ = existing.update_rules(rules, custom_nodes).await;
                    let _ = existing
                        .set_residency_enabled(initial_decision.side_channel_residency_enabled)
                        .await;
                    existing.clone()
                } else {
                    // Secret generation rotated: shut down the old listener so revoked
                    // SideChannelKey material is never retained.
                    if let Some((_, old_control)) = guard.take() {
                        old_control.shutdown().await;
                    }
                    let mut listener_cfg = ContactListenerConfig::default();
                    listener_cfg.target_node = Some(local_node_id);
                    listener_cfg.residency_enabled =
                        initial_decision.side_channel_residency_enabled;
                    let handle =
                        OrderedContactListener::spawn(rules, custom_nodes, key, listener_cfg);
                    let (control, mut incoming_rx) = handle.split();
                    let responder_control = control.clone();
                    let weak_resources = Arc::downgrade(resources);
                    tokio::spawn(async move {
                        while let Some(msg) = incoming_rx.recv().await {
                            let Some(resources_clone) = weak_resources.upgrade() else {
                                break;
                            };
                            if msg.payload.sender == local_node_id {
                                continue;
                            }
                            if msg
                                .payload
                                .target
                                .is_some_and(|expected| expected != local_node_id)
                            {
                                continue;
                            }
                            let Ok(peer_id) = EndpointId::from_bytes(msg.payload.sender.as_bytes())
                            else {
                                continue;
                            };
                            let now_ms = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0);
                            let _ = ingest_side_channel_contact_wakeup(
                                &resources_clone,
                                peer_id,
                                &msg.payload,
                                now_ms,
                            );
                            if matches!(
                                msg.payload.kind,
                                ContactMessageKind::Query | ContactMessageKind::Offer
                            ) {
                                let local_addr = resources_clone.endpoint().addr();
                                drop(resources_clone);
                                let reply = build_side_channel_contact_payload(
                                    ContactMessageKind::Reply,
                                    local_node_id,
                                    Some(msg.payload.sender),
                                    &local_addr,
                                    msg.payload.nonce,
                                    now_ms,
                                );
                                let _ = responder_control.publish_on_active(reply).await;
                            }
                        }
                    });
                    *guard = Some((current_generation, control.clone()));
                    control
                }
            } else {
                let mut listener_cfg = ContactListenerConfig::default();
                listener_cfg.target_node = Some(local_node_id);
                listener_cfg.residency_enabled = initial_decision.side_channel_residency_enabled;
                let handle = OrderedContactListener::spawn(rules, custom_nodes, key, listener_cfg);
                let (control, mut incoming_rx) = handle.split();
                let responder_control = control.clone();
                let weak_resources = Arc::downgrade(resources);
                tokio::spawn(async move {
                    while let Some(msg) = incoming_rx.recv().await {
                        let Some(resources_clone) = weak_resources.upgrade() else {
                            break;
                        };
                        if msg.payload.sender == local_node_id {
                            continue;
                        }
                        if msg
                            .payload
                            .target
                            .is_some_and(|expected| expected != local_node_id)
                        {
                            continue;
                        }
                        let Ok(peer_id) = EndpointId::from_bytes(msg.payload.sender.as_bytes())
                        else {
                            continue;
                        };
                        let now_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0);
                        let _ = ingest_side_channel_contact_wakeup(
                            &resources_clone,
                            peer_id,
                            &msg.payload,
                            now_ms,
                        );
                        if matches!(
                            msg.payload.kind,
                            ContactMessageKind::Query | ContactMessageKind::Offer
                        ) {
                            let local_addr = resources_clone.endpoint().addr();
                            drop(resources_clone);
                            let reply = build_side_channel_contact_payload(
                                ContactMessageKind::Reply,
                                local_node_id,
                                Some(msg.payload.sender),
                                &local_addr,
                                msg.payload.nonce,
                                now_ms,
                            );
                            let _ = responder_control.publish_on_active(reply).await;
                        }
                    }
                });
                *guard = Some((current_generation, control.clone()));
                control
            }
        };

        // Spawn/replace the residency monitor when both IrohRelay and SideChannel
        // coexist so automatic failover & clean failback run autonomously.
        let mut mon_guard = self.residency_monitor.lock().await;
        if let Some(prev) = mon_guard.take() {
            prev.abort();
        }
        if topology.has_any_iroh && topology.has_any_side_channel {
            let weak_resources = Arc::downgrade(resources);
            let mon_control = control.clone();
            let mon_topology = topology;
            let mon_task = tokio::spawn(async move {
                let Some(init_res) = weak_resources.upgrade() else {
                    return;
                };
                let mut home_stream = init_res.endpoint().home_relay_status().stream();
                let mut relay_stream = init_res.endpoint().relay_statuses().stream();
                drop(init_res);
                let mut listener_rx = mon_control.subscribe_status();
                let mut unhealthy_since = initial_unhealthy_since;
                let mut last_decision = initial_decision;
                let mut tick = tokio::time::interval(Duration::from_secs(1));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                loop {
                    tokio::select! {
                        _ = home_stream.next() => {}
                        _ = relay_stream.next() => {}
                        changed = listener_rx.changed() => {
                            if changed.is_err() {
                                break;
                            }
                        }
                        _ = tick.tick() => {}
                    }
                    let Some(res) = weak_resources.upgrade() else {
                        break;
                    };
                    let higher_connected =
                        any_higher_iroh_connected(res.endpoint(), &mon_topology.higher_iroh_origins);
                    let phase = Some(listener_rx.borrow().phase);
                    let decision = evaluate_external_signaling_residency(
                        &mon_topology,
                        higher_connected,
                        phase,
                        &mut unhealthy_since,
                        Instant::now(),
                        SIGNALING_FAILOVER_GRACE,
                    );
                    if decision.home_relay_signaling_enabled
                        != last_decision.home_relay_signaling_enabled
                    {
                        res.endpoint()
                            .set_home_relay_signaling_enabled(decision.home_relay_signaling_enabled);
                    }
                    if decision.side_channel_residency_enabled
                        != last_decision.side_channel_residency_enabled
                    {
                        let _ = mon_control
                            .set_residency_enabled(decision.side_channel_residency_enabled)
                            .await;
                    }
                    last_decision = decision;
                }
            });
            *mon_guard = Some(mon_task);
        }
    }

    pub(crate) async fn stop(&self, resources: &ResourceEndpoint) {
        *self
            .on_resealed_broadcast
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        resources.config().live_override.set_side_channel_dialer(None);
        if let Some(handle) = self.residency_monitor.lock().await.take() {
            handle.abort();
        }
        if let Some((_, control)) = self.contact_listener.lock().await.take() {
            control.shutdown().await;
        }
    }

    pub(crate) async fn shutdown(&self) {
        *self
            .on_resealed_broadcast
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(handle) = self.residency_monitor.lock().await.take() {
            handle.abort();
        }
        if let Some((_, control)) = self.contact_listener.lock().await.take() {
            control.shutdown().await;
        }
    }

    /// Genesis-only mutation: validates `next_policy`, seals a new monotonic
    /// `SignedNetworkPolicy` (`revision + 1`), persists encrypted ciphertext in
    /// SQLite, hot-reloads the local runtime, and returns the updated DTO plus
    /// the newly sealed envelope for immediate background peer fanout.
    pub(crate) async fn seal_and_apply_genesis_policy(
        &self,
        node: &NativeNetwork,
        resources: &Arc<ResourceEndpoint>,
        mut next_policy: NetworkAccessPolicy,
    ) -> Result<(NetworkPolicySnapshotDto, SignedNetworkPolicy), ClientError> {
        let genesis = node.saved_genesis_credential().map_err(|_| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "仅网络创建者（持有创始恢复凭证）可修改网络接入策略",
            )
        })?;
        let genesis_key = genesis.into_signing_key();
        let (generation, secret) = node.current_admission_secret().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "当前节点尚未持有有效准入密钥",
            )
        })?;

        let signed = {
            let mut reg = self.register.lock().await;
            // Preserve existing custom node auth_tokens when the UI submits
            // redacted custom_nodes (`auth_token: None` while keeping same id/url).
            let previous_tokens: BTreeMap<(&str, &str), _> = reg
                .policy()
                .custom_nodes
                .iter()
                .filter_map(|n| {
                    n.auth_token
                        .as_ref()
                        .map(|tok| ((n.id.as_str(), n.url.as_str()), tok.clone()))
                })
                .collect();
            for item in &mut next_policy.custom_nodes {
                if item.auth_token.is_none()
                    && let Some(prev) =
                        previous_tokens.get(&(item.id.as_str(), item.url.as_str()))
                {
                    item.auth_token = Some(prev.clone());
                }
            }
            let next_revision = reg
                .current_revision()
                .checked_add(1)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "revision overflow"))?;
            next_policy.revision = next_revision;
            if next_policy.updated_at_ms == 0 {
                next_policy.updated_at_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(1);
            }
            next_policy
                .validate()
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
            let sealed = SignedNetworkPolicy::seal(
                reg.network_id(),
                &genesis_key,
                next_revision,
                generation,
                &secret,
                &next_policy,
            )
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
            reg.apply_if_newer(sealed.clone(), generation, &secret)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
            sealed
        };

        save_signed_policy_to_db(node.management_pool(), &signed).await?;
        self.pending_generation_mismatch
            .store(false, Ordering::Release);
        self.apply_current_to_live(node, resources).await?;
        let dto = self.snapshot_dto(true, None).await;
        Ok((dto, signed))
    }

    /// Verifies and applies an incoming [`SignedNetworkPolicy`] received from a
    /// peer over `POLICY_RESCUE_ALPN`.
    pub(crate) async fn ingest_peer_signed_policy(
        &self,
        node: &NativeNetwork,
        resources: &Arc<ResourceEndpoint>,
        incoming: &SignedNetworkPolicy,
    ) -> Result<bool, ClientError> {
        let Some((generation, secret)) = node.current_admission_secret() else {
            return Ok(false);
        };
        let accepted = {
            let mut reg = self.register.lock().await;
            if incoming.revision <= reg.current_revision() {
                return Ok(false);
            }
            match reg.apply_if_newer(incoming.clone(), generation, &secret) {
                Ok(_) => true,
                Err(err) => {
                    tracing::warn!(%err, rev = incoming.revision, "rejected incoming SignedNetworkPolicy");
                    return Ok(false);
                }
            }
        };
        if accepted {
            self.pending_generation_mismatch
                .store(false, Ordering::Release);
            save_signed_policy_to_db(node.management_pool(), incoming).await?;
            self.apply_current_to_live(node, resources).await?;
        }
        Ok(accepted)
    }

    pub(crate) async fn save_and_apply_local_prefs(
        &self,
        node: &NativeNetwork,
        resources: &Arc<ResourceEndpoint>,
        mut prefs: LocalNetworkPrefs,
    ) -> Result<LocalNetworkPrefs, ClientError> {
        if prefs.listen_port == Some(0) {
            prefs.listen_port = None;
        }
        save_local_network_prefs(&node.directory, &prefs)?;
        *self
            .local_prefs
            .write()
            .unwrap_or_else(|e| e.into_inner()) = prefs.clone();
        self.apply_current_to_live(node, resources).await?;
        Ok(prefs)
    }

    pub(crate) async fn apply_current_to_live(
        &self,
        node: &NativeNetwork,
        resources: &Arc<ResourceEndpoint>,
    ) -> Result<(), ClientError> {
        let (policy, signed) = self.current_policy_and_signed().await;
        let local_prefs = self.local_network_prefs();
        let base = node.resource_configuration()?;
        let official_bundled = config_uses_official_bundled_relay(&base);
        let projected =
            project_network_config(&base, &policy, &local_prefs, signed.is_some())?;
        // Never write projected custom policy relay URLs back to plaintext
        // `resources.json` (decision B2). Local fixed listen port lives in
        // `local-network-prefs.json` and the policy lives encrypted in SQLite.
        resources
            .apply_live_resource_config(
                &projected.resource_config,
                projected.preferred_peers,
                projected.member_relay_forwarding_enabled,
            )
            .await?;
        resources
            .endpoint()
            .set_physical_egress_preferred(local_prefs.egress_mode.prefers_physical_uplink());
        if policy_drives_ordered_observation(&policy, signed.is_some(), official_bundled) {
            if !self.background_qad_cleared.swap(true, Ordering::AcqRel) {
                resources
                    .endpoint()
                    .replace_observation_servers(iroh::RelayMap::empty())
                    .await;
                if let Some(cached) = self.cached_observation_records(Duration::from_secs(60)) {
                    let cached_samples: Vec<ObservedExternalAddr> =
                        cached.into_iter().map(|r| r.sample).collect();
                    let _ =
                        publish_main_socket_h3_samples(resources.endpoint(), &cached_samples).await;
                }
            }
        } else {
            self.background_qad_cleared.store(false, Ordering::Release);
            let observation_servers = projected
                .resource_config
                .relay_map(ResourceUse::Observation)?;
            resources
                .endpoint()
                .replace_observation_servers(observation_servers)
                .await;
        }
        self.reconcile_side_channel_listener(node, resources).await;
        Ok(())
    }
}

async fn publish_main_socket_h3_samples(
    endpoint: &iroh::endpoint::RestrictedEndpoint,
    samples: &[ObservedExternalAddr],
) -> usize {
    let mut sample_count = 0usize;
    let mut ipv4: Option<std::net::SocketAddrV4> = None;
    let mut ipv6: Option<std::net::SocketAddrV6> = None;
    let now = Instant::now();
    let mut v4_mapping_samples = Vec::new();
    let mut v6_mapping_samples = Vec::new();
    for sample in samples {
        // Publish all main-socket UDP observations (HTTP/3, main-socket QAD,
        // main-socket STUN), while still rejecting TCP HTTP/1.1 samples.
        if !sample.protocol.is_udp() {
            continue;
        }
        sample_count += 1;
        let mapping = crate::nat_mapping::MappingSample {
            observer: sample.remote_observer.to_string(),
            destination: sample.remote_observer,
            mapped: sample.observed_addr,
            observed_at: now,
        };
        match sample.observed_addr {
            SocketAddr::V4(v4) => {
                ipv4.get_or_insert(v4);
                v4_mapping_samples.push(mapping);
            }
            SocketAddr::V6(v6) => {
                ipv6.get_or_insert(v6);
                v6_mapping_samples.push(mapping);
            }
        }
    }
    if sample_count == 0 {
        return 0;
    }
    let mapping_varies_by_dest_ipv4 =
        crate::netcheck::mapping_varies_by_dest_ip(&v4_mapping_samples);
    let mapping_varies_by_dest_ipv6 =
        crate::netcheck::mapping_varies_by_dest_ip(&v6_mapping_samples);
    let published = endpoint
        .publish_main_socket_observation(
            ipv4,
            ipv6,
            mapping_varies_by_dest_ipv4,
            mapping_varies_by_dest_ipv6,
        )
        .await;
    if !published {
        return 0;
    }
    tracing::info!(
        samples = sample_count,
        has_ipv4 = ipv4.is_some(),
        has_ipv6 = ipv6.is_some(),
        ?mapping_varies_by_dest_ipv4,
        ?mapping_varies_by_dest_ipv6,
        "published main-socket UDP observation"
    );
    sample_count
}

fn policy_observation_config_for_endpoint(
    endpoint: &iroh::endpoint::RestrictedEndpoint,
    family: crate::https_observation::ObservationAddressFamily,
) -> OrderedObservationConfig {
    let mut cfg = OrderedObservationConfig::default();
    cfg.family = family;
    cfg.use_udp_http3 = true;
    cfg.local_bind = None;
    cfg.main_socket_h3 = Some(
        crate::https_observation::main_socket_h3_probe_for_endpoint(endpoint.clone()),
    );
    cfg.qad_probe = Some(
        crate::https_observation::main_socket_qad_probe_for_endpoint(
            endpoint.clone(),
            family,
            cfg.probe_timeout,
        ),
    );
    cfg.stun_probe = Some(
        crate::https_observation::main_socket_stun_probe_for_endpoint(
            endpoint.clone(),
            family,
            cfg.probe_timeout,
        ),
    );
    cfg
}

/// Builds a side-channel [`ContactPayload`] exclusively from the live
/// `EndpointAddr` (`local_addr.ip_addrs()` and `local_addr.relay_urls()`).
///
/// External ports observed over TCP HTTP/1.1 or standalone ephemeral UDP
/// sockets MUST NEVER be injected into `direct_addrs`, because receivers ingest
/// every `direct_addrs` entry as a QUIC UDP `TransportAddr::Ip` candidate
/// (MIO-42).
fn build_side_channel_contact_payload(
    kind: ContactMessageKind,
    sender: NodeId,
    target: Option<NodeId>,
    local_addr: &EndpointAddr,
    nonce: [u8; 16],
    issued_at_ms: u64,
) -> ContactPayload {
    let mut direct_addrs: Vec<SocketAddr> = Vec::new();
    for &addr in local_addr.ip_addrs() {
        if !direct_addrs.contains(&addr) {
            direct_addrs.push(addr);
            if direct_addrs.len() >= 16 {
                break;
            }
        }
    }
    let relay_urls: Vec<String> = local_addr
        .relay_urls()
        .map(|u| u.to_string())
        .take(8)
        .collect();
    ContactPayload {
        kind,
        sender,
        target,
        direct_addrs,
        relay_urls,
        nonce,
        issued_at_ms,
        opaque_hint: Vec::new(),
    }
}

fn normalize_stun_observer_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let (scheme, with_scheme) = if let Some(rest) = trimmed
        .strip_prefix("stun+tcp://")
        .or_else(|| trimmed.strip_prefix("STUN+TCP://"))
    {
        ("stun+tcp", format!("stun+tcp://{rest}"))
    } else if let Some(rest) = trimmed
        .strip_prefix("stun://")
        .or_else(|| trimmed.strip_prefix("STUN://"))
        .or_else(|| trimmed.strip_prefix("stun:"))
        .or_else(|| trimmed.strip_prefix("STUN:"))
    {
        ("stun", format!("stun://{rest}"))
    } else {
        ("stun", format!("stun://{trimmed}"))
    };
    if let Ok(parsed) = url::Url::parse(&with_scheme)
        && let Some(host) = parsed.host()
    {
        let port = parsed.port().unwrap_or(3478);
        return match host {
            url::Host::Ipv6(v6) => format!("{scheme}://[{v6}]:{port}/"),
            url::Host::Ipv4(v4) => format!("{scheme}://{v4}:{port}/"),
            url::Host::Domain(domain) => format!("{scheme}://{domain}:{port}/"),
        };
    }
    if with_scheme.ends_with('/') {
        with_scheme
    } else {
        format!("{with_scheme}/")
    }
}

fn materialize_signaling_rules(policy: &NetworkAccessPolicy) -> Vec<SignalingRule> {
    let custom_by_id: BTreeMap<&str, &CustomNodeSpec> = policy
        .custom_nodes
        .iter()
        .map(|n| (n.id.as_str(), n))
        .collect();
    policy
        .signaling
        .iter()
        .map(|rule| {
            let mut copy = rule.clone();
            if let Some(raw) = copy.url.as_deref().map(str::trim)
                && let Some(node) = custom_by_id.get(raw)
            {
                copy.url = Some(node.url.clone());
            }
            copy
        })
        .collect()
}

fn materialize_observation_rules(policy: &NetworkAccessPolicy) -> Vec<ObservationRule> {
    let custom_by_id: BTreeMap<&str, &CustomNodeSpec> = policy
        .custom_nodes
        .iter()
        .map(|n| (n.id.as_str(), n))
        .collect();
    policy
        .observation
        .iter()
        .map(|rule| {
            let mut copy = rule.clone();
            let raw = copy.url.trim();
            if let Some(node) = custom_by_id.get(raw) {
                copy.url = node.url.clone();
            }
            copy
        })
        .collect()
}

/// Handles an incoming `POLICY_RESCUE_ALPN` control connection: accepts any
/// newer Genesis-signed `offered_policy` pushed by the caller AND replies with
/// our current `SignedNetworkPolicy` if our revision exceeds `known_revision`.
pub(crate) async fn handle_incoming_policy_rescue<C: AuthenticatedControl + ?Sized>(
    connection: &C,
    node: &Mutex<NativeNetwork>,
    resources: &Arc<ResourceEndpoint>,
    runtime_policy: &Arc<NetworkPolicyRuntime>,
) -> Result<(), PolicyRescueError> {
    let (local_policy, _) = runtime_policy.current_policy_and_signed().await;
    serve_policy_rescue_with_ingest(connection, &local_policy, |request| async move {
        if let Some(offered) = &request.offered_policy {
            let guard = node.lock().await;
            let _ = runtime_policy
                .ingest_peer_signed_policy(&guard, resources, offered)
                .await;
        }
        let (_, current_signed) = runtime_policy.current_policy_and_signed().await;
        current_signed
    })
    .await
    .map(|_| ())
}

/// Handles an incoming standard `POLICY_SYNC_ALPN` connection (full 64 KiB
/// encrypted policy envelope over regular member control streams).
pub(crate) async fn handle_incoming_policy_sync<C: AuthenticatedControl + ?Sized>(
    connection: &C,
    node: &Mutex<NativeNetwork>,
    resources: &Arc<ResourceEndpoint>,
    runtime_policy: &Arc<NetworkPolicyRuntime>,
) -> Result<(), PolicyRescueError> {
    serve_policy_sync_with_ingest(connection, |request| async move {
        if let Some(offered) = &request.offered_policy {
            let guard = node.lock().await;
            let _ = runtime_policy
                .ingest_peer_signed_policy(&guard, resources, offered)
                .await;
        }
        let (_, current_signed) = runtime_policy.current_policy_and_signed().await;
        current_signed
    })
    .await
    .map(|_| ())
}

const SIDE_CHANNEL_WAKE_MAX_AGE_MS: u64 = 120_000;
const SIDE_CHANNEL_WAKE_MAX_FUTURE_SKEW_MS: u64 = 60_000;

fn is_fresh_side_channel_wake(payload: &ContactPayload, now_ms: u64) -> bool {
    if !matches!(
        payload.kind,
        ContactMessageKind::Query | ContactMessageKind::Offer
    ) || payload.issued_at_ms == 0
    {
        return false;
    }
    if payload.issued_at_ms > now_ms {
        payload.issued_at_ms.saturating_sub(now_ms) <= SIDE_CHANNEL_WAKE_MAX_FUTURE_SKEW_MS
    } else {
        now_ms.saturating_sub(payload.issued_at_ms) <= SIDE_CHANNEL_WAKE_MAX_AGE_MS
    }
}

fn ingest_side_channel_contact_wakeup(
    resources: &ResourceEndpoint,
    peer_id: EndpointId,
    payload: &ContactPayload,
    now_ms: u64,
) -> bool {
    let mut ep_addr = EndpointAddr::new(peer_id);
    for ip in &payload.direct_addrs {
        ep_addr.addrs.insert(TransportAddr::Ip(*ip));
    }
    for raw_relay in &payload.relay_urls {
        if let Ok(url) = raw_relay.parse::<RelayUrl>() {
            ep_addr.addrs.insert(TransportAddr::Relay(url));
        }
    }
    if !ep_addr.addrs.is_empty() {
        resources.contacts.add_endpoint_info(ep_addr);
    }
    if is_fresh_side_channel_wake(payload, now_ms) {
        resources.wake_peer_background_backoff(peer_id);
        true
    } else {
        false
    }
}

/// Dials `peer` first over standard `POLICY_SYNC_ALPN` (supports the full 64 KiB
/// policy budget), falling back to bounded `POLICY_RESCUE_ALPN` (which succeeds
/// even over signaling-only relays when all data relays are disabled), optionally
/// pushes `push_offer`, and ingests any newer `SignedNetworkPolicy` returned by
/// `peer`.
pub(crate) async fn sync_policy_with_peer(
    peer: EndpointId,
    node: &Mutex<NativeNetwork>,
    resources: &Arc<ResourceEndpoint>,
    runtime_policy: &Arc<NetworkPolicyRuntime>,
    push_offer: Option<SignedNetworkPolicy>,
    class: ContactClass,
) -> Result<bool, PolicyRescueError> {
    let (local_policy, current_signed) = runtime_policy.current_policy_and_signed().await;
    let known_revision = current_signed.as_ref().map_or(0, |s| s.revision);
    let (network_id, generation, secret) = {
        let guard = node.lock().await;
        let Some((gen_, sec)) = guard.current_admission_secret() else {
            return Ok(false);
        };
        (network_id_for_node(&guard), gen_, sec)
    };

    // Reserve ONE shared ContactAttempt across step 1 (POLICY_SYNC_ALPN) and
    // step 2 (POLICY_RESCUE_ALPN) so a step-1 failure never locks the rescue
    // fallback of this same call into backoff.
    let Ok((deadline, attempt)) = resources.begin_contact_attempt(peer, class) else {
        return Ok(false);
    };
    let now = n0_future::time::Instant::now();
    let remaining = deadline.saturating_duration_since(now);
    let step1_budget = if remaining > Duration::from_secs(4) {
        remaining / 2
    } else {
        (remaining / 2)
            .max(Duration::from_millis(250))
            .min(remaining)
    };
    let step1_deadline = now + step1_budget;
    // 1) Try standard full-size member policy sync stream first (decision 2A).
    let step1_error: String = match resources
        .connect_control_on_attempt_until(
            EndpointAddr::new(peer),
            POLICY_SYNC_ALPN,
            &attempt,
            step1_deadline,
        )
        .await
    {
        Ok(control) => {
            let sync_outcome = exchange_policy_sync(
                &control,
                known_revision,
                push_offer.clone(),
                network_id,
                network_id.root,
                generation,
                &secret,
            )
            .await;
            control.close(0u32.into(), b"policy sync ended");
            match sync_outcome {
                Ok(Some((signed, _))) => {
                    attempt.succeeded();
                    let guard = node.lock().await;
                    let applied = runtime_policy
                        .ingest_peer_signed_policy(&guard, resources, &signed)
                        .await
                        .unwrap_or(false);
                    return Ok(applied);
                }
                Ok(None) => {
                    attempt.succeeded();
                    return Ok(false);
                }
                Err(err) => {
                    tracing::debug!(%err, "regular policy sync failed; falling back to rescue ALPN");
                    err.to_string()
                }
            }
        }
        Err(err) => {
            tracing::debug!(%err, "regular policy sync connect failed; falling back to rescue ALPN");
            err.to_string()
        }
    };

    // 2) Fallback to bounded signaling-capable POLICY_RESCUE_ALPN using the same ContactAttempt.
    let control = match resources
        .connect_control_on_attempt_until(
            EndpointAddr::new(peer),
            POLICY_RESCUE_ALPN,
            &attempt,
            deadline,
        )
        .await
    {
        Ok(control) => control,
        Err(err) => {
            let cause = format!("{step1_error}; rescue: {err}");
            let _ = attempt.failed(cause);
            return Ok(false);
        }
    };

    let outcome = exchange_policy_rescue(
        &control,
        &local_policy,
        known_revision,
        push_offer,
        network_id,
        network_id.root,
        generation,
        &secret,
    )
    .await;
    control.close(0u32.into(), b"policy sync ended");

    match outcome {
        Ok(Some((signed, _))) => {
            attempt.succeeded();
            let guard = node.lock().await;
            let applied = runtime_policy
                .ingest_peer_signed_policy(&guard, resources, &signed)
                .await
                .unwrap_or(false);
            Ok(applied)
        }
        Ok(None) => {
            attempt.succeeded();
            Ok(false)
        }
        Err(err) => {
            let _ = attempt.failed(err.to_string());
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::https_observation::ObservationAddressFamily;

    #[test]
    fn contact_payload_direct_addrs_only_uses_endpoint_udp_addrs() {
        let endpoint_id = iroh::SecretKey::generate().public();
        let sender = NodeId::from_bytes(*endpoint_id.as_bytes());
        let target = NodeId::from_bytes([0x55; 32]);
        let udp_v4: SocketAddr = "198.51.100.10:41234".parse().unwrap();
        let udp_v6: SocketAddr = "[2001:db8::10]:41235".parse().unwrap();
        let relay: RelayUrl = "https://relay.example.test/".parse().unwrap();

        let mut local_addr = EndpointAddr::new(endpoint_id);
        local_addr.addrs.insert(TransportAddr::Ip(udp_v4));
        local_addr.addrs.insert(TransportAddr::Ip(udp_v6));
        local_addr.addrs.insert(TransportAddr::Relay(relay.clone()));

        let nonce = [7u8; 16];
        let query = build_side_channel_contact_payload(
            ContactMessageKind::Query,
            sender,
            Some(target),
            &local_addr,
            nonce,
            1_700_000_000_000,
        );
        assert_eq!(query.kind, ContactMessageKind::Query);
        assert_eq!(query.direct_addrs.len(), 2);
        assert!(query.direct_addrs.contains(&udp_v4));
        assert!(query.direct_addrs.contains(&udp_v6));
        assert_eq!(query.relay_urls, vec![relay.to_string()]);

        let reply = build_side_channel_contact_payload(
            ContactMessageKind::Reply,
            sender,
            Some(target),
            &local_addr,
            nonce,
            1_700_000_000_001,
        );
        assert_eq!(reply.kind, ContactMessageKind::Reply);
        assert_eq!(reply.direct_addrs, query.direct_addrs);

        // Caps at 16 entries without injecting external addresses.
        let mut many_addrs = EndpointAddr::new(endpoint_id);
        for port in 40000u16..40025u16 {
            many_addrs
                .addrs
                .insert(TransportAddr::Ip(SocketAddr::from(([198, 51, 100, 1], port))));
        }
        let capped = build_side_channel_contact_payload(
            ContactMessageKind::Reply,
            sender,
            Some(target),
            &many_addrs,
            nonce,
            1_700_000_000_002,
        );
        assert_eq!(capped.direct_addrs.len(), 16);
        assert!(capped
            .direct_addrs
            .iter()
            .all(|addr| many_addrs.ip_addrs().any(|ep_ip| ep_ip == addr)));
    }

    #[tokio::test]
    async fn run_policy_https_observation_on_endpoint_short_circuits_when_disabled_and_configures_main_h3() {
        let dir = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(dir.path().join("node"))
            .await
            .unwrap();
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(vec![]);
        config.tcp_direct_disabled = true;
        config.lan_discovery = crate::resources::LanDiscovery::Disabled;
        config.port_mapping = crate::resources::PortMapping::disabled();
        node.save_resource_configuration(&config).unwrap();
        let resources = node
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();

        let cfg_v4 = policy_observation_config_for_endpoint(
            resources.endpoint(),
            ObservationAddressFamily::Ipv4,
        );
        assert!(cfg_v4.use_udp_http3);
        assert_eq!(cfg_v4.local_bind, None);
        assert_eq!(cfg_v4.family, ObservationAddressFamily::Ipv4);
        assert!(cfg_v4.main_socket_h3.is_some());
        assert!(cfg_v4.qad_probe.is_some());
        assert!(cfg_v4.stun_probe.is_some());

        let root = VerifyingKeyId::from_bytes([0x11; 32]);
        let genesis = miocube_types::DigestId::from_bytes([0x22; 32]);
        let network_id = NetworkId { root, genesis };
        let mut policy = NetworkAccessPolicy::default_official();
        for rule in &mut policy.observation {
            rule.enabled = false;
        }
        let register = NetworkPolicyRegister::new(network_id, root, policy)
            .expect("register init");
        let runtime = NetworkPolicyRuntime {
            register: Mutex::new(register),
            local_prefs: RwLock::new(LocalNetworkPrefs::default()),
            daily_subprefs: RwLock::new(PersistedDailySubprefs::default()),
            contact_listener: Mutex::new(None),
            residency_monitor: Mutex::new(None),
            last_observation_records: RwLock::new(None),
            background_qad_cleared: AtomicBool::new(false),
            side_channel_breaker: Arc::new(SideChannelCircuitBreaker::default()),
            on_resealed_broadcast: std::sync::Mutex::new(None),
            last_metered_state: AtomicBool::new(false),
            pending_generation_mismatch: AtomicBool::new(false),
        };

        let samples = runtime
            .run_policy_https_observation_on_endpoint(resources.endpoint())
            .await;
        assert!(samples.is_empty());
        assert_eq!(
            runtime
                .refresh_main_socket_https_observation(resources.endpoint())
                .await,
            0
        );

        let endpoint_id = iroh::SecretKey::generate().public();
        let udp_addr: SocketAddr = "203.0.113.5:51820".parse().unwrap();
        let mut local_addr = EndpointAddr::new(endpoint_id);
        local_addr.addrs.insert(TransportAddr::Ip(udp_addr));
        let payload = build_side_channel_contact_payload(
            ContactMessageKind::Query,
            NodeId::from_bytes(*endpoint_id.as_bytes()),
            None,
            &local_addr,
            [0u8; 16],
            1,
        );
        assert_eq!(payload.direct_addrs, vec![udp_addr]);

        resources.close().await;
        node.close().await;
    }

    #[test]
    fn project_network_config_orders_https_observers_before_tcp_stun_and_keeps_qad_clean() {
        let mut policy = NetworkAccessPolicy::default_official();
        policy.observation.push(ObservationRule {
            kind: ObservationTransportKind::Stun,
            url: "stun+tcp://turn.cloudflare.com:3478/".to_owned(),
            enabled: true,
        });
        let projected = project_network_config(
            &ResourceConfig::default(),
            &policy,
            &LocalNetworkPrefs::default(),
            true,
        )
        .expect("project_network_config succeeds");

        let tcp_obs = projected.resource_config.tcp_observation_resources();
        assert!(
            tcp_obs.len() >= 2,
            "expected HTTPS observer + stun+tcp fallback, got {tcp_obs:?}"
        );
        assert_eq!(
            tcp_obs[0].as_str(),
            "https://observe.jasper1024.com/",
            "HTTPS observer must rank before plaintext stun+tcp"
        );
        assert_eq!(
            tcp_obs[1].as_str(),
            "stun+tcp://turn.cloudflare.com:3478/",
            "plaintext stun+tcp must remain fallback after HTTPS observers"
        );

        let qad_map = projected
            .resource_config
            .relay_map(ResourceUse::Observation)
            .expect("qad relay map");
        let qad_urls: Vec<String> = qad_map
            .urls::<Vec<_>>()
            .into_iter()
            .map(|url| url.to_string())
            .collect();
        assert!(
            qad_urls
                .iter()
                .all(|url| !url.contains("observe.jasper1024.com")),
            "HTTPS observer must never enter QAD relay_map(Observation): {qad_urls:?}"
        );
    }

    #[tokio::test]
    async fn publish_main_socket_observation_updates_nat_observation_and_preserves_other_family() {
        let dir = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(dir.path().join("node"))
            .await
            .unwrap();
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(vec![]);
        config.tcp_direct_disabled = true;
        config.lan_discovery = crate::resources::LanDiscovery::Disabled;
        config.port_mapping = crate::resources::PortMapping::disabled();
        node.save_resource_configuration(&config).unwrap();
        let resources = node
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let endpoint = resources.endpoint();

        let v6_addr: std::net::SocketAddrV6 = "[2606:2800:220:1::1]:54321".parse().unwrap();
        assert!(
            endpoint
                .publish_main_socket_observation(None, Some(v6_addr), None, Some(false))
                .await
        );
        let v4_addr: std::net::SocketAddrV4 = "93.184.216.34:49152".parse().unwrap();
        let v4_addr_2: std::net::SocketAddrV4 = "93.184.216.34:49155".parse().unwrap();
        let mixed_samples = vec![
            ObservedExternalAddr {
                remote_observer: "127.0.0.1:443".parse().unwrap(),
                observed_addr: "198.51.100.99:9999".parse().unwrap(),
                protocol: crate::https_observation::ObservedTransport::TcpHttp1,
            },
            ObservedExternalAddr {
                remote_observer: "127.0.0.1:443".parse().unwrap(),
                observed_addr: SocketAddr::V4(v4_addr),
                protocol: crate::https_observation::ObservedTransport::UdpHttp3,
            },
            ObservedExternalAddr {
                remote_observer: "127.0.0.2:443".parse().unwrap(),
                observed_addr: SocketAddr::V4(v4_addr_2),
                protocol: crate::https_observation::ObservedTransport::UdpHttp3,
            },
        ];
        assert_eq!(
            publish_main_socket_h3_samples(endpoint, &mixed_samples).await,
            2,
            "only main-socket UDP samples must be counted and published (TcpHttp1 excluded)"
        );

        let nat = crate::netcheck::NatObservation::from_endpoint(endpoint);
        assert_eq!(
            nat.ipv4.as_ref().map(|e| e.address),
            Some(SocketAddr::V4(v4_addr))
        );
        assert_eq!(
            nat.ipv6.as_ref().map(|e| e.address),
            Some(SocketAddr::V6(v6_addr))
        );
        assert_eq!(nat.mapping_varies_by_dest_ip, Some(true));

        // Main-socket IrohQad and Stun samples are also published when returned
        // by table-ordered observation on the endpoint's real UDP socket.
        let v4_qad: std::net::SocketAddrV4 = "198.51.100.42:41000".parse().unwrap();
        let v4_stun: std::net::SocketAddrV4 = "198.51.100.42:41000".parse().unwrap();
        let qad_and_stun_samples = vec![
            ObservedExternalAddr {
                remote_observer: "203.0.113.10:7842".parse().unwrap(),
                observed_addr: SocketAddr::V4(v4_qad),
                protocol: crate::https_observation::ObservedTransport::IrohQad,
            },
            ObservedExternalAddr {
                remote_observer: "192.0.2.20:3478".parse().unwrap(),
                observed_addr: SocketAddr::V4(v4_stun),
                protocol: crate::https_observation::ObservedTransport::Stun,
            },
        ];
        assert_eq!(
            publish_main_socket_h3_samples(endpoint, &qad_and_stun_samples).await,
            2
        );
        let nat_after = crate::netcheck::NatObservation::from_endpoint(endpoint);
        assert_eq!(
            nat_after.ipv4.as_ref().map(|e| e.address),
            Some(SocketAddr::V4(v4_qad))
        );
        assert_eq!(nat_after.mapping_varies_by_dest_ip, Some(false));

        resources.close().await;
        node.close().await;
    }

    #[tokio::test]
    async fn fresh_side_channel_query_or_offer_clears_background_and_standby_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let node = NativeNetwork::create(dir.path().join("node"))
            .await
            .unwrap();
        let mut config = node.resource_configuration().unwrap();
        config.replacement = Some(vec![]);
        config.tcp_direct_disabled = true;
        config.lan_discovery = crate::resources::LanDiscovery::Disabled;
        config.port_mapping = crate::resources::PortMapping::disabled();
        node.save_resource_configuration(&config).unwrap();
        let resources = node
            .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
            .await
            .unwrap();
        let peer = iroh::SecretKey::from_bytes(&[0x33; 32]).public();
        let peer_node = NodeId::from_bytes(*peer.as_bytes());
        let now_ms = 1_700_000_500_000u64;

        let put_in_backoff = |res: &ResourceEndpoint| {
            let (_, attempt) = res
                .begin_contact_attempt(peer, ContactClass::Background)
                .unwrap();
            let _ = attempt.failed("offline".into());
            drop(attempt);
            let (_, ready) = res.reserve_standby(&[peer].into(), &Default::default(), 0);
            assert_eq!(ready.len(), 1);
            ready[0].finish_for_test(false);
        };
        let make_payload = |kind: ContactMessageKind, issued_at_ms: u64| ContactPayload {
            kind,
            sender: peer_node,
            target: None,
            direct_addrs: vec!["198.51.100.44:41234".parse().unwrap()],
            relay_urls: Vec::new(),
            nonce: [1u8; 16],
            issued_at_ms,
            opaque_hint: Vec::new(),
        };

        // Stale Query (5 minutes old) must NOT clear offline backoff.
        put_in_backoff(&resources);
        assert!(!resources.contact_ready(peer, ContactClass::Background));
        assert!(!resources.contact_ready(peer, ContactClass::Standby));
        assert!(!ingest_side_channel_contact_wakeup(
            &resources,
            peer,
            &make_payload(ContactMessageKind::Query, now_ms - 300_000),
            now_ms,
        ));
        assert!(!resources.contact_ready(peer, ContactClass::Background));
        assert!(!resources.contact_ready(peer, ContactClass::Standby));

        // Fresh Reply must NOT clear offline backoff.
        assert!(!ingest_side_channel_contact_wakeup(
            &resources,
            peer,
            &make_payload(ContactMessageKind::Reply, now_ms - 1_000),
            now_ms,
        ));
        assert!(!resources.contact_ready(peer, ContactClass::Background));
        assert!(!resources.contact_ready(peer, ContactClass::Standby));

        // Fresh Query immediately clears backoff and queues sync reconciliation.
        assert!(ingest_side_channel_contact_wakeup(
            &resources,
            peer,
            &make_payload(ContactMessageKind::Query, now_ms - 5_000),
            now_ms,
        ));
        assert!(resources.contact_ready(peer, ContactClass::Background));
        assert!(resources.contact_ready(peer, ContactClass::Standby));
        let (pending, _) = resources.take_sync_wake_state();
        assert!(pending.contains(&peer));

        // Fresh Offer also immediately clears backoff.
        put_in_backoff(&resources);
        assert!(!resources.contact_ready(peer, ContactClass::Background));
        assert!(!resources.contact_ready(peer, ContactClass::Standby));
        assert!(ingest_side_channel_contact_wakeup(
            &resources,
            peer,
            &make_payload(ContactMessageKind::Offer, now_ms),
            now_ms,
        ));
        assert!(resources.contact_ready(peer, ContactClass::Background));
        assert!(resources.contact_ready(peer, ContactClass::Standby));

        resources.close().await;
        node.close().await;
    }

    #[tokio::test]
    async fn sync_policy_with_peer_falls_back_to_rescue_on_shared_attempt_and_closes_control() {
        use iroh::protocol::{ControlProtocolHandler, RestrictedRouter as Router};
        use std::sync::atomic::AtomicBool;

        struct RescueOnlyHandler {
            node: Arc<Mutex<NativeNetwork>>,
            resources: Arc<ResourceEndpoint>,
            policy: Arc<NetworkPolicyRuntime>,
            served: Arc<AtomicBool>,
            closed_by_client: Arc<AtomicBool>,
        }
        impl std::fmt::Debug for RescueOnlyHandler {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("RescueOnlyHandler")
            }
        }
        impl ControlProtocolHandler for RescueOnlyHandler {
            async fn accept(
                &self,
                control: iroh::endpoint::ControlConnection,
            ) -> Result<(), iroh::protocol::AcceptError> {
                self.served.store(true, Ordering::Release);
                let _ = handle_incoming_policy_rescue(
                    &control,
                    &self.node,
                    &self.resources,
                    &self.policy,
                )
                .await;
                if tokio::time::timeout(
                    Duration::from_secs(2),
                    control.revocation_handle().closed(),
                )
                .await
                .is_ok()
                {
                    self.closed_by_client.store(true, Ordering::Release);
                }
                Ok(())
            }
        }

        let (root, a, b) = crate::native_link_throughput::tests::admitted_pair().await;
        tokio::try_join!(
            Arc::try_unwrap(a).ok().unwrap().close(),
            Arc::try_unwrap(b).ok().unwrap().close(),
        )
        .unwrap();
        let provider_raw = NativeNetwork::open(root.path().join("provider"))
            .await
            .unwrap();
        let consumer_raw = NativeNetwork::open(root.path().join("consumer"))
            .await
            .unwrap();
        let mut cfg = provider_raw.resource_configuration().unwrap();
        cfg.replacement = Some(vec![]);
        cfg.tcp_direct_disabled = true;
        cfg.lan_discovery = crate::resources::LanDiscovery::Disabled;
        cfg.port_mapping = crate::resources::PortMapping::disabled();
        cfg.maintenance.contact_timeout_ms = 2_000;
        provider_raw.save_resource_configuration(&cfg).unwrap();
        consumer_raw.save_resource_configuration(&cfg).unwrap();

        let (provider_policy, _) = NetworkPolicyRuntime::load_for_startup(&provider_raw, &cfg)
            .await
            .unwrap();
        let (consumer_policy, _) = NetworkPolicyRuntime::load_for_startup(&consumer_raw, &cfg)
            .await
            .unwrap();
        let provider_res = Arc::new(
            provider_raw
                .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
                .await
                .unwrap()
                .with_contact_timeout(Duration::from_secs(2))
                .unwrap(),
        );
        let consumer_res = Arc::new(
            consumer_raw
                .bind_configured_endpoint(Ipv4Addr::LOCALHOST)
                .await
                .unwrap()
                .with_contact_timeout(Duration::from_secs(2))
                .unwrap(),
        );
        let mut local_policy = NetworkAccessPolicy::default_official();
        local_policy.data_relays.clear();
        local_policy.observation.clear();
        local_policy.signaling = vec![SignalingRule {
            kind: SignalingTransportKind::MemberRelay,
            enabled: true,
            url: None,
        }];
        provider_policy
            .seal_and_apply_genesis_policy(&provider_raw, &provider_res, local_policy)
            .await
            .unwrap();
        let provider_id = provider_res.endpoint().id();
        let provider_addr = provider_res.addr();
        let provider_node = Arc::new(Mutex::new(provider_raw));
        let consumer_node = Arc::new(Mutex::new(consumer_raw));
        let served = Arc::new(AtomicBool::new(false));
        let closed_by_client = Arc::new(AtomicBool::new(false));

        // Server intentionally accepts ONLY POLICY_RESCUE_ALPN (not POLICY_SYNC_ALPN).
        let router = Router::builder(provider_res.endpoint().clone())
            .accept_control(
                POLICY_RESCUE_ALPN,
                RescueOnlyHandler {
                    node: provider_node.clone(),
                    resources: provider_res.clone(),
                    policy: provider_policy.clone(),
                    served: served.clone(),
                    closed_by_client: closed_by_client.clone(),
                },
            )
            .spawn();
        consumer_res.remember(provider_addr, ContactClass::Background);

        let applied = sync_policy_with_peer(
            provider_id,
            &consumer_node,
            &consumer_res,
            &consumer_policy,
            None,
            ContactClass::Background,
        )
        .await
        .expect("rescue fallback must succeed on shared ContactAttempt");
        assert!(applied, "consumer must ingest revision 1 via rescue ALPN");
        assert!(served.load(Ordering::Acquire));
        assert_eq!(
            consumer_policy
                .current_policy_and_signed()
                .await
                .1
                .expect("synced signed policy")
                .revision,
            1
        );
        assert!(
            consumer_res.contact_ready(provider_id, ContactClass::Background),
            "successful rescue fallback must clear background backoff"
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while !closed_by_client.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("sync_policy_with_peer must explicitly close control connection");

        provider_policy.stop(&provider_res).await;
        consumer_policy.stop(&consumer_res).await;
        router.shutdown().await.unwrap();
        consumer_res.endpoint().close().await;
        provider_res.endpoint().close().await;
        Arc::into_inner(consumer_node)
            .unwrap()
            .into_inner()
            .close()
            .await;
        Arc::into_inner(provider_node)
            .unwrap()
            .into_inner()
            .close()
            .await;
    }

    #[test]
    fn signaling_residency_state_machine_enforces_single_active_across_all_three_topologies() {
        let grace = Duration::from_secs(12);
        let t0 = Instant::now();

        // Topology 1: Default `IrohRelay > MemberRelay > Mqtt > Irc`.
        let default_policy = NetworkAccessPolicy::default_official();
        let topo_default = ExternalSignalingTopology::from_policy(&default_policy);
        assert_eq!(topo_default.top, TopExternalSignaling::IrohRelay);
        assert!(!topo_default.higher_iroh_origins.is_empty());
        assert!(topo_default.has_any_iroh);
        assert!(topo_default.has_any_side_channel);

        let mut unhealthy = None;
        // Healthy IrohRelay -> 0 MQTT/IRC TCP connections (Idle).
        let d1 = evaluate_external_signaling_residency(
            &topo_default,
            true,
            Some(ContactListenerPhase::Idle),
            &mut unhealthy,
            t0,
            grace,
        );
        assert_eq!(
            d1,
            ExternalSignalingResidencyDecision {
                home_relay_signaling_enabled: true,
                side_channel_residency_enabled: false,
            }
        );
        assert!(unhealthy.is_none());

        // IrohRelay drops -> stays Idle during grace, promotes MQTT/IRC after grace.
        let d_grace = evaluate_external_signaling_residency(
            &topo_default,
            false,
            Some(ContactListenerPhase::Idle),
            &mut unhealthy,
            t0 + Duration::from_secs(5),
            grace,
        );
        assert!(!d_grace.side_channel_residency_enabled);
        assert!(d_grace.home_relay_signaling_enabled);

        let d_failover = evaluate_external_signaling_residency(
            &topo_default,
            false,
            Some(ContactListenerPhase::Idle),
            &mut unhealthy,
            t0 + Duration::from_secs(18),
            grace,
        );
        assert!(d_failover.home_relay_signaling_enabled);
        assert!(d_failover.side_channel_residency_enabled);

        // IrohRelay recovers -> cleanly demotes MQTT/IRC back to Idle (0 TCP connections).
        let d_recover = evaluate_external_signaling_residency(
            &topo_default,
            true,
            Some(ContactListenerPhase::Resident),
            &mut unhealthy,
            t0 + Duration::from_secs(30),
            grace,
        );
        assert!(d_recover.home_relay_signaling_enabled);
        assert!(!d_recover.side_channel_residency_enabled);
        assert!(unhealthy.is_none());

        // Topology 2: Inverted `Mqtt > IrohRelay`.
        let mut inverted_policy = NetworkAccessPolicy::default_official();
        inverted_policy.signaling = vec![
            SignalingRule {
                kind: SignalingTransportKind::Mqtt,
                url: Some("mqtts://broker.example.test:8883".into()),
                enabled: true,
            },
            SignalingRule {
                kind: SignalingTransportKind::IrohRelay,
                url: Some(OFFICIAL_IROH_RELAY_URL.into()),
                enabled: true,
            },
        ];
        let topo_inv = ExternalSignalingTopology::from_policy(&inverted_policy);
        assert_eq!(topo_inv.top, TopExternalSignaling::SideChannel);
        assert!(topo_inv.higher_iroh_origins.is_empty());
        assert!(topo_inv.has_any_iroh);
        assert!(topo_inv.has_any_side_channel);

        let mut inv_unhealthy = None;
        // Startup / Resident MQTT -> home_relay_signaling_enabled == false (0 Home Relay conns).
        let d_inv_start = evaluate_external_signaling_residency(
            &topo_inv,
            false,
            Some(ContactListenerPhase::Connecting),
            &mut inv_unhealthy,
            t0,
            grace,
        );
        assert!(!d_inv_start.home_relay_signaling_enabled);
        assert!(d_inv_start.side_channel_residency_enabled);

        let d_inv_res = evaluate_external_signaling_residency(
            &topo_inv,
            false,
            Some(ContactListenerPhase::Resident),
            &mut inv_unhealthy,
            t0 + Duration::from_secs(2),
            grace,
        );
        assert!(!d_inv_res.home_relay_signaling_enabled);
        assert!(d_inv_res.side_channel_residency_enabled);
        assert!(inv_unhealthy.is_none());

        // MQTT cools down past grace -> fallback IrohRelay promoted.
        let _ = evaluate_external_signaling_residency(
            &topo_inv,
            false,
            Some(ContactListenerPhase::CoolingDown),
            &mut inv_unhealthy,
            t0 + Duration::from_secs(10),
            grace,
        );
        let d_inv_fb = evaluate_external_signaling_residency(
            &topo_inv,
            false,
            Some(ContactListenerPhase::CoolingDown),
            &mut inv_unhealthy,
            t0 + Duration::from_secs(23),
            grace,
        );
        assert!(d_inv_fb.home_relay_signaling_enabled);
        assert!(d_inv_fb.side_channel_residency_enabled);

        // MQTT recovers -> Home Relay disabled back to 0 connections.
        let d_inv_rec = evaluate_external_signaling_residency(
            &topo_inv,
            true,
            Some(ContactListenerPhase::Resident),
            &mut inv_unhealthy,
            t0 + Duration::from_secs(30),
            grace,
        );
        assert!(!d_inv_rec.home_relay_signaling_enabled);
        assert!(d_inv_rec.side_channel_residency_enabled);

        // Topology 3: IrohRelay removed (`Mqtt > Irc` only).
        let mut no_iroh_policy = NetworkAccessPolicy::default_official();
        no_iroh_policy.signaling = vec![
            SignalingRule {
                kind: SignalingTransportKind::Mqtt,
                url: Some("mqtts://broker.example.test:8883".into()),
                enabled: true,
            },
            SignalingRule {
                kind: SignalingTransportKind::Irc,
                url: Some("ircs://irc.example.test:6697".into()),
                enabled: true,
            },
        ];
        let topo_no_iroh = ExternalSignalingTopology::from_policy(&no_iroh_policy);
        assert_eq!(topo_no_iroh.top, TopExternalSignaling::SideChannel);
        assert!(!topo_no_iroh.has_any_iroh);
        assert!(topo_no_iroh.has_any_side_channel);

        let mut no_iroh_unhealthy = None;
        let d_no_iroh = evaluate_external_signaling_residency(
            &topo_no_iroh,
            false,
            Some(ContactListenerPhase::CoolingDown),
            &mut no_iroh_unhealthy,
            t0 + Duration::from_secs(60),
            grace,
        );
        assert!(!d_no_iroh.home_relay_signaling_enabled);
        assert!(d_no_iroh.side_channel_residency_enabled);
    }

    #[test]
    fn project_network_config_wires_member_signaling_switch_and_side_channel_rank() {
        // Default: IrohRelay (group 0), MemberRelay enabled, Mqtt (group 1), Irc (group 2).
        let default_policy = NetworkAccessPolicy::default_official();
        let proj_default = project_network_config(
            &ResourceConfig::default(),
            &default_policy,
            &LocalNetworkPrefs::default(),
            true,
        )
        .unwrap();
        assert!(!proj_default.resource_config.member_signaling_disabled);
        assert_eq!(proj_default.resource_config.side_channel_signaling_rank, Some(1));
        assert!(!proj_default.resource_config.side_channel_signaling_precedes_iroh());

        // Disable MemberRelay in signaling only -> member_signaling_disabled = true,
        // while member_data_relay_disabled stays false (controlled by data_relay).
        let mut no_member_sig = default_policy.clone();
        for rule in &mut no_member_sig.signaling {
            if rule.kind == SignalingTransportKind::MemberRelay {
                rule.enabled = false;
            }
        }
        let proj_no_member = project_network_config(
            &ResourceConfig::default(),
            &no_member_sig,
            &LocalNetworkPrefs::default(),
            true,
        )
        .unwrap();
        assert!(proj_no_member.resource_config.member_signaling_disabled);
        assert!(!proj_no_member.resource_config.member_data_relay_disabled);

        // Inverted: Mqtt ranked #0 ahead of IrohRelay #1 -> precedes_iroh == true.
        let mut inverted = default_policy.clone();
        inverted.signaling = vec![
            SignalingRule {
                kind: SignalingTransportKind::Mqtt,
                url: Some("mqtts://broker.example.test:8883".into()),
                enabled: true,
            },
            SignalingRule {
                kind: SignalingTransportKind::IrohRelay,
                url: Some(OFFICIAL_IROH_RELAY_URL.into()),
                enabled: true,
            },
        ];
        let proj_inv = project_network_config(
            &ResourceConfig::default(),
            &inverted,
            &LocalNetworkPrefs::default(),
            true,
        )
        .unwrap();
        assert_eq!(proj_inv.resource_config.side_channel_signaling_rank, Some(0));
        assert!(proj_inv.resource_config.side_channel_signaling_precedes_iroh());

        // IrohRelay removed -> precedes_iroh == true.
        let mut mqtt_only = default_policy;
        mqtt_only.signaling = vec![SignalingRule {
            kind: SignalingTransportKind::Mqtt,
            url: Some("mqtts://broker.example.test:8883".into()),
            enabled: true,
        }];
        let proj_mqtt_only = project_network_config(
            &ResourceConfig::default(),
            &mqtt_only,
            &LocalNetworkPrefs::default(),
            true,
        )
        .unwrap();
        assert_eq!(
            proj_mqtt_only.resource_config.side_channel_signaling_rank,
            Some(0)
        );
        assert!(proj_mqtt_only.resource_config.side_channel_signaling_precedes_iroh());
    }
}
