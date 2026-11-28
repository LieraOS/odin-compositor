// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! wp_commit_timing_v1 — client-provided target timestamps for
//! content updates.
//!
//! Mesa/game-class clients use this to say "present this frame
//! as closely as possible to, but not before, time T". The
//! timestamp rides the commit as double-buffered state; a
//! future timestamp holds the attach in `ct_stash` until the
//! presentation clock passes it, at which point the landing
//! follows the same discipline as the fifo/sync stashes.
//!
//! The compositor's presentation clock is CLOCK_MONOTONIC —
//! the same clock wp_presentation advertises, so client and
//! compositor never disagree about the domain.

use wayland_protocols::wp::commit_timing::v1::server::{
    wp_commit_timer_v1::{self, WpCommitTimerV1},
    wp_commit_timing_manager_v1::{self, WpCommitTimingManagerV1},
};
use wayland_server::protocol::wl_surface;
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

use super::{CompState, SurfaceData};

impl GlobalDispatch<WpCommitTimingManagerV1, ()> for CompState {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<WpCommitTimingManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init::<WpCommitTimingManagerV1, ()>(resource, ());
    }
}

impl Dispatch<WpCommitTimingManagerV1, ()> for CompState {
    fn request(
        _state: &mut CompState,
        _client: &Client,
        res: &WpCommitTimingManagerV1,
        req: wp_commit_timing_manager_v1::Request,
        _udata: &(),
        dh: &DisplayHandle,
        init: &mut DataInit<'_, CompState>,
    ) {
        match req {
            wp_commit_timing_manager_v1::Request::GetTimer { id, surface } => {
                let taken = surface
                    .data::<SurfaceData>()
                    .map(|sd| sd.ct_obj.lock().unwrap().is_some())
                    .unwrap_or(false);
                if taken {
                    dh.post_error(
                        res,
                        wp_commit_timing_manager_v1::Error::CommitTimerExists as u32,
                        "commit timer already exists for surface".to_string(),
                    );
                    return;
                }
                let obj = init.init(id, surface.clone());
                if let Some(sd) = surface.data::<SurfaceData>() {
                    *sd.ct_obj.lock().unwrap() = Some(obj);
                }
            }
            wp_commit_timing_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<WpCommitTimerV1, wl_surface::WlSurface> for CompState {
    fn request(
        _state: &mut CompState,
        _client: &Client,
        res: &WpCommitTimerV1,
        req: wp_commit_timer_v1::Request,
        udata: &wl_surface::WlSurface,
        dh: &DisplayHandle,
        _init: &mut DataInit<'_, CompState>,
    ) {
        if !udata.is_alive() {
            match req {
                wp_commit_timer_v1::Request::Destroy => {}
                _ => {
                    dh.post_error(
                        res,
                        wp_commit_timer_v1::Error::SurfaceDestroyed as u32,
                        "the timer surface is gone".to_string(),
                    );
                }
            }
            return;
        }
        let Some(sd) = udata.data::<SurfaceData>() else {
            return;
        };
        match req {
            wp_commit_timer_v1::Request::SetTimestamp {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                // Spec validation: nanoseconds must stay below
                // one second, and a commit must consume one
                // timestamp before the next may be set.
                if tv_nsec >= 1_000_000_000 {
                    dh.post_error(
                        res,
                        wp_commit_timer_v1::Error::InvalidTimestamp as u32,
                        "tv_nsec out of range".to_string(),
                    );
                    return;
                }
                let mut pend = sd.ct_pend.lock().unwrap();
                if pend.is_some() {
                    dh.post_error(
                        res,
                        wp_commit_timer_v1::Error::TimestampExists as u32,
                        "timestamp already pending for the next commit".to_string(),
                    );
                    return;
                }
                let secs = ((tv_sec_hi as u64) << 32) | tv_sec_lo as u64;
                *pend = Some((secs, tv_nsec));
            }
            wp_commit_timer_v1::Request::Destroy => {
                *sd.ct_obj.lock().unwrap() = None;
            }
            _ => {}
        }
    }
}

/// Global registration — version 1.
pub(crate) fn register(dh: &DisplayHandle) {
    dh.create_global::<CompState, WpCommitTimingManagerV1, ()>(1, ());
}

/// Monotonic presentation clock as (secs, nsecs) — the same
/// domain wp_presentation feeds.
pub(crate) fn clock_now() -> (u64, u32) {
    let t = std::time::SystemTime::now();
    let _ = t; // monotonic below — system time only anchors nothing
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as u64, ts.tv_nsec as u32)
}
