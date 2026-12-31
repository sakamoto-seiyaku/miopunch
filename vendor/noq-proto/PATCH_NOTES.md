# MioCube `noq-proto` 1.6.0 vendor patch

This tree combines the custom 1.3.0 fork with upstream 1.6.0, whose
`.cargo_vcs_info.json` identifies commit `e7ccaf74afc63b29003f48c817cb6ac4260684a9`.
The fork's earlier changes and their contracts are recorded in [UPSTREAM.md](UPSTREAM.md).
`Cargo.lock` is intentionally excluded from this vendored crate.

## Connection and stream integration

- Connection-specific helpers and local fields are grouped in
  `src/connection/miocube_ext.rs` and `MiocubeConnFields`; `client_hello.rs`,
  `streams/credit.rs` and `packet_witness.rs` remain separate modules.
- The 1.6 `StreamAffinity` API uses the existing per-path ordered stream
  queues. `Sticky` temporarily overrides a business route, `Any` restores it,
  and `Block` suppresses STREAM frames without discarding the route. Retiring a
  path releases sticky affinities and requeues unacknowledged STREAM metadata.
  The existing member-credit frame and control reserve are retained.
- Explicit `set_incremental` uses the 1.6 ordering rules. The previous
  `send_fairness(false)` interrupted-stream behavior remains the default for
  callers that do not explicitly set the incremental flag.
- A finished or reset send stream reports `ClosedStream` even when flow control
  is blocked, preserving the previous write error contract.
- Local socket identity, multi-slot transmits, QNT per-family probe pauses,
  adaptive loss handling, same-path ACK accounting, the late-wakeup pacer,
  and the fork's BBRv3 changes are carried forward. The BBRv3 rounding calls
  use upstream's `math::round`, which delegates to `f64::round`.
- Validated but unqualified paths can send fresh PINGs and immediate ACKs;
  ordinary frames remain gated until the application permits the path.
- Paths over WebRTC DataChannel custom transport (`TRANSPORT_ID = 0x6d696f727463`,
  `"miortc"`) automatically pin `MtuDiscovery::set_initial_cap(1160, 1100, true)`
  so inner QUIC datagrams stay below outer `dcSCTP` `1191B` fragmentation limits,
  leaving native UDP/TCP paths at `1452B`.
- `query_local_egress_cap` / `query_local_egress_cap_all` and
  `MtuDiscovery::set_local_egress_cap` apply bidirectional local interface egress
  MTU clamping (including caps `>= 1200B` for interfaces such as `NlMtu = 1400`),
  preventing `WSAEMSGSIZE` without consuming the cap on probe retries.
- Sub-base (`< 1200B`) PLPMTU step-down (`SUB_BASE_PLPMTU_STEPS`,
  `proven_sub_base_cap`, `LOW_MTU_TUPLE_TTL = 120s`, and 60 s recovery probing)
  is enabled only on IPv4 and disabled on IPv6 (RFC 8200 / RFC 9000); IPv4
  `next_off_path_response_pad_size` requires 4 consecutive losses before stepping
  down.
- `SentPacket.is_mtud_probe` and `InFlight::non_probe_ack_eliciting` separate
  pure MTUD probes from business ACK-eliciting flight accounting so unselected
  secondary probes do not fabricate suspect paths; `on_transmit_msg_too_big`
  discards pure MTUD probes before `on_msg_too_big`, and
  `Bbr3::on_packet_discarded` decrements `in_flight` to prevent phantom
  congestion or underflow.
- In `send_off_path_response`, reciprocal off-path `PATH_CHALLENGE` probes on
  the QUIC Client are gated against synthetic mapped custom-transport prefixes
  (`fd15:070a:510b::/48`), remote endpoints whose paths have already been
  abandoned on this connection (`abandoned_paths`), and `nat_traversal_probe_gate`
  so legitimate 1-RTT peer-reflexive (`prflx`) bindings across NAT66 or
  downstream LAN routers promote into `open_nat_traversed_paths` while closed
  `Overlay` paths never self-reopen on late probe frames.

## Upstream protocol fixes

The 1.6 first-packet handler closes and arms the drain timer before processing
any remaining coalesced packets, and the packet handler discards packets in a
draining or drained connection before decryption. These retain the fix for
GHSA-58v7-prvq-5462 described in the [iroh 1.6.0 release notes](https://iroh-computer.vercel.app/blog/iroh-1-6-0).
Upstream's `draining_connection_ignores_coalesced_protocol_violation`,
`draining_connection_ignores_protocol_violation`, and
`close_in_first_packet_drains_after_close_timer` regressions are present.

Upstream's `#![no_std]` preparation is not enabled in this fork: the custom
modules use the standard prelude, and upstream 1.6 itself still requires `std`.

## Integration checks

The workspace dependency pins and lockfile must select the matching 1.6.0
versions. Exercise the affinity, path-retirement retransmission, member-credit,
cross-path ACK, BBRv3 and coalesced-Initial regressions alongside the `noq`
integration tests.
