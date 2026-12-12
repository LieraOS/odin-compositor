// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Deferred buffer release — anchored on GPU render
//! completion, the point where the compositor provably stops
//! reading a displaced client buffer.
//!
//! The reference design (wlroots) releases a client buffer
//! when its renderer-side lock drops — practically one to two
//! frames of pipeline depth, because the pixels only have to
//! survive the compositor's own rendering, not the scanout.
//! Anchoring instead on page-flip completion (what this file
//! used to do) holds every buffer one or more extra frame
//! times: small double/triple-buffered client pools — Xwayland
//! runs on two to four — starve at the margin, and any hiccup
//! in the flip bookkeeping cascaded into the self-sustaining
//! video freezes users reported as "picture stops, audio runs,
//! mouse movement wakes it". The render fence passing is the
//! earliest moment correctness allows, so that is the anchor
//! now; the flip frontier survives only for outputs scanning
//! a client buffer directly, where the scanout itself is the
//! consumer.

use std::collections::VecDeque;

use wayland_server::protocol::{wl_buffer, wl_surface};
use wayland_server::Resource;

use super::syncobj::SyncPoint;
use super::{CompState, SurfaceData};

/// Wall-clock bound for any deferred release — the deadlock
/// breaker. The old sweep-counted fallback froze together
/// with the very starvation it was meant to bound, because a
/// starved client stops producing the damage that drives
/// sweeps. 250 ms is far beyond the legitimate pipeline depth
/// (two frames at 25 fps) and far below anything a user can
/// perceive as a stall.
const MAX_AGE: std::time::Duration = std::time::Duration::from_millis(250);

/// One output's flip frontier plus render ordinals. The flip
/// fields track kernel scanout completion — still the correct
/// anchor when a client buffer itself sits on the CRTC. The
/// render fields count compositing frames through the GPU.
#[derive(Default)]
pub struct FlipFrontier {
    /// Sweep of the newest flip submission.
    pub submitted: u64,
    /// Sweep of the newest COMPLETED flip (kernel event).
    pub completed: u64,
    /// Sweeps of submitted flips still awaiting their event.
    pub in_flight: VecDeque<u64>,
    /// Frames submitted to this output's renderer — the tag
    /// side of the release anchor.
    pub render_sub: u64,
    /// Newest render ordinal whose fence provably passed —
    /// every client buffer read up to that ordinal is free.
    pub render_done: u64,
}

/// Per-output tag half: output name plus the render ordinal
/// it had reached when the buffer was displaced.
type Mask = Vec<(String, u64)>;

impl CompState {
    /// Queue a displaced buffer for deferred release — tagged
    /// with the wall-clock time, the sweep (for the scanout
    /// path), and each intersected output's render ordinal.
    pub(crate) fn queue_release(&mut self, surf: &wl_surface::WlSurface, buf: wl_buffer::WlBuffer) {
        let mask = self.scan_mask(surf);
        self.pending_release
            .push_back((std::time::Instant::now(), self.sweep_no, mask, buf));
    }

    /// Same tagging for a syncobj release point — signaled when
    /// the buffer it covered is provably out of compositor use.
    pub(crate) fn queue_release_pt(&mut self, surf: &wl_surface::WlSurface, pt: SyncPoint) {
        let mask = self.scan_mask(surf);
        self.tsig_pending
            .push_back((std::time::Instant::now(), self.sweep_no, mask, pt));
    }

    /// Outputs whose rects intersect the surface's global rect,
    /// paired with their current render ordinal. The pairing is
    /// the release contract: the displaced buffer's last
    /// possible GPU read is a render submitted at or before
    /// that ordinal — odin's loop dispatches client state ahead
    /// of drawing it, so no later render can still sample the
    /// old buffer. An empty mask (off-screen, dead surface)
    /// means nothing samples it: release at the next drain.
    fn scan_mask(&self, surf: &wl_surface::WlSurface) -> Mask {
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
            .map(|o| {
                // +1 of margin: when the replacement buffer's
                // import is still on the worker thread, the draw
                // path falls back to the DISPLACED texture for a
                // frame — its last read can then be the render
                // after the commit, not the one before it. One
                // ordinal covers that window; anything longer is
                // the wall-clock cap's job.
                let ord = self
                    .flip_state
                    .get(o.name.as_str())
                    .map(|f| f.render_sub + 1)
                    .unwrap_or(0);
                (o.name.clone(), ord)
            })
            .collect()
    }

    /// A page_flip reached the kernel on this output — its
    /// completion event stays the scanout anchor for direct
    /// client-buffer scanout.
    pub fn note_flip_submitted(&mut self, out: &str) {
        let f = self.flip_state.entry(out.into()).or_default();
        f.submitted = self.sweep_no;
        f.in_flight.push_back(self.sweep_no);
    }

    /// The kernel reported this output's oldest flip completed.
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

    /// Frame submission bookkeeping for the render anchor —
    /// returns the ordinal the caller must attach to the
    /// frame's fence slot.
    pub(crate) fn note_render_submitted(&mut self, out: &str) -> u64 {
        let f = self.flip_state.entry(out.into()).or_default();
        f.render_sub += 1;
        f.render_sub
    }

    /// A frame fence passed — every client buffer the frame
    /// read is reusable now, so the release queues drain right
    /// here rather than at some later scanout milestone.
    pub(crate) fn note_render_fence(&mut self, out: &str, ord: u64) {
        if let Some(f) = self.flip_state.get_mut(out) {
            f.render_done = f.render_done.max(ord);
        }
        self.drain_releases();
    }

    /// Release every queued entry the frontier has passed. The
    /// per-output rule: outputs scanning a client buffer
    /// directly keep the strict scanout anchor (a completed
    /// post-tag flip, or proof none was ever submitted);
    /// everything else passes as soon as the output's GPU
    /// completed the render ordinal the tag carries — the
    /// pipeline-depth bound that keeps client buffer pools
    /// cycling instead of starving.
    pub(crate) fn drain_releases(&mut self) {
        let passed = |tag: u64, mask: &Mask| {
            mask.iter().all(|(n, ord)| {
                if self.direct_scanouts.contains(n.as_str()) {
                    match self.flip_state.get(n.as_str()) {
                        None => true,
                        Some(f) => {
                            f.completed > tag || (f.submitted <= tag && f.in_flight.is_empty())
                        }
                    }
                } else {
                    match self.flip_state.get(n.as_str()) {
                        // Output gone/never rendered — cannot
                        // hold the buffer.
                        None => true,
                        Some(f) => f.render_done >= *ord,
                    }
                }
            })
        };
        let mut keep = VecDeque::new();
        for (when, tag, mask, buf) in self.pending_release.drain(..) {
            if when.elapsed() >= MAX_AGE || passed(tag, &mask) {
                if buf.is_alive() {
                    buf.release();
                }
            } else {
                keep.push_back((when, tag, mask, buf));
            }
        }
        self.pending_release = keep;
        let mut keep = VecDeque::new();
        for (when, tag, mask, pt) in self.tsig_pending.drain(..) {
            if when.elapsed() >= MAX_AGE || passed(tag, &mask) {
                pt.signal();
            } else {
                keep.push_back((when, tag, mask, pt));
            }
        }
        self.tsig_pending = keep;
    }
}
