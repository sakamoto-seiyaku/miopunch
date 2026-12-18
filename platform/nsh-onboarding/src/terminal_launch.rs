//! Launches the user's native system terminal with `miocube ssh <peer> [--workspace <name>]`,
//! or copies the command cleanly when `copy_only` is selected or no terminal binary is installed.

#[cfg(any(windows, all(unix, not(target_os = "android"))))]
use std::process::Command;

pub const TERMINAL_APP_OPTIONS: [(&str, &str); 5] = [
    ("system", "系统默认终端"),
    ("wt", "Windows Terminal"),
    ("ghostty", "Ghostty"),
    ("wezterm", "WezTerm"),
    ("copy_only", "仅复制命令"),
];

pub fn terminal_app_label(app: &str) -> &'static str {
    TERMINAL_APP_OPTIONS
        .iter()
        .find(|(key, _)| *key == app)
        .map(|(_, label)| *label)
        .unwrap_or("系统默认终端")
}

/// Format the real CLI command documented in `docs/specs/services/terminal.md`.
pub fn ssh_command_string(peer: &str, workspace: Option<&str>) -> String {
    let peer = sanitize_token(peer);
    match workspace.map(str::trim).filter(|w| !w.is_empty()) {
        Some(ws) => format!("miocube ssh {peer} --workspace {}", sanitize_token(ws)),
        None => format!("miocube ssh {peer}"),
    }
}

fn sanitize_token(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
    {
        trimmed.to_owned()
    } else {
        let escaped = trimmed.replace('"', "\\\"");
        format!("\"{escaped}\"")
    }
}

pub enum LaunchOutcome {
    Launched(String),
    Copied(String),
    Failed(String),
}

pub fn launch_or_copy(peer: &str, workspace: Option<&str>, preferred_app: &str) -> LaunchOutcome {
    let command_text = ssh_command_string(peer, workspace);
    if preferred_app == "copy_only" {
        nsh_core::element::set_clipboard(command_text.clone());
        return LaunchOutcome::Copied(command_text);
    }

    let mut args = vec!["ssh".to_owned(), peer.trim().to_owned()];
    if let Some(ws) = workspace.map(str::trim).filter(|w| !w.is_empty()) {
        args.push("--workspace".to_owned());
        args.push(ws.to_owned());
    }

    #[cfg(windows)]
    {
        let mut candidates: Vec<(&str, Vec<String>)> = Vec::new();
        let miocube_bin = "miocube".to_owned();
        match preferred_app {
            "wt" => {
                let mut wt = vec!["new-tab".to_owned(), "--".to_owned(), miocube_bin.clone()];
                wt.extend(args.clone());
                candidates.push(("wt.exe", wt));
            }
            "wezterm" => {
                let mut wz = vec!["start".to_owned(), "--".to_owned(), miocube_bin.clone()];
                wz.extend(args.clone());
                candidates.push(("wezterm-gui.exe", wz));
            }
            "ghostty" => {
                let mut gh = vec!["-e".to_owned(), miocube_bin.clone()];
                gh.extend(args.clone());
                candidates.push(("ghostty.exe", gh));
            }
            _ => {}
        }
        let mut wt_fallback = vec!["new-tab".to_owned(), "--".to_owned(), miocube_bin.clone()];
        wt_fallback.extend(args.clone());
        candidates.push(("wt.exe", wt_fallback));
        candidates.push((
            "cmd.exe",
            vec!["/K".to_owned(), command_text.clone()],
        ));

        for (program, argv) in candidates {
            if Command::new(program).args(&argv).spawn().is_ok() {
                return LaunchOutcome::Launched(command_text);
            }
        }
        nsh_core::element::set_clipboard(command_text.clone());
        return LaunchOutcome::Failed(format!("未能直接拉起终端，已复制命令：{command_text}"));
    }

    #[cfg(all(unix, not(target_os = "android")))]
    {
        let mut candidates: Vec<(&str, Vec<String>)> = Vec::new();
        let miocube_bin = "miocube".to_owned();
        match preferred_app {
            "ghostty" => {
                let mut gh = vec!["-e".to_owned(), miocube_bin.clone()];
                gh.extend(args.clone());
                candidates.push(("ghostty", gh));
            }
            "wezterm" => {
                let mut wz = vec!["start".to_owned(), "--".to_owned(), miocube_bin.clone()];
                wz.extend(args.clone());
                candidates.push(("wezterm", wz));
            }
            _ => {}
        }
        for term in ["x-terminal-emulator", "gnome-terminal", "konsole", "xterm"] {
            let mut argv = vec!["-e".to_owned(), miocube_bin.clone()];
            argv.extend(args.clone());
            candidates.push((term, argv));
        }
        for (program, argv) in candidates {
            if Command::new(program).args(&argv).spawn().is_ok() {
                return LaunchOutcome::Launched(command_text);
            }
        }
        nsh_core::element::set_clipboard(command_text.clone());
        return LaunchOutcome::Copied(command_text);
    }

    #[cfg(not(any(windows, all(unix, not(target_os = "android")))))]
    {
        let _ = args;
        nsh_core::element::set_clipboard(command_text.clone());
        LaunchOutcome::Copied(command_text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_default_and_named_workspace_commands() {
        assert_eq!(ssh_command_string("u22sz", None), "miocube ssh u22sz");
        assert_eq!(
            ssh_command_string("u22sz", Some("dev")),
            "miocube ssh u22sz --workspace dev"
        );
        assert_eq!(
            ssh_command_string("u22sz", Some("   ")),
            "miocube ssh u22sz"
        );
    }
}
