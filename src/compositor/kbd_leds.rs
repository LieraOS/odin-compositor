// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Keyboard LED sync — the hardware side of the xkb lock state.
//!
//! xkb decides *logically* whether NumLock/CapsLock/ScrollLock
//! are on; the keyboard's physical LEDs only follow if the
//! compositor writes them back through libinput. wlroots does
//! exactly this after every modifier change: read the keymap's
//! own indicator bindings, push them to every keyboard device.
//!
//! The registry lives here because the compositor core already
//! knows `input::Device` (tablet hotplug uses the same path).
//! The nested backend never adds devices, so the whole module
//! is a no-op there — no backend-specific branching needed.

use super::CompState;

/// State tracking for the physical lock LEDs: which devices are
/// keyboards, and which LED combination was last written so the
/// evdev write only happens on actual change.
pub struct KbdLeds {
    /// Live keyboard devices — hotplug tracked in the backend's
    /// device-added/removed arms. `input::Device` is a refcounted
    /// handle, so a stale entry after an unhandled removal is
    /// harmless memory, never a use-after-free.
    pub devices: Vec<input::Device>,
    /// Last written (num, caps, scroll) combination — None until
    /// the first sync so the very first state always lands on
    /// the hardware even if it is all-off.
    applied: Option<(bool, bool, bool)>,
}

impl KbdLeds {
    pub fn new() -> Self {
        Self {
            devices: Vec::new(),
            applied: None,
        }
    }

    /// libinput's numeric LED bitmask for the xkb logical state.
    fn bits(state: (bool, bool, bool)) -> input::Led {
        use input::Led;
        let mut leds = Led::empty();
        if state.0 {
            leds |= Led::NUMLOCK;
        }
        if state.1 {
            leds |= Led::CAPSLOCK;
        }
        if state.2 {
            leds |= Led::SCROLLLOCK;
        }
        leds
    }
}

impl CompState {
    /// Device hotplug add — keyboards join the LED registry and
    /// immediately receive the current lock state, so a keyboard
    /// plugged in mid-session lights correctly before the first
    /// keypress.
    pub fn kbd_leds_track_added(&mut self, dev: &input::Device) {
        use input::DeviceCapability;
        if !dev.has_capability(DeviceCapability::Keyboard) {
            return;
        }
        self.kbd_leds.devices.push(dev.clone());
        if let Some(state) = self.xkb.as_ref().map(|x| x.led_states()) {
            let mut dev = dev.clone();
            dev.led_update(KbdLeds::bits(state));
        }
    }

    /// Device hotplug removal — drop the registry entry so the
    /// vec neither grows nor writes to detached hardware.
    pub fn kbd_leds_track_removed(&mut self, dev: &input::Device) {
        self.kbd_leds.devices.retain(|d| d != dev);
    }

    /// Push the xkb lock state onto every keyboard — called after
    /// each input batch. Writes reach the hardware only when the
    /// logical state actually changed: unconditional writes would
    /// cost an evdev ioctl per LED per batch for nothing.
    pub fn kbd_leds_sync(&mut self) {
        let Some(state) = self.xkb.as_ref().map(|x| x.led_states()) else {
            return;
        };
        if self.kbd_leds.applied == Some(state) {
            return;
        }
        self.kbd_leds.applied = Some(state);
        let bits = KbdLeds::bits(state);
        for dev in &mut self.kbd_leds.devices {
            dev.led_update(bits);
        }
    }
}
