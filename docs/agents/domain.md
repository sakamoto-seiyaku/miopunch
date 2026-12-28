# Domain Docs

This is a single-context repository (no `GLOSSARY-MAP.md`). Before exploring code,
designing changes, or writing tickets, read [GLOSSARY.md](../../GLOSSARY.md),
[docs/specs/README.md](../specs/README.md), and [docs/adr/README.md](../adr/README.md).

## Five-Module Isomorphism

The three domain artifacts share one aligned five-module structure so concepts,
contracts, and decisions map 1-to-1:

1. **Identity, Membership & Access** (`docs/specs/identity/`)
2. **Member Networking, Control Plane & Relay** (`docs/specs/network/`)
3. **Application Services & Collaboration** (`docs/specs/services/`)
4. **Client, Platform Hosts & Diagnostics** (`docs/specs/client/`)
5. **Architecture, Dependencies & Security** (`docs/specs/architecture/`)

- [Module specifications](../specs/README.md) own current product behavior, defaults, and invariants.
- [GLOSSARY.md](../../GLOSSARY.md) owns canonical terms and `_Avoid_` synonyms (1–2 sentence definitions only; never store implementation parameters or specs in the glossary).
- [ADRs](../adr/README.md) record hard-to-reverse architectural trade-offs and rejected alternatives.
- [Cartographer](issue-tracker.md) owns user stories, delivery scope, dependencies, acceptance, and live work state (team `MIO`).

## Glossary & Vocabulary Discipline

- Use canonical terms from [GLOSSARY.md](../../GLOSSARY.md) consistently in code, specs, ADRs, tests, and Cartographer `MIO-*` issues.
- Never use terms listed under `_Avoid_` in [GLOSSARY.md](../../GLOSSARY.md) for the same concept; when reviewing or discussing, challenge fuzzy or conflicting terms immediately.
- When a new domain term settles, add it inline to the matching module section of [GLOSSARY.md](../../GLOSSARY.md) (one term per entry, with `_Avoid_` whenever overloaded synonyms exist).
- Root [CONTEXT.md](../../CONTEXT.md) is only a thin redirect stub for legacy skills; always read and update [GLOSSARY.md](../../GLOSSARY.md).

## Specification Maintenance

- Keep behavioral rules and defaults in their single owning module under `docs/specs/`.
- When a rule changes, edit its owning spec, remove superseded wording, and update affected acceptance criteria in the same change.
- Cross-module flows link to the owning spec instead of duplicating full contracts across consumers.
- Dated verification summaries under [docs/evidence/README.md](../evidence/README.md) qualify only the entry point and conditions they tested.

## ADR Rules

- **Flat storage, grouped index:** Store active ADRs directly under `docs/adr/NNNN-slug.md` (flat numbering, compatible with automated max-number scans) and group them under the five modules in [docs/adr/README.md](../adr/README.md).
- **Monotonic numbering:** Assign a new ADR number as `max(docs/adr/, archive/adr-superseded/) + 1`. Never reuse retired or superseded numbers.
- **Create ADRs sparingly:** Record a new ADR only when a choice is (1) hard to reverse, (2) surprising without context, and (3) the outcome of a real trade-off among genuine alternatives.
- **In-place refinement vs. superseding:** For minor refinements that preserve the core trade-off, revise the existing ADR in place and keep its number and links stable. When a decision is overturned or consolidated into a newer ADR, mark the older record `Status: superseded by ADR-NNNN` at the top, move it to `archive/adr-superseded/` (preserving a redirect row in [docs/adr/README.md](../adr/README.md)), and update active cross-references.
- **Contradicting an existing ADR:** Never silently override an accepted ADR. When a new design conflicts with one, call it out explicitly using:
  `_Contradicts ADR-NNNN (<short decision summary>), but worth reopening because <new evidence or constraint>._`
  If no accepted decision resolves a contradiction between docs, surface it rather than picking whichever text looks newer.

## Research & Historical Archive

- Primary technical studies belong in [docs/research/README.md](../research/README.md). Research findings and passing probes are **not** product decisions until explicitly adopted into specs/ADRs.
- Historical design drafts, superseded ADRs (`archive/adr-superseded/`), 2026 ticket logs (`archive/notes-2026/`), the Plane `MIOPUNCH` offline archive (`archive/plane-miopunch-export/`), and the retired Go/Android/OpenSpec workspace (`archive/legacy-go-openspec-2026-09-28/`) live under [archive/README.md](../../archive/README.md). Consult them for lineage only, never as active implementation constraints. Work state belongs in Cartographer, not repository Markdown.
