"""Package the built arm64 Rust app with the NSH v0.6.1 Android runtime."""
import argparse
from pathlib import Path
import subprocess
import zipfile

parser = argparse.ArgumentParser()
parser.add_argument("output", type=Path)
parser.add_argument("--lib", type=Path, required=True)
parser.add_argument("--nsh-dex", type=Path, required=True)
parser.add_argument("--android-jar", type=Path, required=True)
parser.add_argument("--zipalign", type=Path, required=True)
parser.add_argument("--aapt2", type=Path, required=True)
parser.add_argument("--build-tools", type=Path, required=True)
parser.add_argument("--keystore", type=Path, required=True)
args = parser.parse_args()
source = Path(__file__).resolve().parent
out = args.output.resolve()
out.mkdir(parents=True, exist_ok=True)
classes = out / "classes"
dex = out / "dex"
classes.mkdir(exist_ok=True)
dex.mkdir(exist_ok=True)

def run(*argv):
    subprocess.run(["rtk", "proxy", *map(str, argv)], check=True)

base = out / "base.apk"
native = out / "libnsh.so"
unsigned = out / "unsigned.apk"
aligned = out / "aligned.apk"
apk = out / "MioCube-Onboarding.apk"
run(args.aapt2, "link", "-o", base, "--manifest", source / "AndroidManifest.xml",
    "-I", args.android_jar, "--min-sdk-version", "26", "--target-sdk-version", "35",
    "--version-code", "1", "--version-name", "0.1")
run("javac", "--release", "8", "-cp", args.android_jar, "-d", classes, *sorted(source.glob("*.java")))
run("java", "-cp", args.build_tools / "lib/d8.jar", "com.android.tools.r8.D8",
    "--min-api", "26", "--lib", args.android_jar, "--output", dex,
    *sorted(classes.rglob("*.class")))
run("llvm-strip", "--strip-debug", "-o", native, args.lib)
with zipfile.ZipFile(base) as original, zipfile.ZipFile(unsigned, "w") as package:
    for entry in original.infolist():
        package.writestr(entry, original.read(entry))
    package.write(args.nsh_dex, "classes.dex", zipfile.ZIP_DEFLATED)
    package.write(dex / "classes.dex", "classes2.dex", zipfile.ZIP_DEFLATED)
    package.write(native, "lib/arm64-v8a/libnsh.so", zipfile.ZIP_STORED)
run(args.zipalign, "-p", "-f", "4", unsigned, aligned)
signer = args.build_tools / "lib/apksigner.jar"
run("java", "-jar", signer, "sign", "--ks", args.keystore, "--ks-pass", "pass:android",
    "--key-pass", "pass:android", "--ks-key-alias", "androiddebugkey", "--out", apk, aligned)
run("java", "-jar", signer, "verify", apk)
print(apk)
