//! MioCube's IPv6 multicast membership reconciliation.

use super::MDNS_IPV6;
use std::sync::RwLock;
use tokio::net::UdpSocket;

#[derive(Debug, Default)]
pub(super) struct Ipv6Interfaces(RwLock<Memberships>);

#[derive(Debug, Default)]
struct Memberships {
    joined: Vec<u32>,
    // None selects default-interface egress. After the first snapshot,
    // send only on desired links with a confirmed membership.
    active: Option<Vec<u32>>,
}

impl Ipv6Interfaces {
    pub(super) fn new(default_joined: bool) -> Self {
        Self(RwLock::new(Memberships {
            joined: if default_joined { vec![0] } else { Vec::new() },
            active: None,
        }))
    }

    pub(super) fn configure(&self, socket: Option<&UdpSocket>, desired: &[u32]) {
        let mut memberships = self.0.write().unwrap();
        let active = match socket {
            Some(socket) => {
                reconcile_ipv6_interfaces(&mut memberships.joined, desired, |index, action| {
                    let result = match action {
                        MembershipChange::Join => socket.join_multicast_v6(&MDNS_IPV6, index),
                        MembershipChange::Leave => socket.leave_multicast_v6(&MDNS_IPV6, index),
                    };
                    if let Err(error) = &result {
                        tracing::debug!(
                            index,
                            ?action,
                            "IPv6 multicast membership update failed: {error}"
                        );
                    }
                    result
                })
            }
            None => Vec::new(),
        };
        memberships.active = Some(active);
    }

    pub(super) fn active_indexes(&self) -> Option<Vec<u32>> {
        self.0.read().unwrap().active.clone()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MembershipChange {
    Join,
    Leave,
}

fn reconcile_ipv6_interfaces(
    joined: &mut Vec<u32>,
    desired: &[u32],
    mut update: impl FnMut(u32, MembershipChange) -> std::io::Result<()>,
) -> Vec<u32> {
    // Index 0 selects a default link, not a particular interface. Retire
    // that membership before adding named links, so a later retry with
    // index 0 cannot remove one of the new memberships instead.
    if joined.contains(&0) && !desired.contains(&0) {
        match update(0, MembershipChange::Leave) {
            Ok(()) => {}
            Err(error) if membership_already_absent(&error) => {}
            Err(_) => return Vec::new(),
        }
        joined.retain(|&index| index != 0);
    }
    joined.retain(|index| {
        if desired.contains(index) {
            return true;
        }
        match update(*index, MembershipChange::Leave) {
            Ok(()) => false,
            Err(error) => !membership_already_absent(&error),
        }
    });
    let mut active = Vec::new();
    for &index in desired {
        if active.contains(&index) {
            continue;
        }
        if !joined.contains(&index) {
            match update(index, MembershipChange::Join) {
                Ok(()) => joined.push(index),
                // The socket already holds this membership.
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => joined.push(index),
                Err(error) => {
                    // When membership capacity is full, a newly active interface
                    // must be able to replace a lower-priority retained link.
                    if membership_capacity_exhausted(&error) {
                        let lower = joined.iter().copied().rev().find(|old| {
                            desired.iter().position(|wanted| wanted == old)
                                > desired.iter().position(|wanted| *wanted == index)
                        });
                        if let Some(old) = lower {
                            if update(old, MembershipChange::Leave).is_ok() {
                                joined.retain(|value| *value != old);
                                if update(index, MembershipChange::Join).is_ok() {
                                    joined.push(index);
                                }
                            }
                        }
                    }
                }
            }
        }
        if joined.contains(&index) {
            active.push(index);
        }
    }
    active
}

fn membership_capacity_exhausted(error: &std::io::Error) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const NO_BUFFER_SPACE: i32 = 105;
    #[cfg(windows)]
    const NO_BUFFER_SPACE: i32 = 10055;
    #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
    const NO_BUFFER_SPACE: i32 = 55;
    error.raw_os_error() == Some(NO_BUFFER_SPACE)
}

fn membership_already_absent(error: &std::io::Error) -> bool {
    if matches!(
        error.kind(),
        std::io::ErrorKind::AddrNotAvailable | std::io::ErrorKind::NotFound
    ) {
        return true;
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // Linux/Android ENODEV: the interface disappeared before retirement.
        const ENODEV: i32 = 19;
        if error.raw_os_error() == Some(ENODEV) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_empty_ipv6_snapshot_stays_configured() {
        let interfaces = Ipv6Interfaces::default();
        assert_eq!(interfaces.active_indexes(), None);
        interfaces.configure(None, &[]);
        assert_eq!(interfaces.active_indexes(), Some(vec![]));
    }

    #[test]
    fn first_explicit_snapshot_retires_the_default_membership() {
        let interfaces = Ipv6Interfaces::new(true);
        assert_eq!(interfaces.active_indexes(), None);
        let joined = &mut interfaces.0.write().unwrap().joined;
        let mut calls = Vec::new();

        let active = reconcile_ipv6_interfaces(joined, &[2], |index, action| {
            calls.push((index, action));
            Err(std::io::ErrorKind::Interrupted.into())
        });
        assert!(active.is_empty());
        assert_eq!(joined.as_slice(), [0]);

        let active = reconcile_ipv6_interfaces(joined, &[2], |index, action| {
            calls.push((index, action));
            Ok(())
        });
        assert_eq!(active, [2]);
        assert_eq!(joined.as_slice(), [2]);
        assert_eq!(
            calls,
            [
                (0, MembershipChange::Leave),
                (0, MembershipChange::Leave),
                (2, MembershipChange::Join)
            ]
        );
    }

    #[test]
    fn first_empty_snapshot_retires_the_default_membership() {
        let interfaces = Ipv6Interfaces::new(true);
        let joined = &mut interfaces.0.write().unwrap().joined;
        let mut calls = Vec::new();
        let active = reconcile_ipv6_interfaces(joined, &[], |index, action| {
            calls.push((index, action));
            Ok(())
        });
        assert!(active.is_empty());
        assert!(joined.is_empty());
        assert_eq!(calls, [(0, MembershipChange::Leave)]);
    }

    #[test]
    fn active_ipv6_link_replaces_lower_priority_membership_when_full() {
        let mut joined = vec![2];
        let mut kernel = vec![2];
        let active =
            reconcile_ipv6_interfaces(&mut joined, &[9, 2], |index, action| match action {
                MembershipChange::Join if !kernel.is_empty() => {
                    #[cfg(any(target_os = "linux", target_os = "android"))]
                    let code = 105;
                    #[cfg(windows)]
                    let code = 10055;
                    #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
                    let code = 55;
                    Err(std::io::Error::from_raw_os_error(code))
                }
                MembershipChange::Join => {
                    kernel.push(index);
                    Ok(())
                }
                MembershipChange::Leave => {
                    kernel.retain(|old| *old != index);
                    Ok(())
                }
            });
        assert_eq!(active, [9]);
        assert_eq!(joined, [9]);
        assert_eq!(kernel, [9]);
    }

    #[test]
    fn unchanged_ipv6_snapshot_retries_failed_joins_without_rejoining_successes() {
        let mut joined = Vec::new();
        let mut calls = Vec::new();
        let first = reconcile_ipv6_interfaces(&mut joined, &[2, 3], |index, action| {
            calls.push((index, action));
            if index == 3 {
                Err(std::io::ErrorKind::NetworkUnreachable.into())
            } else {
                Ok(())
            }
        });
        assert_eq!(first, [2]);
        assert_eq!(joined, [2]);
        let next = reconcile_ipv6_interfaces(&mut joined, &[2, 3], |index, action| {
            calls.push((index, action));
            Ok(())
        });
        assert_eq!(next, [2, 3]);
        assert_eq!(joined, [2, 3]);
        assert_eq!(
            calls,
            [
                (2, MembershipChange::Join),
                (3, MembershipChange::Join),
                (3, MembershipChange::Join)
            ]
        );
    }

    #[test]
    fn failed_ipv6_leave_stops_sending_and_retries_on_the_next_snapshot() {
        let mut joined = vec![2, 3];
        let mut calls = Vec::new();
        let active = reconcile_ipv6_interfaces(&mut joined, &[3, 4], |index, action| {
            calls.push((index, action));
            if action == MembershipChange::Leave {
                Err(std::io::ErrorKind::Interrupted.into())
            } else {
                Ok(())
            }
        });
        assert_eq!(active, [3, 4]);
        assert_eq!(joined, [2, 3, 4]);
        let active = reconcile_ipv6_interfaces(&mut joined, &[3, 4], |index, action| {
            calls.push((index, action));
            Ok(())
        });
        assert_eq!(active, [3, 4]);
        assert_eq!(joined, [3, 4]);
        assert_eq!(
            calls,
            [
                (2, MembershipChange::Leave),
                (4, MembershipChange::Join),
                (2, MembershipChange::Leave)
            ]
        );
    }

    #[test]
    fn default_ipv6_membership_already_joined_is_active_and_not_joined_twice() {
        let mut joined = Vec::new();
        let active = reconcile_ipv6_interfaces(&mut joined, &[2], |index, action| {
            assert_eq!((index, action), (2, MembershipChange::Join));
            Err(std::io::ErrorKind::AddrInUse.into())
        });
        assert_eq!(active, [2]);
        assert_eq!(joined, [2]);
        let active = reconcile_ipv6_interfaces(&mut joined, &[2], |_, _| {
            panic!("successful default membership must not be joined again")
        });
        assert_eq!(active, [2]);
    }

    #[test]
    fn absent_ipv6_membership_retires_and_reused_index_joins_again() {
        let mut errors = vec![
            std::io::Error::from(std::io::ErrorKind::AddrNotAvailable),
            std::io::Error::from(std::io::ErrorKind::NotFound),
        ];
        #[cfg(any(target_os = "linux", target_os = "android"))]
        errors.push(std::io::Error::from_raw_os_error(19));
        for error in errors {
            let mut joined = vec![2];
            let mut failure = Some(error);
            let active = reconcile_ipv6_interfaces(&mut joined, &[], |_, action| {
                assert_eq!(action, MembershipChange::Leave);
                Err(failure.take().unwrap())
            });
            assert!(active.is_empty());
            assert!(joined.is_empty());
            let mut joins = 0;
            let active = reconcile_ipv6_interfaces(&mut joined, &[2], |index, action| {
                assert_eq!((index, action), (2, MembershipChange::Join));
                joins += 1;
                Ok(())
            });
            assert_eq!(active, [2]);
            assert_eq!(joins, 1);
        }
    }
}
