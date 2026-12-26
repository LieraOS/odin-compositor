// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! DRM lease execution — the protocol layer queues submits and
//! revokes on CompState; the frame tick runs the real ioctls
//! here, where the outputs' card and CRTC handles live.
//!
//! Granted lease → the object gets lease_fd and every covered
//! output's `leased` flag stops its present path (the kernel
//! would answer our ioctls EACCES anyway once the lessee drives
//! the CRTC). Denied → finished. Revoke → revoke_lease + the
//! flags drop, `crtc_set` goes false so the next frame
//! re-modesets through the normal path — the outputs come back
//! by themselves.

use drm::control::Device as _;
use std::os::fd::AsFd as _;
use tracing::{info, warn};
use wayland_server::Resource as _;

/// Drain queued lease submits and revokes — same per-tick
/// deferred-apply discipline as output-management ops.
pub fn drain(state: &mut super::eventloop::CompState) {
    // Revokes first — a connector freed this tick can be
    // re-leased by a submit later in the same pass.
    for (lessee, conns) in std::mem::take(&mut state.comp.lease_kills) {
        for out in state
            .outputs
            .iter_mut()
            .filter(|o| conns.contains(&raw_conn(o)))
        {
            match out.card.revoke_lease(lessee) {
                Ok(()) => info!(output = %out.name, lessee = lessee.get(), "drm lease revoked"),
                Err(e) => warn!(output = %out.name, lessee = lessee.get(), error = %e,
                                "lease revoke failed (lessee may have closed the fd first)"),
            }
            out.leased = false;
            // Re-arm through the normal modeset path — the next
            // frame re-drives the CRTC from scratch, no carryover
            // state can reach the lessee's framebuffers.
            out.crtc_set = false;
            out.last_fb = None;
            // The lessee scanned its own buffers — no ring slot
            // has been on this CRTC since, whatever the
            // bookkeeping last recorded.
            out.scanout_scanning = None;
            out.scanout_pending = None;
            state.comp.dirty = true;
        }
    }
    let reqs = std::mem::take(&mut state.comp.lease_reqs);
    for (lease, conns) in reqs {
        // Every requested connector must map to a live output on
        // the same card — a lease spanning cards is a kernel
        // impossibility, and an unknown connector is a denial.
        let mut targets = Vec::with_capacity(conns.len());
        let mut ok = true;
        for raw in &conns {
            let Some(idx) = state.outputs.iter().position(|o| raw_conn(o) == *raw) else {
                warn!(conn = raw, "lease submit for unknown connector — denied");
                ok = false;
                break;
            };
            if state.outputs[idx].leased {
                warn!(output = %state.outputs[idx].name,
                      "lease submit for already-leased connector — denied");
                ok = false;
                break;
            }
            // One lease, one card — st_rdev identifies the device
            // behind the fd; a cross-card span can't be leased.
            let rdev = |i: usize| {
                rustix::fs::fstat(state.outputs[i].card.as_fd())
                    .map(|s| s.st_rdev)
                    .unwrap_or(0)
            };
            if let Some(&first) = targets.first() {
                if rdev(first) != rdev(idx) {
                    warn!("lease spans multiple DRM cards — denied");
                    ok = false;
                    break;
                }
            }
            targets.push(idx);
        }
        if !ok {
            lease.finished();
            continue;
        }
        // The objects the lessee needs to drive these outputs:
        // each connector plus its CRTC.
        let handles: Vec<drm::control::RawResourceHandle> = targets
            .iter()
            .flat_map(|idx| {
                let o = &state.outputs[*idx];
                [o.conn.handle().into(), o.crtc.into()]
            })
            .collect();
        match state.outputs[targets[0]].card.create_lease(&handles, 0) {
            Ok((lessee, fd)) => {
                for idx in &targets {
                    state.outputs[*idx].leased = true;
                }
                // Track the live object — a connector unplug
                // walks this set to finish + revoke.
                state.comp.lease_live.push(lease.clone());
                if let Some(hold) = lease.data::<crate::compositor::drm_lease::HoldData>() {
                    let mut h = hold.lock().unwrap();
                    h.lessee = Some(lessee);
                    h.granted = true;
                }
                lease.lease_fd(fd.as_fd());
                info!(connectors = ?conns, lessee = lessee.get(), "drm lease granted");
            }
            Err(e) => {
                warn!(error = %e, "create_lease denied by kernel");
                lease.finished();
            }
        }
    }
}

/// A connector went away (unplug) — the spec's revoke path:
/// every live lease covering it gets `finished` + revoke_lease
/// (the card handle is still in hand here — after the output
/// drops there'd be nothing left to revoke on), every minted
/// connector object for it gets `removed`. Called from the
/// hotplug unplug loop BEFORE the output is removed.
pub fn conn_gone(state: &mut super::eventloop::CompState, conn: u32) {
    // finished + revoke for every live lease on this connector —
    // take the set first, the closure needs state.outputs too.
    let live = std::mem::take(&mut state.comp.lease_live);
    let mut keep = Vec::with_capacity(live.len());
    for lease in live {
        let covers = lease
            .data::<crate::compositor::drm_lease::HoldData>()
            .map(|h| h.lock().unwrap().conns.contains(&conn))
            .unwrap_or(false);
        if !covers {
            keep.push(lease);
            continue;
        }
        let lessee = lease
            .data::<crate::compositor::drm_lease::HoldData>()
            .and_then(|h| h.lock().unwrap().lessee);
        lease.finished();
        if let Some(lessee) = lessee {
            if let Some(out) = state.outputs.iter().find(|o| raw_conn(o) == conn) {
                match out.card.revoke_lease(lessee) {
                    Ok(()) => info!(
                        conn,
                        lessee = lessee.get(),
                        "lease revoked (connector gone)"
                    ),
                    Err(e) => warn!(conn, lessee = lessee.get(), error = %e,
                                    "revoke on gone connector failed — kernel may have dropped it"),
                }
            }
        }
    }
    state.comp.lease_live = keep;
    // `removed` on every minted connector object for it.
    state.comp.lease_conn_objs.retain(|c| c.is_alive());
    for c in &state.comp.lease_conn_objs {
        if c.data::<u32>().map(|r| *r) == Some(conn) {
            c.withdrawn();
        }
    }
}

/// The raw connector id a backend output wraps — the lookup key
/// between protocol objects and DRM objects.
fn raw_conn(out: &super::render::Output) -> u32 {
    u32::from(out.conn.handle())
}
