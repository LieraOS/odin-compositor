// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! wl_keyboard senders — physical keys, synthetic repeats and
//! the modifiers event, all targeting the sticky keyboard
//! focus. Split from seat.rs under the project's size cap.

use wayland_server::protocol::wl_keyboard;
use wayland_server::Resource;

use super::{now_ms, CompState};

impl CompState {
    /// wl_keyboard.key to the sticky focus — repeat_tick and the
    /// native input path share this sender.
    pub fn send_key(&mut self, key: u32, pressed: bool) {
        self.prune_dead();
        // A live input-method grab eats every key before the
        // focus surface sees it — the IM composes the text.
        if self.im_key(key, pressed) {
            return;
        }
        let focus = self.kbd_focus.clone();
        if let Some(surf) = focus {
            let serial = self.next_serial_pub();
            let st = if pressed {
                wl_keyboard::KeyState::Pressed
            } else {
                wl_keyboard::KeyState::Released
            };
            let mut delivered = 0u32;
            for kb in self.keyboards.clone() {
                if self.client_matches(&surf, kb.client()) {
                    kb.key(serial, now_ms(), key, st);
                    delivered += 1;
                }
            }
            if pressed {
                if delivered == 0 {
                    // Focused but keyless: the client never
                    // bound wl_keyboard — typing is dead on its
                    // side, not ours. One line per surface.
                    if self.key_mute.insert(surf.id()) {
                        tracing::warn!(
                            surface = ?surf.id().protocol_id(),
                            "key press on focus surface — no wl_keyboard recipient"
                        );
                    }
                } else {
                    self.note_input_probe(&surf, "key");
                }
            }
        }
    }

    /// Synthetic key repeat to the sticky focus — emitted with
    /// the repeated pseudo-state (wl_keyboard v10), never as a
    /// plain press: clients must be able to tell repetition
    /// apart from physical input, which is exactly what the
    /// state exists for. Clients bound before v10 cannot decode
    /// it — they repeat client-side per their nonzero
    /// repeat_info and are skipped here, so no client ever
    /// repeats twice.
    pub fn send_key_repeated(&mut self, key: u32) {
        self.prune_dead();
        // Input-method grabs see no synthetic repeats — the IM
        // protocol carries physical keys only; text-input
        // clients repeat through the IM's own machinery.
        if self.im_grab_live() {
            return;
        }
        let focus = self.kbd_focus.clone();
        if let Some(surf) = focus {
            let serial = self.next_serial_pub();
            for kb in self.keyboards.clone() {
                if kb.version() >= 10 && self.client_matches(&surf, kb.client()) {
                    kb.key(serial, now_ms(), key, wl_keyboard::KeyState::Repeated);
                }
            }
        }
    }

    /// Modifier state changed → wl_keyboard.modifiers to the
    /// focus. The values serialize the live xkb state machine —
    /// depressed for held keys, latched/locked for toggles —
    /// in the bit layout of the exact keymap the client
    /// received, so NumLock reaches clients as locked Mod2,
    /// AltGr as level-three shift, CapsLock as locked Lock.
    pub(crate) fn push_modifiers(&mut self) {
        if self.im_modifiers() {
            return;
        }
        let Some(surf) = self.kbd_focus.clone() else {
            return;
        };
        let Some(xkb) = &self.xkb else {
            return;
        };
        let (dep, lat, lck, grp) = xkb.serialize();
        let serial = self.next_serial_pub();
        for kb in self.keyboards.clone() {
            if self.client_matches(&surf, kb.client()) {
                kb.modifiers(serial, dep, lat, lck, grp);
            }
        }
    }

}
