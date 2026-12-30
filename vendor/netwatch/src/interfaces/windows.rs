use std::io;

use n0_error::{e, stack_error};
use tracing::warn;
use windows::Win32::{
    NetworkManagement::{
        IpHelper::{
            ConvertInterfaceLuidToAlias, FreeMibTable, GetIfEntry2, GetIpForwardTable2,
            GetIpInterfaceEntry, IF_TYPE_SOFTWARE_LOOPBACK, InitializeIpInterfaceEntry,
            MIB_IF_ROW2, MIB_IPFORWARD_ROW2, MIB_IPFORWARD_TABLE2, MIB_IPINTERFACE_ROW,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC},
};

use super::DefaultRouteDetails;
use super::netdev_impl::WindowsDefaultRouteCandidate;
pub(super) use super::netdev_impl::{get_state, home_router};

#[stack_error(derive, add_meta, std_sources, from_sources)]
#[non_exhaustive]
pub enum Error {
    #[error("IO")]
    Io { source: io::Error },
    #[error("no route found")]
    NoRoute {},
}

struct MibForwardTableGuard(*mut MIB_IPFORWARD_TABLE2);

impl Drop for MibForwardTableGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                FreeMibTable(self.0.cast());
            }
        }
    }
}

fn decode_utf16_nul(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

fn collect_default_route_candidates() -> Result<Vec<WindowsDefaultRouteCandidate>, Error> {
    let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
    let status = unsafe { GetIpForwardTable2(AF_UNSPEC, &mut table) };
    if status.0 != 0 {
        return Err(e!(Error::Io, io::Error::from_raw_os_error(status.0 as i32)));
    }
    if table.is_null() {
        return Err(e!(Error::NoRoute));
    }
    let _guard = MibForwardTableGuard(table);

    let num_entries = unsafe { (*table).NumEntries } as usize;
    let rows: &[MIB_IPFORWARD_ROW2] = if num_entries == 0 {
        &[]
    } else {
        unsafe {
            let first = std::ptr::addr_of!((*table).Table).cast::<MIB_IPFORWARD_ROW2>();
            std::slice::from_raw_parts(first, num_entries)
        }
    };

    let mut candidates = Vec::new();
    for row in rows {
        if row.DestinationPrefix.PrefixLength != 0 {
            continue;
        }
        let family = unsafe { row.DestinationPrefix.Prefix.si_family };
        if family != AF_INET && family != AF_INET6 {
            continue;
        }

        let mut iface_row = MIB_IPINTERFACE_ROW::default();
        unsafe {
            InitializeIpInterfaceEntry(&mut iface_row);
            iface_row.Family = family;
        }
        iface_row.InterfaceLuid = row.InterfaceLuid;
        if unsafe { GetIpInterfaceEntry(&mut iface_row) }.0 != 0 {
            continue;
        }

        let mut if_row = MIB_IF_ROW2::default();
        if_row.InterfaceLuid = row.InterfaceLuid;
        let has_if_row = unsafe { GetIfEntry2(&mut if_row) }.0 == 0;
        if has_if_row && if_row.Type == IF_TYPE_SOFTWARE_LOOPBACK {
            continue;
        }

        let interface_index = if row.InterfaceIndex != 0 {
            row.InterfaceIndex
        } else {
            iface_row.InterfaceIndex
        };
        if interface_index == 0 {
            continue;
        }

        let mut alias_buf = [0u16; 257];
        let alias =
            if unsafe { ConvertInterfaceLuidToAlias(&row.InterfaceLuid, &mut alias_buf) }.0 == 0 {
                decode_utf16_nul(&alias_buf)
            } else if has_if_row {
                decode_utf16_nul(&if_row.Alias)
            } else {
                String::new()
            };

        if alias.to_ascii_lowercase().contains("loopback") {
            continue;
        }

        let description = if has_if_row {
            let desc = decode_utf16_nul(&if_row.Description);
            (!desc.is_empty()).then_some(desc)
        } else {
            None
        };

        if super::is_excluded_virtual_interface_name(
            None,
            (!alias.is_empty()).then_some(alias.as_str()),
            description.as_deref(),
        ) || crate::address_scope::excluded_egress(interface_index, &[&alias])
        {
            continue;
        }

        let is_active = iface_row.Connected && (!has_if_row || if_row.OperStatus == IfOperStatusUp);
        let effective_metric = iface_row.Metric.saturating_add(row.Metric);

        candidates.push(WindowsDefaultRouteCandidate {
            interface_index,
            is_ipv4: family == AF_INET,
            is_active,
            effective_metric,
        });
    }

    Ok(candidates)
}

pub(super) async fn default_route_candidates() -> Vec<WindowsDefaultRouteCandidate> {
    match tokio::task::spawn_blocking(collect_default_route_candidates).await {
        Ok(Ok(candidates)) => candidates,
        Ok(Err(err)) => {
            warn!("failed to retrieve default route candidates: {:#?}", err);
            Vec::new()
        }
        Err(err) => {
            warn!("default route candidate task panicked: {:#?}", err);
            Vec::new()
        }
    }
}

fn get_default_route() -> Result<DefaultRouteDetails, Error> {
    let candidates = collect_default_route_candidates()?;
    let interfaces: Vec<super::Interface> = netdev::interface::get_interfaces()
        .into_iter()
        .map(super::netdev_impl::to_interface)
        .collect();
    super::netdev_impl::select_windows_default_route_interface(&interfaces, &candidates)
        .map(|interface_name| DefaultRouteDetails { interface_name })
        .ok_or_else(|| e!(Error::NoRoute))
}

pub async fn default_route() -> Option<DefaultRouteDetails> {
    match tokio::task::spawn_blocking(get_default_route).await {
        Ok(Ok(route)) => Some(route),
        Ok(Err(err)) => {
            warn!("failed to retrieve default route: {:#?}", err);
            None
        }
        Err(err) => {
            warn!("default route task panicked: {:#?}", err);
            None
        }
    }
}
