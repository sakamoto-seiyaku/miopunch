# Work with MioCube issues in Plane

Use the `plane-ops` REST CLI for the `MIOPUNCH` project in workspace `work`, not
Plane MCP. Run from the repository root with this project's defaults; the global
defaults point to another project. For example, read the network foundation ticket:

```sh
rtk proxy /home/js/.agents/skills/plane-ops/scripts/plane-ops.sh \
  --defaults docs/agents/plane-defaults.json work-item get MIOPUNCH-14
```

The defaults contain project settings only. The CLI reads its API key from the OS
keyring. Resolve state, label and member IDs in this project.

## Stories and acceptance

Plane owns user stories, delivery scope, decision tickets, dependencies and work
state. Use the [module specifications](../specs/README.md) for current behavior;
link the owning module when updating a story. Start with the relevant specification:

- [14: identity, admission and migration](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/4700bf29-2a4e-40bc-93fe-7f5148207189)
- [107: client and platform experience](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/6159ec62-a03e-4eb7-9b95-4ddc19ce7a02)
- [207: device collaboration](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/0136a473-c06d-46ac-b4a3-415a66c76197)
- [240: member networking](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/02a9d705-280c-4811-83d3-8b066578c512)

When splitting work, give each ticket a real entry-point check and an early
failure check. Read current states and native blockers in Plane before choosing
work; a related validation ticket is not a prerequisite without a blocking edge.

Use the [triage labels](triage-labels.md) when triaging incoming issues.

## Wayfinding operations

To chart a decision map, find a claimable child or record a resolution, use the
[wayfinding guide](wayfinding.md). Keep open work in Plane, not in a second
Markdown backlog.
