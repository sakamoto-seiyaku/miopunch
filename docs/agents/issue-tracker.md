# Work with MioCube issues in Cartographer

Use the global **`cartographer-ops`** skill (`cartographer-ops.sh`) for team **`MIO`** (`MioCube`) in the configured Cartographer vault (`main`), not Plane MCP or legacy `scripts/plane.py`.

- PRs as a request surface: no. All active requests, bugs, enhancements, stories, and decision tickets live in Cartographer (`MIO-*`), not pull requests.
- **No hardcoded LAN URLs in repo Markdown:** Never commit hardcoded LAN IP URLs (such as `http://192.168.x.x:...`) in repository documentation. Refer to active issues by their stable key (`MIO-33`) and archived historical Plane items as `MIOPUNCH-NNN` (read-only offline export in [archive/plane-miopunch-export/](../../archive/plane-miopunch-export/README.md)).
- **Execution mode:** Live Cartographer requests connect to the configured host and require running outside the sandbox (`BypassSandbox: true`). Do **not** run unfiltered `issue list` / `team list` / `state list` / `label list` or `schema` just to discover IDs — use the direct named flags below.
- **Recording protocol:** For quick Backlog/debt creation, 2 steps suffice (dedup + direct `issue create`); when acting on an existing Issue/Project or posting progress updates, follow `cartographer-ops`'s `references/recording-protocol.md` (read `issue timeline`, keep comments concise 1–3 lines with `--embed-daily`).

## Common `cartographer-ops` commands

```sh
# 1. Dedup & lightweight lookup (avoid full-vault list dumps)
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh search "关键词"
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh issue list --team MIO --compact
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh team context MIO --with-issues

# 2. Create Backlog/Todo issue in 1 step (names auto-resolve to UUIDs; auto-assigns human member)
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh issue create \
  --team MIO --state Backlog --priority medium \
  --label bug,needs-triage,device-required \
  --title "简要标题" \
  --description '## 目标
...

## 背景与现状
...

## 完成标准
- ...'

# 3. Read / update existing issues & unified timeline (comments + daily mentions)
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh issue get MIO-33
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh issue timeline MIO-33
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh issue update MIO-33 --base-version 3 --state "In Progress"

# 4. Post comment in 1 step with atomic daily-note embed
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh comment create \
  --issue MIO-33 --embed-daily \
  --text '留个债：...，后续在 [[MIO-42]] 收口。 `[AGY/miopunch]`'

# 5. Advanced JSON payload (--from-file also auto-resolves names; use --text-file - for stdin body)
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh issue create --from-file /tmp/issue.json
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh issue update MIO-33 --base-version 3 --from-file /tmp/patch.json
rtk proxy bash ~/.agents/skills/cartographer-ops/scripts/cartographer-ops.sh comment create --embed-daily --from-file /tmp/comment.json
```

> Body field names when using `--from-file`: `issue` = `description`, `comment` = `body`, `project`/`document` = `content`. Pass `--assignee none` when creating intentionally unassigned tickets (such as wayfinder children).

## Projects, stories, and acceptance

Cartographer owns active user stories, release scope (`Project` + `Milestone`), decision tickets, native dependencies, and live work state for team `MIO`:

- Active release Project: **`v0.1 初版发布`** (`Projects/MioCube v0.1 初版发布.md`) — UI v4 refinement (Daily & Dev lenses), ADR-0040 network policy & relay isolation, ADR-0029 virtual network (Mesh), and release cut to `master`.
- Standalone long-term Backlog issues live directly under team `MIO` without forcing a Project wrapper.
- Historical Plane `MIOPUNCH-1..306` records (frozen 2026-12-11) are preserved read-only in `archive/plane-miopunch-export/work-items.json` with migration mappings in `archive/plane-miopunch-export/migration-map.json`.

Use [ADRs](../adr/README.md) and [GLOSSARY.md](../../GLOSSARY.md) for architectural constraints and canonical domain vocabulary, and publish feature specs directly to Cartographer (`/to-spec`). When splitting work, give each ticket a minimal real entry-point check and an early failure check. Use [triage labels](triage-labels.md) when triaging standalone Backlog issues.

## Wayfinding operations

To chart a decision map (`wayfinder:map`), find a claimable frontier child, or record a resolution, use the [wayfinding guide](wayfinding.md). Keep open work in Cartographer, not in a second Markdown backlog.
