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

The 0.20.3 manifests, including the `netwatch` requirement `0.20.3`, and
the upstream tests are unchanged. The two-file downstream patch contains
no separate unit-test changes.
