# MioCube patch to portmapper 0.20.3

Upstream left `src/lib.rs` and `src/nat_pmp.rs` unchanged between 0.19.3
and 0.20.3, so both downstream changes carry forward verbatim.

- **MIOPUNCH-39 — wait for mapping cleanup.** `Client::deactivate_and_wait`
  waits for the service to cancel and join pending creation, release any
  mapping that completed during cancellation, and attempt release of the
  active mapping. A failed renewal withdraws the advertised address and
  attempts to release the earlier lease. The caller sets the shutdown
  deadline; acknowledgment does not confirm gateway deletion.
- **MIOPUNCH-39 / MIOPUNCH-41 — release only the owned NAT-PMP mapping.**
  Once the gateway acknowledges allocation, a guard sends a best-effort
  deletion if the subsequent public-address lookup fails or is cancelled.
  On success, the completed mapping takes over cleanup. Both paths use the
  allocated TCP or UDP protocol and the original nonzero private port, with
  suggested external port and lifetime set to zero (RFC 6886 §3.4).
  A TCP release therefore leaves a same-port UDP mapping alone.
- **Protocol priority, hot reconfiguration, and validation (`lib.rs`,
  `current_mapping.rs`, `mapping.rs`, `nat_pmp.rs`, `pcp.rs`, `upnp.rs`).**
  Enables UPnP, PCP, and NAT-PMP by default with strict
  `PCP -> NAT-PMP -> UPnP` priority; adds `Client::update_config`,
  `Client::update_config_and_wait`, `Client::network_changed`, and
  `MappingProtocol` / `CurrentMapping::active_protocol`; fixes the inverted
  `waker.will_wake` check in `CurrentMapping::poll`; removes the `127.0.0.1`
  gateway fallback; rejects invalid or excluded external IPv4 addresses and
  `lifetime_seconds == 0` (`Error::ZeroLifetime`) in NAT-PMP and PCP; binds
  UPnP SSDP to `(local_ip, 0)` IPv4 with gateway verification and bounded
  timeouts.
- **300 s protocol-unavailability cache (`lib.rs`).** Caches negative probe
  results for `UNAVAILABILITY_TRUST_DURATION` (`300s`) alongside jittered
  acquisition backoff (capped at `240s`) to eliminate repeated SSDP/PMP
  re-probing on gateways without port mapping; `NetworkChanged` and
  `update_config` immediately clear the cache.

The 0.20.3 manifests, including the `netwatch` requirement `0.20.3`, remain
unchanged; unit tests in `lib.rs`, `nat_pmp.rs`, `pcp.rs`, and `upnp.rs`
cover protocol priority, hot config updates, the 300 s unavailability cache,
and validation invariants.
