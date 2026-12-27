# MioCube socket patch for iroh 1.6.0

- MioCube socket, traversal, transport and remote-state extensions live in `miocube_ext.rs`, `transports_miocube.rs` and `remote_map/remote_state/miocube_ext.rs`. Remote-state admission and path-control messages use a single `MioCube` variant.
- Relay v3 configuration and bounded dispatch are integrated. A full relay queue applies backpressure to its own route without blocking other relays; MioCube resource checks and exact relay bindings remain in effect. Pending pongs are coalesced to bound memory during a ping flood.
- Initial sends have a 16-item limit and a three-second deadline. A blocked relay does not prevent an eligible direct path from sending. The socket retains dynamic GSO limits, local socket identity and path-selection notifications.
- Direct addresses update immediately without data relays, while independently configured QAD observation servers continue to be probed.
- `CustomSender::path_qualification` evaluates one address on one connection. Noq checks it afresh for packet admission and ordinary data. Pending routes allow validation only; qualified shared TCP paths do not grant RTC-style exclusive ownership. Bootstrap and physical I/O remain separate.
- When an old member path becomes suspect after a healthy path was selected, its unacknowledged stream frames are requeued even if the stream has no explicit split-path assignment.
- Noq's `StreamAffinity` implementation belongs to the separate Noq upgrade; the socket retains MioCube's existing per-stream path-selection hooks.

## Integration

`AddressLookupServices` receives both the MioCube resource policy and the endpoint's shared address-lookup metrics.

The standalone iroh library tests include the relay isolation, bounded-Initial, direct-Initial and original MioCube regressions.
- Relay transport residency and live `RelayMapChange` reconciliation support signaling-only relays (`DataRelay || Signaling`), automatically reconnect `ActiveRelayActor` when `RelayConfig.auth_token` changes, expose non-home `RelayStatus` failures, retire non-`DataRelay` relay paths in `commit_data_path`, and sample up to two distinct Anycast `IpAddr`s per observation hostname (deduplicating NAT mapping observations by distinct remote `IpAddr`).
