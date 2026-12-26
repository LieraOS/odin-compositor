// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! `wp_presentation` — precise presentation feedback for video
//! players and frame-paced apps. Each `feedback` request hands
//! the surface a one-shot callback; at the next present that
//! includes it we report the CLOCK_MONOTONIC present time, the
//! output refresh interval and a rolling sequence number.
//! Destroyed surfaces get `discarded` instead.

pub use wayland_protocols::wp::presentation_time::server::wp_presentation::WpPresentation;
use wayland_protocols::wp::presentation_time::server::{
    wp_presentation::{self},
    wp_presentation_feedback::{self, Kind, WpPresentationFeedback},
};

use wayland_server::{DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

use super::{now_ms, CompState, SurfaceData};

impl GlobalDispatch<WpPresentation, ()> for CompState {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &wayland_server::Client,
        resource: New<WpPresentation>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let obj = data_init.init::<WpPresentation, ()>(resource, ());
        // clock_id is a mandatory once-per-bind event: clients
        // (Chromium's presentation-time scheduler, GTK4) decide
        // whether they can trust the feedback timestamps by it.
        // With the event missing a strict client treats every
        // presented() timestamp as uninterpretable. The value is
        // the linux clockid — CLOCK_MONOTONIC is 1, matching the
        // clock_gettime(Monotonic) source used in present_feedback.
        obj.clock_id(1);
    }
}

impl Dispatch<WpPresentation, ()> for CompState {
    fn request(
        _state: &mut Self,
        _client: &wayland_server::Client,
        _resource: &WpPresentation,
        request: wp_presentation::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        dinit: &mut DataInit<'_, Self>,
    ) {
        match request {
            wp_presentation::Request::Feedback { surface, callback } => {
                let fb = dinit.init::<WpPresentationFeedback, ()>(callback, ());
                if let Some(sd) = surface.data::<SurfaceData>() {
                    sd.present_fbs.lock().unwrap().push(fb);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WpPresentationFeedback, ()> for CompState {
    /// One-shot objects — the protocol defines no client
    /// requests on feedback; `destroy` arrives as Resource
    /// teardown, not a request.
    fn request(
        _state: &mut Self,
        _client: &wayland_server::Client,
        _resource: &WpPresentationFeedback,
        _request: wp_presentation_feedback::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        _dinit: &mut DataInit<'_, Self>,
    ) {
    }
}

impl CompState {
    /// Fire `presented` for every feedback whose surface just
    /// went through this output's present. `out_name` selects
    /// the wl_output object and the refresh interval reported.
    pub fn present_feedback(&mut self, out_name: &str) {
        // sync_output must carry THIS client's wl_output — every
        // client binds its own wl_output resource, and posting an
        // object from a different client is a fatal protocol bug.
        // Borrowed, not cloned — the lookups below are immutable
        // field reads that coexist with the surface iteration.
        let outs = &self.outputs;
        let hz = self
            .layout
            .outputs
            .get(out_name)
            .map(|o| o.mode.2)
            .unwrap_or(60)
            .max(1);
        let refresh = 1_000_000_000u32 / hz;
        self.present_seq = self.present_seq.wrapping_add(1);
        let seq = self.present_seq;
        // CLOCK_MONOTONIC — the clock presentation-time is
        // defined against.
        let ts = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
        let (sec, nsec) = (ts.tv_sec as u64, ts.tv_nsec as u32);
        // Presentation feedback carries the same visibility gate
        // as frame callbacks: a surface nobody presents on this
        // output must not report a present that never happened.
        let locked = self.session_locked();
        for surf in self
            .order
            .iter()
            .chain(self.popups.iter().map(|p| &p.surf))
            .chain(self.layers.iter().map(|l| &l.surf))
        {
            if !locked && !self.surf_shown_on(surf, out_name) && !self.geo_shown_on(surf, out_name)
            {
                continue;
            }
            let Some(sd) = surf.data::<SurfaceData>() else {
                continue;
            };
            let mut fbs = sd.present_fbs.lock().unwrap();
            for fb in fbs.drain(..) {
                if !fb.is_alive() {
                    continue;
                }
                let fb_client = fb.client().map(|c| c.id());
                if let Some((o, _)) = outs
                    .iter()
                    .find(|(o, n)| n == out_name && o.client().map(|c| c.id()) == fb_client)
                {
                    fb.sync_output(o);
                }
                fb.presented(
                    (sec >> 32) as u32,
                    sec as u32,
                    nsec,
                    refresh,
                    (seq >> 32) as u32,
                    seq as u32,
                    Kind::empty(),
                );
            }
        }
    }
}

/// Drain one surface's frame-callback queue plus every
/// subsurface below it, recursively. The Wayland contract knows
/// no exception for subsurfaces: their content composites as
/// part of the parent's frame, so when that frame presents,
/// the children's callbacks are just as due as the parent's.
/// Without this a client pacing itself on child-layer
/// callbacks — Firefox's NativeLayerWayland does exactly that
/// for video — wedges after its first frame: the frozen
/// picture, running audio, mouse-revival defect. Children are
/// collected before recursing so no sub_stack lock is held
/// across the recursive call.
pub(crate) fn drain_frames_tree(surf: &wayland_server::protocol::wl_surface::WlSurface, now: u32) {
    let Some(sd) = surf.data::<SurfaceData>() else {
        return;
    };
    {
        let mut q = sd.frames.lock().unwrap();
        for (cb, _) in q.drain(..) {
            cb.done(now);
        }
    }
    let kids: Vec<wayland_server::protocol::wl_surface::WlSurface> = sd
        .sub_stack
        .lock()
        .unwrap()
        .iter()
        .filter_map(|it| match it {
            super::SubItem::Child(c) => Some(c.clone()),
            _ => None,
        })
        .collect();
    for c in kids {
        drain_frames_tree(&c, now);
    }
}

impl CompState {
    pub fn frame_done(&mut self, out_name: &str) {
        self.present_feedback(out_name);
        // The fifo/commit-timing latch runs on PRESENTED sweeps
        // only — `frame_done` also lands from drains that
        // presented nothing, and counting call sites instead of
        // sweeps let a second output's presents fire the latch
        // mid-frame.
        if self.presented_sweep != self.release_sweep {
            self.release_sweep = self.presented_sweep;
            // The present IS the latching deadline — fifo
            // barriers clear and pacing-held attaches land here.
            self.pacing_tick();
        }
        // Buffer/syncobj releases are anchored on flip-completion
        // events (`note_flip_landed`); this periodic drain only
        // catches the age fallback and outputs that stopped
        // presenting.
        self.drain_releases();
        // Frame callbacks fire per output, and only for surfaces
        // whose pixels that output actually presents. The previous
        // design drained every queue on the first frame_done of a
        // sweep — minimized windows, hidden workspaces, surfaces
        // on the other monitor all received pacing ticks, which
        // dragged every client into continuous max-rate redraws;
        // each redraw committed fresh damage and kept the loop
        // alive on its own. The queues drain destructively, so a
        // second frame_done inside one sweep is a no-op anyway.
        let now = now_ms();
        let locked = self.session_locked();
        // Toplevels — workspace-bound, the dominant churn source.
        for surf in self.order.iter() {
            let show = if locked {
                false
            } else {
                self.surf_shown_on(surf, out_name)
            };
            if show {
                drain_frames_tree(surf, now);
            }
        }
        // Popups ride their parent's visibility — a popup over a
        // shown window is part of that output's frame.
        for p in self.popups.iter() {
            let parent_shown = !locked && self.surf_shown_on(&p.parent, out_name);
            if parent_shown {
                drain_frames_tree(&p.surf, now);
            }
        }
        // Layers are output-bound, not workspace-bound — the
        // connector the layer anchored to decides, geometry is
        // the fallback for unbound layers.
        for l in self.layers.iter() {
            let bound = l.output.as_ref().and_then(|lo| {
                self.outputs
                    .iter()
                    .find(|(o, _)| o == lo)
                    .map(|(_, n)| n.clone())
            });
            let show = if locked {
                false
            } else {
                match bound {
                    Some(n) => n == out_name,
                    None => self.geo_shown_on(&l.surf, out_name),
                }
            };
            if show {
                drain_frames_tree(&l.surf, now);
            }
        }
        // X11 override-redirect windows float like popups but
        // carry their own geometry.
        if !locked {
            for surf in self.xpopups.iter() {
                if self.geo_shown_on(surf, out_name) {
                    drain_frames_tree(surf, now);
                }
            }
            // The cursor surface presents on whichever output
            // the pointer is on — it never joins any of the
            // sets above, so without this drain its frame
            // callbacks never fire and cursor-update pacing
            // clients (xwayland) wedge after their first image.
            self.cursor_frame_done(out_name, now);
        }
        // Session-lock surfaces are the only ones presented while
        // locked — they pace normally.
        if locked {
            for surf in self.lock_surfaces() {
                drain_frames_tree(&surf, now);
            }
        }
    }
}
