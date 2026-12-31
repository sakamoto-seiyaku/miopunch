#!/usr/bin/env python3
"""Automated integrity gate for MioCube documentation, ADRs, Glossary, and Matt skill contracts."""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

FENCED_CODE_RE = re.compile(r"```.*?```", re.DOTALL)
INLINE_CODE_RE = re.compile(r"`[^`\n]+`")
MD_LINK_RE = re.compile(r"(?<!!)\[([^\]]+)\]\(([^)\s]+)\)")
ADR_NAME_RE = re.compile(r"^(\d{4})-[a-z0-9-]+\.md$")

FORBIDDEN_LINK_SUBSTRINGS = (
    "192.168.4.22:2080",
    "/tmp/",
    ".artifacts/",
    "docs/prototypes/",
    "prototypes/scheme-2-v3.html",
    "docs/notes/",
    "/notes/2026-",
    "docs/specs/",
    "../specs/",
)

FORBIDDEN_ACTIVE_PHRASES = (
    "scheme-2-v3.html",
    "miopunch-test-hooks",
)


def strip_code(md: str) -> str:
    md = FENCED_CODE_RE.sub("", md)
    md = INLINE_CODE_RE.sub("", md)
    return md


def collect_active_markdown_files() -> list[Path]:
    files: list[Path] = []
    for name in ("README.md", "AGENTS.md", "CODING_STANDARDS.md", "GLOSSARY.md"):
        p = ROOT / name
        if p.is_file():
            files.append(p)
    for rel_dir in ("docs", "assets", ".agents"):
        base = ROOT / rel_dir
        if base.is_dir():
            files.extend(sorted(base.rglob("*.md")))
    for rel_readme in ("platform/nsh-onboarding/README.md", "platform/linux/README.md", "platform/browser/README.md"):
        p = ROOT / rel_readme
        if p.is_file():
            files.append(p)
    vendor_dir = ROOT / "vendor"
    if vendor_dir.is_dir():
        files.extend(sorted(vendor_dir.rglob("UPSTREAM.md")))
    return files


HEADING_RE = re.compile(r"^#{1,6}\s+(.+?)\s*$", re.MULTILINE)


def github_slug(heading: str) -> str:
    h = INLINE_CODE_RE.sub(lambda m: m.group(0)[1:-1], heading)
    h = re.sub(r"\[([^\]]+)\]\([^)]+\)", r"\1", h)
    h = h.strip().lower()
    out = []
    for ch in h:
        if ch.isalnum() or ch in ("-", "_") or ("\u4e00" <= ch <= "\u9fff"):
            out.append(ch)
        elif ch.isspace():
            out.append("-")
    return "".join(out)


def extract_anchors(md_path: Path, cache: dict[Path, set[str]]) -> set[str]:
    if md_path in cache:
        return cache[md_path]
    if not md_path.is_file():
        cache[md_path] = set()
        return cache[md_path]
    txt = FENCED_CODE_RE.sub("", md_path.read_text(encoding="utf-8"))
    counts: dict[str, int] = {}
    anchors: set[str] = set()
    for m in HEADING_RE.finditer(txt):
        slug = github_slug(m.group(1))
        if not slug:
            continue
        idx = counts.get(slug, 0)
        counts[slug] = idx + 1
        anchors.add(slug if idx == 0 else f"{slug}-{idx}")
    cache[md_path] = anchors
    return anchors


def check_links(files: list[Path], errors: list[str]) -> int:
    checked = 0
    anchor_cache: dict[Path, set[str]] = {}
    for md_file in files:
        raw = md_file.read_text(encoding="utf-8")
        cleaned = strip_code(raw)
        rel_src = md_file.relative_to(ROOT)
        if "http://192.168.4.22:2080" in raw:
            errors.append(f"{rel_src}: contains hardcoded LAN Plane URL 192.168.4.22:2080")
        for match in MD_LINK_RE.finditer(cleaned):
            target = match.group(2).strip()
            checked += 1
            for bad in FORBIDDEN_LINK_SUBSTRINGS:
                if bad in target:
                    errors.append(f"{rel_src}: forbidden link target '{target}' (matched '{bad}')")
            if target.startswith(("http://", "https://", "mailto:", "tel:")):
                continue
            if target.startswith("#"):
                anchor = target[1:]
                target_file = md_file.resolve()
            else:
                parts = target.split("#", 1)
                path_part = parts[0]
                anchor = parts[1] if len(parts) > 1 else ""
                resolved = (md_file.parent / path_part).resolve()
                if not resolved.exists():
                    errors.append(f"{rel_src}: broken relative link '{target}' -> {resolved}")
                    continue
                target_file = resolved
            if anchor and target_file.is_file() and target_file.suffix == ".md":
                valid_anchors = extract_anchors(target_file, anchor_cache)
                if anchor.lower() not in valid_anchors:
                    errors.append(
                        f"{rel_src}: broken heading anchor '#{anchor}' in {target_file.relative_to(ROOT)}"
                    )
    return checked


def check_adr_contracts(errors: list[str]) -> int:
    adr_dir = ROOT / "docs/adr"
    if not adr_dir.is_dir():
        errors.append("docs/adr/ directory is missing")
        return 0

    subdirs = [p for p in adr_dir.iterdir() if p.is_dir()]
    if subdirs:
        errors.append(f"docs/adr/ must remain flat (found subdirectories: {[p.name for p in subdirs]})")

    readme = adr_dir / "README.md"
    readme_text = readme.read_text(encoding="utf-8") if readme.is_file() else ""
    seen_numbers: dict[str, str] = {}
    adr_files = sorted(p for p in adr_dir.glob("*.md") if p.name != "README.md")

    for p in adr_files:
        m = ADR_NAME_RE.match(p.name)
        if not m:
            errors.append(f"docs/adr/{p.name}: invalid ADR filename format (expected NNNN-slug.md)")
            continue
        num = m.group(1)
        if num in seen_numbers:
            errors.append(f"docs/adr/: duplicate ADR number {num}: {seen_numbers[num]} vs {p.name}")
        seen_numbers[num] = p.name
        if p.name not in readme_text:
            errors.append(f"docs/adr/README.md: missing active ADR index entry for {p.name}")

    superseded_dir = ROOT / "archive/adr-superseded"
    if superseded_dir.is_dir():
        for p in sorted(superseded_dir.glob("*.md")):
            txt = p.read_text(encoding="utf-8")
            if "Status: superseded by ADR-" not in txt:
                errors.append(f"archive/adr-superseded/{p.name}: missing 'Status: superseded by ADR-...' header")

    return len(adr_files)


def check_matt_and_domain_contracts(errors: list[str]) -> None:
    required_files = (
        "CODING_STANDARDS.md",
        "GLOSSARY.md",
        "docs/agents/codebase-map.md",
        "docs/agents/domain.md",
        "docs/agents/wayfinding.md",
        "docs/agents/issue-tracker.md",
        "docs/agents/triage-labels.md",
        "docs/agents/build-cache.md",
        "docs/adr/README.md",
        "docs/adr/0019-miopunch-application-on-p2panda-and-iroh.md",
        "docs/adr/0020-shared-member-business-connection.md",
        "docs/adr/0023-default-member-data-relay.md",
        "docs/adr/0026-symmetric-multipath-ack-and-path-coordination.md",
        "docs/adr/0035-p2panda-signed-network-authority.md",
        "docs/adr/0036-network-secret-and-restricted-admission-boundary.md",
        "docs/adr/0037-genesis-backup-node-replacement-and-migration.md",
        "docs/adr/0038-scoped-invitations-guests-and-subtractive-service-acl.md",
        "docs/adr/0039-browser-webrtc-relay-and-wss-fallback.md",
        "docs/adr/0040-control-data-plane-split-and-relay-governance.md",
        "docs/research/README.md",
        "docs/evidence/README.md",
    )
    for rel in required_files:
        p = ROOT / rel
        if not p.is_file() or p.stat().st_size == 0:
            errors.append(f"Required contract file missing or empty: {rel}")

    if (ROOT / "GLOSSARY-MAP.md").exists():
        errors.append("GLOSSARY-MAP.md must not exist (MioCube uses a single root GLOSSARY.md)")
    if (ROOT / "docs/specs").exists():
        errors.append("docs/specs/ must not exist on active branch (specs publish to Cartographer via /to-spec)")
    if (ROOT / "docs/prototypes").exists():
        errors.append("docs/prototypes/ must not exist on active branch")
    if (ROOT / "docs/notes").exists():
        errors.append("docs/notes/ must not exist (migrated to docs/research/ and archive/notes-2026/)")

    glossary = (ROOT / "GLOSSARY.md").read_text(encoding="utf-8") if (ROOT / "GLOSSARY.md").is_file() else ""
    if "_Avoid_" not in glossary:
        errors.append("GLOSSARY.md: missing '_Avoid_' forbidden-synonym annotations")
    if "归属：" in glossary or "src/" in glossary:
        errors.append("GLOSSARY.md: must contain pure domain definitions only (no '归属：' spec links or 'src/' code paths)")
    for heading in ("Identity", "Network", "Services", "Client", "Architecture"):
        if heading not in glossary:
            errors.append(f"GLOSSARY.md: missing 5-module section heading containing '{heading}'")

    issue_tracker = (
        (ROOT / "docs/agents/issue-tracker.md").read_text(encoding="utf-8")
        if (ROOT / "docs/agents/issue-tracker.md").is_file()
        else ""
    )
    if "PRs as a request surface: no." not in issue_tracker:
        errors.append("docs/agents/issue-tracker.md: missing 'PRs as a request surface: no.'")

    # Ensure stale phrases and Owning Specs sections do not remain in active ADRs or src/desktop_stream.rs header
    active_check_targets = list((ROOT / "docs/adr").glob("*.md"))
    ds_rs = ROOT / "src/desktop_stream.rs"
    if ds_rs.is_file():
        ds_head = "\n".join(ds_rs.read_text(encoding="utf-8").splitlines()[:25])
        if "miopunch-test-hooks" in ds_head:
            errors.append("src/desktop_stream.rs: stale 'miopunch-test-hooks' typo in module doc comment")

    for p in active_check_targets:
        txt = p.read_text(encoding="utf-8")
        rel = p.relative_to(ROOT)
        if "Owning Specs" in txt:
            errors.append(f"{rel}: contains retired 'Owning Specs' section")
        for bad_phrase in FORBIDDEN_ACTIVE_PHRASES:
            if bad_phrase in txt:
                errors.append(f"{rel}: contains retired phrase '{bad_phrase}'")


def main() -> int:
    errors: list[str] = []
    md_files = collect_active_markdown_files()
    checked_links = check_links(md_files, errors)
    active_adrs = check_adr_contracts(errors)
    check_matt_and_domain_contracts(errors)

    if errors:
        print(f"DOCS INTEGRITY FAILED ({len(errors)} error(s)):", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    print(
        f"DOCS INTEGRITY OK: scanned {len(md_files)} markdown files, "
        f"{checked_links} links, {active_adrs} active flat ADRs."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
