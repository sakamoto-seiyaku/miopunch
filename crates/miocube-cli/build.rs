use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let icon = manifest_dir.join("../../platform/nsh-onboarding/windows/miocube.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    assert!(
        icon.is_file(),
        "missing Windows application icon at {}; regenerate with scripts/generate_app_icons.py",
        icon.display()
    );
    let target = env::var("TARGET").unwrap().replace('-', "_");
    let compiler_key = format!("RC_{target}");
    println!("cargo:rerun-if-env-changed={compiler_key}");
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let resource = output.join("miocube-cli.rc");
    fs::write(
        &resource,
        format!("1 ICON \"{}\"\n", icon.to_string_lossy().replace('\\', "/")),
    )
    .expect("write MioCube CLI icon resource");
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let compiled = output.join("miocube-cli.res");
        let compiler = env::var_os(compiler_key).unwrap_or_else(|| "rc.exe".into());
        let result = Command::new(compiler)
            .args(["/nologo", "/fo"])
            .arg(&compiled)
            .arg(&resource)
            .status()
            .expect("run Windows resource compiler");
        assert!(result.success(), "embed MioCube CLI icon");
        println!("cargo:rustc-link-arg-bin=miocube={}", compiled.display());
        return;
    }
    let object = output.join("miocube-cli-resource.o");
    let compiler = env::var_os(compiler_key).unwrap_or_else(|| "windres".into());
    let result = Command::new(compiler)
        .args(["--input-format=rc", "--output-format=coff", "--input"])
        .arg(&resource)
        .arg("--output")
        .arg(&object)
        .status()
        .expect("run Windows resource compiler");
    assert!(result.success(), "embed MioCube CLI icon");
    println!("cargo:rustc-link-arg-bin=miocube={}", object.display());
}
