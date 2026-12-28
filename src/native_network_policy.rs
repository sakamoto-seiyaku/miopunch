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
        atomic::{AtomicU64, AtomicU8, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use iroh::{EndpointAddr, EndpointId, RelayUrl, TransportAddr};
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
        ContactListenerConfig, ContactListenerControl, OrderedContactListener,
        SideChannelCircuitBreaker, SideChannelDialConfig, dial_ordered_side_channel_reply,
        resolve_side_channel_rules,
    },
    https_observation::{
        ObservedExternalAddr, OrderedObservationConfig, run_ordered_observation,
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

/// Live network-policy & local-preferences state attached to [`NativeClientRuntime`].
pub(crate) struct NetworkPolicyRuntime {
    register: Mutex<NetworkPolicyRegister>,
    local_prefs: RwLock<LocalNetworkPrefs>,
    daily_subprefs: RwLock<PersistedDailySubprefs>,
    contact_listener: Mutex<Option<(u64, ContactListenerControl)>>,
    side_channel_breaker: Arc<SideChannelCircuitBreaker>,
    observed_external_addrs: Arc<RwLock<Vec<SocketAddr>>>,
    on_resealed_broadcast: std::sync::Mutex<Option<ResealedBroadcastHook>>,
    last_metered_state: std::sync::atomic::AtomicBool,
    pending_generation_mismatch: std::sync::atomic::AtomicBool,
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
            let url = if usage == ResourceUse::Observation && raw_url.starts_with("stun://") {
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
    let mut next_signaling_group = 0usize;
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
                let mut assigned_any = false;
                for expanded in expand_policy_relay_targets(target) {
                    if let Some(canonical) =
                        upsert_resource(&expanded, ResourceUse::Signaling, matching_tok)
                        && let Some(origin) = crate::resources::resource_origin(&canonical)
                    {
                        signaling_relay_groups.entry(origin).or_insert(group_idx);
                        assigned_any = true;
                    }
                }
                if assigned_any {
                    next_signaling_group = next_signaling_group.saturating_add(1);
                }
            }
            SignalingTransportKind::MemberRelay => {
                any_member_signaling = true;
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
    // Signaling-only member relay must never silently enable member DataRelay.
    let _ = any_member_signaling;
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
                side_channel_breaker: Arc::new(SideChannelCircuitBreaker::default()),
                observed_external_addrs: Arc::new(RwLock::new(Vec::new())),
                on_resealed_broadcast: std::sync::Mutex::new(None),
                last_metered_state: std::sync::atomic::AtomicBool::new(initial_metered),
                pending_generation_mismatch: std::sync::atomic::AtomicBool::new(
                    generation_mismatch,
                ),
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

    pub(crate) fn observed_external_addrs(&self) -> Vec<SocketAddr> {
        self.observed_external_addrs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Runs the active ordered observation rules (encrypted HTTPS HTTP/1.1 on the
    /// shared TCP listener port when available, or HTTP/3 otherwise) when any
    /// `HttpsObserve` rule is enabled, caching verified external addresses for
    /// side-channel punch replies and returning samples for `netcheck`.
    pub(crate) async fn run_policy_https_observation(
        &self,
        shared_tcp_bind: Option<SocketAddr>,
    ) -> Vec<ObservedExternalAddr> {
        let (policy, _) = self.current_policy_and_signed().await;
        let rules = materialize_observation_rules(&policy);
        if !rules
            .iter()
            .any(|r| r.enabled && r.kind == ObservationTransportKind::HttpsObserve)
        {
            return Vec::new();
        }
        let mut cfg = OrderedObservationConfig::default();
        if let Some(bind) = shared_tcp_bind.filter(|addr| addr.port() != 0) {
            cfg.local_bind = Some(bind);
            // Reuse the active TCP listener port via SO_REUSEADDR/SO_REUSEPORT
            // so the observed NAT mapping matches our real TCP punch socket.
            cfg.use_udp_http3 = false;
            cfg.family = if bind.is_ipv6() {
                crate::https_observation::ObservationAddressFamily::Ipv6
            } else {
                crate::https_observation::ObservationAddressFamily::Ipv4
            };
        }
        match run_ordered_observation(&rules, &cfg).await {
            Ok(outcome) => {
                // Only cache observed external addresses for holepunching when the
                // observation socket explicitly shared a bound local port; never
                // pollute `observed_external_addrs` with ephemeral `0.0.0.0:0` ports
                // (decision B9).
                if cfg.local_bind.is_some_and(|bind| bind.port() != 0) {
                    let mut addrs: Vec<SocketAddr> =
                        outcome.samples.iter().map(|s| s.observed_addr).collect();
                    addrs.dedup();
                    if !addrs.is_empty() {
                        *self
                            .observed_external_addrs
                            .write()
                            .unwrap_or_else(|e| e.into_inner()) = addrs;
                    }
                }
                outcome.samples
            }
            Err(err) => {
                tracing::debug!(%err, "ordered HTTPS observation did not complete");
                Vec::new()
            }
        }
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

    /// Starts or hot-updates the single-resident [`OrderedContactListener`] for
    /// backup MQTT / IRC side-channel signaling when admission credentials are
    /// available and either a signed policy is active or bundled official
    /// defaults are in use.
    pub(crate) async fn reconcile_side_channel_listener(
        &self,
        node: &NativeNetwork,
        resources: &Arc<ResourceEndpoint>,
    ) {
        let Some((scope, secret)) = node.current_admission_scope_and_secret() else {
            return;
        };
        let (policy, signed) = self.current_policy_and_signed().await;
        let base_cfg = match node.resource_configuration() {
            Ok(c) => c,
            Err(_) => return,
        };
        let should_run = signed.is_some() || config_uses_official_bundled_relay(&base_cfg);
        if !should_run {
            resources.config().live_override.set_side_channel_dialer(None);
            return;
        }
        let rules = materialize_signaling_rules(&policy);
        let custom_nodes = policy.custom_nodes.clone();
        if resolve_side_channel_rules(&rules, &custom_nodes).is_empty() {
            resources.config().live_override.set_side_channel_dialer(None);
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
        let obs_addrs_dial = Arc::clone(&self.observed_external_addrs);
        let side_dialer: SideChannelDialer = Arc::new(move |peer_ep: EndpointId, budget: Duration| {
            let rules = dial_rules.clone();
            let custom_nodes = dial_custom_nodes.clone();
            let key = dial_key.clone();
            let breaker = Arc::clone(&dial_breaker);
            let weak_res = dial_resources.clone();
            let obs_addrs_dial = Arc::clone(&obs_addrs_dial);
            Box::pin(async move {
                let res = weak_res
                    .upgrade()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "endpoint closed"))?;
                let target_node = NodeId::from_bytes(*peer_ep.as_bytes());
                let local_addr = res.endpoint().addr();
                drop(res);
                let mut direct_addrs: Vec<SocketAddr> = local_addr.ip_addrs().copied().collect();
                let extra_obs = obs_addrs_dial
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                for obs in extra_obs {
                    if !direct_addrs.contains(&obs) {
                        direct_addrs.push(obs);
                    }
                }
                direct_addrs.truncate(16);
                let relay_urls: Vec<String> = local_addr
                    .relay_urls()
                    .map(|u| u.to_string())
                    .take(8)
                    .collect();
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let seq = SIDE_CHANNEL_QUERY_NONCE.fetch_add(1, Ordering::Relaxed);
                let mut nonce = [0u8; 16];
                nonce[..8].copy_from_slice(&now_ms.to_le_bytes());
                nonce[8..].copy_from_slice(&seq.to_le_bytes());
                let query = ContactPayload {
                    kind: ContactMessageKind::Query,
                    sender: local_node_id,
                    target: Some(target_node),
                    direct_addrs,
                    relay_urls,
                    nonce,
                    issued_at_ms: now_ms,
                    opaque_hint: Vec::new(),
                };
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

        let mut guard = self.contact_listener.lock().await;
        if let Some((bound_generation, existing)) = guard.as_ref() {
            if *bound_generation == current_generation {
                let _ = existing.update_rules(rules, custom_nodes).await;
                return;
            }
            // Secret generation rotated: shut down the old listener so revoked
            // SideChannelKey material is never retained.
            if let Some((_, old_control)) = guard.take() {
                old_control.shutdown().await;
            }
        }

        let mut listener_cfg = ContactListenerConfig::default();
        listener_cfg.target_node = Some(local_node_id);
        let handle = OrderedContactListener::spawn(rules, custom_nodes, key, listener_cfg);
        let (control, mut incoming_rx) = handle.split();
        let responder_control = control.clone();
        let weak_resources = Arc::downgrade(resources);
        let obs_addrs_reply = Arc::clone(&self.observed_external_addrs);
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
                let Ok(peer_id) = EndpointId::from_bytes(msg.payload.sender.as_bytes()) else {
                    continue;
                };
                let mut ep_addr = EndpointAddr::new(peer_id);
                for ip in &msg.payload.direct_addrs {
                    ep_addr.addrs.insert(TransportAddr::Ip(*ip));
                }
                for raw_relay in &msg.payload.relay_urls {
                    if let Ok(url) = raw_relay.parse::<RelayUrl>() {
                        ep_addr.addrs.insert(TransportAddr::Relay(url));
                    }
                }
                if !ep_addr.addrs.is_empty() {
                    resources_clone.contacts.add_endpoint_info(ep_addr);
                }
                if matches!(
                    msg.payload.kind,
                    ContactMessageKind::Query | ContactMessageKind::Offer
                ) {
                    let local_addr = resources_clone.endpoint().addr();
                    drop(resources_clone);
                    let mut direct_addrs: Vec<SocketAddr> =
                        local_addr.ip_addrs().copied().collect();
                    let extra_obs_reply = obs_addrs_reply
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    for obs in &extra_obs_reply {
                        if !direct_addrs.contains(obs) {
                            direct_addrs.push(*obs);
                        }
                    }
                    direct_addrs.truncate(16);
                    let relay_urls: Vec<String> = local_addr
                        .relay_urls()
                        .map(|u| u.to_string())
                        .take(8)
                        .collect();
                    let now_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let reply = ContactPayload {
                        kind: ContactMessageKind::Reply,
                        sender: local_node_id,
                        target: Some(msg.payload.sender),
                        direct_addrs,
                        relay_urls,
                        nonce: msg.payload.nonce,
                        issued_at_ms: now_ms,
                        opaque_hint: Vec::new(),
                    };
                    let _ = responder_control.publish_on_active(reply).await;
                }
            }
        });
        *guard = Some((current_generation, control));
    }

    pub(crate) async fn stop(&self, resources: &ResourceEndpoint) {
        *self
            .on_resealed_broadcast
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        resources.config().live_override.set_side_channel_dialer(None);
        if let Some((_, control)) = self.contact_listener.lock().await.take() {
            control.shutdown().await;
        }
    }

    pub(crate) async fn shutdown(&self) {
        *self
            .on_resealed_broadcast
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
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
        self.reconcile_side_channel_listener(node, resources).await;
        Ok(())
    }
}

fn normalize_stun_observer_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    let with_scheme = if let Some(rest) = trimmed.strip_prefix("stun://") {
        format!("stun://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("stun:") {
        format!("stun://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("STUN://") {
        format!("stun://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("STUN:") {
        format!("stun://{rest}")
    } else {
        format!("stun://{trimmed}")
    };
    if let Ok(parsed) = url::Url::parse(&with_scheme)
        && let Some(host) = parsed.host()
    {
        let port = parsed.port().unwrap_or(3478);
        return match host {
            url::Host::Ipv6(v6) => format!("stun://[{v6}]:{port}/"),
            url::Host::Ipv4(v4) => format!("stun://{v4}:{port}/"),
            url::Host::Domain(domain) => format!("stun://{domain}:{port}/"),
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

    // 1) Try standard full-size member policy sync stream first (decision 2A).
    if let Ok((control, attempt)) = resources
        .connect_control_attempt(EndpointAddr::new(peer), POLICY_SYNC_ALPN, class)
        .await
    {
        match exchange_policy_sync(
            &control,
            known_revision,
            push_offer.clone(),
            network_id,
            network_id.root,
            generation,
            &secret,
        )
        .await
        {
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
                let _ = attempt.failed(err.to_string());
                tracing::debug!(%err, "regular policy sync failed; falling back to rescue ALPN");
            }
        }
    }

    // 2) Fallback to bounded signaling-capable POLICY_RESCUE_ALPN.
    let Ok((control, attempt)) = resources
        .connect_control_attempt(EndpointAddr::new(peer), POLICY_RESCUE_ALPN, class)
        .await
    else {
        return Ok(false);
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
