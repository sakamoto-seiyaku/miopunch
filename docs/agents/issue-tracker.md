# Work with MioCube issues in Cartographer

Use the global **`cartographer-ops`** skill (`cartographer-ops.sh`) for team **`MIO`** (`MioCube`) in the configured Cartographer vault (`main`), not Plane MCP or legacy `scripts/plane.py`.

- **PRs as a request surface:** no. All active requests, bugs, enhancements, stories, and decision tickets live in Cartographer (`MIO-*`), not pull requests.
- **No hardcoded LAN URLs in repo Markdown:** Never commit hardcoded LAN IP URLs (such as `http://192.168.x.x:...`) in repository documentation. Refer to active issues by their stable key (`MIO-33`) and archived historical Plane items as `MIOPUNCH-NNN` (read-only offline export in [archive/plane-miopunch-export/](../../archive/plane-miopunch-export/README.md)).
- **Recording protocol:** Follow the `cartographer-ops` skill's `references/recording-protocol.md` for concise human-readable progress comments, `--embed-daily`, and status boundaries.

## Common `cartographer-ops` commands

```sh
# Check connection & workspace metadata
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh status
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh team list
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh state list
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh label list

# Read issues and full unified timeline (comments + daily mentions)
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh issue list
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh issue get MIO-33
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh issue timeline MIO-33

# Create / update issues and post progress comments (with daily timeline embed)
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh issue create --json-file /tmp/issue.json
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh issue update MIO-33 --json-file /tmp/patch.json
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh comment create --embed-daily --json-file /tmp/comment.json

# Projects & Milestones
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh project list
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh milestone list
```

## Projects, stories, and acceptance

Cartographer owns active user stories, release scope (`Project` + `Milestone`), decision tickets, native dependencies, and live work state for team `MIO`:

- Active release Project: **`v0.1 初版发布`** (`Projects/MioCube v0.1 初版发布.md`) — UI v4 refinement (Daily & Dev lenses), ADR-0040 network policy & relay isolation, ADR-0029 virtual network (Mesh), and release cut to `master`.
- Standalone long-term Backlog issues live directly under team `MIO` without forcing a Project wrapper.
- Historical Plane `MIOPUNCH-1..306` records (frozen 2026-12-11) are preserved read-only in `archive/plane-miopunch-export/work-items.json` with migration mappings in `archive/plane-miopunch-export/migration-map.json`.

Use the [module specifications](../specs/README.md) for current behavior and link the owning spec when updating a story. When splitting work, give each ticket a minimal real entry-point check and an early failure check. Use [triage labels](triage-labels.md) when triaging standalone Backlog issues.

## Wayfinding operations

To chart a decision map (`wayfinder:map`), find a claimable frontier child, or record a resolution, use the [wayfinding guide](wayfinding.md). Keep open work in Cartographer, not in a second Markdown backlog.
