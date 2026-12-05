# Work a decision map in Plane

A decision map is a Plane work item labelled `wayfinder:map`, such as the
[network foundation decision map](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/683de608-6db0-439e-b1ad-f6a83c28be59). Its children use the map's UUID
as their native `parent` and carry `wayfinder:grilling`, `wayfinder:research`,
`wayfinder:prototype` or `wayfinder:task`. Create type labels only as needed.
The map indexes decisions; open work belongs to its children.

## Find the next claimable child

From the repository root, use the prefix-matchable repository wrapper `scripts/plane.py`
(avoid shell functions or `&&` chains so CLI permission grants apply across invocations):

```sh
rtk proxy python3 scripts/plane.py work-item list --fields id,sequence_id,name,parent,assignees,state,sort_order --json
rtk proxy python3 scripts/plane.py state list --json
```

1. Select work items whose `parent` equals the map UUID. Keep unassigned children
   whose state is outside the completed and cancelled groups; resolve the state
   UUIDs using the state list.
2. For each remaining child, run `rtk proxy python3 scripts/plane.py work-item relations list <child-uuid> --json`.
   Inspect **`blocked_by`**, not `blocking`. Look up each blocker's `issue_id` in the
   work-item list, including blockers outside the map. A child is ready only when
   all blockers are in a completed or cancelled state group.
3. Sort ready children by `sort_order`, then `sequence_id`, ascending. Apply
   `ready-for-human` for available human work and `ready-for-agent` for available
   agent work as the frontier changes; a triage label alone does not establish eligibility.

## Link, claim and resolve

Create children first, then add dependencies with
`rtk proxy python3 scripts/plane.py work-item relations create <dependent-uuid> <blocker-uuid> --relation-type blocked_by`.
Dependencies are native UI edges, not body text. Relation removal is
currently unsupported on this instance; consult the plane-ops skill before
changing an existing edge.

Before working a ticket, assign it to the actual developer driving the map
using `rtk proxy python3 scripts/plane.py work-item update <uuid> --raw-json '{"assignees":["<member-uuid>"]}'`.
Resolve the member through `rtk proxy python3 scripts/plane.py member list`; do not invent an agent account.
Re-read the ticket and its dependencies before claiming it. Assignment is
the claim; never claim all children while charting.

On resolution, post the answer as a resolution comment, close the ticket,
and add its linked title and a one-line gist to the map's Decisions-so-far.
Link assets instead of copying them into the map. Existing repository
consensus is baseline evidence in Notes, not a newly resolved ticket.
Read back descriptions, labels, parent, state and dependency edges after
mutations. For other tracker operations, see the [Plane guide](issue-tracker.md).
