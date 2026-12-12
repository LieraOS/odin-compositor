// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Starvation scan — the tripwire for the frame-pacing deadlocks
//! that freeze video playback while audio keeps running.
//!
//! The invariant it polices: a wl_callback queued via
//! wl_surface.frame is answered at the next present of an output
//! the surface shows on — tens of milliseconds, never seconds.
//! A callback still outstanding after two seconds means the
//! client is *actively waiting* on the compositor, and every
//! downstream clock that hangs off it (Xwayland's Present
//! events, the media player's vsync) has stopped: the picture
//! freezes while everything not paced this way — audio — runs
//! on. When that state is detected the scan dumps exactly the
//! compositor state a post-mortem needs: which collection the
//! surface lives in, whether the visibility logic considers it
//! shown, the release-frontier queues, and the per-output flip
//! bookkeeping. Healthy sessions never print a line; the cost
//! is one walk of the surface sets per second.

use wayland_server::protocol::wl_surface::WlSurface;
use wayland_server::Resource;

use super::{CompState, SurfaceData};

/// Callback age at which the waiter relationship is considered
/// broken — two seconds is fifty-plus frames of grace, far
/// beyond any legitimate scheduling delay.
const STARVE_MS: u32 = 2000;

/// Per-surface report cooldown — one dump per surface per
/// ten seconds keeps a persistent stall readable instead of
/// flooding the log at scan rate.
const REPORT_EVERY_MS: u64 = 10_000;

/// One entry per stalled surface, keyed by object id — the
/// cooldown state lives for the session, entries are cheap.
pub(crate) struct StarveLog {
    last: std::collections::HashMap<wayland_server::backend::ObjectId, std::time::Instant>,
}

impl StarveLog {
    pub(crate) fn new() -> Self {
        Self {
            last: std::collections::HashMap::new(),
        }
    }
}

/// Walk every surface collection the frame-callback drain
/// serves and report any surface whose oldest queued callback
/// has outlived the starvation threshold. `outs` carries the
/// backend flip state per output — pending flips are the other
/// half of the pacing contract and belong in the same dump.
pub(crate) fn scan(
    comp: &mut CompState,
    outs: &[crate::backend::render::Output],
    log: &mut StarveLog,
) {
    let now = super::now_ms();
    let mut stalled: Vec<(WlSurface, &'static str, u32)> = Vec::new();
    let mut collect = |surf: &WlSurface, coll: &'static str| {
        let Some(sd) = surf.data::<SurfaceData>() else {
            return;
        };
        let q = sd.frames.lock().unwrap();
        if let Some((_, ts)) = q.first() {
            let age = now.wrapping_sub(*ts);
            if age >= STARVE_MS && age < 60_000 {
                stalled.push((surf.clone(), coll, age));
            }
        }
    };
    for s in comp.order.iter() {
        collect(s, "window");
    }
    for p in comp.popups.iter() {
        collect(&p.surf, "popup");
    }
    for l in comp.layers.iter() {
        collect(&l.surf, "layer");
    }
    for s in comp.xpopups.iter() {
        collect(s, "xpopup");
    }
    if stalled.is_empty() {
        // Second tripwire, independent of callbacks: a client
        // blocked on wl_buffer.release cannot even reach the
        // commit that would queue one — Xwayland's window-buffer
        // pool is two-to-four deep, so compositor-side release
        // starvation silences it before any callback exists.
        // The frontier must drain within a frame or two while
        // renders complete; the small client pools cannot wait
        // longer than their rotation period (~40 ms at 25 fps).
        // Backlog-by-length was blind for those pools (two to
        // four entries never reach eight), so the signature is
        // AGE: any entry older than 100 ms is starvation, full
        // stop — the wall-clock cap releases at 250 ms.
        let age_ms = comp
            .pending_release
            .front()
            .map(|(when, _, _, _)| when.elapsed().as_millis() as u64)
            .unwrap_or(0);
        if comp.pending_release.len() >= 8 || age_ms >= 100 {
            let cool = log
                .last
                .get(&wayland_server::backend::ObjectId::null())
                .map(|t| t.elapsed().as_millis() as u64)
                .unwrap_or(u64::MAX);
            if cool >= REPORT_EVERY_MS {
                log.last.insert(
                    wayland_server::backend::ObjectId::null(),
                    std::time::Instant::now(),
                );
                let frontiers: Vec<String> = comp
                    .flip_state
                    .iter()
                    .map(|(n, f)| {
                        format!(
                            "{n}:sub{} cmp{} flight{} rsub{} rdone{}",
                            f.submitted,
                            f.completed,
                            f.in_flight.len(),
                            f.render_sub,
                            f.render_done
                        )
                    })
                    .collect();
                let oldest = age_ms;
                let mask_dbg = comp
                    .pending_release
                    .front()
                    .map(|(_, _, m, _)| {
                        m.iter()
                            .map(|(n, o)| format!("{n}@{o}"))
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                tracing::warn!(
                    pending_release = comp.pending_release.len(),
                    tsig_pending = comp.tsig_pending.len(),
                    sweep = comp.sweep_no,
                    oldest_age_ms = oldest,
                    oldest_mask = %mask_dbg,
                    frontier = %frontiers.join(" "),
                    "release backlog — buffers held past the frontier"
                );
            }
        }
        return;
    }

    // Compositor-wide state once per scan — the release
    // frontier and flip bookkeeping decide whether the stall is
    // a callback-drain failure or release starvation cascading
    // into empty client buffer pools.
    let frontiers: Vec<String> = comp
        .flip_state
        .iter()
        .map(|(n, f)| format!("{n}:sub{} cmp{} flight{}", f.submitted, f.completed, f.in_flight.len()))
        .collect();
    let outstate: Vec<String> = outs
        .iter()
        .map(|o| {
            format!(
                "{}:pending={}set={}",
                o.name,
                o.flip_pending.is_some(),
                o.crtc_set
            )
        })
        .collect();
    for (surf, coll, age) in stalled {
        let id = surf.id();
        let cool = log
            .last
            .get(&id)
            .map(|t| t.elapsed().as_millis() as u64)
            .unwrap_or(u64::MAX);
        if cool < REPORT_EVERY_MS {
            continue;
        }
        log.last.insert(id.clone(), std::time::Instant::now());
        let shown: Vec<String> = outs
            .iter()
            .map(|o| format!("{}={}", o.name, comp.surf_shown_on(&surf, &o.name)))
            .collect();
        let queued = surf
            .data::<SurfaceData>()
            .map(|sd| sd.frames.lock().unwrap().len())
            .unwrap_or(0);
        tracing::warn!(
            surface = ?id.protocol_id(),
            coll,
            age_ms = age,
            queued,
            shown = %shown.join(","),
            pending_release = comp.pending_release.len(),
            tsig_pending = comp.tsig_pending.len(),
            sweep = comp.sweep_no,
            frontier = %frontiers.join(" "),
            outputs = %outstate.join(" "),
            "frame callback starved — client waiting on compositor"
        );
    }
}
