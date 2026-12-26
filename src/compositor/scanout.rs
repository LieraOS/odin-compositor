// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Client-buffer direct-scanout candidate detection — when the
//! whole scene on an output is a single buffer covering the
//! rect 1:1, the DRM backend can flip that buffer's dmabuf
//! straight to the CRTC instead of compositing it first.
//!
//! The correctness invariant: raw scanout must produce
//! pixel-identical output to compositing. The CRTC scans the
//! client buffer unblended, so every pixel of the output must
//! come from that buffer alone. This holds exactly when the
//! surface is the topmost scene item on the output (nothing
//! above it), covers the output exactly at mode size with an
//! identity transform, and its content is PROVABLY opaque —
//! either the format carries no alpha channel at all, or the
//! committed opaque region covers the whole buffer. Anything
//! less composites: a fullscreen but translucent shell overlay
//! (desktop icon layer, start menu) scans out with its
//! transparent pixels black, occluding the whole desktop —
//! the exact mechanism of the black-output bug this module
//! was rewritten against.

use wayland_server::protocol::wl_surface::WlSurface;
use wayland_server::Resource;

use super::{BufInfo, CompState, SurfaceData};

/// wl_shm fourcc values for XRGB8888/ARGB8888 — dmabuf
/// validation already restricts scanout-compatible memory to
/// these two, but the check stays explicit for the shm-buffer
/// corner case (a plain shm fullscreen is not scannable anyway).
const XR24: u32 = 0x34325258;
const AR24: u32 = 0x34325241;

impl CompState {
    /// The surface eligible for client-buffer direct scanout on
    /// the output rect `(ox, oy, w, h)` — `Some` only when raw
    /// scanout is provably pixel-identical to compositing (see
    /// the module invariant). A `None` answer means the
    /// composite path must run; it is the common case and costs
    /// nothing.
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
        let (bw, bh, has_dma, fmt) = {
            let shown = sd.shown_buf.lock().unwrap();
            let bi = shown.as_ref()?.data::<BufInfo>()?;
            (bi.w, bi.h, bi.dma.is_some(), bi.format)
        };
        if !has_dma || !matches!(fmt, XR24 | AR24) {
            self.direct_scan_note(ox, oy, if !has_dma {
                "top buffer not dmabuf"
            } else {
                "format not XR24/AR24"
            });
            return None;
        }
        // Transform gates — viewport crop/scale and per-surface
        // alpha change the on-screen pixels, so the raw buffer
        // would diverge from the composited frame. An IDENTITY
        // viewport is exempt: src covering exactly the buffer
        // and dst equal to the buffer size mean the on-screen
        // pixels ARE the raw buffer, scaling nothing — several
        // toolkits attach such a viewport unconditionally, and
        // rejecting it costs direct scanout for nothing.
        let alpha = sd.alpha.lock().unwrap().unwrap_or(1.0);
        if alpha < 0.999 {
            self.direct_scan_note(ox, oy, &format!(
                "surface alpha {alpha:.3} — composite blends it"
            ));
            return None;
        }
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
            if !src_identity || !dst_identity {
                self.direct_scan_note(ox, oy, &format!(
                    "viewport transform src={:?} dst={:?} bw={bw} bh={bh}",
                    vp.src, vp.dst,
                ));
                return None;
            }
        }
        // Exact-cover geometry: the buffer's top-left lands on
        // the output origin and the buffer is exactly mode-sized
        // — legacy flips scan the fb from (0,0), so any offset
        // or size mismatch would present a misaligned frame.
        if ix != ox || iy != oy || bw != w || bh != h {
            // The numbers ride inside the deduped reason — a
            // window moving or resizing re-logs once per actual
            // change instead of once per frame, and the values
            // at the decision moment are exactly what the
            // fullscreen investigation needs.
            self.direct_scan_note(ox, oy, &format!(
                "geometry mismatch ix={ix} iy={iy} bw={bw} bh={bh}"
            ));
            return None;
        }
        // THE opaqueness proof — the invariant's core. Two
        // independent ways a client can prove every pixel is
        // compositor-independent: the format carries no alpha
        // channel at all (XR24 — compositing it is already the
        // identity blend), or the committed opaque region covers
        // the whole buffer. A fullscreen translucent overlay
        // proves neither: it must composite, or its transparent
        // pixels scan out black across the whole output. With no
        // buffer scaling implemented the surface-local region
        // rects are buffer pixels here.
        let proven_opaque = fmt == XR24 || {
            sd.opaque
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|rects| super::opaque_cover::opaque_covers(rects, bw, bh))
        };
        if !proven_opaque {
            self.direct_scan_note(ox, oy, &format!(
                "content not provably opaque fmt={:x} surf={}",
                fmt,
                surf.id().protocol_id(),
            ));
            return None;
        }
        self.direct_scan_note(ox, oy, "candidate ok");
        Some(surf.clone())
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
            *last = reason.to_string();
            tracing::info!(reason, ox, oy, "direct scanout candidate decision");
        }
    }
}
