#!/usr/bin/env python3
"""Prepare the fixed official Wintun runtime for Windows packages."""

import argparse
from contextlib import contextmanager
import os
import shutil
import tempfile
import uuid
import hashlib
import json
from pathlib import Path
import urllib.request
import zipfile

ROOT = Path(__file__).resolve().parents[1]
WINTUN_VERSION = "0.14.1"
WINTUN_URL = "https://www.wintun.net/builds/wintun-0.14.1.zip"
WINTUN_ZIP_SHA256 = "07c256185d6ee3652e09fa55c0b673e2624b565e02c4b9091c79ca7d2f24ef51"
WINTUN_DLL_MEMBER = "wintun/bin/amd64/wintun.dll"
WINTUN_DLL_SHA256 = "e5da8447dc2c320edc0fc52fa01885c103de8c118481f683643cacc3220dafce"
WINTUN_LICENSE_MEMBER = "wintun/LICENSE.txt"
WINTUN_LICENSE_SHA256 = "183adac21e7d96c508c8fd34d394b7b6708bc81564ad1bad61ab66143a008cd2"

# Official license from the verified 0.14.1 archive. Keeping it here permits
# offline recovery when only the already-verified staged DLL remains.
WINTUN_LICENSE = """Prebuilt Binaries License
-------------------------

1. DEFINITIONS. "Software" means the precise contents of the "wintun.dll"
   files that are included in the .zip file that contains this document as
   downloaded from wintun.net/builds.

2. LICENSE GRANT. WireGuard LLC grants to you a non-exclusive and
   non-transferable right to use Software for lawful purposes under certain
   obligations and limited rights as set forth in this agreement.

3. RESTRICTIONS. Software is owned and copyrighted by WireGuard LLC. It is
   licensed, not sold. Title to Software and all associated intellectual
   property rights are retained by WireGuard. You must not:
   a. reverse engineer, decompile, disassemble, extract from, or otherwise
      modify the Software;
   b. modify or create derivative work based upon Software in whole or in
      parts, except insofar as only the API interfaces of the "wintun.h" file
      distributed alongside the Software (the "Permitted API") are used;
   c. remove any proprietary notices, labels, or copyrights from the Software;
   d. resell, redistribute, lease, rent, transfer, sublicense, or otherwise
      transfer rights of the Software without the prior written consent of
      WireGuard LLC, except insofar as the Software is distributed alongside
      other software that uses the Software only via the Permitted API;
   e. use the name of WireGuard LLC, the WireGuard project, the Wintun
      project, or the names of its contributors to endorse or promote products
      derived from the Software without specific prior written consent.

4. LIMITED WARRANTY. THE SOFTWARE IS PROVIDED "AS IS" AND WITHOUT WARRANTY OF
   ANY KIND. WIREGUARD LLC HEREBY EXCLUDES AND DISCLAIMS ALL IMPLIED OR
   STATUTORY WARRANTIES, INCLUDING ANY WARRANTIES OF MERCHANTABILITY, FITNESS
   FOR A PARTICULAR PURPOSE, QUALITY, NON-INFRINGEMENT, TITLE, RESULTS,
   EFFORTS, OR QUIET ENJOYMENT. THERE IS NO WARRANTY THAT THE PRODUCT WILL BE
   ERROR-FREE OR WILL FUNCTION WITHOUT INTERRUPTION. YOU ASSUME THE ENTIRE
   RISK FOR THE RESULTS OBTAINED USING THE PRODUCT. TO THE EXTENT THAT
   WIREGUARD LLC MAY NOT DISCLAIM ANY WARRANTY AS A MATTER OF APPLICABLE LAW,
   THE SCOPE AND DURATION OF SUCH WARRANTY WILL BE THE MINIMUM PERMITTED UNDER
   SUCH LAW. ALL EXPRESS OR IMPLIED CONDITIONS, REPRESENTATIONS AND
   WARRANTIES, INCLUDING ANY IMPLIED WARRANTY OF MERCHANTABILITY, FITNESS FOR
   A PARTICULAR PURPOSE OR NON-INFRINGEMENT ARE DISCLAIMED, EXCEPT TO THE
   EXTENT THAT THESE DISCLAIMERS ARE HELD TO BE LEGALLY INVALID.

5. LIMITATION OF LIABILITY. To the extent not prohibited by law, in no event
   WireGuard LLC or any third-party-developer will be liable for any lost
   revenue, profit or data or for special, indirect, consequential, incidental
   or punitive damages, however caused regardless of the theory of liability,
   arising out of or related to the use of or inability to use Software, even
   if WireGuard LLC has been advised of the possibility of such damages.
   Solely you are responsible for determining the appropriateness of using
   Software and accept full responsibility for all risks associated with its
   exercise of rights under this agreement, including but not limited to the
   risks and costs of program errors, compliance with applicable laws, damage
   to or loss of data, programs or equipment, and unavailability or
   interruption of operations. The foregoing limitations will apply even if
   the above stated warranty fails of its essential purpose. You acknowledge,
   that it is in the nature of software that software is complex and not
   completely free of errors. In no event shall WireGuard LLC or any
   third-party-developer be liable to you under any theory for any damages
   suffered by you or any user of Software or for any special, incidental,
   indirect, consequential or similar damages (including without limitation
   damages for loss of business profits, business interruption, loss of
   business information or any other pecuniary loss) arising out of the use or
   inability to use Software, even if WireGuard LLC has been advised of the
   possibility of such damages and regardless of the legal or quitable theory
   (contract, tort, or otherwise) upon which the claim is based.

6. TERMINATION. This agreement is affected until terminated. You may
   terminate this agreement at any time. This agreement will terminate
   immediately without notice from WireGuard LLC if you fail to comply with
   the terms and conditions of this agreement. Upon termination, you must
   delete Software and all copies of Software and cease all forms of
   distribution of Software.

7. SEVERABILITY. If any provision of this agreement is held to be
   unenforceable, this agreement will remain in effect with the provision
   omitted, unless omission would frustrate the intent of the parties, in
   which case this agreement will immediately terminate.

8. RESERVATION OF RIGHTS. All rights not expressly granted in this agreement
   are reserved by WireGuard LLC. For example, WireGuard LLC reserves the
   right at any time to cease development of Software, to alter distribution
   details, features, specifications, capabilities, functions, licensing
   terms, release dates, APIs, ABIs, general availability, or other
   characteristics of the Software.
""".replace("\n", "\r\n").encode("ascii")


def digest(data):
    return hashlib.sha256(data).hexdigest()


def runtime_dir(repo_root):
    return Path(repo_root) / ".artifacts/tools/wintun" / WINTUN_VERSION


def manifest():
    return {
        "version": WINTUN_VERSION,
        "url": WINTUN_URL,
        "archiveSHA256": WINTUN_ZIP_SHA256,
        "dll": "wintun.dll",
        "dllSHA256": WINTUN_DLL_SHA256,
        "license": "WINTUN-LICENSE.txt",
        "licenseSHA256": WINTUN_LICENSE_SHA256,
    }


def verify_wintun_runtime(repo_root):
    """Verify the staged runtime and its metadata without accessing the network."""
    runtime = runtime_dir(repo_root)
    return _verify_directory(runtime)


def _verify_directory(runtime):
    for name, expected in (("wintun.dll", WINTUN_DLL_SHA256),
                           ("WINTUN-LICENSE.txt", WINTUN_LICENSE_SHA256)):
        path = runtime / name
        if not path.is_file() or digest(path.read_bytes()) != expected:
            raise RuntimeError(f"missing or corrupt Wintun runtime file: {path}")
    try:
        value = json.loads((runtime / "manifest.json").read_text())
    except (OSError, ValueError) as error:
        raise RuntimeError(f"missing or corrupt Wintun manifest in {runtime}: {error}") from error
    if value != manifest():
        raise RuntimeError(f"Wintun manifest differs from the fixed release: {runtime}")
    return runtime


def ensure_wintun_runtime(repo_root, offline_only=False):
    """Prepare the verified runtime, reusing staged files or the cached archive."""
    runtime = runtime_dir(repo_root)
    runtime.parent.mkdir(parents=True, exist_ok=True)
    with _version_lock(runtime.with_suffix(runtime.suffix + ".lock")):
        return _prepare_locked(repo_root, runtime, offline_only)


@contextmanager
def _version_lock(path):
    # The lock file is never renamed or removed, including after a crash.
    with path.open("a+b") as lock:
        if os.name == "nt":
            import msvcrt
            import time
            lock.seek(0)
            while True:
                try:
                    msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
                    break
                except PermissionError:
                    time.sleep(0.2)
        else:
            import fcntl
            fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def _prepare_locked(repo_root, runtime, offline_only):
    try:
        return _verify_directory(runtime)
    except RuntimeError as error:
        runtime_error = str(error)
    dll_path = runtime / "wintun.dll"
    if dll_path.is_file() and digest(dll_path.read_bytes()) == WINTUN_DLL_SHA256:
        dll = dll_path.read_bytes()
        license_data = WINTUN_LICENSE
    else:
        archive = Path(repo_root) / ".artifacts/tools/downloads" / f"wintun-{WINTUN_VERSION}.zip"
        if archive.is_file() and digest(archive.read_bytes()) != WINTUN_ZIP_SHA256:
            if offline_only:
                raise RuntimeError(f"cached Wintun archive fails SHA-256 verification: {archive}")
            archive.rename(archive.with_name(f"{archive.name}.corrupt-{uuid.uuid4().hex}"))
        if not archive.is_file():
            if offline_only:
                raise RuntimeError(f"{runtime_error}; Wintun archive is not available offline: {archive}")
            archive.parent.mkdir(parents=True, exist_ok=True)
            with tempfile.TemporaryDirectory(dir=archive.parent, prefix=".wintun-download-") as work:
                partial = Path(work) / archive.name
                with partial.open("xb") as destination, urllib.request.urlopen(WINTUN_URL, timeout=120) as source:
                    shutil.copyfileobj(source, destination)
                if digest(partial.read_bytes()) != WINTUN_ZIP_SHA256:
                    raise RuntimeError("Wintun download fails publisher integrity verification")
                partial.replace(archive)
        try:
            with zipfile.ZipFile(archive) as source:
                dll = source.read(WINTUN_DLL_MEMBER)
                license_data = source.read(WINTUN_LICENSE_MEMBER)
        except (zipfile.BadZipFile, KeyError) as error:
            raise RuntimeError(f"invalid Wintun archive: {error}") from error
    if digest(dll) != WINTUN_DLL_SHA256 or digest(license_data) != WINTUN_LICENSE_SHA256:
        raise RuntimeError("Wintun runtime files fail integrity verification")
    with tempfile.TemporaryDirectory(dir=runtime.parent, prefix=".wintun-publish-") as work:
        staged = Path(work) / WINTUN_VERSION
        staged.mkdir()
        (staged / "wintun.dll").write_bytes(dll)
        (staged / "WINTUN-LICENSE.txt").write_bytes(license_data)
        (staged / "manifest.json").write_text(json.dumps(manifest(), indent=2) + "\n")
        _verify_directory(staged)
        if runtime.exists():
            runtime.rename(runtime.with_name(f"{runtime.name}.corrupt-{uuid.uuid4().hex}"))
        staged.rename(runtime)
    return runtime


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="verify staged files offline")
    parser.add_argument("--json", action="store_true", help="print the runtime manifest as JSON")
    args = parser.parse_args()
    try:
        runtime = verify_wintun_runtime(ROOT) if args.check else ensure_wintun_runtime(ROOT)
    except (OSError, RuntimeError) as error:
        parser.exit(1, f"Wintun: {error}\n")
    if args.json:
        print(json.dumps({**manifest(), "runtime": str(runtime)}, indent=2))
    else:
        print(f"Verified Wintun {WINTUN_VERSION}: {runtime}")


if __name__ == "__main__":
    main()
