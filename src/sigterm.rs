// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! SIGTERM/SIGINT handling — session teardown (logind
//! TerminateSession, systemd scope stop, the display manager
//! recycling a greeter) ends the compositor by signal, not by
//! protocol. Without a handler the process dies mid-frame:
//! Xwayland keeps no ordered kill, the DRM fd drops wherever the
//! render loop stood. The handler only sets a flag — real
//! cleanup runs on the event loop's normal quit path.

use std::sync::atomic::{AtomicBool, Ordering};

/// The flag the signal handler raises — read once per tick by
/// the event loop alongside the quit keybinding.
static TERMINATE: AtomicBool = AtomicBool::new(false);

/// Async-signal-safe handler: strictly one atomic store, no
/// locks, no allocation, no logging.
extern "C" fn on_terminate(_sig: i32) {
    TERMINATE.store(true, Ordering::SeqCst);
}

/// Arm the handlers at startup — SIGTERM (scope teardown) and
/// SIGINT (Ctrl-C in nested development) both mean a clean exit.
pub fn install() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            on_terminate as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            on_terminate as *const () as libc::sighandler_t,
        );
    }
}

/// Whether session teardown asked us to exit.
pub fn requested() -> bool {
    TERMINATE.load(Ordering::SeqCst)
}
