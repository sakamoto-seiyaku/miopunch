//! Immersive system-key routing for the desktop stream viewer.
//!
//! Pure state machine behind the viewer's `WH_KEYBOARD_LL` hook. The hook
//! callback feeds every event to [`decide_ll_keyboard_event`] and acts on the
//! returned [`LlKeyDecision`]; it contains no Win32 calls itself.
//!
//! Rules:
//! * `Ctrl+Alt+~` is the local escape key. While the viewer is focused it is
//!   always intercepted, with Immersive on or off, and never forwarded.
//! * Only while focused *and* Immersive is on are `Win`, `Alt+Tab` and
//!   `Alt+Esc` intercepted, so the shell does not act on them; the caller
//!   forwards them to the remote host.
//! * Otherwise everything passes through to local Windows untouched. An
//!   unfocused viewer never steals keys from other applications.
//! * Key-up symmetry: a key-up is intercepted if and only if its key-down was,
//!   so neither local Windows nor the remote host is left with a stuck key.
//!
//! The caller must pass events carrying `LLKHF_INJECTED` straight through (the
//! viewer's own `SendInput` replays) before consulting this state.

use std::collections::BTreeSet;

pub const VK_TAB: u32 = 0x09;
pub const VK_ESCAPE: u32 = 0x1B;
pub const VK_SHIFT: u32 = 0x10;
pub const VK_CONTROL: u32 = 0x11;
pub const VK_MENU: u32 = 0x12;
pub const VK_LWIN: u32 = 0x5B;
pub const VK_RWIN: u32 = 0x5C;
pub const VK_LSHIFT: u32 = 0xA0;
pub const VK_RSHIFT: u32 = 0xA1;
pub const VK_LCONTROL: u32 = 0xA2;
pub const VK_RCONTROL: u32 = 0xA3;
pub const VK_LMENU: u32 = 0xA4;
pub const VK_RMENU: u32 = 0xA5;
/// The `` ` ~ `` key on US layouts.
pub const VK_OEM_3: u32 = 0xC0;

/// What the low-level hook callback must do with one keyboard event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LlKeyDecision {
    /// Call `CallNextHookEx`: local Windows and the viewer window see the key.
    PassThrough,
    /// Consume locally and send the key (down or up as reported) to the remote
    /// host.
    InterceptForward,
    /// Consume locally and forward nothing (escape key repeat and key-up).
    Swallow,
    /// Consume locally. The caller releases every remote held key and button
    /// (`Boundary::LocalControl`), exits Immersive and toggles the control bar.
    /// Immersive is already off and the intercepted set is already drained in
    /// the state when returned.
    EscapeTriggered,
}

/// Physical modifier state sampled when the hook is (re)installed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PhysicalModifiers {
    pub ctrl_left: bool,
    pub ctrl_right: bool,
    pub alt_left: bool,
    pub alt_right: bool,
    pub win_left: bool,
    pub win_right: bool,
    pub shift_left: bool,
    pub shift_right: bool,
}

#[derive(Debug, Default)]
pub struct ImmersiveKeyState {
    focused: bool,
    immersive_enabled: bool,
    ctrl_left: bool,
    ctrl_right: bool,
    alt_left: bool,
    alt_right: bool,
    win_left: bool,
    win_right: bool,
    shift_left: bool,
    shift_right: bool,
    /// Keys whose down was intercepted and forwarded; their up must follow.
    intercepted: BTreeSet<u32>,
    /// System-key candidates whose down was passed through to local Windows;
    /// their auto-repeats and key-up must stay local until released so focus,
    /// Immersive, or modifier changes mid-hold never steal a key-up.
    passed_through: BTreeSet<u32>,
    /// The escape key is physically held and its down was consumed.
    escape_held: bool,
}

impl ImmersiveKeyState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_focused(&self) -> bool {
        self.focused
    }

    pub fn is_immersive(&self) -> bool {
        self.immersive_enabled
    }

    pub fn ctrl_down(&self) -> bool {
        self.ctrl_left || self.ctrl_right
    }

    pub fn alt_down(&self) -> bool {
        self.alt_left || self.alt_right
    }

    pub fn win_down(&self) -> bool {
        self.win_left || self.win_right
    }

    pub fn shift_down(&self) -> bool {
        self.shift_left || self.shift_right
    }

    /// Whether an intercepted key is still held (needs a remote key-up).
    pub fn has_intercepted_keys(&self) -> bool {
        !self.intercepted.is_empty()
    }

    /// Window focus changed. Losing focus drops intercepted keys and returns
    /// them (ascending virtual-key order) so the caller can send remote
    /// key-ups. Local Windows never saw their key-downs, so nothing is stuck
    /// locally.
    pub fn set_focused(&mut self, focused: bool) -> Vec<u32> {
        self.focused = focused;
        if focused {
            return Vec::new();
        }
        self.escape_held = false;
        self.drain_intercepted()
    }

    /// Immersive toggled from the control bar. Turning it off releases the
    /// intercepted keys exactly like losing focus.
    pub fn set_immersive(&mut self, enabled: bool) -> Vec<u32> {
        self.immersive_enabled = enabled;
        if enabled {
            return Vec::new();
        }
        self.drain_intercepted()
    }

    /// Forget every tracked modifier and the held escape key. The hook sees no
    /// events while uninstalled, so what it remembered would go stale (a
    /// modifier released meanwhile would stay "down"). Intercepted keys are
    /// returned for remote key-ups, like [`Self::set_focused`].
    pub fn reset_modifiers(&mut self) -> Vec<u32> {
        self.ctrl_left = false;
        self.ctrl_right = false;
        self.alt_left = false;
        self.alt_right = false;
        self.win_left = false;
        self.win_right = false;
        self.shift_left = false;
        self.shift_right = false;
        self.passed_through.clear();
        self.escape_held = false;
        self.drain_intercepted()
    }

    /// Seed the modifiers from the physical keyboard (hook installation).
    pub fn sync_modifiers(&mut self, physical: PhysicalModifiers) {
        self.ctrl_left = physical.ctrl_left;
        self.ctrl_right = physical.ctrl_right;
        self.alt_left = physical.alt_left;
        self.alt_right = physical.alt_right;
        self.win_left = physical.win_left;
        self.win_right = physical.win_right;
        self.shift_left = physical.shift_left;
        self.shift_right = physical.shift_right;
        if physical.win_left {
            self.passed_through.insert(VK_LWIN);
        } else {
            self.passed_through.remove(&VK_LWIN);
        }
        if physical.win_right {
            self.passed_through.insert(VK_RWIN);
        } else {
            self.passed_through.remove(&VK_RWIN);
        }
    }

    fn drain_intercepted(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.intercepted).into_iter().collect()
    }

    fn track_modifier(&mut self, vk: u32, extended: bool, down: bool) {
        match vk {
            VK_LCONTROL => self.ctrl_left = down,
            VK_RCONTROL => self.ctrl_right = down,
            VK_CONTROL if extended => self.ctrl_right = down,
            VK_CONTROL => self.ctrl_left = down,
            VK_LMENU => self.alt_left = down,
            VK_RMENU => self.alt_right = down,
            VK_MENU if extended => self.alt_right = down,
            VK_MENU => self.alt_left = down,
            VK_LWIN => self.win_left = down,
            VK_RWIN => self.win_right = down,
            VK_LSHIFT => self.shift_left = down,
            VK_RSHIFT => self.shift_right = down,
            VK_SHIFT => self.shift_left = down,
            _ => {}
        }
    }
}

/// Decide one low-level keyboard event.
///
/// `vk` and `extended` are `KBDLLHOOKSTRUCT::vkCode` and the `LLKHF_EXTENDED`
/// flag (the latter tells generic `VK_CONTROL`/`VK_MENU` left from right);
/// `down` is true for key-down and system key-down. The scan code is not
/// needed to decide, the parameter exists so the hook passes the event whole.
pub fn decide_ll_keyboard_event(
    state: &mut ImmersiveKeyState,
    vk: u32,
    _scan_code: u32,
    extended: bool,
    down: bool,
) -> LlKeyDecision {
    // Physical modifier state is tracked unconditionally, also when unfocused.
    state.track_modifier(vk, extended, down);

    if vk == VK_OEM_3 {
        if !down {
            state.passed_through.remove(&vk);
            if state.escape_held {
                state.escape_held = false;
                return LlKeyDecision::Swallow;
            }
            return LlKeyDecision::PassThrough;
        }
        if state.escape_held {
            // Auto-repeat of an escape press we consumed.
            return LlKeyDecision::Swallow;
        }
        if state.passed_through.contains(&vk) {
            // Auto-repeat of a locally passed-through `~` stays local so its
            // key-up is never swallowed mid-hold.
            return LlKeyDecision::PassThrough;
        }
        if state.focused && state.ctrl_down() && state.alt_down() {
            state.escape_held = true;
            state.immersive_enabled = false;
            state.drain_intercepted();
            return LlKeyDecision::EscapeTriggered;
        }
        state.passed_through.insert(vk);
        return LlKeyDecision::PassThrough;
    }

    let candidate = match vk {
        VK_LWIN | VK_RWIN => true,
        VK_TAB | VK_ESCAPE => state.alt_down(),
        _ => false,
    };
    let trackable_passthrough = matches!(vk, VK_LWIN | VK_RWIN | VK_TAB | VK_ESCAPE);

    if !down {
        state.passed_through.remove(&vk);
        // Symmetry: release exactly what was intercepted, even if focus or
        // Immersive changed in between (those paths drain the set, so a key
        // released afterwards simply passes through).
        return if state.intercepted.remove(&vk) {
            LlKeyDecision::InterceptForward
        } else {
            LlKeyDecision::PassThrough
        };
    }

    if state.intercepted.contains(&vk) {
        // Auto-repeat of an intercepted key stays intercepted.
        return LlKeyDecision::InterceptForward;
    }
    if state.passed_through.contains(&vk) {
        // Auto-repeat of a locally passed-through key stays local so local
        // Windows always receives its matching key-up.
        return LlKeyDecision::PassThrough;
    }
    if candidate && state.focused && state.immersive_enabled {
        state.intercepted.insert(vk);
        return LlKeyDecision::InterceptForward;
    }
    if trackable_passthrough {
        state.passed_through.insert(vk);
    }
    LlKeyDecision::PassThrough
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::LlKeyDecision::{EscapeTriggered, InterceptForward, PassThrough, Swallow};

    fn key(state: &mut ImmersiveKeyState, vk: u32, down: bool) -> LlKeyDecision {
        decide_ll_keyboard_event(state, vk, 0, false, down)
    }

    fn immersive_focused() -> ImmersiveKeyState {
        let mut state = ImmersiveKeyState::new();
        state.set_focused(true);
        state.set_immersive(true);
        state
    }

    fn hold_ctrl_alt(state: &mut ImmersiveKeyState) {
        assert_eq!(key(state, VK_LCONTROL, true), PassThrough);
        assert_eq!(key(state, VK_LMENU, true), PassThrough);
    }

    #[test]
    fn tracks_left_and_right_modifiers_independently() {
        let mut state = ImmersiveKeyState::new();
        key(&mut state, VK_LCONTROL, true);
        key(&mut state, VK_RCONTROL, true);
        key(&mut state, VK_LCONTROL, false);
        assert!(state.ctrl_down());
        key(&mut state, VK_RCONTROL, false);
        assert!(!state.ctrl_down());

        key(&mut state, VK_RMENU, true);
        assert!(state.alt_down());
        key(&mut state, VK_RMENU, false);
        assert!(!state.alt_down());

        key(&mut state, VK_LWIN, true);
        key(&mut state, VK_RWIN, true);
        key(&mut state, VK_LWIN, false);
        assert!(state.win_down());
        key(&mut state, VK_RWIN, false);
        assert!(!state.win_down());

        key(&mut state, VK_LSHIFT, true);
        assert!(state.shift_down());
        key(&mut state, VK_LSHIFT, false);
        assert!(!state.shift_down());
    }

    #[test]
    fn generic_modifier_codes_use_the_extended_flag() {
        let mut state = ImmersiveKeyState::new();
        decide_ll_keyboard_event(&mut state, VK_CONTROL, 0x1D, true, true);
        decide_ll_keyboard_event(&mut state, VK_MENU, 0x38, false, true);
        assert!(state.ctrl_down() && state.alt_down());
        decide_ll_keyboard_event(&mut state, VK_CONTROL, 0x1D, true, false);
        decide_ll_keyboard_event(&mut state, VK_MENU, 0x38, false, false);
        assert!(!state.ctrl_down() && !state.alt_down());
    }

    #[test]
    fn escape_is_intercepted_with_immersive_on_and_off() {
        for immersive in [true, false] {
            let mut state = ImmersiveKeyState::new();
            state.set_focused(true);
            state.set_immersive(immersive);
            hold_ctrl_alt(&mut state);
            assert_eq!(key(&mut state, VK_OEM_3, true), EscapeTriggered);
            assert!(!state.is_immersive());
            // Repeat and release are swallowed, never forwarded.
            assert_eq!(key(&mut state, VK_OEM_3, true), Swallow);
            assert_eq!(key(&mut state, VK_OEM_3, false), Swallow);
            // A later plain `~` is an ordinary key again.
            key(&mut state, VK_LMENU, false);
            key(&mut state, VK_LCONTROL, false);
            assert_eq!(key(&mut state, VK_OEM_3, true), PassThrough);
            assert_eq!(key(&mut state, VK_OEM_3, false), PassThrough);
        }
    }

    #[test]
    fn escape_works_with_right_hand_modifiers() {
        let mut state = ImmersiveKeyState::new();
        state.set_focused(true);
        key(&mut state, VK_RCONTROL, true);
        key(&mut state, VK_RMENU, true);
        assert_eq!(key(&mut state, VK_OEM_3, true), EscapeTriggered);
    }

    #[test]
    fn tilde_without_both_modifiers_is_not_escape() {
        let mut state = immersive_focused();
        assert_eq!(key(&mut state, VK_OEM_3, true), PassThrough);
        key(&mut state, VK_OEM_3, false);
        key(&mut state, VK_LCONTROL, true);
        assert_eq!(key(&mut state, VK_OEM_3, true), PassThrough);
        key(&mut state, VK_OEM_3, false);
        key(&mut state, VK_LCONTROL, false);
        key(&mut state, VK_LMENU, true);
        assert_eq!(key(&mut state, VK_OEM_3, true), PassThrough);
        assert!(state.is_immersive());
    }

    #[test]
    fn unfocused_viewer_does_not_steal_ctrl_alt_tilde() {
        let mut state = ImmersiveKeyState::new();
        state.set_immersive(true);
        hold_ctrl_alt(&mut state);
        assert_eq!(key(&mut state, VK_OEM_3, true), PassThrough);
        assert_eq!(key(&mut state, VK_OEM_3, false), PassThrough);
        assert!(state.is_immersive());
    }

    #[test]
    fn escape_releases_held_intercepted_keys() {
        let mut state = immersive_focused();
        assert_eq!(key(&mut state, VK_LWIN, true), InterceptForward);
        hold_ctrl_alt(&mut state);
        assert_eq!(key(&mut state, VK_TAB, true), InterceptForward);
        assert_eq!(key(&mut state, VK_OEM_3, true), EscapeTriggered);
        assert!(!state.has_intercepted_keys());
        // Their key-ups now reach local Windows, which never saw the downs.
        assert_eq!(key(&mut state, VK_LWIN, false), PassThrough);
        assert_eq!(key(&mut state, VK_TAB, false), PassThrough);
    }

    #[test]
    fn win_keys_are_forwarded_only_when_focused_and_immersive() {
        let mut state = immersive_focused();
        for vk in [VK_LWIN, VK_RWIN] {
            assert_eq!(key(&mut state, vk, true), InterceptForward);
            assert_eq!(key(&mut state, vk, true), InterceptForward); // repeat
            assert_eq!(key(&mut state, vk, false), InterceptForward);
        }
        assert!(!state.has_intercepted_keys());
    }

    #[test]
    fn alt_tab_and_alt_esc_are_forwarded_with_alt_held() {
        let mut state = immersive_focused();
        assert_eq!(key(&mut state, VK_LMENU, true), PassThrough);
        assert_eq!(key(&mut state, VK_TAB, true), InterceptForward);
        assert_eq!(key(&mut state, VK_TAB, false), InterceptForward);
        assert_eq!(key(&mut state, VK_ESCAPE, true), InterceptForward);
        assert_eq!(key(&mut state, VK_ESCAPE, false), InterceptForward);
        assert_eq!(key(&mut state, VK_LMENU, false), PassThrough);
        // Without Alt both are ordinary keys.
        assert_eq!(key(&mut state, VK_TAB, true), PassThrough);
        assert_eq!(key(&mut state, VK_TAB, false), PassThrough);
        assert_eq!(key(&mut state, VK_ESCAPE, true), PassThrough);
        assert_eq!(key(&mut state, VK_ESCAPE, false), PassThrough);
    }

    #[test]
    fn right_alt_tab_is_forwarded_too() {
        let mut state = immersive_focused();
        key(&mut state, VK_RMENU, true);
        assert_eq!(key(&mut state, VK_TAB, true), InterceptForward);
    }

    #[test]
    fn everything_passes_through_when_disabled() {
        let mut state = ImmersiveKeyState::new();
        state.set_focused(true);
        assert_eq!(key(&mut state, VK_LWIN, true), PassThrough);
        assert_eq!(key(&mut state, VK_LWIN, false), PassThrough);
        key(&mut state, VK_LMENU, true);
        assert_eq!(key(&mut state, VK_TAB, true), PassThrough);
        assert_eq!(key(&mut state, VK_ESCAPE, true), PassThrough);
    }

    #[test]
    fn everything_passes_through_when_unfocused() {
        let mut state = ImmersiveKeyState::new();
        state.set_immersive(true);
        assert_eq!(key(&mut state, VK_RWIN, true), PassThrough);
        assert_eq!(key(&mut state, VK_RWIN, false), PassThrough);
        key(&mut state, VK_RMENU, true);
        assert_eq!(key(&mut state, VK_TAB, true), PassThrough);
        assert_eq!(key(&mut state, VK_ESCAPE, true), PassThrough);
        assert!(!state.has_intercepted_keys());
    }

    #[test]
    fn up_of_a_key_pressed_before_enabling_passes_through() {
        // Win went down locally before Immersive was switched on; its up must
        // reach local Windows or the shell would see a stuck Win key.
        let mut state = ImmersiveKeyState::new();
        state.set_focused(true);
        assert_eq!(key(&mut state, VK_LWIN, true), PassThrough);
        state.set_immersive(true);
        assert_eq!(key(&mut state, VK_LWIN, false), PassThrough);
        assert!(!state.has_intercepted_keys());
    }

    #[test]
    fn focus_loss_releases_intercepted_keys_remotely() {
        let mut state = immersive_focused();
        key(&mut state, VK_LMENU, true);
        assert_eq!(key(&mut state, VK_TAB, true), InterceptForward);
        assert_eq!(key(&mut state, VK_RWIN, true), InterceptForward);
        assert_eq!(state.set_focused(false), vec![VK_TAB, VK_RWIN]);
        assert!(!state.has_intercepted_keys());
        // Releases while unfocused go to local Windows, no remote duplicates.
        assert_eq!(key(&mut state, VK_RWIN, false), PassThrough);
        assert_eq!(key(&mut state, VK_TAB, false), PassThrough);
        assert_eq!(key(&mut state, VK_LMENU, false), PassThrough);
        assert!(!state.alt_down());
        // Regaining focus does not resurrect old state.
        assert!(state.set_focused(true).is_empty());
        assert_eq!(key(&mut state, VK_TAB, false), PassThrough);
    }

    #[test]
    fn disabling_immersive_releases_intercepted_keys() {
        let mut state = immersive_focused();
        assert_eq!(key(&mut state, VK_LWIN, true), InterceptForward);
        assert_eq!(state.set_immersive(false), vec![VK_LWIN]);
        assert_eq!(key(&mut state, VK_LWIN, false), PassThrough);
        assert!(state.set_immersive(true).is_empty());
    }

    #[test]
    fn focus_loss_clears_held_escape_key() {
        let mut state = ImmersiveKeyState::new();
        state.set_focused(true);
        hold_ctrl_alt(&mut state);
        assert_eq!(key(&mut state, VK_OEM_3, true), EscapeTriggered);
        state.set_focused(false);
        key(&mut state, VK_LMENU, false);
        key(&mut state, VK_LCONTROL, false);
        assert_eq!(key(&mut state, VK_OEM_3, false), PassThrough);
    }

    #[test]
    fn alt_released_before_tab_still_forwards_tab_up() {
        let mut state = immersive_focused();
        key(&mut state, VK_LMENU, true);
        assert_eq!(key(&mut state, VK_TAB, true), InterceptForward);
        key(&mut state, VK_LMENU, false);
        assert_eq!(key(&mut state, VK_TAB, false), InterceptForward);
        assert!(!state.has_intercepted_keys());
    }

    /// What `uninstall_hook` + `install_hook` do around an escape.
    fn uninstall_reinstall(state: &mut ImmersiveKeyState, physical: PhysicalModifiers) {
        state.reset_modifiers();
        state.sync_modifiers(physical);
    }

    #[test]
    fn escape_uninstall_reinstall_does_not_replay_escape_on_plain_grave() {
        let mut state = immersive_focused();
        hold_ctrl_alt(&mut state);
        assert_eq!(key(&mut state, VK_OEM_3, true), EscapeTriggered);
        // Hook is uninstalled; Alt, Ctrl and `~` are released unseen. Then the
        // user re-enables Immersive and the hook is installed again.
        uninstall_reinstall(&mut state, PhysicalModifiers::default());
        state.set_immersive(true);
        assert!(!state.ctrl_down() && !state.alt_down());
        assert_eq!(key(&mut state, VK_OEM_3, true), PassThrough);
        assert_eq!(key(&mut state, VK_OEM_3, false), PassThrough);
        assert!(state.is_immersive());
    }

    #[test]
    fn escape_uninstall_reinstall_does_not_hijack_plain_tab_or_esc() {
        let mut state = immersive_focused();
        hold_ctrl_alt(&mut state);
        assert_eq!(key(&mut state, VK_OEM_3, true), EscapeTriggered);
        uninstall_reinstall(&mut state, PhysicalModifiers::default());
        state.set_immersive(true);
        for vk in [VK_TAB, VK_ESCAPE] {
            assert_eq!(key(&mut state, vk, true), PassThrough);
            assert_eq!(key(&mut state, vk, false), PassThrough);
        }
        assert!(!state.has_intercepted_keys());
    }

    #[test]
    fn reinstall_seeds_physically_held_modifiers() {
        let mut state = immersive_focused();
        uninstall_reinstall(
            &mut state,
            PhysicalModifiers {
                ctrl_right: true,
                alt_left: true,
                ..PhysicalModifiers::default()
            },
        );
        assert!(state.ctrl_down() && state.alt_down());
        // Still held after reinstall: Ctrl+Alt+~ is the escape again.
        assert_eq!(key(&mut state, VK_OEM_3, true), EscapeTriggered);
    }

    #[test]
    fn reset_modifiers_clears_escape_held_and_drains_intercepted() {
        let mut state = immersive_focused();
        assert_eq!(key(&mut state, VK_LWIN, true), InterceptForward);
        assert_eq!(state.reset_modifiers(), vec![VK_LWIN]);
        hold_ctrl_alt(&mut state);
        assert_eq!(key(&mut state, VK_OEM_3, true), EscapeTriggered);
        assert!(state.reset_modifiers().is_empty());
        assert_eq!(key(&mut state, VK_OEM_3, false), PassThrough);
    }

    #[test]
    fn auto_repeat_of_locally_passed_through_win_does_not_steal_keyup() {
        // 1. Pressed while unfocused, then focus returns while Win is still held.
        let mut state = ImmersiveKeyState::new();
        state.set_immersive(true);
        assert_eq!(key(&mut state, VK_LWIN, true), PassThrough);
        state.set_focused(true);
        assert_eq!(key(&mut state, VK_LWIN, true), PassThrough);
        assert_eq!(key(&mut state, VK_LWIN, true), PassThrough);
        assert!(!state.has_intercepted_keys());
        assert_eq!(key(&mut state, VK_LWIN, false), PassThrough);
        // Once released, a fresh Win press while focused + immersive IS intercepted.
        assert_eq!(key(&mut state, VK_LWIN, true), InterceptForward);
        assert_eq!(key(&mut state, VK_LWIN, false), InterceptForward);

        // 2. Pressed while Immersive is off, then Immersive turns on mid-hold.
        let mut state = ImmersiveKeyState::new();
        state.set_focused(true);
        assert_eq!(key(&mut state, VK_RWIN, true), PassThrough);
        state.set_immersive(true);
        assert_eq!(key(&mut state, VK_RWIN, true), PassThrough);
        assert!(!state.has_intercepted_keys());
        assert_eq!(key(&mut state, VK_RWIN, false), PassThrough);
        assert_eq!(key(&mut state, VK_RWIN, true), InterceptForward);
        assert_eq!(key(&mut state, VK_RWIN, false), InterceptForward);
    }

    #[test]
    fn auto_repeat_of_tab_or_esc_pressed_before_alt_does_not_steal_keyup() {
        for vk in [VK_TAB, VK_ESCAPE] {
            let mut state = immersive_focused();
            // Plain Tab/Esc pressed without Alt -> passed through to local Windows.
            assert_eq!(key(&mut state, vk, true), PassThrough);
            // User presses Alt while still holding Tab/Esc and key auto-repeats.
            assert_eq!(key(&mut state, VK_LMENU, true), PassThrough);
            assert_eq!(key(&mut state, vk, true), PassThrough);
            assert!(!state.has_intercepted_keys());
            // Key-up must still pass through locally.
            assert_eq!(key(&mut state, vk, false), PassThrough);
            // Fresh press with Alt already held is intercepted as expected.
            assert_eq!(key(&mut state, vk, true), InterceptForward);
            assert_eq!(key(&mut state, vk, false), InterceptForward);
            assert_eq!(key(&mut state, VK_LMENU, false), PassThrough);
        }
    }

    #[test]
    fn auto_repeat_of_plain_grave_does_not_trigger_escape_mid_hold() {
        let mut state = immersive_focused();
        assert_eq!(key(&mut state, VK_OEM_3, true), PassThrough);
        hold_ctrl_alt(&mut state);
        assert_eq!(key(&mut state, VK_OEM_3, true), PassThrough);
        assert!(state.is_immersive());
        assert_eq!(key(&mut state, VK_OEM_3, false), PassThrough);
        // Fresh press with Ctrl+Alt held triggers escape normally.
        assert_eq!(key(&mut state, VK_OEM_3, true), EscapeTriggered);
        assert_eq!(key(&mut state, VK_OEM_3, false), Swallow);
    }

    #[test]
    fn reinstall_with_physically_held_win_keeps_repeat_and_release_local() {
        let mut state = immersive_focused();
        uninstall_reinstall(
            &mut state,
            PhysicalModifiers {
                win_left: true,
                ..PhysicalModifiers::default()
            },
        );
        assert_eq!(key(&mut state, VK_LWIN, true), PassThrough);
        assert!(!state.has_intercepted_keys());
        assert_eq!(key(&mut state, VK_LWIN, false), PassThrough);
        assert_eq!(key(&mut state, VK_LWIN, true), InterceptForward);
        assert_eq!(key(&mut state, VK_LWIN, false), InterceptForward);
    }
}
