// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! wp_pointer_warp_v1 — client-requested pointer repositioning.
//!
//! Games warp the cursor to the window center (or a locked
//! anchor) — without this protocol they either stay silent and
//! the crosshair drifts, or fall back to X11-style tricks that
//! don't exist under Wayland. The spec's rules are honored
//! literally: the serial must be a real enter serial issued to
//! the client, the target must lie inside the surface, and the
//! warp is honored when the surface holds pointer focus or an
//! implicit grab — otherwise the request is ignored (the
//! protocol calls honoring implementation-defined, so an
//! ignored warp is legal and never an error).

use wayland_protocols::wp::pointer_warp::v1::server::wp_pointer_warp_v1::{self, WpPointerWarpV1};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

use super::{CompState, SurfaceData};

impl GlobalDispatch<WpPointerWarpV1, ()> for CompState {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<WpPointerWarpV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init::<WpPointerWarpV1, ()>(resource, ());
    }
}

impl Dispatch<WpPointerWarpV1, ()> for CompState {
    fn request(
        state: &mut CompState,
        client: &Client,
        _res: &WpPointerWarpV1,
        req: wp_pointer_warp_v1::Request,
        _udata: &(),
        _dh: &DisplayHandle,
        _init: &mut DataInit<'_, CompState>,
    ) {
        match req {
            wp_pointer_warp_v1::Request::WarpPointer {
                surface,
                pointer,
                x,
                y,
                serial,
            } => {
                // Serial check — the client must quote a real
                // enter serial it received. Any surface of the
                // client counts per spec.
                *state.warp_stat_req.lock().unwrap() += 1;
                let valid = state
                    .last_enter_serial
                    .get(&client.id())
                    .map(|s| *s == serial)
                    .unwrap_or(false);
                if !valid || !surface.is_alive() {
                    *state.warp_stat_serial.lock().unwrap() += 1;
                    return;
                }
                let Some(sd) = surface.data::<SurfaceData>() else {
                    return;
                };
                // Focus rule — honor for the focused surface and
                // during implicit grabs (drag/resize), ignore
                // warps aimed elsewhere. Pointer identity check:
                // the warp must come through the bound pointer
                // of this seat.
                let focused = state
                    .focus
                    .as_ref()
                    .map(|f| f.id() == surface.id())
                    .unwrap_or(false);
                let grabbed = state
                    .grab
                    .as_ref()
                    .map(|g| g.surf.id() == surface.id())
                    .unwrap_or(false);
                let our_pointer = pointer
                    .client()
                    .map(|c| c.id() == client.id())
                    .unwrap_or(false);
                if !(focused || grabbed) || !our_pointer {
                    *state.warp_stat_focus.lock().unwrap() += 1;
                    return;
                }
                // Bounds rule — outside the surface is a reject.
                let (sw, sh) = state.surf_size(sd);
                let (lx, ly) = (x, y);
                if lx < 0.0 || ly < 0.0 || lx >= sw as f64 || ly >= sh as f64 {
                    return;
                }
                // Surface-local → global → the same motion path
                // every libinput event takes (damage, relative
                // deltas, confine — a warp under an active
                // confine gets clamped, which is correct).
                let (gx, gy) = state.local_origin(&surface);
                let (ox, oy) = *sd.offset.lock().unwrap();
                *state.warp_stat_done.lock().unwrap() += 1;
                state.ptr_motion(gx + ox as f64 + lx, gy + oy as f64 + ly);
            }
            wp_pointer_warp_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

/// Global registration — version 1.
pub(crate) fn register(dh: &DisplayHandle) {
    dh.create_global::<CompState, WpPointerWarpV1, ()>(1, ());
}
