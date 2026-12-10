#!/usr/bin/env python3
"""Unit tests for scripts/nsh_windows_ops.py path, BOM, and Session-1 helpers."""

import base64
from contextlib import ExitStack, redirect_stdout
import io
import json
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


def machine_identity(target, script, **kwargs):
    if "MachineGuid" not in script:
        raise AssertionError("unexpected machine identity probe")
    return {"id": target.name}


class NshWindowsOpsTests(unittest.TestCase):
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
                                                     "dpapiEnvelopeFiles": ["node.key"]}
                else:
                    self.assertIn("Invoke-MioCli @('status')", script)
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
                    events.append((target.name, "no completed journal"))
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
                self.assertEqual(events[len(prefix):], [("laptop", "no completed journal"), ("main", "rollback")])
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
        self.assertIn("$code -eq 3 -and $snapshot.stage -eq 'unconfigured'", status)
        self.assertIn("service = $state; status = $status", status)
        for action_script in (install, uninstall):
            self.assertLess(action_script.index("Assert-MioServicePath $service"),
                            action_script.index("Invoke-MioServiceRegistration '--"))
            self.assertIn("[IO.Path]::GetFullPath($registered).Equals($exe", action_script)
        self.assertIn("& $cli status --json", status)
        with tempfile.TemporaryDirectory() as tmp:
            bundle = Path(tmp)
            (bundle / "MioCube-Onboarding.exe").write_bytes(b"exe")
            (bundle / "miocube.exe").write_bytes(b"cli")
            self.assertEqual([p.name for p in ops.service_bundle_files(bundle)],
                             ["MioCube-Onboarding.exe", "miocube.exe"])
            target = ops.WindowsTarget("laptop", "ssh", "laptop")
            scripts = []
            uploaded = []
            def run_ps(_target, script, **_kwargs):
                scripts.append(script)
                if "zipPath = $zip" in script:
                    return {"zipPath": r"C:\Temp\miocube-stage-abc.zip"}
                return {"ok": True}
            def scp(command, **_kwargs):
                with zipfile.ZipFile(command[-2]) as archive:
                    uploaded.extend(archive.namelist())
                return mock.Mock(returncode=0, stderr="")
            with mock.patch.object(ops, "run_service_powershell_json", side_effect=run_ps), \
                 mock.patch.object(ops.subprocess, "run", side_effect=scp):
                ops.deploy_service_host(target, bundle, None)
            self.assertEqual(uploaded, ["MioCube-Onboarding.exe", "miocube.exe"])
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

    def test_service_verification_failure_enters_rollback_before_backup_cleanup(self):
        script = ops.build_deploy_service_ps(None, r"C:\Test\x.zip", "digest", ".deploy-test", cold=False)
        deploy = script.split("    try {\n        if ($journal.wasRunning)", 1)[1]
        verify = deploy.index("$verification = Get-MioServiceStatus")
        rollback = deploy.index("Restore-MioDeploy $journal")
        delete = deploy.index("if (-not $keepWork) {\n        Remove-Item -LiteralPath $work")
        self.assertLess(verify, rollback)
        self.assertLess(rollback, delete)
        self.assertIn("} catch {\n        $failure = $_\n        try {\n            Restore-MioDeploy $journal", deploy)
        self.assertIn("throw $failure", deploy[rollback:delete])

    def test_cold_rollback_requires_a_completed_journal_for_this_run(self):
        target = ops.resolve_target("laptop")
        with mock.patch.object(ops, "run_service_powershell_json") as remote:
            ops.finish_cold_service_host(target, None, "one-run", rollback=True)
        script = remote.call_args.args[1]
        self.assertIn(".deploy-one-run", ps_data(script))
        cleanup = script.split("$journalFile = Join-Path $work 'journal.xml'", 1)[1]
        self.assertLess(cleanup.index("@{ finished = $false }"), cleanup.index("Restore-MioDeploy $journal"))
        self.assertLess(cleanup.index("backup retained at $work"), cleanup.index("Remove-Item -LiteralPath $work"))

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
                self.assertLess(restore.index("(Stop-MioService)"), restore.index("foreach ($item in $journal.changed)"))
                self.assertIn(
                    "try {\n            Restore-MioDeploy $journal\n        } catch {\n            $keepWork = $true",
                    script,
                )
                raise error
            return {"removed": True}

        with tempfile.TemporaryDirectory() as tmp, \
             mock.patch.object(ops, "run_service_powershell_json", side_effect=remote), \
             mock.patch.object(ops.subprocess, "run", return_value=mock.Mock(returncode=0)):
            bundle = Path(tmp)
            for name in ("MioCube-Onboarding.exe", "miocube.exe"):
                (bundle / name).touch()
            with self.assertRaisesRegex(RuntimeError, "Stop-Service denied; backup retained") as raised:
                ops.deploy_service_host(target, bundle, None)
        self.assertIs(raised.exception, error)
        self.assertEqual(len(calls), 3)
        self.assertEqual(ps_data(calls[-1]), [zip_path])
        self.assertNotIn("$work", calls[-1])

    def test_cli_child_denial_preserves_the_worker_exit_code(self):
        script = e2e._SERVICE_CLI_PS
        self.assertLess(script.index("$oldExit = $global:LASTEXITCODE"), script.index("& $cli @Arguments"))
        self.assertLess(script.index("$code = $global:LASTEXITCODE"),
                        script.index("$global:LASTEXITCODE = $oldExit"))
        self.assertIn("if ($code -ne $ExpectedExit)", script)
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
                return {"checked": True}
            if "companionPid = $companions.ProcessId" in script:
                self.assertIn("$_.SessionId -eq 1", script)
                return {"companionPid": 301 if name == "main" else 302}
            return {"computer": name, "installDir": r"C:\Program Files\MioCube", "servicePid": 200}

        with mock.patch.object(e2e, "_service_admin", side_effect=admin), \
             mock.patch.object(e2e, "_service_status", return_value={"stage": "running", "network_id": "id"}), \
             mock.patch.object(e2e, "_service_console", return_value={"ready": True}):
            active, _ = e2e._service_layout(bindings)
        self.assertEqual(events, [("main", "console"), ("laptop", "console"), ("main", "launch"), ("laptop", "launch")])
        self.assertEqual([b.target.companion_pid for b in active], [301, 302])
        with mock.patch.object(ops, "_exec_ps_oneshot_session1", return_value={}) as session:
            ops.exec_ps_on_host(active[0].target, "Get-MioCubeMainWindow", session1=True, sta=True, timeout=1,
                                use_bridge=False)
        self.assertTrue(session.call_args.args[1].startswith("$MioCubeServicePid = 200\n$MioCubeCompanionPid = 301\n"))
        helpers = ops.build_ui_helpers_ps()
        self.assertIn("Get-Process -Id $MioCubeCompanionPid -ErrorAction Stop", helpers)
        self.assertIn("Get-Process -Id $MioCubeServicePid -ErrorAction Stop", helpers)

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

        def console(binding, script, **kwargs):
            values = ps_data(script)
            events.append((binding.target.name, "clean fixture"))
            if binding == receiver:
                self.assertIn(receive_dir, values)
                raise RuntimeError("receiver cleanup denied")
            self.assertTrue(any("miocube-e2e-share " in text for text in values))
            return {"cleaned": True}

        def handoff(target, script, **kwargs):
            self.assertEqual(target, sender.target)
            self.assertIn("$shareArgs += @('--share', $sharePath)", script)
            self.assertIn("& $exe @shareArgs | Out-Null", script)
            self.assertNotIn("Start-Process", script)
            self.assertTrue(any("miocube-e2e-share " in value for value in ps_data(script)))
            return {"exit": 1, "stderr": "share launch failed after staging"}

        with mock.patch.object(e2e, "_enable_fixture_setting", side_effect=enable), \
             mock.patch.object(e2e, "_detect_peer_receive_dir", return_value=receive_dir), \
             mock.patch.object(e2e, "_service_console", side_effect=console), \
             mock.patch.object(e2e, "exec_ps_on_host", side_effect=handoff):
            with self.assertRaisesRegex(RuntimeError, "share launch failed after staging") as raised:
                e2e.run_files_scenario(sender, receiver, {"laptop": "peer"}, Path("."), file_mb=1, screenshots=False)
        self.assertEqual(events, [("laptop", "clean fixture"), ("main", "clean fixture"),
                                  ("laptop", "restore policy"), ("main", "restore policy")])
        self.assertIn("receiver cleanup denied", raised.exception.__notes__[0])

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
             mock.patch.object(e2e, "ui_dump", side_effect=lambda _target: {"texts": [state]}):
            with self.assertRaisesRegex(RuntimeError, "UI reply lost"):
                with e2e._fixture_cleanup() as cleanup:
                    e2e._enable_fixture_setting(binding, "分享文件", off, on, cleanup)
        self.assertEqual(state, off)
        self.assertEqual(actions, ["分享文件", off, "分享文件", on])

    def test_secure_desktop_check_counts_only_fresh_presentations(self):
        viewer = ops.HostBinding(ops.resolve_target("laptop"))
        line = "实时观看 · 编码 h264_nvenc · 解码 h264/d3d11va · {} FPS · 512 kbps"
        before = line.format(60)
        clock = SimpleNamespace(now=0.0)

        def sleep(seconds):
            clock.now += seconds

        for samples, expected in (([before], None), ([before, line.format(0), line.format(21), line.format(19)], 40)):
            with self.subTest(samples=samples), \
                 mock.patch.object(e2e.time, "monotonic", side_effect=lambda: clock.now), \
                 mock.patch.object(e2e.time, "sleep", side_effect=sleep), \
                 mock.patch.object(e2e, "ui_dump", side_effect=(
                     (lambda _: {"texts": samples}) if expected is None else [{"texts": [s]} for s in samples]
                 )):
                if expected is None:
                    with self.assertRaisesRegex(RuntimeError, "advancing viewer presentations"):
                        e2e._secure_desktop_presentations(viewer, "h264", lambda: True, before)
                else:
                    status = e2e._secure_desktop_presentations(viewer, "h264", lambda: True, before)
                    self.assertEqual(status["presentedFramesAtLeast"], expected)
                    self.assertEqual(status["samples"], samples[-2:])

    def test_sas_verifies_dismissal_even_when_media_check_fails(self):
        host, viewer = ops.resolve_bindings(pair=None, hosts="main,laptop")
        with mock.patch.object(e2e, "_service_admin", side_effect=[
                {"active": False}, {"active": True}, {"active": True}, {"active": False},
             ]) as probe, \
             mock.patch.object(e2e, "_service_console") as escape, \
             mock.patch.object(e2e, "_wait_stream_alive", return_value="pre-SAS"), \
             mock.patch.object(e2e, "ui_click"), \
             mock.patch.object(e2e, "_poll_ui", return_value=(True, {})), \
             mock.patch.object(e2e, "_secure_desktop_presentations", side_effect=RuntimeError("no new frames")):
            with self.assertRaisesRegex(RuntimeError, "no new frames"):
                e2e._exercise_service_sas(host, viewer, "h264")
        self.assertIn("SendWait('{ESC}')", escape.call_args.args[1])
        self.assertEqual(probe.call_count, 4)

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

    def test_anchor_skips_diagnostic_strip_and_stdin_uses_readline(self):
        self.assertIn("ReadLine()", ops.STDIN_RUNNER_COMMAND)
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
