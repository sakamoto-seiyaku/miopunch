//! Windows input-desktop switching and display-wake primitives for MioCube.
//!
//! Cross-platform desktop classification, switch policy, and error heuristics
//! compile and are unit-tested on every target. All Win32 desktop/power calls
//! live under `#[cfg(windows)]`.
//!
//! # Threading contract
//!
//! Windows forbids calling `SetThreadDesktop` on a thread that owns any window
//! or hook (`ERROR_BUSY`). [`InputDesktopBinder`] is therefore `!Send` / `!Sync`
//! and must live exclusively on a dedicated, windowless, hookless, non-STA
//! worker thread (such as the DXGI capture loop or the `SendInput` worker).

use std::{fmt, io, time::Duration};

use serde::{Deserialize, Serialize};

/// `DXGI_ERROR_ACCESS_LOST` (`0x887A0026`).
pub const DXGI_ERROR_ACCESS_LOST_HR: i32 = 0x887A_0026_u32 as i32;
/// `E_ACCESSDENIED` / `HRESULT_FROM_WIN32(ERROR_ACCESS_DENIED)` (`0x80070005`).
pub const E_ACCESSDENIED_HR: i32 = 0x8007_0005_u32 as i32;
/// Default display-wake reason registered with Windows `PowerCreateRequest`.
pub const DISPLAY_WAKE_REASON: &str = "MioCube Desktop Stream";
/// Default cadence for proactive input-desktop polling on capture threads.
pub const DEFAULT_DESKTOP_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Logical classification of a Windows interactive input desktop.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "name", rename_all = "snake_case")]
pub enum DesktopKind {
    /// Standard interactive user desktop (`"Default"`).
    Default,
    /// Secure logon / lock / UAC desktop (`"Winlogon"`).
    Winlogon,
    /// Screen-saver desktop (`"Screen-saver"` / `"ScreenSaver"`).
    ScreenSaver,
    /// Any other named desktop reported by `GetUserObjectInformationW(UOI_NAME)`.
    Other(String),
}

impl DesktopKind {
    /// Classify a raw desktop name returned by `GetUserObjectInformationW(UOI_NAME)`.
    pub fn from_desktop_name(raw: &str) -> Self {
        let trimmed = raw.trim_matches(|ch: char| ch == '\0' || ch.is_whitespace());
        if trimmed.eq_ignore_ascii_case("default") {
            Self::Default
        } else if trimmed.eq_ignore_ascii_case("winlogon") {
            Self::Winlogon
        } else if trimmed.eq_ignore_ascii_case("screen-saver")
            || trimmed.eq_ignore_ascii_case("screensaver")
        {
            Self::ScreenSaver
        } else {
            Self::Other(trimmed.to_owned())
        }
    }

    /// True when this desktop is a Windows secure or lock-surface desktop
    /// (requires `SYSTEM` / elevated desktop privileges to open and capture).
    pub fn is_secure(&self) -> bool {
        matches!(self, Self::Winlogon | Self::ScreenSaver)
    }

    /// Canonical display name of this desktop.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Default => "Default",
            Self::Winlogon => "Winlogon",
            Self::ScreenSaver => "Screen-saver",
            Self::Other(name) => name.as_str(),
        }
    }
}

impl fmt::Display for DesktopKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How the input desktop handle was opened.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopAccessMode {
    /// Opened with `DF_ALLOWOTHERACCOUNTHOOK` + `GENERIC_ALL` (privileged SYSTEM agent).
    GenericAll,
    /// Opened with standard non-DAC/non-owner desktop rights (Medium-IL fallback).
    StandardRights,
}

/// Pure transition classification between previously bound and currently active desktops.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopTransition {
    /// First successful bind on this thread.
    Initial,
    /// Active input desktop matches the thread's already-bound desktop.
    Unchanged,
    /// Active input desktop changed (e.g. `Default -> Winlogon` or `Winlogon -> Default`).
    Switched,
    /// Active input desktop is disallowed by the configured [`DesktopSwitchPolicy`].
    BlockedByPolicy,
}

/// Policy controlling whether and when a worker thread binds to active input desktops.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesktopSwitchPolicy {
    /// Whether secure desktops (`Winlogon`, `Screen-saver`) may be bound.
    /// Enabled for the Session N `SYSTEM` Desktop agent; disabled for Medium-IL standalone.
    pub allow_secure_desktops: bool,
    /// Proactive poll interval for checking `OpenInputDesktop` name drift.
    pub poll_interval: Duration,
}

impl DesktopSwitchPolicy {
    /// Policy for the privileged Session N `SYSTEM` Desktop agent: follows
    /// `Default`, `Winlogon`, `Screen-saver`, and custom interactive desktops.
    pub const fn service_agent() -> Self {
        Self {
            allow_secure_desktops: true,
            poll_interval: DEFAULT_DESKTOP_POLL_INTERVAL,
        }
    }

    /// Policy for unprivileged Medium-IL standalone mode: binds `Default`
    /// desktop cleanly without spinning on `Winlogon` / UAC secure desktops.
    pub const fn standalone() -> Self {
        Self {
            allow_secure_desktops: false,
            poll_interval: DEFAULT_DESKTOP_POLL_INTERVAL,
        }
    }

    /// True if binding to `kind` is permitted under this policy.
    pub const fn is_desktop_allowed(&self, kind: &DesktopKind) -> bool {
        if self.allow_secure_desktops {
            true
        } else {
            matches!(kind, DesktopKind::Default)
        }
    }

    /// Classify the transition from `previous` to `observed`.
    pub fn classify_transition(
        &self,
        previous: Option<&DesktopKind>,
        observed: &DesktopKind,
    ) -> DesktopTransition {
        if !self.is_desktop_allowed(observed) {
            return DesktopTransition::BlockedByPolicy;
        }
        match previous {
            None => DesktopTransition::Initial,
            Some(prev) if prev == observed => DesktopTransition::Unchanged,
            Some(_) => DesktopTransition::Switched,
        }
    }

    /// True when `SetThreadDesktop` should be invoked for `observed`.
    pub fn should_bind(
        &self,
        previous: Option<&DesktopKind>,
        observed: &DesktopKind,
        force: bool,
    ) -> bool {
        match self.classify_transition(previous, observed) {
            DesktopTransition::BlockedByPolicy => false,
            DesktopTransition::Initial | DesktopTransition::Switched => true,
            DesktopTransition::Unchanged => force,
        }
    }

    /// True when a DXGI / capture / input error indicates a likely desktop switch
    /// (`DXGI_ERROR_ACCESS_LOST`, `E_ACCESSDENIED` / `0x80070005`, `ConnectionReset`,
    /// or `PermissionDenied`) and warrants re-binding the input desktop before retry.
    pub const fn should_rebind_for_error(
        &self,
        error_kind: io::ErrorKind,
        hresult: Option<i32>,
    ) -> bool {
        match hresult {
            Some(hr) if hr == DXGI_ERROR_ACCESS_LOST_HR || hr == E_ACCESSDENIED_HR => true,
            _ => matches!(
                error_kind,
                io::ErrorKind::ConnectionReset | io::ErrorKind::PermissionDenied
            ),
        }
    }
}

impl Default for DesktopSwitchPolicy {
    fn default() -> Self {
        Self::service_agent()
    }
}

/// Structured outcome of an [`InputDesktopBinder`] bind / sync check.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DesktopSwitchResult {
    /// Previously bound desktop on this thread, if any.
    pub previous: Option<DesktopKind>,
    /// Active input desktop after the operation.
    pub current: DesktopKind,
    /// Raw desktop name returned by `GetUserObjectInformationW(UOI_NAME)`.
    pub desktop_name: String,
    /// `true` when `SetThreadDesktop` was called and succeeded.
    pub switched: bool,
    /// Access flags used to open the input desktop handle.
    pub access_mode: DesktopAccessMode,
}

impl DesktopSwitchResult {
    /// True when the logical desktop kind changed from a previously bound desktop.
    pub fn kind_changed(&self) -> bool {
        self.previous
            .as_ref()
            .is_some_and(|prev| prev != &self.current)
    }
}

/// Helper to decode a UTF-16LE `GetUserObjectInformationW` byte slice into a Rust string.
pub fn decode_uoi_name_utf16(units: &[u16]) -> String {
    let end = units
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

#[cfg(windows)]
mod win32 {
    use std::{ffi::c_void, io, marker::PhantomData, mem::size_of, rc::Rc};

    use windows::{
        Win32::{
            Foundation::{
                CloseHandle, E_ACCESSDENIED, ERROR_ACCESS_DENIED, ERROR_BUSY,
                ERROR_INSUFFICIENT_BUFFER, GENERIC_ALL, HANDLE,
            },
            System::{
                Power::{
                    ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, EXECUTION_STATE, PowerClearRequest,
                    PowerCreateRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired,
                    PowerSetRequest, SetThreadExecutionState,
                },
                StationsAndDesktops::{
                    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_CREATEMENU,
                    DESKTOP_CREATEWINDOW, DESKTOP_ENUMERATE, DESKTOP_HOOKCONTROL,
                    DESKTOP_READOBJECTS, DESKTOP_SWITCHDESKTOP, DESKTOP_WRITEOBJECTS,
                    DF_ALLOWOTHERACCOUNTHOOK, GetThreadDesktop, GetUserObjectInformationW, HDESK,
                    OpenInputDesktop, SetThreadDesktop, UOI_NAME,
                },
                SystemServices::POWER_REQUEST_CONTEXT_VERSION,
                Threading::{
                    GetCurrentThreadId, POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT,
                    REASON_CONTEXT_0,
                },
            },
        },
        core::{Error, HRESULT, PWSTR},
    };

    use super::{
        DISPLAY_WAKE_REASON, DesktopAccessMode, DesktopKind, DesktopSwitchPolicy,
        DesktopSwitchResult, decode_uoi_name_utf16,
    };

    const STANDARD_DESKTOP_RIGHTS: DESKTOP_ACCESS_FLAGS = DESKTOP_ACCESS_FLAGS(
        DESKTOP_READOBJECTS.0
            | DESKTOP_WRITEOBJECTS.0
            | DESKTOP_SWITCHDESKTOP.0
            | DESKTOP_ENUMERATE.0
            | DESKTOP_HOOKCONTROL.0
            | DESKTOP_CREATEWINDOW.0
            | DESKTOP_CREATEMENU.0,
    );

    /// RAII wrapper ensuring temporary `HDESK` handles are never leaked on early return.
    struct OwnedDesktop(Option<HDESK>);

    impl OwnedDesktop {
        fn new(handle: HDESK) -> Self {
            Self(Some(handle))
        }

        fn handle(&self) -> HDESK {
            self.0.expect("OwnedDesktop handle already consumed")
        }

        fn into_raw(mut self) -> HDESK {
            self.0.take().expect("OwnedDesktop handle already consumed")
        }
    }

    impl Drop for OwnedDesktop {
        fn drop(&mut self) {
            if let Some(handle) = self.0.take() {
                unsafe {
                    let _ = CloseDesktop(handle);
                }
            }
        }
    }

    fn is_access_denied(error: &Error) -> bool {
        let code = error.code();
        code == E_ACCESSDENIED || code == HRESULT::from_win32(ERROR_ACCESS_DENIED.0)
    }

    fn is_insufficient_buffer(error: &Error) -> bool {
        error.code() == HRESULT::from_win32(ERROR_INSUFFICIENT_BUFFER.0)
    }

    fn is_busy(error: &Error) -> bool {
        error.code() == HRESULT::from_win32(ERROR_BUSY.0)
    }

    fn win32_error(op: &str, error: Error) -> io::Error {
        let kind = if is_access_denied(&error) {
            io::ErrorKind::PermissionDenied
        } else {
            io::ErrorKind::Other
        };
        let suffix = if is_busy(&error) {
            " (thread owns a window or hook; SetThreadDesktop requires a windowless/hookless thread)"
        } else {
            ""
        };
        io::Error::new(
            kind,
            format!(
                "{op}: {error} (HRESULT {:#010x}){suffix}",
                error.code().0 as u32
            ),
        )
    }

    fn open_input_desktop_handle() -> io::Result<(OwnedDesktop, DesktopAccessMode)> {
        match unsafe {
            OpenInputDesktop(
                DF_ALLOWOTHERACCOUNTHOOK,
                false,
                DESKTOP_ACCESS_FLAGS(GENERIC_ALL.0),
            )
        } {
            Ok(handle) => Ok((OwnedDesktop::new(handle), DesktopAccessMode::GenericAll)),
            Err(primary_err) if is_access_denied(&primary_err) => {
                // Unprivileged Medium-IL standalone processes may be denied WRITE_DAC /
                // WRITE_OWNER inside GENERIC_ALL on the Default desktop; retry with
                // standard interactive desktop rights before reporting PermissionDenied.
                match unsafe {
                    OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, STANDARD_DESKTOP_RIGHTS)
                } {
                    Ok(handle) => Ok((
                        OwnedDesktop::new(handle),
                        DesktopAccessMode::StandardRights,
                    )),
                    Err(fallback_err) => Err(win32_error("OpenInputDesktop", fallback_err)),
                }
            }
            Err(error) => Err(win32_error("OpenInputDesktop", error)),
        }
    }

    fn query_desktop_name(handle: HDESK) -> io::Result<String> {
        let mut stack_buf = [0u16; 256];
        let mut needed: u32 = 0;
        let first = unsafe {
            GetUserObjectInformationW(
                HANDLE(handle.0),
                UOI_NAME,
                Some(stack_buf.as_mut_ptr().cast::<c_void>()),
                (stack_buf.len() * size_of::<u16>()) as u32,
                Some(&mut needed),
            )
        };
        match first {
            Ok(()) => {
                let units = ((needed as usize) / size_of::<u16>()).min(stack_buf.len());
                Ok(decode_uoi_name_utf16(&stack_buf[..units]))
            }
            Err(err) if is_insufficient_buffer(&err) && needed > 0 => {
                let unit_count = (needed as usize).div_ceil(size_of::<u16>());
                let mut heap_buf = vec![0u16; unit_count];
                let mut written: u32 = 0;
                unsafe {
                    GetUserObjectInformationW(
                        HANDLE(handle.0),
                        UOI_NAME,
                        Some(heap_buf.as_mut_ptr().cast::<c_void>()),
                        (heap_buf.len() * size_of::<u16>()) as u32,
                        Some(&mut written),
                    )
                }
                .map_err(|e| win32_error("GetUserObjectInformationW(UOI_NAME)", e))?;
                let units = ((written as usize) / size_of::<u16>()).min(heap_buf.len());
                Ok(decode_uoi_name_utf16(&heap_buf[..units]))
            }
            Err(err) => Err(win32_error("GetUserObjectInformationW(UOI_NAME)", err)),
        }
    }

    /// Thread-affine helper that keeps a windowless, hookless worker thread bound
    /// to Windows' currently active input desktop (`Default`, `Winlogon`, `Screen-saver`).
    ///
    /// Restores the thread's original desktop and closes the held `HDESK` on `Drop`
    /// so no desktop handle is ever leaked even on long-lived worker threads.
    pub struct InputDesktopBinder {
        policy: DesktopSwitchPolicy,
        original_desktop: Option<HDESK>,
        current_desktop: Option<HDESK>,
        current_kind: Option<DesktopKind>,
        current_name: Option<String>,
        /// `SetThreadDesktop` binds the calling OS thread; prevent cross-thread moves.
        _thread: PhantomData<Rc<()>>,
    }

    impl InputDesktopBinder {
        /// Create a new binder with an explicit [`DesktopSwitchPolicy`].
        pub fn new(policy: DesktopSwitchPolicy) -> Self {
            // `GetThreadDesktop` returns a system-owned handle that must NOT be closed.
            let original_desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok();
            Self {
                policy,
                original_desktop,
                current_desktop: None,
                current_kind: None,
                current_name: None,
                _thread: PhantomData,
            }
        }

        /// Create a binder configured for the privileged Session N `SYSTEM` Desktop agent.
        pub fn for_service_agent() -> Self {
            Self::new(DesktopSwitchPolicy::service_agent())
        }

        /// Create a binder configured for unprivileged standalone mode.
        pub fn for_standalone() -> Self {
            Self::new(DesktopSwitchPolicy::standalone())
        }

        pub fn policy(&self) -> DesktopSwitchPolicy {
            self.policy
        }

        pub fn current_kind(&self) -> Option<&DesktopKind> {
            self.current_kind.as_ref()
        }

        pub fn current_name(&self) -> Option<&str> {
            self.current_name.as_deref()
        }

        /// Query the active input desktop name without switching the calling thread.
        pub fn query_active_desktop() -> io::Result<(DesktopKind, String)> {
            let hdesk = unsafe {
                OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS)
            }
            .map_err(|e| win32_error("OpenInputDesktop(read)", e))?;
            let owned = OwnedDesktop::new(hdesk);
            let name = query_desktop_name(owned.handle())?;
            let kind = DesktopKind::from_desktop_name(&name);
            Ok((kind, name))
        }

        /// Bind to the active input desktop only if it has not been bound yet or
        /// the active desktop name/kind changed.
        pub fn sync(&mut self) -> io::Result<DesktopSwitchResult> {
            self.ensure_bound(false)
        }

        /// Unconditionally open the active input desktop and call `SetThreadDesktop`,
        /// even if the desktop name matches (used after `DXGI_ERROR_ACCESS_LOST` /
        /// `E_ACCESSDENIED` when a transient UAC or session transition occurred).
        pub fn force_rebind(&mut self) -> io::Result<DesktopSwitchResult> {
            self.ensure_bound(true)
        }

        /// Ensure the calling thread is bound to the current input desktop.
        pub fn ensure_bound(&mut self, force: bool) -> io::Result<DesktopSwitchResult> {
            let (owned, access_mode) = open_input_desktop_handle()?;
            let name = query_desktop_name(owned.handle())?;
            let kind = DesktopKind::from_desktop_name(&name);
            let previous = self.current_kind.clone();

            if !self.policy.is_desktop_allowed(&kind) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "desktop switch policy forbids binding to secure desktop '{name}' ({kind})"
                    ),
                ));
            }

            let name_changed = self.current_name.as_deref() != Some(name.as_str());
            let should_switch =
                self.policy.should_bind(previous.as_ref(), &kind, force) || name_changed;

            if !should_switch {
                // `owned` drops here and closes the temporary probe handle cleanly.
                return Ok(DesktopSwitchResult {
                    previous,
                    current: kind,
                    desktop_name: name,
                    switched: false,
                    access_mode,
                });
            }

            if self.original_desktop.is_none() {
                return Err(io::Error::other(
                    "cannot bind input desktop without a restorable original thread desktop",
                ));
            }

            // Switch thread desktop BEFORE closing the previous `HDESK`, because
            // `CloseDesktop` returns `ERROR_BUSY` while the desktop is still active
            // on the calling thread.
            unsafe { SetThreadDesktop(owned.handle()) }
                .map_err(|e| win32_error("SetThreadDesktop", e))?;

            let new_handle = owned.into_raw();
            if let Some(old_handle) = self.current_desktop.replace(new_handle) {
                unsafe {
                    let _ = CloseDesktop(old_handle);
                }
            }
            self.current_kind = Some(kind.clone());
            self.current_name = Some(name.clone());

            Ok(DesktopSwitchResult {
                previous,
                current: kind,
                desktop_name: name,
                switched: true,
                access_mode,
            })
        }
    }

    impl Drop for InputDesktopBinder {
        fn drop(&mut self) {
            if let Some(active) = self.current_desktop.take() {
                // Restore the thread's original desktop first so `CloseDesktop`
                // does not fail with `ERROR_BUSY` when the thread continues running.
                let restored = match self.original_desktop {
                    Some(original) => unsafe { SetThreadDesktop(original) }.is_ok(),
                    None => false,
                };
                if restored {
                    unsafe {
                        let _ = CloseDesktop(active);
                    }
                } else {
                    eprintln!(
                        "MioCube could not restore original thread desktop on InputDesktopBinder drop; retaining active desktop handle"
                    );
                }
            }
        }
    }

    /// Pulse the Windows display and system idle timers once to wake a
    /// DPMS / Modern Standby screen-off monitor.
    pub fn pulse_display_wake() -> io::Result<()> {
        let prev = unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
        if prev == EXECUTION_STATE(0) {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// RAII guard holding a Windows kernel power request (`PowerRequestDisplayRequired`,
    /// plus best-effort `PowerRequestSystemRequired`) for the lifetime of an active
    /// remote desktop stream so the host display wakes and stays awake across secure
    /// desktop transitions.
    pub struct DisplayWakeGuard {
        handle: HANDLE,
        system_required: bool,
    }

    // Kernel power request handles created by `PowerCreateRequest` are process-scoped
    // and safe to clear/close from any thread.
    unsafe impl Send for DisplayWakeGuard {}

    impl DisplayWakeGuard {
        /// Acquire a display-wake power request with the default MioCube reason string.
        pub fn acquire() -> io::Result<Self> {
            Self::acquire_with_reason(DISPLAY_WAKE_REASON)
        }

        /// Acquire a display-wake power request with a custom diagnostic reason string.
        pub fn acquire_with_reason(reason: &str) -> io::Result<Self> {
            let mut wide: Vec<u16> = reason.encode_utf16().chain([0]).collect();
            let context = REASON_CONTEXT {
                Version: POWER_REQUEST_CONTEXT_VERSION,
                Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
                Reason: REASON_CONTEXT_0 {
                    SimpleReasonString: PWSTR(wide.as_mut_ptr()),
                },
            };
            let handle = unsafe { PowerCreateRequest(&context) }
                .map_err(|e| win32_error("PowerCreateRequest", e))?;

            if let Err(error) = unsafe { PowerSetRequest(handle, PowerRequestDisplayRequired) } {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return Err(win32_error(
                    "PowerSetRequest(PowerRequestDisplayRequired)",
                    error,
                ));
            }

            let system_required =
                unsafe { PowerSetRequest(handle, PowerRequestSystemRequired) }.is_ok();

            // Also reset the display/system idle timers immediately to nudge
            // DPMS / Modern Standby screen-off panels awake.
            let _ = pulse_display_wake();

            Ok(Self {
                handle,
                system_required,
            })
        }

        /// Re-pulse `SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED)`
        /// while this guard is active.
        pub fn pulse(&self) -> io::Result<()> {
            pulse_display_wake()
        }
    }

    impl Drop for DisplayWakeGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = PowerClearRequest(self.handle, PowerRequestDisplayRequired);
                if self.system_required {
                    let _ = PowerClearRequest(self.handle, PowerRequestSystemRequired);
                }
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(windows)]
pub use win32::{DisplayWakeGuard, InputDesktopBinder, pulse_display_wake};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_kind_classifies_standard_and_custom_names_case_insensitively() {
        assert_eq!(DesktopKind::from_desktop_name("Default"), DesktopKind::Default);
        assert_eq!(
            DesktopKind::from_desktop_name("  default\0\0 "),
            DesktopKind::Default
        );
        assert!(!DesktopKind::Default.is_secure());

        assert_eq!(
            DesktopKind::from_desktop_name("Winlogon"),
            DesktopKind::Winlogon
        );
        assert_eq!(
            DesktopKind::from_desktop_name("WINLOGON\0"),
            DesktopKind::Winlogon
        );
        assert!(DesktopKind::Winlogon.is_secure());

        assert_eq!(
            DesktopKind::from_desktop_name("Screen-saver"),
            DesktopKind::ScreenSaver
        );
        assert_eq!(
            DesktopKind::from_desktop_name("ScreenSaver"),
            DesktopKind::ScreenSaver
        );
        assert!(DesktopKind::ScreenSaver.is_secure());

        assert_eq!(
            DesktopKind::from_desktop_name("CustomDesk\0"),
            DesktopKind::Other("CustomDesk".into())
        );
        assert!(!DesktopKind::Other("CustomDesk".into()).is_secure());
    }

    #[test]
    fn decode_uoi_name_stops_at_first_nul_and_handles_missing_terminator() {
        let with_nul: Vec<u16> = "Winlogon\0garbage".encode_utf16().collect();
        assert_eq!(decode_uoi_name_utf16(&with_nul), "Winlogon");

        let without_nul: Vec<u16> = "Default".encode_utf16().collect();
        assert_eq!(decode_uoi_name_utf16(&without_nul), "Default");

        assert_eq!(decode_uoi_name_utf16(&[]), "");
    }

    #[test]
    fn service_agent_policy_follows_default_winlogon_and_screensaver_transitions() {
        let policy = DesktopSwitchPolicy::service_agent();
        assert!(policy.allow_secure_desktops);

        assert_eq!(
            policy.classify_transition(None, &DesktopKind::Default),
            DesktopTransition::Initial
        );
        assert!(policy.should_bind(None, &DesktopKind::Default, false));

        assert_eq!(
            policy.classify_transition(Some(&DesktopKind::Default), &DesktopKind::Default),
            DesktopTransition::Unchanged
        );
        assert!(!policy.should_bind(Some(&DesktopKind::Default), &DesktopKind::Default, false));
        assert!(policy.should_bind(Some(&DesktopKind::Default), &DesktopKind::Default, true));

        assert_eq!(
            policy.classify_transition(Some(&DesktopKind::Default), &DesktopKind::Winlogon),
            DesktopTransition::Switched
        );
        assert!(policy.should_bind(Some(&DesktopKind::Default), &DesktopKind::Winlogon, false));

        assert_eq!(
            policy.classify_transition(Some(&DesktopKind::Winlogon), &DesktopKind::ScreenSaver),
            DesktopTransition::Switched
        );
        assert!(policy.should_bind(
            Some(&DesktopKind::Winlogon),
            &DesktopKind::ScreenSaver,
            false
        ));

        assert_eq!(
            policy.classify_transition(Some(&DesktopKind::Winlogon), &DesktopKind::Default),
            DesktopTransition::Switched
        );
    }

    #[test]
    fn standalone_policy_allows_default_but_blocks_secure_desktops() {
        let policy = DesktopSwitchPolicy::standalone();
        assert!(!policy.allow_secure_desktops);

        assert!(policy.is_desktop_allowed(&DesktopKind::Default));
        assert!(!policy.is_desktop_allowed(&DesktopKind::Winlogon));
        assert!(!policy.is_desktop_allowed(&DesktopKind::ScreenSaver));
        assert!(!policy.is_desktop_allowed(&DesktopKind::Other("Custom".into())));

        assert_eq!(
            policy.classify_transition(Some(&DesktopKind::Default), &DesktopKind::Winlogon),
            DesktopTransition::BlockedByPolicy
        );
        assert!(!policy.should_bind(Some(&DesktopKind::Default), &DesktopKind::Winlogon, true));
    }

    #[test]
    fn rebind_error_classifier_matches_dxgi_access_lost_and_e_accessdenied() {
        let policy = DesktopSwitchPolicy::service_agent();

        assert!(policy.should_rebind_for_error(
            io::ErrorKind::ConnectionReset,
            Some(DXGI_ERROR_ACCESS_LOST_HR)
        ));
        assert!(policy.should_rebind_for_error(io::ErrorKind::Other, Some(DXGI_ERROR_ACCESS_LOST_HR)));
        assert!(policy.should_rebind_for_error(io::ErrorKind::Other, Some(E_ACCESSDENIED_HR)));
        assert!(policy.should_rebind_for_error(io::ErrorKind::PermissionDenied, None));
        assert!(policy.should_rebind_for_error(io::ErrorKind::ConnectionReset, None));

        assert!(!policy.should_rebind_for_error(io::ErrorKind::TimedOut, None));
        assert!(!policy.should_rebind_for_error(io::ErrorKind::InvalidInput, Some(0)));
    }

    #[test]
    fn desktop_switch_result_reports_kind_change_and_roundtrips_json() {
        let switched = DesktopSwitchResult {
            previous: Some(DesktopKind::Default),
            current: DesktopKind::Winlogon,
            desktop_name: "Winlogon".into(),
            switched: true,
            access_mode: DesktopAccessMode::GenericAll,
        };
        assert!(switched.kind_changed());

        let initial = DesktopSwitchResult {
            previous: None,
            current: DesktopKind::Default,
            desktop_name: "Default".into(),
            switched: true,
            access_mode: DesktopAccessMode::StandardRights,
        };
        assert!(!initial.kind_changed());

        let json = serde_json::to_string(&switched).expect("serialize result");
        let parsed: DesktopSwitchResult = serde_json::from_str(&json).expect("deserialize result");
        assert_eq!(parsed, switched);
    }
}
