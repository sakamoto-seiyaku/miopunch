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
    let launch = match miocube_onboarding::launch::LaunchConfig::parse(std::env::args_os().skip(1))
    {
        Ok(config) => config,
        Err(error) => {
            nsh_platform_windows::debug_output(&error);
            eprintln!("{error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    if let Some(profile) = &launch.profile {
        options.app_id = format!("{}.{}", options.app_id, profile.name);
        options.data_dir = Some(profile.path.clone());
        options.schemes.clear();
    }
    // Pipe ownership chooses the cold UI host before NSH can exit a second
    // instance. An existing host handles this launch's live share first.
    match miocube_onboarding::windows_share::prepare_launch(&launch) {
        Ok(true) => return std::process::ExitCode::SUCCESS,
        Ok(false) => (),
        Err(error) => {
            nsh_platform_windows::debug_output(&error);
            eprintln!("{error}");
            return std::process::ExitCode::FAILURE;
        }
    }
    let root = miocube_onboarding::root().app_id(options.app_id.clone());
    nsh_platform_windows::set_ui_sets(vec![nsh_base::registry()]);
    nsh_platform_windows::run_app(nsh_platform_windows::AppSource::Rust(root), options)
}

#[cfg(not(windows))]
fn main() {}
