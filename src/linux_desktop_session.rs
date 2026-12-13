//! Read-only inventory of the *calling user's* desktop, never the daemon's policy.
use crate::clipboard::ClipboardCapability;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    env,
    ffi::{CStr, CString},
    os::unix::fs::PermissionsExt,
    process::Command,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SessionKind {
    Wayland,
    X11,
    Headless,
}

#[derive(Debug, Serialize)]
pub struct DesktopSession {
    pub kind: SessionKind,
    pub display: Option<String>,
    pub wayland_display: Option<String>,
    pub xdg_session_type: Option<String>,
    pub libraries: BTreeMap<&'static str, Option<String>>,
    pub wl_copy: bool,
    pub wl_paste: bool,
    pub portals: BTreeMap<&'static str, bool>,
    pub portal_unavailable_reason: Option<&'static str>,
    pub clipboard: ClipboardCapability,
}

fn field(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.is_empty())
}

fn classify(x: bool, wayland: bool, session: Option<&str>) -> SessionKind {
    match (x, wayland, session) {
        (_, true, _) | (_, _, Some("wayland")) => SessionKind::Wayland,
        (true, _, _) => SessionKind::X11,
        _ => SessionKind::Headless,
    }
}

impl SessionKind {
    /// Eligibility only: capture and encoder checks belong to viewer admission.
    pub fn can_host_desktop_stream(self) -> bool {
        self == Self::X11
    }
}

/// Environment-only startup check; no library loads or portal round trip.
pub fn session_kind() -> SessionKind {
    classify(
        field("DISPLAY").is_some(),
        field("WAYLAND_DISPLAY").is_some(),
        field("XDG_SESSION_TYPE").as_deref(),
    )
}

pub(crate) struct Library(*mut libc::c_void);

impl Library {
    pub fn open(name: &str) -> Option<Self> {
        let name = CString::new(name).ok()?;
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        (!handle.is_null()).then(|| Self(handle))
    }

    pub fn symbol(&self, name: &CStr) -> Option<*mut libc::c_void> {
        let symbol = unsafe { libc::dlsym(self.0, name.as_ptr()) };
        (!symbol.is_null()).then_some(symbol)
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        unsafe {
            libc::dlclose(self.0);
        }
    }
}

fn executable(name: &str) -> bool {
    env::var_os("PATH").is_some_and(|paths| {
        env::split_paths(&paths).any(|p| {
            p.is_absolute()
                && p.join(name)
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
    })
}

/// Run on the session worker, not the UI thread. No selection content, device
/// access, permission prompt, Portal session or D-Bus service activation.
pub fn probe() -> DesktopSession {
    let kind = session_kind();
    let mut libraries = BTreeMap::new();
    for name in [
        "libX11.so.6",
        "libXfixes.so.3",
        "libXi.so.6",
        "libXtst.so.6",
        "libX11-xcb.so.1",
        "libxcb.so.1",
        "libpipewire-0.3.so.0",
        "libpulse.so.0",
    ] {
        libraries.insert(name, Library::open(name).map(|_| name.to_owned()));
    }
    libraries.insert(
        "libavcodec",
        (58..=63)
            .rev()
            .map(|v| format!("libavcodec.so.{v}"))
            .chain(["libavcodec.so".to_owned()])
            .find(|name| Library::open(name).is_some()),
    );
    // Native X11 capture and input do not depend on Wayland portals.
    let introspection = match kind {
        SessionKind::Headless => Err("headless"),
        SessionKind::X11 => Err("not_probed_x11"),
        SessionKind::Wayland => Command::new("busctl")
            .args([
                "--user",
                "--no-pager",
                "--auto-start=no",
                "--timeout=2s",
                "introspect",
                "org.freedesktop.portal.Desktop",
                "/org/freedesktop/portal/desktop",
            ])
            .output()
            .map_err(|_| "busctl_unavailable")
            .and_then(|out| {
                out.status
                    .success()
                    .then_some(out.stdout)
                    .ok_or("portal_not_reachable")
            }),
    };
    let interfaces = String::from_utf8_lossy(introspection.as_deref().unwrap_or_default());
    let portals = [
        "ScreenCast",
        "RemoteDesktop",
        "InputCapture",
        "Clipboard",
        "FileChooser",
    ]
    .into_iter()
    .map(|name| {
        let full = format!("org.freedesktop.portal.{name}");
        (
            name,
            interfaces.split_whitespace().any(|token| token == full),
        )
    })
    .collect();
    DesktopSession {
        kind,
        display: field("DISPLAY"),
        wayland_display: field("WAYLAND_DISPLAY"),
        xdg_session_type: field("XDG_SESSION_TYPE"),
        libraries,
        portals,
        portal_unavailable_reason: introspection.err(),
        wl_copy: executable("wl-copy"),
        wl_paste: executable("wl-paste"),
        clipboard: crate::linux_clipboard::capability(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_wayland_beats_xwayland_and_tty_can_have_x11() {
        assert!(classify(true, false, Some("x11")).can_host_desktop_stream());
        assert!(!classify(true, true, None).can_host_desktop_stream());
        assert!(!classify(true, false, Some("wayland")).can_host_desktop_stream());
        assert!(!classify(false, false, None).can_host_desktop_stream());
        assert_eq!(classify(true, true, None), SessionKind::Wayland);
        assert_eq!(classify(true, false, Some("wayland")), SessionKind::Wayland);
        assert_eq!(classify(true, false, Some("tty")), SessionKind::X11);
        assert_eq!(classify(false, false, Some("x11")), SessionKind::Headless);
        assert!(Library::open("libmiocube-nonexistent.so").is_none());
    }
}
