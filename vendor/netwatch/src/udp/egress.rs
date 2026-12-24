//! Interface-pinned UDP egress, OS route verdicts, and per-interface MTU hints.

use std::{
    io,
    net::{IpAddr, SocketAddr},
    num::NonZeroU32,
};

use super::RouteQuery;
use crate::IpFamily;

/// Resolved OS UDP egress route metadata for a destination/source tuple.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UdpEgressRoute {
    /// OS-assigned egress interface index.
    pub interface_index: u32,
    /// Human-readable OS interface alias when available (e.g. Windows `"Ethernet 2"`).
    pub interface_alias: String,
    /// OS interface device name (e.g. Linux `"eth0"`, Windows `"ethernet_32768"`).
    pub interface_name: String,
    /// Source IP address selected by the OS for this route.
    pub source_ip: IpAddr,
}

/// Outcome of resolving the OS UDP egress route for a destination/source tuple.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UdpEgressVerdict {
    /// OS resolved a non-excluded egress route.
    Routed(UdpEgressRoute),
    /// The destination, source, or resolved egress interface is excluded.
    Excluded,
    /// Egress route could not be determined on this platform or for this tuple.
    Unknown,
}

#[cfg(windows)]
pub(super) fn decode_utf16_nul(v: &[u16]) -> String {
    String::from_utf16_lossy(&v[..v.iter().position(|&x| x == 0).unwrap_or(v.len())])
}

#[cfg(unix)]
pub(super) fn interface_name_from_index(index: u32) -> Option<String> {
    if index == 0 {
        return None;
    }
    let mut name = [0 as libc::c_char; libc::IF_NAMESIZE];
    // SAFETY: `name` is a writable buffer of size `IF_NAMESIZE` as required by `if_indextoname`.
    if unsafe { libc::if_indextoname(index, name.as_mut_ptr()) }.is_null() {
        return None;
    }
    // SAFETY: `if_indextoname` succeeded and wrote a NUL-terminated string into `name`.
    Some(
        unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }
            .to_string_lossy()
            .into_owned(),
    )
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn interface_index_from_name(c_name: &std::ffi::CStr) -> u32 {
    // SAFETY: `c_name` is a valid NUL-terminated C string.
    unsafe { libc::if_nametoindex(c_name.as_ptr()) }
}

#[cfg(windows)]
struct WindowsInterfaceMeta {
    luid: windows::Win32::NetworkManagement::Ndis::NET_LUID_LH,
    alias: String,
    name: String,
    description: Option<String>,
}

#[cfg(windows)]
fn resolve_windows_interface_meta(interface_index: u32) -> Option<WindowsInterfaceMeta> {
    use windows::Win32::NetworkManagement::{
        IpHelper::{
            ConvertInterfaceIndexToLuid, ConvertInterfaceLuidToAlias, ConvertInterfaceLuidToNameW,
            GetIfEntry2, MIB_IF_ROW2,
        },
        Ndis::NET_LUID_LH,
    };
    if interface_index == 0 {
        return None;
    }
    let mut luid = NET_LUID_LH::default();
    // SAFETY: `luid` is a valid stack out-parameter for `ConvertInterfaceIndexToLuid`.
    if unsafe { ConvertInterfaceIndexToLuid(interface_index, &mut luid) }.0 != 0 {
        return None;
    }

    let mut if_row = MIB_IF_ROW2::default();
    if_row.InterfaceLuid = luid;
    // SAFETY: `if_row` is initialized with `InterfaceLuid` and passed by mutable reference.
    let has_if_row = unsafe { GetIfEntry2(&mut if_row) }.0 == 0;

    let mut alias_buf = [0u16; 257];
    // SAFETY: `luid` and `alias_buf` are valid stack allocations for the duration of the call.
    let alias = if unsafe { ConvertInterfaceLuidToAlias(&luid, &mut alias_buf) }.0 == 0 {
        decode_utf16_nul(&alias_buf)
    } else if has_if_row {
        decode_utf16_nul(&if_row.Alias)
    } else {
        String::new()
    };

    let mut name_buf = [0u16; 257];
    // SAFETY: `luid` and `name_buf` are valid stack allocations for the duration of the call.
    let name = if unsafe { ConvertInterfaceLuidToNameW(&luid, &mut name_buf) }.0 == 0 {
        decode_utf16_nul(&name_buf)
    } else {
        String::new()
    };

    let description = if has_if_row {
        let desc = decode_utf16_nul(&if_row.Description);
        (!desc.is_empty()).then_some(desc)
    } else {
        None
    };

    Some(WindowsInterfaceMeta {
        luid,
        alias,
        name,
        description,
    })
}

/// Checks whether an interface matches either the runtime exclusion registry or
/// reserved MioCube virtual interface patterns across index, name, alias, and driver description.
pub(super) fn is_excluded_interface(
    interface_index: u32,
    name: Option<&str>,
    alias: Option<&str>,
    description: Option<&str>,
) -> bool {
    use crate::address_scope::{excluded_egress, is_excluded_virtual_interface_name};
    let name = name.filter(|s| !s.is_empty());
    let alias = alias.filter(|s| !s.is_empty());
    let description = description.filter(|s| !s.is_empty());
    let names = [name.unwrap_or(""), alias.unwrap_or("")];
    excluded_egress(interface_index, &names)
        || is_excluded_virtual_interface_name(name, alias, description)
}

pub(super) fn ensure_pinned_interface_allowed(
    interface_index: u32,
    interface_name: Option<&str>,
) -> io::Result<()> {
    let mut os_name = String::new();
    let mut os_alias = String::new();
    #[cfg(windows)]
    let mut os_desc: Option<String> = None;
    #[cfg(not(windows))]
    let os_desc: Option<String> = None;

    #[cfg(windows)]
    if let Some(meta) = resolve_windows_interface_meta(interface_index) {
        os_alias = meta.alias;
        os_name = meta.name;
        os_desc = meta.description;
    }
    #[cfg(unix)]
    if let Some(name) = interface_name_from_index(interface_index) {
        os_name = name;
    }

    if is_excluded_interface(
        interface_index,
        interface_name,
        Some(os_alias.as_str()),
        os_desc.as_deref(),
    ) || is_excluded_interface(
        interface_index,
        Some(os_name.as_str()),
        Some(os_alias.as_str()),
        os_desc.as_deref(),
    ) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "excluded virtual interface",
        ));
    }
    Ok(())
}

/// Pins `socket` egress to the requested OS interface and returns the resolved
/// non-zero interface index.
pub(super) fn apply_pinned_interface(
    socket: &socket2::Socket,
    network: IpFamily,
    interface_index: u32,
    interface_name: Option<&str>,
) -> io::Result<NonZeroU32> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Networking::WinSock::{
            IP_UNICAST_IF, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF, SOCKET, SOCKET_ERROR,
            WSAGetLastError, setsockopt,
        };
        let _ = interface_name;
        let Some(non_zero) = NonZeroU32::new(interface_index) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows interface pinning requires a non-zero interface index",
            ));
        };
        let raw = SOCKET(socket.as_raw_socket() as usize);
        match network {
            IpFamily::V4 => {
                // CRITICAL: Windows IPv4 IP_UNICAST_IF requires network byte order (big-endian).
                let opt = non_zero.get().to_be_bytes();
                // SAFETY: `raw` is an open Winsock UDP handle owned by `socket` and `opt` is a 4-byte buffer.
                let rc = unsafe { setsockopt(raw, IPPROTO_IP.0, IP_UNICAST_IF, Some(&opt)) };
                if rc == SOCKET_ERROR {
                    // SAFETY: `WSAGetLastError` reads thread-local Winsock error state after a failed call.
                    return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }.0));
                }
            }
            IpFamily::V6 => {
                // CRITICAL: Windows IPv6 IPV6_UNICAST_IF requires host byte order (native-endian).
                let opt = non_zero.get().to_ne_bytes();
                // SAFETY: `raw` is an open Winsock UDP handle owned by `socket` and `opt` is a 4-byte buffer.
                let rc = unsafe { setsockopt(raw, IPPROTO_IPV6.0, IPV6_UNICAST_IF, Some(&opt)) };
                if rc == SOCKET_ERROR {
                    // SAFETY: `WSAGetLastError` reads thread-local Winsock error state after a failed call.
                    return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }.0));
                }
                if !socket.only_v6().unwrap_or(true) {
                    let v4_opt = non_zero.get().to_be_bytes();
                    // SAFETY: `raw` is an open dual-stack Winsock UDP handle and `v4_opt` is a 4-byte buffer.
                    let _ = unsafe { setsockopt(raw, IPPROTO_IP.0, IP_UNICAST_IF, Some(&v4_opt)) };
                }
            }
        }
        Ok(non_zero)
    }
    #[cfg(target_vendor = "apple")]
    {
        use std::os::fd::AsRawFd;
        let _ = interface_name;
        let Some(non_zero) = NonZeroU32::new(interface_index) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Apple interface pinning requires a non-zero interface index",
            ));
        };
        const IP_BOUND_IF: libc::c_int = 25;
        const IPV6_BOUND_IF: libc::c_int = 125;
        let (level, optname) = match network {
            IpFamily::V4 => (libc::IPPROTO_IP, IP_BOUND_IF),
            IpFamily::V6 => (libc::IPPROTO_IPV6, IPV6_BOUND_IF),
        };
        let idx: libc::c_uint = non_zero.get();
        // SAFETY: `socket` owns an open fd and `idx` is a valid `c_uint` matching `optlen`.
        let rc = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                level,
                optname,
                (&idx as *const libc::c_uint).cast(),
                std::mem::size_of::<libc::c_uint>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            Ok(non_zero)
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd;
        let _ = network;
        let resolved_name;
        let name = match interface_name.filter(|s| !s.is_empty()) {
            Some(name) => name,
            None => {
                if interface_index == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Linux interface pinning requires a non-zero interface index or name",
                    ));
                }
                resolved_name = interface_name_from_index(interface_index).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("unknown interface index {interface_index}"),
                    )
                })?;
                resolved_name.as_str()
            }
        };
        let c_name = std::ffi::CString::new(name).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "interface name contains NUL byte",
            )
        })?;
        let live_idx = NonZeroU32::new(interface_index_from_name(&c_name)).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown interface name {name}"),
            )
        })?;
        ensure_pinned_interface_allowed(live_idx.get(), Some(name))?;
        let bytes = c_name.as_bytes_with_nul();
        // SAFETY: `socket` owns an open fd and `bytes` is a valid NUL-terminated buffer matching `optlen`.
        let rc = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_BINDTODEVICE,
                bytes.as_ptr().cast(),
                bytes.len() as libc::socklen_t,
            )
        };
        if rc == 0 {
            let final_idx = NonZeroU32::new(interface_index_from_name(&c_name)).unwrap_or(live_idx);
            if final_idx != live_idx {
                ensure_pinned_interface_allowed(final_idx.get(), Some(name))?;
            }
            Ok(final_idx)
        } else {
            let err = io::Error::last_os_error();
            if matches!(err.raw_os_error(), Some(libc::EPERM | libc::EACCES)) {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, err))
            } else {
                Err(err)
            }
        }
    }
    #[cfg(not(any(
        windows,
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
    )))]
    {
        let _ = (socket, network, interface_index, interface_name);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "interface pinning is not supported on this platform",
        ))
    }
}

/// Resolves the OS UDP egress route for `(dst, source)`, explicitly distinguishing
/// an excluded virtual destination/source/interface (`Excluded`) from an unavailable
/// route lookup (`Unknown`).
pub fn resolve_udp_egress_verdict(dst: SocketAddr, source: Option<IpAddr>) -> UdpEgressVerdict {
    use crate::address_scope::is_excluded_virtual_ip;
    let dst_ip = dst.ip().to_canonical();
    let source = source
        .map(|ip| ip.to_canonical())
        .filter(|ip| !ip.is_unspecified());
    if is_excluded_virtual_ip(dst_ip) || source.is_some_and(is_excluded_virtual_ip) {
        return UdpEgressVerdict::Excluded;
    }
    if source.is_some_and(|src| src.is_ipv4() != dst_ip.is_ipv4()) {
        return UdpEgressVerdict::Unknown;
    }
    #[cfg(any(target_os = "linux", windows))]
    {
        use std::net::{Ipv4Addr, Ipv6Addr};
        let local = match source {
            Some(src) => SocketAddr::new(src, 0),
            None if dst_ip.is_ipv4() => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            None => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        };
        let canonical_dst = SocketAddr::new(dst_ip, dst.port());
        let Ok((index, names, actual)) =
            super::udp_route(&mut RouteQuery::default(), local, canonical_dst, source)
        else {
            return UdpEgressVerdict::Unknown;
        };
        let actual = actual.to_canonical();
        #[cfg(windows)]
        let (interface_alias, interface_name) = names;
        #[cfg(target_os = "linux")]
        let (interface_name, interface_alias) = names;
        #[cfg(windows)]
        let description = resolve_windows_interface_meta(index).and_then(|meta| meta.description);
        #[cfg(not(windows))]
        let description: Option<String> = None;

        if is_excluded_virtual_ip(actual)
            || is_excluded_interface(
                index,
                Some(interface_name.as_str()),
                Some(interface_alias.as_str()),
                description.as_deref(),
            )
        {
            return UdpEgressVerdict::Excluded;
        }
        UdpEgressVerdict::Routed(UdpEgressRoute {
            interface_index: index,
            interface_alias,
            interface_name,
            source_ip: actual,
        })
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        UdpEgressVerdict::Unknown
    }
}

/// Resolves the OS UDP egress route for `(dst, source)`, returning `None` if
/// unavailable or if `dst`, `source`, or the resolved egress interface matches an
/// excluded virtual network.
pub fn resolve_udp_egress(dst: SocketAddr, source: Option<IpAddr>) -> Option<UdpEgressRoute> {
    match resolve_udp_egress_verdict(dst, source) {
        UdpEgressVerdict::Routed(route) => Some(route),
        UdpEgressVerdict::Excluded | UdpEgressVerdict::Unknown => None,
    }
}

pub(super) fn check_pinned_interface_allowed(
    query: &mut RouteQuery,
    pinned_idx: u32,
    local: SocketAddr,
    dst: SocketAddr,
    explicit: Option<IpAddr>,
) -> io::Result<()> {
    use crate::address_scope::{is_excluded_virtual_ip, virtual_network_exclusion_epoch};
    let denied = || {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "UDP route enters an excluded virtual network",
        )
    };
    if pinned_idx == 0 {
        return Err(denied());
    }
    let source = explicit
        .map(|ip| ip.to_canonical())
        .filter(|ip| !ip.is_unspecified())
        .or_else(|| (!local.ip().is_unspecified()).then(|| local.ip().to_canonical()));
    if is_excluded_virtual_ip(dst.ip())
        || is_excluded_virtual_ip(local.ip())
        || source.is_some_and(is_excluded_virtual_ip)
    {
        return Err(denied());
    }
    let epoch = virtual_network_exclusion_epoch();
    if let Some((cached_epoch, cached_idx, allowed)) = query.pinned_verdict
        && cached_epoch == epoch
        && cached_idx == pinned_idx
        && epoch == virtual_network_exclusion_epoch()
    {
        return if allowed { Ok(()) } else { Err(denied()) };
    }
    let allowed = ensure_pinned_interface_allowed(pinned_idx, None).is_ok()
        && epoch == virtual_network_exclusion_epoch();
    if epoch == virtual_network_exclusion_epoch() {
        query.pinned_verdict = Some((epoch, pinned_idx, allowed));
    }
    if allowed { Ok(()) } else { Err(denied()) }
}

/// Best-effort local UDP payload capacity (`interface_mtu - IP/UDP headers`) for
/// a specific OS interface index.
///
/// Returns `None` if `interface_index == 0`, the interface matches an excluded virtual
/// interface, or the platform/interface MTU cannot be determined.
pub fn egress_udp_payload_cap_for_interface(interface_index: u32, is_ipv6: bool) -> Option<u16> {
    if interface_index == 0 || crate::address_scope::excluded_egress(interface_index, &[]) {
        return None;
    }
    let header_overhead: u32 = if is_ipv6 { 48 } else { 28 };
    let mtu = interface_mtu_by_index(interface_index, is_ipv6)?;
    if !(576..=65_535).contains(&mtu) {
        return None;
    }
    u16::try_from(mtu.saturating_sub(header_overhead)).ok()
}

#[cfg(target_os = "linux")]
fn interface_mtu_by_index(interface_index: u32, _is_ipv6: bool) -> Option<u32> {
    let name = interface_name_from_index(interface_index)?;
    if is_excluded_interface(interface_index, Some(name.as_str()), None, None) {
        return None;
    }
    let raw = std::fs::read_to_string(format!("/sys/class/net/{name}/mtu")).ok()?;
    raw.trim().parse::<u32>().ok()
}

#[cfg(windows)]
fn interface_mtu_by_index(interface_index: u32, is_ipv6: bool) -> Option<u32> {
    use windows::Win32::{
        NetworkManagement::IpHelper::{
            GetIpInterfaceEntry, InitializeIpInterfaceEntry, MIB_IPINTERFACE_ROW,
        },
        Networking::WinSock::{AF_INET, AF_INET6},
    };
    let meta = resolve_windows_interface_meta(interface_index)?;
    if is_excluded_interface(
        interface_index,
        Some(meta.name.as_str()),
        Some(meta.alias.as_str()),
        meta.description.as_deref(),
    ) {
        return None;
    }
    let mut iface = MIB_IPINTERFACE_ROW::default();
    // SAFETY: `iface` is a valid stack allocation initialized by `InitializeIpInterfaceEntry`.
    unsafe {
        InitializeIpInterfaceEntry(&mut iface);
        iface.Family = if is_ipv6 { AF_INET6 } else { AF_INET };
    }
    iface.InterfaceLuid = meta.luid;
    // SAFETY: `iface` has valid `Family` and `InterfaceLuid` fields for `GetIpInterfaceEntry`.
    if unsafe { GetIpInterfaceEntry(&mut iface) }.0 != 0 {
        return None;
    }
    Some(iface.NlMtu)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn interface_mtu_by_index(_interface_index: u32, _is_ipv6: bool) -> Option<u32> {
    None
}
