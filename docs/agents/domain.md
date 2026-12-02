# Domain Docs

This is a single-context repository. Start with the [module specifications](../specs/README.md)
for current behavior and [the glossary](../../GLOSSARY.md) for shared terms. [ADRs](../adr/README.md)
explain architectural trade-offs. [Plane](issue-tracker.md) owns user stories, delivery scope,
end-to-end acceptance and work state. A dated result qualifies only the entry and conditions it tested.

When a domain term is settled, define it in the glossary, one term per entry.
Keep behavioral conditions and defaults in their owning module.

When changing a rule, edit its owning module, remove superseded instructions and update the
affected acceptance criteria in the same change. A cross-module flow links to the module that
defines each result. Keep the story intact; do not copy the whole contract into each consumer.
When a decision changes, revise its existing ADR in place and keep its number and links stable.
Record a new ADR only for a distinct consequential trade-off not covered by an existing record.
If no accepted decision resolves a contradiction, surface it rather than choosing the newest text.

For the history of a design, follow its ADR or the [archive](../../archive/README.md).
Research suggestions and successful probes are not new product decisions.

The Go/Android code, former decisions, OpenSpec files, and old agent prompts
under `archive/legacy-go-openspec-2026-09-28/` are historical. Consult them
when investigating lineage, not as implementation constraints. Work state
belongs to Plane, not repository docs.
