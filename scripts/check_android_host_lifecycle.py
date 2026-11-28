#!/usr/bin/env python3
"""Exercise real HostService lifecycle with a controlled JNI bridge on an owned APK.

No real node, existing package, screen setting or network setting is modified.
The caller explicitly installs and removes the resulting isolated test package.
"""
import argparse
from pathlib import Path
import shutil
import subprocess
import zipfile

ROOT = Path(__file__).resolve().parents[1]
PACKAGE = "org.miopunch.host.lifecycle.verify"
ANDROID = Path("/mnt/c/Android/SDK/platforms/android-36/android.jar")
BUILD_TOOLS = Path("/mnt/c/Android/SDK/build-tools/36.1.0/lib")
AAPT2 = ROOT / "target/.miopunch-toolchains/android-apk/9.5.0-16666295/aapt2"


def build(output):
    output.mkdir(parents=True, exist_ok=False)
    classes, dex = output / "classes", output / "dex"
    classes.mkdir(); dex.mkdir()
    manifest = output / "AndroidManifest.xml"
    manifest.write_text(f'''<manifest xmlns:android="http://schemas.android.com/apk/res/android" package="{PACKAGE}" android:versionCode="1" android:versionName="1">
<uses-sdk android:minSdkVersion="26" android:targetSdkVersion="36" />
<uses-permission android:name="android.permission.FOREGROUND_SERVICE" />
<uses-permission android:name="android.permission.FOREGROUND_SERVICE_CONNECTED_DEVICE" />
<uses-permission android:name="android.permission.CHANGE_NETWORK_STATE" />
<uses-permission android:name="android.permission.POST_NOTIFICATIONS" />
<uses-permission android:name="android.permission.WAKE_LOCK" />
<application android:label="MioCube lifecycle verification" android:debuggable="true" android:allowBackup="false" android:theme="@android:style/Theme.Material.Light.NoActionBar">
<activity android:name="org.miopunch.host.VerificationActivity" android:exported="false" />
<service android:name="org.miopunch.host.HostService" android:exported="false" android:foregroundServiceType="connectedDevice" />
</application>
<instrumentation android:name="org.miopunch.host.HostServiceLifecycleProbe" android:targetPackage="{PACKAGE}" />
</manifest>''')
    source = ROOT / "platform/android/host/src/org/miopunch/host"
    commands = [
        ["javac", "--release", "8", "-classpath", ANDROID, "-d", classes,
         source / "HostService.java", source / "VerificationActivity.java", ROOT / "scripts/android/HostServiceLifecycleProbe.java"],
        ["java", "-cp", BUILD_TOOLS / "d8.jar", "com.android.tools.r8.D8", "--min-api", "26", "--lib", ANDROID,
         "--output", dex],
    ]
    for index, command in enumerate(commands):
        if index == 1: command.extend(sorted(classes.rglob("*.class")))
        subprocess.run(["rtk", "proxy", *map(str, command)], check=True)
    unsigned, aligned, apk = output / "unsigned.apk", output / "aligned.apk", output / "lifecycle.apk"
    subprocess.run(["rtk", "proxy", str(AAPT2), "link", "-I", str(ANDROID), "--manifest", str(manifest), "-o", str(unsigned)], check=True)
    with zipfile.ZipFile(unsigned, "a", compression=zipfile.ZIP_DEFLATED) as archive:
        archive.write(dex / "classes.dex", "classes.dex")
    subprocess.run(["rtk", "proxy", "zipalign", "-f", "4", str(unsigned), str(aligned)], check=True)
    key = output / "lifecycle.keystore"
    subprocess.run(["rtk", "proxy", "keytool", "-genkeypair", "-keystore", str(key), "-storepass", "android",
                    "-keypass", "android", "-alias", "lifecycle", "-keyalg", "RSA", "-keysize", "2048",
                    "-validity", "1", "-dname", "CN=Owned lifecycle fixture", "-noprompt"], check=True)
    subprocess.run(["rtk", "proxy", "java", "-jar", str(BUILD_TOOLS / "apksigner.jar"), "sign", "--ks", str(key),
                    "--ks-key-alias", "lifecycle", "--ks-pass", "pass:android", "--out", str(apk), str(aligned)], check=True)
    subprocess.run(["rtk", "proxy", "java", "-jar", str(BUILD_TOOLS / "apksigner.jar"), "verify", str(apk)], check=True)
    print(apk)


def run(adb, serial, output):
    output.mkdir(parents=True, exist_ok=True)
    result = subprocess.run(["rtk", "proxy", str(adb), "-s", serial, "shell", "am", "instrument", "-w", "-r",
                             PACKAGE + "/org.miopunch.host.HostServiceLifecycleProbe"],
                            capture_output=True, text=True, timeout=90)
    (output / "instrumentation.stdout").write_text(result.stdout)
    (output / "instrumentation.stderr").write_text(result.stderr)
    print(result.stdout)
    print(result.stderr)
    if result.returncode or "status=owned_service_lifecycle_passed" not in result.stdout:
        raise SystemExit(1)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--run", action="store_true", help="run the already installed owned fixture; never installs or replaces packages")
    parser.add_argument("--adb", type=Path, default=shutil.which("adb"))
    parser.add_argument("--serial")
    args = parser.parse_args()
    if args.run:
        if not args.adb or not args.serial: parser.error("--run needs adb and an explicit device serial")
        run(args.adb, args.serial, args.output.resolve())
    else:
        build(args.output.resolve())
