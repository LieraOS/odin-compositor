// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! zwlr_screencopy_v1 — screenshots and screen sharing.
//!
//! The manager hands out one frame object per capture request.
//! We advertise shm geometry via `buffer` (+ `buffer_done` on
//! v3 binds), the client hands back a wl_shm buffer via `copy`,
//! and we composite the captured rect straight into its pool —
//! no intermediate allocation on the hot path, no GPU
//! dependency. (Zero-copy dmabuf capture is roadmap material.)
//!
//! The capture is the CURRENT scene state, taken at copy time —
//! grim-style one-shot screenshots don't need vblank sync.

use std::sync::atomic::{AtomicBool, Ordering};

use wayland_protocols_wlr::screencopy::v1::server::{
    zwlr_screencopy_frame_v1 as scf, zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
    zwlr_screencopy_manager_v1 as scm, zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};
use wayland_server::protocol::wl_shm;
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, Resource};

use super::{BufInfo, CompState};

// Re-export — mod.rs names the global through this path.
pub use wayland_protocols_wlr::screencopy::v1::server::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1 as ZwlrScreencopyManager;

/// Per-frame state on the frame object's user data.
struct FrameData {
    /// Capture rect in GLOBAL space — the output origin and any
    /// requested region offset are already folded in.
    rect: (i32, i32, i32, i32),
    /// Connector name of the captured output — the scanout-share
    /// lookup key.
    output: String,
    /// The output's global-space origin — scanout memory is
    /// output-local, so the capture rect translates back by this.
    out_origin: (i32, i32),
    /// Client asked for the cursor inside the capture.
    overlay: bool,
    /// Spec: exactly one copy per frame object.
    used: AtomicBool,
}

impl Dispatch<ZwlrScreencopyManagerV1, ()> for CompState {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &ZwlrScreencopyManagerV1,
        request: scm::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            scm::Request::CaptureOutput {
                frame,
                overlay_cursor,
                output,
            } => {
                let (x, y, w, h) = output_rect(state, &output);
                let name = output.data::<String>().cloned().unwrap_or_default();
                let frame = init.init::<ZwlrScreencopyFrameV1, FrameData>(
                    frame,
                    FrameData {
                        rect: (x, y, w as i32, h as i32),
                        output: name,
                        out_origin: (x, y),
                        overlay: overlay_cursor != 0,
                        used: AtomicBool::new(false),
                    },
                );
                send_buffer_offer(&frame, w, h);
            }
            scm::Request::CaptureOutputRegion {
                frame,
                overlay_cursor,
                x,
                y,
                width,
                height,
                output,
            } => {
                // Region coords are output-local — translate into
                // global space so the blit viewport lands right.
                let (ox, oy, ..) = output_rect(state, &output);
                let name = output.data::<String>().cloned().unwrap_or_default();
                let frame = init.init::<ZwlrScreencopyFrameV1, FrameData>(
                    frame,
                    FrameData {
                        rect: (ox + x, oy + y, width, height),
                        output: name,
                        out_origin: (ox, oy),
                        overlay: overlay_cursor != 0,
                        used: AtomicBool::new(false),
                    },
                );
                send_buffer_offer(&frame, width as u32, height as u32);
            }
            scm::Request::Destroy => {}
            _ => {}
        }
    }
}

/// Resolve the wl_output a client passed to its global-space
/// rect — the bound resource's userdata carries the connector
/// name. A stale/dead output (hot-unplugged between bind and
/// capture) falls back to the primary rect rather than failing.
fn output_rect(
    state: &CompState,
    output: &wayland_server::protocol::wl_output::WlOutput,
) -> (i32, i32, u32, u32) {
    output
        .data::<String>()
        .and_then(|name| state.layout.outputs.get(name.as_str()))
        .filter(|o| o.enabled)
        .map(|o| (o.x, o.y, o.mode.0, o.mode.1))
        .unwrap_or_else(|| state.layout.primary_rect())
}

/// Offer the shm geometry the client must allocate — XRGB8888
/// at output size, tight stride. On v3 the offer closes with
/// `buffer_done`; we don't send `linux_dmabuf` because dmabuf
/// capture isn't implemented (clients fall back to shm).
fn send_buffer_offer(frame: &ZwlrScreencopyFrameV1, w: u32, h: u32) {
    frame.buffer(wl_shm::Format::Xrgb8888, w, h, w * 4);
    if frame.version() >= 3 {
        frame.buffer_done();
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, FrameData> for CompState {
    fn request(
        state: &mut Self,
        client: &Client,
        frame: &ZwlrScreencopyFrameV1,
        request: scf::Request,
        data: &FrameData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            scf::Request::Copy { buffer } | scf::Request::CopyWithDamage { buffer } => {
                // Sandboxed clients never receive pixels — the
                // frame exists because objects must be born, but
                // the copy itself fails honestly on the wire.
                // Portal-mediated capture keeps working: the
                // portal is a host process and passes here.
                if super::sandbox::sandboxed(client) {
                    frame.failed();
                    return;
                }
                if data.used.swap(true, Ordering::SeqCst) {
                    frame.failed();
                    return;
                }
                let Some(info) = buffer.data::<BufInfo>() else {
                    frame.failed();
                    return;
                };
                let (_, _, w, h) = data.rect;
                if info.w != w || info.h != h || info.stride < w * 4 {
                    // Client gave us a buffer that doesn't match
                    // the advertised geometry — protocol-level
                    // failure, not a compositor bug.
                    frame.failed();
                    return;
                }
                let map = info.map.lock().unwrap();
                // offset/stride are i32 at the type level — a
                // negative offset would wrap `ptr.add(offset as
                // usize)` into an out-of-mapping write, and a
                // stride*h overflow could wrap `need` back into
                // range. Reject both before any pointer math.
                let need = info.offset.checked_add(info.stride.saturating_mul(h));
                if info.offset < 0
                    || map.ptr.is_null()
                    || need.is_none_or(|n| n < 0 || n as usize > map.len)
                {
                    frame.failed();
                    return;
                }
                // The capture source, in priority order:
                //
                // 1. The scanout bridge — the frame the GPU already
                //    rendered for this output. This is the ONLY path
                //    that sees dmabuf clients (Steam, Firefox GL):
                //    their pixels never touch CPU memory, so the
                //    per-surface composite below structurally cannot
                //    contain them.
                // 2. The CPU composite — fallback for outputs
                //    without scanout sharing (nested mode, client
                //    direct-scanout owning the CRTC, startup before
                //    the first flip).
                let lx = data.rect.0 - data.out_origin.0;
                let ly = data.rect.1 - data.out_origin.1;
                let mut tmp =
                    crate::scanout::read(&state.scanout_share, &data.output, lx, ly, w, h)
                        .unwrap_or_else(|| {
                            let mut tmp = vec![0u8; (w * 4 * h) as usize];
                            // composite() draws surfaces only — the backdrop
                            // a screenshot expects is our job: opaque black
                            // under everything.
                            for px in tmp.chunks_exact_mut(4) {
                                px.copy_from_slice(&[0, 0, 0, 255]);
                            }
                            state.composite(
                                &mut tmp,
                                w as u32,
                                h as u32,
                                data.rect.0,
                                data.rect.1,
                                false,
                                None,
                            );
                            tmp
                        });
                // overlay_cursor — the hardware cursor plane never
                // lands in scanout memory, so the capture draws the
                // cursor image itself when the client asked for it.
                if data.overlay {
                    draw_cursor_overlay(state, &mut tmp, w, h, data.out_origin);
                }
                let dst = unsafe { map.ptr.add(info.offset as usize) };
                for row in 0..h as usize {
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            tmp.as_ptr().add(row * (w * 4) as usize),
                            dst.add(row * info.stride as usize),
                            (w * 4) as usize,
                        );
                    }
                }
                drop(tmp);
                // Contents are rows top-to-bottom — no y_invert.
                frame.flags(scf::Flags::empty());
                if frame.version() >= 2 {
                    // No per-surface damage tracking yet — report
                    // the whole capture region as changed.
                    frame.damage(0, 0, w as u32, h as u32);
                }
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                frame.ready(
                    (now.as_secs() >> 32) as u32,
                    now.as_secs() as u32,
                    now.subsec_nanos(),
                );
            }
            scf::Request::Destroy => {}
            _ => {}
        }
    }
}

/// Draw the cursor into a capture frame — output-local pixels,
/// `out_origin` is the output's global-space position. Covers
/// the themed cursor image and the client-provided cursor
/// surface, mirroring the composite pass's precedence.
fn draw_cursor_overlay(
    state: &CompState,
    frame: &mut [u8],
    fw: i32,
    fh: i32,
    out_origin: (i32, i32),
) {
    let cx = state.ptr_pos.0 as i32 - out_origin.0;
    let cy = state.ptr_pos.1 as i32 - out_origin.1;
    if state.cursor_hidden.is_some() && state.cursor_img.is_none() {
        return;
    }
    if let Some(img) = &state.cursor_img {
        crate::cursor::blit_img(frame, fw as u32, fh as u32, img, cx - img.hx, cy - img.hy);
        return;
    }
    if let Some(surf) = state.cursor_surf.as_ref().filter(|s| s.is_alive()) {
        if let Some(sd) = surf.data::<super::SurfaceData>() {
            super::composite::draw_at(
                frame,
                fw as u32,
                fh as u32,
                sd,
                cx - state.cursor_hotspot.0,
                cy - state.cursor_hotspot.1,
                None,
            );
        }
    }
}
