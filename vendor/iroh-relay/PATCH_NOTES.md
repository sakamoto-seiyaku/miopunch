# MioCube relay patch notes

Based on the crates.io `iroh-relay` 1.6.0 package.

## Relay protocol v3

The client negotiates v3 with capable servers and binds challenge signatures
to the canonical relay URL. Invalid dial URLs now return connection errors.
The bundled server uses upstream's 30-second establishment timeout for
TLS and WebSocket upgrade, with a separate timeout for post-upgrade
authentication and authorization.

To offer v3, configure `relay_urls` with the public URLs clients actually
dial. The relay binary can also derive these URLs from valid TLS hostnames
and a known HTTPS port. The default minimum still accepts older clients;
set `min_protocol_version = "iroh-relay-v3"` to require v3.

## MioCube extensions

- QUIC address discovery defaults to BBRv3; CUBIC and NewReno remain
  selectable. The client can reuse its endpoint's congestion controller and
  passes sender context through to Noq for per-binding observations. QAD
  keeps Initial SNI fragmentation and upstream's stream and datagram limits.
- `ObservationDialAddresses` can override IPv4 and IPv6 destinations
  independently. These addresses do not change resource authorization or
  the relay hostname used for TLS. `RelayConfig` compares `auth_token`
  for live credential hot-reload while redacting bearer tokens in `Debug`.
- Opt-in `[MIO140-RELAY]` diagnostics retain native TLS, WebSocket, and QAD
  timing. Browser connections do not emit these diagnostics.
- Both manifests build the Rust library only. MioCube does not use a relay C
  ABI; the unused Windows DLL previously exceeded the PE export ordinal limit.

## Integration requirements

`QuicClient` uses MioCube's patched Noq 1.6.0
(`Endpoint::connect_with_sender_context`) and Noq Proto 1.6.0
(`ClientConfig::initial_sni_fragmentation`). Use both vendored crates when
resolving the workspace lockfile.

Iroh's relay actor belongs to `vendor/iroh/src/socket/transports/relay/`.
Pass `RelayActorConfig::min_protocol_version` through the actor's connection
options to `ClientBuilder::min_protocol_version` on native and browser.
Keep MioCube's data-relay policy and exact-URL routing: a QUIC path bound to
one relay must not be sent through another relay that happens to know the peer.
Upstream isolates relays by dropping datagrams when the selected egress queue
is full. MioCube's scoped bootstrap also needs the selected relay's
unavailability watch and release checks. Its isolation regression requires a
full relay to return `Poll::Pending` for that route while a healthy relay
continues sending, then accept the pending datagram when space is available.
