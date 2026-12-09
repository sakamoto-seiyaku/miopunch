use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=windows/app.manifest");
    if env::var_os("CARGO_FEATURE_HOST_RUNTIME").is_none()
        || env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
    {
        return;
    }
    let manifest =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("windows/app.manifest");
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bin=MioCube-Onboarding=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=MioCube-Onboarding=/MANIFESTINPUT:{}",
            manifest.display()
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
            "1 24 \"{}\"\n",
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
