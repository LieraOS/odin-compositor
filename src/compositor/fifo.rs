// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! wp_fifo_v1 — display-refresh readiness constraints for
//! surface content updates.
//!
//! The protocol is the modern frame-pacing mechanism: a client
//! arms a barrier with `set_barrier` on every commit and gates
//! the next one with `wait_barrier`, which caps the surface at
//! one content update per refresh cycle without the round-trip
//! latency of wl_surface.frame callbacks. Gamescope/mesa class
//! clients use exactly this pattern.
//!
//! Implementation shape: the requests are double-buffered
//! surface state (recorded in `fifo_pend`, applied atomically
//! in commit_apply). The barrier condition lives in
//! `fifo_barrier` — set when a barriered commit latches, cleared
//! at the first present after it (the spec's "latching
//! deadline"). A commit carrying wait_barrier while the
//! condition is present is not ready: its attach is held in
//! `fifo_stash` and lands when the barrier clears, using the
//! same discipline as the sync fence stash.

use wayland_protocols::wp::fifo::v1::server::{
    wp_fifo_manager_v1::{self, WpFifoManagerV1},
    wp_fifo_v1::{self, WpFifoV1},
};
use wayland_server::protocol::wl_surface;
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

use super::{CompState, SurfaceData};

impl GlobalDispatch<WpFifoManagerV1, ()> for CompState {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<WpFifoManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init::<WpFifoManagerV1, ()>(resource, ());
    }
}

impl Dispatch<WpFifoManagerV1, ()> for CompState {
    fn request(
        _state: &mut CompState,
        _client: &Client,
        _res: &WpFifoManagerV1,
        req: wp_fifo_manager_v1::Request,
        _udata: &(),
        _dh: &DisplayHandle,
        init: &mut DataInit<'_, CompState>,
    ) {
        match req {
            wp_fifo_manager_v1::Request::GetFifo { id, surface } => {
                // One fifo object per surface — a second one is
                // a fatal protocol error on the manager.
                let taken = surface
                    .data::<SurfaceData>()
                    .map(|sd| sd.fifo_obj.lock().unwrap().is_some())
                    .unwrap_or(false);
                if taken {
                    _dh.post_error(
                        _res,
                        wp_fifo_manager_v1::Error::AlreadyExists as u32,
                        "fifo object already exists for surface".to_string(),
                    );
                    return;
                }
                let obj = init.init(id, surface.clone());
                if let Some(sd) = surface.data::<SurfaceData>() {
                    *sd.fifo_obj.lock().unwrap() = Some(obj);
                }
            }
            wp_fifo_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<WpFifoV1, wl_surface::WlSurface> for CompState {
    fn request(
        _state: &mut CompState,
        _client: &Client,
        res: &WpFifoV1,
        req: wp_fifo_v1::Request,
        udata: &wl_surface::WlSurface,
        dh: &DisplayHandle,
        _init: &mut DataInit<'_, CompState>,
    ) {
        // The bound surface rides in the object's udata — a
        // dead surface raises surface_destroyed on any
        // remaining request.
        let surf = udata.clone();
        if !surf.is_alive() {
            match req {
                wp_fifo_v1::Request::Destroy => {}
                _ => {
                    dh.post_error(
                        res,
                        wp_fifo_v1::Error::SurfaceDestroyed as u32,
                        "the fifo surface is gone".to_string(),
                    );
                }
            }
            return;
        };
        let Some(sd) = surf.data::<SurfaceData>() else {
            return;
        };
        let _ = res;
        match req {
            wp_fifo_v1::Request::SetBarrier => {
                // Double-buffered: arms the barrier for the
                // content update of the NEXT commit.
                sd.fifo_pend.lock().unwrap().0 = true;
            }
            wp_fifo_v1::Request::WaitBarrier => {
                sd.fifo_pend.lock().unwrap().1 = true;
            }
            wp_fifo_v1::Request::Destroy => {
                *sd.fifo_obj.lock().unwrap() = None;
            }
            _ => {}
        }
    }
}

/// Global registration — version 1, the only one that exists.
pub(crate) fn register(dh: &DisplayHandle) {
    dh.create_global::<CompState, WpFifoManagerV1, ()>(1, ());
}

impl CompState {
    /// Latching-deadline tick for the pacing protocols — runs
    /// from frame_done, i.e. at every present. Two jobs:
    ///
    ///   * clear every fifo barrier — the spec's "cleared
    ///     immediately after the following latching deadline";
    ///   * land held attaches whose constraint just satisfied —
    ///     fifo stashes whose barrier cleared, commit-timing
    ///     stashes whose timestamp the presentation clock
    ///     passed.
    ///
    /// Iterates the same surface set frame callbacks use;
    /// fifo/commit-timing surfaces are toplevels in practice
    /// (subsurfaces in synchronized mode must ignore the
    /// constraint per spec anyway).
    pub(crate) fn pacing_tick(&mut self) {
        let (now_s, now_n) = super::commit_timing::clock_now();
        let surfs: Vec<wl_surface::WlSurface> = self
            .order
            .iter()
            .cloned()
            .chain(self.popups.iter().map(|p| p.surf.clone()))
            .chain(self.layers.iter().map(|l| l.surf.clone()))
            .collect();
        for surf in surfs {
            if !surf.is_alive() {
                continue;
            }
            let Some(sd) = surf.data::<SurfaceData>() else {
                continue;
            };
            sd.fifo_barrier
                .store(false, std::sync::atomic::Ordering::SeqCst);
            if let Some((buf, arm)) = sd.fifo_stash.lock().unwrap().take() {
                if buf.is_alive() {
                    self.pace_land(&surf, sd, buf);
                    if arm {
                        // The held update latches NOW — its
                        // barrier condition starts here.
                        sd.fifo_barrier
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }
            let due = {
                let stash = sd.ct_stash.lock().unwrap();
                match stash.as_ref() {
                    Some((_, s, n)) => (*s, *n) <= (now_s, now_n),
                    None => false,
                }
            };
            if due {
                if let Some((buf, ..)) = sd.ct_stash.lock().unwrap().take() {
                    if buf.is_alive() {
                        self.pace_land(&surf, sd, buf);
                    }
                }
            }
        }
    }

    /// Install a pacing-held buffer as the surface's shown
    /// frame — the same landing discipline as the sync fence
    /// stash: displaced buffer defers its release, texture
    /// state forces a full upload, the whole rect damages.
    fn pace_land(
        &mut self,
        surf: &wl_surface::WlSurface,
        data: &SurfaceData,
        buf: wayland_server::protocol::wl_buffer::WlBuffer,
    ) {
        let next_id = buf.id();
        data.commit_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let prev = data.shown_buf.lock().unwrap().replace(buf);
        // The displaced buffer's release point rides the same
        // deferred-signal staging as the direct commit path —
        // missing this handover leaked one never-signaled point
        // per pacing-landed frame on surfaces that mix explicit
        // sync with pacing gates, shrinking the client's usable
        // pool one buffer at a time. The landing commit itself
        // carries no release point: the stash path only holds
        // rel=None commits by construction of the commit gate,
        // so release_of is empty after the take().
        if let Some(pt) = data.release_of.lock().unwrap().take() {
            self.queue_release_pt(surf, pt, prev.as_ref());
        }
        if let Some(old) = prev {
            if old.is_alive() && old.id() != next_id {
                self.queue_release(surf, old);
            }
        }
        {
            let mut u = data.upload_damage.lock().unwrap();
            u.2 = None;
            u.3 = data.commit_gen.load(std::sync::atomic::Ordering::SeqCst);
        }
        let (w, h) = self.surf_size(data);
        let (dx, dy) = self.local_origin(surf);
        let (sx, sy) = *data.offset.lock().unwrap();
        self.damage.push((dx as i32 + sx, dy as i32 + sy, w, h));
        self.dirty = true;
        // Same deferred-landing discipline as the sync-fence
        // stash — a pacing-held first frame must still map
        // its window once it lands.
        self.role_pick(surf, data);
    }
}
