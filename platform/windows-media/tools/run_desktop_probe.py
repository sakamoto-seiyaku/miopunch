#!/usr/bin/env python3
"""Run the selected media candidate on LAPTOP's exclusively held test desktop."""

import argparse
import base64
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys
import uuid
import zipfile

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "scripts"))
from windows_interactive import OPTIONS, quote


def ssh(script, timeout=120):
    encoded = base64.b64encode(script.encode("utf-16le")).decode()
    return subprocess.run(["rtk", "proxy", "ssh", *OPTIONS, "laptop", "powershell.exe",
        "-NoLogo", "-NoProfile", "-NonInteractive", "-EncodedCommand", encoded],
        capture_output=True, text=True, timeout=timeout)


def run_task(output, remote, controller_digest):
    name = "miocube-media-" + uuid.uuid4().hex
    arguments = '-NoLogo -NoProfile -STA -WindowStyle Hidden -File "' + remote + '/controller.ps1" -Root "' + remote + '"'
    body = r'''$ErrorActionPreference='Stop'
$ProgressPreference='SilentlyContinue'
if((Get-FileHash -LiteralPath CONTROLLER -Algorithm SHA256).Hash.ToLowerInvariant() -ne DIGEST){throw 'controller transfer integrity failed'}
$scheduler=New-Object -ComObject Schedule.Service
$scheduler.Connect()
$folder=$scheduler.GetFolder('\')
$definition=$scheduler.NewTask(0)
$definition.Principal.UserId=[Security.Principal.WindowsIdentity]::GetCurrent().Name
$definition.Principal.LogonType=3
$definition.Principal.RunLevel=0
$definition.Settings.DisallowStartIfOnBatteries=$false
$definition.Settings.StopIfGoingOnBatteries=$false
$definition.Settings.ExecutionTimeLimit='PT0S'
$action=$definition.Actions.Create(0)
$action.Path=Join-Path $env:WINDIR 'System32\WindowsPowerShell\v1.0\powershell.exe'
$action.Arguments=ARGUMENTS
$task=$folder.RegisterTaskDefinition(NAME,$definition,2,$null,$null,3,$null)
$instance=$task.Run($null)
$guid=$instance.InstanceGuid
@{event='started';instance=$guid;name=NAME;interactiveToken=$true;runLevel=0}|ConvertTo-Json -Compress
$clock=[Diagnostics.Stopwatch]::StartNew()
while($clock.Elapsed.TotalSeconds -lt 180){
 try{$instance.Refresh()}catch{
  $cause=$_.Exception
  while($null -ne $cause.InnerException){$cause=$cause.InnerException}
  if($cause.HResult -ne -2147216629){throw}
  break
 }
 if($instance.State -notin @(2,4)){break}
 Start-Sleep -Milliseconds 200
}
if($task.GetInstances(0).Count -ne 0){throw 'original_task_not_terminal_retained'}
$result=$task.LastTaskResult
$folder.DeleteTask(NAME,0)
@{event='terminal';instance=$guid;name=NAME;exit=$result;registrationRemoved=$true}|ConvertTo-Json -Compress
'''
    body = body.replace("CONTROLLER", quote(remote + "/controller.ps1")).replace("DIGEST", quote(controller_digest))
    body = body.replace("ARGUMENTS", quote(arguments)).replace("NAME", quote(name))
    (output / "task-controller.ps1").write_text(body)
    result = ssh(body, timeout=200)
    (output / "task.stdout").write_text(result.stdout)
    (output / "task.stderr").write_text(result.stderr)
    result.check_returncode()
    events = [json.loads(line) for line in result.stdout.splitlines() if line.startswith("{")]
    started = next((event for event in events if event["event"] == "started"), None)
    terminal = next((event for event in events if event["event"] == "terminal"), None)
    if not started or not terminal or started["instance"] != terminal["instance"] or not terminal["registrationRemoved"]:
        raise RuntimeError("owned interactive task did not return its terminal receipt")
    record = {"transport_exit": result.returncode, "task": name, "started": started, "terminal": terminal}
    (output / "task-result.json").write_text(json.dumps(record, indent=2) + "\n")
    return record


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--probe", type=Path, required=True)
    parser.add_argument("--runtime", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if not args.probe.is_file() or not (args.runtime / "miocube_ffmpeg_bridge.dll").is_file():
        parser.error("a real selected probe and compiled runtime are required")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    controller = Path(__file__).with_name("desktop_probe_controller.ps1")
    (output / "executed-controller.ps1").write_bytes(controller.read_bytes())
    identity = "miocube-desktop-codec-" + uuid.uuid4().hex
    setup = ssh("$ErrorActionPreference='Stop'; $p=Join-Path $env:TEMP " + quote(identity)
        + "; New-Item -ItemType Directory -Path $p -ErrorAction Stop | Out-Null; "
        + "@{root=$p;"
        + "explorer=@(Get-Process explorer -ErrorAction SilentlyContinue|Select-Object Id,SessionId);"
        + "logonui=@(Get-Process LogonUI -ErrorAction SilentlyContinue|Select-Object Id,SessionId)}|ConvertTo-Json -Depth 4 -Compress")
    (output / "setup.stdout").write_text(setup.stdout)
    (output / "setup.stderr").write_text(setup.stderr)
    setup.check_returncode()
    prepared = json.loads(setup.stdout)
    if prepared["logonui"] or not any(row["SessionId"] == 1 for row in prepared["explorer"]):
        raise RuntimeError("LAPTOP no longer has the approved unlocked interactive session")
    remote = prepared["root"]
    archive = output / "candidate.zip"
    with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED, compresslevel=6) as contents:
        contents.write(args.probe, "desktop_codec_probe.exe")
        contents.write(controller, "controller.ps1")
        for name in ("windows_stream_fixture.ps1", "windows_stream_fixture.cs"):
            contents.write(ROOT / "scripts" / name, name)
            (output / name).write_bytes((ROOT / "scripts" / name).read_bytes())
        for path in sorted(args.runtime.iterdir()):
            if path.is_file():
                contents.write(path, "runtime/" + path.name)
    # These hashes satisfy the existing interactive controller's transfer-
    # integrity contract, rather than adding a second reading/checksum layer.
    with archive.open("rb") as source:
        archive_digest = hashlib.file_digest(source, "sha256").hexdigest()
    controller_digest = hashlib.sha256(controller.read_bytes()).hexdigest()
    transfer = subprocess.run(["rtk", "proxy", "scp", *OPTIONS, str(archive),
        "laptop:" + remote + "/candidate.zip"], capture_output=True, text=True)
    (output / "upload.stdout").write_text(transfer.stdout)
    (output / "upload.stderr").write_text(transfer.stderr)
    transfer.check_returncode()
    expanded = ssh("$ErrorActionPreference='Stop'; $root=" + quote(remote)
        + "; $archive=Join-Path $root 'candidate.zip'; "
        + "if((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant() -ne "
        + quote(archive_digest) + "){throw 'candidate transfer integrity failed'}; "
        + "Expand-Archive -LiteralPath $archive -DestinationPath $root; "
        + "$tokens=$null; $errors=$null; $null=[Management.Automation.Language.Parser]::ParseFile((Join-Path $root 'controller.ps1'),[ref]$tokens,[ref]$errors); "
        + "if($errors.Count -ne 0){throw (($errors|ForEach-Object {$_.Message}) -join '; ')}; 'expanded_and_parsed'")
    (output / "expand.stdout").write_text(expanded.stdout)
    (output / "expand.stderr").write_text(expanded.stderr)
    expanded.check_returncode()
    (output / "run.json").write_text(json.dumps({"host": "laptop", "remoteDirectory": remote,
        "probe": str(args.probe.resolve()), "runtime": str(args.runtime.resolve()),
        "candidateArchiveSHA256": archive_digest, "scene": "exclusive owned WPF MioCube stream test",
        "controllerSHA256": controller_digest}, indent=2) + "\n")
    task = run_task(output, remote, controller_digest)
    destination = output / "remote"
    destination.mkdir()
    inventory = ssh("$ErrorActionPreference='Stop'; @{names=@(Get-ChildItem -LiteralPath "
        + quote(remote) + " | Where-Object {$_.Name -match '^(result\\.json|fixture\\.(stdout|stderr|jsonl)|"
        + "(av1|h264|hevc)(\\.(stdout|stderr))?)$'} | ForEach-Object {$_.Name})}|ConvertTo-Json -Compress")
    (output / "inventory.stdout").write_text(inventory.stdout)
    (output / "inventory.stderr").write_text(inventory.stderr)
    inventory.check_returncode()
    names = json.loads(inventory.stdout)["names"]
    allowed = re.compile(r"^(result\.json|fixture\.(stdout|stderr|jsonl)|(av1|h264|hevc)(\.(stdout|stderr))?)$")
    if not names or any(not allowed.fullmatch(name) for name in names) or "result.json" not in names:
        raise RuntimeError("invalid owned evidence inventory")
    prefix = "laptop:" + remote.replace("\\", "/") + "/"
    fetch = subprocess.run(["rtk", "proxy", "scp", *OPTIONS, "-r",
        *[prefix + name for name in names], str(destination)],
        capture_output=True, text=True)
    (output / "fetch.stdout").write_text(fetch.stdout)
    (output / "fetch.stderr").write_text(fetch.stderr)
    fetch.check_returncode()
    result_path = destination / "result.json"
    record = json.loads(result_path.read_text(encoding="utf-8-sig"))
    print(json.dumps({"task": task, "result": record}, indent=2))
    # Preserve a failed candidate's owned directory for diagnosis. A successful
    # run has already returned all evidence before removing its temporary files.
    if record.get("status") == "pass" and fetch.returncode == 0:
        cleanup = ssh("$ErrorActionPreference='Stop'; Remove-Item -LiteralPath " + quote(remote)
                      + " -Recurse -Force; 'owned_directory_removed'")
        (output / "cleanup.stdout").write_text(cleanup.stdout)
        (output / "cleanup.stderr").write_text(cleanup.stderr)
        cleanup.check_returncode()
    return 0 if record.get("status") == "pass" and fetch.returncode == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
