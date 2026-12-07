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
    // Match NSH's Windows support directory (AppData/Roaming) when no
    // explicit profile was supplied.
    let data_dir = options.data_dir.clone().or_else(|| {
        std::env::var_os("APPDATA")
            .filter(|path| !path.is_empty())
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .map(|path| std::path::PathBuf::from(path).join(&options.app_id))
    });
    if let Some(data_dir) = data_dir {
        install_panic_log(data_dir.join("logs"));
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

#[cfg(windows)]
fn install_panic_log(logs: std::path::PathBuf) {
    use std::{backtrace::Backtrace, fs, io::Write, time::SystemTime};

    std::panic::set_hook(Box::new(move |info| {
        let millis = SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap_or_default()
            .as_millis();
        let path = logs.join(format!("panic-{millis}-{}.log", std::process::id()));
        let thread = std::thread::current();
        let raw_message = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or("<non-string panic payload>");
        let message = raw_message
            .lines()
            .map(miocube_onboarding::sanitize_diagnostic_text)
            .collect::<Vec<_>>()
            .join("\n");
        let location = info.location().map_or_else(
            || "<unknown location>".to_owned(),
            |at| {
                miocube_onboarding::sanitize_diagnostic_text(&format!(
                    "{}:{}:{}",
                    at.file(),
                    at.line(),
                    at.column()
                ))
            },
        );
        let thread_name =
            miocube_onboarding::sanitize_diagnostic_text(thread.name().unwrap_or("<unnamed>"));
        let backtrace = Backtrace::force_capture()
            .to_string()
            .lines()
            .map(miocube_onboarding::sanitize_diagnostic_text)
            .collect::<Vec<_>>()
            .join("\n");
        let report = format!(
            "thread '{thread_name}' panicked at {location}:\n{message}\n\n{backtrace}\n",
        );
        let written = fs::create_dir_all(&logs)
            .and_then(|()| fs::OpenOptions::new().create(true).append(true).open(path))
            .and_then(|mut file| file.write_all(report.as_bytes()));
        if written.is_err() {
            nsh_platform_windows::debug_output(&report);
        }
    }));
}

#[cfg(not(windows))]
fn main() {}
