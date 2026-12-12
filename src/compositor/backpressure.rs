// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-client commit-rate accounting — diagnostics only. Rates
//! are tracked in sliding 1 s windows and logged when they pass
//! the pacing ceiling; nothing is ever disconnected. Killing the
//! client was the original design here and is the wrong answer
//! twice over: XWayland multiplexes every X11 window over one
//! connection, so per-connection accounting cannot tell a
//! flooding application from ordinary parallel load — and
//! pulling down XWayland kills every X11 client at once, the
//! exact session-wide damage the mechanism was meant to prevent.
//! The compositor only ever renders the newest committed buffer,
//! so a client committing faster than any display can present
//! mostly wastes its own resources — measured upload cost during
//! an 800 commits/s game flood was zero — and reference
//! compositors carry no kill mechanism either.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use tracing::warn;
use wayland_backend::server::ClientId;
use wayland_server::protocol::wl_surface::WlSurface;
use wayland_server::Resource;

use super::CompState;

/// Commits-per-second ceiling floor for one client — the bound
/// never drops below this even on slow outputs, and scales up
/// with the fastest enabled refresh (see note_commit). Broken
/// clients flood in the thousands; honest frame pacing stays
/// far below even the floor on a 60 Hz desktop.
const COMMITS_PER_SEC: u32 = 240;
/// Consecutive flooded windows before a diagnostic warning —
/// a single over-limit second can be a startup burst; three
/// in a row is a sustained pattern worth investigating.
const MAX_STRIKES: u32 = 3;
/// Length of one accounting window.
const WINDOW: Duration = Duration::from_secs(1);

/// Sliding-window commit counter for one client.
pub struct CommitRate {
    /// Start of the current accounting window.
    window: Instant,
    /// Commits seen inside the current window.
    count: u32,
    /// Consecutive windows that exceeded the ceiling.
    strikes: u32,
}

impl CommitRate {
    fn new(now: Instant) -> Self {
        CommitRate {
            window: now,
            count: 0,
            strikes: 0,
        }
    }
}

impl CompState {
    /// Count one wl_surface.commit against the committing
    /// client's window. Sustained flooding is logged for
    /// diagnosis; the client is never disconnected for it.
    /// Cheap fast path: one hash lookup and an integer bump
    /// per commit.
    pub fn note_commit(&mut self, surf: &WlSurface) {
        let Some(client) = surf.client() else {
            return;
        };
        // The honest ceiling scales with the fastest enabled
        // output: frame-paced clients commit per present, and
        // several surfaces per frame are legitimate — a video
        // player driving its plane plus the UI parent commits
        // 2× refresh, Firefox's layered pipeline reaches similar
        // multiples. At 144 Hz that is 288/s — above the fixed
        // 240 bound, so honest playback would eat three strikes
        // and die seconds into the first video once pacing
        // actually flows. 4× the fastest refresh covers paced
        // pipelines at any rate; a truly broken client floods in
        // the thousands regardless of ceiling arithmetic.
        let max_hz = self
            .layout
            .outputs
            .values()
            .filter(|o| o.enabled)
            .map(|o| o.mode.2)
            .max()
            .unwrap_or(60);
        let ceiling = COMMITS_PER_SEC.max(max_hz.saturating_mul(4));
        let id = client.id();
        let now = Instant::now();
        let rates = &mut self.commit_rates;
        let rate = rates
            .entry(id.clone())
            .or_insert_with(|| CommitRate::new(now));
        if now.duration_since(rate.window) >= WINDOW {
            let count = rate.count;
            rate.window = now;
            rate.count = 0;
            if count > ceiling {
                rate.strikes += 1;
                if rate.strikes >= MAX_STRIKES {
                    let name = self
                        .client_names
                        .get(&id)
                        .cloned()
                        .unwrap_or_else(|| "?".into());
                    warn!(client = %name, commits_per_sec = count,
                          "commit flood — sustained high commit rate (diagnostic only)");
                    rate.strikes = 0;
                }
                let name = self
                    .client_names
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| "?".into());
                warn!(client = %name, commits_per_sec = count,
                      strikes = rate.strikes, "commit flood — strike");
            } else {
                rate.strikes = 0;
            }
        }
        rate.count += 1;
    }
}

/// The accounting table itself — lives on CompState, keyed by
/// ClientId like client_names; entries die with their client.
pub type CommitRates = HashMap<ClientId, CommitRate>;
