//! Pure `Copy`, zero-allocation state machine for `Win` key tap detection and Shell-mode
//! shortcuts.

/// Action emitted by [`WinKeyMachine::on_key`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyDecision {
    /// Pass the key straight through to Windows / foreground app untouched.
    Pass,
    /// Swallow this key event AND enqueue a shell action (no synthetic mask key needed).
    SwallowAndAct(ShellShortcut),
    /// Clean `Win` tap release: inject a single unassigned `MASK_VK` keystroke via `SendInput`
    /// so Windows Start does not open, then toggle Arke's App Launcher.
    MaskWinAndToggleLauncher,
}

/// High-level shell shortcut emitted from the lock-free keyboard hook ring buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ShellShortcut {
    /// Toggle Arke's App Launcher (`Win` clean tap).
    ToggleLauncher = 1,
    /// Toggle Show Desktop (`Win+D` in `Shell` mode).
    ShowDesktop = 2,
    /// Open Arke file manager (`Win+E` in `Shell` mode).
    OpenArke = 3,
    /// Open Run dialog (`Win+R` in `Shell` mode).
    OpenRunDialog = 4,
    /// Open Screen Snip overlay (`Win+Shift+S` in `Shell` mode).
    OpenSnip = 5,
    /// Cycle / open Alt+Tab switcher (`Alt+Tab` in `Shell` mode).
    ToggleSwitcher = 6,
}

impl ShellShortcut {
    /// Converts a byte stored in the lock-free atomic ring buffer back into a [`ShellShortcut`].
    #[must_use]
    pub(crate) const fn from_u8(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::ToggleLauncher),
            2 => Some(Self::ShowDesktop),
            3 => Some(Self::OpenArke),
            4 => Some(Self::OpenRunDialog),
            5 => Some(Self::OpenSnip),
            6 => Some(Self::ToggleSwitcher),
            _ => None,
        }
    }
}

/// Win32 virtual-key constants used by [`WinKeyMachine`].
pub(crate) const VK_TAB: u32 = 0x09;
pub(crate) const VK_LSHIFT: u32 = 0xA0;
pub(crate) const VK_RSHIFT: u32 = 0xA1;
pub(crate) const VK_SHIFT: u32 = 0x10;
pub(crate) const VK_LMENU: u32 = 0xA4;
pub(crate) const VK_RMENU: u32 = 0xA5;
pub(crate) const VK_MENU: u32 = 0x12;
pub(crate) const VK_LWIN: u32 = 0x5B;
pub(crate) const VK_RWIN: u32 = 0x5C;
pub(crate) const VK_D: u32 = 0x44;
pub(crate) const VK_E: u32 = 0x45;
pub(crate) const VK_R: u32 = 0x52;
pub(crate) const VK_S: u32 = 0x53;
/// Unassigned virtual-key code injected once on clean `Win` tap to mask Windows Start menu.
pub(crate) const MASK_VK: u16 = 0xFF;

/// Pure `Copy` keyboard state machine (lives inside the hook thread without heap allocation).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "compact Copy bit-state for zero-allocation low-level keyboard hook"
)]
pub(crate) struct WinKeyMachine {
    lwin_down: bool,
    rwin_down: bool,
    shift_down: bool,
    alt_down: bool,
    win_chord_used: bool,
}

impl WinKeyMachine {
    /// Creates an idle [`WinKeyMachine`].
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            lwin_down: false,
            rwin_down: false,
            shift_down: false,
            alt_down: false,
            win_chord_used: false,
        }
    }

    const fn win_down(self) -> bool {
        self.lwin_down || self.rwin_down
    }

    /// Advances the state machine on a single keyboard event.
    ///
    /// - `shell_mode`: `true` when Explorer is absent (`Shell` mode); `false` in `Beside` mode.
    /// - `intercept_win_tap`: whether clean standalone `Win` taps should open Arke's launcher.
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "hot-path Copy keyboard hook callback avoids extra wrapper allocations/indirection"
    )]
    pub(crate) const fn on_key(
        &mut self,
        vk: u32,
        is_down: bool,
        is_injected: bool,
        shell_mode: bool,
        intercept_win_tap: bool,
    ) -> KeyDecision {
        if is_injected || vk == MASK_VK as u32 {
            return KeyDecision::Pass;
        }

        match vk {
            VK_LSHIFT | VK_RSHIFT | VK_SHIFT => {
                self.shift_down = is_down;
                if is_down && self.win_down() {
                    self.win_chord_used = true;
                }
                return KeyDecision::Pass;
            }
            VK_LMENU | VK_RMENU | VK_MENU => {
                self.alt_down = is_down;
                if is_down && self.win_down() {
                    self.win_chord_used = true;
                }
                return KeyDecision::Pass;
            }
            VK_LWIN | VK_RWIN => {
                return self.handle_win_key(vk, is_down, intercept_win_tap);
            }
            _ => {}
        }

        if is_down && self.win_down() {
            self.win_chord_used = true;
            if shell_mode {
                return match vk {
                    VK_D => KeyDecision::SwallowAndAct(ShellShortcut::ShowDesktop),
                    VK_E => KeyDecision::SwallowAndAct(ShellShortcut::OpenArke),
                    VK_R => KeyDecision::SwallowAndAct(ShellShortcut::OpenRunDialog),
                    VK_S if self.shift_down => KeyDecision::SwallowAndAct(ShellShortcut::OpenSnip),
                    _ => KeyDecision::Pass,
                };
            }
            return KeyDecision::Pass;
        }

        if is_down && shell_mode && self.alt_down && vk == VK_TAB {
            return KeyDecision::SwallowAndAct(ShellShortcut::ToggleSwitcher);
        }

        KeyDecision::Pass
    }

    const fn handle_win_key(
        &mut self,
        vk: u32,
        is_down: bool,
        intercept_win_tap: bool,
    ) -> KeyDecision {
        let was_down = self.win_down();
        if vk == VK_LWIN {
            self.lwin_down = is_down;
        } else {
            self.rwin_down = is_down;
        }

        if is_down {
            if !was_down {
                self.win_chord_used = false;
            }
            return KeyDecision::Pass;
        }

        // Released: fire launcher only if BOTH Win keys are now up, no chord happened, and
        // Win-key interception is active.
        if !self.win_down() && was_down && !self.win_chord_used && intercept_win_tap {
            return KeyDecision::MaskWinAndToggleLauncher;
        }
        KeyDecision::Pass
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_win_tap_masks_and_toggles_launcher_only_when_enabled() {
        let mut m = WinKeyMachine::new();
        assert_eq!(
            m.on_key(VK_LWIN, true, false, false, true),
            KeyDecision::Pass
        );
        assert_eq!(
            m.on_key(VK_LWIN, false, false, false, true),
            KeyDecision::MaskWinAndToggleLauncher
        );

        // Disabled -> always passes through untouched.
        assert_eq!(
            m.on_key(VK_LWIN, true, false, false, false),
            KeyDecision::Pass
        );
        assert_eq!(
            m.on_key(VK_LWIN, false, false, false, false),
            KeyDecision::Pass
        );
    }

    #[test]
    fn beside_mode_passes_win_chords_and_does_not_fire_launcher_on_release() {
        let mut m = WinKeyMachine::new();
        assert_eq!(
            m.on_key(VK_LWIN, true, false, false, true),
            KeyDecision::Pass
        );
        assert_eq!(m.on_key(VK_E, true, false, false, true), KeyDecision::Pass);
        assert_eq!(m.on_key(VK_E, false, false, false, true), KeyDecision::Pass);
        assert_eq!(
            m.on_key(VK_LWIN, false, false, false, true),
            KeyDecision::Pass
        );
    }

    #[test]
    fn shell_mode_handles_win_shortcuts_and_alt_tab() {
        let mut m = WinKeyMachine::new();
        assert_eq!(
            m.on_key(VK_LWIN, true, false, true, true),
            KeyDecision::Pass
        );
        assert_eq!(
            m.on_key(VK_D, true, false, true, true),
            KeyDecision::SwallowAndAct(ShellShortcut::ShowDesktop)
        );
        assert_eq!(
            m.on_key(VK_E, true, false, true, true),
            KeyDecision::SwallowAndAct(ShellShortcut::OpenArke)
        );
        assert_eq!(
            m.on_key(VK_R, true, false, true, true),
            KeyDecision::SwallowAndAct(ShellShortcut::OpenRunDialog)
        );
        assert_eq!(
            m.on_key(VK_LSHIFT, true, false, true, true),
            KeyDecision::Pass
        );
        assert_eq!(
            m.on_key(VK_S, true, false, true, true),
            KeyDecision::SwallowAndAct(ShellShortcut::OpenSnip)
        );
        assert_eq!(
            m.on_key(VK_LSHIFT, false, false, true, true),
            KeyDecision::Pass
        );
        assert_eq!(
            m.on_key(VK_LWIN, false, false, true, true),
            KeyDecision::Pass
        );

        // Alt+Tab in Shell mode
        assert_eq!(
            m.on_key(VK_LMENU, true, false, true, true),
            KeyDecision::Pass
        );
        assert_eq!(
            m.on_key(VK_TAB, true, false, true, true),
            KeyDecision::SwallowAndAct(ShellShortcut::ToggleSwitcher)
        );
    }

    #[test]
    fn ignores_injected_and_mask_vk_events() {
        let mut m = WinKeyMachine::new();
        assert_eq!(m.on_key(VK_LWIN, true, true, true, true), KeyDecision::Pass);
        assert_eq!(
            m.on_key(u32::from(MASK_VK), true, false, true, true),
            KeyDecision::Pass
        );
    }
}
