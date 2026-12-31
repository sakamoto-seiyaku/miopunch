//! n0's (<https://n0.computer>) NAT Traversal protocol implementation.

use alloc::vec::Vec;
use core::{
    fmt::Display,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use tracing::{debug, trace};

use crate::{
    FourTuple, FxHashMap, FxHashSet, Side, VarInt,
    connection::spaces::PendingReachOutFrames,
    frame::{AddAddress, ReachOut, RemoveAddress},
    hash_map::Entry,
};

/// Maximum number of times we send a NAT probe to the same remote address in a round.
///
/// This is a trade-off between several factors:
/// - Probe packets could be lost. This allows recovery.
/// - We may need two probes to reach the NAT firewall to get through.
/// - We may be sending probes to innocent bystanders on the internet.
/// - A round never "finishes": probing of remotes only stops when:
///   1. A new round is started.
///   2. A probe was successful.
///   3. This number of attempts is exhausted.
///
/// See [`State::retry_delay`] for the capped exponential backoff used. With this we send
/// probes for up to 4s by default.
pub(crate) const MAX_NAT_PROBE_ATTEMPTS: u8 = 9;

/// An IP & port.
///
/// Invariant: This value should always be in the ip family that the local
/// socket operates in.
/// E.g. if the local socket is ipv4, then all `IpPort`s should only have
/// IPv4 addresses, and if the socket supports ipv6, then all `IpPort`s
/// should be IPv6 addresses or IPv6-mapped IPv4 addresses.
///
/// See also [`map_to_local_socket_family`], which powers this conversion.
type IpPort = (IpAddr, u16);

/// An IP & port in canonical form.
///
/// Avoids using ipv6-mapped ipv4 addresses.
/// This is the primary type used to send ip addresses around remotely
/// and the primary type used to canonicalize received addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct CanonicalIpPort {
    canonical_ip: IpAddr,
    port: u16,
}

impl CanonicalIpPort {
    pub(crate) fn ip(&self) -> IpAddr {
        self.canonical_ip
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    /// Converts this into a local-socket-family-mapped IP & port.
    ///
    /// Instead of using ipv4 and ipv6 addresses, this tries to match `ipv6`, which
    /// should indicate whether the local socket supports ipv6 or not.
    ///
    /// If ipv6 is supported, all ipv4 addresses are mapped using ipv6-mapped ipv4
    /// addresses.
    /// If ipv6 is not supported, then this returns `None` for ipv6 addresses.
    ///
    /// See also [`map_to_local_socket_family`].
    pub(crate) fn as_local_socket_family(&self, ipv6: bool) -> Option<IpPort> {
        Some((
            map_to_local_socket_family(self.canonical_ip, ipv6)?,
            self.port,
        ))
    }

    /// Returns this address as-is with the canonical IP used in a `SocketAddr`.
    pub(crate) fn as_canonical_addr(&self) -> SocketAddr {
        SocketAddr::new(self.canonical_ip, self.port)
    }
}

impl Display for CanonicalIpPort {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.as_canonical_addr().fmt(f)
    }
}

impl From<SocketAddr> for CanonicalIpPort {
    fn from(addr: SocketAddr) -> Self {
        Self {
            canonical_ip: addr.ip().to_canonical(),
            port: addr.port(),
        }
    }
}

impl From<IpPort> for CanonicalIpPort {
    fn from((ip, port): IpPort) -> Self {
        Self {
            canonical_ip: ip.to_canonical(),
            port,
        }
    }
}

/// Errors that the nat traversal state might encounter.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// An endpoint (local or remote) tried to add too many addresses to their advertised set
    #[error("Tried to add too many addresses to their advertised set")]
    TooManyAddresses,
    /// The operation is not allowed for this endpoint's connection side
    #[error("Not allowed for this endpoint's connection side")]
    WrongConnectionSide,
    /// The extension was not negotiated
    #[error("n0's nat traversal was not negotiated")]
    ExtensionNotNegotiated,
    /// Not enough addresses to complete the operation
    #[error("Not enough addresses")]
    NotEnoughAddresses,
    /// Nat traversal attempt failed due to a multipath error
    #[error("Failed to establish paths {0}")]
    Multipath(super::PathError),
    /// Attempted to initiate NAT traversal on a closed, or closing connection.
    #[error("The connection is already closed")]
    Closed,
}

/// Event emitted when authenticated traversal frames add or remove peer addresses.
#[derive(Debug, Clone)]
pub enum Event {
    /// An ADD_ADDRESS or a new REACH_OUT address was accepted.
    AddressAdded(SocketAddr),
    /// A REMOVE_ADDRESS frame was received.
    AddressRemoved(SocketAddr),
}

/// State kept for n0's nat traversal
#[derive(Debug, Default)]
pub(crate) enum State {
    #[default]
    NotNegotiated,
    ClientSide(ClientState),
    ServerSide(ServerState),
}

impl State {
    pub(crate) fn new(max_remote_addresses: u8, max_local_addresses: u8, side: Side) -> Self {
        match side {
            Side::Client => Self::ClientSide(ClientState::new(
                max_remote_addresses.into(),
                max_local_addresses.into(),
            )),
            Side::Server => Self::ServerSide(ServerState::new(
                max_remote_addresses.into(),
                max_local_addresses.into(),
            )),
        }
    }

    pub(crate) fn is_negotiated(&self) -> bool {
        match self {
            Self::NotNegotiated => false,
            Self::ClientSide(_) | Self::ServerSide(_) => true,
        }
    }

    pub(crate) fn client_side(&self) -> Result<&ClientState, Error> {
        match self {
            Self::NotNegotiated => Err(Error::ExtensionNotNegotiated),
            Self::ClientSide(client_side) => Ok(client_side),
            Self::ServerSide(_) => Err(Error::WrongConnectionSide),
        }
    }

    pub(crate) fn client_side_mut(&mut self) -> Result<&mut ClientState, Error> {
        match self {
            Self::NotNegotiated => Err(Error::ExtensionNotNegotiated),
            Self::ClientSide(client_side) => Ok(client_side),
            Self::ServerSide(_) => Err(Error::WrongConnectionSide),
        }
    }

    pub(crate) fn server_side_mut(&mut self) -> Result<&mut ServerState, Error> {
        match self {
            Self::NotNegotiated => Err(Error::ExtensionNotNegotiated),
            Self::ClientSide(_) => Err(Error::WrongConnectionSide),
            Self::ServerSide(server_side) => Ok(server_side),
        }
    }

    /// Adds a local address to use for nat traversal.
    ///
    /// When this endpoint is the server within the connection, these addresses will be sent to the
    /// client in add address frames. For clients, these addresses will be sent in reach out frames
    /// when nat traversal attempts are initiated.
    ///
    /// If a frame should be sent, it is returned.
    pub(crate) fn add_local_address(
        &mut self,
        address: SocketAddr,
    ) -> Result<Option<AddAddress>, Error> {
        match self {
            Self::NotNegotiated => Err(Error::ExtensionNotNegotiated),
            Self::ClientSide(client_state) => {
                client_state.add_local_address(address)?;
                Ok(None)
            }
            Self::ServerSide(server_state) => server_state.add_local_address(address),
        }
    }

    /// Removes a local address from the advertised set for nat traversal.
    ///
    /// When this endpoint is the server, removed addresses must be reported with remove address
    /// frames. Clients will simply stop reporting these addresses in reach out frames.
    ///
    /// If a frame should be sent, it is returned.
    pub(crate) fn remove_local_address(
        &mut self,
        address: SocketAddr,
    ) -> Result<Option<RemoveAddress>, Error> {
        let address = IpPort::from((address.ip(), address.port()));
        match self {
            Self::NotNegotiated => Err(Error::ExtensionNotNegotiated),
            Self::ClientSide(client_state) => {
                client_state.remove_local_address(&address);
                Ok(None)
            }
            Self::ServerSide(server_state) => Ok(server_state.remove_local_address(&address)),
        }
    }

    pub(crate) fn get_local_nat_traversal_addresses(&self) -> Result<Vec<SocketAddr>, Error> {
        match self {
            Self::NotNegotiated => Err(Error::ExtensionNotNegotiated),
            Self::ClientSide(client_state) => Ok(client_state
                .local_addresses
                .iter()
                .map(CanonicalIpPort::as_canonical_addr)
                .collect()),
            Self::ServerSide(server_state) => Ok(server_state
                .local_addresses
                .keys()
                .map(CanonicalIpPort::as_canonical_addr)
                .collect()),
        }
    }

    pub(crate) fn local_address_limit(&self) -> Result<usize, Error> {
        match self {
            Self::ClientSide(state) => Ok(state.max_local_addresses),
            Self::ServerSide(state) => Ok(state.max_local_addresses),
            Self::NotNegotiated => Err(Error::ExtensionNotNegotiated),
        }
    }

    /// Returns the next ready probe's address.
    ///
    /// If this is actually sent you must call [`Self::mark_probe_sent`].
    pub(crate) fn next_probe_addr(&self, ipv4_paused: bool) -> Option<IpPort> {
        match self {
            Self::NotNegotiated => None,
            Self::ClientSide(state) => state.next_probe_addr(ipv4_paused),
            Self::ServerSide(state) => state.next_probe_addr(ipv4_paused),
        }
    }

    pub(crate) fn next_probe_addr_permitted(
        &self,
        ipv4_paused: bool,
        ipv6_paused: bool,
        permit: Option<&(dyn Fn(SocketAddr) -> bool + Send + Sync)>,
    ) -> Option<IpPort> {
        let pending = match self {
            Self::NotNegotiated => return None,
            Self::ClientSide(state) => &state.pending_probes,
            Self::ServerSide(state) => &state.pending_probes,
        };
        pending.iter().copied().find(|(ip, port)| {
            !(if ip.to_canonical().is_ipv6() {
                ipv6_paused
            } else {
                ipv4_paused
            }) && permit.is_none_or(|permit| permit(SocketAddr::new(ip.to_canonical(), *port)))
        })
    }

    /// Queue a locally known address in the existing traversal engine. Either
    /// role can send a probe, while only the client opens a multipath path.
    pub(crate) fn probe_known_address(
        &mut self,
        address: SocketAddr,
        ipv6: bool,
    ) -> Result<(), Error> {
        let Some(address) = CanonicalIpPort::from(address).as_local_socket_family(ipv6) else {
            return Ok(());
        };
        match self {
            Self::NotNegotiated => Err(Error::ExtensionNotNegotiated),
            Self::ClientSide(state) => {
                state.pending_probes.insert(address);
                Ok(())
            }
            Self::ServerSide(state) => {
                state.pending_probes.insert(address);
                Ok(())
            }
        }
    }

    /// Keep new peer announcements out of an already scheduled round.
    pub(crate) fn defer_probes_for_new_addresses(&mut self) {
        match self {
            Self::ClientSide(state) => state.new_addresses_join_round = false,
            Self::ServerSide(state) => state.independent_families = true,
            Self::NotNegotiated => {}
        }
    }

    /// Marks a probe as sent to the address with the challenge.
    pub(crate) fn mark_probe_sent(&mut self, remote: IpPort, challenge: u64) {
        match self {
            Self::NotNegotiated => (),
            Self::ClientSide(state) => state.mark_probe_sent(remote, challenge),
            Self::ServerSide(state) => state.mark_probe_sent(remote, challenge),
        }
    }

    /// Re-queues probes that have not yet succeeded or reached 0 remaining retries.
    ///
    /// After calling [`Self::retry_delay`] must be checked.
    pub(crate) fn queue_retries(&mut self, ipv6: bool) {
        match self {
            Self::NotNegotiated => (),
            Self::ClientSide(state) => state.queue_retries(ipv6),
            Self::ServerSide(state) => state.queue_retries(),
        };
    }

    pub(crate) fn queue_retries_permitted(
        &mut self,
        ipv6: bool,
        permit: Option<&(dyn Fn(SocketAddr) -> bool + Send + Sync)>,
    ) {
        match self {
            Self::NotNegotiated => (),
            Self::ClientSide(state) => state.queue_retries_with(ipv6, permit),
            Self::ServerSide(state) => state.queue_retries_with(permit),
        }
    }

    /// Marks a remote as successful if the response matches a sent probe.
    ///
    /// Returns true if it was a response to one of the NAT traversal probes and a path
    /// needs to be opened. Note that the NAT probes are not padded to 1200 bytes so only
    /// the address is validated, but not the entire path.
    pub(crate) fn handle_path_response(&mut self, src: FourTuple, challenge: u64) -> bool {
        match self {
            Self::NotNegotiated => false,
            Self::ClientSide(state) => state.handle_path_response(src, challenge),
            Self::ServerSide(state) => state.handle_path_response(src, challenge),
        }
    }

    pub(crate) fn stop_probes(&mut self) {
        match self {
            Self::NotNegotiated => {}
            Self::ClientSide(state) => {
                state.pending_probes.clear();
                state.sent_challenges.clear();
                state.paths_to_be_opened.clear();
                for (_, probe) in state.remote_addresses.values_mut() {
                    *probe = ProbeState::Inactive;
                }
            }
            Self::ServerSide(state) => {
                state.pending_probes.clear();
                state.sent_challenges.clear();
                for probe in state.remotes.values_mut() {
                    *probe = ProbeState::Inactive;
                }
            }
        }
    }

    pub(crate) fn has_family_probes(&self, ipv6: bool) -> bool {
        match self {
            Self::NotNegotiated => false,
            Self::ClientSide(state) => {
                state
                    .pending_probes
                    .iter()
                    .any(|(ip, _)| ip.to_canonical().is_ipv6() == ipv6)
                    || state.remote_addresses.values().any(|(address, probes)| {
                        address.as_canonical_addr().is_ipv6() == ipv6 && probes.remaining() > 0
                    })
            }
            Self::ServerSide(state) => {
                state
                    .pending_probes
                    .iter()
                    .any(|(ip, _)| ip.to_canonical().is_ipv6() == ipv6)
                    || state.remotes.iter().any(|((ip, _), probes)| {
                        ip.to_canonical().is_ipv6() == ipv6 && probes.remaining() > 0
                    })
            }
        }
    }
    pub(crate) fn has_ipv4_probes(&self) -> bool {
        self.has_family_probes(false)
    }

    pub(crate) fn has_probes(&self) -> bool {
        match self {
            Self::NotNegotiated => false,
            Self::ClientSide(state) => {
                !state.pending_probes.is_empty()
                    || state
                        .remote_addresses
                        .values()
                        .any(|(_, state)| state.remaining() > 0)
            }
            Self::ServerSide(state) => {
                !state.pending_probes.is_empty()
                    || state.remotes.values().any(|state| state.remaining() > 0)
            }
        }
    }

    /// Returns the delay to arm the `NatTraversalProbeRetry` timer.
    ///
    /// `initial_rtt` must be [`TransportConfig::initial_rtt`] so retries are scaled to this
    /// value.
    ///
    /// [`TransportConfig::initial_rtt`]: crate::TransportConfig::initial_rtt
    pub(crate) fn retry_delay(&self, initial_rtt: Duration) -> Option<Duration> {
        match self {
            Self::NotNegotiated => return None,
            Self::ClientSide(state) => {
                if !state
                    .remote_addresses
                    .values()
                    .any(|(_, probes)| probes.remaining() > 0)
                {
                    return None;
                }
            }
            Self::ServerSide(state) => {
                if !state.remotes.values().any(|probes| probes.remaining() > 0) {
                    return None;
                }
            }
        }

        let attempt = match self {
            Self::NotNegotiated => return None,
            Self::ClientSide(state) => state.attempt,
            Self::ServerSide(state) => state.attempt,
        };

        // Retries follow at an exponential backoff, capped at max 2s interval. The base
        // delay is initial_rtt/10, which for the default value means 33.3ms. Just under
        // 10_000 km at the speed of light.
        const MAX_BACKOFF_EXPONENT: u8 = 8;
        const MAX_INTERVAL: Duration = Duration::from_secs(2);
        let base = initial_rtt / 10;
        let attempt = attempt.min(MAX_BACKOFF_EXPONENT) as u32;
        let interval = match attempt {
            0 => base * 2u32.pow(attempt),
            _ => base * 2u32.pow(attempt) - base * 2u32.pow(attempt - 1),
        };
        Some(interval.min(MAX_INTERVAL))
    }
}

#[derive(Debug)]
pub(crate) struct ClientState {
    /// Max number of remote addresses we allow
    ///
    /// This is set by the local endpoint.
    max_remote_addresses: usize,
    /// Max number of local addresses allowed
    ///
    /// This is set by the remote endpoint.
    max_local_addresses: usize,
    new_addresses_join_round: bool,
    retired_remote_before: VarInt,
    /// Candidate addresses the remote endpoint advertises.
    ///
    /// These are addresses on which the server is potentially reachable, to use for NAT
    /// traversal attempts.
    ///
    /// They are indexed by their ADD_ADDRESS sequence id and stored in **canonical
    /// form**. Not in the socket-native form as usual. This because we need to store them
    /// so we have the correct sequence IDs.
    remote_addresses: FxHashMap<VarInt, (CanonicalIpPort, ProbeState)>,
    /// Candidate addresses for the local endpoint.
    ///
    /// These are addresses on which we are potentially reachable, to use for NAT traversal
    /// attempts.
    ///
    /// They are stored in **canonical form**, not in socket-native form as usual. We may
    /// nave a reflexive address that is IPv6 even if our local socket can only handle IPv4.
    local_addresses: FxHashSet<CanonicalIpPort>,
    /// Current nat traversal round.
    round: VarInt,
    /// Retry timer ticks in this round, including ticks while probes are paused.
    attempt: u8,
    /// The data of PATH_CHALLENGE frames sent in probes.
    ///
    /// These are cleared when a new round starts, so any late-arriving PATH_RESPONSEs will
    /// have no effect.
    ///
    /// They are stored in the usual socket-native form.
    sent_challenges: FxHashMap<u64, IpPort>,
    /// Queued probes to be sent in the next [`poll_transmit`] call.
    ///
    /// [`poll_transmit`]: crate::connection::Connection::poll_transmit
    ///
    /// They are stored in the usual socket-native form. Probes to address families not
    /// addressable by the family are never inserted.
    pending_probes: FxHashSet<IpPort>,
    /// Network paths that were successfully probed but not yet opened.
    ///
    /// When we do not have enough CIDs or free path IDs we might not have been able to open
    /// a new path. This allows us to try re-open the path when we get new CIDs or a new
    /// MAX_PATH_ID.
    // TODO(flub): perhaps there should be a time-limit on these?
    paths_to_be_opened: Vec<FourTuple>,
}

impl ClientState {
    fn new(max_remote_addresses: usize, max_local_addresses: usize) -> Self {
        Self {
            max_remote_addresses,
            max_local_addresses,
            new_addresses_join_round: true,
            retired_remote_before: VarInt::from_u32(0),
            remote_addresses: Default::default(),
            local_addresses: Default::default(),
            round: Default::default(),
            attempt: 0,
            sent_challenges: Default::default(),
            pending_probes: Default::default(),
            paths_to_be_opened: Default::default(),
        }
    }

    fn add_local_address(&mut self, address: SocketAddr) -> Result<(), Error> {
        let address = CanonicalIpPort::from(address);
        if self.local_addresses.len() < self.max_local_addresses {
            self.local_addresses.insert(address);
            Ok(())
        } else if self.local_addresses.contains(&address) {
            // at capacity, but the address is known, no issues here
            Ok(())
        } else {
            // at capacity and the address is new
            Err(Error::TooManyAddresses)
        }
    }

    fn remove_local_address(&mut self, address: &IpPort) {
        let address = CanonicalIpPort::from(*address);
        self.local_addresses.remove(&address);
    }

    /// Initiates a new nat traversal round.
    ///
    /// A nat traversal round involves advertising the client's local addresses in
    /// `REACH_OUT` frames, and initiating probing of the known remote addresses. When a new
    /// round is initiated, the previous one is cancelled.
    ///
    /// `ipv6` indicates if the connection runs on a socket that supports IPv6. If so, then
    /// all addresses returned [`PendingReachOutFrames`] will be IPv6 addresses (and
    /// IPv4-mapped IPv6 addresses if necessary). Otherwise they're all IPv4 addresses.  See
    /// also [`map_to_local_socket_family`].
    ///
    /// # Returns
    ///
    /// The REACH_OUT frames that need to be sent to the peer and the probed addresses. The
    /// probed addresses are only informational, the pending probes are stored in
    /// [`Self::pending_probes`].
    ///
    /// If the probed addresses are non-empty the `NatTraversalProbeRetry` timer needs to be
    /// set.
    pub(crate) fn initiate_nat_traversal_round(
        &mut self,
        ipv6: bool,
        should_probe: impl Fn(SocketAddr) -> bool,
    ) -> Result<(PendingReachOutFrames, Vec<SocketAddr>), Error> {
        self.initiate_round(ipv6, None, should_probe)
    }

    pub(crate) fn initiate_round(
        &mut self,
        ipv6: bool,
        family: Option<bool>,
        should_probe: impl Fn(SocketAddr) -> bool,
    ) -> Result<(PendingReachOutFrames, Vec<SocketAddr>), Error> {
        let in_family = |ip: IpAddr| family.is_none_or(|v6| ip.to_canonical().is_ipv6() == v6);
        let has_local_in_family = self.local_addresses.iter().any(|addr| in_family(addr.ip()));
        let has_probeable_remote_in_family = family.is_some()
            && self.remote_addresses.values().any(|(ip_port, _)| {
                in_family(ip_port.ip())
                    && ip_port.as_local_socket_family(ipv6).is_some()
                    && should_probe(ip_port.as_canonical_addr())
            });
        if !has_local_in_family && !has_probeable_remote_in_family {
            return Err(Error::NotEnoughAddresses);
        }

        self.round = self.round.saturating_add(1u8);
        self.attempt = 0;
        self.sent_challenges.retain(|_, (ip, _)| !in_family(*ip));
        self.pending_probes.retain(|(ip, _)| !in_family(*ip));

        // Enqueue the NAT probes to known remote addresses.
        self.remote_addresses
            .values_mut()
            .for_each(|(ip_port, state)| {
                if !in_family(ip_port.ip()) {
                    return;
                }
                if !should_probe(ip_port.as_canonical_addr()) {
                    *state = ProbeState::Inactive;
                } else if let Some(ip_port) = ip_port.as_local_socket_family(ipv6) {
                    self.pending_probes.insert(ip_port);
                    *state = ProbeState::Active(MAX_NAT_PROBE_ATTEMPTS - 1);
                } else {
                    trace!(%ip_port, "not using IPv6 NAT candidate for IPv4 socket");
                    *state = ProbeState::Active(0);
                }
            });
        let probed_addrs: Vec<SocketAddr> = self
            .pending_probes
            .iter()
            .copied()
            .map(Into::into)
            .collect();

        // Build the REACH_OUT frames.
        let reach_out_frames: PendingReachOutFrames = self
            .local_addresses
            .iter()
            .filter(|addr| in_family(addr.ip()))
            .map(|ip_port| ReachOut {
                round: self.round,
                ip: ip_port.ip(),
                port: ip_port.port(),
            })
            .collect();

        trace!(
            round = %self.round,
            reach_out = %reach_out_frames.len(),
            to_probe = %self.pending_probes.len(),
            "initiating NAT traversal round",
        );
        Ok((reach_out_frames, probed_addrs))
    }

    /// Re-queues probes that have not yet succeeded or reached 0 remaining retries.
    ///
    /// Returns whether any probes are now queued to send. In this case the
    /// `NatTraversalProbeRetry` timer needs to be reset.
    ///
    /// `ipv6` as for [`Self::initiate_nat_traversal_round`].
    pub(crate) fn queue_retries(&mut self, ipv6: bool) {
        self.queue_retries_with(ipv6, None);
    }
    fn queue_retries_with(
        &mut self,
        ipv6: bool,
        permit: Option<&(dyn Fn(SocketAddr) -> bool + Send + Sync)>,
    ) {
        self.attempt = self.attempt.saturating_add(1);
        self.remote_addresses
            .values_mut()
            .for_each(|(ip_port, state)| match state {
                ProbeState::Active(remaining) if *remaining > 0 => {
                    let canonical = ip_port.as_canonical_addr();
                    if permit.is_some_and(|permit| !permit(canonical)) {
                        return;
                    }
                    *remaining -= 1;
                    if let Some(ip_port) = ip_port.as_local_socket_family(ipv6) {
                        self.pending_probes.insert(ip_port);
                    } else {
                        trace!(%ip_port, "skipping IPv6 NAT candidate for IPv4 socket");
                        *remaining = 0;
                    }
                }
                ProbeState::Active(_) | ProbeState::Inactive => {}
            });
    }

    /// Returns the next ready probe's address.
    ///
    /// If this is actually sent you must call [`Self::mark_probe_sent`].
    fn next_probe_addr(&self, ipv4_paused: bool) -> Option<IpPort> {
        self.pending_probes
            .iter()
            .copied()
            .find(|(ip, _)| !ipv4_paused || ip.to_canonical().is_ipv6())
    }

    /// Marks a probe as sent to the address with the challenge.
    fn mark_probe_sent(&mut self, remote: IpPort, challenge: u64) {
        self.pending_probes.remove(&remote);
        self.sent_challenges.insert(challenge, remote);
    }

    /// Adds an address to the remote set.
    ///
    /// On success returns the address if it was new to the set. It will error when the set
    /// has no capacity for the address.
    ///
    /// By default, a new address also joins any running round. An application
    /// that explicitly schedules new probes can defer this until its next round.
    pub(crate) fn add_remote_address(
        &mut self,
        add_addr: AddAddress,
    ) -> Result<Option<SocketAddr>, Error> {
        let AddAddress { seq_no, ip, port } = add_addr;
        let address = CanonicalIpPort::from((ip, port));
        let mut retired = None;
        if !self.new_addresses_join_round {
            // A full advertisement window can be replaced while REMOVE_ADDRESS
            // is reordered behind a newer ADD_ADDRESS. Keep the negotiated bound
            // and remember evicted sequence IDs so retransmission cannot revive them.
            if seq_no < self.retired_remote_before {
                return Ok(None);
            }
            if self.remote_addresses.len() >= self.max_remote_addresses
                && !self.remote_addresses.contains_key(&seq_no)
                && let Some(oldest) = self.remote_addresses.keys().copied().min()
            {
                if seq_no <= oldest {
                    return Ok(None);
                }
                retired = self.remote_addresses.remove(&oldest);
                self.retired_remote_before = oldest.saturating_add(1u8);
            }
        }
        let allow_new = self.remote_addresses.len() < self.max_remote_addresses;
        let probe = if self.new_addresses_join_round {
            ProbeState::Active(MAX_NAT_PROBE_ATTEMPTS)
        } else {
            ProbeState::Inactive
        };
        match self.remote_addresses.entry(seq_no) {
            Entry::Occupied(mut occupied_entry) => {
                if occupied_entry.get().0 == address {
                    return Ok(None);
                }
                retired = Some(occupied_entry.insert((address, probe)));
            }
            Entry::Vacant(vacant_entry) if allow_new => {
                vacant_entry.insert((address, probe));
            }
            _ => return Err(Error::TooManyAddresses),
        }
        if let Some((old_address, _)) = retired {
            self.cancel_unadvertised_probe(old_address);
        }
        Ok(Some(address.as_canonical_addr()))
    }

    /// Removes an address from the remote set.
    ///
    /// Returns whether the address was present.
    pub(crate) fn remove_remote_address(
        &mut self,
        remove_addr: RemoveAddress,
    ) -> Option<SocketAddr> {
        let (address, _) = self.remote_addresses.remove(&remove_addr.seq_no)?;
        self.cancel_unadvertised_probe(address);
        Some(address.as_canonical_addr())
    }

    fn cancel_unadvertised_probe(&mut self, address: CanonicalIpPort) {
        // Advertisements have sequence IDs, but the transmit queue is keyed by address.
        if !self
            .remote_addresses
            .values()
            .any(|(other, _)| *other == address)
        {
            self.pending_probes
                .retain(|&target| CanonicalIpPort::from(target) != address);
        }
    }

    /// Checks that a received remote address is valid.
    ///
    /// An address is valid as long as it does not change the value of a known address id.
    pub(crate) fn check_remote_address(&self, add_addr: &AddAddress) -> bool {
        match self.remote_addresses.get(&add_addr.seq_no) {
            None => true,
            Some((existing, _)) => *existing == CanonicalIpPort::from(add_addr.ip_port()),
        }
    }

    pub(crate) fn get_remote_nat_traversal_addresses(&self) -> Vec<SocketAddr> {
        self.remote_addresses
            .values()
            .map(|(address, _)| (*address).as_canonical_addr())
            .collect()
    }

    /// Marks a remote as successful if the response matches a sent probe.
    ///
    /// Returns `true` if it was a response to one of the NAT traversal probes. In that case
    /// [`Self::pop_pending_path_open`] should be called to open the next path.
    fn handle_path_response(&mut self, network_path: FourTuple, challenge: u64) -> bool {
        if let Entry::Occupied(entry) = self.sent_challenges.entry(challenge) {
            let remote = (network_path.remote().ip(), network_path.remote().port());
            if *entry.get() == remote {
                entry.remove();
                trace!(
                    ?network_path,
                    challenge = %display(format_args!("0x{challenge:x}")),
                    "Received valid NAT traversal probe response",
                );
                self.paths_to_be_opened.push(network_path);

                // TODO: linear search is sad.
                let remote = CanonicalIpPort::from(remote);
                if let Some(seq) = self
                    .remote_addresses
                    .iter()
                    .filter_map(
                        |(seq, (addr, _))| {
                            if *addr == remote { Some(*seq) } else { None }
                        },
                    )
                    .next()
                {
                    // Stop probing this remote address.
                    self.remote_addresses
                        .insert(seq, (remote, ProbeState::Inactive));
                } else {
                    // Nothing to stop probing, the remote was only challenged because a
                    // PATH_RESPONSE was being sent to it. These are not retried locally
                    // since the peer is responsible for retrying the challenges until it
                    // receives a response, at which time the local challenge is delivered.
                    trace!("probe opened un-advertised address, peer likely behind DEDN");
                }
                return true;
            } else {
                debug!(
                    ?network_path.remote,
                    expected_remote = ?entry.get(),
                    challenge = %display(format_args!("0x{challenge:x}")),
                    "PATH_RESPONSE matched a NAT traversal probe but mismatching addr",
                )
            }
        }
        false
    }

    /// Returns a path that was NAT traversed and needs to be opened.
    pub(crate) fn pop_pending_path_open(&mut self) -> Option<FourTuple> {
        self.paths_to_be_opened.pop()
    }

    /// Put back a path that needs to be opened, e.g. for a temporary failure.
    pub(crate) fn push_pending_path_open(&mut self, network_path: FourTuple) {
        self.paths_to_be_opened.push(network_path)
    }
}

/// State of an off-path NAT traversal probe to a remote address.
#[derive(Debug)]
enum ProbeState {
    /// The remote still needs to be probed in this round.
    ///
    /// The remaining number of retries are stored in the `u8`.
    Active(u8),
    /// This remote has no further probes scheduled in the current round.
    Inactive,
}

impl ProbeState {
    /// Returns the remaining number of probes to try for this remote.
    fn remaining(&self) -> u8 {
        match self {
            Self::Active(remaining) => *remaining,
            Self::Inactive => 0,
        }
    }
}

#[derive(Debug)]
pub(crate) struct ServerState {
    /// Max number of remote addresses we allow.
    ///
    /// This is set by the local endpoint.
    max_remote_addresses: usize,
    /// Max number of local addresses allowed.
    ///
    /// This is set by the remote endpoint.
    max_local_addresses: usize,
    /// Candidate addresses the server reports as potentially reachable, to use for nat
    /// traversal attempts.
    ///
    /// They are stored in **canonical form**, not in socket-native form as usual. We may
    /// nave a reflexive address that is IPv6 even if our local socket can only handle IPv4.
    local_addresses: FxHashMap<CanonicalIpPort, VarInt>,
    /// The next id to use for local addresses sent to the client.
    next_local_addr_id: VarInt,
    /// Current nat traversal round
    ///
    /// Servers keep track of the client's most recent round and cancel probing related to previous
    /// rounds.
    round: VarInt,
    family_rounds: [VarInt; 2],
    independent_families: bool,
    /// Retry timer ticks in this round, including ticks while probes are paused.
    attempt: u8,
    /// The remote addresses participating in this round.
    ///
    /// The set is cleared when a new round starts.
    ///
    /// These are stored in the usual local-socket native form.
    remotes: FxHashMap<IpPort, ProbeState>,
    /// The data of PATH_CHALLENGE frames sent in probes.
    ///
    /// These are cleared when a new round starts, so any late-arriving PATH_RESPONSEs will
    /// have no effect.
    sent_challenges: FxHashMap<u64, IpPort>,
    /// Queued probes to be sent in the next [`poll_transmit`] call.
    ///
    /// At the beginning of a round this is populated from REACH_OUT frames and at every
    /// retry this is populated from [`Self::remotes`].
    ///
    /// [`poll_transmit`]: crate::connection::Connection::poll_transmit
    pending_probes: FxHashSet<IpPort>,
}

impl ServerState {
    fn new(max_remote_addresses: usize, max_local_addresses: usize) -> Self {
        Self {
            max_remote_addresses,
            max_local_addresses,
            local_addresses: Default::default(),
            next_local_addr_id: Default::default(),
            round: Default::default(),
            family_rounds: Default::default(),
            independent_families: false,
            attempt: 0,
            remotes: Default::default(),
            sent_challenges: Default::default(),
            pending_probes: Default::default(),
        }
    }

    fn add_local_address(&mut self, address: SocketAddr) -> Result<Option<AddAddress>, Error> {
        let address = CanonicalIpPort::from(address);
        let allow_new = self.local_addresses.len() < self.max_local_addresses;
        match self.local_addresses.entry(address) {
            Entry::Occupied(_) => Ok(None),
            Entry::Vacant(vacant_entry) if allow_new => {
                let id = self.next_local_addr_id;
                self.next_local_addr_id = self.next_local_addr_id.saturating_add(1u8);
                vacant_entry.insert(id);
                Ok(Some(AddAddress::new((address.ip(), address.port()), id)))
            }
            _ => Err(Error::TooManyAddresses),
        }
    }

    fn remove_local_address(&mut self, address: &IpPort) -> Option<RemoveAddress> {
        let address = CanonicalIpPort::from(*address);
        self.local_addresses
            .remove(&address)
            .map(RemoveAddress::new)
    }

    /// Returns the current NAT traversal round number.
    pub(crate) fn current_round(&self) -> VarInt {
        self.round
    }

    /// Handles a received REACH_OUT frame.
    ///
    /// This might ignore the reach out frame if it belongs to an older round or if the
    /// frame contains an IPv6 address while the local socket is IPv4-only.
    ///
    /// If a new round was started, the `NatTraversalProbeRetry` timer needs to be reset.
    pub(crate) fn handle_reach_out(
        &mut self,
        reach_out: ReachOut,
        ipv6: bool,
    ) -> Result<Option<SocketAddr>, Error> {
        let ReachOut { round, ip, port } = reach_out;

        let family = usize::from(ip.to_canonical().is_ipv6());
        let previous = if self.independent_families {
            self.family_rounds[family]
        } else {
            self.round
        };
        if round < previous {
            trace!(current_round=%self.round, "ignoring REACH_OUT for previous round");
            return Ok(None);
        }
        let Some(ip) = map_to_local_socket_family(ip, ipv6) else {
            trace!("Ignoring IPv6 REACH_OUT frame due to not supporting IPv6 locally");
            return Ok(None);
        };

        if round > previous {
            self.round = self.round.max(round);
            self.family_rounds[family] = round;
            self.attempt = 0;
            let keep = |ip: IpAddr| {
                self.independent_families && usize::from(ip.to_canonical().is_ipv6()) != family
            };
            self.remotes.retain(|(ip, _), _| keep(*ip));
            self.sent_challenges.retain(|_, (ip, _)| keep(*ip));
            self.pending_probes.retain(|(ip, _)| keep(*ip));
        } else if self.remotes.contains_key(&(ip, port)) {
            // Retransmitted frame.
            return Ok(None);
        }
        if self.remotes.len() >= self.max_remote_addresses {
            if !self.independent_families {
                return Err(Error::TooManyAddresses);
            }
            // A paused family may still own a full previous window. Give the
            // arriving family up to half the negotiated slots, retiring exhausted
            // probes first and preserving the other family's remaining work.
            let family_count = self
                .remotes
                .keys()
                .filter(|(ip, _)| usize::from(ip.to_canonical().is_ipv6()) == family)
                .count();
            if family_count >= self.max_remote_addresses.div_ceil(2) {
                return Ok(None);
            }
            let victim = self
                .remotes
                .iter()
                .filter(|((ip, _), _)| usize::from(ip.to_canonical().is_ipv6()) != family)
                .min_by_key(|(remote, state)| (state.remaining(), **remote))
                .map(|(remote, _)| *remote);
            let Some(victim) = victim else {
                return Ok(None);
            };
            self.remotes.remove(&victim);
            self.pending_probes.remove(&victim);
            self.sent_challenges.retain(|_, remote| *remote != victim);
        }
        self.remotes
            .entry((ip, port))
            .or_insert(ProbeState::Active(MAX_NAT_PROBE_ATTEMPTS - 1));
        self.pending_probes.insert((ip, port));
        Ok(Some(SocketAddr::new(ip.to_canonical(), port)))
    }

    /// Re-queues probes that have not yet succeeded or reached [`MAX_NAT_PROBE_ATTEMPTS`].
    ///
    /// Returns whether any probes are now queued to send. In this case the
    /// `NatTraversalProbeRetry` timer needs to be reset.
    pub(crate) fn queue_retries(&mut self) {
        self.queue_retries_with(None);
    }
    fn queue_retries_with(&mut self, permit: Option<&(dyn Fn(SocketAddr) -> bool + Send + Sync)>) {
        self.attempt = self.attempt.saturating_add(1);
        self.remotes
            .iter_mut()
            .for_each(|(remote, state)| match state {
                ProbeState::Active(remaining) if *remaining > 0 => {
                    if permit.is_some_and(|permit| {
                        !permit(SocketAddr::new(remote.0.to_canonical(), remote.1))
                    }) {
                        return;
                    }
                    *remaining -= 1;
                    self.pending_probes.insert(*remote);
                }
                ProbeState::Active(_) | ProbeState::Inactive => (),
            });
    }

    /// Returns the next ready probe's address.
    ///
    /// If this is actually sent you must call [`Self::mark_probe_sent`].
    fn next_probe_addr(&self, ipv4_paused: bool) -> Option<IpPort> {
        self.pending_probes
            .iter()
            .copied()
            .find(|(ip, _)| !ipv4_paused || ip.to_canonical().is_ipv6())
    }

    /// Marks a probe as sent to the address with the challenge.
    fn mark_probe_sent(&mut self, remote: IpPort, challenge: u64) {
        self.pending_probes.remove(&remote);
        self.sent_challenges.insert(challenge, remote);
    }

    /// Marks a remote as successful if the response matches a sent probe.
    ///
    /// Returns `true` if it was a response to one of the NAT traversal probes.
    fn handle_path_response(&mut self, src: FourTuple, challenge: u64) -> bool {
        if let Entry::Occupied(entry) = self.sent_challenges.entry(challenge) {
            let remote = (src.remote().ip(), src.remote().port());
            if *entry.get() == remote {
                entry.remove();
                self.remotes.insert(remote, ProbeState::Inactive);
                return true;
            } else {
                debug!(
                    ?challenge,
                    ?src.remote,
                    "PATH_RESPONSE matched a NAT traversal probe but mismatching addr",
                )
            }
        }
        false
    }
}

/// Returns the given address as canonicalized IP address.
///
/// This checks that the address family is supported by our local socket.
/// If it is supported, then the address is mapped to the respective IP address.
/// If the given address is an IPv6 address, but our local socket doesn't support
/// IPv6, then this returns `None`.
pub(crate) fn map_to_local_socket_family(address: IpAddr, ipv6: bool) -> Option<IpAddr> {
    let ip = match address {
        IpAddr::V4(addr) if ipv6 => IpAddr::V6(addr.to_ipv6_mapped()),
        IpAddr::V4(_) => address,
        IpAddr::V6(_) if ipv6 => address,
        IpAddr::V6(addr) => IpAddr::V4(addr.to_ipv4_mapped()?),
    };
    Some(ip)
}

#[cfg(test)]
mod tests {
    use std::dbg;

    use testresult::TestResult;

    use super::*;

    #[test]
    fn stopping_probes_retires_late_responses_and_unopened_paths() {
        let remote: SocketAddr = "127.0.0.2:4242".parse().unwrap();
        let binding = FourTuple {
            local_socket: None,
            remote,
            local_ip: Some("127.0.0.1".parse().unwrap()),
        };
        for side in [Side::Client, Side::Server] {
            let mut state = State::new(8, 8, side);
            state.mark_probe_sent((remote.ip(), remote.port()), 11);
            state.mark_probe_sent((remote.ip(), remote.port()), 12);
            assert!(state.handle_path_response(binding, 11));
            state.stop_probes();
            assert!(!state.handle_path_response(binding, 12));
            assert!(!state.has_probes());
            if let State::ClientSide(client) = &mut state {
                assert!(client.pop_pending_path_open().is_none());
            }
        }
    }

    #[test]
    fn a_paused_full_family_leaves_room_for_late_family_candidates() -> TestResult {
        let mut state = State::ServerSide(ServerState::new(4, 4));
        state.defer_probes_for_new_addresses();
        for port in 1..=4 {
            state.server_side_mut()?.handle_reach_out(
                ReachOut {
                    round: 1u8.into(),
                    ip: "192.0.2.1".parse()?,
                    port,
                },
                true,
            )?;
        }
        for port in 1..=2 {
            state.server_side_mut()?.handle_reach_out(
                ReachOut {
                    round: 2u8.into(),
                    ip: "2001:db8::1".parse()?,
                    port,
                },
                true,
            )?;
        }
        let server = state.server_side_mut()?;
        assert_eq!(
            server.remotes.len(),
            4,
            "the negotiated limit applies to new rounds too"
        );
        assert_eq!(
            server
                .remotes
                .keys()
                .filter(|(ip, _)| ip.to_canonical().is_ipv4())
                .count(),
            2
        );
        let mut targets = Vec::new();
        while let Some(target) = state.next_probe_addr(true) {
            targets.push(target);
            state.mark_probe_sent(target, targets.len() as u64);
        }
        assert_eq!(
            targets.len(),
            2,
            "both late IPv6 candidates can be probed during IPv4 pause"
        );
        let mut resumed = Vec::new();
        while let Some(target) = state.next_probe_addr(false) {
            assert!(target.0.to_canonical().is_ipv4());
            assert!(state.server_side_mut()?.remotes.contains_key(&target));
            resumed.push(target);
            state.mark_probe_sent(target, (targets.len() + resumed.len()) as u64);
        }
        assert_eq!(resumed.len(), 2, "the retained IPv4 candidates resume");
        Ok(())
    }

    #[test]
    fn paused_retries_keep_the_backoff_and_probe_budget() -> TestResult {
        let local: SocketAddr = "[2001:db8::1]:6000".parse()?;
        let remote: SocketAddr = "[2001:db8::2]:6000".parse()?;
        let target = (remote.ip(), remote.port());
        let initial_rtt = Duration::from_millis(333);
        for side in [Side::Client, Side::Server] {
            let mut nat = State::new(1, 1, side);
            nat.add_local_address(local)?;
            match side {
                Side::Client => {
                    let client = nat.client_side_mut()?;
                    client.add_remote_address(AddAddress::new(target, 0u8.into()))?;
                    client.initiate_nat_traversal_round(true, |_| true)?;
                }
                Side::Server => {
                    nat.server_side_mut()?.handle_reach_out(
                        ReachOut {
                            round: 1u8.into(),
                            ip: remote.ip(),
                            port: remote.port(),
                        },
                        true,
                    )?;
                }
            }
            assert_eq!(nat.next_probe_addr(false), Some(target));
            nat.mark_probe_sent(target, 0);
            for tick in 1..=300 {
                nat.queue_retries_permitted(true, Some(&|_| false));
                assert_eq!(nat.next_probe_addr(false), None);
                if tick >= 7 {
                    assert_eq!(nat.retry_delay(initial_rtt), Some(Duration::from_secs(2)));
                }
            }
            for token in 1..MAX_NAT_PROBE_ATTEMPTS {
                nat.queue_retries(true);
                assert_eq!(nat.next_probe_addr(false), Some(target));
                nat.mark_probe_sent(target, u64::from(token));
            }
            assert_eq!(nat.retry_delay(initial_rtt), None);
        }
        Ok(())
    }

    #[test]
    fn member_advertisement_replacement_tolerates_reordering_without_resurrection() -> TestResult {
        let mut state = State::ClientSide(ClientState::new(2, 2));
        state.defer_probes_for_new_addresses();
        let client = state.client_side_mut()?;
        let addr = |seq: u8| {
            AddAddress::new(
                ("2001:db8::1".parse().unwrap(), 4000 + u16::from(seq)),
                seq.into(),
            )
        };
        client.add_remote_address(addr(1))?;
        client.add_remote_address(addr(2))?;
        client.add_local_address("[2001:db8::2]:4000".parse()?)?;
        client.initiate_nat_traversal_round(true, |_| true)?;
        client.add_remote_address(addr(3))?;
        assert_eq!(client.pending_probes.len(), 1);
        assert_eq!(client.next_probe_addr(false), Some(addr(2).ip_port()));
        assert_eq!(client.get_remote_nat_traversal_addresses().len(), 2);
        client.add_remote_address(addr(1))?;
        client.remove_remote_address(RemoveAddress::new(1u8.into()));
        let current = client.get_remote_nat_traversal_addresses();
        assert_eq!(current.len(), 2);
        assert!(current.iter().any(|addr| addr.port() == 4003));
        assert!(!current.iter().any(|addr| addr.port() == 4001));
        let mut ordinary = ClientState::new(2, 2);
        ordinary.add_remote_address(addr(1))?;
        ordinary.add_remote_address(addr(2))?;
        assert!(matches!(
            ordinary.add_remote_address(addr(3)),
            Err(Error::TooManyAddresses)
        ));
        Ok(())
    }

    #[test]
    fn queued_probe_follows_the_last_advertisement_for_its_address() -> TestResult {
        let mut client = ClientState::new(2, 1);
        client.new_addresses_join_round = false;
        let first = ("2001:db8::1".parse()?, 4000);
        let second = ("2001:db8::2".parse()?, 4000);
        client.add_remote_address(AddAddress::new(first, 1u8.into()))?;
        client.add_remote_address(AddAddress::new(second, 2u8.into()))?;
        client.add_local_address("[2001:db8::3]:4000".parse()?)?;
        client.initiate_nat_traversal_round(true, |_| true)?;

        // The new sequence evicts the oldest one but still advertises its address.
        client.add_remote_address(AddAddress::new(first, 3u8.into()))?;
        assert_eq!(client.pending_probes.len(), 2);
        // Updating the other sequence retires its old address.
        client.add_remote_address(AddAddress::new(first, 2u8.into()))?;
        client.remove_remote_address(RemoveAddress::new(3u8.into()));
        assert_eq!(client.pending_probes.len(), 1);
        assert_eq!(client.next_probe_addr(false), Some(first));
        client.remove_remote_address(RemoveAddress::new(2u8.into()));
        assert_eq!(client.next_probe_addr(false), None);
        Ok(())
    }

    #[test]
    fn test_basic_server_state() {
        let mut state = ServerState::new(2, 2);

        state
            .handle_reach_out(
                ReachOut {
                    round: 1u32.into(),
                    ip: core::net::Ipv4Addr::LOCALHOST.into(),
                    port: 1,
                },
                true,
            )
            .unwrap();

        state
            .handle_reach_out(
                ReachOut {
                    round: 1u32.into(),
                    ip: "1.1.1.1".parse().unwrap(), //core::net::Ipv4Addr::LOCALHOST.into(),
                    port: 2,
                },
                true,
            )
            .unwrap();

        dbg!(&state);
        assert_eq!(state.pending_probes.len(), 2);

        // Helper: send next ready probe
        let mut challenge = 0;
        let mut send_probe = |state: &mut ServerState| {
            let remote = state.next_probe_addr(false).unwrap();
            challenge += 1;
            state.mark_probe_sent(remote, challenge);
        };

        send_probe(&mut state);
        send_probe(&mut state);

        // After sending both probes, no ready probes remain but they're still tracked.
        assert!(state.next_probe_addr(false).is_none());

        // After queuing retries, probes become available again
        state.queue_retries();
        send_probe(&mut state);
        send_probe(&mut state);

        // After 2 attempts each, retries still available (max is 10)
        state.queue_retries();
        send_probe(&mut state);
        send_probe(&mut state);

        // Exhaust remaining attempts
        for _ in 3..MAX_NAT_PROBE_ATTEMPTS {
            state.queue_retries();
            send_probe(&mut state);
            send_probe(&mut state);
        }

        // After max attempts, probes are removed
        state.queue_retries();
        assert!(state.next_probe_addr(false).is_none());
    }

    #[test]
    fn test_map_to_local_socket() {
        assert_eq!(
            map_to_local_socket_family("1.1.1.1".parse().unwrap(), false),
            Some("1.1.1.1".parse().unwrap())
        );
        assert_eq!(
            map_to_local_socket_family("1.1.1.1".parse().unwrap(), true),
            Some("::ffff:1.1.1.1".parse().unwrap())
        );
        assert_eq!(
            map_to_local_socket_family("::1".parse().unwrap(), true),
            Some("::1".parse().unwrap())
        );
        assert_eq!(
            map_to_local_socket_family("::1".parse().unwrap(), false),
            None
        );
        assert_eq!(
            map_to_local_socket_family("::ffff:1.1.1.1".parse().unwrap(), false),
            Some("1.1.1.1".parse().unwrap())
        )
    }

    #[test]
    fn test_retry_delay_server_ipv6() -> TestResult {
        let initial_rtt = Duration::from_millis(333);
        let ipv6 = true;
        let remote = SocketAddr::from(("::2".parse::<IpAddr>()?, 2));
        let remote_ipp = (remote.ip(), remote.port());

        let mut nat = State::new(8, 8, Side::Server);

        nat.server_side_mut()?.handle_reach_out(
            ReachOut {
                round: 1u8.into(),
                ip: remote.ip(),
                port: remote.port(),
            },
            ipv6,
        )?;

        let challenges = [1u64, 2, 3, 4, 5, 6, 7];
        let delays = [
            33_300u64, 66_600, 133_200, 266_400, 532_800, 1_065_600, 2_000_000,
        ];
        for (challenge, delay) in challenges.into_iter().zip(delays) {
            nat.queue_retries(ipv6);
            assert_eq!(nat.next_probe_addr(false), Some(remote_ipp));
            nat.mark_probe_sent(remote_ipp, challenge);
            assert_eq!(
                nat.retry_delay(initial_rtt),
                Some(Duration::from_micros(delay)),
                "challenge: {challenge}"
            );
        }

        assert!(nat.handle_path_response(
            FourTuple {
                local_socket: None,
                remote,
                local_ip: Some("::3".parse::<IpAddr>()?),
            },
            challenges[6]
        ));
        assert_eq!(nat.retry_delay(initial_rtt), None);

        Ok(())
    }

    #[test]
    fn test_retry_delay_client_ipv6() -> TestResult {
        let initial_rtt = Duration::from_millis(333);
        let ipv6 = true;
        let remote = SocketAddr::from(("::2".parse::<IpAddr>()?, 2));
        let remote_ipp = (remote.ip(), remote.port());
        let local_addr = SocketAddr::from(("::3".parse::<IpAddr>()?, 3));

        let mut nat = State::new(8, 8, Side::Client);
        nat.add_local_address(local_addr)?;
        nat.client_side_mut()?.add_remote_address(AddAddress {
            seq_no: 1u8.into(),
            ip: remote.ip(),
            port: remote.port(),
        })?;
        nat.client_side_mut()?
            .initiate_nat_traversal_round(ipv6, |_| true)?;

        let challenges = [1u64, 2, 3, 4, 5, 6, 7];
        let delays = [
            33_300u64, 66_600, 133_200, 266_400, 532_800, 1_065_600, 2_000_000,
        ];
        for (challenge, delay) in challenges.into_iter().zip(delays) {
            nat.queue_retries(ipv6);
            assert_eq!(nat.next_probe_addr(false), Some(remote_ipp));
            nat.mark_probe_sent(remote_ipp, challenge);
            assert_eq!(
                nat.retry_delay(initial_rtt),
                Some(Duration::from_micros(delay)),
                "challenge: {challenge}"
            );
        }

        assert!(nat.handle_path_response(
            FourTuple {
                local_socket: None,
                remote,
                local_ip: Some(local_addr.ip()),
            },
            challenges[6]
        ));
        assert_eq!(nat.retry_delay(initial_rtt), None);

        Ok(())
    }
}
