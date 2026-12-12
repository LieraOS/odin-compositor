// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Client-buffer direct-scanout candidate detection — when the
//! whole scene on an output is a single buffer covering the
//! rect 1:1, the DRM backend can flip that buffer's dmabuf
//! straight to the CRTC instead of compositing it first.
//!
//! The cover rule for direct scanout: the TOPMOST item
//! intersecting the output must cover it completely — everything
//! completely — everything below is fully occluded, and any
//! item above it (popups, OSD layers, subsurfaces) fails the
//! cover test and falls back to compositing. Legacy page-flip
//! has no source offset or scaling, so the buffer must sit
//! exactly at the output origin at mode size.

use wayland_server::protocol::wl_surface::WlSurface;
use wayland_server::Resource;

use super::{BufInfo, CompState, SurfaceData};

impl CompState {
    /// The surface eligible for client-buffer direct scanout on
    /// the output rect `(ox, oy, w, h)` — `Some` only when the
    /// topmost scene item intersecting the rect covers it
    /// completely, shows an unscaled dmabuf at mode size, and
    /// draws fully opaque. A `None` answer means the composite
    /// path must run; it is the common case and costs nothing.
    pub fn direct_scan_candidate(&self, ox: i32, oy: i32, w: i32, h: i32) -> Option<WlSurface> {
        let top = self.scene().into_iter().rev().find(|it| {
            let (ix, iy) = it.pos();
            let (iw, ih) = it.extent();
            // Intersect test in global scene space — fills and
            // surfaces both occlude, so every item counts here.
            ix + iw > ox && iy + ih > oy && ix < ox + w && iy < oy + h
        })?;
        let super::render::SceneItem::Surf { surf, x, y } = &top else {
            // Which scene item blocks scanout — panel layer,
            // OSD, fill — decides the whole investigation, so
            // log it state-changed rather than guessing.
            self.direct_scan_note(ox, oy, "top is fill or layer");
            return None; // a compositor fill on top means composite
        };
        let (ix, iy) = (*x, *y);
        let sd = surf.data::<SurfaceData>()?;
        // Covers means the buffer's top-left is exactly the
        // output origin — legacy flips scan the fb from (0,0),
        // so any offset would present a misaligned frame.
        let (bw, bh, has_dma, fmt) = {
            let shown = sd.shown_buf.lock().unwrap();
            let bi = shown.as_ref()?.data::<BufInfo>()?;
            (bi.w, bi.h, bi.dma.is_some(), bi.format)
        };
        // wl_shm fourcc values for XRGB8888/ARGB8888 — dmabuf
        // validation already restricts to these two, but the
        // check stays explicit for the shm-buffer corner case
        // (a plain shm fullscreen is not scannable anyway).
        const XR24: u32 = 0x34325258;
        const AR24: u32 = 0x34325241;
        if !has_dma || !matches!(fmt, XR24 | AR24) {
            self.direct_scan_note(ox, oy, if !has_dma {
                "top buffer not dmabuf"
            } else {
                "format not XR24/AR24"
            });
            return None;
        }
        // Viewport crop/scale and per-surface alpha change the
        // on-screen pixels — the CRTC would show the raw buffer,
        // so those surfaces must keep compositing. An IDENTITY
        // viewport is exempt: src covering exactly the buffer
        // and dst equal to the buffer size mean the on-screen
        // pixels ARE the raw buffer, scaling nothing — several
        // toolkits attach such a viewport unconditionally, and
        // rejecting it costs direct scanout for nothing.
        let alpha = sd.alpha.lock().unwrap().unwrap_or(1.0);
        let opaque = alpha >= 0.999;
        {
            let vp = sd.vp.lock().unwrap();
            let src_identity = match vp.src {
                None => true,
                Some((sx, sy, sw, sh)) =>
                    sx == 0.0 && sy == 0.0 && sw == bw as f64 && sh == bh as f64,
            };
            let dst_identity = match vp.dst {
                None => true,
                Some((dw, dh)) => dw == bw && dh == bh,
            };
            if !opaque || !src_identity || !dst_identity {
                // Diagnostic detail: WHICH condition fails and
                // with what values — identity viewports pass
                // above, so anything logged here is a real
                // transform or real translucency.
                self.direct_scan_note(ox, oy, &format!(
                    "translucent/viewport alpha={alpha:.3} src={:?} dst={:?} bw={bw} bh={bh} surf={}",
                    vp.src, vp.dst, surf.id().protocol_id(),
                ));
                return None;
            }
        }
        // Exact-cover test: the buffer's top-left lands on the
        // output origin and the buffer is exactly mode-sized —
        // anything larger or offset needs crop/scaling the
        // legacy flip path cannot express.
        if ix == ox && iy == oy && bw == w && bh == h {
            self.direct_scan_note(ox, oy, "candidate ok");
            Some(surf.clone())
        } else {
            // The numbers ride inside the deduped reason — a
            // window moving or resizing re-logs once per actual
            // change instead of once per frame, and the values
            // at the decision moment are exactly what the
            // fullscreen investigation needs.
            self.direct_scan_note(ox, oy, &format!(
                "geometry mismatch ix={ix} iy={iy} bw={bw} bh={bh}"
            ));
            None
        }
    }

    /// State-changed logging for scanout candidate rejection —
    /// the reasons are stable for seconds at a time, so only a
    /// change is worth a line. The dedup is keyed per output:
    /// outputs commonly disagree about the reason (a fullscreen
    /// game on one, desktop windows on the other), and a single
    /// shared last-reason would flap between them every frame
    /// and flood the log — as it did before this keying existed.
    pub(crate) fn direct_scan_note(&self, ox: i32, oy: i32, reason: &str) {
        let mut reasons = self.direct_scan_reason.lock().unwrap();
        let last = reasons.entry((ox, oy)).or_default();
        if *last != reason {
            tracing::info!(reason, ox, oy, "direct scanout candidate decision");
            *last = reason.to_string();
        }
    }
}
