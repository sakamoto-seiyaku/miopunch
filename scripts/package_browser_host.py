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
import time

from build_browser_client import (
    DELIVERY_FEATURES,
    WASM_STEM,
    check_stamp,
    default_bindgen,
)
from pin_artifact import GIB, ROOT, create_artifact_directory, pin_artifact

COMPILED_JS_SHIM = (
    '/* @ts-self-types="./compiled.d.ts" */\n'
    f"export * from './{WASM_STEM}.js';\n"
    f"export {{ default }} from './{WASM_STEM}.js';\n"
)
COMPILED_DTS_SHIM = (
    f"export * from './{WASM_STEM}';\n"
    f"export {{ default }} from './{WASM_STEM}';\n"
)
DEFAULT_STORE_CAP = 6 * GIB
FORBIDDEN_PROBE_EXPORT = "class BrowserNode"


def sha(path):
    with Path(path).open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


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


def assert_delivery_exports(pkg_dir):
    compiled_js = pkg_dir / "compiled.js"
    compiled_dts = pkg_dir / "compiled.d.ts"
    if not compiled_js.is_file():
        raise RuntimeError(f"packaged SDK is missing {compiled_js.name}")
    if not compiled_dts.is_file():
        raise RuntimeError(f"packaged SDK is missing {compiled_dts.name}")
    for path in sorted(pkg_dir.rglob("*")):
        if not path.is_file():
            continue
        if path.suffix in (".js", ".ts") or path.name.endswith(".d.ts"):
            text = path.read_text(encoding="utf-8", errors="replace")
            if FORBIDDEN_PROBE_EXPORT in text:
                raise RuntimeError(
                    f"delivery browser SDK must not export BrowserNode (found in {path.relative_to(pkg_dir).as_posix()})"
                )


def copy_static_site(site):
    source = ROOT / "platform/browser"
    for path in sorted(source.rglob("*")):
        if path.is_file():
            destination = site / path.relative_to(source)
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes(path.read_bytes())
            destination.chmod(0o444)
    for required in ("index.html", "entry.js", "manifest.webmanifest"):
        if not (site / required).is_file():
            raise RuntimeError(f"platform/browser is missing required file: {required}")


def prepare_from_receipt(receipt, plan):
    build = json.loads(receipt.read_text())
    if build.get("exit") != 0 or build.get("bindgenExit") != 0:
        raise RuntimeError("frozen WASM build receipt did not succeed")
    features = build.get("features", list(DELIVERY_FEATURES))
    if "probe-demo" in features:
        raise RuntimeError("frozen WASM build receipt must not enable probe-demo")
    expected_pkg_sha = hashlib.sha256(
        json.dumps(build["artifacts"], sort_keys=True).encode()
    ).hexdigest()
    if expected_pkg_sha != build.get("packageSHA256"):
        raise RuntimeError("frozen WASM receipt packageSHA256 mismatch")
    selected = json.loads(
        receipt.with_name("selected-dependency-inputs.json").read_text()
    )["selectedRepositoryInputs"]
    if not selected or not all(sha(ROOT / name) == digest for name, digest in selected.items()):
        raise RuntimeError("selected WASM source changed since frozen receipt")

    inputs = collect_entry_inputs(include_builder=False)
    store_cap = DEFAULT_STORE_CAP
    archive_budget = None
    if plan is not None:
        if sha(receipt) != plan["wasm_receipt_sha256"]:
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

    for name, digest in sorted(build["artifacts"].items()):
        src = receipt.parent / "pkg" / name
        if sha(src) != digest:
            raise RuntimeError(f"frozen WASM artifact digest mismatch: {name}")

    def stage(site):
        for name in sorted(build["artifacts"]):
            link_or_copy(receipt.parent / "pkg" / name, site / "pkg" / name)
        metadata = {
            "mode": "frozen-receipt",
            "features": list(features),
            "original_wasm_receipt": str(receipt),
            "original_wasm_receipt_sha256": sha(receipt),
            "wasm_package_sha256": build["packageSHA256"],
            "selected_repository_inputs": selected,
        }
        report_extra = {
            "SDK_package_sha256": build["packageSHA256"],
            "original_receipt": str(receipt),
            "selected_current_inputs": len(selected),
        }
        return metadata, report_extra

    def revalidate():
        if not all(sha(ROOT / name) == digest for name, digest in selected.items()):
            raise RuntimeError("selected WASM source changed during packaging")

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

    stamp_path = pkg / ".stamp.json"
    stamp = json.loads(stamp_path.read_text())
    features = stamp.get("features")
    if features != list(DELIVERY_FEATURES):
        raise RuntimeError(
            f"WASM package features {features!r} do not match delivery features {list(DELIVERY_FEATURES)!r}"
        )

    inputs = collect_entry_inputs(include_builder=True)

    def stage(site):
        for path in sorted(pkg.rglob("*")):
            if not path.is_file() or path.name == ".stamp.json":
                continue
            destination = site / "pkg" / path.relative_to(pkg)
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.write_bytes(path.read_bytes())
            destination.chmod(0o444)

        compiled_js = site / "pkg/compiled.js"
        if not compiled_js.is_file():
            if not (site / "pkg" / f"{WASM_STEM}.js").is_file():
                raise RuntimeError(f"WASM package is missing {WASM_STEM}.js and compiled.js")
            compiled_js.write_text(COMPILED_JS_SHIM, encoding="utf-8")
            compiled_js.chmod(0o444)
        compiled_dts = site / "pkg/compiled.d.ts"
        if not compiled_dts.is_file():
            if not (site / "pkg" / f"{WASM_STEM}.d.ts").is_file():
                raise RuntimeError(f"WASM package is missing {WASM_STEM}.d.ts and compiled.d.ts")
            compiled_dts.write_text(COMPILED_DTS_SHIM, encoding="utf-8")
            compiled_dts.chmod(0o444)

        pkg_artifacts = {
            path.relative_to(site / "pkg").as_posix(): sha(path)
            for path in sorted((site / "pkg").rglob("*"))
            if path.is_file()
        }
        pkg_sha = hashlib.sha256(json.dumps(pkg_artifacts, sort_keys=True).encode()).hexdigest()
        metadata = {
            "mode": "verified-package",
            "profile": status["profile"],
            "features": list(features),
            "package_directory": str(pkg),
            "package_stamp_sha256": sha(stamp_path),
            "workspace_input_digest": status["inputDigest"],
            "wasm_package_sha256": pkg_sha,
        }
        report_extra = {
            "profile": status["profile"],
            "SDK_package_sha256": pkg_sha,
            "package_directory": str(pkg),
            "workspace_input_digest": status["inputDigest"],
        }
        return metadata, report_extra

    def revalidate():
        again = check_stamp(pkg, bindgen, bindgen_sha, status["profile"], features=DELIVERY_FEATURES)
        if not again.get("fresh") or again.get("inputDigest") != status["inputDigest"]:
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
        plan = json.loads(args.plan.read_text()) if args.plan is not None else None
        if args.wasm_receipt is not None:
            inputs, store_cap, archive_budget, stage, revalidate = prepare_from_receipt(
                args.wasm_receipt.resolve(), plan
            )
        else:
            pkg = (args.pkg or (ROOT / "browser-probe/pkg")).resolve()
            inputs, store_cap, archive_budget, stage, revalidate = prepare_from_package(
                pkg,
                args.wasm_bindgen.resolve(),
                args.wasm_bindgen_sha,
                args.release,
            )

        output = (args.output or default_output()).resolve()
        with ExitStack() as active:
            create_artifact_directory(output, active, store=ROOT / ".artifacts")
            site = output / "site"
            site.mkdir()

            metadata, report_extra = stage(site)
            assert_delivery_exports(site / "pkg")
            copy_static_site(site)

            files = {
                path.relative_to(site).as_posix(): sha(path)
                for path in sorted(site.rglob("*"))
                if path.is_file()
            }
            release = {
                "entry": "MioCube browser platform host",
                **metadata,
                "probe_demo_excluded": True,
                "entry_inputs": inputs,
                "files": files,
                "source_current": True,
                "cargo_invoked": False,
                "bindgen_invoked": False,
                "native_proxy": False,
            }
            release_path = site / "release.json"
            release_path.write_text(json.dumps(release, indent=2) + "\n", encoding="utf-8")
            release_path.chmod(0o444)

            archive = output / "package.tar.gz"
            with tarfile.open(archive, "w:gz") as tar:
                for path in sorted(site.rglob("*")):
                    if path.is_file():
                        tar.add(path, arcname=path.relative_to(site).as_posix(), recursive=False)
            if archive_budget is not None and archive.stat().st_size > archive_budget:
                raise RuntimeError(
                    f"archive size {archive.stat().st_size} exceeds plan budget {archive_budget}"
                )

            revalidate()
            if not all(sha(ROOT / name) == digest for name, digest in inputs.items()):
                raise RuntimeError("entry inputs changed during packaging")

            pin_destination = ROOT / ".artifacts/runs" / output.name / "miopunch-browser.tar.gz"
            pin = pin_artifact(archive, pin_destination, max_bytes=store_cap)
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
                "release_sha256": sha(release_path),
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
