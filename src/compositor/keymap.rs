// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! XKB keymap plumbing — one compiled keymap for the whole
//! compositor, one `xkb_state` tracking the live modifier and
//! latch/lock state, plus the memfd handout wl_keyboard.keymap
//! consumes per client.
//!
//! The reference compositors all run this same shape: xkb is
//! the single authority for modifier semantics, because the
//! wl_keyboard.modifiers event serializes exactly this state —
//! depressed for held keys, latched/locked for toggles like
//! NumLock and CapsLock, and level-three shifting for AltGr.
//! Inventing a private modifier bitmask instead is what left
//! the German layout's @ € {[]} \ ~ dead, NumLock impossible
//! to engage and CapsLock untracked: none of those bits ever
//! reached the client.

use crate::config::Config;
use rustix::fd::OwnedFd;
use xkbcommon::xkb;

/// The compositor-wide XKB world: the compiled keymap, its text
/// form for client handout, and the live state machine. Built
/// once at startup — the layout does not change at runtime.
pub struct Xkb {
    /// Compiled keymap — the state's grammar.
    pub keymap: xkb::Keymap,
    /// Live modifier/latch/lock state — fed one update_key per
    /// hardware event, serialized into wl_keyboard.modifiers.
    pub state: xkb::State,
    /// Keymap in text form — wl_keyboard.keymap payload.
    pub text: String,
    /// Resolved LED indices (num, caps, scroll) — None where the
    /// keymap does not define that indicator. Resolved once at
    /// compile time because an invalid index fed to
    /// led_index_is_active answers -1 in C, which a naive `!= 0`
    /// would read as lit.
    leds: (Option<xkb::LedIndex>, Option<xkb::LedIndex>, Option<xkb::LedIndex>),
}

impl Xkb {
    /// Serialize the live modifier state the way
    /// wl_keyboard.modifiers wants it: depressed, latched,
    /// locked, effective layout group — bit indices in the one
    /// keymap every client received, so both sides decode the
    /// same bits the same way by construction.
    pub fn serialize(&self) -> (u32, u32, u32, u32) {
        (
            self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
            self.state.serialize_mods(xkb::STATE_MODS_LOCKED),
            self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        )
    }

    /// Which keyboard LEDs should be lit right now — (num, caps,
    /// scroll). The keymap itself decides: it binds indicators to
    /// whatever modifiers the layout defines, so a layout whose
    /// NumLock semantics differ still lights correctly. This is
    /// the exact wlroots mechanism (xkb_state_led_index_is_active).
    pub fn led_states(&self) -> (bool, bool, bool) {
        let lit = |idx: Option<xkb::LedIndex>| {
            idx.map(|i| self.state.led_index_is_active(i))
                .unwrap_or(false)
        };
        (lit(self.leds.0), lit(self.leds.1), lit(self.leds.2))
    }
}

/// Compile the configured layout once — RMLVO with empty
/// rules/model/variant/options, which xkbcommon resolves to
/// the system defaults (evdev/pc105), the layout coming from
/// `keymap = de` in bindings.conf.
pub fn build(cfg: &Config) -> Option<Xkb> {
    let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = xkb::Keymap::new_from_names(
        &ctx,
        "",
        "",
        &cfg.keymap,
        "",
        None,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    )?;
    // Resolve the three lock-indicator indices once — absent
    // LEDs stay None so they never reach led_index_is_active.
    let resolve = |name: &str| {
        let idx = keymap.led_get_index(name);
        // XKB_LED_INVALID is (xkb_led_index_t)-1 in C — the
        // keymap simply does not define that indicator.
        if idx == u32::MAX {
            None
        } else {
            Some(idx)
        }
    };
    let leds = (
        resolve(xkb::LED_NAME_NUM),
        resolve(xkb::LED_NAME_CAPS),
        resolve(xkb::LED_NAME_SCROLL),
    );
    let state = xkb::State::new(&keymap);
    let text = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
    Some(Xkb { keymap, state, text, leds })
}

/// Write the keymap text to a fresh memfd — wl_keyboard.keymap
/// consumes fd+size, and every client/grab needs its own fd
/// because the event takes ownership.
pub(crate) fn keymap_fd(text: &str) -> Option<(OwnedFd, u32)> {
    let bytes = text.as_bytes();
    let fd = rustix::fs::memfd_create("odin-keymap", rustix::fs::MemfdFlags::empty()).ok()?;
    rustix::fs::ftruncate(&fd, bytes.len() as u64).ok()?;
    rustix::io::write(&fd, bytes).ok()?;
    Some((fd, bytes.len() as u32))
}

#[cfg(test)]
mod tests {
    //! The whole keyboard repair stands on one mechanism: xkb
    //! must toggle lock modifiers into the serialized state so
    //! clients learn NumLock/CapsLock as *locked*, and AltGr
    //! must reach them as the level-three shift. These tests
    //! pin exactly that against the real system keymap data.

    use xkbcommon::xkb;

    use crate::config::Config;

    fn de_xkb() -> super::Xkb {
        let cfg = Config::default(); // keymap = de
        super::build(&cfg).expect("system xkb data must compile the de layout")
    }

    /// evdev KEY_NUMLOCK is 69; xkb keycodes are evdev + 8.
    const NUMLOCK: xkb::Keycode = xkb::Keycode::new(69 + 8);
    const CAPSLOCK: xkb::Keycode = xkb::Keycode::new(58 + 8);
    const ALTGR: xkb::Keycode = xkb::Keycode::new(100 + 8);
    const KP_7: xkb::Keycode = xkb::Keycode::new(71 + 8);

    #[test]
    fn numlock_locks_mod2_and_switches_keypad_to_digits() {
        let mut x = de_xkb();
        let num_idx = x.keymap.mod_get_index(xkb::MOD_NAME_NUM);
        // Before the press nothing is locked and the keypad key
        // resolves to its navigation keysym (KP_Home on de).
        assert_eq!(x.serialize().2 & (1 << num_idx), 0);
        assert_eq!(
            x.state.key_get_one_sym(KP_7),
            xkb::Keysym::KP_Home.into()
        );
        // Press + release toggles the lock — that is xkb's latch
        // vs lock semantics, exactly what wl_keyboard.modifiers
        // must carry for clients to type digits.
        x.state.update_key(NUMLOCK, xkb::KeyDirection::Down);
        x.state.update_key(NUMLOCK, xkb::KeyDirection::Up);
        assert_ne!(
            x.serialize().2 & (1 << num_idx),
            0,
            "NumLock must serialize as locked after one press cycle"
        );
        // The proof the user actually feels: the keypad key now
        // produces the digit instead of the navigation action.
        assert_eq!(x.state.key_get_one_sym(KP_7), xkb::Keysym::KP_7.into());
        // And the keymap itself declares NumLock non-repeating —
        // the repeat gate consults exactly this bit.
        assert!(!x.keymap.key_repeats(NUMLOCK));
        assert!(x.keymap.key_repeats(xkb::Keycode::new(30 + 8))); // 'a' repeats
    }

    #[test]
    fn capslock_locks_lock_and_altgr_is_level3_not_alt() {
        let mut x = de_xkb();
        let caps_idx = x.keymap.mod_get_index(xkb::MOD_NAME_CAPS);
        x.state.update_key(CAPSLOCK, xkb::KeyDirection::Down);
        x.state.update_key(CAPSLOCK, xkb::KeyDirection::Up);
        assert_ne!(x.serialize().2 & (1 << caps_idx), 0);

        // AltGr depresses Mod5 (ISO_Level3_Shift's binding in the
        // German layout) — and crucially NOT Mod1, the bit clients
        // decode as Alt. This is what makes @ € {[]} \ ~ typeable
        // instead of firing every Alt keybinding.
        x.state.update_key(ALTGR, xkb::KeyDirection::Down);
        let (dep, _, _, _) = x.serialize();
        let mod1 = x.keymap.mod_get_index(xkb::MOD_NAME_ALT);
        let mod5 = x.keymap.mod_get_index(xkb::MOD_NAME_ISO_LEVEL3_SHIFT);
        assert_ne!(dep & (1 << mod5), 0, "AltGr must depress Mod5");
        assert_eq!(dep & (1 << mod1), 0, "AltGr must not read as Alt");
    }
}
