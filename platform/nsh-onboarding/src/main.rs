#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use miocube_onboarding::launch::{LaunchConfig, LaunchMode};

    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let launch = match LaunchConfig::parse(raw_args.iter().cloned()) {
        Ok(config) => config,
        Err(error) => {
            if raw_args.iter().any(|arg| {
                arg == "--service"
                    || arg == "--desktop-agent"
                    || arg == "--install-service"
                    || arg == "--uninstall-service"
            }) {
                let default_logs =
                    miopunch_native_probe::windows_service::ServiceConfig::default().logs_dir();
                write_service_error_log(&default_logs, "cli-parse", &error);
            }
            nsh_platform_windows::debug_output(&error);
            eprintln!("{error}");
            return std::process::ExitCode::FAILURE;
        }
    };

    if !launch.mode.is_ui_mode() {
        return run_non_ui_mode(&launch);
    }

    let service_config = match launch.to_service_config() {
        Ok(config) => config,
        Err(error) => {
            nsh_platform_windows::debug_output(&error);
            eprintln!("{error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let standalone_only = launch.mode == LaunchMode::Standalone;
    miocube_onboarding::configure_worker_options(
        miocube_onboarding::WorkerOptions::from_service_config(&service_config, standalone_only),
    );

    let mut options = nsh_platform_windows::AppOptions {
        app_id: miocube_onboarding::APP_ID.into(),
        title: "MioCube".into(),
        size: (550, 700),
        schemes: vec!["miocube-onboarding".into()],
        single_instance: true,
        ..Default::default()
    };
    if let Some(profile) = &launch.profile {
        options.app_id = format!("{}.{}", options.app_id, profile.name);
        options.data_dir = Some(profile.path.clone());
        options.schemes.clear();
    }
    let _companion_guard = match miopunch_native_probe::windows_service::scm::try_acquire_user_companion_guard(
        &options.app_id,
    ) {
        Ok(Some(guard)) => Some(guard),
        Ok(None) if launch.mode == LaunchMode::Tray && launch.share_paths.is_empty() => {
            // Another companion instance is already running in this console session;
            // duplicate `--tray` launches exit silently without popping the window.
            return std::process::ExitCode::SUCCESS;
        }
        Ok(None) | Err(_) => None,
    };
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
    let mut root = miocube_onboarding::root().app_id(options.app_id.clone());
    if launch.mode == LaunchMode::Tray {
        let mut window_options = nsh_core::desktop::MainWindowOptions::default();
        window_options.default_visible = Some(false);
        root = root.main_window(window_options);
    }
    nsh_platform_windows::set_ui_sets(vec![nsh_base::registry()]);
    nsh_platform_windows::run_app(nsh_platform_windows::AppSource::Rust(root), options)
}

#[cfg(windows)]
fn run_non_ui_mode(launch: &miocube_onboarding::launch::LaunchConfig) -> std::process::ExitCode {
    use miocube_onboarding::launch::LaunchMode;
    use miopunch_native_probe::windows_service::scm;

    let service_config = match launch.to_service_config() {
        Ok(config) => config,
        Err(error) => {
            let default_logs =
                miopunch_native_probe::windows_service::ServiceConfig::default().logs_dir();
            write_service_error_log(&default_logs, "config", &error);
            nsh_platform_windows::debug_output(&error);
            eprintln!("{error}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let logs_dir = service_config.logs_dir();
    install_panic_log(logs_dir.clone());

    let mode_label = match launch.mode {
        LaunchMode::InstallService => "install-service",
        LaunchMode::UninstallService => "uninstall-service",
        LaunchMode::Service => "service",
        LaunchMode::DesktopAgent => "desktop-agent",
        LaunchMode::Default | LaunchMode::Standalone | LaunchMode::Tray => "ui",
    };

    let result = match launch.mode {
        LaunchMode::InstallService => std::env::current_exe()
            .map_err(|err| format!("failed to resolve current executable path: {err}"))
            .and_then(|exe| scm::install_service(&exe, &service_config)),
        LaunchMode::UninstallService => scm::uninstall_service(&service_config),
        LaunchMode::Service => scm::run_host_service(service_config),
        LaunchMode::DesktopAgent => scm::run_desktop_agent(service_config),
        LaunchMode::Default | LaunchMode::Standalone | LaunchMode::Tray => Ok(()),
    };

    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            write_service_error_log(&logs_dir, mode_label, &error);
            nsh_platform_windows::debug_output(&error);
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn write_service_error_log(logs: &std::path::Path, mode: &str, error: &str) {
    use std::{fs, io::Write, time::SystemTime};

    let millis = SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_millis();
    let path = logs.join(format!("service-{millis}-{}.log", std::process::id()));
    let sanitized = error
        .lines()
        .map(miocube_onboarding::sanitize_diagnostic_text)
        .collect::<Vec<_>>()
        .join("\n");
    let line = format!("[mode={mode} pid={}] {sanitized}\n", std::process::id());
    let _ = fs::create_dir_all(logs)
        .and_then(|()| fs::OpenOptions::new().create(true).append(true).open(path))
        .and_then(|mut file| file.write_all(line.as_bytes()));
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
