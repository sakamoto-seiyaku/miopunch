#!/usr/bin/env python3
"""Prefix-matchable repository entry point for MioCube's Plane issue tracker."""

from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
PLANE_OPS = Path("/home/js/.agents/skills/plane-ops/scripts/plane-ops.sh")
DEFAULTS = ROOT / "docs/agents/plane-defaults.json"


def main(argv: list[str] | None = None) -> int:
    args = list(sys.argv[1:] if argv is None else argv)
    if args[:1] == ["--"]:
        args = args[1:]
    if not PLANE_OPS.is_file():
        print(f"plane-ops CLI missing at {PLANE_OPS}", file=sys.stderr)
        return 1
    command = ["rtk", "proxy", str(PLANE_OPS), "--defaults", str(DEFAULTS), *args]
    return subprocess.run(command, cwd=ROOT).returncode


if __name__ == "__main__":
    raise SystemExit(main())
