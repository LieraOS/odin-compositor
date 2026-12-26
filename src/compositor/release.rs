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

/// What a displaced buffer must wait for on one output.
#[derive(Clone, Copy)]
pub enum Anchor {
    /// Composite path: the output's GPU must have completed the
    /// render ordinal the tag carries — the point where the
    /// compositor provably stops sampling the buffer.
    Render(u64),
    /// The buffer itself sat on this output's CRTC at
    /// displacement time (direct scanout) — the scanout is the
    /// consumer, so only a completed flip submitted at or after
    /// the displacement sweep proves it replaced. Frozen into
    /// the tag at displacement time: whether the scanout MODE
    /// ends in between is irrelevant, because the CRTC does not
    /// care what mode the compositor is in.
    Scanout,
}

impl std::fmt::Display for Anchor {
    /// Compact diagnostic form — `r42` waits for render ordinal
    /// 42, `scan` waits for the replacing flip completion.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Anchor::Render(ord) => write!(f, "r{ord}"),
            Anchor::Scanout => write!(f, "scan"),
        }
    }
}

/// Per-output tag half: output name plus the anchor the
/// displaced buffer must wait for there.
type Mask = Vec<(String, Anchor)>;

impl CompState {
    /// Queue a displaced buffer for deferred release — tagged
    /// with the wall-clock time, the sweep (for the scanout
    /// path), and each output's anchor: render ordinal for the
    /// composite path, scanout flip completion where the buffer
    /// itself is on the CRTC.
    pub(crate) fn queue_release(&mut self, surf: &wl_surface::WlSurface, buf: wl_buffer::WlBuffer) {
        let mask = self.scan_mask(surf, Some(&buf.id()));
        self.pending_release
            .push_back((std::time::Instant::now(), self.sweep_no, mask, buf));
    }

    /// Same tagging for a syncobj release point — signaled when
    /// the buffer it covered is provably out of compositor use.
    /// `buf` is the buffer the release point belongs to — its
    /// identity decides the scanout anchor exactly like the
    /// wl_buffer path's own.
    pub(crate) fn queue_release_pt(
        &mut self,
        surf: &wl_surface::WlSurface,
        pt: SyncPoint,
        buf: Option<&wl_buffer::WlBuffer>,
    ) {
        let mask = self.scan_mask(surf, buf.map(|b| b.id()).as_ref());
        self.tsig_pending
            .push_back((std::time::Instant::now(), self.sweep_no, mask, pt));
    }

    /// Outputs whose rects intersect the surface's global rect,
    /// paired with their release anchor. The render pairing is
    /// the release contract: the displaced buffer's last
    /// possible GPU read is a render submitted at or before
    /// that ordinal — odin's loop dispatches client state ahead
    /// of drawing it, so no later render can still sample the
    /// old buffer. An empty mask (off-screen, dead surface)
    /// means nothing samples it: release at the next drain.
    ///
    /// The scanout override works per buffer, not per output
    /// mode: if `buf` is the buffer this output's CRTC may
    /// still be scanning (direct scanout flip offered, no
    /// replacing flip completed yet), the anchor hardens to
    /// flip completion — even when the surface rect no longer
    /// intersects the output, because a scanned buffer does not
    /// stop being scanned when its window moves away.
    fn scan_mask(
        &self,
        surf: &wl_surface::WlSurface,
        buf: Option<&wayland_server::backend::ObjectId>,
    ) -> Mask {
        let mut mask: Mask = match surf.data::<SurfaceData>() {
            None => Vec::new(),
            Some(sd) => {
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
                        (o.name.clone(), Anchor::Render(ord))
                    })
                    .collect()
            }
        };
        if let Some(bid) = buf {
            for (name, (scanned, _)) in self.scanout_scanning.iter() {
                if scanned == bid {
                    match mask.iter_mut().find(|(n, _)| n == name) {
                        Some(entry) => entry.1 = Anchor::Scanout,
                        None => mask.push((name.clone(), Anchor::Scanout)),
                    }
                }
            }
        }
        mask
    }

    /// A client buffer's direct-scanout flip was just offered
    /// on this output — from now until a later flip completion
    /// proves it replaced, the CRTC may be scanning that
    /// buffer's memory. Recorded with the submission sweep so
    /// the buffer's OWN flip completion (equal sweep — the
    /// event that puts it ON the CRTC) can never be mistaken
    /// for its replacement. Called strictly AFTER the offer
    /// succeeded, so any modeset bookkeeping inside the flip
    /// path cannot clear the record again.
    pub fn note_scanout_flip(&mut self, out: &str, buf: wayland_server::backend::ObjectId) {
        self.scanout_scanning.insert(out.into(), (buf, self.sweep_no));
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
    /// Every completed flip replaces whatever the CRTC scanned
    /// — so a scanout record whose submission sweep this
    /// completion passes is gone from the screen for certain.
    /// The scanout buffer's OWN completion carries the same
    /// submission sweep and must not clear it: that event is
    /// what puts the buffer ON the CRTC, not off it.
    pub fn note_flip_landed(&mut self, out: &str) {
        let mut completed_sweep = None;
        if let Some(f) = self.flip_state.get_mut(out) {
            f.completed = f.in_flight.pop_front().unwrap_or(f.submitted);
            completed_sweep = Some(f.completed);
        }
        if let Some(cs) = completed_sweep {
            if let Some((_, sub)) = self.scanout_scanning.get(out) {
                if cs > *sub {
                    self.scanout_scanning.remove(out);
                }
            }
        }
        self.drain_releases();
    }

    /// A set_crtc lands the fb on the CRTC immediately — no
    /// event follows, so the frontier advances in one step.
    /// Any flip still queued is dead by definition. Whatever a
    /// scanout record held is equally dead: a modeset rewrites
    /// the CRTC content synchronously.
    pub fn note_modeset(&mut self, out: &str) {
        let f = self.flip_state.entry(out.into()).or_default();
        f.submitted = self.sweep_no;
        f.completed = self.sweep_no;
        f.in_flight.clear();
        self.scanout_scanning.remove(out);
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
    /// per-output rule lives in the tag's anchor, frozen at
    /// displacement time: Scanout waits for a completed flip
    /// submitted at or after the displacement sweep — every
    /// such flip carries newer content than the displaced
    /// buffer by construction (scanout flips only ever target
    /// the currently shown buffer, and the CRTC's one-pending-
    /// flip pipeline is strictly ordered), so its completion
    /// proves the displaced buffer off the screen. Render
    /// passes as soon as the output's GPU completed the render
    /// ordinal the tag carries — the pipeline-depth bound that
    /// keeps client buffer pools cycling instead of starving.
    pub(crate) fn drain_releases(&mut self) {
        let passed = |tag: u64, mask: &Mask| {
            mask.iter().all(|(n, anchor)| {
                match self.flip_state.get(n.as_str()) {
                    // Output gone/never rendered — cannot
                    // hold the buffer.
                    None => true,
                    Some(f) => match anchor {
                        Anchor::Scanout => f.completed >= tag,
                        Anchor::Render(ord) => f.render_done >= *ord,
                    },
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
