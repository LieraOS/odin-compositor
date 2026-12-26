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
    /// Commit→landing tracking per window surface: commits bump
    /// `commit_gen`, a landed frame swaps `shown_buf`'s object
    /// id. The divergence — commits flowing while the shown
    /// buffer never changes — is the frozen-window signature:
    /// the client is alive and producing frames that never
    /// reach the screen. The other half of the picture (client
    /// went silent entirely) stays ambiguous by design — an
    /// idle window legitimately commits nothing.
    land: std::collections::HashMap<wayland_server::backend::ObjectId, LandTrack>,
}

/// Per-surface landing pipeline state for the divergence probe.
struct LandTrack {
    /// `commit_gen` seen at the previous scan tick.
    commit_gen: u64,
    /// Object id of the buffer currently shown.
    shown_id: u32,
    /// Scan-time ms when commits first advanced without a
    /// landing — u32::MAX while the pipeline is healthy.
    diverged_at: u32,
}

impl StarveLog {
    pub(crate) fn new() -> Self {
        Self {
            last: std::collections::HashMap::new(),
            land: std::collections::HashMap::new(),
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
    // Divergence probe, independent of the callback queue: a
    // surface whose commit counter advances while its shown
    // buffer never swaps is the frozen-window signature — the
    // client produces frames that never reach the screen (stash
    // full, gate wedged, present starvation upstream). Runs on
    // every scan regardless of callback stalls.
    for s in comp.order.iter() {
        let Some(sd) = s.data::<SurfaceData>() else {
            continue;
        };
        let gen = sd.commit_gen.load(std::sync::atomic::Ordering::SeqCst);
        let shown_id = sd
            .shown_buf
            .lock()
            .unwrap()
            .as_ref()
            .map(|b| b.id().protocol_id())
            .unwrap_or(0);
        let id = s.id();
        let tr = log.land.entry(id.clone()).or_insert(LandTrack {
            commit_gen: gen,
            shown_id,
            diverged_at: u32::MAX,
        });
        if shown_id != tr.shown_id {
            // A frame landed — the pipeline is healthy.
            tr.shown_id = shown_id;
            tr.commit_gen = gen;
            tr.diverged_at = u32::MAX;
            continue;
        }
        if gen == tr.commit_gen {
            // No new commits — silent client or idle window,
            // not this probe's business.
            continue;
        }
        tr.commit_gen = gen;
        if tr.diverged_at == u32::MAX {
            tr.diverged_at = now;
            continue;
        }
        let age = now.wrapping_sub(tr.diverged_at);
        if age >= STARVE_MS && age < 60_000 {
            tr.diverged_at = u32::MAX;
            let stashd = sd.sync_stash.lock().unwrap().len();
            // The pacing stashes complete the picture — a frame
            // held in fifo_stash/ct_stash is invisible to stash
            // alone, and an empty sync stash beside a full pacing
            // stash flips the diagnosis from gate-wedge to
            // pacing-wedge.
            let paced = sd.fifo_stash.lock().unwrap().is_some() as u32
                + sd.ct_stash.lock().unwrap().is_some() as u32;
            let queued = sd.frames.lock().unwrap().len();
            let shown: Vec<String> = outs
                .iter()
                .map(|o| format!("{}={}", o.name, comp.surf_shown_on(s, &o.name)))
                .collect();
            tracing::warn!(
                surface = ?id.protocol_id(),
                age_ms = age,
                stash = stashd,
                paced,
                queued,
                shown = %shown.join(","),
                pending_release = comp.pending_release.len(),
                tsig_pending = comp.tsig_pending.len(),
                "surface commits but shown buffer never advances — frozen content"
            );
        }
    }
    // Input-delivery probes — the other half of the divergence
    // picture. A surface that took a press or key and still has
    // not committed two seconds later is the wedge signature:
    // the compositor delivered, the client never answered.
    // Entries whose commit_gen advanced dropped silently —
    // responding is what a healthy client does.
    let probes = std::mem::take(&mut comp.input_probe);
    let mut keep = Vec::with_capacity(probes.len());
    for p in probes {
        if p.at.elapsed().as_millis() < STARVE_MS as u128 {
            keep.push(p);
            continue;
        }
        let Some(sd) = p.surf.data::<SurfaceData>() else {
            continue; // surface died — nothing to report
        };
        let gen = sd.commit_gen.load(std::sync::atomic::Ordering::SeqCst);
        if gen != p.gen {
            continue; // committed since delivery — alive
        }
        let stashd = sd.sync_stash.lock().unwrap().len();
        let queued = sd.frames.lock().unwrap().len();
        let shown: Vec<String> = outs
            .iter()
            .map(|o| format!("{}={}", o.name, comp.surf_shown_on(&p.surf, &o.name)))
            .collect();
        tracing::warn!(
            surface = ?p.surf.id().protocol_id(),
            kind = p.kind,
            age_ms = p.at.elapsed().as_millis() as u64,
            stash = stashd,
            queued,
            mapped = sd.mapped.load(std::sync::atomic::Ordering::SeqCst),
            minimized = sd.minimized.load(std::sync::atomic::Ordering::SeqCst),
            states = ?sd.tl_states.lock().unwrap(),
            shown = %shown.join(","),
            pending_release = comp.pending_release.len(),
            tsig_pending = comp.tsig_pending.len(),
            "input delivered but surface stayed silent — client wedged"
        );
    }
    comp.input_probe = keep;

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
