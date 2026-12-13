use std::collections::BTreeSet;

#[cfg(test)]
use tokio::sync::watch;

#[cfg(test)]
use super::Codec;
use super::{MouseButton, ViewerEvent};

#[cfg(test)]
pub(super) struct BarCodecChoice {
    codec: Codec,
    nsh_at_choice: watch::Receiver<Option<Codec>>,
}

#[cfg(test)]
impl BarCodecChoice {
    pub fn new(codec: Codec, nsh: &watch::Receiver<Option<Codec>>) -> Self {
        let mut nsh_at_choice = nsh.clone();
        nsh_at_choice.mark_unchanged();
        Self {
            codec,
            nsh_at_choice,
        }
    }

    pub fn current(&self) -> Option<Codec> {
        // The watch version also detects selecting the same codec again in NSH.
        let nsh = self.nsh_at_choice.borrow();
        (nsh.is_some() && matches!(self.nsh_at_choice.has_changed(), Ok(false)))
            .then_some(self.codec)
    }
}

/// Input owned by a single media epoch. Releases never synthesize presses,
/// and use the same order at the window, on retirement, and at the receiver.
#[derive(Default)]
pub(crate) struct HeldControls {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<MouseButton>,
}

impl HeldControls {
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    pub fn contains(&self, event: ViewerEvent) -> bool {
        match event {
            ViewerEvent::Key { usage, .. } => self.keys.contains(&usage),
            ViewerEvent::Button { button, .. } => self.buttons.contains(&button),
            _ => false,
        }
    }

    pub fn record(&mut self, event: ViewerEvent) {
        match event {
            ViewerEvent::ReleaseInput => *self = Self::default(),
            ViewerEvent::Key { usage, down: true } => {
                self.keys.insert(usage);
            }
            ViewerEvent::Key { usage, down: false } => {
                self.keys.remove(&usage);
            }
            ViewerEvent::Button { button, down: true } => {
                self.buttons.insert(button);
            }
            ViewerEvent::Button {
                button,
                down: false,
            } => {
                self.buttons.remove(&button);
            }
            _ => {}
        }
    }

    pub fn releases(&self) -> impl Iterator<Item = ViewerEvent> + use<> {
        let keys: Vec<_> = self.keys.iter().copied().collect();
        let buttons: Vec<_> = self.buttons.iter().copied().collect();
        keys.into_iter()
            .map(|usage| ViewerEvent::Key { usage, down: false })
            .chain(buttons.into_iter().map(|button| ViewerEvent::Button {
                button,
                down: false,
            }))
    }
}

#[derive(Clone, Copy)]
pub(super) enum Boundary {
    FocusLost,
    PointerLeft,
    LocalControl,
    Cancelled,
    StreamEnded,
}

#[derive(Clone, Copy)]
pub(super) enum LocalKey {
    Grave,
    Fullscreen,
    /// `D` key of the `Ctrl+Shift+D` host display switch hotkey.
    Display,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LocalAction {
    None,
    ToggleBar,
    ToggleFullscreen,
    NextDisplay,
}

pub(super) struct ViewerInputState {
    held: HeldControls,
    local_grave: bool,
    local_display: bool,
    fullscreen: bool,
    bar_visible: bool,
}

impl Default for ViewerInputState {
    fn default() -> Self {
        Self {
            held: HeldControls::default(),
            local_grave: false,
            local_display: false,
            fullscreen: false,
            bar_visible: true,
        }
    }
}

impl ViewerInputState {
    pub fn fullscreen(&self) -> bool {
        self.fullscreen
    }

    pub fn bar_visible(&self) -> bool {
        self.bar_visible
    }

    /// Called before hit testing or mapping a Win32 key to a remote HID usage.
    /// The reserved grave press stays local through autorepeat and key-up,
    /// even if Ctrl/Alt have already been released. `Ctrl+Shift+D` follows the
    /// same rule so the host display hotkey never leaks `D` to the remote host.
    pub fn local_key(
        &mut self,
        key: LocalKey,
        down: bool,
        repeat: bool,
        ctrl_alt: bool,
        ctrl_shift: bool,
    ) -> Option<LocalAction> {
        if matches!(key, LocalKey::Display) && down && !repeat {
            self.local_display = false;
        }
        // The break may have gone to another window after a focus change.
        if matches!(key, LocalKey::Grave) && down && !repeat {
            self.local_grave = false;
        }
        match key {
            LocalKey::Grave if self.local_grave => {
                self.local_grave = down;
                Some(LocalAction::None)
            }
            LocalKey::Grave if down && ctrl_alt && !repeat => {
                self.local_grave = true;
                Some(LocalAction::ToggleBar)
            }
            LocalKey::Grave if down && ctrl_alt => Some(LocalAction::None),
            LocalKey::Grave => None,
            LocalKey::Display if self.local_display => {
                self.local_display = down;
                Some(LocalAction::None)
            }
            LocalKey::Display if down && ctrl_shift && !repeat => {
                self.local_display = true;
                Some(LocalAction::NextDisplay)
            }
            LocalKey::Display if down && ctrl_shift => Some(LocalAction::None),
            LocalKey::Display => None,
            LocalKey::Fullscreen if down && !repeat => Some(LocalAction::ToggleFullscreen),
            LocalKey::Fullscreen => Some(LocalAction::None),
        }
    }

    pub fn set_fullscreen(&mut self, fullscreen: bool) {
        self.fullscreen = fullscreen;
        self.bar_visible = !fullscreen;
    }

    pub fn toggle_bar(&mut self) {
        self.bar_visible = !self.bar_visible;
    }

    pub fn key(&mut self, usage: u16, down: bool, repeat: bool) -> Option<ViewerEvent> {
        let event = ViewerEvent::Key { usage, down };
        let held = self.held.contains(event.clone());
        let forward = if down { held == repeat } else { held };
        if !forward {
            return None;
        }
        self.held.record(event.clone());
        Some(event)
    }

    /// Whether the keyboard usage is currently held down on the remote host.
    pub fn key_held(&self, usage: u16) -> bool {
        self.held.contains(ViewerEvent::Key { usage, down: true })
    }

    pub fn button_held(&self, button: MouseButton) -> bool {
        self.held.contains(ViewerEvent::Button {
            button,
            down: false,
        })
    }

    pub fn button(&mut self, button: MouseButton, down: bool) -> Option<ViewerEvent> {
        if self.button_held(button) == down {
            return None;
        }
        let event = ViewerEvent::Button { button, down };
        self.held.record(event.clone());
        Some(event)
    }

    pub fn boundary(&mut self, _boundary: Boundary) -> impl Iterator<Item = ViewerEvent> + use<> {
        std::mem::take(&mut self.held).releases()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_stream_newer_nsh_choice_invalidates_older_bar_choice() {
        let (nsh, requested) = watch::channel(Some(Codec::Av1));
        let stale_bar = BarCodecChoice::new(Codec::Hevc, &requested);
        assert_eq!(stale_bar.current(), Some(Codec::Hevc));
        nsh.send_replace(Some(Codec::Av1));
        assert_eq!(stale_bar.current(), None);
        let next_bar = BarCodecChoice::new(Codec::H264, &requested);
        assert_eq!(next_bar.current(), Some(Codec::H264));
        nsh.send_replace(None);
        assert_eq!(next_bar.current(), None);
    }

    fn key(usage: u16, down: bool) -> ViewerEvent {
        ViewerEvent::Key { usage, down }
    }

    fn button(button: MouseButton, down: bool) -> ViewerEvent {
        ViewerEvent::Button { button, down }
    }

    fn hold(input: &mut ViewerInputState) -> Vec<ViewerEvent> {
        for usage in [0xe6, 0x07, 0xe0, 0xe1, 0x04] {
            assert_eq!(input.key(usage, true, false), Some(key(usage, true)));
        }
        for which in [MouseButton::Right, MouseButton::Left, MouseButton::Middle] {
            assert_eq!(input.button(which, true), Some(button(which, true)));
        }
        vec![
            key(0x04, false),
            key(0x07, false),
            key(0xe0, false),
            key(0xe1, false),
            key(0xe6, false),
            button(MouseButton::Left, false),
            button(MouseButton::Middle, false),
            button(MouseButton::Right, false),
        ]
    }

    #[test]
    fn desktop_stream_escape_is_local_through_release_and_autorepeat() {
        let mut input = ViewerInputState::default();
        let expected = hold(&mut input);
        assert_eq!(
            input.local_key(LocalKey::Grave, true, false, true, false),
            Some(LocalAction::ToggleBar)
        );
        assert_eq!(
            input.boundary(Boundary::LocalControl).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            input.local_key(LocalKey::Grave, true, true, false, false),
            Some(LocalAction::None)
        );
        assert_eq!(
            input.local_key(LocalKey::Grave, false, false, false, false),
            Some(LocalAction::None)
        );
        assert_eq!(
            input.local_key(LocalKey::Grave, true, false, false, false),
            None
        );
        assert_eq!(input.key(0x35, true, false), Some(key(0x35, true)));
        assert_eq!(input.key(0x35, false, false), Some(key(0x35, false)));
    }

    #[test]
    fn desktop_stream_ctrl_shift_d_is_local_and_never_reaches_host() {
        let mut input = ViewerInputState::default();
        // Plain `D` (or Ctrl+D) is ordinary remote input.
        assert_eq!(
            input.local_key(LocalKey::Display, true, false, false, false),
            None
        );
        assert_eq!(
            input.local_key(LocalKey::Display, false, false, false, false),
            None
        );
        let expected = hold(&mut input);
        assert_eq!(
            input.local_key(LocalKey::Display, true, false, false, true),
            Some(LocalAction::NextDisplay)
        );
        assert_eq!(
            input.boundary(Boundary::LocalControl).collect::<Vec<_>>(),
            expected
        );
        // Auto-repeat and key-up stay local even after Ctrl/Shift were released.
        assert_eq!(
            input.local_key(LocalKey::Display, true, true, false, true),
            Some(LocalAction::None)
        );
        assert_eq!(
            input.local_key(LocalKey::Display, true, true, false, false),
            Some(LocalAction::None)
        );
        assert_eq!(
            input.local_key(LocalKey::Display, false, false, false, false),
            Some(LocalAction::None)
        );
        assert_eq!(
            input.local_key(LocalKey::Display, false, false, false, false),
            None
        );
        // A repeat while Ctrl+Shift stay held does not cycle twice.
        assert_eq!(
            input.local_key(LocalKey::Display, true, false, false, true),
            Some(LocalAction::NextDisplay)
        );
        assert_eq!(
            input.local_key(LocalKey::Display, true, true, false, true),
            Some(LocalAction::None)
        );
    }

    #[test]
    fn desktop_stream_exit_boundaries_release_every_hold_once() {
        for boundary in [
            Boundary::FocusLost,
            Boundary::PointerLeft,
            Boundary::LocalControl,
            Boundary::Cancelled,
            Boundary::StreamEnded,
        ] {
            let mut input = ViewerInputState::default();
            let expected = hold(&mut input);
            assert_eq!(input.boundary(boundary).collect::<Vec<_>>(), expected);
            assert_eq!(input.boundary(boundary).count(), 0);
            assert_eq!(input.key(0x04, true, true), None);
            assert_eq!(input.key(0xe0, false, false), None);
            assert_eq!(input.button(MouseButton::Left, false), None);
            assert_eq!(input.key(0x04, true, false), Some(key(0x04, true)));
        }
    }

    #[test]
    fn desktop_stream_fullscreen_pointer_leave_releases_every_hold_once() {
        let mut input = ViewerInputState::default();
        input.set_fullscreen(true);
        let expected = hold(&mut input);
        assert_eq!(
            input.boundary(Boundary::PointerLeft).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(input.boundary(Boundary::PointerLeft).count(), 0);
        assert_eq!(input.key(0xe0, false, false), None);
        assert_eq!(input.button(MouseButton::Left, false), None);
        assert_eq!(input.key(0x04, true, true), None);
        assert_eq!(input.key(0x04, true, false), Some(key(0x04, true)));
        assert!(input.fullscreen());
    }

    #[test]
    fn desktop_stream_fullscreen_and_bar_leave_input_under_local_control() {
        let mut input = ViewerInputState::default();
        assert!(!input.fullscreen() && input.bar_visible());
        assert_eq!(
            input.local_key(LocalKey::Fullscreen, true, false, false, false),
            Some(LocalAction::ToggleFullscreen)
        );
        input.set_fullscreen(true);
        assert!(input.fullscreen() && !input.bar_visible());
        let expected = hold(&mut input);
        assert_eq!(
            input.local_key(LocalKey::Grave, true, false, true, false),
            Some(LocalAction::ToggleBar)
        );
        assert_eq!(
            input.boundary(Boundary::LocalControl).collect::<Vec<_>>(),
            expected
        );
        input.toggle_bar();
        assert!(input.fullscreen() && input.bar_visible());
        assert_eq!(
            input.local_key(LocalKey::Grave, false, false, false, false),
            Some(LocalAction::None)
        );
        input.toggle_bar();
        assert!(input.fullscreen() && !input.bar_visible());
        input.set_fullscreen(false);
        assert!(!input.fullscreen() && input.bar_visible());
    }
}
