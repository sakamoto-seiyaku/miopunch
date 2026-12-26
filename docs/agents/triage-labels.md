# Triage Labels

Canonical `/triage` role mappings for standalone Backlog work items in Plane project `MIOPUNCH`. These labels are project-specific; always resolve UUIDs via `rtk proxy python3 scripts/plane.py label list --json` and never reuse IDs from another Plane project.

## Category roles

Every triaged Backlog issue carries **exactly one** category role:

| Role | Plane label | Meaning |
| --- | --- | --- |
| `bug` | `bug` | Existing behavior is broken, regressed, or violates a spec/invariant |
| `enhancement` | `enhancement` | New feature, UX improvement, or architectural extension |

## State roles

Every triaged Backlog issue carries **exactly one** state role (if multiple state labels are present, flag the conflict to the maintainer before acting):

| Role | Plane label | Meaning |
| --- | --- | --- |
| `needs-triage` | `needs-triage` | Maintainer evaluation needed |
| `needs-info` | `needs-info` | Waiting on reporter information |
| `ready-for-agent` | `ready-for-agent` | Fully specified with an agent brief; ready for AFK agent execution |
| `ready-for-human` | `ready-for-human` | Requires human judgment, external access, or manual execution |
| `wontfix` | `wontfix` | Will not be actioned (rejected or already implemented) |

Normal transitions: unlabeled → `needs-triage` → (`needs-info` | `ready-for-agent` | `ready-for-human` | `wontfix`), and `needs-info` returns to `needs-triage` after the reporter replies.

## Boundary with Wayfinding labels

**Triage category and state labels are strictly mutually exclusive with `wayfinder:*` decision maps.**

- Never apply `ready-for-agent`, `ready-for-human`, `needs-triage`, `needs-info`, `wontfix`, `bug`, or `enhancement` to a `wayfinder:map` issue or any of its `wayfinder:{grilling,research,prototype,task}` child tickets.
- Decision map progression is governed by child completion, native `blocked_by` edges, and `assignees` claims (see [wayfinding guide](wayfinding.md)).

## `.out-of-scope/` rejected-enhancement knowledge base

The repository-root `.out-of-scope/` directory (created lazily on first rejected enhancement) stores persistent institutional memory for **rejected** enhancement requests, one kebab-case Markdown file per concept (for example `.out-of-scope/plugin-system.md`):

- **Check during triage:** Before grilling or accepting an incoming request, read existing `.out-of-scope/*.md` files by concept similarity and surface any prior rejection to the maintainer.
- **Write only for rejected enhancements:** When an `enhancement` is closed as `wontfix` because it is out of scope, create or append to `.out-of-scope/<concept>.md` with the durable reasoning and the `MIOPUNCH-NNN` key under `## Prior requests`, then link that file in the closing Plane comment.
- **Do not write for already-implemented items or bugs:** If an issue is closed as `wontfix` because the capability already exists, point to the existing code/spec in the comment and do **not** create an `.out-of-scope/` entry. If a previously rejected concept is later reconsidered, delete its `.out-of-scope/` file and triage normally.
