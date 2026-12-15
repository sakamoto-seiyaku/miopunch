#!/usr/bin/env python3
"""Package a verified browser WASM SDK and static platform/browser entry into a self-hosted archive."""
import argparse
from contextlib import ExitStack
import errno
import hashlib
import json
import os
from pathlib import Path
import sys
import tarfile
from tempfile import TemporaryDirectory
import time

from build_browser_client import (
    DELIVERY_FEATURES,
    FROZEN_STEM,
    WASM_STEM,
    check_stamp,
    default_bindgen,
    file_manifest,
    input_paths,
    manifest_digest,
    sha,
    shared_node_assets,
    verify_manifest,
    verify_package,
)
from frozen_build import validate_receipt_sources
from pin_artifact import GIB, ROOT, create_artifact_directory, hold_run, pin_artifact

COMPILED_DTS_SHIM = (
    f"export * from './{WASM_STEM}.js';\n"
    f"export {{ default }} from './{WASM_STEM}.js';\n"
)
COMPILED_JS_SHIM = '/* @ts-self-types="./compiled.d.ts" */\n' + COMPILED_DTS_SHIM
STATIC_FILES = ("index.html", "entry.js", "manifest.webmanifest")
DEFAULT_STORE_CAP = 6 * GIB
FORBIDDEN_PROBE_EXPORT = "class BrowserNode"


def link_or_copy(source, destination):
    destination.parent.mkdir(parents=True, exist_ok=True)
    try:
        os.link(source, destination, follow_symlinks=False)
    except OSError as error:
        if error.errno != errno.EXDEV:
            raise
        destination.write_bytes(source.read_bytes())
        destination.chmod(0o444)


def default_output():
    stamp = time.strftime("%Y%m%d-%H%M%S", time.gmtime())
    return ROOT / ".artifacts/runs" / f"browser-host-{stamp}-{os.getpid()}"


def collect_entry_inputs(include_builder=False):
    source = ROOT / "platform/browser"
    inputs = {
        path.relative_to(ROOT).as_posix(): sha(path)
        for path in sorted(source.rglob("*"))
        if path.is_file()
    }
    inputs["scripts/package_browser_host.py"] = sha(Path(__file__).resolve())
    inputs["scripts/pin_artifact.py"] = sha(ROOT / "scripts/pin_artifact.py")
    if include_builder:
        inputs["scripts/build_browser_client.py"] = sha(ROOT / "scripts/build_browser_client.py")
    return inputs


def assert_delivery_exports(pkg_dir, artifacts):
    for name in artifacts:
        path = pkg_dir / name
        if path.suffix in (".js", ".ts"):
            text = path.read_text(encoding="utf-8", errors="replace")
            if FORBIDDEN_PROBE_EXPORT in text:
                raise RuntimeError(
                    f"delivery browser SDK must not export BrowserNode (found in {name})"
                )


def static_files():
    shared = shared_node_assets(ROOT / "platform/browser/entry.js")
    return (*STATIC_FILES, *(path.name for path in shared))


def copy_static_site(site):
    source = ROOT / "platform/browser"
    for name in static_files():
        destination = site / name
        destination.write_bytes((source / name).read_bytes())
        destination.chmod(0o444)


def verify_archive(archive, expected):
    """Check the bytes destined for the pin independently of the staged directory."""
    files = {}
    with tarfile.open(archive, "r:gz") as tar:
        for member in tar:
            if not member.isfile() or member.name in files:
                raise RuntimeError(f"unexpected archive entry: {member.name}")
            with tar.extractfile(member) as source:
                files[member.name] = hashlib.file_digest(source, "sha256").hexdigest()
    verify_manifest(files, expected)


def prepare_from_receipt(receipt, plan):
    recorded = receipt.read_bytes()
    receipt_sha = hashlib.sha256(recorded).hexdigest()
    build = json.loads(recorded)
    if build.get("exit") != 0 or build.get("bindgenExit") != 0:
        raise RuntimeError("frozen WASM build receipt did not succeed")
    features = build.get("features", list(DELIVERY_FEATURES))
    if "probe-demo" in features:
        raise RuntimeError("frozen WASM build receipt must not enable probe-demo")
    pkg = receipt.parent / "pkg"
    artifacts = verify_package(pkg, build, FROZEN_STEM)
    selected = validate_receipt_sources(ROOT, receipt.parent, build, input_paths())

    inputs = collect_entry_inputs(include_builder=False)
    store_cap = DEFAULT_STORE_CAP
    archive_budget = None
    if plan is not None:
        if receipt_sha != plan["wasm_receipt_sha256"]:
            raise RuntimeError("wasm receipt digest does not match plan")
        if inputs != plan["entry_inputs"]:
            raise RuntimeError("entry inputs do not match plan")
        sha_dir = ROOT / ".artifacts/sha256"
        used = (
            sum(p.stat().st_blocks * 512 for p in sha_dir.rglob("*") if p.is_file())
            if sha_dir.is_dir()
            else 0
        )
        if used != plan["allocated_before"] or used + plan["archive_budget"] >= plan["store_cap"]:
            raise RuntimeError("artifact store allocation does not match plan budget")
        store_cap = plan["store_cap"]
        archive_budget = plan["archive_budget"]

    def stage(site):
        for name in artifacts:
            link_or_copy(pkg / name, site / "pkg" / name)
        metadata = {
            "mode": "frozen-receipt",
            "features": list(features),
            "original_wasm_receipt": str(receipt),
            "original_wasm_receipt_sha256": receipt_sha,
            "wasm_package_sha256": build["packageSHA256"],
            "selected_repository_inputs": selected,
            "source_verification": "frozen-inputs",
            "source_current": True,
            "frozen_inputs_sha256": build["inputsSHA256"],
        }
        report_extra = {
            "SDK_package_sha256": build["packageSHA256"],
            "original_receipt": str(receipt),
            "selected_current_inputs": len(selected),
        }
        return artifacts, metadata, report_extra

    def revalidate():
        if receipt.read_bytes() != recorded:
            raise RuntimeError("frozen WASM receipt changed during packaging")
        verify_package(pkg, build, FROZEN_STEM)
        validate_receipt_sources(ROOT, receipt.parent, build, input_paths())

    return inputs, store_cap, archive_budget, stage, revalidate


def prepare_from_package(pkg, bindgen, bindgen_sha, release_only):
    profile = "release" if release_only else None
    status = check_stamp(pkg, bindgen, bindgen_sha, profile, features=DELIVERY_FEATURES)
    if not status.get("fresh"):
        reason = status.get("reason", "unknown stamp failure")
        hint = (
            "scripts/build_browser_client.py --release --if-needed"
            if release_only
            else "scripts/build_browser_client.py --if-needed"
        )
        raise RuntimeError(f"WASM package is not fresh ({reason}); run {hint} first")

    inputs = collect_entry_inputs(include_builder=True)
    shims = {"compiled.js": COMPILED_JS_SHIM.encode(), "compiled.d.ts": COMPILED_DTS_SHIM.encode()}
    artifacts = status["artifacts"] | {
        name: hashlib.sha256(data).hexdigest() for name, data in shims.items()
    }
    pkg_sha = manifest_digest(artifacts)

    def stage(site):
        for name in artifacts:
            destination = site / "pkg" / name
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes(shims[name] if name in shims else (pkg / name).read_bytes())
            destination.chmod(0o444)

        metadata = {
            "mode": "verified-package",
            "source_verification": "workspace-stamp",
            "source_current": status["fresh"],
            "profile": status["profile"],
            "features": status["features"],
            "package_directory": str(pkg),
            "package_stamp_sha256": status["stampSHA256"],
            "workspace_input_digest": status["inputDigest"],
            "wasm_package_sha256": pkg_sha,
        }
        report_extra = {
            "profile": status["profile"],
            "SDK_package_sha256": pkg_sha,
            "package_directory": str(pkg),
            "workspace_input_digest": status["inputDigest"],
        }
        return artifacts, metadata, report_extra

    def revalidate():
        again = check_stamp(pkg, bindgen, bindgen_sha, status["profile"], features=DELIVERY_FEATURES)
        if again != status:
            raise RuntimeError("WASM package or workspace source changed during packaging")

    return inputs, DEFAULT_STORE_CAP, None, stage, revalidate


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--wasm-receipt",
        type=Path,
        help="frozen build_browser_client.py build.json receipt (uses immutable pinned pkg)",
    )
    parser.add_argument(
        "--plan",
        type=Path,
        help="optional packaging budget/input plan JSON (only with --wasm-receipt)",
    )
    parser.add_argument(
        "--pkg",
        type=Path,
        help="verified incremental WASM package directory (default: browser-probe/pkg)",
    )
    parser.add_argument(
        "--release",
        action="store_true",
        help="require a verified release build when packaging from --pkg",
    )
    parser.add_argument("--wasm-bindgen", type=Path, default=default_bindgen())
    parser.add_argument("--wasm-bindgen-sha")
    parser.add_argument(
        "--output",
        type=Path,
        help="output directory (default: rotating slot under .artifacts/runs/)",
    )
    args = parser.parse_args()

    if args.plan is not None and args.wasm_receipt is None:
        parser.error("--plan requires --wasm-receipt")
    if args.wasm_receipt is not None and (args.release or args.pkg is not None):
        parser.error("--wasm-receipt cannot be combined with --pkg or --release")

    try:
        with ExitStack() as active:
            plan = json.loads(args.plan.read_text()) if args.plan is not None else None
            if args.wasm_receipt is not None:
                hold_run(args.wasm_receipt, active, store=ROOT / ".artifacts")
                inputs, store_cap, archive_budget, stage, revalidate = prepare_from_receipt(
                    args.wasm_receipt.resolve(), plan
                )
            else:
                raw_pkg = args.pkg or (ROOT / "browser-probe/pkg")
                hold_run(raw_pkg, active, store=ROOT / ".artifacts")
                pkg = raw_pkg.resolve()
                inputs, store_cap, archive_budget, stage, revalidate = prepare_from_package(
                    pkg,
                    args.wasm_bindgen.resolve(),
                    args.wasm_bindgen_sha,
                    args.release,
                )

            output = create_artifact_directory(args.output or default_output(), active, store=ROOT / ".artifacts")
            staging = Path(active.enter_context(TemporaryDirectory(dir=output)))
            site = staging / "site"
            site.mkdir()

            artifacts, metadata, report_extra = stage(site)
            assert_delivery_exports(site / "pkg", artifacts)
            copy_static_site(site)

            files = {f"pkg/{name}": digest for name, digest in artifacts.items()}
            files.update({name: inputs[f"platform/browser/{name}"] for name in static_files()})
            release = {
                "entry": "MioCube browser platform host",
                **metadata,
                "probe_demo_excluded": True,
                "entry_inputs": inputs,
                "files": files,
                "cargo_invoked": False,
                "bindgen_invoked": False,
                "native_proxy": False,
            }
            release_path = site / "release.json"
            release_bytes = (json.dumps(release, indent=2) + "\n").encode()
            release_path.write_bytes(release_bytes)
            release_path.chmod(0o444)
            expected = files | {"release.json": hashlib.sha256(release_bytes).hexdigest()}

            archive = staging / "package.tar.gz"
            # Identical frozen pins can share an inode; ship independent regular entries.
            with tarfile.open(archive, "w:gz", dereference=True) as tar:
                for name in sorted(expected):
                    tar.add(site / name, arcname=name, recursive=False)
            if archive_budget is not None and archive.stat().st_size > archive_budget:
                raise RuntimeError(
                    f"archive size {archive.stat().st_size} exceeds plan budget {archive_budget}"
                )

            revalidate()
            if collect_entry_inputs(include_builder=args.wasm_receipt is None) != inputs:
                raise RuntimeError("entry inputs changed during packaging")
            verify_manifest(file_manifest(site), expected)
            verify_archive(archive, expected)

            pin_destination = ROOT / ".artifacts/runs" / output.name / "miocube-browser.tar.gz"
            pin = pin_artifact(archive, pin_destination, max_bytes=store_cap)
            archive = archive.rename(output / "package.tar.gz")
            site = site.rename(output / "site")
            report = {
                "status": "packaged",
                "mode": metadata["mode"],
                "features": metadata["features"],
                "probe_demo_excluded": True,
                "pin": str(pin),
                "archive": str(archive),
                "sha256": sha(pin),
                "bytes": pin.stat().st_size,
                "site": str(site),
                "release_sha256": expected["release.json"],
                "SDK_reused": True,
                **report_extra,
                "entry_inputs": inputs,
                "runtime_qualified": False,
            }
            (output / "package.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
            print(json.dumps({k: v for k, v in report.items() if k != "entry_inputs"}))
            return 0
    except (OSError, RuntimeError, ValueError, KeyError, tarfile.TarError) as error:
        print(json.dumps({"status": "error", "reason": str(error)}), file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
