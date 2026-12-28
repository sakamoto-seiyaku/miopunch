# Work a decision map in Cartographer

A decision map is a Cartographer issue in team **`MIO`** labelled `wayfinder:map` (locate active maps via `cartographer-ops.sh issue list` rather than hardcoded tracker URLs). Its children use the map's UUID as their native `parent` and carry exactly one label from the `探索` group: `wayfinder:grilling`, `wayfinder:research`, `wayfinder:prototype`, or `wayfinder:task`. The map is an index of settled decisions; open questions live in its children.

## Label boundary (hard rule)

**Never apply triage labels (`ready-for-human`, `ready-for-agent`, `needs-triage`, `needs-info`, `wontfix`, `bug`, `enhancement`, or `maintenance`) to a decision map or any of its children.**

- Triage labels belong exclusively to standalone Backlog implementation/bug tickets (see [triage labels](triage-labels.md)).
- Decision maps and their children resolve *decisions*, not implementation work; they carry only `wayfinder:*` labels and advance through child completion/checklists, native blocking relations, and `assignee` claims.

## Find the next claimable child

Use the global `cartographer-ops` CLI:

```sh
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh label list
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh state list
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh issue list
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh relation list
```

1. Identify the target map (`wayfinder:map` label) and select issues whose `parent` equals the map UUID. Keep **unassigned** children whose workflow state is outside `completed` and `canceled`.
2. Check native blocking relations (`relation list`) where the child is blocked by another issue (including blockers outside the map). A child is on the **frontier** (claimable) only when every blocker is in a `completed` or `canceled` state.
3. Eligibility is determined solely by open state + unassigned + all blockers resolved—never by a triage label.

## Link, claim and resolve

Create children first, then wire native blocking relations (`relation create`) in a second pass. Dependencies are native relations, not body text.

Before working a frontier ticket, **claim it first** by assigning it to the actual maintainer driving the map (`cartographer-ops.sh members`, then `issue update <MIO-NNN>` with `assignee`). Do not invent an agent account. Re-read the ticket and its relations before claiming; never claim all children while charting.

On resolution:

1. Post the answer as a concise resolution comment on the child ticket (`comment create --embed-daily` when appropriate).
2. Close the child ticket (move to `Done`).
3. Append an entry to the map's **Decisions so far** section naming the closed ticket by its title and `MIO-NNN` key plus a one-line gist (for example ``- <closed ticket title> (`MIO-NNN`): <one-line gist>``), and graduate any newly specifiable fog from **Not yet specified** into child tickets.
4. Link generated assets/research branches instead of pasting raw content into the map. Existing repository consensus belongs in **Notes** as baseline evidence, not as a newly resolved ticket.
5. Read back description, labels, parent, state, and relations after mutations.

For general Cartographer commands and tracker conventions, see the [Cartographer guide](issue-tracker.md).
