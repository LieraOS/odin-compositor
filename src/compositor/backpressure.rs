// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-client commit-rate backpressure — one runaway client must
//! never saturate the event loop. Commit accounting is a sliding
//! 1 s window per client; exceeding the ceiling strikes it, and
//! sustained flooding across consecutive windows kills the
//! client with a protocol error. Disconnect is the honest
//! answer: a client committing faster than any display can
//! present is asking for frames that can never be shown — the
//! observed signature (a layer client burst-committing hundreds
//! of multi-MB shm buffers) took the whole session down before
//! this existed.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use tracing::warn;
use wayland_backend::protocol::ProtocolError;
use wayland_backend::server::ClientId;
use wayland_server::protocol::wl_surface::WlSurface;
use wayland_server::Resource;

use super::CompState;

/// Commits-per-second ceiling for one client — about 4× the
/// fastest refresh we drive. No legitimate workload out-commits
/// it: games pace via fifo/frame callbacks far below, and
/// damage-only commits stay cheap. Overage is always a broken
/// client, never a fast one.
const COMMITS_PER_SEC: u32 = 240;
/// Consecutive flooded windows before disconnect — a single
/// over-limit second can be a startup burst; three in a row is
/// pathology. The delay also keeps the kill from racing a
/// client that recovers on its own.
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
    /// client's window. A client exceeding COMMITS_PER_SEC for
    /// MAX_STRIKES consecutive windows is disconnected with a
    /// wl_display.implementation error — the protocol-level
    /// "compositor-defined error" code — naming the surface it
    /// flooded through. Cheap fast path: one hash lookup and an
    /// integer bump per commit. Returns true when the client
    /// was just killed — the caller must not touch the surface
    /// further.
    pub fn note_commit(&mut self, surf: &WlSurface) -> bool {
        let Some(client) = surf.client() else {
            return false;
        };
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
            if count > COMMITS_PER_SEC {
                rate.strikes += 1;
                if rate.strikes >= MAX_STRIKES {
                    let name = self
                        .client_names
                        .get(&id)
                        .cloned()
                        .unwrap_or_else(|| "?".into());
                    warn!(client = %name, commits_per_sec = count,
                          "commit flood — client disconnected");
                    rates.remove(&id);
                    client.kill(
                        &self.dh,
                        ProtocolError {
                            // wl_display error code 3
                            // "implementation" — the standard
                            // channel for compositor-defined
                            // enforcement errors.
                            code: 3,
                            object_id: surf.id().protocol_id(),
                            object_interface: WlSurface::interface().name.to_string(),
                            message: format!(
                                "commit flood: {count} commits/s exceeds the {COMMITS_PER_SEC}/s pacing bound"
                            ),
                        },
                    );
                    return true;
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
        false
    }
}

/// The accounting table itself — lives on CompState, keyed by
/// ClientId like client_names; entries die with their client.
pub type CommitRates = HashMap<ClientId, CommitRate>;
