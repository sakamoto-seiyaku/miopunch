//! Bounded private relay validation on the authenticated original M.
//! Negotiation runs on the already authenticated original QUIC connection.
use std::io;

use iroh::{
    RelayUrl,
    endpoint::{ControlExchange, ControlMessageFormat},
};

const MAX_RELAY_CANDIDATES: usize = 4;
const MAX_RELAY_OFFER_BYTES: usize = 1024;

/// Pack published, locally permitted relay URLs in enumeration order.
pub fn pack_relay_offer<'a>(
    permitted: impl IntoIterator<Item = &'a RelayUrl>,
) -> io::Result<Vec<RelayUrl>> {
    let mut offer = Vec::new();
    let mut bytes = 2; // JSON array brackets
    for url in permitted {
        if offer.contains(url) {
            continue;
        }
        let item = serde_json::to_vec(url).map_err(io::Error::other)?;
        let next = bytes + usize::from(!offer.is_empty()) + item.len();
        if next <= MAX_RELAY_OFFER_BYTES {
            offer.push(url.clone());
            bytes = next;
            if offer.len() == MAX_RELAY_CANDIDATES {
                break;
            }
        }
    }
    Ok(offer)
}

/// Relay candidate exchange shared by the native and browser adapters.
/// Its private stream belongs to the already authenticated original M.
pub struct RelayValidation {
    pub candidates: Vec<RelayUrl>,
    pub stream_id: String,
    exchange: ControlExchange,
    stable_id: usize,
    binding: [u8; 32],
}
pub struct RelayContinuity {
    pub stable_unchanged: bool,
    pub binding_unchanged: bool,
}

fn relay_binding(
    connection: &(impl crate::control_protocol::AuthenticatedControl + ?Sized),
) -> io::Result<[u8; 32]> {
    let mut binding = [0; 32];
    connection
        .export_keying_material(&mut binding, b"miopunch/member-path-continuity/1", b"")
        .map_err(|_| io::Error::other("original member exporter unavailable"))?;
    Ok(binding)
}

impl RelayValidation {
    pub async fn begin(
        connection: &(impl crate::control_protocol::AuthenticatedControl + ?Sized),
        local: Vec<RelayUrl>,
    ) -> io::Result<Self> {
        let stable_id = connection.stable_id();
        let binding = relay_binding(connection)?;
        let exchange = if connection.side().is_client() {
            connection.open_control_exchange().await?
        } else {
            connection.accept_control_exchange().await?
        };
        let encoded = serde_json::to_vec(&local).map_err(io::Error::other)?;
        if local.len() > MAX_RELAY_CANDIDATES || encoded.len() > MAX_RELAY_OFFER_BYTES {
            return Err(io::Error::other("relay candidate message too large"));
        }
        let format = ControlMessageFormat::LengthPrefixed16 {
            maximum: MAX_RELAY_OFFER_BYTES,
        };
        exchange.send_message(format, &encoded).await?;
        let candidates = async {
            let encoded = exchange.recv_message(format).await?;
            let candidates: Vec<RelayUrl> =
                serde_json::from_slice(&encoded).map_err(io::Error::other)?;
            if candidates.len() > MAX_RELAY_CANDIDATES {
                return Err(io::Error::other("too many peer relay candidates"));
            }
            Ok(candidates)
        }
        .await;
        let candidates = match candidates {
            Ok(candidates) => candidates,
            Err(error) => {
                // The original SendStream drop finished its already written
                // candidate reply even when the peer offer was rejected.
                // Preserve that FIN instead of resetting those valid bytes.
                let _ = exchange.finish_send().await;
                return Err(error);
            }
        };
        Ok(Self {
            candidates,
            stream_id: exchange.id().to_string(),
            exchange,
            stable_id,
            binding,
        })
    }

    pub fn select_relay(&self, permits: impl Fn(&RelayUrl) -> bool) -> io::Result<RelayUrl> {
        self.candidates
            .iter()
            .find(|url| permits(url))
            .cloned()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "no locally permitted relay in peer's offer (up to 4 candidates)",
                )
            })
    }

    /// One-byte bilateral confirmation inside the common coordinator exchange.
    /// Only the boolean continuity result may enter diagnostics.
    pub async fn finish(
        self,
        connection: &(impl crate::control_protocol::AuthenticatedControl + ?Sized),
        validation: io::Result<()>,
    ) -> io::Result<RelayContinuity> {
        let format = ControlMessageFormat::EndTerminated { maximum: 1 };
        self.exchange
            .send_message(format, &[u8::from(validation.is_ok())])
            .await?;
        let peer = self.exchange.recv_message(format).await?;
        validation?;
        if peer != [1] {
            return Err(io::Error::other("relay validation failed at peer"));
        }
        let stable_unchanged = connection.stable_id() == self.stable_id;
        let binding_unchanged = relay_binding(connection)? == self.binding;
        if !stable_unchanged || !binding_unchanged {
            return Err(io::Error::other("relay original member continuity changed"));
        }
        Ok(RelayContinuity {
            stable_unchanged,
            binding_unchanged,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offer_skips_duplicates_and_nonfitting_items_without_losing_later_candidates() {
        let short: RelayUrl = "https://short.test/".parse().unwrap();
        let base = "https://relay.test/";
        // Two strings, two pairs of quotes, one comma and two brackets.
        let padding = 1024 - base.len() - 1 - short.as_str().len() - 7;
        let padded = |n| {
            format!("{base}{}/", "x".repeat(n))
                .parse::<RelayUrl>()
                .unwrap()
        };
        let exact = padded(padding);
        let one_over = padded(padding + 1);
        let too_long = padded(1024);
        let offer = pack_relay_offer([&too_long, &short, &short, &one_over, &exact]).unwrap();
        assert_eq!(offer, [short, exact]);
        assert_eq!(serde_json::to_vec(&offer).unwrap().len(), 1024);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn relay_exchange_obeys_the_single_offer_and_confirmation_wire() {
        use iroh::{Endpoint, endpoint::presets};
        use std::{net::Ipv4Addr, time::Duration};

        const ALPN: &[u8] = b"miocube/relay-offer-test/1";
        let endpoint = || async {
            Endpoint::builder(presets::Minimal)
                .clear_ip_transports()
                .bind_addr((Ipv4Addr::LOCALHOST, 0))
                .unwrap()
                .clear_relay_transports()
                .alpns(vec![ALPN.to_vec()])
                .bind()
                .await
                .unwrap()
        };
        let (client, server) = tokio::join!(endpoint(), endpoint());
        tokio::time::timeout(Duration::from_secs(5), async {
            let (local, peer) = tokio::join!(client.connect(server.addr(), ALPN), async {
                server.accept().await.unwrap().await
            });
            let (local, peer) = (local.unwrap(), peer.unwrap());
            let published: Vec<RelayUrl> = (1..=5)
                .map(|n| format!("https://relay-{n}.test/").parse().unwrap())
                .collect();
            let offer = pack_relay_offer(&published).unwrap();
            let four = serde_json::to_vec(&published[..4]).unwrap();
            for permitted in [&published[3], &published[4]] {
                let expected_ack = u8::from(permitted == &published[3]);
                let updated = async {
                    let exchange = RelayValidation::begin(&local, offer.clone()).await.unwrap();
                    let result = exchange.select_relay(|url| url == permitted);
                    exchange.finish(&local, result.map(|_| ())).await
                };
                // Speak the original wire directly: one length-prefixed array
                // followed by exactly one confirmation byte and FIN.
                let legacy = async {
                    let (mut send, mut recv) = peer.accept_bi().await.unwrap();
                    let mut prefix = [0; 2];
                    recv.read_exact(&mut prefix).await.unwrap();
                    let mut received = vec![0; usize::from(u16::from_be_bytes(prefix))];
                    recv.read_exact(&mut received).await.unwrap();
                    assert_eq!(received, four);
                    send.write_all(&prefix).await.unwrap();
                    send.write_all(&four).await.unwrap();
                    send.write_all(&[1]).await.unwrap();
                    send.finish().unwrap();
                    assert_eq!(recv.read_to_end(1).await.unwrap(), [expected_ack]);
                };
                let (result, ()) = tokio::join!(updated, legacy);
                if expected_ack == 1 {
                    let continuity = result.unwrap();
                    assert!(continuity.stable_unchanged && continuity.binding_unchanged);
                } else {
                    let error = result.err().unwrap();
                    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
                    assert_eq!(
                        error.to_string(),
                        "no locally permitted relay in peer's offer (up to 4 candidates)"
                    );
                }
            }

            let mut oversized = four;
            oversized.resize(1025, b' '); // Valid JSON, invalid frame size.
            for invalid in [serde_json::to_vec(&published).unwrap(), oversized] {
                let legacy = async {
                    let (mut send, mut recv) = peer.accept_bi().await.unwrap();
                    let mut frame = (invalid.len() as u16).to_be_bytes().to_vec();
                    frame.extend_from_slice(&invalid);
                    send.write_all(&frame).await.unwrap();
                    send.finish().unwrap();
                    assert_eq!(recv.read_to_end(4).await.unwrap(), b"\0\x02[]");
                };
                let (result, ()) = tokio::join!(RelayValidation::begin(&local, vec![]), legacy);
                assert!(result.is_err());
            }
        })
        .await
        .unwrap();
        tokio::join!(client.close(), server.close());
    }
}
