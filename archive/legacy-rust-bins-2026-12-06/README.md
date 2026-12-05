# Archived Legacy Rust Probe & Story Binaries (2026-12-06)

These historical binaries were moved out of `src/bin/` and removed from
`tools/native/Cargo.toml` so they are no longer compiled or maintained as part
of the default workspace:

- `mio80_offline_removal_signer.rs` — one-off MIO-80 offline removal signer tool
- `miopunch_demo.rs` — legacy October demo wrapper tied to removed `demo/host/`
- `udp_nat_probe.rs` — legacy UDP NAT probe harness
- `udp_observation_probe.rs` — legacy UDP observation probe
- `unified_admission_story.rs` — legacy admission verification story driver
- `unified_maintained_story.rs` — legacy maintained-session story driver
- `unified_native_member.rs` + `unified_native_member/` — legacy native member story driver

They remain here purely as plain-text historical reference.
