//! Bounded, control-plane-only Policy Rescue channel (`miocube/policy-rescue/1`).
//!
//! When a member device has an outdated [`NetworkAccessPolicy`] (for example
//! after data relays were disabled or custom relay credentials changed), it can
//! dial an online peer over a signaling-capable path using [`POLICY_RESCUE_ALPN`],
//! perform a single bounded [`RescueRequest`] / [`RescueResponse`] exchange
//! (at most [`MAX_RESCUE_FRAME_BYTES`] within [`RESCUE_TIMEOUT`]), verify the
//! Genesis Ed25519 signature and [`AdmissionSecret`] encryption, and
//! immediately close the QUIC connection.
//!
//! Neither side will serve nor dial policy rescue over any external relay whose
//! `Signaling` role is also disabled in its local [`NetworkAccessPolicy`].

use std::time::Duration;

use iroh::{
    Endpoint, EndpointAddr, TransportAddr,
    endpoint::{ControlMessageFormat, VarInt},
};
use miocube_core::{
    admission_proof::AdmissionSecret,
    control_protocol::AuthenticatedControl,
    network_policy::{NetworkPolicyError, SignedNetworkPolicy},
};
use miocube_types::{
    NetworkId, VerifyingKeyId,
    network_policy::{DataRelayRule, NetworkAccessPolicy, SignalingTransportKind},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;

/// Dedicated control-only ALPN for single-exchange network policy rescue.
pub const POLICY_RESCUE_ALPN: &[u8] = b"miocube/policy-rescue/1";

/// Standard member control-stream ALPN for full-size network policy sync
/// (supports the complete 64 KiB policy budget and WASM member sync; decision 2A).
pub const POLICY_SYNC_ALPN: &[u8] = b"miocube/policy-sync/1";

/// Hard upper bound on a single serialized rescue request or response frame.
/// Aligned with the network policy envelope budget (decision 2A).
pub const MAX_RESCUE_FRAME_BYTES: usize = 32 * 1024;

/// Hard upper bound on a single serialized regular policy sync frame (covers the
/// full 64 KiB encrypted policy payload plus base64/JSON envelope overhead).
pub const MAX_SYNC_FRAME_BYTES: usize = 96 * 1024;

/// Hard wall-clock timeout for one policy rescue dial + single exchange.
pub const RESCUE_TIMEOUT: Duration = Duration::from_secs(5);

const RESCUE_FORMAT: ControlMessageFormat = ControlMessageFormat::EndTerminated {
    maximum: MAX_RESCUE_FRAME_BYTES,
};

const SYNC_FORMAT: ControlMessageFormat = ControlMessageFormat::EndTerminated {
    maximum: MAX_SYNC_FRAME_BYTES,
};

pub(crate) const CLOSE_CODE_DONE: VarInt = VarInt::from_u32(0);
pub(crate) const CLOSE_CODE_WRONG_ALPN: VarInt = VarInt::from_u32(1);
pub(crate) const CLOSE_CODE_RELAY_FORBIDDEN: VarInt = VarInt::from_u32(2);
pub(crate) const CLOSE_CODE_PROTOCOL_ERROR: VarInt = VarInt::from_u32(3);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RescueRequest {
    pub known_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offered_policy: Option<SignedNetworkPolicy>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RescueResponse {
    pub signed_policy: Option<SignedNetworkPolicy>,
}

/// Summary of one completed server-side rescue exchange.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RescueServeOutcome {
    pub peer_known_revision: u64,
    pub sent_revision: Option<u64>,
}

#[derive(Debug, Error)]
pub enum PolicyRescueError {
    #[error("connection ALPN does not match miocube/policy-rescue/1")]
    WrongAlpn,
    #[error("relay signaling role is disabled in local policy: {0}")]
    RelaySignalingDisabled(String),
    #[error("policy rescue frame size {actual} exceeds limit {MAX_RESCUE_FRAME_BYTES}")]
    FrameTooLarge { actual: usize },
    #[error("invalid policy rescue frame encoding")]
    InvalidFrame,
    #[error("policy rescue timed out after {RESCUE_TIMEOUT:?}")]
    Timeout,
    #[error("policy rescue transport error: {0}")]
    Transport(String),
    #[error(transparent)]
    Policy(#[from] NetworkPolicyError),
}

/// Serializes a rescue frame while strictly enforcing [`MAX_RESCUE_FRAME_BYTES`].
pub fn encode_rescue_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, PolicyRescueError> {
    encode_frame_with_limit(value, MAX_RESCUE_FRAME_BYTES)
}

fn encode_frame_with_limit<T: Serialize>(
    value: &T,
    limit: usize,
) -> Result<Vec<u8>, PolicyRescueError> {
    let bytes = serde_json::to_vec(value).map_err(|_| PolicyRescueError::InvalidFrame)?;
    if bytes.len() > limit {
        return Err(PolicyRescueError::FrameTooLarge {
            actual: bytes.len(),
        });
    }
    Ok(bytes)
}

/// Deserializes a rescue frame while strictly enforcing [`MAX_RESCUE_FRAME_BYTES`].
pub fn decode_rescue_frame<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, PolicyRescueError> {
    decode_frame_with_limit(bytes, MAX_RESCUE_FRAME_BYTES)
}

fn decode_frame_with_limit<T: DeserializeOwned>(
    bytes: &[u8],
    limit: usize,
) -> Result<T, PolicyRescueError> {
    if bytes.is_empty() {
        return Err(PolicyRescueError::InvalidFrame);
    }
    if bytes.len() > limit {
        return Err(PolicyRescueError::FrameTooLarge {
            actual: bytes.len(),
        });
    }
    serde_json::from_slice(bytes).map_err(|_| PolicyRescueError::InvalidFrame)
}

/// Returns `true` iff `relay_url` is permitted to carry policy rescue control
/// traffic under `local_policy`.
///
/// A relay whose `DataRelay` role is disabled remains allowed as long as its
/// `Signaling` role is enabled. A relay whose `Signaling` role is disabled (or
/// when all external `IrohRelay` signaling rules are disabled) is refused.
fn rescue_relay_key(raw: &str) -> String {
    if miocube_types::network_policy::is_official_iroh_relay_url(raw) {
        canonical_url_key(miocube_types::network_policy::OFFICIAL_IROH_RELAY_URL)
    } else {
        canonical_url_key(raw)
    }
}

pub fn relay_allowed_for_rescue(local_policy: &NetworkAccessPolicy, relay_url: &str) -> bool {
    let target = rescue_relay_key(relay_url);
    if target.is_empty() {
        return false;
    }

    let resolve_rule_url = |raw: &str| -> String {
        let trimmed = raw.trim();
        let resolved = local_policy
            .custom_nodes
            .iter()
            .find(|node| node.id == trimmed)
            .map(|node| node.url.as_str())
            .unwrap_or(trimmed);
        rescue_relay_key(resolved)
    };

    let mut any_iroh_signaling_enabled = false;
    let mut matched_signaling_rule = false;
    let mut matched_signaling_enabled = false;

    for rule in &local_policy.signaling {
        if rule.kind != SignalingTransportKind::IrohRelay {
            continue;
        }
        if rule.enabled {
            any_iroh_signaling_enabled = true;
        }
        if let Some(url) = &rule.url
            && resolve_rule_url(url) == target
        {
            matched_signaling_rule = true;
            if rule.enabled {
                matched_signaling_enabled = true;
            }
        }
    }

    if matched_signaling_rule {
        return matched_signaling_enabled;
    }
    if !any_iroh_signaling_enabled {
        return false;
    }

    // If the relay is explicitly disabled as a data relay and was not given an
    // explicit enabled signaling rule, refuse rescue over it.
    let explicitly_disabled_data_relay = local_policy.data_relays.iter().any(|rule| {
        matches!(
            rule,
            DataRelayRule::ExternalRelay { url, enabled: false }
                if resolve_rule_url(url) == target
        )
    });
    !explicitly_disabled_data_relay
}

/// Verifies that no active relay path on `connection` uses an external relay
/// whose `Signaling` role is disabled in `local_policy`.
pub fn ensure_connection_relay_allowed<C: AuthenticatedControl + ?Sized>(
    connection: &C,
    local_policy: &NetworkAccessPolicy,
) -> Result<(), PolicyRescueError> {
    for path in connection.paths().iter() {
        if let TransportAddr::Relay(url) = path.remote_addr()
            && !relay_allowed_for_rescue(local_policy, url.as_str())
        {
            return Err(PolicyRescueError::RelaySignalingDisabled(
                url.as_str().to_owned(),
            ));
        }
    }
    Ok(())
}

/// Filters `peer_addr` before dialing policy rescue, dropping any relay whose
/// `Signaling` role is disabled in `local_policy`. Returns
/// [`PolicyRescueError::RelaySignalingDisabled`] if dialing would depend solely
/// on disallowed relays.
pub fn filter_dial_addr_for_rescue(
    peer_addr: &EndpointAddr,
    local_policy: &NetworkAccessPolicy,
) -> Result<EndpointAddr, PolicyRescueError> {
    let mut kept = Vec::with_capacity(peer_addr.addrs.len());
    let mut first_disallowed_relay: Option<String> = None;

    for addr in &peer_addr.addrs {
        match addr {
            TransportAddr::Relay(url) => {
                if relay_allowed_for_rescue(local_policy, url.as_str()) {
                    kept.push(addr.clone());
                } else if first_disallowed_relay.is_none() {
                    first_disallowed_relay = Some(url.as_str().to_owned());
                }
            }
            _ => kept.push(addr.clone()),
        }
    }

    if kept.is_empty()
        && let Some(disallowed) = first_disallowed_relay
    {
        return Err(PolicyRescueError::RelaySignalingDisabled(disallowed));
    }

    Ok(EndpointAddr::new(peer_addr.id).with_addrs(kept))
}

/// Serves one bounded [`RescueRequest`] / [`RescueResponse`] exchange while
/// allowing the caller to asynchronously ingest an `offered_policy` and compute
/// the latest `SignedNetworkPolicy` to return.
pub async fn serve_policy_rescue_with_ingest<C, F, Fut>(
    connection: &C,
    local_policy: &NetworkAccessPolicy,
    on_request: F,
) -> Result<RescueServeOutcome, PolicyRescueError>
where
    C: AuthenticatedControl + ?Sized,
    F: FnOnce(RescueRequest) -> Fut,
    Fut: std::future::Future<Output = Option<SignedNetworkPolicy>>,
{
    if connection.alpn() != POLICY_RESCUE_ALPN {
        connection.close(CLOSE_CODE_WRONG_ALPN, b"wrong-alpn");
        return Err(PolicyRescueError::WrongAlpn);
    }
    if let Err(err) = ensure_connection_relay_allowed(connection, local_policy) {
        connection.close(CLOSE_CODE_RELAY_FORBIDDEN, b"relay-signaling-disabled");
        return Err(err);
    }

    let result = tokio::time::timeout(RESCUE_TIMEOUT, async {
        let exchange = connection
            .accept_control_exchange()
            .await
            .map_err(|err| PolicyRescueError::Transport(err.to_string()))?;

        let raw_req = exchange
            .recv_message(RESCUE_FORMAT)
            .await
            .map_err(map_recv_error)?;
        let request: RescueRequest = decode_rescue_frame(&raw_req)?;
        let peer_known_revision = request.known_revision;
        let current_signed = on_request(request).await;

        let signed_policy = current_signed.filter(|signed| signed.revision > peer_known_revision);
        let sent_revision = signed_policy.as_ref().map(|s| s.revision);
        let response = RescueResponse { signed_policy };
        let raw_resp = encode_rescue_frame(&response)?;

        exchange
            .send_message(RESCUE_FORMAT, &raw_resp)
            .await
            .map_err(|err| PolicyRescueError::Transport(format!("server send_message: {err}")))?;
        // Allow the peer a brief grace window to drain the FIN / close cleanly
        // without blocking up to the full 5s RESCUE_TIMEOUT.
        let _ = tokio::time::timeout(
            Duration::from_millis(200),
            connection.revocation_handle().closed(),
        )
        .await;

        Ok(RescueServeOutcome {
            peer_known_revision,
            sent_revision,
        })
    })
    .await;

    let outcome = match result {
        Ok(inner) => inner,
        Err(_) => Err(PolicyRescueError::Timeout),
    };

    match &outcome {
        Ok(_) => connection.close(CLOSE_CODE_DONE, b"policy-rescue-done"),
        Err(_) => connection.close(CLOSE_CODE_PROTOCOL_ERROR, b"policy-rescue-error"),
    }
    outcome
}

/// Serves one regular [`POLICY_SYNC_ALPN`] exchange supporting the full 64 KiB
/// encrypted policy envelope over standard authenticated member control streams.
pub async fn serve_policy_sync_with_ingest<C, F, Fut>(
    connection: &C,
    on_request: F,
) -> Result<RescueServeOutcome, PolicyRescueError>
where
    C: AuthenticatedControl + ?Sized,
    F: FnOnce(RescueRequest) -> Fut,
    Fut: std::future::Future<Output = Option<SignedNetworkPolicy>>,
{
    if connection.alpn() != POLICY_SYNC_ALPN {
        connection.close(CLOSE_CODE_WRONG_ALPN, b"wrong-alpn");
        return Err(PolicyRescueError::WrongAlpn);
    }
    serve_policy_framed(connection, SYNC_FORMAT, MAX_SYNC_FRAME_BYTES, on_request).await
}

async fn serve_policy_framed<C, F, Fut>(
    connection: &C,
    format: ControlMessageFormat,
    limit: usize,
    on_request: F,
) -> Result<RescueServeOutcome, PolicyRescueError>
where
    C: AuthenticatedControl + ?Sized,
    F: FnOnce(RescueRequest) -> Fut,
    Fut: std::future::Future<Output = Option<SignedNetworkPolicy>>,
{
    let result = tokio::time::timeout(RESCUE_TIMEOUT, async {
        let exchange = connection
            .accept_control_exchange()
            .await
            .map_err(|err| PolicyRescueError::Transport(err.to_string()))?;

        let raw_req = exchange.recv_message(format).await.map_err(map_recv_error)?;
        let request: RescueRequest = decode_frame_with_limit(&raw_req, limit)?;
        let peer_known_revision = request.known_revision;
        let current_signed = on_request(request).await;

        let signed_policy = current_signed.filter(|signed| signed.revision > peer_known_revision);
        let sent_revision = signed_policy.as_ref().map(|s| s.revision);
        let response = RescueResponse { signed_policy };
        let raw_resp = encode_frame_with_limit(&response, limit)?;

        exchange
            .send_message(format, &raw_resp)
            .await
            .map_err(|err| PolicyRescueError::Transport(format!("server send_message: {err}")))?;
        let _ = tokio::time::timeout(
            Duration::from_millis(200),
            connection.revocation_handle().closed(),
        )
        .await;

        Ok(RescueServeOutcome {
            peer_known_revision,
            sent_revision,
        })
    })
    .await;

    let outcome = match result {
        Ok(inner) => inner,
        Err(_) => Err(PolicyRescueError::Timeout),
    };

    match &outcome {
        Ok(_) => connection.close(CLOSE_CODE_DONE, b"policy-sync-done"),
        Err(_) => connection.close(CLOSE_CODE_PROTOCOL_ERROR, b"policy-sync-error"),
    }
    outcome
}

/// Performs one full-size [`POLICY_SYNC_ALPN`] exchange on an already-connected
/// member control connection.
#[allow(clippy::too_many_arguments)]
pub async fn exchange_policy_sync<C: AuthenticatedControl + ?Sized>(
    connection: &C,
    known_revision: u64,
    offered_policy: Option<SignedNetworkPolicy>,
    expected_network_id: NetworkId,
    expected_genesis_root: VerifyingKeyId,
    expected_secret_generation: u64,
    admission_secret: &AdmissionSecret,
) -> Result<Option<(SignedNetworkPolicy, NetworkAccessPolicy)>, PolicyRescueError> {
    if connection.alpn() != POLICY_SYNC_ALPN {
        connection.close(CLOSE_CODE_WRONG_ALPN, b"wrong-alpn");
        return Err(PolicyRescueError::WrongAlpn);
    }
    let is_push = offered_policy.is_some();
    let result = tokio::time::timeout(RESCUE_TIMEOUT, async {
        let exchange = connection
            .open_control_exchange()
            .await
            .map_err(|err| PolicyRescueError::Transport(format!("open_control_exchange: {err}")))?;

        let raw_req = encode_frame_with_limit(
            &RescueRequest {
                known_revision,
                offered_policy,
            },
            MAX_SYNC_FRAME_BYTES,
        )?;
        exchange
            .send_message(SYNC_FORMAT, &raw_req)
            .await
            .map_err(|err| PolicyRescueError::Transport(format!("send_message: {err}")))?;

        let raw_resp = exchange
            .recv_message(SYNC_FORMAT)
            .await
            .map_err(map_recv_error)?;
        let response: RescueResponse = decode_frame_with_limit(&raw_resp, MAX_SYNC_FRAME_BYTES)?;

        let Some(signed) = response.signed_policy else {
            return Ok(None);
        };
        if signed.revision <= known_revision {
            if is_push {
                return Ok(None);
            }
            return Err(PolicyRescueError::Policy(NetworkPolicyError::StaleRevision {
                current: known_revision,
                incoming: signed.revision,
            }));
        }
        let decrypted = signed.verify_and_decrypt(
            expected_network_id,
            expected_genesis_root,
            expected_secret_generation,
            admission_secret,
        )?;
        Ok(Some((signed, decrypted)))
    })
    .await;

    let outcome = match result {
        Ok(inner) => inner,
        Err(_) => Err(PolicyRescueError::Timeout),
    };

    match &outcome {
        Ok(_) => connection.close(CLOSE_CODE_DONE, b"policy-sync-done"),
        Err(_) => connection.close(CLOSE_CODE_PROTOCOL_ERROR, b"policy-sync-error"),
    }
    outcome
}

/// Serves exactly one bounded [`RescueRequest`] / [`RescueResponse`] exchange on
/// `connection` and immediately closes the QUIC connection afterwards.
pub async fn serve_policy_rescue<C: AuthenticatedControl + ?Sized>(
    connection: &C,
    local_policy: &NetworkAccessPolicy,
    current_signed_policy: Option<&SignedNetworkPolicy>,
) -> Result<RescueServeOutcome, PolicyRescueError> {
    let snapshot = current_signed_policy.cloned();
    serve_policy_rescue_with_ingest(connection, local_policy, move |_| async move { snapshot })
        .await
}

/// Performs one bounded [`RescueRequest`] / [`RescueResponse`] exchange (with an
/// optional pushed `offered_policy`) over an already-connected
/// `POLICY_RESCUE_ALPN` QUIC connection, verifies any returned policy, and
/// closes the connection immediately afterwards.
#[allow(clippy::too_many_arguments)]
pub async fn exchange_policy_rescue<C: AuthenticatedControl + ?Sized>(
    connection: &C,
    local_policy: &NetworkAccessPolicy,
    known_revision: u64,
    offered_policy: Option<SignedNetworkPolicy>,
    expected_network_id: NetworkId,
    expected_genesis_root: VerifyingKeyId,
    expected_secret_generation: u64,
    admission_secret: &AdmissionSecret,
) -> Result<Option<(SignedNetworkPolicy, NetworkAccessPolicy)>, PolicyRescueError> {
    if connection.alpn() != POLICY_RESCUE_ALPN {
        connection.close(CLOSE_CODE_WRONG_ALPN, b"wrong-alpn");
        return Err(PolicyRescueError::WrongAlpn);
    }
    if let Err(err) = ensure_connection_relay_allowed(connection, local_policy) {
        connection.close(CLOSE_CODE_RELAY_FORBIDDEN, b"relay-signaling-disabled");
        return Err(err);
    }

    let is_push = offered_policy.is_some();
    let result = tokio::time::timeout(RESCUE_TIMEOUT, async {
        let exchange = connection
            .open_control_exchange()
            .await
            .map_err(|err| PolicyRescueError::Transport(format!("open_control_exchange: {err}")))?;

        let raw_req = encode_rescue_frame(&RescueRequest {
            known_revision,
            offered_policy,
        })?;
        exchange
            .send_message(RESCUE_FORMAT, &raw_req)
            .await
            .map_err(|err| PolicyRescueError::Transport(format!("send_message: {err}")))?;

        let raw_resp = exchange
            .recv_message(RESCUE_FORMAT)
            .await
            .map_err(map_recv_error)?;
        let response: RescueResponse = decode_rescue_frame(&raw_resp)?;

        let Some(signed) = response.signed_policy else {
            return Ok(None);
        };
        if signed.revision <= known_revision {
            if is_push {
                return Ok(None);
            }
            return Err(PolicyRescueError::Policy(NetworkPolicyError::StaleRevision {
                current: known_revision,
                incoming: signed.revision,
            }));
        }
        let decrypted = signed.verify_and_decrypt(
            expected_network_id,
            expected_genesis_root,
            expected_secret_generation,
            admission_secret,
        )?;
        Ok(Some((signed, decrypted)))
    })
    .await;

    let outcome = match result {
        Ok(inner) => inner,
        Err(_) => Err(PolicyRescueError::Timeout),
    };

    match &outcome {
        Ok(_) => connection.close(CLOSE_CODE_DONE, b"policy-rescue-done"),
        Err(_) => connection.close(CLOSE_CODE_PROTOCOL_ERROR, b"policy-rescue-error"),
    }
    outcome
}

/// Performs exactly one bounded [`RescueRequest`] / [`RescueResponse`] exchange
/// over an already-connected `POLICY_RESCUE_ALPN` QUIC connection, verifies the
/// Genesis Ed25519 signature and [`AdmissionSecret`] decryption before
/// accepting, and closes the connection immediately afterwards.
#[allow(clippy::too_many_arguments)]
pub async fn request_policy_rescue<C: AuthenticatedControl + ?Sized>(
    connection: &C,
    local_policy: &NetworkAccessPolicy,
    known_revision: u64,
    expected_network_id: NetworkId,
    expected_genesis_root: VerifyingKeyId,
    expected_secret_generation: u64,
    admission_secret: &AdmissionSecret,
) -> Result<Option<(SignedNetworkPolicy, NetworkAccessPolicy)>, PolicyRescueError> {
    exchange_policy_rescue(
        connection,
        local_policy,
        known_revision,
        None,
        expected_network_id,
        expected_genesis_root,
        expected_secret_generation,
        admission_secret,
    )
    .await
}

/// Dials `peer_addr` with [`POLICY_RESCUE_ALPN`] after filtering out any relay
/// whose `Signaling` role is disabled in `local_policy`, runs one bounded
/// policy rescue exchange, and closes the QUIC connection immediately.
#[allow(clippy::too_many_arguments)]
pub async fn dial_and_request_policy_rescue(
    endpoint: &Endpoint,
    peer_addr: EndpointAddr,
    local_policy: &NetworkAccessPolicy,
    known_revision: u64,
    expected_network_id: NetworkId,
    expected_genesis_root: VerifyingKeyId,
    expected_secret_generation: u64,
    admission_secret: &AdmissionSecret,
) -> Result<Option<(SignedNetworkPolicy, NetworkAccessPolicy)>, PolicyRescueError> {
    let filtered = filter_dial_addr_for_rescue(&peer_addr, local_policy)?;
    let connection = tokio::time::timeout(
        RESCUE_TIMEOUT,
        endpoint.connect(filtered, POLICY_RESCUE_ALPN),
    )
    .await
    .map_err(|_| PolicyRescueError::Timeout)?
    .map_err(|err| PolicyRescueError::Transport(format!("connect: {err}")))?;

    request_policy_rescue(
        &connection,
        local_policy,
        known_revision,
        expected_network_id,
        expected_genesis_root,
        expected_secret_generation,
        admission_secret,
    )
    .await
}

fn map_recv_error(err: std::io::Error) -> PolicyRescueError {
    if err.kind() == std::io::ErrorKind::InvalidData {
        PolicyRescueError::FrameTooLarge {
            actual: MAX_RESCUE_FRAME_BYTES + 1,
        }
    } else {
        PolicyRescueError::Transport(format!("recv_message: {err}"))
    }
}

fn canonical_url_key(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use miocube_types::{
        DigestId,
        network_policy::{OFFICIAL_IROH_RELAY_URL, SignalingRule},
    };

    #[test]
    fn encode_and_decode_reject_frames_above_4kib() {
        let oversized = vec![b'x'; MAX_RESCUE_FRAME_BYTES + 1];
        assert!(matches!(
            decode_rescue_frame::<RescueRequest>(&oversized),
            Err(PolicyRescueError::FrameTooLarge { actual }) if actual == MAX_RESCUE_FRAME_BYTES + 1
        ));

        let fake_signed = SignedNetworkPolicy {
            network_id: NetworkId {
                root: VerifyingKeyId::from_bytes([1; 32]),
                genesis: DigestId::from_bytes([2; 32]),
            },
            genesis_signer: VerifyingKeyId::from_bytes([1; 32]),
            revision: 1,
            secret_generation: 1,
            nonce: [3; 24],
            ciphertext: vec![0xAB; MAX_RESCUE_FRAME_BYTES],
            signature: vec![0xCD; 64],
        };
        let err = encode_rescue_frame(&RescueResponse {
            signed_policy: Some(fake_signed),
        })
        .unwrap_err();
        assert!(matches!(err, PolicyRescueError::FrameTooLarge { .. }));
    }

    #[test]
    fn relay_allowed_for_rescue_honors_signaling_role_independently_of_data_relay() {
        let mut policy = NetworkAccessPolicy::default_official();
        // Disabling DataRelay while keeping Signaling enabled still permits rescue.
        for rule in &mut policy.data_relays {
            if let DataRelayRule::ExternalRelay { enabled, .. } = rule {
                *enabled = false;
            }
        }
        assert!(relay_allowed_for_rescue(&policy, OFFICIAL_IROH_RELAY_URL));

        // Disabling the relay's Signaling role as well blocks rescue.
        for rule in &mut policy.signaling {
            if rule.kind == SignalingTransportKind::IrohRelay {
                rule.enabled = false;
            }
        }
        assert!(!relay_allowed_for_rescue(&policy, OFFICIAL_IROH_RELAY_URL));

        // Explicit custom relay enabled for signaling is allowed while disabled one is blocked.
        policy.signaling.push(SignalingRule {
            kind: SignalingTransportKind::IrohRelay,
            url: Some("https://rescue-ok.example".into()),
            enabled: true,
        });
        assert!(relay_allowed_for_rescue(
            &policy,
            "https://rescue-ok.example/"
        ));
        assert!(!relay_allowed_for_rescue(&policy, OFFICIAL_IROH_RELAY_URL));
    }

    #[test]
    fn filter_dial_addr_drops_disallowed_relays_and_fails_when_none_remain() {
        let mut policy = NetworkAccessPolicy::default_official();
        for rule in &mut policy.signaling {
            if rule.kind == SignalingTransportKind::IrohRelay {
                rule.enabled = false;
            }
        }
        let id = iroh::SecretKey::from_bytes(&[9; 32]).public();
        let relay_only = EndpointAddr::new(id)
            .with_relay_url(OFFICIAL_IROH_RELAY_URL.parse().unwrap());
        assert!(matches!(
            filter_dial_addr_for_rescue(&relay_only, &policy),
            Err(PolicyRescueError::RelaySignalingDisabled(_))
        ));

        let ip: std::net::SocketAddr = "127.0.0.1:4444".parse().unwrap();
        let mixed = relay_only.with_ip_addr(ip);
        let filtered = filter_dial_addr_for_rescue(&mixed, &policy).expect("keeps IP path");
        assert!(filtered.relay_urls().next().is_none());
        assert_eq!(filtered.ip_addrs().copied().collect::<Vec<_>>(), vec![ip]);
    }
}
