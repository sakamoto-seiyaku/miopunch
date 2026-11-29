#!/usr/bin/env python3
"""Qualify the delayed text relay in two independent Windows sessions.

SSH carries control and private admission files, never clipboard business data.
Existing native pins are reused. The Windows task is on-demand, least-privilege,
and uses the current user's interactive token; the host checks the input desktop.
"""
import argparse
import base64
import hashlib
import json
import shutil
from pathlib import Path
import subprocess
import time
import uuid

from check_clipboard import Runner, verify_delayed_windows
from check_native_client import ps, quote


def sha(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


class WindowsHost:
    def __init__(self, runner, label, action, invitation=None):
        self.runner, self.label = runner, label
        self.local = label == "main"
        self.binary, self.sha = runner.pins[label]
        self.direct = self.local and runner.main_stage is not None
        self.mail_sequence = 0
        self.ready = False
        self.process = None
        self.remote_owned = False
        self.closed = False
        self.task_terminal = False
        runner.hosts.append(self)
        if self.direct:
            self.local_root = runner.main_stage
            self.remote_root = subprocess.check_output(
                ["rtk", "proxy", "wslpath", "-w", str(self.local_root)], text=True
            ).strip().replace("\\", "/")
            self.runtime = self.remote_root + "/runtime"
            self.load_ready()
            return

        directory = self.remote("[IO.Path]::GetTempPath().Replace([char]92,[char]47).TrimEnd('/')").strip()
        self.remote_root = directory + "/miocube-clipboard-" + uuid.uuid4().hex
        self.runtime = self.remote_root + "/runtime"
        source = Path(__file__).resolve().parent
        for name in ["windows_clipboard_host.ps1", "windows_clipboard_atomic.cs"]:
            runner.freeze_source(source / name)
        self.remote("$ErrorActionPreference='Stop'; if(Test-Path -LiteralPath " + quote(self.remote_root)
                    + "){throw 'fresh root collision'}; if((Get-FileHash -LiteralPath "
                    + quote(self.binary) + " -Algorithm SHA256).Hash.ToLowerInvariant() -ne "
                    + quote(self.sha) + "){throw 'SDK pin mismatch'}; "
                    + "New-Item -ItemType Directory -Path " + quote(self.remote_root) + " | Out-Null")
        self.remote_owned = True
        if self.local:
            self.local_root = Path(subprocess.check_output(
                ["rtk", "proxy", "wslpath", "-u", self.remote_root], text=True).strip())
        files = [(source / "windows_clipboard_host.ps1", "windows_clipboard_host.ps1"),
                 (source / "windows_clipboard_atomic.cs", "windows_clipboard_atomic.cs")]
        if runner.configuration is not None:
            files.append((runner.configuration, "resources.json"))
        if invitation is not None:
            files.append((invitation, "invitation.json"))
        for path, name in files:
            if self.local:
                shutil.copyfile(path, self.local_root / name)
            else:
                subprocess.run(["rtk", "proxy", "scp", "-q", "-o", "BatchMode=yes", str(path),
                                "laptop:" + self.remote_root + "/" + name], check=True, timeout=30)
            self.remote("if((Get-FileHash -LiteralPath " + quote(self.remote_root + "/" + name)
                        + " -Algorithm SHA256).Hash.ToLowerInvariant() -ne " + quote(sha(path))
                        + "){throw 'deployed source mismatch'}")
        # Compile and parse with actual Windows PowerShell before any clipboard use.
        preflight = self.remote("$ErrorActionPreference='Stop'; $t=$null; $e=$null; "
            "[void][Management.Automation.Language.Parser]::ParseFile(" + quote(self.remote_root + "/windows_clipboard_host.ps1")
            + ",[ref]$t,[ref]$e); if($e.Count){throw 'host syntax failure'}; Add-Type -Path "
            + quote(self.remote_root + "/windows_clipboard_atomic.cs") + "; 'WINDOWS_SOURCE_OK'")
        assert preflight.strip() == "WINDOWS_SOURCE_OK"
        runner.record(self.label, "actual_windows_source_preflight", {"passed": True})
        args = ['-NoLogo', '-NoProfile', '-STA', '-File', self.remote_root + '/windows_clipboard_host.ps1',
                '-Binary', self.binary, '-BinarySha256', self.sha,
                '-ControllerSha256', sha(source / 'windows_clipboard_host.ps1'),
                '-HelperSha256', sha(source / 'windows_clipboard_atomic.cs'),
                '-RunDirectory', self.runtime, '-Action', action]
        if runner.configuration is not None:
            args.extend(['-Resources', self.remote_root + '/resources.json'])
        if invitation is not None:
            args.extend(['-Invitation', self.remote_root + '/invitation.json'])
        arguments = ' '.join('"' + item + '"' for item in args)
        self.task_name = 'miopunch-m117-' + uuid.uuid4().hex
        task = """$ErrorActionPreference='Stop'
$scheduler=New-Object -ComObject Schedule.Service
$scheduler.Connect()
$folder=$scheduler.GetFolder('\\')
$definition=$scheduler.NewTask(0)
$definition.Principal.UserId=[Security.Principal.WindowsIdentity]::GetCurrent().Name
$definition.Principal.LogonType=3
$definition.Principal.RunLevel=0
$definition.Settings.Enabled=$true
$definition.Settings.AllowDemandStart=$true
$definition.Settings.DisallowStartIfOnBatteries=$false
$definition.Settings.StopIfGoingOnBatteries=$false
$definition.Settings.ExecutionTimeLimit='PT0S'
$action=$definition.Actions.Create(0)
$action.Path=$env:SystemRoot+'\\System32\\WindowsPowerShell\\v1.0\\powershell.exe'
$action.Arguments=ARGUMENTS
$task=$folder.RegisterTaskDefinition(NAME,$definition,2,$null,$null,3,$null)
$instance=$task.Run($null)
$guid=$instance.InstanceGuid
@{event='started';instance=$guid;interactiveToken=$true;runLevel=0}|ConvertTo-Json -Compress
$clock=[Diagnostics.Stopwatch]::StartNew()
while($clock.Elapsed.TotalSeconds -lt 1320) {
  try { $instance.Refresh() } catch {
    $cause=$_.Exception
    while($null -ne $cause.InnerException){$cause=$cause.InnerException}
    if ($cause.HResult -ne -2147216629) { throw }
    break
  }
  if($instance.State -notin @(2,4)){break}
  Start-Sleep -Milliseconds 200
}
# IRunningTask.Refresh throws SCHED_E_TASK_NOT_RUNNING after natural exit.
# A fresh registration with one explicit Run has no unrelated instances.
if($task.GetInstances(0).Count -ne 0){throw 'original_task_not_terminal_retained'}
$result=$task.LastTaskResult
$folder.DeleteTask(NAME,0)
@{event='terminal';instance=$guid;exit=$result;registrationRemoved=$true}|ConvertTo-Json -Compress
if($result -ne 0){exit 1}
""".replace('ARGUMENTS', quote(arguments)).replace('NAME', quote(self.task_name))
        (runner.output / (self.label + "-task-controller.ps1")).write_text(task)
        self.out = (runner.output / (self.label + "-task.stdout")).open("w")
        self.err = (runner.output / (self.label + "-task.stderr")).open("w")
        self.process = subprocess.Popen(self.shell(task), stdout=self.out, stderr=self.err)
        self.load_ready()
        if invitation is not None:
            self.remote("Copy-Item -LiteralPath " + quote(self.remote_root + "/invitation.json")
                        + " -Destination " + quote(self.runtime + "/invitation.json"))

    def load_ready(self):
        ready = self.wait_json(self.runtime + "/ready.json", 100)
        assert ready["interactive"] and ready["clipboardMarkerOnly"] and ready["ownsFreshState"]
        self.run_id = ready["runId"]
        self.node, self.address = ready["ready"]["status"]["node"], ready["ready"]["address"]
        self.ready = True
        self.runner.record(self.label, "interactive_ready", ready)

    def local_path(self, path):
        return self.local_root / path.removeprefix(self.remote_root).lstrip("/")

    def shell(self, script):
        if not self.local:
            return ["rtk", "proxy", *ps(script)]
        script = "$ProgressPreference='SilentlyContinue'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new(); " + script
        encoded = base64.b64encode(script.encode("utf-16le")).decode()
        return ["rtk", "proxy", "powershell.exe",
                "-NoLogo", "-NoProfile", "-NonInteractive", "-EncodedCommand", encoded]

    def remote(self, script):
        result = subprocess.run(self.shell("$ErrorActionPreference='Stop'; " + script), capture_output=True, text=True, timeout=30)
        assert result.returncode == 0, "remote control failed: " + result.stderr[:400]
        return result.stdout

    def get_json(self, path):
        if self.local:
            location = self.local_path(path)
            return json.loads(location.read_text(encoding="utf-8")) if location.is_file() else None
        value = self.remote("if(Test-Path -LiteralPath " + quote(path)
                            + "){[IO.File]::ReadAllText(" + quote(path) + ")}")
        return json.loads(value) if value.strip() else None

    def wait_json(self, path, seconds):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            value = self.get_json(path)
            if value is not None:
                return value
            final_path = self.runtime + ".result.json"
            if (self.direct and path != final_path and self.local_path(final_path).is_file()
                    or self.process is not None and self.process.poll() is not None):
                final = self.get_json(final_path)
                self.runner.record(self.label, "early_final", final)
                raise AssertionError("interactive task ended before response")
            time.sleep(.2)
        raise TimeoutError("owned Windows response timeout")

    def send(self, operation, **fields):
        self.mail_sequence += 1
        request = dict(id=self.mail_sequence, op=operation, **fields)
        path = self.runtime + '/requests/%06d.json' % self.mail_sequence
        if self.local:
            destination = self.local_path(path)
            temporary = destination.with_suffix(".pending")
            temporary.write_text(json.dumps(request), encoding="utf-8")
            temporary.rename(destination)
        else:
            encoded = base64.b64encode(json.dumps(request).encode()).decode()
            self.remote("[IO.File]::WriteAllBytes(" + quote(path + '.pending')
                        + ",[Convert]::FromBase64String(" + quote(encoded) + ")); "
                        + "Move-Item -LiteralPath " + quote(path + '.pending') + " -Destination " + quote(path))
        if operation == "finish":
            return
        value = self.wait_json(self.runtime + '/responses/%06d.json' % self.mail_sequence, 100)
        assert value["id"] == self.mail_sequence and value["ok"]
        return value["result"]

    def call(self, operation, ok=True, **fields):
        self.runner.sequence += 1
        value = self.send("sdk", expectedSdkOk=ok, command=dict(id=self.runner.sequence, op=operation, **fields))
        self.runner.record(self.label, operation, value)
        assert value["ok"] is ok
        return value.get("result")

    def read_owned_file(self, path):
        if self.local:
            return self.local_path(path).read_bytes()
        result = self.remote("[Convert]::ToBase64String([IO.File]::ReadAllBytes(" + quote(path) + "))")
        return base64.b64decode(result.strip(), validate=True)

    def write_owned_file(self, path, contents):
        if self.local:
            self.local_path(path).write_bytes(contents)
        else:
            encoded = base64.b64encode(contents).decode()
            self.remote("[IO.File]::WriteAllBytes(" + quote(path)
                        + ",[Convert]::FromBase64String(" + quote(encoded) + "))")

    def export_invitation(self, action, **fields):
        remote = self.runtime + "/issued-invitation.json"
        self.call(action, path=remote, **fields)
        output = self.runner.private / "invitation.json"
        output.write_bytes(self.read_owned_file(remote))
        return output

    def close_direct(self):
        final_path = self.runtime + ".result.json"
        if self.ready and self.get_json(final_path) is None:
            self.send("finish")
        final = self.wait_json(final_path, 45)
        (self.runner.output / "main-final.json").write_text(json.dumps(final, indent=2))
        self.task_terminal = final["allOwnedProcessesTerminal"] and final["privateStateRemoved"]
        self.closed = True
        passed = self.task_terminal and final["status"] == "pass"
        self.cleanup_result = {"host": self.label, "terminal": self.terminal(),
                               "errors": [] if passed else ["interactive_host_failed"], "final": final}
        if not passed:
            raise RuntimeError("direct Windows host or its cleanup failed")
        return self.cleanup_result

    def close(self):
        if self.closed:
            return self.cleanup_result
        if self.direct:
            return self.close_direct()
        failures = []
        final = None
        if self.process is not None:
            try:
                if self.process.poll() is None and self.ready:
                    self.send("finish")
            except Exception as failure:
                failures.append(type(failure).__name__)
            try:
                self.process.wait(timeout=1350)
                self.out.close()
                self.err.close()
                final = self.get_json(self.runtime + ".result.json")
                (self.runner.output / (self.label + "-final.json")).write_text(json.dumps(final, indent=2))
                rows = [json.loads(line) for line in (self.runner.output / (self.label + "-task.stdout")).read_text().splitlines() if line]
                assert len(rows) == 2 and rows[0]["instance"] == rows[1]["instance"]
                assert rows[1]["event"] == "terminal" and rows[1]["registrationRemoved"]
                self.task_terminal = True
                assert final and final["allOwnedProcessesTerminal"] and final["privateStateRemoved"]
                if self.ready:
                    assert final["runId"] == self.run_id
                assert final["status"] == "pass" and self.process.returncode == 0
            except Exception as failure:
                failures.append(type(failure).__name__)
        if self.remote_owned and self.terminal() and (self.process is None or
                (final and final.get("allOwnedProcessesTerminal") and final.get("privateStateRemoved"))):
            try:
                self.remote("Remove-Item -LiteralPath " + quote(self.remote_root) + " -Recurse")
            except Exception as failure:
                failures.append(type(failure).__name__)
        self.closed = True
        self.cleanup_result = {"host": self.label, "terminal": self.terminal(), "errors": failures, "final": final}
        if failures:
            raise RuntimeError("interactive Windows cleanup or task failed")
        return self.cleanup_result

    def terminal(self):
        if self.direct:
            return self.task_terminal
        return self.process is None or (self.process.poll() is not None and self.task_terminal)


class PlatformRunner(Runner):
    def __init__(self, args):
        super().__init__(args)
        self.configuration = args.resources.resolve(strict=True) if args.resources else None
        self.main_stage = args.main_stage.resolve(strict=True) if args.main_stage else None
        self.pins = {
            "main": (args.main_sdk, args.windows_sha),
            "laptop": (args.laptop_sdk, args.windows_sha),
        }

    def scenario(self):
        source = WindowsHost(self, "main", "create")
        invitation = source.export_invitation("issue_precode", seconds=3600, max_uses=1)
        target = WindowsHost(self, "laptop", "join", invitation)
        assert target.call("request", path=target.runtime + "/invitation.json")["stage"] == "Complete"
        verify_delayed_windows(self, source, target)


def windows_arguments(parser):
    parser.add_argument("--main-sdk", required=True, help="absolute path of the Windows miopunch-client.exe on MAIN")
    parser.add_argument("--main-stage", type=Path, help="owned folder of the directly launched MAIN controller")
    parser.add_argument("--laptop-sdk", required=True, help="absolute path of the same miopunch-client.exe on LAPTOP")
    parser.add_argument("--windows-sha", required=True)
    parser.add_argument("--resources", type=Path, help="shared owned relay configuration for the Windows nodes")
    parser.add_argument("--output", type=Path, required=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    windows_arguments(parser)
    PlatformRunner(parser.parse_args()).run()


if __name__ == "__main__":
    main()
