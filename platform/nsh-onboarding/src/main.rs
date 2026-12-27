#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use miocube_onboarding::launch::{LaunchConfig, LaunchMode};
    use nsh_core::{
        Points, Size,
        desktop::{Backdrop, MainWindowOptions, TitleBarOptions, TitleBarStyle},
        prelude::Appearance,
    };

    install_panic_hook(None);
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let share_activation = args
        .iter()
        .any(|arg| arg == "--share" || arg == "--share-host");
    let launch = match LaunchConfig::parse(args) {
        Ok(config) => config,
        Err(error) => {
            if share_activation {
                report_share_error(&error);
            } else {
                report_startup_error("cli-parse", &error);
            }
            return std::process::ExitCode::FAILURE;
        }
    };

    if !launch.mode.is_ui_mode() {
        return run_non_ui_mode(&launch);
    }

    // Explorer is a client of the interactive share receiver, never a second
    // node or the owner of the companion's single-instance guard.
    if !launch.share_paths.is_empty() {
        return match miocube_onboarding::windows_share::prepare_launch(&launch) {
            Ok(true) => std::process::ExitCode::SUCCESS,
            Ok(false) => {
                report_share_error("MioCube 未接管所选文件，请重试。");
                std::process::ExitCode::FAILURE
            }
            Err(error) => {
                report_share_error(&error);
                std::process::ExitCode::FAILURE
            }
        };
    }

    let service_config = match launch.to_service_config() {
        Ok(config) => config,
        Err(error) => {
            if launch.is_share_activation() {
                report_share_error(&error);
            } else {
                report_startup_error("config", &error);
            }
            return std::process::ExitCode::FAILURE;
        }
    };
    let standalone_only = launch.share_host() == miocube_share_ipc::ShareHost::Standalone;
    miocube_onboarding::configure_worker_options(
        miocube_onboarding::WorkerOptions::from_service_config(&service_config, standalone_only),
    );

    let mut options = nsh_platform_windows::AppOptions {
        app_id: miocube_onboarding::APP_ID.into(),
        title: "MioCube".into(),
        size: (1240, 780),
        appearance: Appearance::System,
        schemes: vec!["miocube-onboarding".into()],
        single_instance: true,
        ..Default::default()
    };
    if let Some(profile) = &launch.profile {
        options.app_id = format!("{}.{}", options.app_id, profile.name);
        options.data_dir = Some(profile.path.clone());
        options.schemes.clear();
    }
    let _companion_guard =
        match miocube_native::windows_service::scm::try_acquire_user_companion_guard(
            &options.app_id,
        ) {
            Ok(Some(guard)) => Some(guard),
            Ok(None) if launch.mode == LaunchMode::Tray && !launch.is_share_activation() => {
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
    options.appearance = preload_window_appearance(data_dir.as_deref());
    if let Some(data_dir) = data_dir {
        install_panic_hook(Some(data_dir.join("logs")));
    }
    // Reserve the cold host's receiver before NSH's single-instance handoff.
    match miocube_onboarding::windows_share::prepare_launch(&launch) {
        Ok(true) => return std::process::ExitCode::SUCCESS,
        Ok(false) => (),
        Err(error) => {
            if launch.is_share_activation() {
                report_share_error(&error);
            } else {
                report_startup_error("share-activation", &error);
            }
            return std::process::ExitCode::FAILURE;
        }
    }
    // Unified Win11 Fluent 2 title bar: the app draws the 38pt chrome bar up to
    // the top edge while Windows keeps native caption controls & Snap Layouts.
    let mut window_options = MainWindowOptions::default();
    let mut title_bar = TitleBarOptions::default();
    title_bar.style = TitleBarStyle::Hidden;
    title_bar.height = Some(Points(38.0));
    window_options.attributes.title_bar = Some(title_bar);
    window_options.attributes.backdrop = Some(Backdrop::Window);
    window_options.attributes.min_size = Some(Some(Size::new(Points(640.0), Points(480.0))));
    if launch.mode == LaunchMode::Tray && !launch.host_only {
        window_options.default_visible = Some(false);
    }
    let root = miocube_onboarding::root()
        .app_id(options.app_id.clone())
        .main_window(window_options);
    nsh_platform_windows::set_ui_sets(vec![miocube_onboarding::ui_registry()]);
    nsh_platform_windows::run_app(nsh_platform_windows::AppSource::Rust(root), options)
}

#[cfg(windows)]
fn preload_window_appearance(data_dir: Option<&std::path::Path>) -> nsh_core::prelude::Appearance {
    use nsh_core::prelude::Appearance;

    let mut candidates = Vec::new();
    if let Some(dir) = data_dir {
        candidates.push(dir.join("ui-preferences.json"));
        candidates.push(dir.join("config").join("ui-preferences.json"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|p| !p.is_empty()) {
        let base = std::path::PathBuf::from(local).join(miocube_onboarding::APP_ID);
        candidates.push(base.join("ui-preferences.json"));
        candidates.push(base.join("config").join("ui-preferences.json"));
    }
    for path in candidates {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        return match json["appearance_mode"].as_str() {
            Some("light") => Appearance::Light,
            Some("dark") => Appearance::Dark,
            _ => Appearance::System,
        };
    }
    Appearance::System
}

#[cfg(windows)]
fn report_share_error(error: &str) {
    use nsh_platform_windows::windows::{
        Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW},
        core::HSTRING,
    };

    report_startup_error("share", error);
    let message = miocube_onboarding::launch::file_action_error(error);
    // SAFETY: the title and message are live, NUL-terminated strings. Explorer
    // starts this windowed executable without a console or an owner window.
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(format!("无法分享文件。\n\n{message}")),
            &HSTRING::from("MioCube"),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(windows)]
fn run_non_ui_mode(launch: &miocube_onboarding::launch::LaunchConfig) -> std::process::ExitCode {
    use miocube_native::windows_service::{
        config::install_plan::InstallOutcome, elevated_control, scm,
    };
    use miocube_onboarding::launch::LaunchMode;

    if launch.mode == LaunchMode::ElevatedControl {
        let (Some(token), Some(parent_pid), Some(parent_ctime)) = (
            launch.elevated_control_token.as_deref(),
            launch.elevated_parent_pid,
            launch.elevated_parent_ctime,
        ) else {
            report_startup_error(
                "elevated-control",
                "missing elevated control token or parent identity",
            );
            return std::process::ExitCode::FAILURE;
        };
        let service_name = launch
            .service_name
            .as_deref()
            .unwrap_or(miocube_native::windows_service::DEFAULT_SERVICE_NAME);
        return match elevated_control::run_elevated_control_helper(
            token,
            service_name,
            parent_pid,
            parent_ctime,
        ) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                report_startup_error("elevated-control", &error);
                std::process::ExitCode::FAILURE
            }
        };
    }

    // SCM owns durable machine logging after verifying the service directory.
    let service_config = match launch.to_service_config() {
        Ok(config) => config,
        Err(error) => {
            report_startup_error("config", &error);
            return std::process::ExitCode::FAILURE;
        }
    };
    if let Some((operation, scope)) = launch.mode.installation() {
        let outcome = scm::run_installation(operation, scope, &service_config);
        let report = format!(
            "scope={scope:?} operation={operation:?} {}",
            miocube_onboarding::sanitize_diagnostic_text(&outcome.to_string())
        );
        nsh_platform_windows::debug_output(&report);
        return match outcome {
            InstallOutcome::Completed { .. } => {
                println!("{report}");
                std::process::ExitCode::SUCCESS
            }
            InstallOutcome::Partial { .. } => {
                eprintln!("{report}");
                std::process::ExitCode::FAILURE
            }
        };
    }

    let (mode_label, result) = match launch.mode {
        LaunchMode::Service => ("service", scm::run_host_service(service_config)),
        LaunchMode::DesktopAgent => ("desktop-agent", scm::run_desktop_agent(service_config)),
        _ => unreachable!("UI and setup modes have their own entry points"),
    };

    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            report_startup_error(mode_label, &error);
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn report_startup_error(mode: &str, error: &str) {
    let report = format!(
        "[mode={mode} pid={}] {}",
        std::process::id(),
        miocube_onboarding::sanitize_diagnostic_text(error)
    );
    nsh_platform_windows::debug_output(&report);
    eprintln!("{report}");
}

#[cfg(windows)]
fn install_panic_hook(logs: Option<std::path::PathBuf>) {
    use std::{backtrace::Backtrace, fs, io::Write, time::SystemTime};

    std::panic::set_hook(Box::new(move |info| {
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
        let report =
            format!("thread '{thread_name}' panicked at {location}:\n{message}\n\n{backtrace}\n",);
        let written = logs.as_ref().is_some_and(|logs| {
            let millis = SystemTime::UNIX_EPOCH
                .elapsed()
                .unwrap_or_default()
                .as_millis();
            let path = logs.join(format!("panic-{millis}-{}.log", std::process::id()));
            fs::create_dir_all(logs)
                .and_then(|()| fs::OpenOptions::new().create(true).append(true).open(path))
                .and_then(|mut file| file.write_all(report.as_bytes()))
                .is_ok()
        });
        if !written {
            nsh_platform_windows::debug_output(&report);
        }
    }));
}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    miocube_onboarding::linux_main()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn main() {}
