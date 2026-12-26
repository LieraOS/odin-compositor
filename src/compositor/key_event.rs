// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Hardware key dispatch — modifier tracking, compositor
//! bindings, repeat arming and client forwarding.

use std::time::Instant;
use tracing::info;

use super::CompState;

impl CompState {
    /// Key event on real input — track modifiers, fire bindings,
    /// manage repeat, then forward to the focused client.
    pub fn key_event(&mut self, key: u32, pressed: bool) {
        self.last_input = Instant::now();
        self.dirty = true;
        // XKB is the single authority on modifier semantics —
        // every hardware key feeds the state machine before
        // anything else, swallowed or not. Keycodes translate
        // evdev → xkb by +8 (the X11 legacy offset every
        // compositor carries). This is what makes NumLock and
        // CapsLock latch at all, what lights AltGr's level-three
        // shifting for the German layout's @ € {[]} \ ~, and
        // what wl_keyboard.modifiers serializes afterwards.
        let mods_changed = if let Some(xkb) = &mut self.xkb {
            use xkbcommon::xkb;
            let dir = if pressed {
                xkb::KeyDirection::Down
            } else {
                xkb::KeyDirection::Up
            };
            // The modifiers push is deferred to after the key
            // event below — wl_keyboard demands that order.
            xkb.state.update_key(xkb::Keycode::new(key + 8), dir) != 0
        } else {
            false
        };
        // evdev modifier keycodes → our C/A/S/W mask, compositor
        // keybindings only. RALT (keycode 100) is deliberately
        // NOT Alt here: on layouts with a level-three shift that
        // key is AltGr, and treating it as Alt would fire every
        // Alt binding while the user types @ or \.
        let mod_bit = match key {
            29 | 97 => Some(1),   // LCTRL/RCTRL
            56 => Some(2),        // LALT — RALT is AltGr, not Alt
            42 | 54 => Some(4),   // LSHIFT/RSHIFT
            125 | 126 => Some(8), // LMETA/RMETA
            _ => None,
        };
        if let Some(bit) = mod_bit {
            if pressed {
                self.udev_mods |= bit;
            } else {
                self.udev_mods &= !bit;
            }
        }
        if pressed {
            // Session locked: compositor bindings are suspended —
            // except quit, the deliberate escape hatch if the
            // screenlock itself wedges.
            let binding_allowed = !self.kbd_inhibited()
                && (self.lock.is_none()
                    || self
                        .cfg
                        .bindings
                        .get(&(self.udev_mods, key))
                        .map(|a| a == "quit")
                        .unwrap_or(false));
            if binding_allowed {
                if let Some(action) = self.cfg.bindings.get(&(self.udev_mods, key)).cloned() {
                    if action == "toggle-layout" {
                        self.toggle_layout();
                    } else if action == "close" {
                        self.close_focused();
                    } else if action == "zoom-spatial" {
                        self.spatial_zoom_toggle();
                    } else if action == "cycle-focus" {
                        self.cycle_focus();
                    } else if let Some(n) = action
                        .strip_prefix("ws-")
                        .and_then(|s| s.parse::<u8>().ok())
                    {
                        self.switch_ws(n - 1); // user-facing 1..=9 → internal 0..=8
                    } else if let Some(n) = action
                        .strip_prefix("mv-")
                        .and_then(|s| s.parse::<u8>().ok())
                    {
                        self.move_to_ws(n - 1);
                    } else if action == "dump-frame" {
                        self.dump_seq += 1;
                        self.dirty = true;
                        self.damage_everything();
                    } else if action == "quit" {
                        info!("binding: quit");
                        self.quit = true;
                    } else {
                        crate::spawn::run_binding(&action, self.x_display);
                    }
                    if mods_changed {
                        // No key event precedes this push (the
                        // binding swallowed it) — the ordering
                        // rule is about the key/modifiers pair,
                        // and a swallowed modifier must still
                        // reach clients or their xkb drifts.
                        self.push_modifiers();
                    }
                    return; // compositor bindings are swallowed, never forwarded
                }
            }
            // Arm key repeat — the keymap itself decides which
            // keys repeat (xkb_keymap_key_repeats, the same
            // authority wlroots consults): letters and digits do,
            // modifiers and the lock keys (NumLock, CapsLock,
            // ScrollLock) never do. Hardcoding a private list here
            // would drift from whatever layout the user configured.
            let repeats = self
                .xkb
                .as_ref()
                .map(|x| {
                    use xkbcommon::xkb;
                    x.keymap.key_repeats(xkb::Keycode::new(key + 8))
                })
                .unwrap_or(false);
            if repeats {
                self.repeat_key = Some(key);
                self.repeat_next = Some(Instant::now() + std::time::Duration::from_millis(400));
            }
        } else if self.repeat_key == Some(key) {
            self.repeat_key = None;
            self.repeat_next = None;
        }
        // Releasing Meta clears every held nav bit — releasing
        // the modifier before the arrow must not leave the
        // camera drifting.
        if self.udev_mods & 8 == 0 {
            self.spatial.keys.0 = 0;
        }
        // Nav-key releases clear their bit even when the pointer
        // left the spatial output since the press.
        if !pressed {
            if let Some(b) = super::spatial::nav_bit(key) {
                self.spatial.keys.set(b, false);
            }
        }
        // Spatial camera — Super+arrows/PgUp/PgDn fly the view
        // while the pointer sits on a spatial output. Held bits
        // integrate per tick in spatial_tick; the keys are
        // consumed, never forwarded to the client.
        if pressed && self.udev_mods & 8 != 0 && self.spatial_at(self.ptr_pos.0, self.ptr_pos.1) {
            if let Some(b) = super::spatial::nav_bit(key) {
                self.spatial.keys.set(b, true);
                if mods_changed {
                    self.push_modifiers();
                }
                return;
            }
        }
        self.send_key(key, pressed);
        if mods_changed {
            // Protocol order: the key event that changed the
            // modifier state precedes its modifiers event, so a
            // client feeding its own xkb with the raw key applies
            // the same transition before the server's authoritative
            // serialization confirms it — lock keys like NumLock
            // toggle exactly once on both sides.
            self.push_modifiers();
        }
    }
}
