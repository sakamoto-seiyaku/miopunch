#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    let mut options = nsh_platform_windows::AppOptions {
        app_id: miocube_onboarding::APP_ID.into(),
        title: "MioCube".into(),
        size: (550, 700),
        schemes: vec!["miocube-onboarding".into()],
        single_instance: true,
        ..Default::default()
    };
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let [flag, path] = args.as_slice()
        && flag == "--data-dir"
    {
        let path = std::path::PathBuf::from(path);
        let Some(profile) = path.file_name().and_then(|name| name.to_str()) else {
            return std::process::ExitCode::FAILURE;
        };
        if !path.is_absolute()
            || !profile
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return std::process::ExitCode::FAILURE;
        }
        options.app_id = format!("{}.{}", options.app_id, profile);
        options.data_dir = Some(path);
        options.schemes.clear();
    }
    let host_only = args.as_slice() == [std::ffi::OsString::from("--share-host")];
    // Pipe ownership chooses the cold UI host before NSH can exit a second
    // instance. An existing host handles this launch's live share first.
    if options.data_dir.is_none() {
        match miocube_onboarding::windows_share::prepare_launch(host_only) {
            Ok(true) => return std::process::ExitCode::SUCCESS,
            Ok(false) => (),
            Err(error) => {
                nsh_platform_windows::debug_output(&error);
                return std::process::ExitCode::FAILURE;
            }
        }
    }
    let root = miocube_onboarding::root().app_id(options.app_id.clone());
    nsh_platform_windows::set_ui_sets(vec![nsh_base::registry()]);
    nsh_platform_windows::run_app(nsh_platform_windows::AppSource::Rust(root), options)
}

#[cfg(not(windows))]
fn main() {}
