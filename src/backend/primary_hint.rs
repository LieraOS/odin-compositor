// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Session primary-output hint — the compositor-facing half of
//! the channel ragnar-display-svc already uses for XWayland:
//! it writes the user's primary connector to
//! `$XDG_RUNTIME_DIR/ragnar/xwayland-primary` whenever the
//! display profile applies or the user picks a new primary in
//! the settings UI. Odin reads the same file so every place the
//! layout asks "which output is primary" (window spawn, layer
//! fallback, fullscreen fallback, float cascade) agrees with the
//! desktop's own primary contract — without a Wayland protocol
//! for it (wlr-output-management has no primary request).
//!
//! The file is polled on a slow cadence rather than watched:
//! it is written atomically and may first appear seconds after
//! the session comes up, and inotify on a not-yet-existing
//! directory is fragile. Missing/unreadable files keep the last
//! applied value — the hint is advisory, never a reset request.

use super::eventloop::CompState;
use std::path::PathBuf;

/// Poll every 30 frame ticks (~0.5 s at 60 Hz): a primary
/// switch only needs to feel instant next to the settings click
/// that produced it, and a slower cadence keeps the stat out of
/// the per-frame hot path.
const POLL_TICKS: u64 = 30;

/// Re-read the session primary hint; on change re-flag the
/// layout primary, retile windows around the new usable rects
/// and repaint. Connector names not present in the layout are
/// ignored without recording, so a monitor that appears later
/// (hotplug ordering) still picks up its saved primary.
pub(crate) fn poll(state: &mut CompState) {
    if !state.ticks.is_multiple_of(POLL_TICKS) {
        return;
    }
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return;
    };
    let path = PathBuf::from(dir).join("ragnar/xwayland-primary");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let name = text.trim().to_string();
    if name.is_empty() || state.primary_hint.as_deref() == Some(name.as_str()) {
        return;
    }
    if !state.comp.layout.outputs.contains_key(&name) {
        return;
    }
    tracing::info!(primary = %name, "session primary hint applied");
    state.primary_hint = Some(name.clone());
    state.comp.layout.set_primary(&name);
    state.comp.apply_layout();
    state.comp.damage_everything();
}
