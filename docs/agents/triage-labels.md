# Triage Labels

Canonical `/triage` role mappings for standalone Backlog issues in Cartographer team **`MIO`** (`MioCube`). These labels live in structured Workspace Label Groups; always resolve live UUIDs via `cartographer-ops.sh label list` rather than hardcoding IDs.

## Category roles (Label Group `类型`, single-select)

Every triaged Backlog issue carries **at most one** category role:

| Role | Cartographer label | Meaning |
| --- | --- | --- |
| `bug` | `bug` | Existing behavior is broken, regressed, or violates a spec/invariant |
| `enhancement` | `enhancement` | New feature, UX improvement, or architectural extension |
| `maintenance` | `maintenance` | Refactoring, build/cache upkeep, dependency or release hygiene |

## State roles (Label Group `交接`, single-select)

Every triaged Backlog issue carries **at most one** state role:

| Role | Cartographer label | Meaning |
| --- | --- | --- |
| `needs-triage` | `needs-triage` | Maintainer evaluation needed |
| `needs-info` | `needs-info` | Waiting on reporter information |
| `ready-for-agent` | `ready-for-agent` | Fully specified with an agent brief; ready for AFK agent execution |
| `ready-for-human` | `ready-for-human` | Requires human judgment, external access, or manual execution |
| `wontfix` | `wontfix` | Will not be actioned (rejected or already implemented) |

Normal transitions: unlabeled → `needs-triage` → (`needs-info` | `ready-for-agent` | `ready-for-human` | `wontfix`), and `needs-info` returns to `needs-triage` after the reporter replies.

Additional orthogonal multi-select groups in the workspace:
- `自动化`: `afk`, `external-pr`, `runner-error`
- `实测`: `cdp-required`, `device-required`

## Boundary with Wayfinding labels (Label Group `探索`)

**Triage category and state labels are strictly mutually exclusive with `wayfinder:*` decision maps.**

- Never apply `ready-for-agent`, `ready-for-human`, `needs-triage`, `needs-info`, `wontfix`, `bug`, `enhancement`, or `maintenance` to a `wayfinder:map` issue or any of its `wayfinder:{grilling,research,prototype,task}` child tickets.
- Decision map progression is governed by child completion, native blocking relations, and `assignee` claims (see [wayfinding guide](wayfinding.md)).

## `.out-of-scope/` rejected-enhancement knowledge base

The repository-root `.out-of-scope/` directory (created lazily on first rejected enhancement) stores persistent institutional memory for **rejected** enhancement requests, one kebab-case Markdown file per concept (for example `.out-of-scope/plugin-system.md`):

- **Check during triage:** Before grilling or accepting an incoming request, read existing `.out-of-scope/*.md` files by concept similarity and surface any prior rejection to the maintainer.
- **Write only for rejected enhancements:** When an `enhancement` is closed as `wontfix` because it is out of scope, create or append to `.out-of-scope/<concept>.md` with the durable reasoning and the `MIO-NNN` key under `## Prior requests`, then link that file in the closing Cartographer comment.
- **Do not write for already-implemented items or bugs:** If an issue is closed as `wontfix` because the capability already exists, point to the existing code/spec in the comment and do **not** create an `.out-of-scope/` entry. If a previously rejected concept is later reconsidered, delete its `.out-of-scope/` file and triage normally.
