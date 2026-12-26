# Work a decision map in Plane

A decision map is a Plane work item labelled `wayfinder:map` (locate active maps via `scripts/plane.py` rather than hardcoded tracker URLs). Its children use the map's UUID as their native `parent` and carry exactly one type label: `wayfinder:grilling`, `wayfinder:research`, `wayfinder:prototype`, or `wayfinder:task`. Create type labels only as needed. The map is an index of settled decisions; open questions live in its children.

## Label boundary (hard rule)

**Never apply triage labels (`ready-for-human`, `ready-for-agent`, `needs-triage`, `needs-info`, `wontfix`, `bug`, or `enhancement`) to a decision map or any of its children.**

- Triage labels belong exclusively to standalone Backlog implementation/bug tickets (see [triage labels](triage-labels.md)).
- Decision maps and their children resolve *decisions*, not implementation work; they carry only `wayfinder:*` labels (plus `in-discovery` if a map tracks active discovery state), and advance through child completion/checklists, native `blocked_by` dependency edges, and `assignees` claims.

## Find the next claimable child

From the repository root, use the prefix-matchable repository wrapper `scripts/plane.py` (avoid shell functions or `&&` chains so CLI permission grants apply across invocations):

```sh
rtk proxy python3 scripts/plane.py label list --json
rtk proxy python3 scripts/plane.py work-item list --fields id,sequence_id,name,parent,assignees,state,labels,sort_order --json
rtk proxy python3 scripts/plane.py state list --json
```

1. Identify the target map (`wayfinder:map` label) and select work items whose `parent` equals the map UUID. Keep **unassigned** children whose state is outside the `completed` and `cancelled` groups (resolve state UUIDs from `state list`).
2. For each remaining child, run `rtk proxy python3 scripts/plane.py work-item relations list <child-uuid> --json`. Inspect **`blocked_by`**, not `blocking`. Look up every blocker's `issue_id` in the work-item list, including blockers outside the map. A child is on the **frontier** (claimable) only when every blocker is in a `completed` or `cancelled` state group.
3. Sort frontier children by `sort_order`, then `sequence_id`, ascending. Eligibility is determined solely by open state + unassigned + all `blocked_by` resolved—never by a triage label.

## Link, claim and resolve

Create children first, then wire native blocking edges in a second pass:

```sh
rtk proxy python3 scripts/plane.py work-item relations create <dependent-uuid> <blocker-uuid> --relation-type blocked_by
```

Dependencies are native UI edges, not body text. Relation removal is currently unsupported on this instance; consult the `plane-ops` skill before changing an existing edge.

Before working a frontier ticket, **claim it first** by assigning it to the actual developer driving the map:

```sh
rtk proxy python3 scripts/plane.py member list --json
rtk proxy python3 scripts/plane.py work-item update <child-uuid> --raw-json '{"assignees":["<member-uuid>"]}'
```

Do not invent an agent account. Re-read the ticket and its `blocked_by` relations before claiming; never claim all children while charting.

On resolution:

1. Post the answer as a resolution comment on the child ticket.
2. Close the child ticket (move to a `completed` state).
3. Append an entry to the map's **Decisions so far** section naming the closed ticket by its title and `MIOPUNCH-NNN` key plus a one-line gist (for example ``- <closed ticket title> (`MIOPUNCH-NNN`): <one-line gist>``), and graduate any newly specifiable fog from **Not yet specified** into child tickets.
4. Link generated assets/research branches instead of pasting raw content into the map. Existing repository consensus belongs in **Notes** as baseline evidence, not as a newly resolved ticket.
5. Read back description, labels, parent, state, and dependency edges after mutations.

For general Plane commands and tracker conventions, see the [Plane guide](issue-tracker.md).
