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
    let root = miocube_onboarding::root().app_id(options.app_id.clone());
    // Capture the system ShareOperation before NSH can forward this launch and
    // exit. Its apartment stays alive until the existing node accepts the data.
    let activation = options
        .data_dir
        .is_none()
        .then(miocube_onboarding::windows_share::start_activation);
    nsh_platform_windows::set_ui_sets(vec![nsh_base::registry()]);
    let result =
        nsh_platform_windows::run_app(nsh_platform_windows::AppSource::Rust(root), options);
    if let Some(activation) = activation {
        match activation.join() {
            Ok(Ok(())) => (),
            Ok(Err(error)) => {
                nsh_platform_windows::debug_output(&error);
                return std::process::ExitCode::FAILURE;
            }
            Err(_) => return std::process::ExitCode::FAILURE,
        }
    }
    result
}

#[cfg(not(windows))]
fn main() {}
