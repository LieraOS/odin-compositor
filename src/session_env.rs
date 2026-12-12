// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Session-environment publication — once the compositor's
//! socket and XWayland display exist, the D-Bus and systemd
//! activation environments must learn about them or every
//! dbus-activated service (portals, settings daemons, session
//! components like taskbars) fails or stalls on its
//! activation timeout. Other compositors publish the same way
//! the moment their socket goes live.

use std::process::Command;
use tracing::debug;

/// Session identity resolution — whatever the session layer set
/// before launching the compositor wins: a desktop environment
/// knows its own name, a compositor must not override it (it
/// breaks OnlyShowIn autostart filtering, portals and session
/// scripts). "odin" only fills the bare-compositor case where
/// the variable was never set.
fn desktop_env(name: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "odin".to_string())
}

/// Push WAYLAND_DISPLAY / DISPLAY / session identity into the
/// user's D-Bus and systemd activation environments. Errors are
/// deliberately swallowed: a session without a bus (tty-only
/// runs, nested backends) must still come up.
pub fn publish(socket: &str, x_display: Option<u32>) {
    let cur_desktop = desktop_env("XDG_CURRENT_DESKTOP");
    let ses_desktop = desktop_env("XDG_SESSION_DESKTOP");
    let mut vars = vec![
        format!("WAYLAND_DISPLAY={socket}"),
        "XDG_SESSION_TYPE=wayland".to_string(),
        format!("XDG_SESSION_DESKTOP={ses_desktop}"),
        format!("XDG_CURRENT_DESKTOP={cur_desktop}"),
    ];
    if let Some(d) = x_display {
        vars.push(format!("DISPLAY=:{d}"));
    }
    let status = Command::new("dbus-update-activation-environment")
        .arg("--systemd")
        .args(&vars)
        .status();
    debug!(?status, "dbus activation environment published");

    // Same export into the systemd user manager — services
    // started via `systemctl --user` (autostart units, portals)
    // read THIS environment, not the dbus one.
    let mut names = vec![
        "WAYLAND_DISPLAY",
        "XDG_SESSION_TYPE",
        "XDG_SESSION_DESKTOP",
        "XDG_CURRENT_DESKTOP",
    ];
    if x_display.is_some() {
        names.push("DISPLAY");
    }
    let status = Command::new("systemctl")
        .args(["--user", "import-environment"])
        .args(names)
        .env("WAYLAND_DISPLAY", socket)
        .env("XDG_SESSION_TYPE", "wayland")
        .env("XDG_SESSION_DESKTOP", &ses_desktop)
        .env("XDG_CURRENT_DESKTOP", &cur_desktop)
        .env(
            "DISPLAY",
            x_display.map(|d| format!(":{d}")).unwrap_or_default(),
        )
        .status();
    debug!(?status, "systemd user environment published");

    // Bind this session to the graphical-session lifecycle —
    // units declared PartOf=graphical-session.target (the whole
    // portal stack) only get session semantics once the target
    // runs under THIS compositor. Starting an already-active
    // target is a no-op, so a leftover target from a wedged
    // previous session stays untouched and a parallel session
    // on another VT keeps its services.
    let status = Command::new("systemctl")
        .args([
            "--user",
            "start",
            "graphical-session-pre.target",
            "graphical-session.target",
        ])
        .status();
    debug!(?status, "graphical session targets started");
}

/// Is another compositor instance already serving this user's
/// session? True when any odin socket in the runtime directory
/// OTHER than our own accepts a connection — a live listener is
/// a running compositor, and only one of those is the session.
/// Stale socket files from crashed runs fail the connect and
/// are correctly ignored; fresh boots find nothing at all.
pub fn parallel_session_alive() -> bool {
    let dir = match std::env::var("XDG_RUNTIME_DIR") {
        Ok(d) if !d.is_empty() => d,
        _ => return false,
    };
    let own = crate::spawn::socket_name();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return false,
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.starts_with("odin-") || name.ends_with(".lock") || name == own {
            continue;
        }
        if std::os::unix::net::UnixStream::connect(e.path()).is_ok() {
            debug!(socket = name, "parallel compositor session detected");
            return true;
        }
    }
    false
}
