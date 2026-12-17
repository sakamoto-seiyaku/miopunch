use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=windows/app.manifest");
    println!("cargo:rerun-if-changed=windows/miocube.ico");
    if env::var_os("CARGO_FEATURE_HOST_RUNTIME").is_none()
        || env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
    {
        return;
    }
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let manifest = manifest_dir.join("windows/app.manifest");
    let icon = manifest_dir.join("windows/miocube.ico");
    assert!(
        icon.is_file(),
        "missing Windows application icon at {}; regenerate with scripts/generate_app_icons.py",
        icon.display()
    );
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bin=MioCube-Onboarding=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=MioCube-Onboarding=/MANIFESTINPUT:{}",
            manifest.display()
        );
        let output = PathBuf::from(env::var_os("OUT_DIR").unwrap());
        let resource = output.join("miocube-icon.rc");
        let compiled = output.join("miocube-icon.res");
        fs::write(
            &resource,
            format!("1 ICON \"{}\"\n", icon.to_string_lossy().replace('\\', "/")),
        )
        .expect("write MioCube icon resource");
        let target = env::var("TARGET").unwrap().replace('-', "_");
        let compiler_key = format!("RC_{target}");
        println!("cargo:rerun-if-env-changed={compiler_key}");
        let compiler = env::var_os(compiler_key).unwrap_or_else(|| "rc.exe".into());
        let result = Command::new(compiler)
            .args(["/nologo", "/fo"])
            .arg(&compiled)
            .arg(&resource)
            .status()
            .expect("run Windows resource compiler");
        assert!(result.success(), "embed MioCube application icon");
        println!(
            "cargo:rustc-link-arg-bin=MioCube-Onboarding={}",
            compiled.display()
        );
        return;
    }
    let target = env::var("TARGET").unwrap().replace('-', "_");
    let compiler_key = format!("RC_{target}");
    println!("cargo:rerun-if-env-changed={compiler_key}");
    let compiler = env::var_os(compiler_key).unwrap_or_else(|| "windres".into());
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let resource = output.join("miocube.rc");
    let object = output.join("miocube-resource.o");
    fs::write(
        &resource,
        format!(
            "1 ICON \"{}\"\n1 24 \"{}\"\n",
            icon.to_string_lossy().replace('\\', "/"),
            manifest.to_string_lossy().replace('\\', "/")
        ),
    )
    .expect("write MioCube identity resource");
    let result = Command::new(compiler)
        .args(["--input-format=rc", "--output-format=coff", "--input"])
        .arg(resource)
        .arg("--output")
        .arg(&object)
        .status()
        .expect("run Windows resource compiler");
    assert!(result.success(), "embed MioCube installation identity");
    println!(
        "cargo:rustc-link-arg-bin=MioCube-Onboarding={}",
        object.display()
    );
}
