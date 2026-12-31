# MioCube archive

Use the [glossary](../GLOSSARY.md) for canonical domain terms and [ADRs](../docs/adr/README.md) for active architectural decisions. Active user stories and behavioral specs are tracked in Cartographer (`MIO-*`).

## Design history

These dated records preserve the alternatives considered and the conditions observed at the time. To trace a particular decision, start with its [ADR](../docs/adr/README.md).

- **Product and identity:** [September product direction](design-history/2026-09-27-product-mainline-draft.md); [joining, recovery and migration scenarios](design-history/2026-09-28-network-scenario-walkthrough.md).
- **Connections:** [unified connection proposal](notes-2026/2026-10-05-unified-connection-architecture.md); [November connection experiments](design-history/2026-11-17-connection-flow-improvement-design.md).
- **Forks:** [October fork audit](design-history/2026-10-12-iroh-p2panda-fork-change-audit.md); [October compatibility proposals](design-history/2026-10-12-overall-fork-compatibility-plan.md).
- **Client:** [client interaction and shell choices](design-history/2026-10-03-shared-web-client-ui-direction.md); [cross-device collaboration](design-history/2026-11-25-cross-device-collaboration-discussion.md).
- **Field observations:** [October architecture and measurements](design-history/2026-10-12-current-architecture-flow-and-performance-map.md); [November native demo deployment](design-history/2026-11-18-network-demo-deployment.md).

The [design history directory](design-history/) also contains the supporting research and earlier drafts, under their original dates and names. Runtime qualification and reproduction records remain with their [implementation notes](notes-2026/README.md) or under `docs/evidence/`.

## Retired implementations and static specs

- [Earlier POC](_legacy_poc_v0/README.md)
- [Earlier OpenSpec snapshot](openspec-specs/)
- [Go/Android prototype, OpenSpec workspace and lab](legacy-go-openspec-2026-09-28/README.md)
- [Retired 5-module static specs (2026-12-31)](specs-retired-2026-12-31/README.md) — retired upon adopting Matt `domain-modeling` / `to-spec` (`GLOSSARY.md` + `docs/adr/` + Cartographer specs)

## Superseded ADRs and implementation notes

- [Early & merged ADRs (0001–0018, 0024)](adr-superseded/)
- [2026 implementation & validation notes](notes-2026/README.md)
