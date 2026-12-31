# Domain Docs

This is a single-context repository (no `GLOSSARY-MAP.md`), aligned with the
`domain-modeling` and `to-spec` workflow. Before exploring code, designing
changes, or writing tickets, read [GLOSSARY.md](../../GLOSSARY.md) and
[docs/adr/README.md](../adr/README.md).

## Five-Module Isomorphism

The repository's living domain artifacts share one aligned five-module structure
so concepts and architectural decisions map 1-to-1:

1. **Identity, Membership & Access** (`Identity`)
2. **Member Networking, Control Plane & Relay** (`Network`)
3. **Application Services & Collaboration** (`Services`)
4. **Client, Platform Hosts & Diagnostics** (`Client & Hosts`)
5. **Architecture, Dependencies & Security** (`Architecture & Security`)

- [GLOSSARY.md](../../GLOSSARY.md) owns canonical domain terms and `_Avoid_` synonyms (1–2 sentence pure domain definitions only; never store implementation paths, struct names, or behavioral specs in the glossary).
- [ADRs](../adr/README.md) record hard-to-reverse architectural trade-offs, boundary invariants, and rejected alternatives. Never leave overturned or erroneous historical rules inside active ADRs.
- [Cartographer](issue-tracker.md) (`MIO-*`) owns feature specifications (`/to-spec`), user stories, delivery scope, dependencies, acceptance criteria, and live work state (team `MIO`). Do not re-create a static `docs/specs/` tree in the repository.

## Glossary & Vocabulary Discipline

- Use canonical terms from [GLOSSARY.md](../../GLOSSARY.md) consistently in code, ADRs, tests, and Cartographer `MIO-*` specs/issues.
- Never use terms listed under `_Avoid_` in [GLOSSARY.md](../../GLOSSARY.md) for the same concept; when reviewing or discussing, challenge fuzzy or conflicting terms immediately.
- When a new domain term settles, add it inline to the matching module section of [GLOSSARY.md](../../GLOSSARY.md) (one term per entry, with `_Avoid_` whenever overloaded synonyms exist).
- Root [CONTEXT.md](../../CONTEXT.md) is only a thin redirect stub for legacy skills; always read and update [GLOSSARY.md](../../GLOSSARY.md).

## ADR Rules

- **Flat storage, grouped index:** Store active ADRs directly under `docs/adr/NNNN-slug.md` (flat numbering, compatible with automated max-number scans) and group them under the five modules in [docs/adr/README.md](../adr/README.md).
- **Monotonic numbering:** Assign a new ADR number as `max(docs/adr/, archive/adr-superseded/) + 1`. Never reuse retired or superseded numbers.
- **Create ADRs sparingly:** Record a new ADR only when a choice is (1) hard to reverse, (2) surprising without context, and (3) the outcome of a real trade-off among genuine alternatives.
- **Clean updates vs. superseding:** When refining or fixing an ADR in place, write the current authoritative decision cleanly without leaving overturned designs or stale workarounds inside the active record. When a decision is retired or consolidated into a newer ADR, mark the older record `Status: superseded by ADR-NNNN` at the top, move it to `archive/adr-superseded/` (preserving a redirect row in [docs/adr/README.md](../adr/README.md)), and update active cross-references.
- **Contradicting an existing ADR:** Never silently override an accepted ADR. When a new design conflicts with one, call it out explicitly using:
  `_Contradicts ADR-NNNN (<short decision summary>), but worth reopening because <new evidence or constraint>._`
  If no accepted decision resolves a contradiction between docs, surface it rather than picking whichever text looks newer.

## Research, Evidence & Historical Archive

- Primary technical studies belong in [docs/research/README.md](../research/README.md). Research findings and passing probes are **not** product decisions until explicitly adopted into ADRs or Cartographer specs.
- Dated verification summaries under [docs/evidence/README.md](../evidence/README.md) qualify only the entry point and conditions they tested.
- Historical design drafts, superseded ADRs (`archive/adr-superseded/`), retired static specs (`archive/specs-retired-2026-12-31/`), 2026 ticket logs (`archive/notes-2026/`), the Plane `MIOPUNCH` offline archive (`archive/plane-miopunch-export/`), and the retired Go/Android/OpenSpec workspace (`archive/legacy-go-openspec-2026-09-28/`) live under [archive/README.md](../../archive/README.md). Consult them for lineage only, never as active implementation constraints. Work state belongs in Cartographer, not repository Markdown.
