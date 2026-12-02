"""Headless LAPTOP-only AMF/D3D11 diagnostic; needs no installation or GUI task.

Run with: rtk proxy python3 scripts/windows_media_hardware_probe.py OUTPUT_DIRECTORY [--1080p]
Only self-generated frames are encoded and decoded; the desktop is never read.
"""
import argparse
import base64
import json
from pathlib import Path
import subprocess
import sys
import uuid

from windows_interactive import OPTIONS, quote


def ssh(script):
    encoded = base64.b64encode(script.encode("utf-16le")).decode()
    return subprocess.run(
        ["rtk", "proxy", "ssh", *OPTIONS, "laptop", "powershell.exe",
         "-NoLogo", "-NoProfile", "-NonInteractive", "-EncodedCommand", encoded],
        capture_output=True, text=True, timeout=100,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--1080p", action="store_true", dest="hd", help="use 1920×1080 with a 60 FPS encoder setting")
    args = parser.parse_args()
    output = args.output
    output.mkdir(parents=True, exist_ok=True)
    identity = "miocube-hardware-probe-" + uuid.uuid4().hex
    setup = ssh("$ErrorActionPreference='Stop'; $p=Join-Path $env:TEMP " + quote(identity)
                + "; New-Item -ItemType Directory -Path $p -ErrorAction Stop | Out-Null; $p")
    (output / "setup.stdout").write_text(setup.stdout)
    (output / "setup.stderr").write_text(setup.stderr)
    setup.check_returncode()
    remote = setup.stdout.strip()
    source = Path(__file__).with_suffix(".cs")
    transfer = subprocess.run(["rtk", "proxy", "scp", *OPTIONS, str(source),
                               "laptop:" + remote + "/probe.cs"], capture_output=True, text=True)
    (output / "scp.stdout").write_text(transfer.stdout)
    (output / "scp.stderr").write_text(transfer.stderr)
    transfer.check_returncode()
    hd = "$true" if args.hd else "$false"
    body = ("$ErrorActionPreference='Stop'; $ProgressPreference='SilentlyContinue'; "
            "$root=" + quote(remote) + "; $env:TEMP=$root; $env:TMP=$root; Set-Location -LiteralPath $root; "
            "Add-Type -Path (Join-Path $root 'probe.cs'); "
            f"[MioCubeHardwareProbe]::Run($root, {hd}) | ConvertTo-Json -Depth 12 | "
            "Set-Content -LiteralPath (Join-Path $root 'result.json') -Encoding UTF8; "
            "Get-Content -LiteralPath (Join-Path $root 'result.json') -Raw")
    (output / "invocation.ps1").write_text(body + "\n")
    (output / "run.json").write_text(json.dumps({"host": "laptop", "remoteDirectory": remote,
        "source": str(source), "desktopCaptured": False, "decoderFramesSubmittedPerCodec": 4,
        "frameSize": [1920, 1080] if args.hd else [256, 256], "targetFps": 60 if args.hd else 30,
        "decoderBackend": "AMF hardware decoder on selected D3D11 device"}, indent=2) + "\n")
    result = ssh(body)
    (output / "probe.stdout").write_text(result.stdout)
    (output / "probe.stderr").write_text(result.stderr)
    print(result.stdout)
    print(result.stderr, file=sys.stderr)
    if result.returncode == 0:
        destination = output / "remote"
        destination.mkdir(exist_ok=True)
        remote_prefix = "laptop:" + remote.replace("\\", "/") + "/"
        fetch = subprocess.run(["rtk", "proxy", "scp", *OPTIONS,
                                remote_prefix + "result.json", str(destination)],
                               capture_output=True, text=True)
        (output / "fetch.stdout").write_text(fetch.stdout)
        (output / "fetch.stderr").write_text(fetch.stderr)
        fetch.check_returncode()
        record = json.loads((destination / "result.json").read_text(encoding="utf-8-sig"))
        samples = [entry["sample"] for entry in record.get("encode", []) if "sample" in entry]
        assert set(samples) <= {"av1.bin", "hevc.bin", "h264.bin"}
        if samples:
            fetch = subprocess.run(["rtk", "proxy", "scp", *OPTIONS,
                                    *[remote_prefix + name for name in samples], str(destination)],
                                   capture_output=True, text=True)
            (output / "sample-fetch.stdout").write_text(fetch.stdout)
            (output / "sample-fetch.stderr").write_text(fetch.stderr)
            fetch.check_returncode()
        # Delete only the unique directory created by this invocation, after evidence retrieval.
        cleanup = ssh("$ErrorActionPreference='Stop'; Remove-Item -LiteralPath " + quote(remote)
                      + " -Recurse -Force; 'owned_directory_removed'")
        (output / "cleanup.stdout").write_text(cleanup.stdout)
        (output / "cleanup.stderr").write_text(cleanup.stderr)
        cleanup.check_returncode()
        passed = (len(record.get("encode", [])) == 3
                  and all(entry.get("hardwareEncodeProducedPackets")
                          and entry.get("decodeSelfTest", {}).get("hardwareDecodedFrames")
                          for entry in record.get("encode", []))
                  and len(record.get("decode", [])) == 3
                  and all(entry.get("decoderCreated") for entry in record.get("decode", [])))
        return 0 if passed else 1
    else:
        print("Probe failed; owned diagnostic directory retained: " + remote, file=sys.stderr)
    return result.returncode


if __name__ == "__main__":
    sys.exit(main())
