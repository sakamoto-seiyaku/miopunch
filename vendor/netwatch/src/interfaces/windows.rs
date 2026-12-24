use std::io;

use n0_error::{e, stack_error};
use tracing::warn;
use windows::Win32::{
    NetworkManagement::{
        IpHelper::{
            ConvertInterfaceLuidToAlias, ConvertInterfaceLuidToNameW, FreeMibTable, GetIfEntry2,
            GetIpForwardTable2, GetIpInterfaceEntry, IF_TYPE_SOFTWARE_LOOPBACK,
            InitializeIpInterfaceEntry, MIB_IF_ROW2, MIB_IPFORWARD_ROW2, MIB_IPFORWARD_TABLE2,
            MIB_IPINTERFACE_ROW,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC},
};

use super::DefaultRouteDetails;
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct DefaultRouteCandidate {
    is_active: bool,
    effective_metric: u32,
    is_ipv4: bool,
    interface_index: u32,
    interface_name: String,
}

fn select_best_default_route(
    candidates: impl IntoIterator<Item = DefaultRouteCandidate>,
) -> Option<DefaultRouteDetails> {
    candidates
        .into_iter()
        .min_by_key(|c| {
            (
                u8::from(!c.is_active),
                c.effective_metric,
                u8::from(!c.is_ipv4),
                c.interface_index,
            )
        })
        .map(|best| DefaultRouteDetails {
            interface_name: best.interface_name,
        })
}

fn get_default_route() -> Result<DefaultRouteDetails, Error> {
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

        let mut alias_buf = [0u16; 257];
        let alias =
            if unsafe { ConvertInterfaceLuidToAlias(&row.InterfaceLuid, &mut alias_buf) }.0 == 0 {
                decode_utf16_nul(&alias_buf)
            } else if has_if_row {
                decode_utf16_nul(&if_row.Alias)
            } else {
                String::new()
            };

        let mut name_buf = [0u16; 257];
        let name =
            if unsafe { ConvertInterfaceLuidToNameW(&row.InterfaceLuid, &mut name_buf) }.0 == 0 {
                decode_utf16_nul(&name_buf)
            } else {
                String::new()
            };

        if name.to_ascii_lowercase().starts_with("loopback")
            || alias.to_ascii_lowercase().contains("loopback")
        {
            continue;
        }

        let description = if has_if_row {
            let desc = decode_utf16_nul(&if_row.Description);
            (!desc.is_empty()).then_some(desc)
        } else {
            None
        };

        let interface_index = if row.InterfaceIndex != 0 {
            row.InterfaceIndex
        } else {
            iface_row.InterfaceIndex
        };

        if super::is_excluded_virtual_interface_name(
            (!name.is_empty()).then_some(name.as_str()),
            (!alias.is_empty()).then_some(alias.as_str()),
            description.as_deref(),
        ) || crate::address_scope::excluded_egress(interface_index, &[&name, &alias])
        {
            continue;
        }

        // `netdev` populates `Interface.friendly_name` from Windows adapter `FriendlyName`
        // (the interface alias) and `Interface.name` from the adapter GUID. Returning the alias
        // (falling back to the NDIS name) matches `is_default_route_match`.
        let interface_name = if !alias.is_empty() { alias } else { name };
        if interface_name.is_empty() {
            continue;
        }

        let is_active = iface_row.Connected && (!has_if_row || if_row.OperStatus == IfOperStatusUp);
        let effective_metric = iface_row.Metric.saturating_add(row.Metric);

        candidates.push(DefaultRouteCandidate {
            is_active,
            effective_metric,
            is_ipv4: family == AF_INET,
            interface_index,
            interface_name,
        });
    }

    select_best_default_route(candidates).ok_or_else(|| e!(Error::NoRoute))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_best_default_route_prefers_active_then_lowest_metric_then_ipv4() {
        let chosen = select_best_default_route([
            DefaultRouteCandidate {
                is_active: false,
                effective_metric: 5,
                is_ipv4: true,
                interface_index: 2,
                interface_name: "Disconnected".into(),
            },
            DefaultRouteCandidate {
                is_active: true,
                effective_metric: 25,
                is_ipv4: false,
                interface_index: 4,
                interface_name: "Ethernet IPv6".into(),
            },
            DefaultRouteCandidate {
                is_active: true,
                effective_metric: 25,
                is_ipv4: true,
                interface_index: 5,
                interface_name: "vEthernet (bridge)".into(),
            },
            DefaultRouteCandidate {
                is_active: true,
                effective_metric: 50,
                is_ipv4: true,
                interface_index: 3,
                interface_name: "Wi-Fi".into(),
            },
        ])
        .expect("should pick an active route");
        assert_eq!(chosen.interface_name, "vEthernet (bridge)");
    }
}
