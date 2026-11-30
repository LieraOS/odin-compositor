// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Deferred buffer release — the wlroots model: a client's
//! `wl_buffer` (and its syncobj release point) goes back once
//! the frame that replaced it actually reached the scanout.
//!
//! The reference compositors anchor this on the page-flip
//! completion event: the event for frame N means frame N-1 —
//! the last one still sampling the displaced buffer — left the
//! CRTC. Odin mirrors that with sweep tags: each displaced
//! buffer carries the sweep it was queued in plus the set of
//! outputs that could still be sampling it (the surface's
//! output intersection). It releases once every masked output
//! completed a flip submitted after that sweep — ~1 flip event
//! of delay, not counted frame_done calls (the -11 flicker)
//! and not multi-sweep staging (the -13 stall).

use std::collections::VecDeque;

use wayland_server::protocol::{wl_buffer, wl_surface};
use wayland_server::Resource;

use super::syncobj::SyncPoint;
use super::{CompState, SurfaceData};

/// Buffers unreleased past this age get let go regardless —
/// bounds the queue when an output dies mid-flight.
const MAX_AGE_SWEEPS: u64 = 120;

/// One output's flip frontier: which submission sweeps the
/// CRTC has caught up to.
#[derive(Default)]
pub struct FlipFrontier {
    /// Sweep of the newest flip submission.
    pub submitted: u64,
    /// Sweep of the newest COMPLETED flip (kernel event).
    pub completed: u64,
    /// Sweeps of submitted flips still awaiting their event.
    pub in_flight: VecDeque<u64>,
}

impl CompState {
    /// Queue a displaced buffer for deferred release — tagged
    /// with the current sweep and the outputs intersecting the
    /// surface's rect (the ones that could still be sampling
    /// it in their scanned frame).
    pub(crate) fn queue_release(&mut self, surf: &wl_surface::WlSurface, buf: wl_buffer::WlBuffer) {
        let mask = self.scan_mask(surf);
        self.pending_release.push_back((self.sweep_no, mask, buf));
    }

    /// Same tagging for a syncobj release point — signaled when
    /// the buffer it covered is provably off every CRTC.
    pub(crate) fn queue_release_pt(&mut self, surf: &wl_surface::WlSurface, pt: SyncPoint) {
        let mask = self.scan_mask(surf);
        self.tsig_pending.push_back((self.sweep_no, mask, pt));
    }

    /// Outputs whose rects intersect the surface's global rect —
    /// the set that may still hold its old buffer in a scanned
    /// frame. Empty set (fully off-screen, dead surface) means
    /// nothing samples it: release at the next drain.
    fn scan_mask(&self, surf: &wl_surface::WlSurface) -> Vec<String> {
        let Some(sd) = surf.data::<SurfaceData>() else {
            return Vec::new();
        };
        let (w, h) = self.surf_size(sd);
        let (px, py) = self.local_origin(surf);
        let (x1, y1) = (px + w as f64, py + h as f64);
        self.layout
            .outputs
            .values()
            .filter(|o| o.enabled)
            .filter(|o| {
                px < (o.x + o.mode.0 as i32) as f64
                    && py < (o.y + o.mode.1 as i32) as f64
                    && x1 > o.x as f64
                    && y1 > o.y as f64
            })
            .map(|o| o.name.clone())
            .collect()
    }

    /// A page_flip reached the kernel on this output — its
    /// completion event becomes the release anchor once it
    /// lands.
    pub fn note_flip_submitted(&mut self, out: &str) {
        let f = self.flip_state.entry(out.into()).or_default();
        f.submitted = self.sweep_no;
        f.in_flight.push_back(self.sweep_no);
    }

    /// The kernel reported this output's oldest flip completed —
    /// the frame it replaced just left the CRTC. Drain the
    /// release queue against the new frontier.
    pub fn note_flip_landed(&mut self, out: &str) {
        if let Some(f) = self.flip_state.get_mut(out) {
            f.completed = f.in_flight.pop_front().unwrap_or(f.submitted);
        }
        self.drain_releases();
    }

    /// A set_crtc lands the fb on the CRTC immediately — no
    /// event follows, so the frontier advances in one step.
    /// Any flip still queued is dead by definition.
    pub fn note_modeset(&mut self, out: &str) {
        let f = self.flip_state.entry(out.into()).or_default();
        f.submitted = self.sweep_no;
        f.completed = self.sweep_no;
        f.in_flight.clear();
        self.drain_releases();
    }

    /// Release every queued entry the frontier has passed:
    /// releasable once each masked output either completed a
    /// post-tag flip, or provably never submitted one (its
    /// scanned frame predates the displacement — its sample
    /// of the buffer retired long ago).
    pub(crate) fn drain_releases(&mut self) {
        let passed = |tag: u64, mask: &[String]| {
            mask.iter().all(|n| match self.flip_state.get(n.as_str()) {
                // Output gone/never flipped — cannot hold it.
                None => true,
                Some(f) => f.completed > tag || (f.submitted <= tag && f.in_flight.is_empty()),
            })
        };
        let stale = self.sweep_no.saturating_sub(MAX_AGE_SWEEPS);
        let mut keep = VecDeque::new();
        for (tag, mask, buf) in self.pending_release.drain(..) {
            if tag < stale || passed(tag, &mask) {
                if buf.is_alive() {
                    buf.release();
                }
            } else {
                keep.push_back((tag, mask, buf));
            }
        }
        self.pending_release = keep;
        let mut keep = VecDeque::new();
        for (tag, mask, pt) in self.tsig_pending.drain(..) {
            if tag < stale || passed(tag, &mask) {
                pt.signal();
            } else {
                keep.push_back((tag, mask, pt));
            }
        }
        self.tsig_pending = keep;
    }
}
