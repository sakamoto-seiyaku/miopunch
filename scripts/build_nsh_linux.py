#!/usr/bin/env python3
"""Build a Linux MioCube node, optionally with its NSH desktop companion."""
import argparse
from contextlib import ExitStack
import gzip
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tarfile
import tempfile
import tomllib

import cargo_cache as cache
import frozen_build
from pin_artifact import create_artifact_directory, pin_artifact, sha256

ROOT = cache.ROOT
PACK = ROOT / "packaging/linux"
NSH = ROOT / "platform/nsh-onboarding"
CLI = "miocube"
GUI = "MioCube-Onboarding"
ARCH = {"x86_64": ("amd64", 62), "aarch64": ("arm64", 183)}
# Source, installed SVG (if any), and raster sizes rendered from that source.
GUI_ICONS = {
    "assets/icons/light/master.svg": ("scalable/apps/miocube.svg", (48, 64, 128, 256, 512)),
    "assets/icons/light/16.svg": (None, (16,)),
    "assets/icons/light/24.svg": (None, (24, 32)),
    "assets/icons/mono/mark-24.svg": ("symbolic/apps/miocube-symbolic.svg", ()),
}


def validate_icons(root):
    missing = sorted(name for name in GUI_ICONS if not (root / name).is_file())
    if missing:
        raise ValueError("Missing GUI icons: " + ", ".join(missing))


def input_paths(gui):
    paths = frozen_build.input_paths(ROOT) | {"scripts/build_nsh_linux.py", "LICENSE"}
    trees = [PACK, ROOT / "platform/linux", ROOT / "packaging/systemd", ROOT / "LICENSES"]
    if gui:
        trees.append(NSH)
        paths.update(GUI_ICONS)
    for tree in trees:
        for path in tree.rglob("*"):
            if path.is_file() and not {"target", ".git", "__pycache__"}.intersection(path.parts):
                paths.add(path.relative_to(ROOT).as_posix())
    return paths


def package_version(gui):
    version = tomllib.loads((ROOT / "crates/miocube-cli/Cargo.toml").read_text())["package"]["version"]
    if gui and version != tomllib.loads((NSH / "Cargo.toml").read_text())["package"]["version"]:
        raise ValueError("CLI and NSH versions differ")
    return version


def install(source, dest, mode=0o644):
    dest.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source, dest)
    dest.chmod(mode)


def verify_elf(path, arch):
    with path.open("rb") as f:
        header = f.read(20)
    if (len(header) != 20 or header[:6] != b"\x7fELF\x02\x01"
            or int.from_bytes(header[18:20], "little") != ARCH[arch][1]
            or int.from_bytes(header[16:18], "little") not in (2, 3)):
        raise ValueError(f"expected a Linux {arch} ELF executable: {path}")
    return subprocess.check_output(["readelf", "-d", path], text=True, env=dict(os.environ, LC_ALL="C"))


def icons(prefix):
    target = prefix / "share/icons/hicolor"
    for source, (vector, sizes) in GUI_ICONS.items():
        svg = ROOT / source
        if vector:
            install(svg, target / vector)
        for size in sizes:
            dest = target / f"{size}x{size}/apps/miocube.png"
            dest.parent.mkdir(parents=True, exist_ok=True)
            subprocess.run(["convert", "-background", "none", "-size", f"{size}x{size}", svg,
                            "-resize", f"{size}x{size}!", "-strip", "-define",
                            "png:exclude-chunk=date,time", f"PNG32:{dest}"], check=True)
            dest.chmod(0o644)


def stage(prefix, binaries, arch):
    for name in binaries:
        install(binaries[name], prefix / "bin" / name, 0o755)
    docs = prefix / "share/doc/miocube"
    install(ROOT / "LICENSE", docs / "copyright")
    for license_file in (ROOT / "LICENSES").glob("*.txt"):
        install(license_file, docs / license_file.name)
    install(ROOT / "platform/linux/README.md", docs / "README.md")
    units = ROOT / "packaging/systemd"
    install(units / "miocube.service", prefix / "lib/systemd/system/miocube.service")
    if GUI in binaries:
        install(PACK / "miocube.desktop", prefix / "share/applications/miocube.desktop")
        icons(prefix)
    return {name: verify_elf(prefix / "bin" / name, arch) for name in binaries}


def normalize(root, epoch):
    for path in [root, *root.rglob("*")]:
        if path.is_dir():
            path.chmod(0o755)
        os.utime(path, (epoch, epoch))


def tarball(prefix, dest, epoch):
    root = prefix.parent
    install(ROOT / "packaging/systemd/miocube-user.service",
            prefix / "share/systemd/user/miocube-user.service")
    for name in ("install.sh", "uninstall.sh"):
        install(PACK / name, root / name, 0o755)
    normalize(root, epoch)
    with dest.open("wb") as stream, gzip.GzipFile(filename="", mode="wb", fileobj=stream, mtime=epoch) as gz:
        with tarfile.open(fileobj=gz, mode="w|", format=tarfile.GNU_FORMAT) as tar:
            for path in sorted(root.rglob("*")):
                info = tar.gettarinfo(str(path), str(Path(dest.name[:-7]) / path.relative_to(root)))
                info.uid = info.gid = 0
                info.uname = info.gname = "root"
                if info.isfile():
                    with path.open("rb") as source:
                        tar.addfile(info, source)
                else:
                    tar.addfile(info)


def debian(prefix, dest, arch, version, epoch):
    work = prefix.parent.parent
    root = work / "deb"
    usr = root / "usr"
    shutil.copytree(prefix, usr)
    unit = usr / "lib/systemd/system/miocube.service"
    text = unit.read_text()
    if text.count("ExecStart=/usr/local/bin/miocube ") != 1:
        raise ValueError("system unit ExecStart changed")
    unit.write_text(text.replace("/usr/local/bin/miocube", "/usr/bin/miocube"))
    control = root / "DEBIAN"
    control.mkdir()
    for name in ("postinst", "prerm", "postrm"):
        install(PACK / "debian" / name, control / name, 0o755)
    binaries = sorted((usr / "bin").iterdir())
    # Resolve actual DT_NEEDED requirements against the target Debian sysroot.
    (work / "debian").mkdir()
    (work / "debian/control").write_text("Source: miocube\n\nPackage: miocube\nArchitecture: any\n")
    env = dict(os.environ, LC_ALL="C", SOURCE_DATE_EPOCH=str(epoch), DEB_HOST_ARCH=arch)
    dependencies = subprocess.check_output(["dpkg-shlibdeps", "-O", *binaries],
                                           cwd=work, text=True, env=env)
    deps = next((line.split("=", 1)[1] for line in dependencies.splitlines()
                 if line.startswith("shlibs:Depends=")), "")
    if not deps:
        raise ValueError("dpkg-shlibdeps returned no runtime dependencies")
    size = sum((p.stat().st_size + 1023) // 1024 if p.is_file() else 1 for p in usr.rglob("*"))
    fields = {"ARCH": arch, "VERSION": version, "SIZE": str(size), "DEPENDS": deps,
              "GUI": "\n Includes the MioCube desktop application." if (usr / "bin" / GUI).exists() else ""}
    template = (PACK / "debian/control.in").read_text()
    for key, value in fields.items():
        template = template.replace(f"@{key}@", value)
    (control / "control").write_text(template)
    (control / "control").chmod(0o644)
    normalize(root, epoch)
    subprocess.run(["dpkg-deb", "--root-owner-group", "--threads-max=1", "--build", root, dest],
                   check=True, env=env, stdout=subprocess.PIPE)


def package(args, binaries, work, report):
    version = package_version(args.with_gui)
    epoch = int(os.environ.get("SOURCE_DATE_EPOCH", "0"))
    if not 0 <= epoch <= 0xffffffff:
        raise ValueError("SOURCE_DATE_EPOCH outside gzip range")
    prefix = work / "tar/payload"
    report.update(version=version, epoch=epoch, dynamic=stage(prefix, binaries, args.arch))
    outputs = []
    if args.format in ("deb", "all"):
        arch = ARCH[args.arch][0]
        dest = work / f"miocube_{version}_{arch}.deb"
        debian(prefix, dest, arch, version, epoch)
        outputs.append(dest)
    if args.format in ("tar", "all"):
        dest = work / f"miocube-linux-{args.arch}.tar.gz"
        tarball(prefix, dest, epoch)
        outputs.append(dest)
    return outputs


def compile_graph(args, receipt, report, expected, pins):
    target = ROOT / "target"
    env = cache.build_environment(target, jobs=args.jobs)
    common = ["check" if args.mode == "check" else "build", "--locked", "--offline"]
    if args.mode == "release":
        common.append("--release")
    if args.arch != platform.machine():
        common.extend(["--target", f"{args.arch}-unknown-linux-gnu"])
    graphs = {CLI: ["-p", "miocube-cli"]}
    if args.with_gui:
        graphs[GUI] = ["--manifest-path", str(NSH / "Cargo.toml"), "--features", "linux-gui"]
        lock = tomllib.loads((NSH / "Cargo.lock").read_text())
        report["gitSources"] = sorted({p["source"] for p in lock["package"]
                                       if p.get("source", "").startswith("git+")})
    binaries = {}
    report["phases"] = {}
    with cache.cache_lease(target) as before:
        report["diskBefore"] = before
        for name, options in graphs.items():
            frozen_build.validate_inputs(ROOT, expected, input_paths(args.with_gui))
            output = receipt / name
            output.mkdir()
            phase = report["phases"][name] = {}
            if name == GUI:
                # The manifest's binary root is Windows-only. Build the Linux
                # entry in lib.rs directly, under the same frozen Cargo lease.
                command = ["check"] if args.mode == "check" else ["rustc", "--crate-type", "bin"]
                arguments = [*command, *common[1:], *options, "--lib"]
            else:
                arguments = [*common, *options, "--bin", name]
            artifacts = frozen_build.run_cargo(ROOT, output, arguments, env, phase)
            frozen_build.validate_inputs(ROOT, expected, input_paths(args.with_gui))
            if args.mode == "check":
                continue
            if name == GUI:
                # Cargo's executable field can be null for a library target.
                matches = [Path(path) for entry in artifacts
                           if Path(entry["target"]["src_path"]) == NSH / "src/lib.rs"
                           for path in entry["filenames"] if Path(path).suffix == ""]
            else:
                matches = [Path(entry["executable"]) for entry in artifacts
                           if entry["target"]["name"] == name and entry.get("executable")]
            if len(matches) != 1:
                raise RuntimeError(f"expected one built executable: {name}")
            binary = matches[0]
            frozen_build.capture_depfiles(ROOT, artifacts, output, expected, binary.with_suffix(".d"), phase)
            dynamic = verify_elf(binary, args.arch)
            if name == GUI and "libgtk-4.so" not in dynamic:
                raise RuntimeError("NSH binary does not link GTK4; check the Linux GUI entry point")
            binaries[name] = Path(pin_artifact(binary, pins / name))
        cache.bound_profile_executables(target)
    return binaries


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group()
    for mode in ("check", "debug", "release"):
        modes.add_argument("--" + mode, action="store_const", const=mode, dest="mode")
    modes.add_argument("--package-from", type=Path, help="repackage an existing Linux binary directory without Cargo")
    parser.set_defaults(mode="debug")
    parser.add_argument("--arch", choices=ARCH, default=platform.machine())
    parser.add_argument("--format", choices=("tar", "deb", "all"), default="all")
    desktop = parser.add_mutually_exclusive_group()
    desktop.add_argument("--with-gui", action="store_true", help="包含 GTK 4.14+ 桌面客户端")
    desktop.add_argument("--headless", action="store_true", help="仅打包 miocube daemon 和 CLI（默认）")
    parser.add_argument("--jobs", type=int, default=min(6, os.cpu_count() or 1))
    parser.add_argument("--output", type=Path, help="new receipt directory; packages are pinned under .artifacts/runs")
    args = parser.parse_args()
    if args.arch not in ARCH or args.jobs < 1:
        parser.error("unsupported Linux architecture or job count")
    if args.with_gui:
        try:
            validate_icons(ROOT)
        except ValueError as error:
            parser.error(str(error))
    if not args.package_from:
        if args.with_gui and (not shutil.which("pkg-config") or subprocess.run(
                ["pkg-config", "--atleast-version=4.14", "gtk4"], check=False).returncode):
            parser.error("桌面构建需要 pkg-config 和 GTK >= 4.14 开发包（libgtk-4-dev）；"
                         "仅交付 daemon 和 CLI 请改用 --headless")
        cache.ensure_worktree_allowed()
    with ExitStack() as active:
        if args.output:
            receipt = args.output.resolve()
            create_artifact_directory(receipt, active)
        else:
            receipt = cache.allocate_receipt_directory(f"linux-{args.mode}", active=active)
        # Offline packaging has no mutable Cargo outputs to pin. Keep those
        # archives in their own receipt, without evicting any real run.
        pins = receipt / "packages" if args.package_from else cache.ARTIFACTS / "runs" / receipt.name
        report = {"arch": args.arch, "mode": "repackage" if args.package_from else args.mode,
                  "gui": args.with_gui, "exit": 1, "receipt": str(receipt)}
        try:
            expected = {name: sha256(ROOT / name) for name in sorted(input_paths(args.with_gui))}
            (receipt / "inputs.json").write_text(json.dumps(expected, indent=2) + "\n")
            if args.mode != "check":
                create_artifact_directory(pins, active)
            if args.package_from:
                binaries = {name: args.package_from / name for name in ([CLI, GUI] if args.with_gui else [CLI])}
            else:
                binaries = compile_graph(args, receipt, report, expected, pins)
            if args.mode != "check":
                with tempfile.TemporaryDirectory(dir=receipt) as directory:
                    outputs = package(args, binaries, Path(directory), report)
                    frozen_build.validate_inputs(ROOT, expected, input_paths(args.with_gui))
                    report["packages"] = []
                    for path in outputs:
                        dest = pins / path.name
                        if args.package_from:
                            path.rename(dest)
                        else:
                            pin_artifact(path, dest)
                        report["packages"].append(dest)
            report["exit"] = 0
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
            report["reason"] = str(error)
        finally:
            (receipt / "build.json").write_text(json.dumps(report, indent=2, default=str) + "\n")
            print(json.dumps(report, default=str))
        return report["exit"]


if __name__ == "__main__":
    raise SystemExit(main())
