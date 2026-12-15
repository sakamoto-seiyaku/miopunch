#!/usr/bin/env python3
"""Unit tests for scripts/nsh_windows_ops.py path, BOM, and Session-1 helpers."""

import base64
from contextlib import ExitStack, redirect_stdout
import io
import json
import os
import shutil
import subprocess
from pathlib import Path
import re
import tempfile
import sys
import unittest
from unittest import mock
import zipfile
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parent))

import nsh_windows_e2e as e2e
import nsh_windows_ops as ops
from windows_interactive import quote


def ps_data(script):
    return [base64.b64decode(value).decode("utf-8")
            for value in re.findall(r"FromBase64String\('([A-Za-z0-9+/=]*)'\)", script)]


def workbench(*labels, debug=False, text_only=(), pid=42):
    names = ["设备", "跨屏", "网络", "设置", *labels]
    if debug:
        names.extend(["实时诊断", "复制诊断摘要"])
    return {"pid": pid, "texts": names, "controls": [
        {"name": name, "controlType": "Text" if name in text_only else "Button"} for name in names
    ]}


def machine_identity(target, script, **kwargs):
    if "MachineGuid" not in script:
        raise AssertionError("unexpected machine identity probe")
    return {"id": target.name}


class NshWindowsOpsTests(unittest.TestCase):
    def _write_wintun_pair(self, bundle):
        files = {}
        for name in ops.SERVICE_WINTUN_FILES:
            path = bundle / name
            path.write_bytes(("fixture: " + name).encode())
            files[name] = ops.sha256_file(path)
        patch = mock.patch.object(ops, "SERVICE_WINTUN_FILES", files)
        patch.start()
        self.addCleanup(patch.stop)

    def test_wsl_and_windows_drive_path_roundtrip(self):
        win = r"C:\Users\stati\AppData\Local\Temp\miocube-manual-live"
        wsl = ops.windows_to_wsl_path(win)
        self.assertEqual(wsl, Path("/mnt/c/Users/stati/AppData/Local/Temp/miocube-manual-live"))
        self.assertEqual(ops.wsl_to_windows_path(Path("/mnt/c/Users")), r"C:\Users")

    def test_parse_targets_distinguishes_local_wsl_from_ssh_hosts(self):
        targets = ops.parse_targets(" local, Main, laptop, LAPTOP, u22sz, wsl")
        self.assertEqual([t.name for t in targets], ["main", "laptop", "u22sz"])
        self.assertEqual(targets[0].transport, "wsl")
        self.assertIsNone(targets[0].ssh_host)
        self.assertEqual(targets[1].transport, "ssh")
        self.assertEqual(targets[1].ssh_host, "laptop")

    def test_encode_powershell_forces_utf8_console_and_utf16le_wire(self):
        encoded = ops.encode_powershell("Write-Output '链路信息 · 停止测速'")
        decoded = base64.b64decode(encoded).decode("utf-16le")
        self.assertIn("[System.Text.Encoding]::UTF8", decoded)
        self.assertIn("链路信息 · 停止测速", decoded)

    def test_session1_launch_uses_interactive_logon_and_deletes_registration(self):
        ps = ops.build_session1_launch_ps("'C:\\app\\MioCube-Onboarding.exe'", "--share-host", "'C:\\app'")
        self.assertIn("$def.Principal.LogonType = 3", ps)
        self.assertIn("$def.Principal.RunLevel = 0", ps)
        self.assertIn("$folder.DeleteTask($taskName, 0)", ps)

    def test_pair_registry_resolves_per_host_profiles_and_overrides(self):
        with tempfile.TemporaryDirectory() as tmp:
            pairs_file = Path(tmp) / "windows-pairs.json"
            h1, c1 = ops.parse_host_spec(r"main=C:\Users\stati\profile-a")
            h2, c2 = ops.parse_host_spec(r"u22sz=C:\Users\zy\profile-b|C:\Users\zy\live")
            ops.save_pairs({"pair-1": {"hosts": {h1: c1, h2: c2}}}, pairs_file)
            bindings = ops.resolve_bindings(pair="pair-1", hosts=None, pairs_file=pairs_file)
            self.assertEqual([b.target.name for b in bindings], ["main", "u22sz"])
            self.assertEqual(bindings[0].data_dir, r"C:\Users\stati\profile-a")
            self.assertEqual(bindings[1].data_dir, r"C:\Users\zy\profile-b")
            self.assertEqual(bindings[1].install_dir, r"C:\Users\zy\live")


    def test_pair_aliases_are_deduplicated_without_discarding_conflicting_profiles(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "pairs.json"
            profile = {"dataDir": r"C:\profile"}
            hosts = {"local": profile, "MAIN": profile, "laptop": {}}
            ops.save_pairs({"fixture": {"hosts": hosts}}, path)
            bindings = ops.resolve_bindings(pair="fixture", hosts=None, pairs_file=path)
            self.assertEqual([b.target.name for b in bindings], ["main", "laptop"])
            hosts["MAIN"] = {"dataDir": r"C:\different"}
            ops.save_pairs({"fixture": {"hosts": hosts}}, path)
            with self.assertRaisesRegex(ValueError, "conflicting settings"):
                ops.resolve_bindings(pair="fixture", hosts=None, pairs_file=path)

    def test_e2e_rejects_aliases_of_one_machine_before_scheduling(self):
        with mock.patch.object(e2e, "allocate_run_dir") as allocate, \
             mock.patch.object(e2e, "run_powershell_json", return_value={"id": "same-machine"}) as identity, \
             mock.patch("sys.stderr", new_callable=io.StringIO) as stderr:
            with self.assertRaises(SystemExit) as failure:
                e2e.main(["--hosts", "main,local"])
            self.assertEqual(failure.exception.code, 2)
            self.assertIn("after resolving aliases", stderr.getvalue())
            identity.assert_not_called()
            with self.assertRaises(SystemExit) as failure:
                e2e.main(["--hosts", "main,ssh-alias"])
            self.assertEqual(failure.exception.code, 2)
            self.assertIn("same Windows machine", stderr.getvalue())
            self.assertEqual(identity.call_count, 2)
            allocate.assert_not_called()

    def test_powershell_emits_utf8_string_data_not_path_syntax(self):
        path = r"C:\Program Files\‘MioCube’ [test]&'name\$here"
        script = ops.build_service_control_ps("install-service", path)
        self.assertIn(path, ps_data(script))
        self.assertNotIn(path, script)
        self.assertIn("[System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String(", script)
        self.assertEqual(ps_data(quote("")), [""])
        self.assertEqual(ps_data(quote(path)), [path])
        args = f'--data-dir "{path}"'
        launch = ops.build_session1_launch_ps(quote(path), args, quote(path))
        self.assertIn(args, ps_data(launch))
        self.assertNotIn(args, launch)

    def test_summarize_link_log_lines_extracts_direct_path_and_switches(self):
        lines = [
            json.dumps({
                "event": "member-path",
                "result": "selected",
                "peer": "peer-a",
                "detail": {
                    "kind": "direct",
                    "pathId": "3",
                    "addressScope": "private-lan",
                    "transport": {"transport": "udp", "addressScope": "private-lan"},
                    "stats": {"minRttUs": 2100, "rttUs": 3400},
                },
            }),
        ]
        summary = ops.summarize_link_log_lines(lines)
        self.assertEqual(summary["selectedKind"], "direct")
        self.assertEqual(summary["selectedPathId"], "3")
        self.assertEqual(summary["addressScope"], "private-lan")
        self.assertEqual(summary["transport"], "udp")
        self.assertEqual(summary["pathSwitches"], 1)
        self.assertEqual(summary["minRttUs"], 2100)

    def test_summarize_link_log_lines_accepts_zero_switch_established_direct_session(self):
        lines = [
            json.dumps({
                "event": "member-session",
                "result": "established",
                "peer": "peer-a",
                "detail": {
                    "paths": [{"id": "0", "kind": "direct", "selected": True, "rttUs": 5600}],
                    "pathDetails": [{
                        "pathId": "0",
                        "kind": "direct",
                        "selected": True,
                        "transport": {"transport": "udp", "addressScope": "private-lan"},
                        "stats": {"minRttUs": 3551, "rttUs": 5600},
                    }],
                },
            }),
        ]
        summary = ops.summarize_link_log_lines(lines)
        self.assertEqual(summary["selectedKind"], "direct")
        self.assertEqual(summary["selectedPathId"], "0")
        self.assertEqual(summary["addressScope"], "private-lan")
        self.assertEqual(summary["transport"], "udp")
        self.assertEqual(summary["pathSwitches"], 0)
        self.assertEqual(summary["minRttUs"], 3551)
        self.assertEqual(summary["rttUs"], 5600)

    def test_ui_helpers_and_json_parser(self):
        ps = ops.build_ui_helpers_ps()
        self.assertIn("TreeWalker]::RawViewWalker", ps)
        self.assertIn("PrintWindow", ps)
        self.assertIn("NativeWindowHandle", ps)
        self.assertIn("ProcessIdProperty", ps)
        self.assertIn(
            '[DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr value);',
            ps,
        )
        self.assertIn(
            '[DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr value);',
            ps,
        )
        parsed = ops.parse_exec_ps_json(
            {"exit": 0, "stdout": "noise\n{\"host\":\"main\",\"ok\":true}\n", "stderr": ""},
            "main",
        )
        self.assertEqual(parsed, {"host": "main", "ok": True})
        with self.assertRaises(RuntimeError):
            ops.parse_exec_ps_json({"exit": 1, "stdout": "", "stderr": "boom"}, "laptop")

    def test_e2e_scenario_parsing_and_run_dir_rotation(self):
        self.assertEqual(e2e.parse_scenarios("core"), ["link", "clipboard", "files", "input"])
        self.assertEqual(e2e.parse_scenarios("all"), ["link", "clipboard", "files", "input", "stream"])
        self.assertEqual(e2e.parse_scenarios("clipboard,link,clipboard"), ["clipboard", "link"])
        with self.assertRaises(ValueError):
            e2e.parse_scenarios("unknown")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            dirs = []
            for _ in range(5):
                d = e2e.allocate_run_dir(root, keep=3)
                dirs.append(d)
            remaining = [p for p in root.iterdir() if p.is_dir() and p.name.startswith("win-e2e-")]
            self.assertEqual(len(remaining), 3)
            self.assertIn(dirs[-1], remaining)

    def test_service_cli_flags_and_default_scenario_order(self):
        parser = e2e.build_parser()
        standalone = parser.parse_args([])
        self.assertFalse(standalone.service_mode)
        self.assertEqual(standalone.scenario, "core")

        service = parser.parse_args(["--service-mode"])
        self.assertTrue(service.service_mode)
        self.assertEqual(service.service_scenarios, [
            "desktop-agent", "collab-conn3", "files-conn4", "cli-localapi",
        ])
        selected = parser.parse_args([
            "--service-mode", "--service-scenarios", "files-conn4,desktop-agent,files-conn4",
        ])
        self.assertEqual(selected.service_scenarios, ["files-conn4", "desktop-agent"])
        self.assertEqual(e2e.parse_service_scenarios("cold-install"), ["cold-install"])
        for invalid in ("clipboard", "files-conn4,cold-install"):
            with self.subTest(invalid=invalid), mock.patch("sys.stderr", new_callable=io.StringIO):
                with self.assertRaises(SystemExit) as failure:
                    parser.parse_args(["--service-mode", "--service-scenarios", invalid])
                self.assertEqual(failure.exception.code, 2)

    def test_service_dispatch_writes_each_report_and_retains_active_lease(self):
        names = {
            "desktop-agent": "_desktop_agent",
            "collab-conn3": "_service_clipboard_and_drag",
            "files-conn4": "_service_files",
            "cli-localapi": "_service_cli",
        }
        seen = []

        def fixture(name):
            def scenario(_args, bindings, run_dir, checks):
                self.assertEqual([b.target.name for b in bindings], ["laptop", "main"])
                self.assertTrue(e2e.directory_is_active(run_dir))
                seen.append(name)
                checks["hostEvidence"] = {"ok": True}
                if name == "collab-conn3":
                    raise RuntimeError("fixture peer failed to receive the drag")
            return scenario

        with tempfile.TemporaryDirectory() as tmp, ExitStack() as patches:
            root = Path(tmp)
            allocate = e2e.allocate_run_dir
            patches.enter_context(mock.patch.object(
                e2e, "allocate_run_dir", side_effect=lambda **kw: allocate(root, **kw),
            ))
            for name, function in names.items():
                patches.enter_context(mock.patch.object(e2e, function, side_effect=fixture(name)))
            patches.enter_context(mock.patch.object(e2e, "_prepare_service_ui_operators"))
            standalone = patches.enter_context(mock.patch.object(e2e, "_execute_e2e"))
            patches.enter_context(mock.patch.object(e2e, "run_powershell_json", side_effect=machine_identity))
            printed = patches.enter_context(redirect_stdout(io.StringIO()))
            code = e2e.main(["--hosts", "main,laptop", "--reverse", "--service-mode"])
            self.assertEqual(code, 1)
            self.assertEqual(seen, list(names))
            standalone.assert_not_called()

            summary = json.loads(printed.getvalue())
            run_dir = Path(summary["runDir"])
            self.assertFalse(e2e.directory_is_active(run_dir))
            self.assertEqual(summary, json.loads((run_dir / "summary.json").read_text()))
            self.assertEqual(summary["scenarios"], list(names))
            self.assertFalse(summary["ok"])
            for name in names:
                item = json.loads((run_dir / f"{name}.json").read_text())
                self.assertEqual(item, summary["results"][name])
                self.assertEqual(item["ok"], name != "collab-conn3")
                self.assertTrue(item["checks"]["hostEvidence"]["ok"])
            self.assertIn("failed to receive the drag", summary["results"]["collab-conn3"]["error"])


    def test_cold_install_commits_only_after_both_hosts_pass(self):
        self._check_cold_install(None)

    def test_cold_install_rolls_back_first_host_when_second_deploy_fails(self):
        self._check_cold_install("deploy")

    def test_cold_install_rolls_back_both_hosts_when_second_init_fails(self):
        self._check_cold_install("init")

    def _check_cold_install(self, fail_at):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bundle = root / "bundle"
            media = bundle / "media-runtime"
            media.mkdir(parents=True)
            for artifact in [bundle / "MioCube-Onboarding.exe", bundle / "miocube.exe",
                             *[media / name for name in ops.REQUIRED_MEDIA_DLLS]]:
                artifact.write_bytes(b"fixture")
            self._write_wintun_pair(bundle)
            runs = root / "runs"
            allocate = e2e.allocate_run_dir
            events = []
            run_ids = []

            def preflight(target, install_dir):
                self.assertIsNone(install_dir)
                events.append((target.name, "preflight"))

            def deploy(target, staged, install_dir, *, cold_run):
                self.assertIsNone(install_dir)
                self.assertTrue(e2e.directory_is_active(staged.parent))
                self.assertTrue((staged / "miocube.exe").is_file())
                for name, digest in ops.SERVICE_WINTUN_FILES.items():
                    self.assertEqual(ops.sha256_file(staged / name), digest)
                self.assertEqual(set(p.name for p in (staged / "media-runtime").iterdir()),
                                 set(ops.REQUIRED_MEDIA_DLLS))
                events.append((target.name, "deploy"))
                run_ids.append(cold_run)
                if target.name == "laptop" and fail_at == "deploy":
                    raise RuntimeError("laptop deployment failed during verification")
                return {"installDir": r"C:\Program Files\MioCube", "verification": {
                    "service": "Running", "status": {"snapshot": {"stage": "unconfigured"}},
                }}

            def host(target, script, **_kwargs):
                if "'init', '--alias'" in script:
                    operation, payload = "init", {"created": True}
                elif "Confirm-PrivateState" in script:
                    operation, payload = "state", {"session": 0, "protectedDacl": True,
                                                     "dpapiEnvelopeFiles": ["node.key"],
                                                     "originalServicePid": 77, "restartedServicePid": 88}
                else:
                    self.assertIn("Invoke-MioCli @('status')", script)
                    if "Invoke-MioCli @('status') -ProbeStartup" in script:
                        self.assertIn("$expectedServicePid = 88", script)
                    operation, payload = "status", {
                        "host_mode": "windows_service", "node_id": target.name, "stage": "running",
                    }
                events.append((target.name, operation))
                if target.name == "laptop" and fail_at == operation:
                    raise RuntimeError("laptop initialization failed")
                return payload

            def finish(target, install_dir, cold_run, *, rollback):
                self.assertEqual(install_dir, None if rollback else r"C:\Program Files\MioCube")
                self.assertEqual(cold_run, run_ids[0])
                if rollback and target.name == "laptop" and fail_at == "deploy":
                    events.append((target.name, "no published journal"))
                    return
                events.append((target.name, "rollback" if rollback else "commit"))
                if rollback and target.name == "laptop":
                    raise RuntimeError("laptop rollback retained its backup")

            with mock.patch.object(e2e, "preflight_cold_service_host", side_effect=preflight), \
                 mock.patch.object(e2e, "run_service_powershell_json", side_effect=host), \
                 mock.patch.object(e2e, "run_powershell_json", side_effect=machine_identity), \
                 mock.patch.object(e2e, "deploy_service_host", side_effect=deploy), \
                 mock.patch.object(e2e, "finish_cold_service_host", side_effect=finish), \
                 mock.patch.object(e2e, "allocate_run_dir", side_effect=lambda **kw: allocate(runs, **kw)), \
                 redirect_stdout(io.StringIO()) as printed:
                code = e2e.main(["--service-mode", "--service-scenarios", "cold-install",
                                 "--service-bundle", str(bundle), "--hosts", "main,laptop"])
            self.assertEqual(code, int(fail_at is not None))
            self.assertEqual(len(set(run_ids)), 1)
            prefix = [
                ("main", "preflight"), ("laptop", "preflight"),
                ("main", "deploy"), ("main", "init"), ("main", "status"),
                ("main", "state"), ("main", "status"), ("laptop", "deploy"),
            ]
            self.assertEqual(events[:len(prefix)], prefix)
            summary = json.loads(printed.getvalue())
            self.assertFalse(list(Path(summary["runDir"]).glob("service-bundle-*")))
            cold = summary["results"]["cold-install"]
            self.assertTrue(cold["checks"]["main"]["initialized"])
            if fail_at == "deploy":
                self.assertEqual(events[len(prefix):], [("laptop", "no published journal"), ("main", "rollback")])
                self.assertIn("verification", cold["error"])
            elif fail_at == "init":
                self.assertEqual(events[len(prefix):],
                                 [("laptop", "init"), ("laptop", "rollback"), ("main", "rollback")])
                self.assertIn("initialization", cold["error"])
                self.assertIn("retained its backup", cold["cleanupErrors"][0])
            else:
                self.assertTrue(summary["ok"])
                self.assertEqual(events[len(prefix):], [
                    ("laptop", "init"), ("laptop", "status"), ("laptop", "state"), ("laptop", "status"),
                    ("laptop", "commit"), ("main", "commit"),
                ])
                self.assertEqual(cold["checks"]["laptop"]["machineState"]["dpapiEnvelopeFiles"], ["node.key"])

    def test_active_e2e_run_survives_rotation_until_lease_released(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with ExitStack() as lease:
                active = e2e.allocate_run_dir(root, keep=1, active=lease)
                self.assertTrue((active / ".active").exists())
                for _ in range(3):
                    e2e.allocate_run_dir(root, keep=1)
                    self.assertTrue(active.exists())
            e2e.allocate_run_dir(root, keep=1)
            self.assertFalse(active.exists())

    def test_allocate_run_dir_rejects_symlinked_root_and_never_deletes_symlink_targets(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            outside = base / "outside"
            outside.mkdir()
            (outside / "keep.txt").write_text("safe")
            symlinked_root = base / "artifacts" / "runs"
            symlinked_root.parent.mkdir(parents=True)
            symlinked_root.symlink_to(outside)
            with self.assertRaises(RuntimeError):
                e2e.allocate_run_dir(symlinked_root, keep=1)
            self.assertTrue((outside / "keep.txt").exists())

            real_runs = base / "real_artifacts" / "runs"
            real_runs.mkdir(parents=True)
            sneaky = real_runs / "win-e2e-99999999T000000Z-sym000"
            sneaky.symlink_to(outside)
            first = e2e.allocate_run_dir(real_runs, keep=1)
            second = e2e.allocate_run_dir(real_runs, keep=1)
            self.assertTrue(second.exists())
            self.assertFalse(first.exists())
            self.assertTrue(sneaky.is_symlink())
            self.assertTrue((outside / "keep.txt").exists())

    def test_remote_deploy_only_removes_its_own_stage_zip(self):
        target = ops.WindowsTarget("laptop", "ssh", "laptop")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / "MioCube-Onboarding.exe"
            binary.write_bytes(b"service")
            media = root / "media-runtime"
            media.mkdir()
            scripts = []
            zip_path = r"C:\Users\owner\AppData\Local\Temp\miocube-stage-abc.zip"
            def run_ps(_target, script, **_kwargs):
                scripts.append(script)
                if "zipPath = $zipPath" in script:
                    return {"installDir": r"C:\live", "zipPath": zip_path,
                            "existingExeSha": "", "mediaHashes": {}}
                return {"binarySha256": ops.sha256_file(binary)}
            with mock.patch.object(ops, "run_powershell_json", side_effect=run_ps), \
                 mock.patch.object(ops, "stop_host", return_value={"stoppedPids": []}), \
                 mock.patch.object(ops.subprocess, "run", return_value=mock.Mock(returncode=0, stderr="")):
                ops.deploy_host(target, binary, ops.sha256_file(binary), media, None)
            combined = "\n".join(scripts)
            self.assertNotIn("miocube-stage-*.zip", combined)
            self.assertIn("Remove-Item -LiteralPath $zip", combined)
            self.assertIn(zip_path, ps_data(combined))

    def test_failed_stage_upload_removes_only_its_partial_zip(self):
        target = ops.WindowsTarget("laptop", "ssh", "laptop")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / "MioCube-Onboarding.exe"
            binary.write_bytes(b"service")
            media = root / "media-runtime"
            media.mkdir()
            zip_path = r"C:\Temp\miocube-stage-own.zip"
            scripts = []
            def run_ps(_target, script, **_kwargs):
                scripts.append(script)
                if "zipPath = $zipPath" in script:
                    return {"installDir": r"C:\live", "zipPath": zip_path,
                            "existingExeSha": "", "mediaHashes": {}}
                return {"removed": True}
            with mock.patch.object(ops, "run_powershell_json", side_effect=run_ps), \
                 mock.patch.object(ops, "stop_host", return_value={"stoppedPids": []}), \
                 mock.patch.object(ops.subprocess, "run", return_value=mock.Mock(returncode=1, stderr="upload failed")):
                with self.assertRaisesRegex(RuntimeError, "upload failed"):
                    ops.deploy_host(target, binary, ops.sha256_file(binary), media, None)
            self.assertIn("Remove-Item -LiteralPath", scripts[-1])
            self.assertIn(zip_path, ps_data(scripts[-1]))
            self.assertNotIn("miocube-stage-*.zip", scripts[-1])

    def test_service_command_construction_and_bundle(self):
        install = ops.build_service_control_ps("install-service", r"C:\Program Files\MioCube")
        uninstall = ops.build_service_control_ps("uninstall-service", None)
        status = ops.build_service_control_ps("service-status", None)
        self.assertIn("--install-service", install)
        self.assertIn("--uninstall-service", uninstall)
        self.assertIn("Get-CimInstance Win32_Service", status)
        self.assertIn("else { 'NotInstalled' }", status)
        self.assertIn("if ($state -eq 'Running')", status)
        self.assertIn("$native.exit -eq 3 -and $snapshot.stage -eq 'unconfigured'", status)
        self.assertIn("service = $state; status = $status", status)
        for action_script in (install, uninstall):
            self.assertLess(action_script.index("Assert-MioServicePath $service"),
                            action_script.index("Invoke-MioServiceRegistration '--"))
            self.assertIn("[IO.Path]::GetFullPath($registered).Equals($exe", action_script)
        self.assertIn("Invoke-MioNativeCli $cli @('status', '--service-name'", status)
        with tempfile.TemporaryDirectory() as tmp:
            bundle = Path(tmp)
            (bundle / "MioCube-Onboarding.exe").write_bytes(b"exe")
            (bundle / "miocube.exe").write_bytes(b"cli")
            self._write_wintun_pair(bundle)
            expected = ["MioCube-Onboarding.exe", "miocube.exe", "wintun.dll", "WINTUN-LICENSE.txt"]
            self.assertEqual([p.name for p in ops.service_bundle_files(bundle)], expected)
            target = ops.WindowsTarget("laptop", "ssh", "laptop")
            scripts = []
            uploaded = []
            def run_ps(_target, script, **_kwargs):
                scripts.append(script)
                if "zipPath = $zip" in script:
                    return {"zipPath": r"C:\Temp\miocube-stage-abc.zip"}
                return {"removed": True} if "@{ removed =" in script else {"ok": True}
            def scp(command, **kwargs):
                archive_path = Path(command[-2])
                self.assertEqual(kwargs["timeout"], 60 + (archive_path.stat().st_size + 262143) // 262144)
                with zipfile.ZipFile(archive_path) as archive:
                    uploaded.extend(archive.namelist())
                return mock.Mock(returncode=0, stderr="")
            with mock.patch.object(ops, "run_service_powershell_json", side_effect=run_ps), \
                 mock.patch.object(ops.subprocess, "run", side_effect=scp):
                result = ops.deploy_service_host(target, bundle, None)
            self.assertTrue(result["uploadRemoved"])
            self.assertEqual(uploaded, expected)
            self.assertIn("--install-service", "\n".join(scripts))
            self.assertIn("Start-Service", "\n".join(scripts))
            self.assertIn("Remove-Item -LiteralPath", scripts[-1])


    def test_missing_service_cli_fails_before_upload_or_host_contact(self):
        target = ops.resolve_target("laptop")
        with tempfile.TemporaryDirectory() as tmp, \
             mock.patch.object(ops, "run_service_powershell_json") as remote, \
             mock.patch.object(ops.subprocess, "run") as scp:
            bundle = Path(tmp)
            (bundle / "MioCube-Onboarding.exe").touch()
            with self.assertRaisesRegex(FileNotFoundError, "miocube.exe required for service readiness"):
                ops.deploy_service_host(target, bundle, None)
        remote.assert_not_called()
        scp.assert_not_called()

    def test_invalid_wintun_pair_never_contacts_host(self):
        for missing, corrupt in [
            ({"wintun.dll", "WINTUN-LICENSE.txt"}, None),
            ({"WINTUN-LICENSE.txt"}, None), ({"wintun.dll"}, None),
            (set(), "wintun.dll"), (set(), "WINTUN-LICENSE.txt"),
        ]:
            with self.subTest(missing=missing, corrupt=corrupt), tempfile.TemporaryDirectory() as tmp, \
                 mock.patch.object(ops, "run_service_powershell_json") as remote:
                bundle = Path(tmp)
                self._write_wintun_pair(bundle)
                for name in ("miocube.exe", "MioCube-Onboarding.exe"):
                    (bundle / name).touch()
                for name in missing:
                    (bundle / name).unlink()
                if corrupt:
                    (bundle / corrupt).write_bytes(b"damaged")
                with self.assertRaisesRegex((FileNotFoundError, ValueError), "Wintun"):
                    ops.deploy_service_host(ops.resolve_target("main"), bundle, None)
                remote.assert_not_called()

    def test_cold_install_rejects_incomplete_bundle_before_host_identity_probe(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for name in ("MioCube-Onboarding.exe", "miocube.exe"):
                (root / name).touch()
            allocate = e2e.allocate_run_dir
            with mock.patch.object(e2e, "allocate_run_dir", side_effect=lambda **kw: allocate(root / "runs", **kw)), \
                 mock.patch.object(e2e, "run_powershell_json") as identity, \
                 mock.patch.object(e2e, "preflight_cold_service_host") as preflight, \
                 redirect_stdout(io.StringIO()) as printed:
                code = e2e.main(["--hosts", "main,laptop", "--service-mode", "--service-scenarios",
                                 "cold-install", "--service-bundle", str(root)])
            self.assertEqual(code, 1)
            self.assertIn("incomplete Wintun service bundle", printed.getvalue())
            identity.assert_not_called()
            preflight.assert_not_called()

    def test_upgrade_recovers_under_lock_before_new_manifest_or_service_stop(self):
        script = ops.build_deploy_service_ps(None, r"C:\Test\x.zip", "digest", ".deploy-service", cold=False)
        recovery = script.index("'applying' { Restore-MioDeploy $previous }")
        self.assertLess(script.index("$deployLock.WaitOne"), recovery)
        self.assertLess(recovery, script.index("Assert-DeployWintun $staged"))
        apply = script.split("$journal.phase = 'applying'", 1)[1]
        for earlier, later in [
            ("Publish-DeployJournal", "Set-MioStartup 'disabled'"),
            ("Set-MioStartup 'disabled'", "Stop-MioService | Out-Null"),
            ("Assert-DeployWintun $installDir", "Assert-MioServicePath $registered"),
            ("Assert-MioServicePath $registered", "Start-Service -Name"),
            ("$verification = Get-MioServiceStatus", "$journal.phase = 'verified'"),
        ]:
            self.assertLess(apply.index(earlier), apply.index(later))
        restore = script.split("function Restore-MioDeploy($journal) {", 1)[1].split("\n}\n", 1)[0]
        self.assertLess(restore.index("if ($errors.Count)"), restore.index("Set-MioStartup $journal.startMode"))
        self.assertLess(restore.index("if ($journal.wasRunning)"), restore.index("Start-Service -Name"))
        self.assertIn("if ($journal.cold -and $journal.registry)", restore)

    def test_service_verification_failure_enters_rollback_before_backup_cleanup(self):
        script = ops.build_deploy_service_ps(None, r"C:\Test\x.zip", "digest", ".deploy-test", cold=False)
        deploy = script.split("$journal.phase = 'applying'", 1)[1]
        verify = deploy.index("$verification = Get-MioServiceStatus")
        rollback = deploy.index("Restore-MioDeploy $journal")
        delete = deploy.index("if (-not $keepWork -and (Test-Path -LiteralPath $work))")
        self.assertLess(verify, rollback)
        self.assertLess(rollback, delete)
        self.assertIn("} catch {\n        $failure = $_\n        try {\n            Restore-MioDeploy $journal", deploy)
        self.assertIn("throw $failure", deploy[rollback:delete])

    def test_cold_rollback_consumes_the_pre_mutation_journal_for_this_run(self):
        target = ops.resolve_target("laptop")
        with mock.patch.object(ops, "run_service_powershell_json") as remote:
            ops.finish_cold_service_host(target, None, "one-run", rollback=True)
        script = remote.call_args.args[1]
        self.assertIn("MioCube.deploy-one-run", ps_data(script))
        cleanup = script.split("$journalFile = Join-Path $work 'journal.xml'", 1)[1]
        self.assertLess(cleanup.index("@{ finished = $false }"), cleanup.index("Restore-MioDeploy $journal"))
        self.assertLess(cleanup.index("backup retained at $work"), cleanup.rindex("Remove-MioTransaction"))
        self.assertLess(cleanup.index("$deployLock.WaitOne"), cleanup.index("Import-Clixml"))
        deploy = ops.build_deploy_service_ps(None, r"C:\Test\x.zip", "digest", ".deploy-one-run", cold=True)
        first_publish = deploy.index("Publish-DeployJournal", deploy.index("$new = $work +"))
        self.assertLess(first_publish, deploy.index("[IO.Compression.ZipFile]::OpenRead($sealedZip)"))
        publish = deploy.index("Publish-DeployJournal", deploy.index("$journal.phase = 'applying'"))
        self.assertLess(deploy.index("Copy-MioFile $dest $saved"), publish)
        self.assertLess(deploy.index("@(Save-InstallRegistry)"), publish)
        for mutation in ("if ($journal.hadService) { Stop-MioService", "[IO.File]::Replace($item.source",
                         "Invoke-MioServiceRegistration '--install-service'", "Start-Service -Name"):
            self.assertGreater(deploy.index(mutation, publish - 1), publish)

    def test_service_rollback_restores_values_through_a_writable_registry_handle(self):
        script = ops.build_deploy_service_ps(None, r"C:\Test\x.zip", "digest", ".deploy-test", cold=True)
        restore = script.split("function Restore-MioDeploy($journal) {", 1)[1].split("\n}\n", 1)[0]
        self.assertNotIn("Get-Item -LiteralPath $entry.key", restore)
        self.assertIn(r"$hivePrefix = 'HKLM:\'", restore)
        self.assertIn("$subKey = $entry.key.Substring($hivePrefix.Length)", restore)
        writable = restore.index("[Microsoft.Win32.Registry]::LocalMachine.OpenSubKey($subKey, $true)")
        set_value = restore.index("$key.SetValue($entry.name, $entry.value, [Microsoft.Win32.RegistryValueKind]$entry.kind)")
        delete_value = restore.index("$key.DeleteValue($entry.name, $false)")
        dispose = restore.index("$key.Dispose()")
        self.assertLess(writable, set_value)
        self.assertLess(writable, delete_value)
        self.assertLess(max(set_value, delete_value), dispose)

    def test_service_rollback_removes_created_directories_deepest_first(self):
        script = ops.build_deploy_service_ps(None, r"C:\Test\x.zip", "digest", ".deploy-test", cold=True)
        restore = script.split("function Restore-MioDeploy($journal) {", 1)[1].split("\n}\n", 1)[0]
        self.assertLess(restore.index("Sort-Object Length -Descending"), restore.index("[IO.Directory]::Delete"))
        self.assertLess(restore.index("[IO.Directory]::Delete"), restore.index("if ($errors.Count)"))


    def test_service_rollback_stop_failure_keeps_backup_and_only_cleans_upload(self):
        target = ops.resolve_target("laptop")
        zip_path = r"C:\Users\O’Neil\AppData\Local\Temp\miocube-stage-owned.zip"
        calls = []
        error = RuntimeError("deployment failed: invalid readiness; rollback failed: Stop-Service denied; backup retained")

        def remote(_target, script, **kwargs):
            calls.append(script)
            if "zipPath = $zip" in script:
                return {"zipPath": zip_path}
            if "deployment failed:" in script:
                stop = script.split("function Stop-MioService {", 1)[1].split("function Restore-MioDeploy", 1)[0]
                for operation in ("Get-MioService", "Get-Service -Name", "Stop-Service", ".WaitForStatus('Stopped'"):
                    self.assertIn(operation, stop)
                restore = script.split("function Restore-MioDeploy", 1)[1]
                self.assertLess(restore.index("$present = Stop-MioService"), restore.index("foreach ($item in $journal.changed)"))
                self.assertIn('catch { $errors.Add("SCM: $_") }', restore)
                self.assertIn('catch { $errors.Add("registry ', restore)
                self.assertLess(script.index("$keepWork = $true", script.index("Restore-MioDeploy $journal", script.index("$failure = $_"))),
                                script.index("rollback failed: $_; backup retained"))
                raise error
            return {"removed": True}

        with tempfile.TemporaryDirectory() as tmp, \
             mock.patch.object(ops, "run_service_powershell_json", side_effect=remote), \
             mock.patch.object(ops.subprocess, "run", return_value=mock.Mock(returncode=0)):
            bundle = Path(tmp)
            self._write_wintun_pair(bundle)
            for name in ("MioCube-Onboarding.exe", "miocube.exe"):
                (bundle / name).touch()
            with self.assertRaisesRegex(RuntimeError, "Stop-Service denied; backup retained") as raised:
                ops.deploy_service_host(target, bundle, None)
        self.assertIs(raised.exception, error)
        self.assertEqual(len(calls), 3)
        self.assertEqual(ps_data(calls[-1]), [zip_path])
        self.assertNotIn("$work", calls[-1])

    def test_cli_native_output_has_separate_utf8_streams_and_terminal_kind(self):
        script = e2e._SERVICE_CLI_PS
        self.assertIn("$psi.StandardOutputEncoding = [Text.UTF8Encoding]::new($false, $true)", script)
        self.assertIn("$psi.StandardErrorEncoding = [Text.UTF8Encoding]::new($false, $true)", script)
        self.assertIn("$proc.StandardOutput.ReadToEndAsync()", script)
        self.assertIn("$proc.StandardError.ReadToEndAsync()", script)
        self.assertIn("$result.status -cne $kind", script)
        self.assertIn("$native.exit -ne $expectedExit", script)
        self.assertIn("'ping' { 'peer_ping' }", script)
        self.assertIn("(Invoke-MioCli @('forward', 'rm', '0') 4).code", e2e._CLI_DENIAL_PS)
        self.assertIn("(Invoke-MioCli @('set', '--clear-operator') 4).code", e2e._CLI_DENIAL_PS)

    def test_live_service_preflight_checks_both_hosts_before_launch_and_pins_ui(self):
        bindings = ops.resolve_bindings(pair=None, hosts="main,laptop")
        events = []

        def admin(binding, script, **kwargs):
            name = binding.target.name
            if "must be unlocked" in script:
                events.append((name, "console"))
                return {"session": 1}
            self.assertIn("Confirm-MioServiceProcess", script)
            self.assertIn("$process.SessionId -ne 0", script)
            self.assertIn("$process.ExecutablePath -ne $exe", script)
            self.assertIn("$owner.Sid -ne 'S-1-5-18'", script)
            if "RunEx" in script:
                events.append((name, "launch"))
                self.assertIn("RunEx($null, 4, 1, $null)", script)
                self.assertEqual(binding.target.service_pid, 200)
                return {"existing": True}
            if "companionPid = $companions.ProcessId" in script:
                self.assertIn("$_.SessionId -eq 1", script)
                return {"companionPid": 301 if name == "main" else 302}
            return {"computer": name, "installDir": r"C:\Program Files\MioCube", "servicePid": 200}

        with mock.patch.object(e2e, "_service_admin", side_effect=admin), \
             mock.patch.object(e2e, "_service_status", return_value={"stage": "running", "network_id": "id"}), \
             mock.patch.object(e2e, "_service_console", return_value={"ready": True}) as console:
            active, _ = e2e._service_layout(bindings)
        self.assertEqual(events, [("main", "console"), ("laptop", "console"), ("main", "launch"), ("laptop", "launch")])
        self.assertEqual([b.target.companion_pid for b in active], [301, 302])
        for call in console.call_args_list:
            script = call.args[1]
            self.assertIn("if ($true -and $proc.MainWindowHandle -eq 0)", script)
            self.assertIn("Start-Process -FilePath $exe -WorkingDirectory $installDir", script)
            self.assertNotIn("--tray", script)
            self.assertIn("Get-Process -Id $MioCubeCompanionPid -ErrorAction Stop", script)
            self.assertIn("$proc.SessionId -ne 1 -or $proc.Path -ne $exe", script)
            self.assertIn("if ($proc.MainWindowHandle -ne 0) { break }", script)
            self.assertIn("if ($proc.MainWindowHandle -eq 0) { throw", script)
        with mock.patch.object(ops, "_exec_ps_oneshot_session1", return_value={}) as session:
            ops.exec_ps_on_host(active[0].target, "Get-MioCubeMainWindow", session1=True, sta=True, timeout=1,
                                use_bridge=False)
        self.assertTrue(session.call_args.args[1].startswith("$MioCubeServicePid = 200\n$MioCubeCompanionPid = 301\n"))
        helpers = ops.build_ui_helpers_ps()
        self.assertIn("Get-Process -Id $MioCubeCompanionPid -ErrorAction Stop", helpers)
        self.assertIn("Get-Process -Id $MioCubeServicePid -ErrorAction Stop", helpers)

    def test_service_ui_operator_alignment_restores_on_success_and_failure(self):
        bindings = ops.resolve_bindings(pair=None, hosts="main,laptop")
        for fail in (False, True):
            events = []
            statuses = [{"operator": "S-old"}, {"operator": None}]
            consoles = [{"sid": "S-main"}, {"sid": "S-laptop"}]
            with self.subTest(fail=fail), \
                 mock.patch.object(e2e, "_console_preflight") as preflight, \
                 mock.patch.object(e2e, "_service_status", side_effect=statuses), \
                 mock.patch.object(e2e, "_service_console", side_effect=consoles) as console, \
                 mock.patch.object(e2e, "_set_service_operator",
                                   side_effect=lambda b, sid: events.append((b.target.name, sid))):
                def run():
                    with e2e._fixture_cleanup() as cleanup:
                        e2e._prepare_service_ui_operators(bindings, cleanup)
                        self.assertEqual(events, [("main", "S-main"), ("laptop", "S-laptop")])
                        if fail:
                            raise RuntimeError("scenario failed")

                if fail:
                    with self.assertRaisesRegex(RuntimeError, "scenario failed"):
                        run()
                else:
                    run()
                preflight.assert_called_once_with(bindings)
                self.assertTrue(all(e2e._CLI_PHYSICAL_TOKEN_PS in call.args[1] for call in console.call_args_list))
                self.assertEqual(events, [("main", "S-main"), ("laptop", "S-laptop"),
                                          ("laptop", None), ("main", "S-old")])

    def test_ui_scenario_dispatch_configures_operators_but_cli_does_not(self):
        bindings = ops.resolve_bindings(pair=None, hosts="main,laptop")
        names = ["desktop-agent", "collab-conn3", "files-conn4", "cli-localapi"]
        args = e2e.build_parser().parse_args(["--service-mode"])
        args.service_scenarios = names
        events = []
        def prepare(_bindings, cleanup):
            events.append("prepare")
            cleanup(events.append, "restore")
        with tempfile.TemporaryDirectory() as tmp, ExitStack() as patches:
            patches.enter_context(mock.patch.object(e2e, "_prepare_service_ui_operators", side_effect=prepare))
            for name, fn in zip(names, ("_desktop_agent", "_service_clipboard_and_drag", "_service_files", "_service_cli")):
                patches.enter_context(mock.patch.object(e2e, fn, side_effect=lambda *a, name=name: events.append(name)))
            patches.enter_context(redirect_stdout(io.StringIO()))
            self.assertEqual(e2e._execute_service_e2e(args, bindings, Path(tmp)), 0)
        self.assertEqual(events, ["prepare", "desktop-agent", "restore", "prepare", "collab-conn3", "restore",
                                  "prepare", "files-conn4", "restore", "cli-localapi"])

    def test_live_service_rejects_locked_second_console_before_first_launch(self):
        bindings = ops.resolve_bindings(pair=None, hosts="main,laptop")
        locked = RuntimeError("Console Session 1 must be unlocked")
        with mock.patch.object(e2e, "_service_admin", side_effect=[{"session": 1}, locked]) as admin, \
             mock.patch.object(e2e, "_service_status") as status:
            with self.assertRaisesRegex(RuntimeError, "must be unlocked"):
                e2e._service_layout(bindings)
        self.assertEqual([c.args[0] for c in admin.call_args_list], bindings)
        self.assertTrue(all("WTSGetActiveConsoleSessionId" in c.args[1] for c in admin.call_args_list))
        status.assert_not_called()

    def test_files_cleanup_runs_on_sender_and_receiver_when_share_handoff_fails(self):
        sender, receiver = ops.resolve_bindings(pair=None, hosts="main,laptop")
        events = []
        receive_dir = r"C:\Users\O’Neil\My Downloads"

        def enable(binding, tab, enable, disable, cleanup):
            cleanup(events.append, (binding.target.name, "restore policy"))
            return True, {}

        def allow_sender(binding, _sender_name, cleanup):
            cleanup(events.append, (binding.target.name, "restore sender ACL"))

        def console(binding, script, **kwargs):
            values = ps_data(script)
            events.append((binding.target.name, "clean fixture"))
            if binding == receiver:
                self.assertIn(receive_dir, values)
                raise RuntimeError("receiver cleanup denied")
            self.assertTrue(any("miocube-e2e-share " in text for text in values))
            return {"cleaned": True}

        def handoff(target, script, **kwargs):
            allow_files_sender.assert_called_once_with(receiver, "sender", mock.ANY)
            self.assertEqual(target, sender.target)
            self.assertIn("$shareArgs += @('--share', $sharePath)", script)
            self.assertIn("& $exe @shareArgs | Out-Null", script)
            self.assertNotIn("Start-Process", script)
            self.assertTrue(any("miocube-e2e-share " in value for value in ps_data(script)))
            return {"exit": 1, "stderr": "share launch failed after staging"}

        with mock.patch.object(e2e, "ui_dump", return_value=workbench()), \
             mock.patch.object(e2e, "_enable_fixture_setting", side_effect=enable), \
             mock.patch.object(e2e, "_allow_fixture_files_sender", side_effect=allow_sender) as allow_files_sender, \
             mock.patch.object(e2e, "_detect_peer_receive_dir", return_value=receive_dir), \
             mock.patch.object(e2e, "_service_console", side_effect=console), \
             mock.patch.object(e2e, "exec_ps_on_host", side_effect=handoff):
            with self.assertRaisesRegex(RuntimeError, "share launch failed after staging") as raised:
                e2e.run_files_scenario(
                    sender, receiver, {"main": "sender", "laptop": "peer"}, Path("."), file_mb=1, screenshots=False,
                )
        self.assertEqual(events, [
            ("laptop", "clean fixture"),
            ("main", "clean fixture"),
            ("laptop", "restore sender ACL"),
            ("laptop", "restore policy"),
            ("main", "restore policy"),
        ])
        self.assertIn("receiver cleanup denied", raised.exception.__notes__[0])

    def test_allow_fixture_files_sender_restores_only_a_permission_it_changes(self):
        receiver = ops.HostBinding(ops.resolve_target("laptop"))
        allow, revoke = "允许 Sender 发送文件", "禁止 Sender 发送文件"

        for button in (allow, revoke):
            dumps = [{"texts": ["允许 Sender Extra 发送文件", button]}]
            if button == allow:
                dumps.extend([
                    {"texts": [revoke]}, workbench(), workbench("管理服务 ›"), workbench("管理服务 ›"),
                    workbench("全部传输任务"), workbench("关闭文件接收", "传输记录", revoke),
                    {"texts": [revoke]}, {"texts": [allow]},
                ])

            with self.subTest(button=button), \
                 mock.patch.object(e2e, "ui_dump", side_effect=dumps), \
                 mock.patch.object(e2e, "ui_click") as click:
                with e2e._fixture_cleanup() as cleanup:
                    register = mock.Mock(wraps=cleanup)
                    e2e._allow_fixture_files_sender(receiver, "sender", register)
                    if button == revoke:
                        register.assert_not_called()
                    else:
                        click.assert_called_once_with(receiver.target, text=allow)
                        register.assert_called_once_with(
                            e2e._click_fixture_setting, receiver, "文件传输", revoke, allow, restore=True,
                        )
                self.assertEqual(click.call_args_list, [] if button == revoke else [
                    mock.call(receiver.target, text=allow),
                    mock.call(receiver.target, text="设备"),
                    mock.call(receiver.target, text="管理服务 ›"),
                    mock.call(receiver.target, text="全部传输任务"),
                    mock.call(receiver.target, text=revoke),
                ])

    def test_setting_restore_is_registered_before_a_partly_successful_ui_click(self):
        binding = ops.HostBinding(ops.resolve_target("main"))
        off, on = "开启文件接收", "关闭文件接收"
        state = off
        actions = []

        def click(_target, *, text):
            nonlocal state
            actions.append(text)
            if text == off:
                state = on
                raise RuntimeError("UI reply lost after enabling")
            if text == on:
                state = off

        with mock.patch.object(e2e, "ui_click", side_effect=click), \
             mock.patch.object(e2e, "ui_dump", side_effect=lambda _target, **_: workbench(
                 "管理服务 ›", "全部传输任务", "传输记录", state
             )):
            with self.assertRaisesRegex(RuntimeError, "UI reply lost"):
                with e2e._fixture_cleanup() as cleanup:
                    e2e._enable_fixture_setting(binding, "文件传输", off, on, cleanup)
        self.assertEqual(state, off)
        path = ["设备", "管理服务 ›", "全部传输任务"]
        self.assertEqual(actions, [*path, off, *path, on])

    def test_product_guard_distinguishes_titles_from_buttons_and_rejects_debug_shots(self):
        binding = ops.HostBinding(ops.resolve_target("main"))
        titles = ["文件传输", "桌面串流", "链路信息"]
        clean = workbench(*titles, "开启后可查看实时诊断", "复制脱敏诊断摘要", text_only=titles)
        self.assertIs(e2e._debug_state(clean), False)
        self.assertIsNone(e2e._debug_state(workbench("实时诊断")))
        self.assertIsNone(e2e._debug_state({"controls": []}))
        for label in titles:
            with self.subTest(label=label), self.assertRaisesRegex(RuntimeError, label):
                e2e._debug_state(workbench(label))
        with mock.patch.object(e2e, "ui_dump", return_value=workbench(debug=True)), \
             mock.patch.object(e2e, "ui_screenshot") as shot:
            with self.assertRaisesRegex(RuntimeError, "developer diagnostics"):
                e2e._maybe_shot(True, binding, Path("."), "stream.png", window_contains="桌面串流")
            shot.assert_not_called()

    def test_debug_cleanup_is_per_host_and_reconciles_lost_reply_and_new_pid(self):
        host, viewer = ops.resolve_bindings(pair=None, hosts="main,laptop")
        state = {"main": True, "laptop": False}
        pid = 12
        events = []

        def dump(target, **_):
            return workbench("开发者选项", e2e._DEBUG_SWITCH, debug=state[target.name], pid=pid)

        def toggle(binding, enabled):
            name = binding.target.name
            self.assertNotEqual(state[name], enabled)
            events.append((name, enabled, pid))
            state[name] = enabled
            if name == "laptop" and enabled:
                raise ops.PsTransportError("lost switch reply")

        with mock.patch.object(e2e, "ui_dump", side_effect=dump), mock.patch.object(e2e, "ui_click"), \
             mock.patch.object(e2e, "_toggle_debug_switch", side_effect=toggle):
            with self.assertRaisesRegex(RuntimeError, "measurement failed"):
                with e2e._fixture_cleanup() as cleanup:
                    e2e._prepare_product_ui(host, cleanup)
                    e2e._prepare_product_ui(viewer, cleanup, diagnostics=True)
                    self.assertFalse(any(state.values()))
                    cleanup(events.append, "business")
                    e2e._set_debug(viewer, True)
                    e2e._set_debug(viewer, True)
                    pid = 34
                    raise RuntimeError("measurement failed")
        self.assertEqual(events, [
            ("main", False, 12), ("laptop", True, 12), "business", ("laptop", False, 34), ("main", True, 34),
        ])
        self.assertEqual(state, {"main": True, "laptop": False})

    def test_debug_switch_navigates_to_the_exact_switch_and_never_toggles_on_a_clean_check(self):
        binding = ops.HostBinding(ops.resolve_target("main"))
        switch = "开发者诊断（Debug）开关"
        dumps = [workbench(), workbench(), workbench(), workbench("开发者选项"),
                 workbench("开发者诊断（Debug）", switch), workbench(debug=True)]
        with mock.patch.object(e2e, "ui_dump", side_effect=dumps), \
             mock.patch.object(e2e, "_service_console", return_value={"handled": False}) as switch_probe, \
             mock.patch.object(e2e, "ui_click") as click:
            e2e._prepare_product_ui(binding, self.fail)
            click.assert_not_called()
            e2e._set_debug(binding, True)
        self.assertEqual([c.kwargs["text"] for c in click.call_args_list], ["设置", "开发者选项", switch])
        self.assertIn("TogglePattern", switch_probe.call_args.args[1])
        self.assertIn(switch, ps_data(switch_probe.call_args.args[1]))

    def test_link_and_summary_routes_wait_for_their_own_controls(self):
        binding = ops.HostBinding(ops.resolve_target("main"))
        member = "Desk · 123456abcdef"
        row = workbench("Desk Pro", "停止 Ping", "停止测速", member, "Ping", "通道 1流")
        dumps = [workbench(), workbench("← 返回设置"), workbench("链路与测速"),
                 workbench("Desk Pro", "Ping"), row, workbench(), workbench("诊断与身份"),
                 workbench("诊断与日志", "复制脱敏诊断摘要")]
        with mock.patch.object(e2e, "ui_dump", side_effect=dumps), mock.patch.object(e2e, "ui_click") as click, \
             mock.patch.object(e2e.time, "sleep"):
            self.assertIs(e2e._open_fixture_tab(binding, "链路信息", peer_name="Desk"), row)
            self.assertEqual(e2e._link_row(row, "Desk"), ["Ping", "通道 1流"])
            self.assertIsNone(e2e._find_anchor(workbench(member, "Desk · abcdef123456"), "Desk"))
            e2e._open_fixture_tab(binding, "诊断与身份")
        self.assertEqual([c.kwargs["text"] for c in click.call_args_list],
                         ["设置", "← 返回设置", "链路与测速", "设置", "诊断与身份"])

    def test_link_probe_stops_only_the_exact_peer_and_requires_fresh_log(self):
        binding = ops.HostBinding(ops.resolve_target("main"))
        anchor = "Desk · 123456abcdef"
        idle = workbench(anchor, "Ping", "通道 1流", "Desk Pro", "停止 Ping", "Ping #3 成功", "停止测速")
        ping = workbench(anchor, "停止 Ping", "Ping #1 成功", "通道 1流")
        active = workbench(anchor, "Ping", "停止测速")
        log = {"event": "link-throughput", "unixMs": 7, "detail": {"mbps": 60}}
        before = {"lines": [json.dumps(log)]}
        after = {"lines": [json.dumps(dict(log, unixMs=8, detail={"mbps": 85}))]}
        with mock.patch.object(e2e, "ui_dump", side_effect=[ping, idle, idle, active]), \
             mock.patch.object(e2e, "ui_click") as click, mock.patch.object(e2e.time, "sleep"), \
             mock.patch.object(e2e, "fetch_logs", side_effect=[before, before, after]):
            report = e2e._probe_link(binding, "Desk", idle, Path("."), False, ["channel-1"], 2)
        self.assertEqual(report["throughput"]["mbps"], 85)
        self.assertEqual(report["pingLine"], "Ping #1 成功")
        self.assertEqual(click.call_args_list, [
            mock.call(binding.target, text=button, after_text=anchor, after_exact=True)
            for button in ("Ping", "停止 Ping", "通道 1流", "停止测速")
        ])

    def test_input_uses_debug_revisions_but_public_summary_and_clean_screenshots(self):
        source, peer = ops.resolve_bindings(pair=None, hosts="main,laptop")
        names = {"main": "Desk", "laptop": "Book"}
        debug = {"main": False, "laptop": False}
        version = 5
        actions = []

        def switch(binding, enabled):
            debug[binding.target.name] = enabled

        def dump(target, **_):
            status = f"布局 v{version} · 已同步" if debug[target.name] else "布局已同步"
            return workbench("跨屏", "键鼠共享", "关闭键鼠共享", "一键强制释放／归还键鼠",
                             "Desk", "Book", "1 台显示器 · 1920×1080 像素", "保存布局", status,
                             "诊断与身份", "诊断与日志", "复制脱敏诊断摘要", debug=debug[target.name])

        def click(target, *, text):
            nonlocal version
            actions.append((target.name, text, debug[target.name]))
            if text == "保存布局":
                version += 1

        with mock.patch.multiple(e2e, ui_dump=dump, ui_click=click, _set_debug=switch,
                                 _read_clipboard_text=mock.Mock(return_value="MioCube 服务摘要"),
                                 ui_screenshot=mock.DEFAULT) as calls:
            result = e2e.run_input_scenario(source, peer, names, Path("."), screenshots=True)
        self.assertEqual(result["layoutSaveSync"]["initLayoutStatus"], "布局 v6 · 已同步")
        self.assertEqual(result["diagnosticSecretLeaks"], [])
        self.assertIn(("main", "保存布局", True), actions)
        self.assertEqual([label for host, label, active in actions if not active and host == "main"],
                         ["设置", "诊断与身份", "复制脱敏诊断摘要", "跨屏", "键鼠共享"])
        self.assertEqual(calls["ui_screenshot"].call_count, 2)

    def test_peer_detail_actions_use_the_target_card_and_wait_out_stale_cards(self):
        binding = ops.HostBinding(ops.resolve_target("main"))
        cards = workbench("Desk Pro", "看桌面", "详情 ›", "DESK", "看桌面", "详情 ›")
        for action, destination in (
            ("连接与权限", workbench("刷新权限")),
            ("文件", workbench("文件 · DESK")),
            ("看桌面", workbench("被控端", "观看端", "允许远程串流本机 · 已关闭")),
        ):
            dumps = [workbench(), cards, cards, cards, workbench("连接与权限", "看桌面", "文件"), destination]
            with self.subTest(action=action), mock.patch.object(e2e, "ui_dump", side_effect=dumps), \
                 mock.patch.object(e2e, "ui_click") as click, mock.patch.object(e2e.time, "sleep"):
                self.assertIs(e2e._open_peer_action(binding, "Desk", action), destination)
                self.assertEqual(click.call_args_list, [
                    mock.call(binding.target, text="设备"),
                    mock.call(binding.target, text="详情 ›", after_text="DESK", after_exact=True),
                    mock.call(binding.target, text=action),
                ])

    def test_stream_grant_restore_uses_local_services_and_sampling_does_not_navigate(self):
        host = ops.HostBinding(ops.resolve_target("main"))
        anchor = "Desk · 123456abcdef"
        def panel(grant):
            return workbench("被控端", "允许远程串流本机 · 已开启", anchor, grant, "观看端",
                             anchor + " · 已选", text_only=["被控端", "观看端", anchor])
        off, on = panel("开启被控授权"), panel("立即撤权")
        dumps = [on, off, on, workbench(), workbench("管理服务 ›"), workbench("管理服务 ›"),
                 workbench("观看与串流设置"), on, on, off]
        with mock.patch.object(e2e, "ui_dump", side_effect=dumps), mock.patch.object(e2e, "ui_click") as click:
            self.assertEqual(e2e._stream_panel_texts(host), on["texts"])
            click.assert_not_called()
            with e2e._fixture_cleanup() as cleanup:
                self.assertTrue(e2e._allow_stream_viewer(host, "Desk", cleanup))
            self.assertEqual([c.kwargs["text"] for c in click.call_args_list],
                             ["开启被控授权", "设备", "管理服务 ›", "观看与串流设置", "立即撤权"])
            for c in (click.call_args_list[0], click.call_args_list[-1]):
                self.assertEqual(c.kwargs["after_text"], anchor)
                self.assertTrue(c.kwargs["after_exact"])

    def test_stream_grant_never_uses_a_different_member_or_viewer_section(self):
        missing = workbench("被控端", "Desk · 123456abcdef", "Other · abcdef123456", "立即撤权",
                            "观看端", "Desk · 123456abcdef", "开启被控授权")
        self.assertIsNone(e2e._stream_grant(missing, "Desk"))
        self.assertIsNone(e2e._stream_grant(missing, "Absent"))

    def test_stream_screenshots_reenter_clean_panel_and_keep_viewer_title_filter(self):
        peer = ops.HostBinding(ops.resolve_target("main"))
        clean = workbench("观看端", "H.264 · 已选", "关闭观看窗口")
        calls = mock.Mock()
        with mock.patch.multiple(e2e, _set_debug=calls.debug, _open_fixture_tab=calls.panel,
                                 ui_dump=mock.Mock(return_value=clean), ui_screenshot=calls.shot):
            shots = e2e._stream_shots(peer, Path("."), "stream", "h264")
        self.assertEqual(shots, ["screenshots/stream-h264-control.png", "screenshots/stream-h264-viewer.png"])
        self.assertEqual(calls.mock_calls, [
            mock.call.debug(peer, False), mock.call.panel(peer, "桌面串流"),
            mock.call.shot(peer.target, out_path=Path(shots[0]), window_contains=None),
            mock.call.shot(peer.target, out_path=Path(shots[1]), window_contains="桌面串流"),
        ])

    def test_cross_screen_fixture_tabs_open_the_parent_before_the_subtab(self):
        binding = ops.HostBinding(ops.resolve_target("main"))
        for tab in ("剪贴板", "键鼠共享"):
            with self.subTest(tab=tab):
                route = "设备"
                actions = []

                def click(_target, *, text):
                    nonlocal route
                    actions.append(text)
                    if text == "跨屏":
                        route = "跨屏"
                    elif text == tab:
                        self.assertEqual(route, "跨屏")

                def dump(_target, **_):
                    toggle = "关闭剪贴板接力" if tab == "剪贴板" else "关闭键鼠共享"
                    return workbench(tab, toggle) if route == "跨屏" else workbench()

                with mock.patch.object(e2e, "ui_click", side_effect=click), \
                     mock.patch.object(e2e, "ui_dump", side_effect=dump):
                    e2e._open_fixture_tab(binding, tab)
                self.assertEqual(actions, ["跨屏", tab])

    def test_cross_screen_setting_enable_and_restore_reopen_parent(self):
        binding = ops.HostBinding(ops.resolve_target("main"))
        for tab, off, on in (("剪贴板", "开启剪贴板接力", "关闭剪贴板接力"),
                             ("键鼠共享", "开启键鼠共享", "关闭键鼠共享")):
            with self.subTest(tab=tab):
                state = off
                route = "设备"
                actions = []

                def click(_target, *, text):
                    nonlocal state, route
                    actions.append(text)
                    if text == "跨屏":
                        route = "跨屏"
                    elif text == tab:
                        self.assertEqual(route, "跨屏")
                    elif text == off:
                        state = on
                    elif text == on:
                        state = off

                def dump(_target, **_):
                    return workbench(tab, state) if route == "跨屏" else workbench()

                with mock.patch.object(e2e, "ui_click", side_effect=click), \
                     mock.patch.object(e2e, "ui_dump", side_effect=dump):
                    with e2e._fixture_cleanup() as cleanup:
                        e2e._enable_fixture_setting(binding, tab, off, on, cleanup)
                        route = "设备"
                self.assertEqual(state, off)
                self.assertEqual(actions, ["跨屏", tab, off, "跨屏", tab, on])

    def test_virtual_clipboard_requires_ole_and_async_capability(self):
        script = e2e._CLIP_PASTE_PS
        self.assertRegex(
            script, r'\[DllImport\("ole32\.dll"\)\]\s+public static extern int OleInitialize\(IntPtr pvReserved\);',
        )
        self.assertRegex(script, r"int hr = OleInitialize\(IntPtr\.Zero\);\s+if \(hr < 0\) throw new COMException\(")
        for method in ("HasDescriptor", "PasteFirstFile"):
            with self.subTest(method=method):
                self.assertRegex(
                    script,
                    rf"public static \w+ {method}\([^\n]*\) \{{\s+EnsureOle\(\);"
                    r"[^}]*OleGetClipboard\(out ",
                )
        self.assertRegex(
            script,
            r"asyncCap = dataObj as IDataObjectAsyncCapability;\s+"
            r"if \(asyncCap == null\)\s+throw new InvalidOperationException\(",
        )

    def test_virtual_clipboard_nonces_and_files_direction(self):
        initiator, peer = ops.resolve_bindings(pair=None, hosts="main,laptop")
        marker = "ac" * 8
        token = f"miocube-e2e-html-{marker}"
        name = f"miocube-{marker}.bin"
        good_png = {"sha256": "fresh", "marker": marker, "hasPng": True, "pngMagic": True,
                    "width": 4, "height": 4, "corners": {
                        key: dict(zip(("r", "g", "b", "a"), color[2:]))
                        for key, color in e2e.RGBA_PNG_CORNERS.items()
                    }}
        calls = mock.Mock()
        calls.enable.return_value = (True, {})
        calls.execute.side_effect = [
            {"stdout": json.dumps(result)} for result in (
                {"sha256": "fresh"}, {**good_png, "marker": "0" * 16}, good_png, {},
                {"hasHtml": True, "html": f"<p><b>{token}</b> <i>alpha</i></p>", "plain": f"{token} alpha"},
                {"sha256": "fixture"}, {"entryName": name, "copiedBytes": 1024**2, "sha256": "fixture",
                                       "seconds": 1, "mbPerSec": 1, "spoolsDuringPaste": [], "spoolsAfterPaste": []},
            )
        ]
        calls.window.return_value = {"samples": 90, "seconds": 10}
        cleanup = mock.Mock()
        with mock.patch.multiple(
            e2e, _prep_clipboard_host=mock.Mock(return_value=False), _enable_fixture_setting=calls.enable,
            _allow_fixture_files_sender=calls.allow, ui_click=calls.click, exec_ps_on_host=calls.execute,
            _set_fixture_clipboard_text=calls.write, _clipboard_denial_window=calls.window,
            _read_clipboard_text=mock.Mock(side_effect=[f"miocube-e2e-text-{marker}", f"miocube-e2e-reallowed-{marker}"]),
            _click_fixture_setting=calls.setting, ui_dump=mock.Mock(return_value=workbench("剪贴板", "关闭剪贴板接力", "禁止 Reader")),
        ), mock.patch.object(e2e.uuid, "uuid4", return_value=SimpleNamespace(hex=marker)), \
                mock.patch.object(e2e.time, "sleep"):
            receipt = e2e._run_clipboard_scenario(
                initiator, peer, {"main": "Source", "laptop": "Reader"}, Path("."), 1, False, cleanup,
            )
        calls.allow.assert_called_once_with(initiator, "Reader", cleanup)
        self.assertEqual(calls.click.call_args_list, [
            mock.call(initiator.target, text="跨屏"), mock.call(initiator.target, text="剪贴板"),
            mock.call(peer.target, text="跨屏"), mock.call(peer.target, text="剪贴板"),
        ])
        prep, paste = calls.execute.call_args_list[-2:]
        self.assertIn(name, ps_data(prep.args[1]))
        self.assertIn(marker, ps_data(prep.args[1]))
        self.assertIn(name, ps_data(paste.args[1]))
        self.assertLess(paste.args[1].index("ReadDescriptor(dataObj"), paste.args[1].index("GetData(ref fmtCont"))
        self.assertFalse(paste.kwargs["use_bridge"])
        calls.window.assert_called_once_with(peer, f"miocube-e2e-revoked-{marker}")
        self.assertEqual(receipt["revocation"]["postReallowNonce"], f"miocube-e2e-reallowed-{marker}")
        self.assertEqual(receipt["rgbaPngRelay"]["marker"], marker)

    def test_drag_uses_receiver_feedback_and_restores_layout_and_owned_windows(self):
        source, receiver = ops.resolve_bindings(pair=None, hosts="laptop,main")
        names = {"laptop": "Source", "main": "Receiver"}
        dest = {"hwnd": 101, "width": 1920, "height": 1080, "left": 0, "top": 0,
                "pane": {"left": 328, "top": 180, "right": 1918, "bottom": 1008}}
        src = {"hwnd": 102, "width": 3072, "height": 1920, "left": 0, "top": 0}
        y = e2e._drag_safe_y(src, dest)
        self.assertGreater(y, dest["pane"]["top"] + 60)
        self.assertLess(y, min(1080 - 140, dest["pane"]["bottom"] - 60))
        self.assertLess(e2e._drag_safe_y(dest, {**src, "pane": dest["pane"]}), 1080 - 140)
        with self.assertRaisesRegex(RuntimeError, "no safe physical drop interior"):
            e2e._drag_safe_y(src, {**dest, "pane": {**dest["pane"], "top": 960}})
        def cursor(x, row=y, **extra):
            return {"x": x, "y": row, "foregroundHwnd": 101, "overExplorer": True, **extra}
        states = [cursor(900, 650), cursor(1), cursor(210), cursor(510)]
        self.assertFalse(e2e._drag_pane_hit(cursor(100), dest))
        self.assertFalse(e2e._drag_pane_hit({**cursor(510), "foregroundHwnd": 99}, dest))
        self.assertFalse(e2e._drag_pane_hit({**cursor(510), "overExplorer": False}, dest))
        calls = mock.Mock()
        selected = {"texts": ["右侧", "已选 Receiver", "禁止 Receiver 控制此设备", "布局 v3 · 已同步"]}
        calls.dump.side_effect = [
            selected, selected,
            {"texts": ["布局 v4 · 已同步", "已保存的边缘偏移：28 像素"]},
            {"texts": ["布局 v5 · 已同步", "已保存的边缘偏移：0 像素"]},
        ]
        calls.prepare.side_effect = [dest, src]
        calls.cursor.side_effect = states
        calls.console.side_effect = [{"buttonUp": True}, {"exactDropBytes": True}]
        calls.start.return_value = {"x": 3070, "y": y}
        calls.snap.side_effect = [{"backup": "snap1", "path": "layout1"}, {"backup": "snap2", "path": "layout2"}]
        with mock.patch.multiple(
            e2e, _enable_fixture_setting=mock.Mock(side_effect=[
                (False, {"texts": ["禁止 Receiver 控制此设备"]}),
                (False, {"texts": ["禁止 Source 控制此设备"]}), (False, {}),
            ]), _allow_fixture_files_sender=calls.allow, _snapshot_drag_layout=calls.snap,
            _restore_drag_layouts=calls.restore, _prepare_drag_explorer=calls.prepare,
            _start_physical_drag=calls.start, _forward_drag_motion=calls.forward, _drag_receiver_cursor=calls.cursor,
            _service_console=calls.console, _drag_focus_cleanup=calls.release, _cleanup_drag_fixture=calls.close,
            _prepare_product_ui=calls.product, _set_debug=calls.debug, _open_fixture_tab=calls.navigate,
            ui_dump=calls.dump, ui_click=calls.click,
        ), mock.patch.object(e2e.time, "sleep", calls.sleep):
            receipt = e2e._exercise_service_drag(source, receiver, names)
        self.assertEqual(calls.debug.call_args_list, [mock.call(source, True), mock.call(source, False)])
        calls.navigate.assert_called_once_with(source, "键鼠共享")
        self.assertEqual(receipt["receiverEntry"], states[1])
        self.assertEqual(receipt["receiverRelease"], states[3])
        self.assertEqual(receipt["sourceApproach"], {"x": 3070, "y": y})
        self.assertEqual(receipt["receiverUIItemsView"], dest["pane"])
        self.assertTrue(receipt["exactDropBytes"])
        self.assertEqual([call.args[0] for call in calls.prepare.call_args_list], [receiver, source])
        self.assertEqual([call.args[0] for call in calls.forward.call_args_list], [source, source])
        calls.assert_has_calls([
            mock.call.cursor(receiver, dest["hwnd"], mock.ANY),
            mock.call.sleep(0.35),
            mock.call.console(source, mock.ANY),
            mock.call.console(receiver, mock.ANY, timeout=mock.ANY),
            mock.call.release(source, receiver, dest, mock.ANY),
            mock.call.close(source, mock.ANY), mock.call.close(receiver, mock.ANY),
            mock.call.restore([(source, {"backup": "snap1", "path": "layout1"}),
                               (receiver, {"backup": "snap2", "path": "layout2"})], [True]),
        ])
        self.assertIn("mouse_event(4,", calls.console.call_args_list[0].args[1])
        self.assertIn("Test-MioExactBytes", calls.console.call_args_list[-1].args[1])

    def test_drag_powershell_targets_only_exact_list_item_and_never_steers_receiver(self):
        source, receiver = ops.resolve_bindings(pair=None, hosts="laptop,main")
        with mock.patch.object(e2e, "_service_console") as invoke:
            e2e._prepare_drag_explorer(receiver, "fixture")
            e2e._start_physical_drag(source, {"hwnd": 55}, "fixture-payload", {"x": 3070, "y": 910})
            e2e._drag_receiver_cursor(receiver, 22)
        prepare, drag, probe = [call.args[1].partition(ops.build_ui_helpers_ps())[2] for call in invoke.call_args_list]
        self.assertIn("'UIItemsView'", prepare)
        self.assertIn("Set-MioForeground $handle 3", prepare)
        self.assertIn("[Windows.Automation.ControlType]::ListItem", drag)
        self.assertEqual(ps_data(drag), ["fixture-payload"])
        self.assertIn("[Windows.Point]::new(0, 0)", drag)
        self.assertNotIn("[Windows.Point]::new()", drag)
        self.assertIn("GetCursorPos", probe)
        self.assertNotIn("SetCursorPos", probe)

    def test_secure_desktop_presentations_allow_equal_counters_in_disjoint_windows(self):
        host, viewer = ops.resolve_bindings(pair=None, hosts="main,laptop")
        line = "实时观看 · 编码 h264_nvenc · 解码 h264/d3d11va · {} FPS · 512 kbps"
        for fps, result in ((0, None), (21, 42)):
            elapsed = [0.0]
            def advance(seconds):
                elapsed[0] += seconds

            def dump(_target, *, timeout):
                self.assertGreater(timeout, 0)
                advance(2.4)  # A real WAN observation need not fit in a one-second sample.
                return {"texts": [line.format(fps)]}

            with self.subTest(fps=fps), \
                 mock.patch.object(e2e.time, "monotonic", side_effect=lambda: elapsed[0]), \
                 mock.patch.object(e2e.time, "sleep", side_effect=advance), \
                 mock.patch.object(e2e, "_sas_desktop", return_value={"desktop": "secure"}), \
                 mock.patch.object(e2e, "ui_dump", side_effect=dump):
                if result is None:
                    with self.assertRaisesRegex(RuntimeError, "advancing viewer presentations"):
                        e2e._secure_desktop_presentations(viewer, "h264", host)
                else:
                    status = e2e._secure_desktop_presentations(viewer, "h264", host)
                    self.assertEqual(status["presentedFramesAtLeast"], result)
                    self.assertEqual(status["samples"], [line.format(fps), line.format(fps)])

    def test_sas_reconciles_a_lost_click_reply_before_viewer_can_close(self):
        host, viewer = ops.resolve_bindings(pair=None, hosts="main,laptop")
        with mock.patch.object(e2e, "_sas_desktop", side_effect=[
                {"desktop": "default", "stayedDefault": True}, {"desktop": "secure", "stayedDefault": False},
                {"desktop": "default", "stayedDefault": True},
             ]) as probe, \
             mock.patch.object(e2e, "_service_console") as escape, \
             mock.patch.object(e2e, "_wait_stream_alive", return_value="pre-SAS"), \
             mock.patch.object(e2e, "ui_click", side_effect=ops.PsTransportError("SAS click reply lost")):
            with self.assertRaisesRegex(RuntimeError, "SAS click reply lost"):
                e2e._exercise_service_sas(host, viewer, "h264")
        self.assertEqual(probe.call_args_list[1].kwargs["observe_seconds"], 16)
        escape.assert_called_once_with(viewer, mock.ANY)
        self.assertIn("[MioWin32Ui]::keybd_event(0x1B, 0x01, 0", escape.call_args.args[1])
        self.assertEqual(probe.call_count, 3)

    def test_ltsc_cli_exercises_three_tokens_and_verifies_live_pipe_pid(self):
        src, dst = ops.resolve_bindings(pair=None, hosts="laptop,u22sz")
        args = e2e.build_parser().parse_args(["--service-mode"])
        self.assertFalse(args.require_rdp_session)
        self.assertTrue(e2e.build_parser().parse_args(["--require-rdp-session"]).require_rdp_session)
        physical = {"sid": "S-1-5-21-99-1001", "sessionId": 1,
                    "consoleLogon": True, "logonSid": "S-1-5-5-1-2"}
        batch = {"sid": "S-1-5-21-99-1012", "sessionId": 0, "administratorsEnabled": False,
                 "batch": True, "interactive": False}
        admin = {"access_tier": "admin", "stage": "running", "network_id": "same",
                 "node_id": "local", "operator": "S-original"}
        positive = {"token": physical, "status": {**admin, "access_tier": "operator"},
                    "peers": [{"node_id": "peer"}]}
        def denied(token):
            return {"token": token, "nodeId": "local", "tier": "read_only", "denial": "permission_denied",
                    "operatorExit": 4, "adminDenial": "permission_denied", "adminExit": 4}

        calls = mock.Mock()
        calls.admin.side_effect = [{"servicePid": 77}, {"servicePid": 77, "protected": True}, {"servicePid": 77}]
        calls.console.side_effect = [physical, positive, denied(physical), {"code": "permission_denied"}]
        calls.batch.return_value = denied(batch)
        calls.cli.side_effect = [
            {"status": "peer_ping"}, {"report": {"diagnostics_redacted": True}},
            {"entries": []}, {"result": {}}, {"result": {}},
        ]
        evidence = {}
        with mock.patch.multiple(
            e2e, _console_preflight=mock.Mock(), _service_admin=calls.admin, _service_console=calls.console,
            _create_cli_fixture_user=mock.Mock(return_value=batch["sid"]), _remove_cli_fixture_user=calls.remove,
            _set_service_operator=calls.configure, _scheduled_cli_denial=calls.batch, _service_rdp_denial=calls.rdp,
            _service_status=mock.Mock(side_effect=[admin, {**admin, "node_id": "peer"}]), _cli_json=calls.cli,
            _cli_foreground_forward=mock.Mock(return_value={"bound": True}),
        ):
            e2e._service_cli(args, [src, dst], Path("."), evidence)
        dacl_probe = calls.admin.call_args_list[1]
        self.assertEqual(dacl_probe.args[0].target.service_pid, 77)
        self.assertIn("GetNamedPipeServerProcessId", dacl_probe.args[1])
        self.assertIn("DiscretionaryAclProtected", dacl_probe.args[1])
        self.assertIn("0x0012019b", dacl_probe.args[1])
        self.assertIn("-band 0x4", dacl_probe.args[1])
        self.assertEqual([c.args[1] for c in calls.configure.call_args_list],
                         [physical["sid"], batch["sid"], physical["sid"], "S-original"])
        self.assertEqual(calls.batch.call_args.args[3], batch["sid"])
        self.assertEqual(calls.remove.call_args.args[1], calls.batch.call_args.args[2])
        calls.rdp.assert_not_called()
        self.assertEqual(evidence["operator"]["token"], evidence["nonOperator"]["token"])
        self.assertEqual(evidence["batch"]["token"], batch)
        with self.assertRaisesRegex(RuntimeError, "read-only CLI authorization"):
            e2e._check_cli_denial({**denied(batch), "adminExit": 0}, "local", batch["sid"])

    def test_cli_physical_token_requires_console_membership_and_native_logon_sid(self):
        probe = e2e._CLI_PHYSICAL_TOKEN_PS
        token, guard = probe.split("if ($token.sessionId -ne 1", 1)
        self.assertIn("consoleLogon = $principal.IsInRole([Security.Principal.SecurityIdentifier]::new('S-1-2-1'))", token)
        self.assertIn("logonSid = [MioE2eToken]::GetLogonSid($identity.AccessToken)", token)
        self.assertIn("GetTokenInformation(token, TokenLogonSid,", token)
        self.assertIn("ConvertSidToStringSidW(sid, out text)", token)
        self.assertIn("if (error == ERROR_NOT_FOUND) return null;", token)
        self.assertNotIn("$identity.Groups", token)
        self.assertIn("-not $token.consoleLogon -or $token.logonSid -notlike 'S-1-5-5-*'", guard)

    def test_create_cli_fixture_user_grants_batch_logon_after_adding_to_users(self):
        binding = ops.HostBinding(ops.resolve_target("laptop"))
        sid = "S-1-5-21-20-19"
        with mock.patch.object(e2e, "_service_admin", return_value={"sid": sid}) as admin:
            self.assertEqual(e2e._create_cli_fixture_user(binding, "MioCli-Fixture", "fixture-password"), sid)

        admin.assert_called_once_with(binding, mock.ANY)
        script = admin.call_args.args[1]
        self.assertIn('if (-not ("MioE2eLsa" -as [type]))', script)
        self.assertIn("'S-1-5-32-545'", script)
        grant = script.index('[MioE2eLsa]::Grant($user.SID.Value, "SeBatchLogonRight")')
        self.assertLess(script.index("Add-LocalGroupMember -SID $users -Member $user"), grant)
        self.assertLess(grant, script.index("@{ sid = $user.SID.Value }"))

    def test_remove_cli_fixture_user_revokes_batch_logon_before_deleting_user(self):
        binding = ops.HostBinding(ops.resolve_target("laptop"))
        with mock.patch.object(e2e, "_service_admin") as admin:
            e2e._remove_cli_fixture_user(binding, "MioCli-Fixture")

        admin.assert_called_once_with(binding, mock.ANY)
        helper, body = admin.call_args.args[1].split("\n$user = Get-LocalUser", 1)
        self.assertIn('if (-not ("MioE2eLsa" -as [type]))', helper)
        profile_cleanup, user_cleanup = body.split("} finally {", 1)
        self.assertIn("Remove-CimInstance -InputObject $profile", profile_cleanup)
        self.assertLess(user_cleanup.index('[MioE2eLsa]::Revoke($user.SID.Value, "SeBatchLogonRight")'),
                        user_cleanup.index("Remove-LocalUser -SID $user.SID"))

    def test_remove_cli_fixture_user_bounds_profile_deletion_retries(self):
        binding = ops.HostBinding(ops.resolve_target("laptop"))
        with mock.patch.object(e2e, "_service_admin") as admin:
            e2e._remove_cli_fixture_user(binding, "MioCli-Fixture")

        script = admin.call_args.args[1]
        loop, tail = script.split("        do {", 1)[1].split(
            "} while ($clock.ElapsedMilliseconds -lt 15000)", 1)
        delete = loop.index("Remove-CimInstance -InputObject $profile -ErrorAction Stop")
        for check in ("Get-CimInstance Win32_UserProfile", "$profile.Loaded",
                      "Get-Process -IncludeUserName", "fixture user still owns process"):
            self.assertLess(loop.index(check), delete)
        self.assertIn("$profileError = $_", loop)
        self.assertIn("[Math]::Min(500, 15000 - $clock.ElapsedMilliseconds)", loop)
        self.assertIn("Start-Sleep -Milliseconds $sleepMs", loop)
        self.assertIn("if ($profileError) { throw $profileError }", tail.split("} finally {", 1)[0])

    def test_session0_ole_pattern_ignores_json_role_but_keeps_real_errors(self):
        source = Path(e2e.__file__).read_text(encoding="utf-8")
        pattern = re.compile(re.search(r"^\$ole = '([^']+)'$", source, re.MULTILINE)[1])
        for line in ('"result":"failed","role":"responder"', "pole unavailable",
                     "local roles", "roles fallback"):
            with self.subTest(line=line):
                self.assertIsNone(pattern.search(line))
        for line in ("OLE error occurred", "failed to initialize OLE", "failed RegisterDragDrop",
                     "local OLE fallback", "local ole", "OLE using fallback",
                     "CLIPBRD_E_CANT_OPEN", "0x800401d0"):
            with self.subTest(line=line):
                self.assertIsNotNone(pattern.search(line))

    def test_batch_cli_checks_actual_noninteractive_token_before_request(self):
        binding = ops.HostBinding(ops.resolve_target("laptop"))
        with mock.patch.object(e2e, "_service_admin") as admin:
            e2e._scheduled_cli_denial(binding, "peer-id", "MioCli-Fixture", "S-1-5-21-20-19",
                                      password="disposable-fixture-password")
        script = admin.call_args.args[1]
        child = next(s for s in ps_data(script) if "unexpected scheduled CLI token" in s)
        self.assertIn("S-1-5-21-20-19", ps_data(child))
        self.assertIn("peer-id", ps_data(child))
        self.assertIn("$token.sessionId -eq $token.consoleSessionId", child)
        self.assertLess(child.index("expected a noninteractive batch logon"), child.index("Invoke-MioCli @('status')"))
        self.assertIn("[IO.File]::Move(($output + '.new'), $output)", script)
        self.assertIn("$folder.DeleteTask($taskName, 0)", script)

    def test_batch_cli_launches_profile_free_token_without_scheduling_its_password(self):
        binding = ops.HostBinding(ops.resolve_target("laptop"))
        password = "disposable-fixture-password"
        with mock.patch.object(e2e, "_service_admin") as admin:
            e2e._scheduled_cli_denial(binding, "peer-id", "MioCli-Fixture", "S-1-5-21-20-19",
                                      password=password)
        script = admin.call_args.args[1]
        self.assertIn("$def.Principal.UserId = 'S-1-5-18'", script)
        self.assertIn("$def.Principal.LogonType = 5", script)
        self.assertIn("$def.Principal.RunLevel = 1", script)
        self.assertIn("RegisterTaskDefinition($taskName, $def, 2, 'S-1-5-18', $null, 5, $null)", script)
        action = next(line.strip() for line in script.splitlines() if "$action.Arguments =" in line)
        self.assertEqual(action, '$action.Arguments = \'-NoProfile -NonInteractive '
                                 '-ExecutionPolicy Bypass -File "\' + $launcher + \'"\'')
        self.assertIn("$task.Run($null)", script)
        staging = [line for line in script.splitlines() if "icacls.exe $secretDir" in line]
        self.assertEqual(staging, [
            "    & icacls.exe $secretDir /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F' | Out-Null"
        ])
        password_line, = [line for line in script.splitlines() if password in ps_data(line)]
        self.assertIn("[IO.File]::WriteAllText((Join-Path $secretDir 'password.txt'),", password_line)
        self.assertLess(script.index(staging[0]), script.index(password_line))
        self.assertNotIn(password, script)

        launcher, = [value for value in ps_data(script) if "LogonUserW(" in value]
        self.assertNotIn(password, launcher)
        self.assertNotIn(password, ps_data(launcher))
        self.assertIn("LOGON32_LOGON_BATCH = 4", launcher)
        self.assertIn('LogonUserW(user, ".", password, LOGON32_LOGON_BATCH, 0, out token)', launcher)
        self.assertIn("CreateEnvironmentBlock(out env, token, false)", launcher)
        self.assertIn("CreateProcessAsUserW(token, app, cmdLine,", launcher)
        self.assertIn('lpDesktop = ""', launcher)
        self.assertIn("0x08000400u", launcher)
        self.assertNotIn("LoadUserProfile", launcher)
        self.assertRegex(launcher, r"ReadAllText\(\$passwordFile\)\s*\}\s*finally\s*\{"
                                   r"\s*Remove-Item -LiteralPath \$passwordFile")
        self.assertIn("[IO.File]::Move(($launchStatus + '.new'), $launchStatus)", launcher)
        self.assertIn("if ((Test-Path -LiteralPath $launchStatus)) { break }", script)
        self.assertLess(script.index('throw "batch CLI launcher: $($launchResult.error)"'),
                        script.index("Get-Content -LiteralPath $out"))

        wrapped = script.split("$wrapped = @'\n", 1)[1].split("\n'@", 1)[0]
        self.assertIn("$env:TEMP = Join-Path $resultDir 'tmp'", wrapped)
        self.assertIn("$env:TMP = $env:TEMP", wrapped)
        self.assertLess(wrapped.index("New-Item -ItemType Directory -Path $env:TEMP -Force"),
                        wrapped.index("__PROBE_BODY__"))

    def test_rdp_cli_uses_existing_interactive_logon_in_requested_session(self):
        binding = ops.HostBinding(ops.resolve_target("laptop"))
        account = r"HOST\RdpFixture"
        with mock.patch.object(e2e, "_service_admin") as admin:
            e2e._scheduled_cli_denial(binding, "peer-id", account, "S-1-5-21-20-20", session_id=7)
        script = admin.call_args.args[1]
        principal = next(line for line in script.splitlines() if "$def.Principal.UserId =" in line)
        self.assertEqual(ps_data(principal), [account])
        self.assertIn("$def.Principal.LogonType = 3", script)
        self.assertIn("$def.Principal.RunLevel = 0", script)
        self.assertIn("RegisterTaskDefinition($taskName, $def, 2, $def.Principal.UserId, $null, 3, $null)", script)
        self.assertIn("$task.RunEx($null, 4, 7, $null)", script)
        self.assertNotIn("$secretDir", script)
        self.assertNotIn("$env:TEMP", script)
        child = next(s for s in ps_data(script) if "unexpected scheduled CLI token" in s)
        self.assertIn("$token.sessionId -ne 7", child)

    def test_remote_poll_uses_one_budget_retries_transport_and_rejects_late_evidence(self):
        elapsed = [0.0]
        budgets = []
        def check(budget):
            budgets.append(budget)
            elapsed[0] += 2.4
            if len(budgets) == 1:
                raise ops.PsTransportError("first request lost")
            return {"ready": True}

        with mock.patch.object(e2e.time, "monotonic", side_effect=lambda: elapsed[0]), \
             mock.patch.object(e2e.time, "sleep", side_effect=lambda n: elapsed.__setitem__(0, elapsed[0] + n)):
            self.assertEqual(e2e._poll_service(check, "fixture ready", seconds=6), {"ready": True})
            self.assertEqual(budgets, [6, 3.4])
            with self.assertRaisesRegex(RuntimeError, "timed out waiting for fixture ready"):
                e2e._poll_service(check, "fixture ready", seconds=2)
            terminal = mock.Mock(side_effect=RuntimeError("signature mismatch"))
            with self.assertRaisesRegex(RuntimeError, "signature mismatch"):
                e2e._poll_service(terminal, "fixture ready")
            terminal.assert_called_once()

    def test_transport_does_not_replay_mutations_and_bypass_is_end_to_end(self):
        target = ops.resolve_target("u22sz")
        failed = ops.PsTransportError("reply lost, outcome unknown")
        bridge = mock.Mock()
        bridge.eval_script.side_effect = failed
        with mock.patch.object(ops, "_get_open_ssh_bridge", return_value=bridge), \
             mock.patch.object(ops, "_run_powershell_oneshot") as fallback:
            with self.assertRaises(ops.PsTransportError):
                ops.run_powershell(target, "mutate")
            bridge.eval_script.assert_called_once()
            fallback.assert_not_called()
            ops.run_powershell(target, "inspect", read_only=True)
            self.assertEqual(fallback.call_args.kwargs["attempts"], 3)
        with mock.patch.object(ops, "run_powershell_json") as runner, \
             mock.patch.object(ops, "_get_ssh_bridge") as get_bridge:
            ops.exec_ps_on_host(target, "'数据'", session1=True, sta=True, use_bridge=False, timeout=30)
        get_bridge.assert_not_called()
        self.assertFalse(runner.call_args.kwargs["use_bridge"])
        self.assertLessEqual(runner.call_args.kwargs["timeout"], 30)
        script = runner.call_args.args[1]
        self.assertLess(script.index("try {"), script.index("[IO.File]::WriteAllBytes($userPs1"))
        self.assertIn("$task.RunEx($null, 4, 1, $null)", script)
        self.assertNotIn("'PT0S'", script)
        self.assertIn("[IO.File]::Move(($code + '.new'), $code)", script.replace(chr(96), ""))

    def test_ssh_session1_bridge_retries_timed_out_bootstrap(self):
        target = ops.resolve_target("laptop")
        bridge = ops._SshSession1Bridge(target)
        elapsed = 0.0
        budgets = []

        def boot(_target, _script, *, timeout, attempts, sta=False):
            nonlocal elapsed
            self.assertEqual(attempts, 1)
            budgets.append(timeout)
            if len(budgets) == 1:
                elapsed += timeout
                raise subprocess.TimeoutExpired("bootstrap", timeout)
            return subprocess.CompletedProcess("bootstrap", 0, '{"port":12345}', "")

        tunnel = mock.Mock(
            stdin=io.StringIO(), stdout=io.StringIO('{"ready":true,"sessionId":1,"pid":41}\n'),
            stderr=io.StringIO(),
        )
        tunnel.poll.return_value = None
        self.addCleanup(bridge.close, force=True)
        with mock.patch.object(ops.time, "monotonic", side_effect=lambda: elapsed), \
             mock.patch.object(ops, "_run_powershell_oneshot", side_effect=boot) as runner, \
             mock.patch.object(ops, "_multiplexed_ssh_options", return_value=[]), \
             mock.patch.object(ops.subprocess, "Popen", return_value=tunnel) as popen:
            self.assertEqual(bridge.ensure_open(timeout=23),
                             {"host": "laptop", "ready": True, "reused": False, "pid": 41, "sessionId": 1})

        self.assertEqual(budgets, [15.0, 8.0])
        self.assertIn("127.0.0.1:12345", popen.call_args.args[0])
        first, retry = (call.args[1] for call in runner.call_args_list)
        first_run = next(value for value in ps_data(first) if re.fullmatch(r"[a-f0-9]{12}", value))
        cleanup, stage = retry.split("[IO.File]::WriteAllText($workerPath", 1)
        self.assertIn(first_run, ps_data(cleanup))
        self.assertIn("$folder.DeleteTask($staleTaskName, 0)", cleanup)
        self.assertIn("($staleStem + '.port.new')", cleanup)
        self.assertIn("RegisterTaskDefinition", stage)

    def test_ssh_session1_bridge_raises_when_bootstrap_attempts_time_out(self):
        target = ops.resolve_target("laptop")
        for timeout, expected in ((50, [15.0, 15.0, 15.0]), (5, [5.0])):
            with self.subTest(timeout=timeout):
                bridge = ops._SshSession1Bridge(target)
                elapsed = 0.0
                errors = []

                def stall(_target, _script, *, timeout, attempts, sta=False):
                    nonlocal elapsed
                    self.assertEqual(attempts, 1)
                    elapsed += timeout
                    errors.append(subprocess.TimeoutExpired("bootstrap", timeout))
                    raise errors[-1]

                with mock.patch.object(ops.time, "monotonic", side_effect=lambda: elapsed), \
                     mock.patch.object(ops, "_run_powershell_oneshot", side_effect=stall) as runner, \
                     mock.patch.object(ops.subprocess, "Popen") as popen:
                    with self.assertRaises(subprocess.TimeoutExpired) as ctx:
                        bridge.ensure_open(timeout=timeout)

                self.assertEqual([call.kwargs["timeout"] for call in runner.call_args_list], expected)
                self.assertIs(ctx.exception, errors[-1])
                self.assertFalse(bridge.is_open())
                popen.assert_not_called()

    @unittest.skipUnless(shutil.which("ssh"), "OpenSSH client not available")
    def test_ssh_g_resolves_u22sz_safe_default_and_opt_in_multiplexing(self):
        target = ops.resolve_target("u22sz")
        for value in (None, "0", "1"):
            with self.subTest(control_master=value):
                env = {} if value is None else {"MIOCUBE_SSH_CONTROL_MASTER": value}
                with mock.patch.dict(os.environ, env, clear=True):
                    cmd = ops._build_ps_command(target, ["-NoLogo"])
                config = subprocess.run(["ssh", "-G", "-F", "/dev/null", *cmd[3:-3], target.ssh_host],
                                        capture_output=True, text=True, check=True).stdout
                effective = dict(line.split(" ", 1) for line in config.splitlines() if " " in line)
                self.assertEqual(effective["batchmode"], "yes")
                self.assertEqual(effective["serveraliveinterval"], "10")
                if value == "1":
                    self.assertEqual(effective["controlmaster"], "auto")
                    self.assertEqual(effective["controlpersist"], "600")
                    self.assertNotIn("ControlMaster=no", cmd)
                    self.assertNotIn("ControlPath=none", cmd)
                else:
                    self.assertEqual(effective["controlmaster"], "false")
                    self.assertIn("ControlMaster=no", cmd)
                    self.assertIn("ControlPath=none", cmd)

    def test_restart_readiness_retries_only_explicit_startup_result_on_pinned_pid(self):
        binding = ops.HostBinding(ops.WindowsTarget("laptop", "ssh", "laptop", service_pid=47))
        ready = {"host_mode": "windows_service", "node_id": "node"}
        with mock.patch.object(e2e, "run_service_powershell_json",
                               side_effect=[{"startupUnavailable": True}, ready]) as run, \
             mock.patch.object(e2e.time, "sleep"):
            self.assertIs(e2e._poll_service(
                lambda budget: e2e._service_status(binding, restarting=True, timeout=budget),
                "service startup",
            ), ready)
        for call in run.call_args_list:
            self.assertIn("$expectedServicePid = 47", call.args[1])
            self.assertIn("Invoke-MioCli @('status') -ProbeStartup", call.args[1])
        self.assertIn("os error (2|231)", ops.NATIVE_CLI_UTF8_PS)

    def test_files_reads_configured_path_and_requires_exact_terminal_task_row(self):
        dump = {"texts": ["系统下载目录 · \\\\nas\\familia\\下載", "other · 来自设备 A", "已保存 · 1 / 1 字节",
                          "打开文件", "打开所在目录", "file · 来自设备 A extra", "已保存 · 1 / 1 字节",
                          "打开文件", "打开所在目录", "file · 来自设备 A", "传输中 · 1 / 2 字节",
                          "latest · 来自设备 A", "已保存 · 1 / 1 字节", "打开文件", "打开所在目录"]}
        self.assertEqual(e2e._receive_directory(dump), r"\\nas\familia\下載")
        self.assertIsNone(e2e._receive_directory({"texts": ["path C:\\Users\\someone\\Downloads"]}))
        self.assertFalse(e2e._file_received(dump, "file", "A", "打开文件"))
        self.assertTrue(e2e._file_received(dump, "latest", "A", "打开文件"))
        sent = {"texts": ["发给设备 B · 已保存 1 / 1 个文件", "file → file (2)", "已保存 · 1 / 1 字节",
                          "发给设备 B extra · 已保存 1 / 1 个文件", "file → file (3)", "已保存 · 1 / 1 字节"]}
        self.assertEqual([(label, state) for label, state, _ in e2e._file_send_rows(sent, "file", "B")],
                         [("file → file (2)", "已保存")])

    def test_files_sender_completes_exact_batch_and_service_rows(self):
        original, collision = "name.txt", "name (2).txt"
        batch = "发给设备 B · 已保存 1 / 1 个文件"
        progress = "已保存 · 47 / 47 字节"
        for saved, texts in (
            (original, [batch, original, "已保存"]),
            (collision, [batch, f"{original} → {collision}", "已保存"]),
            (original, [f"{original} · 发给设备 B", progress]),
            (collision, [f"{collision} · 发给设备 B", progress]),
            (collision, [f"{original} → {collision} · 发给设备 B", progress]),
        ):
            with self.subTest(saved=saved, texts=texts):
                self.assertTrue(e2e._file_sent({"texts": texts}, original, "B", saved))

    def test_files_sender_requires_saved_name_and_own_progress(self):
        original, collision = "name.txt", "name (2).txt"
        batch = "发给设备 B · 已保存 1 / 1 个文件"
        progress = "已保存 · 47 / 47 字节"
        previous = [f"{original} · 发给设备 B", progress]
        for saved, texts in (
            (collision, [batch, original, "已保存"]),
            (collision, [batch, collision, "已保存"]),
            (collision, [batch, f"{original} → name (3).txt", "已保存"]),
            (collision, previous),
            (collision, [f"{collision} · 发给设备 B extra", progress, *previous]),
            (collision, [f"{collision} · 来自设备 B", progress, *previous]),
            (collision, [f"{collision} · 发给设备 B", "已保存", *previous]),
            (collision, [f"{collision} · 发给设备 B", "传输中 · 1 / 47 字节", *previous]),
            (collision, [f"{collision} · 发给设备 B", *previous]),
            (original, [f"{collision} · 发给设备 B", progress]),
            (original, [batch, f"{original} → {collision}", "已保存"]),
        ):
            with self.subTest(saved=saved, texts=texts):
                self.assertFalse(e2e._file_sent({"texts": texts}, original, "B", saved))

    def test_conn4_read_deadline_and_full_frame_are_required(self):
        script = e2e._CONN4_DETACHED_PS
        self.assertIn("[IO.Pipes.PipeOptions]::Asynchronous", script)
        self.assertIn("$read.Wait((Remaining-McipMs))", script)
        self.assertIn("$offset -lt $count", script)
        self.assertIn("MCIP frame truncated", script)
        self.assertLess(script.index("$len -gt 262144"), script.index("Read-McipBytes ([int]$len)"))
        self.assertIn("$pidFromPipe -ne $MioCubeServicePid", script)

    def test_conn4_cleanup_proves_replacement_attachment_not_just_ui_launch(self):
        sender, receiver = ops.resolve_bindings(pair=None, hosts="laptop,u22sz")
        receiver = e2e.replace(receiver, target=e2e.replace(receiver.target, companion_pid=21, service_pid=15))
        replacement = e2e.replace(receiver, target=e2e.replace(receiver.target, companion_pid=32))
        receipt = {}
        with mock.patch.multiple(
            e2e, _service_layout=mock.Mock(side_effect=[([sender, receiver], {}), ([replacement], {})]),
            run_files_scenario=mock.Mock(return_value={"ok": True}), _open_fixture_tab=mock.Mock(),
            ui_dump=mock.Mock(return_value=workbench(pid=32)),
            _service_console=mock.Mock(side_effect=[{"sid": "S-1-5-21-99-9"},
                                                   {"servicePid": 15, "code": "companion_detaching"},
                                                   {"servicePid": 15, "code": "NO_INTERACTIVE_COMPANION"}]),
            _service_admin=mock.Mock(side_effect=[{"companionPid": 21, "servicePid": 15},
                                                 {"companionPid": 32, "servicePid": 15}]),
        ), mock.patch.object(e2e, "_detect_peer_receive_dir", return_value=r"C:\我的接收目录") as live, \
             mock.patch.object(e2e.time, "sleep"):
            e2e._service_files(SimpleNamespace(file_mb=1, screenshots=False), [sender, receiver], Path("."), receipt)
        live.assert_called_once_with(replacement)
        self.assertIn("leaseReleaseSeconds", receipt["detached"])
        self.assertEqual(receipt["companionRestored"],
                         {"conn4ReceiveDirectory": r"C:\我的接收目录", "companionPid": 32, "servicePid": 15})

    def test_files_cleanup_does_not_accept_old_collision_task_as_settled(self):
        sender, receiver = ops.resolve_bindings(pair=None, hosts="laptop,u22sz")
        old_send = {"texts": ["发给设备 B · 已保存 1 / 1 个文件", "name.txt", "已保存 · 1 / 1 字节"]}
        old_recv = {"texts": ["name.txt · 来自设备 A", "已保存 · 1 / 1 字节", "打开文件", "打开所在目录"]}
        elapsed = [0.0]
        with mock.patch.object(e2e, "ui_dump", side_effect=lambda t, **_: old_send if t == sender.target else old_recv), \
             mock.patch.object(e2e.time, "monotonic", side_effect=lambda: elapsed[0]), \
             mock.patch.object(e2e.time, "sleep", side_effect=lambda n: elapsed.__setitem__(0, elapsed[0] + n)):
            with self.assertRaisesRegex(RuntimeError, "settle before deleting its paths"):
                e2e._settle_fixture_files(sender, receiver, {"laptop": "A", "u22sz": "B"}, "name.txt", [
                    {"saved": "name.txt", "settled": True}, {"saved": "name (2).txt", "settled": False},
                ])

    def test_files_cleanup_settles_collision_using_service_sender_saved_name(self):
        sender, receiver = ops.resolve_bindings(pair=None, hosts="laptop,u22sz")
        original, collision = "name.txt", "name (2).txt"
        progress = "已保存 · 47 / 47 字节"
        outgoing = {"texts": [f"{collision} · 发给设备 B", progress, f"{original} · 发给设备 B", progress]}
        incoming = {"texts": [f"{collision} · 来自设备 A", progress, f"{original} · 来自设备 A", progress]}
        with mock.patch.object(e2e, "ui_dump", side_effect=lambda t, **_: outgoing if t == sender.target else incoming), \
             mock.patch.object(e2e, "_poll_service",
                               side_effect=lambda check, _, *, seconds: self.assertTrue(check(seconds))):
            e2e._settle_fixture_files(sender, receiver, {"laptop": "A", "u22sz": "B"}, original, [
                {"saved": original, "settled": True}, {"saved": collision, "settled": False},
            ])

    def test_ui_click_stop_at_keeps_controls_out_of_powershell_matches(self):
        target = ops.resolve_target("main")
        stop_at = r"^Previous transfer"
        with mock.patch.object(ops, "exec_ps_on_host", return_value={"stdout": "{}"}) as execute:
            ops.ui_click(target, text="Send", stop_at=stop_at)
        script = execute.call_args.args[1]
        self.assertIn(f"$stop = {quote(stop_at)}", script)
        self.assertIn("$n -cmatch $stop", script)
        self.assertNotRegex(script, r"(?i)\$(?:matches\b|\{matches\})")

    def test_screenshot_and_mouse_fallback_share_checked_physical_coordinates(self):
        target = ops.resolve_target("main")
        with mock.patch.object(ops, "exec_ps_on_host", return_value={"stdout": "{}"}) as execute:
            ops.ui_click(target, text="许可")
            ops.ui_dump(target, timeout=9.6)
        click, dump = execute.call_args_list
        self.assertEqual(dump.kwargs["timeout"], 9.6)
        self.assertTrue(dump.kwargs["read_only"])
        source = click.args[1]
        physical = source.index("Invoke-MioPhysicalUi {")
        self.assertLess(physical, source.index("[MioWin32Ui]::SetCursorPos($cx, $cy)"))
        self.assertLess(source.index("Set-MioForeground $w.Hwnd"), source.index("::SetCursorPos($cx, $cy)"))
        self.assertLess(source.index("::WindowFromPoint($point)"), source.index("::mouse_event(0x0002"))
        self.assertIn("SetThreadDpiAwarenessContext($previous)", source)
        self.assertIn("Get-MioPhysicalWindowRect", dump.args[1])
        screenshot = ops.build_ui_screenshot_ps("main")
        self.assertIn("Invoke-MioPhysicalUi {", screenshot)
        self.assertIn("$r = Get-MioPhysicalWindowRect $w.Hwnd", screenshot)
        self.assertIn("Set-MioForeground $w.Hwnd", screenshot)

    def test_zip_cleanup_failure_is_reported_without_claiming_removal(self):
        with tempfile.TemporaryDirectory() as tmp:
            bundle = Path(tmp)
            self._write_wintun_pair(bundle)
            for name in ("MioCube-Onboarding.exe", "miocube.exe"):
                (bundle / name).write_bytes(b"fixture")
            with mock.patch.object(ops, "run_service_powershell_json", side_effect=[
                    {"zipPath": r"C:\temp\unique.zip"}, {"service": "Running"}, {"removed": False},
                 ]) as remote, mock.patch.object(ops.subprocess, "run", return_value=mock.Mock(returncode=0)):
                result = ops.deploy_service_host(ops.resolve_target("u22sz"), bundle, None)
        self.assertFalse(result["uploadRemoved"])
        self.assertIn("unique.zip", result["uploadCleanupError"])
        self.assertIn("Remove-Item -LiteralPath $zip -Force -ErrorAction Stop", remote.call_args.args[1])

    @unittest.skipUnless(os.environ.get("MIOCUBE_PS51_TEST_HOST"), "requires elevated Windows PS 5.1")
    def test_install_path_rejects_even_a_junction_to_a_trusted_directory(self):
        target = ops.resolve_target(os.environ["MIOCUBE_PS51_TEST_HOST"])
        script = "$ErrorActionPreference = 'Stop'\n" + ops._SERVICE_PATH_PS + r"""
$area = Join-Path ([MioInstallPath]::Root) ('MioCube-test-' + [guid]::NewGuid().ToString('N'))
$real = Join-Path $area 'real'
$link = Join-Path $area 'alias'
try {
    New-MioDirectory $real $false
    New-Item -ItemType Junction -Path $link -Target $real | Out-Null
    $denied = $false
    try { Assert-MioTree $link } catch {
        if ($_.Exception.GetBaseException().Message -notlike 'Reparse point*') { throw }
        $denied = $true
    }
    @{ denied = $denied } | ConvertTo-Json -Compress
} finally {
    [MioInstallPath]::ReleaseTree($area)
    if ([IO.Directory]::Exists($link)) { [IO.Directory]::Delete($link) }
    [IO.Directory]::Delete($area,$true)
}
"""
        self.assertTrue(ops.run_service_powershell_json(target, script)["denied"])

    @unittest.skipUnless(os.environ.get("MIOCUBE_PS51_TEST_HOST"), "requires elevated Windows PS 5.1")
    def test_interrupted_upgrade_restores_ntfs_identity_and_keeps_stopped_on_failure(self):
        # Exercise the production recovery path with real NTFS replacements and a
        # private journal. The SCM fixture records start requests, touching no service.
        target = ops.resolve_target(os.environ["MIOCUBE_PS51_TEST_HOST"])
        deployment = ops.build_deploy_service_ps(None, "unused", "unused", ".deploy-service", cold=False)
        recovery = deployment.split("$cold = $false\n", 1)[1].split("$service = Get-MioService", 1)[0]
        script = ("$ErrorActionPreference = 'Stop'\n" + ops._SERVICE_PATH_PS + ops._SERVICE_ROLLBACK_PS
                  + r"""
$area = Join-Path ([MioInstallPath]::Root) ('MioCube-test-' + [guid]::NewGuid().ToString('N'))
$installDir = Join-Path $area 'installed'
$work = Join-Path $area 'transaction'
$journalFile = Join-Path $work 'journal.xml'
$exe = Join-Path $installDir 'sample.txt'
$mode = 'auto'
$starts = 0
function Get-MioService { @{ PathName = $exe; StartName = 'fixture' } }
function Assert-MioServicePath($service) { if ($service.PathName -ne $exe) { throw 'wrong fixture' } }
function Set-MioStartup($value) { $script:mode = $value }
function Stop-MioService { $true }
function Start-Service($Name) { $script:starts++ }
function Remove-MioTransaction { $script:retired = $true }
try {
    New-MioDirectory $installDir $false
    New-MioDirectory $work $false
    $saved = Join-Path $work 'saved'
    $original = Join-Path $work 'original'
    $new = Join-Path $work 'new'
    (New-MioFile $exe $false).Dispose()
    [IO.File]::WriteAllText($exe,'previous')
    $oldId = [MioInstallPath]::Check($exe,$false,$false)
    $hash = (Get-FileHash -LiteralPath $exe).Hash
    Copy-MioFile $exe $saved
    (New-MioFile $new $false).Dispose()
    [IO.File]::WriteAllText($new,'replacement')
    $item = @{ dest=$exe; existed=$true; saved=$saved; original=$original; oldId=$oldId; oldHash=$hash }
    $journal = @{ phase='applying'; cold=$false; installDir=$installDir; hadService=$true
        command=$exe; account='fixture'; wasRunning=$false; startMode='auto'; changed=@($item); createdDirs=@() }
    (New-MioFile $journalFile $false).Dispose()
    Export-Clixml -InputObject $journal -LiteralPath $journalFile -Depth 8
    [IO.File]::Replace($new,$exe,$original)
    # First re-entry finds a corrupt backup. Keep the stopped installation and journal.
    [IO.File]::WriteAllText($saved,'damaged')
    $retired = $false
    function Resume-Upgrade {
""" + recovery + r"""
    }
    $failed = $false
    try { Resume-Upgrade } catch {
        if ($_.Exception.Message -notlike '*backup hash mismatch*') { throw }
        $failed = $true
    }
    if (-not $failed -or $mode -ne 'disabled' -or $retired -or $starts) { throw 'unsafe recovery after failed restore' }
    [IO.File]::Copy($original,$saved,$true)
    Resume-Upgrade
    # Replaying after restoration but before journal retirement must be idempotent.
    Resume-Upgrade
    $id = [MioInstallPath]::Check($exe,$false,$false)
    @{ restored=($id -eq $oldId -and (Get-FileHash -LiteralPath $exe).Hash -eq $hash)
       stopped=($mode -eq 'auto' -and $starts -eq 0); retired=$retired } | ConvertTo-Json -Compress
} finally {
    [MioInstallPath]::ReleaseTree($area)
    [IO.Directory]::Delete($area,$true)
}
""")
        self.assertEqual(ops.run_service_powershell_json(target, script),
                         {"restored": True, "stopped": True, "retired": True})

    @unittest.skipUnless(os.environ.get("MIOCUBE_PS51_TEST_HOST"), "requires an unlocked Windows PS 5.1 fixture")
    def test_windows_powershell_51_fixture_task_runs_real_contracts(self):
        # Opt-in: use the real Session-1 one-shot runner, including its BOM,
        # scheduled task pinning, atomic exit marker, and JSON transport.
        target = ops.resolve_target(os.environ["MIOCUBE_PS51_TEST_HOST"])
        fixture = (
            e2e._SERVICE_CLI_PS + e2e._CLI_DACL_RULES_PS + e2e._CLIP_PASTE_PS + e2e._BYTE_EQUAL_PS + r"""
if ($PSVersionTable.PSVersion.Major -ne 5 -or $PSVersionTable.PSVersion.Minor -ne 1) {
    throw 'Windows PowerShell 5.1 required'
}
Add-Type -AssemblyName WindowsBase
$point = [Windows.Point]::new(9, 15)
if ($point.X -ne 9 -or $point.Y -ne 15) { throw 'Windows.Point binding failed' }
foreach ($method in [MioClipPaste+IDataObjectAsyncCapability].GetMethods()) {
    if (-not ($method.GetMethodImplementationFlags() -band [Reflection.MethodImplAttributes]::PreserveSig)) {
        throw "$($method.Name) lost its HRESULT-preserving COM binding"
    }
}

$child = @'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
[Console]::Out.WriteLine('{"status":"peer_ping","summary_zh":"实测数据"}')
[Console]::Error.WriteLine('{"event":"ping_reply"}')
'@
$encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($child))
$executable = Join-Path $PSHOME 'powershell.exe'
$native = Invoke-MioNativeCli $executable @('-NoProfile', '-EncodedCommand', $encoded)
$result = Read-MioCliTerminal $native 'peer_ping' 0
if ($native.stderr -notmatch 'ping_reply' -or $result.summary_zh -cne '实测数据') {
    throw 'native UTF-8 output was not decoded from the correct stream'
}
$invalid = @{ exit = 0; stdout = '{"event":"ping_reply"}'; stderr = $native.stderr }
try { $null = Read-MioCliTerminal $invalid 'peer_ping' 0; throw 'accepted intermediate event' }
catch { if ($_ -notlike '*expected exit 0/peer_ping*') { throw } }

$good = [Security.AccessControl.RawSecurityDescriptor]::new('D:P(A;;GA;;;SY)(A;;0x0012019b;;;AU)')
$null = Confirm-MioCliDacl $good
foreach ($dacl in @('D:(A;;GA;;;SY)(A;;0x0012019b;;;AU)', 'D:P(A;;GA;;;SY)(A;;0x0012019f;;;AU)',
                   'D:P(A;;GA;;;SY)(A;;0x0012019b;;;AU)(A;;0x1;;;WD)')) {
    $rejected = $false
    try { $null = Confirm-MioCliDacl ([Security.AccessControl.RawSecurityDescriptor]::new($dacl)) }
    catch { $rejected = $true }
    if (-not $rejected) { throw "accepted broad DACL $dacl" }
}

$path = Join-Path $env:LOCALAPPDATA ('Temp\miocube-byte-compare-' + [Guid]::NewGuid().ToString('N'))
try {
    [IO.File]::WriteAllBytes($path, [byte[]](65, 195, 169))
    if (-not (Test-MioExactBytes $path ([byte[]](65, 195, 169))) -or
        (Test-MioExactBytes $path ([byte[]](97, 195, 169))) -or
        (Test-MioExactBytes $path ([byte[]](65, 195)))) { throw 'byte equality mismatch' }
} finally { Remove-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue }
@{ summary = $result.summary_zh; nested = @{ rows = @(1, 2) }; session = (Get-Process -Id $PID).SessionId } |
    ConvertTo-Json -Compress -Depth 5
"""
        )
        raw = ops.exec_ps_on_host(target, "$installDir = $PSHOME\n" + fixture,
                                  session1=True, sta=True, use_bridge=False, timeout=45)
        data = ops.parse_exec_ps_json(raw, target.name)
        self.assertEqual(data, {"summary": "实测数据", "nested": {"rows": [1, 2]}, "session": 1})

    def test_service_actions_dispatch_to_host_helpers(self):
        target = ops.WindowsTarget("main", "wsl")
        bindings = [ops.HostBinding(target, install_dir=r"C:\user-mode")]
        with mock.patch.object(ops, "resolve_bindings", return_value=bindings), \
             mock.patch.object(ops, "service_control_host", return_value={}) as control, \
             mock.patch.object(ops, "deploy_service_host", return_value={}) as deploy, \
             redirect_stdout(io.StringIO()):
            self.assertEqual(ops.main(["install-service", "--hosts", "main"]), 0)
            control.assert_called_with(target, "install-service", None)
            self.assertEqual(ops.main(["service-status", "--hosts", "main"]), 0)
            control.assert_called_with(target, "service-status", None)
            self.assertEqual(ops.main(["deploy-service", "--hosts", "main", "--bundle-dir", "bundle"]), 0)
            deploy.assert_called_with(target, Path("bundle"), None)

    def test_oneshot_powershell_roundtrips_wrapped_stdin_payload(self):
        target = ops.resolve_target("laptop")
        script = "\ufeff" + "Write-Output '剪贴板'\n" * 800 + "#"
        # A full 512-character Base64 line encodes 384 bytes; leave a 3-byte tail.
        script += " " * (-len(script.encode("utf-8")) % 384) + "DCC"
        with mock.patch.dict(os.environ, {"MIOCUBE_SSH_CONTROL_MASTER": "0"}), \
             mock.patch.object(ops.subprocess, "run") as run:
            run.return_value = subprocess.CompletedProcess("powershell.exe", 0, "", "")
            self.assertIs(ops._run_powershell_oneshot(target, script), run.return_value)

        cmd = run.call_args.args[0]
        payload = run.call_args.kwargs["input"]
        runner = base64.b64decode(cmd[cmd.index("-EncodedCommand") + 1]).decode("utf-16le")
        self.assertEqual(runner, ops.STDIN_RUNNER_COMMAND)
        self.assertIn('while(($l=[Console]::In.ReadLine()) -ne $null -and $l -ne ".")', runner)
        self.assertNotIn("ReadToEnd()", runner)
        self.assertIn(".TrimStart([char]0xFEFF)", runner)
        self.assertIn("ControlMaster=no", cmd)
        self.assertTrue(payload.endswith("\n.\n"))
        *lines, sentinel = payload.splitlines()
        self.assertEqual(sentinel, ".")
        self.assertGreater(len(lines), 8)
        self.assertTrue(all(len(line) == 512 for line in lines[:-1]))
        self.assertEqual(lines[-1], "REND")
        self.assertEqual(base64.b64decode("".join(lines), validate=True).decode("utf-8"), script)

    def test_anchor_skips_diagnostic_strip(self):
        dump = {
            "texts": [
                "链路：会话 1/2 · LAPTOP 直连 · 内网（private-lan）",
                "DESKTOP-NENAA6F",
                "Ping",
                "LAPTOP",
                "Ping",
            ]
        }
        self.assertEqual(e2e._find_anchor(dump, "LAPTOP"), "LAPTOP")
        stream_dump = {
            "texts": [
                "链路：会话 1/2 · LAPTOP 直连",
                "MAIN · 246a2eae62b0",
                "LAPTOP · 562d9f1a0c10",
            ]
        }
        self.assertEqual(e2e._find_anchor(stream_dump, "LAPTOP"), "LAPTOP · 562d9f1a0c10")

    def test_e2e_cli_flags_link_modes_stream_codecs_fullscreen_and_both(self):
        parser = e2e.build_parser()
        defaults = parser.parse_args(["--pair", "main-laptop"])
        self.assertEqual(defaults.link_modes, "channel-1")
        self.assertEqual(defaults.stream_host, "initiator")
        self.assertEqual(defaults.stream_codecs, "h264")
        self.assertFalse(defaults.stream_fullscreen)

        parsed = parser.parse_args(
            [
                "--pair",
                "main-laptop",
                "--scenario",
                "all",
                "--link-modes",
                "channel-1,channel-4,raw-tcp-1",
                "--stream-host",
                "both",
                "--stream-codecs",
                "h264,hevc,av1",
                "--stream-fullscreen",
            ]
        )
        self.assertEqual(e2e.parse_link_modes(parsed.link_modes), ["channel-1", "channel-4", "raw-tcp-1"])
        self.assertEqual(parsed.stream_host, "both")
        self.assertEqual(e2e.parse_stream_codecs(parsed.stream_codecs), ["h264", "hevc", "av1"])
        self.assertTrue(parsed.stream_fullscreen)

    def test_parse_link_modes_and_stream_codecs_validation(self):
        self.assertEqual(
            e2e.parse_link_modes("channel-1, raw-tcp-4, channel-1"),
            ["channel-1", "raw-tcp-4"],
        )
        with self.assertRaises(ValueError):
            e2e.parse_link_modes("bad-mode")
        with self.assertRaises(ValueError):
            e2e.parse_link_modes(" , ")

        self.assertEqual(e2e.parse_stream_codecs("H.264, h265, AV1, h264"), ["h264", "hevc", "av1"])
        with self.assertRaises(ValueError):
            e2e.parse_stream_codecs("vp9")
        with self.assertRaises(ValueError):
            e2e.parse_stream_codecs("")

    def test_cf_html_payload_byte_offsets_and_ps_builders(self):
        fragment = "<p><b>miocube-测试</b> <i>alpha</i></p>"
        payload = e2e.build_cf_html_payload(fragment)
        raw = payload.encode("utf-8")
        headers = {}
        for line in payload.split("\r\n")[:5]:
            key, val = line.split(":", 1)
            headers[key] = val
        start_html = int(headers["StartHTML"])
        end_html = int(headers["EndHTML"])
        start_frag = int(headers["StartFragment"])
        end_frag = int(headers["EndFragment"])
        self.assertEqual(raw[start_frag:end_frag].decode("utf-8"), fragment)
        self.assertTrue(raw[start_html:end_html].decode("utf-8").startswith("<html><body><!--StartFragment-->"))
        self.assertTrue(raw[start_html:end_html].decode("utf-8").endswith("<!--EndFragment--></body></html>"))

        set_html_ps = e2e.build_set_html_clipboard_ps(payload, "miocube-测试 alpha")
        self.assertIn("HTML Format", set_html_ps)
        self.assertIn("SetDataObject($do, $true, 10, 100)", set_html_ps)
        read_html_ps = e2e.build_read_html_clipboard_ps()
        self.assertIn("ContainsData('HTML Format')", read_html_ps)
        self.assertIn("GetData('HTML Format')", read_html_ps)

    def test_rgba_png_clipboard_builders_and_verifier(self):
        set_ps = e2e.build_set_rgba_png_clipboard_ps()
        self.assertIn("Format32bppArgb", set_ps)
        self.assertIn("SetData('PNG', $false, $ms)", set_ps)
        self.assertIn("SetDataObject($do, $true, 10, 100)", set_ps)
        read_ps = e2e.build_read_png_clipboard_ps()
        self.assertIn("Clipboard]::GetData('PNG')", read_ps)
        self.assertIn("GetPixel(0, 0)", read_ps)

        good = {
            "hasPng": True,
            "pngMagic": True,
            "width": 4,
            "height": 4,
            "corners": {
                name: {"r": r, "g": g, "b": b, "a": a}
                for name, (_x, _y, r, g, b, a) in e2e.RGBA_PNG_CORNERS.items()
            },
        }
        self.assertTrue(e2e.verify_rgba_png_result(good))

        bad_alpha = json.loads(json.dumps(good))
        bad_alpha["corners"]["topLeft"]["a"] = 255
        self.assertFalse(e2e.verify_rgba_png_result(bad_alpha))

        bad_size = json.loads(json.dumps(good))
        bad_size["width"] = 8
        self.assertFalse(e2e.verify_rgba_png_result(bad_size))

    def test_display_wake_and_fullscreen_ps_builders(self):
        wake_ps = e2e.build_display_wake_ps()
        self.assertIn("SetThreadExecutionState", wake_ps)
        self.assertIn("ES_DISPLAY_REQUIRED", wake_ps)
        self.assertIn("ES_SYSTEM_REQUIRED", wake_ps)
        self.assertIn("mouse_event", wake_ps)
        self.assertIn("MOUSEEVENTF_MOVE", wake_ps)

        fs_ps = e2e.build_stream_fullscreen_ps("MioCube — 桌面串流")
        self.assertIn("SetForegroundWindow", fs_ps)
        self.assertIn("SendInput", fs_ps)
        self.assertIn("VK_F11 = 0x7A", fs_ps)
        self.assertIn("VK_CONTROL = 0x11", fs_ps)
        self.assertIn("VK_MENU = 0x12", fs_ps)
        self.assertIn("VK_OEM_3 = 0xC0", fs_ps)
        self.assertIn("MioCube — 桌面串流", ps_data(fs_ps))
        self.assertIn("CoversMonitor", fs_ps)

    def test_ui_screenshot_uses_opaque_24bpp_bitmaps(self):
        for full_screen in (False, True):
            ps = ops.build_ui_screenshot_ps("main", full_screen=full_screen, window_contains="桌面串流")
            self.assertIn("[System.Drawing.Imaging.PixelFormat]::Format24bppRgb", ps)
            self.assertNotIn("Format32bppArgb", ps)
            self.assertNotIn("Bitmap($width, $height)", ps)
            self.assertNotIn("Bitmap($bounds.Width, $bounds.Height)", ps)
        window_ps = ops.build_ui_screenshot_ps("main", window_contains="桌面串流")
        self.assertIn(
            "System.Drawing.Bitmap($width, $height, [System.Drawing.Imaging.PixelFormat]::Format24bppRgb)", window_ps
        )
        self.assertIn("PrintWindow($w.Hwnd, $hdc, 2)", window_ps)

    def test_parsec_flag_is_optional_and_other_stream_flags_stay_compatible(self):
        parser = e2e.build_parser()
        defaults = parser.parse_args([])
        self.assertFalse(defaults.stream_parsec)
        parsed = parser.parse_args(
            ["--stream-host", "both", "--stream-codecs", "h264,hevc", "--stream-fullscreen", "--stream-parsec"]
        )
        self.assertTrue(parsed.stream_parsec)
        self.assertTrue(parsed.stream_fullscreen)
        self.assertEqual(parsed.stream_host, "both")

    def test_parsec_latency_budget_uses_median_of_steady_samples(self):
        self.assertEqual(e2e.STREAM_PARSEC_LATENCY_BUDGET_MS, 15)
        self.assertEqual(e2e.steady_stream_latency_ms([2, None, 14, 3]), 3)
        self.assertEqual(e2e.steady_stream_latency_ms([2, 4]), 3)
        self.assertIsNone(e2e.steady_stream_latency_ms([None]))
        e2e.check_stream_latency_budget(15)
        e2e.check_stream_latency_budget(2.5)
        with self.assertRaises(RuntimeError):
            e2e.check_stream_latency_budget(15.5)
        with self.assertRaises(RuntimeError):
            e2e.check_stream_latency_budget(None)

    def test_parsec_panel_helpers_read_toggles_choices_and_displays(self):
        texts = [
            "垂直同步 · 已开启",
            "隐藏悬浮按钮 · 已关闭",
            "沉浸热键 · 已关闭",
            "原画",
            "1440p",
            "1080p · 已选",
            "720p",
            "30 FPS",
            "60 FPS · 已选",
            "自动 · 已选",
            "10 Mbps",
            "主机显示器 (Ctrl+Shift+D)",
            "MAIN · 2560×1440 @144Hz · 主屏 · 已选",
            "显示器 2 · 1920×1080 @60Hz",
            "30 Mbps",
        ]
        self.assertEqual(e2e.toggle_label("沉浸热键", True), "沉浸热键 · 已开启")
        self.assertTrue(e2e.toggle_state(texts, e2e.STREAM_VSYNC_LABEL))
        self.assertFalse(e2e.toggle_state(texts, e2e.STREAM_IMMERSIVE_LABEL))
        self.assertIsNone(e2e.toggle_state(texts, "不存在"))
        self.assertEqual(e2e.selected_choice(texts, e2e.STREAM_RESOLUTION_LABELS), "1080p")
        self.assertEqual(e2e.alternate_choice(texts, e2e.STREAM_RESOLUTION_LABELS), "原画")
        self.assertEqual(e2e.selected_choice(texts, e2e.STREAM_FPS_LABELS), "60 FPS")
        self.assertEqual(e2e.alternate_choice(texts, e2e.STREAM_FPS_LABELS), "30 FPS")
        self.assertIsNone(e2e.alternate_choice(["自动 · 已选"], e2e.STREAM_BITRATE_LABELS))
        displays = e2e.find_stream_display_buttons(texts)
        self.assertEqual([d["selected"] for d in displays], [True, False])
        self.assertEqual(displays[0]["name"], "MAIN · 2560×1440 @144Hz · 主屏")
        self.assertEqual(displays[1]["label"], "显示器 2 · 1920×1080 @60Hz")
        self.assertEqual(e2e.find_stream_display_buttons(["桌面串流"]), [])

    def test_stream_media_line_parsing_and_codec_matching(self):
        line_h264 = "实时观看 · H.264 · 编码 h264_nvenc · 解码 h264/d3d11va · 60 FPS · 4512 kbps · 解码及绘制 2 ms · 直连 · RTT 1 ms"
        self.assertTrue(e2e.matches_stream_codec(line_h264, "h264"))
        self.assertFalse(e2e.matches_stream_codec("服务：" + line_h264, "h264"))
        self.assertFalse(e2e.matches_stream_codec(line_h264.replace("h264/", "hevc/"), "h264"))
        self.assertFalse(e2e.matches_stream_codec(line_h264, "hevc"))
        parsed = e2e.parse_stream_media_line(line_h264)
        self.assertEqual(parsed["fps"], 60)
        self.assertEqual(parsed["kbps"], 4512)
        self.assertEqual(parsed["latencyMs"], 2)
        self.assertEqual(parsed["rttMs"], 1)
        self.assertEqual(parsed["encoder"], "h264_nvenc")
        self.assertEqual(parsed["decoder"], "h264/d3d11va")

        line_hevc = "实时观看 · HEVC · 编码 hevc_amf · 解码 hevc/d3d11va · 59.5 FPS · 3100 kbps · 解码及绘制 3.5 ms · 直连 · RTT 2 ms"
        self.assertTrue(e2e.matches_stream_codec(line_hevc, "hevc"))
        parsed_hevc = e2e.parse_stream_media_line(line_hevc)
        self.assertEqual(parsed_hevc["fps"], 59.5)
        self.assertEqual(parsed_hevc["latencyMs"], 3.5)

        line_av1 = "实时观看 · AV1 · 编码 av1_nvenc · 解码 av1/d3d11va · 60 FPS · 2800 kbps · 解码及绘制 4 ms · 直连 · RTT 1 ms"
        self.assertTrue(e2e.matches_stream_codec(line_av1, "av1"))

        line_sw = "实时观看 · H.264 · 编码 h264_nvenc · 解码 h264/sw · 60 FPS · 4512 kbps · 解码及绘制 2 ms"
        self.assertFalse(e2e.matches_stream_codec(line_sw, "h264"))

    def test_find_peer_action_button_matches_exact_peer_or_single_fallback(self):
        texts = ["剪贴板已开启", "禁止 LAPTOP", "允许 U22SZ"]
        self.assertEqual(e2e.find_peer_action_button(texts, "禁止 ", "LAPTOP"), "禁止 LAPTOP")
        self.assertEqual(e2e.find_peer_action_button(texts, "允许 ", "u22sz"), "允许 U22SZ")
        self.assertEqual(e2e.find_peer_action_button(["禁止 DESKTOP-X"], "禁止 ", "OTHER"), "禁止 DESKTOP-X")
        self.assertIsNone(e2e.find_peer_action_button(["禁止 A", "禁止 B"], "禁止 ", "OTHER"))

    def test_find_desktop_input_errors_ignores_no_error_placeholder(self):
        self.assertEqual(
            e2e._find_desktop_input_errors(
                ["布局 v3", "最近错误：无", "最近错误: 无", "最近错误：剪贴板传输中断或超时"]
            ),
            [],
        )
        self.assertEqual(
            e2e._find_desktop_input_errors(["最近错误：无", "最近错误：布局同步失败"]),
            ["最近错误：布局同步失败"],
        )

    def test_run_scoped_session1_bridge_and_ssh_control_master_helpers(self):
        with tempfile.TemporaryDirectory() as tmp:
            cm_opts = ops.ssh_control_options(Path(tmp) / "cm")
            joined = " ".join(cm_opts)
            self.assertIn("ControlMaster=auto", joined)
            self.assertIn("ControlPersist=10m", joined)

        worker_ps = ops.build_session1_worker_ps("MioCube.OpsRun.test12345678")
        self.assertIn("NamedPipeServerStream", worker_ps)
        self.assertIn("PipeAccessRule", worker_ps)
        self.assertIn("Get-MioCubeMainWindow", worker_ps)
        self.assertIn("GetForegroundWindow", worker_ps)
        self.assertIn("if ($null -eq $reqLine) { break }", worker_ps)
        self.assertIn("if ($op -eq 'exit') { break }", worker_ps)

        open_ps = ops.build_session1_bridge_open_ps("MioCube.OpsRun.test12345678")
        self.assertIn("NamedPipeClientStream", open_ps)
        self.assertIn("Schedule.Service", open_ps)
        self.assertIn("$global:MioS1Client", open_ps)

        eval_ps = ops.build_session1_bridge_eval_ps("YQ==", 30)
        self.assertIn("ReadLineAsync()", eval_ps)
        self.assertIn("S1_BRIDGE_DISCONNECTED", eval_ps)

        tcp_worker_ps = ops.build_ssh_session1_tcp_worker_ps(r"C:\Temp\port.txt", "tok-123")
        self.assertIn("TcpListener([System.Net.IPAddress]::Loopback, 0)", tcp_worker_ps)
        self.assertIn("tok-123", ps_data(tcp_worker_ps))
        self.assertIn("if ($null -eq $reqLine) { break }", tcp_worker_ps)

        with tempfile.TemporaryDirectory() as tmp:
            run_wsl = Path(tmp)
            s1 = run_wsl / "100_interop"
            s2 = run_wsl / "200_interop"
            s1.write_text("")
            s2.write_text("")
            import os
            os.utime(s1, (1000, 1000))
            os.utime(s2, (2000, 2000))
            from unittest.mock import patch
            with patch.dict(os.environ, {"WSL_INTEROP": str(run_wsl / "dead_interop")}):
                resolved = ops.wsl_interop_env(run_wsl=run_wsl)
            self.assertEqual(resolved["WSL_INTEROP"], str(s2))

        # Verify reusable bridge scripts never kill the host shell or fail on repeated Add-Type.
        self.assertNotIn("exit 0", e2e.build_read_png_clipboard_ps())
        self.assertIn("if (-not ('MioDisplayWake' -as [type]))", e2e.build_display_wake_ps())
        self.assertIn("if (-not ('MioStreamFullscreen' -as [type]))", e2e.build_stream_fullscreen_ps())

        # Verify row-scoped stream host button lookup does not spill onto the next peer row.
        multi_peer_dump = {
            "controls": [
                {"name": "被控端", "controlType": "Text"},
                {"name": "LAPTOP · aaaa", "controlType": "Text"},
                {"name": "立即撤权", "controlType": "Button"},
                {"name": "DESKTOP-NENAA6F · bbbb", "controlType": "Text"},
                {"name": "开启被控授权", "controlType": "Button"},
            ]
        }
        self.assertEqual(e2e._first_button_after(multi_peer_dump, "LAPTOP · aaaa"), "立即撤权")
        self.assertEqual(e2e._first_button_after(multi_peer_dump, "DESKTOP-NENAA6F · bbbb"), "开启被控授权")
        self.assertIn("computerName = $env:COMPUTERNAME", ops.build_status_ps(None))

        smoke_args = e2e.build_parser().parse_args(["--pair", "main-laptop", "--scenario", "all", "--smoke"])
        self.assertTrue(smoke_args.smoke)
        self.assertEqual(smoke_args.link_seconds, 5.0)

    def test_stream_audio_cli_parsers_and_powershell_helpers(self):
        audio_args = e2e.build_parser().parse_args(
            ["--pair", "laptop-u22sz", "--scenario", "stream", "--stream-audio"]
        )
        self.assertTrue(audio_args.stream_audio)
        self.assertEqual(audio_args.stream_codecs, "h264")

        default_args = e2e.build_parser().parse_args(
            ["--pair", "laptop-u22sz", "--scenario", "stream"]
        )
        self.assertFalse(default_args.stream_audio)

        self.assertTrue(e2e.viewer_sound_state(["音频", "声音：开", "100% · 已选"]))
        self.assertFalse(e2e.viewer_sound_state(["音频", "声音：关", "50% · 已选"]))
        self.assertIsNone(e2e.viewer_sound_state(["音频"]))
        self.assertTrue(
            e2e.toggle_state(
                ["被观看时自动静音本机扬声器 · 已开启"],
                e2e.STREAM_HOST_MUTE_LABEL,
            )
        )
        self.assertFalse(
            e2e.toggle_state(
                ["被观看时自动静音本机扬声器 · 已关闭"],
                e2e.STREAM_HOST_MUTE_LABEL,
            )
        )

        live_line = (
            "实时观看 · H.264 · 编码 h264_nvenc · 解码 h264/d3d11va · 60 FPS · "
            "8200 kbps · 解码及绘制 2 ms · 直连 · RTT 1 ms · "
            "音频：系统采音（主机已静音） · 128 kbps · 抖动 24 ms · 缓冲 40 ms · 解码帧 150 · 欠载 1"
        )
        parsed = e2e.parse_stream_media_line(live_line)
        self.assertIsNotNone(parsed)
        self.assertEqual(parsed["kbps"], 8200)
        self.assertEqual(
            parsed["audio"],
            {
                "audioState": "ProcessLoopback",
                "hostMuted": True,
                "audioKbps": 128,
                "audioJitterMs": 24,
                "audioBufferMs": 40,
                "audioDecodedFrames": 150,
                "audioUnderruns": 1,
                "audioPlaybackError": False,
            },
        )

        local_err = e2e.parse_stream_audio_status("音频：系统采音 · 本地播放异常（仅画面）")
        self.assertEqual(local_err["audioState"], "ProcessLoopback")
        self.assertTrue(local_err["audioPlaybackError"])
        self.assertFalse(local_err["hostMuted"])

        legacy = e2e.parse_stream_audio_status("音频：兼容回环（不静音本机） · 128 kbps")
        self.assertEqual(legacy["audioState"], "EndpointLoopbackNoMute")
        self.assertFalse(legacy["hostMuted"])
        self.assertEqual(legacy["audioKbps"], 128)
        self.assertFalse(legacy["audioPlaybackError"])

        unavail = e2e.parse_stream_audio_status("音频：无输出设备（仅画面）")
        self.assertEqual(unavail["audioState"], "Unavailable")
        self.assertFalse(unavail["hostMuted"])

        muted_viewer = e2e.parse_stream_audio_status("实时观看 · H.264 · 声音：关（主机已静音）")
        self.assertEqual(muted_viewer["audioState"], "MutedByViewer")
        self.assertTrue(muted_viewer["hostMuted"])

        mute_ps = e2e.build_host_audio_mute_query_ps()
        self.assertIn("if (-not ('MioAudioMuteProbeV2' -as [type]))", mute_ps)
        self.assertIn("[PreserveSig]", mute_ps)
        self.assertIn("ERoleConsole = 0", mute_ps)
        self.assertIn("0x80070490", mute_ps)
        self.assertIn("IMMDevice.GetId", mute_ps)
        self.assertIn("IAudioEndpointVolume", mute_ps)
        self.assertIn("-ErrorAction Stop", mute_ps)
        self.assertIn("deviceId = $r.DeviceId", mute_ps)
        self.assertIn("noOutputDevice = [bool]$r.NoOutputDevice", mute_ps)
        self.assertNotIn("exit 0", mute_ps)

        set_mute_ps = e2e.build_host_audio_mute_set_ps(False, "{dev-1}")
        self.assertIn(f"QueryOrSetDefaultMute($true, $false, {quote('{dev-1}')})", set_mute_ps)
        self.assertIn("IMMDeviceEnumerator.GetDevice", set_mute_ps)
        self.assertNotIn("exit 0", set_mute_ps)

        e2e._assert_same_audio_device("{dev-1}", {"deviceId": "{dev-1}"}, "test")
        with self.assertRaises(RuntimeError):
            e2e._assert_same_audio_device("{dev-1}", {"deviceId": "{dev-2}"}, "test")

        tone_ps = e2e.build_play_tone_ps(440, 12000)
        self.assertIn("$freq = 440.0", tone_ps)
        self.assertIn("$durationMs = 12000", tone_ps)
        self.assertIn("System.Media.SoundPlayer", tone_ps)
        self.assertNotIn("exit 0", tone_ps)


if __name__ == "__main__":
    unittest.main()
