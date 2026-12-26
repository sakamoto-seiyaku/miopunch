# Work with MioCube issues in Plane

Use the `plane-ops` REST CLI wrapper (`scripts/plane.py`) for the `MIOPUNCH` project in workspace `work`, not Plane MCP. Run from the repository root so `docs/agents/plane-defaults.json` is applied; the global defaults may point to another project.

- PRs as a request surface: no. All incoming requests, bugs, enhancements, stories, and decision tickets live in Plane (`MIOPUNCH-*`), not pull requests.
- **No hardcoded LAN URLs in repo Markdown:** Never commit hardcoded LAN IP URLs (such as `http://192.168.x.x:...`) in repository documentation. Refer to Plane issues by their stable key (`MIOPUNCH-123`) and query details via `scripts/plane.py`.

The defaults file stores project settings only. The CLI reads its API key from the OS keyring. Always resolve state, label, and member UUIDs within `MIOPUNCH`.

## Common `scripts/plane.py` commands

```sh
# Inspect metadata (states, labels, members)
rtk proxy python3 scripts/plane.py state list --json
rtk proxy python3 scripts/plane.py label list --json
rtk proxy python3 scripts/plane.py member list --json

# Read work items
rtk proxy python3 scripts/plane.py work-item list --fields id,sequence_id,name,parent,assignees,state,labels,sort_order --json
rtk proxy python3 scripts/plane.py work-item get MIOPUNCH-14

# Create or update a work item
rtk proxy python3 scripts/plane.py work-item create --name "<title>" --description-html "<p>...</p>" --json
rtk proxy python3 scripts/plane.py work-item update <item-uuid> --raw-json '{"state":"<state-uuid>","labels":["<label-uuid>"]}'

# Comments
rtk proxy python3 scripts/plane.py work-item comment list <item-uuid> --json
rtk proxy python3 scripts/plane.py work-item comment create <item-uuid> --comment-html "<p>...</p>"

# Native blocking dependencies (dependent is blocked by blocker)
rtk proxy python3 scripts/plane.py work-item relations list <item-uuid> --json
rtk proxy python3 scripts/plane.py work-item relations create <dependent-uuid> <blocker-uuid> --relation-type blocked_by
```

## Stories and acceptance

Plane owns user stories, delivery scope, decision tickets, native dependencies, and work state. Use the [module specifications](../specs/README.md) for current behavior and link the owning spec when updating a story. Top-level epic stories in `MIOPUNCH`:

- `MIOPUNCH-14` — identity, admission, recovery, and migration
- `MIOPUNCH-107` — client and platform host experience
- `MIOPUNCH-207` — device collaboration and application services
- `MIOPUNCH-240` — member networking, control plane, and relay

When splitting work, give each ticket a minimal real entry-point check and an early failure check. Read current states and native `blocked_by` edges in Plane before choosing work; a related validation ticket is not a prerequisite unless wired with a blocking edge.

Use [triage labels](triage-labels.md) when triaging standalone Backlog issues.

## Wayfinding operations

To chart a decision map (`wayfinder:map`), find a claimable frontier child, or record a resolution, use the [wayfinding guide](wayfinding.md). Keep open work in Plane, not in a second Markdown backlog.
