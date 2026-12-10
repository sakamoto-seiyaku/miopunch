//! The existing private original-session repair exchange, shared by platforms.
//! Platform adapters supply current qualification and data resource permission.
use futures_util::FutureExt;
use iroh::{
    Endpoint, EndpointAddr, TransportAddr,
    endpoint::{
        ConnectOptions, Connection, ControlExchange, ControlMessageFormat, DataCandidatePath,
    },
};
use n0_future::time::{Instant, sleep, timeout};
use std::{io, time::Duration};

use crate::control_protocol::AuthenticatedControl;

#[path = "connection_recovery_core/batches.rs"]
pub mod batches;

/// Actual platform owners share the repair algorithm without widening a
/// restricted endpoint or the control capability it returns.
pub trait RecoveryEndpoint: Sync {
    const VALIDATE_RETURN_PATH: bool = false;
    type Control: AuthenticatedControl;
    fn connect_repair_control(
        &self,
        contact: EndpointAddr,
        options: ConnectOptions,
    ) -> impl Future<Output = io::Result<Self::Control>> + Send;
    fn original_control(&self, original: &Connection) -> iroh::endpoint::ControlHandle;
    /// Match an observed QUIC path to an address from the peer's offer.
    fn offered_candidate_for_path(
        &self,
        actual: &TransportAddr,
        offered: &std::collections::BTreeSet<TransportAddr>,
    ) -> Option<TransportAddr> {
        offered.contains(actual).then(|| actual.clone())
    }
    fn open_repair_candidate(
        &self,
        original: &Connection,
        address: TransportAddr,
    ) -> impl Future<Output = io::Result<Option<DataCandidatePath>>> + Send {
        let control = self.original_control(original);
        async move { control.open_data_transport_candidate(address).await }
    }
}
impl RecoveryEndpoint for Endpoint {
    type Control = Connection;
    async fn connect_repair_control(
        &self,
        contact: EndpointAddr,
        options: ConnectOptions,
    ) -> io::Result<Connection> {
        self.connect_with_opts(contact, CONNECTION_RECOVERY_ALPN, options)
            .await
            .map_err(io::Error::other)?
            .await
            .map_err(io::Error::other)
    }
    fn original_control(&self, original: &Connection) -> iroh::endpoint::ControlHandle {
        self.control_handle(original)
    }
}
impl RecoveryEndpoint for iroh::endpoint::RestrictedEndpoint {
    type Control = std::sync::Arc<iroh::endpoint::ControlConnection>;
    async fn connect_repair_control(
        &self,
        contact: EndpointAddr,
        options: ConnectOptions,
    ) -> io::Result<Self::Control> {
        self.connect_control_with_opts(contact, CONNECTION_RECOVERY_ALPN, options)
            .await
            .map_err(io::Error::other)?
            .await
            .map(std::sync::Arc::new)
            .map_err(io::Error::other)
    }
    fn original_control(&self, original: &Connection) -> iroh::endpoint::ControlHandle {
        self.control_handle(original)
    }
}
async fn send_message(exchange: &ControlExchange, value: &impl serde::Serialize) -> io::Result<()> {
    exchange
        .send_message(
            ControlMessageFormat::EndTerminated {
                maximum: MAX_MESSAGE,
            },
            &encode_message(value)?,
        )
        .await
}
async fn recv_message<T: serde::de::DeserializeOwned>(exchange: &ControlExchange) -> io::Result<T> {
    serde_json::from_slice(
        &exchange
            .recv_message(ControlMessageFormat::EndTerminated {
                maximum: MAX_MESSAGE,
            })
            .await?,
    )
    .map_err(io::Error::other)
}

pub const CONNECTION_RECOVERY_ALPN: &[u8] = b"miopunch/connection-path-recovery/1";
pub const MAX_MESSAGE: usize = 4096;
pub(crate) const MAX_CANDIDATES: usize = 8;
pub(crate) const MAX_ROUND_CANDIDATES: usize = 64;
pub const REPAIR_TIMEOUT: Duration = Duration::from_secs(3);
const BINDING_LABEL: &[u8] = b"miopunch-existing-connection-path-recovery/1";

#[derive(Debug, thiserror::Error)]
pub enum ConnectionPathRecoveryError {
    #[error("original connection {stable_id} terminated; a later contact must be a new connection")]
    Terminal { stable_id: usize },
    #[error("path repair on connection {stable_id} failed while it remains alive: {cause}")]
    Retryable { stable_id: usize, cause: String },
}
#[derive(Clone, Debug)]
pub struct ConnectionPathRecovery {
    pub stable_id: usize,
    pub path: TransportAddr,
    pub path_id: String,
    pub probe_watermark: u64,
    pub control_stable_id: usize,
    pub peer_confirmed: bool,
}
// Never format the exporter or this private envelope for diagnostics.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct RepairRequest {
    pub binding: [u8; 32],
    pub offer: EndpointAddr,
    #[serde(default, skip_serializing_if = "is_false")]
    pub require_confirmation: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub traverse_tcp: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub batched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_ms: Option<u64>,
}
fn is_false(value: &bool) -> bool {
    !value
}
#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct RepairConfirmation {
    pub path: TransportAddr,
    pub fresh_ack: bool,
    pub probe_watermark: u64,
}
pub fn encode_message(value: &impl serde::Serialize) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    if bytes.len() > MAX_MESSAGE {
        return Err(io::Error::other("path recovery message exceeds bound"));
    }
    Ok(bytes)
}
pub fn binding(
    connection: &(impl crate::control_protocol::AuthenticatedControl + ?Sized),
) -> io::Result<[u8; 32]> {
    let mut binding = [0; 32];
    connection
        .export_keying_material(&mut binding, BINDING_LABEL, &[])
        .map_err(|_| io::Error::other("original TLS connection binding unavailable"))?;
    Ok(binding)
}
pub fn failed(connection: &Connection, cause: impl ToString) -> ConnectionPathRecoveryError {
    if connection.close_reason().is_some() {
        ConnectionPathRecoveryError::Terminal {
            stable_id: connection.stable_id(),
        }
    } else {
        ConnectionPathRecoveryError::Retryable {
            stable_id: connection.stable_id(),
            cause: cause.to_string(),
        }
    }
}
struct CloseControl<C: AuthenticatedControl>(C);
impl<C: AuthenticatedControl> Drop for CloseControl<C> {
    fn drop(&mut self) {
        self.0.close(0u32.into(), b"path recovery exchange ended");
    }
}
struct CancelContact(tokio_util::sync::CancellationToken);
impl Drop for CancelContact {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub struct ValidatedPath {
    /// The actual QUIC remote address used for the probe.
    pub address: TransportAddr,
    /// The address from the peer's offer used for confirmation.
    pub offered_address: TransportAddr,
    pub id: String,
    pub watermark: u64,
    proof: iroh::endpoint::PathProbe,
    owner: Option<DataCandidatePath>,
    other_candidates: Vec<DataCandidatePath>,
}

impl ValidatedPath {
    pub fn retain_candidate(&mut self) -> io::Result<()> {
        if !self.proof.is_acknowledged().map_err(io::Error::other)? {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if let Some(candidate) = self.owner.take() {
            candidate.retain();
        }
        self.other_candidates.clear();
        Ok(())
    }
}
pub async fn validate_candidates<C: AuthenticatedControl + ?Sized, E: RecoveryEndpoint + ?Sized>(
    endpoint: &E,
    original: &Connection,
    control: &C,
    candidate: EndpointAddr,
    permits: &impl Fn(&TransportAddr) -> bool,
    check: &impl Fn(&Connection, &C) -> io::Result<()>,
) -> io::Result<ValidatedPath> {
    let (_updates, receiver) = tokio::sync::watch::channel(candidate);
    validate_updates(endpoint, original, control, receiver, permits, check).await
}

fn remember_candidate(
    paths: &mut std::collections::BTreeSet<TransportAddr>,
    address: &TransportAddr,
) -> bool {
    paths.len() < MAX_ROUND_CANDIDATES && paths.insert(address.clone())
}

pub(crate) async fn validate_updates<
    C: AuthenticatedControl + ?Sized,
    E: RecoveryEndpoint + ?Sized,
>(
    endpoint: &E,
    original: &Connection,
    control: &C,
    updates: tokio::sync::watch::Receiver<EndpointAddr>,
    permits: &impl Fn(&TransportAddr) -> bool,
    check: &impl Fn(&Connection, &C) -> io::Result<()>,
) -> io::Result<ValidatedPath> {
    let candidate = updates.borrow().clone();
    if candidate.id != original.remote_id() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid data path offer",
        ));
    }
    let mut paths = std::collections::BTreeSet::new();
    let mut candidates = Vec::new();
    let mut pending = Vec::new();
    let mut probes = Vec::new();
    loop {
        check(original, control)?;
        for address in updates
            .borrow()
            .addrs
            .iter()
            .filter(|address| permits(address))
        {
            if remember_candidate(&mut paths, address) && original.side().is_client() {
                pending.push(address.clone());
            }
        }
        // Path ID pressure can defer a route while a candidate already open
        // collects its first ACK. Give both a chance within the same deadline.
        for address in std::mem::take(&mut pending) {
            check(original, control)?;
            if !permits(&address) {
                continue;
            }
            let opened = endpoint
                .open_repair_candidate(original, address.clone())
                .await;
            match opened {
                Ok(Some(candidate)) => candidates.push(candidate),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => pending.push(address),
                _ => {}
            }
        }
        probes.retain(|(_, _, _, probe): &(_, _, _, iroh::endpoint::PathProbe)| {
            probe.is_acknowledged().is_ok()
        });
        for path in original.paths().iter() {
            if probes.iter().any(|(id, _, _, _)| *id == path.id()) {
                continue;
            }
            let actual = path.remote_addr();
            let Some(offered_address) = endpoint.offered_candidate_for_path(actual, &paths) else {
                continue;
            };
            if !permits(actual) || !permits(&offered_address) {
                continue;
            }
            let probe = if E::VALIDATE_RETURN_PATH {
                path.start_return_path_probe()
            } else {
                path.start_scoped_probe()
            };
            if let Ok(probe) = probe {
                probes.push((path.id(), actual.clone(), offered_address, probe));
            }
        }
        if let Some(index) = probes
            .iter()
            .position(|(_, _, _, probe)| matches!(probe.is_acknowledged(), Ok(true)))
        {
            check(original, control)?;
            let (id, address, offered_address, proof) = probes.swap_remove(index);
            if !permits(&address) || !permits(&offered_address) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "data permission changed during repair",
                ));
            }
            if endpoint
                .offered_candidate_for_path(&address, &paths)
                .as_ref()
                != Some(&offered_address)
            {
                continue;
            }
            let owner = candidates
                .iter()
                .position(|candidate| candidate.id() == id)
                .map(|pos| candidates.swap_remove(pos));
            return Ok(ValidatedPath {
                address,
                offered_address,
                id: id.to_string(),
                watermark: proof.watermark(),
                proof,
                owner,
                other_candidates: candidates,
            });
        }
        sleep(Duration::from_millis(20)).await;
    }
}

/// Protected contacts and original-session validation share one caller clock.
pub async fn recover<E: RecoveryEndpoint>(
    endpoint: &E,
    original: &Connection,
    contact: EndpointAddr,
    offer: EndpointAddr,
    caller_deadline: Instant,
    cancel: tokio_util::sync::CancellationToken,
    require_confirmation: bool,
    permits: impl Fn(&TransportAddr) -> bool,
    check_original: impl Fn(&Connection) -> io::Result<()>,
    check: impl Fn(&Connection, &E::Control) -> io::Result<()>,
    begin_validation: impl FnOnce() -> io::Result<()>,
) -> io::Result<ConnectionPathRecovery> {
    let _cancel = CancelContact(cancel.clone());
    let targets = contact_targets(&contact);
    let mut begin = Some(begin_validation);
    let mut failure = io::ErrorKind::NotConnected.into();
    for target in targets {
        check_original(original)?;
        if cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if Instant::now() >= caller_deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let result = recover_contact(
            endpoint,
            original,
            target,
            offer.clone(),
            caller_deadline,
            cancel.child_token(),
            require_confirmation,
            &permits,
            &check_original,
            &check,
            || match begin.take() {
                Some(begin) => begin(),
                None => Ok(()),
            },
        )
        .await;
        match result {
            Ok(path) => return Ok(path),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::Interrupted
                ) =>
            {
                return Err(error);
            }
            Err(error) => failure = error,
        }
    }
    Err(failure)
}

/// Each carrier owns its own bounded attempt inside the same caller lifetime.
pub fn contact_targets(contact: &EndpointAddr) -> Vec<EndpointAddr> {
    if contact.addrs.is_empty() {
        return vec![contact.clone()];
    }
    contact
        .addrs
        .iter()
        .map(|address| EndpointAddr::new(contact.id).with_addrs([address.clone()]))
        .collect()
}

async fn recover_contact<E: RecoveryEndpoint>(
    endpoint: &E,
    original: &Connection,
    contact: EndpointAddr,
    mut offer: EndpointAddr,
    caller_deadline: Instant,
    cancel: tokio_util::sync::CancellationToken,
    require_confirmation: bool,
    permits: impl Fn(&TransportAddr) -> bool,
    check_original: impl Fn(&Connection) -> io::Result<()>,
    check: impl Fn(&Connection, &E::Control) -> io::Result<()>,
    begin_validation: impl FnOnce() -> io::Result<()>,
) -> io::Result<ConnectionPathRecovery> {
    if original.close_reason().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "original connection closed",
        ));
    }
    if contact.id != original.remote_id() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "repair target differs from original peer",
        ));
    }
    check_original(original)?;
    let deadline = contact_deadline(&contact, caller_deadline);
    let _cancel = CancelContact(cancel.clone());
    offer.addrs.retain(&permits);
    let first = batches::offers(&offer)?.remove(0);

    let work = async {
        let mut request = RepairRequest {
            binding: binding(original)?,
            offer: first,
            require_confirmation,
            traverse_tcp: false,
            batched: true,
            budget_ms: Some(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u64,
            ),
        };
        while encode_message(&request).is_err() && !request.offer.addrs.is_empty() {
            request.offer.addrs.pop_last();
        }
        let options = ConnectOptions::default()
            .with_caller_deadline(deadline)
            .with_attempt_cancellation(cancel.clone());
        let control = CloseControl(endpoint.connect_repair_control(contact, options).await?);
        check(original, &control.0)?;
        let exchange = control.0.open_control_exchange().await?;
        send_message(&exchange, &request).await?;
        let candidate: batches::Offer = recv_message(&exchange).await?;
        begin_validation()?;
        if candidate.batched {
            let frames = control.0.open_control_exchange().await?;
            let mut result = batches::exchange(
                endpoint,
                original,
                &control.0,
                &frames,
                offer,
                candidate.offer,
                &permits,
                &check,
                &check_original,
            )
            .await?;
            result.peer_confirmed = require_confirmation;
            return Ok(result);
        }
        let candidate = candidate.offer;
        let mut path =
            validate_candidates(endpoint, original, &control.0, candidate, &permits, &check)
                .await?;
        check(original, &control.0)?;
        if require_confirmation {
            let confirmation_exchange = control.0.accept_control_exchange().await?;
            let confirmation: RepairConfirmation = recv_message(&confirmation_exchange).await?;
            // The peer validates OUR advertised receive address. Its remote
            // address is not our remote address (including distinct relays).
            if !request.offer.addrs.contains(&confirmation.path)
                || !permits(&confirmation.path)
                || !confirmation.fresh_ack
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "peer did not validate the original replacement path",
                ));
            }
            check(original, &control.0)?;
            confirmation_exchange
                .send_message(ControlMessageFormat::Fixed { length: 1 }, &[1])
                .await?;
            confirmation_exchange.finish_send_confirmed().await?;
        }
        if E::VALIDATE_RETURN_PATH || path.owner.is_some() {
            check(original, &control.0)?;
            if !permits(&path.address) || !permits(&path.offered_address) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "data permission changed during repair",
                ));
            }
            path.retain_candidate()?;
        }
        Ok::<_, io::Error>(ConnectionPathRecovery {
            stable_id: original.stable_id(),
            path: path.address,
            path_id: path.id,
            probe_watermark: path.watermark,
            control_stable_id: control.0.stable_id(),
            peer_confirmed: require_confirmation,
        })
    }
    .fuse();
    let closed = original.closed().fuse();
    let cancelled = cancel.cancelled().fuse();
    futures_util::pin_mut!(work, closed, cancelled);
    let result = timeout(deadline.saturating_duration_since(Instant::now()), async {
        futures_util::select_biased! {
            _ = closed => Err(io::Error::new(io::ErrorKind::NotConnected, "original connection closed")),
            _ = cancelled => Err(io::Error::new(io::ErrorKind::Interrupted, "path repair cancelled")),
            result = work => result,
        }
    }).await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "bounded path repair caller deadline exceeded"))?;
    if original.close_reason().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "original connection closed",
        ));
    }
    result
}

/// A fast data carrier gets a bounded attempt inside the caller's clock.
/// Restricted signaling can use all of that same remaining clock.
pub fn contact_deadline(contact: &EndpointAddr, deadline: Instant) -> Instant {
    if contact.addrs.iter().any(|address| matches!(address, TransportAddr::Custom(route)
        if route.id() == crate::mqtt_datagram::TRANSPORT_ID || route.id() == crate::irc_datagram::TRANSPORT_ID)) {
        deadline
    } else {
        deadline.min(Instant::now() + REPAIR_TIMEOUT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_tracks_only_bounded_unique_addresses() {
        let mut paths = std::collections::BTreeSet::new();
        for port in 1..=MAX_ROUND_CANDIDATES + 10 {
            let address = TransportAddr::Ip(format!("127.0.0.1:{port}").parse().unwrap());
            let inserted = remember_candidate(&mut paths, &address);
            assert_eq!(inserted, port <= MAX_ROUND_CANDIDATES);
            assert!(!remember_candidate(&mut paths, &address));
        }
        assert_eq!(paths.len(), MAX_ROUND_CANDIDATES);
    }
}
