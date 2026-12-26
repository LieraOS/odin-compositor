// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Client-buffer direct scanout — a fullscreen surface whose
//! buffer covers the output 1:1 flips its own dmabuf to the
//! CRTC instead of being composited first. Render pass,
//! readback and dumb-copy all disappear: zero-copy presents
//! for games and video players.
//!
//! This is the standard fast path whenever a single surface
//! occludes an output. The kernel holds the only reference the
//! CRTC needs — imported via `prime_fd_to_buffer` into our
//! card's GEM namespace, wrapped as a planar framebuffer.

use drm::buffer::PlanarBuffer as _;
use drm::control::Device as ControlDevice;
use std::os::fd::AsRawFd;
use wayland_server::backend::ObjectId;
use wayland_server::Resource;

use super::render::Output;
use crate::compositor::BufInfo;

/// `DRM_FORMAT_MOD_LINEAR` — the kernel-level constant; kept
/// local so this file does not reach into the dmabuf module's
/// private constants.
const MOD_LINEAR: u64 = 0;

/// One client dmabuf imported as a scanout framebuffer —
/// `gem` keeps the BO alive in our card namespace and must be
/// closed after the fb is destroyed.
pub(crate) struct ClientFb {
    /// wl_buffer object id — cache key, matches `WlBuffer::id`.
    buf_id: ObjectId,
    /// The buffer object itself — object ids are reusable after
    /// destruction, so aliveness is the only trustworthy proof
    /// that this entry still describes the memory its key names.
    buf: wayland_server::protocol::wl_buffer::WlBuffer,
    gem: drm::buffer::Handle,
    fb: drm::control::framebuffer::Handle,
}

/// `drm::buffer::PlanarBuffer` over an imported client GEM
/// handle — carries the geometry/modifier the client sent in
/// its `zwp_linux_buffer_params` so `add_planar_framebuffer`
/// can express tiled layouts via ADDFB2 modifiers.
struct ClientPlane {
    gem: drm::buffer::Handle,
    w: u32,
    h: u32,
    stride: u32,
    offset: u32,
    format: drm::buffer::DrmFourcc,
    modifier: u64,
}

impl drm::buffer::Buffer for ClientPlane {
    fn size(&self) -> (u32, u32) {
        (self.w, self.h)
    }
    fn format(&self) -> drm::buffer::DrmFourcc {
        self.format
    }
    fn pitch(&self) -> u32 {
        self.stride
    }
    fn handle(&self) -> drm::buffer::Handle {
        self.gem
    }
}

impl drm::buffer::PlanarBuffer for ClientPlane {
    fn size(&self) -> (u32, u32) {
        (self.w, self.h)
    }
    fn format(&self) -> drm::buffer::DrmFourcc {
        self.format
    }
    fn modifier(&self) -> Option<drm::buffer::DrmModifier> {
        // LINEAR needs no modifiers flag — the kernel treats an
        // unflagged ADDFB2 as implicit linear anyway, and drivers
        // without IN_FORMATS reject the flag outright.
        if self.modifier == MOD_LINEAR {
            None
        } else {
            Some(drm::buffer::DrmModifier::from(self.modifier))
        }
    }
    fn pitches(&self) -> [u32; 4] {
        [self.stride, 0, 0, 0]
    }
    fn handles(&self) -> [Option<drm::buffer::Handle>; 4] {
        [Some(self.gem), None, None, None]
    }
    fn offsets(&self) -> [u32; 4] {
        [self.offset, 0, 0, 0]
    }
}

impl Output {
    /// Try to present the lone fullscreen surface by flipping
    /// its dmabuf straight to the CRTC. Returns true when the
    /// frame is handled — the caller skips the whole composite
    /// path. `false` means composite normally (no candidate,
    /// a shm buffer, or an import/flip failure).
    ///
    /// The same-buffer fast path needs no new flip: the CRTC
    /// already scans that memory, so an in-place repaint is
    /// visible at the next vblank — only frame_done runs, to
    /// pace the client.
    pub fn direct_frame(
        &mut self,
        comp: &mut crate::compositor::CompState,
        _input: &mut input::Libinput,
    ) -> bool {
        if self.direct_dead {
            comp.direct_scan_note(self.origin.0, self.origin.1, "blocked: direct_dead latched");
            return false;
        }
        // The software cursor composites into the frame — direct
        // scanout would freeze it, so while a DRAWN pointer sits
        // on THIS output the hardware plane must own it. A hidden
        // cursor (games hide it for mouse-look, exactly the
        // scanout use case) composites nothing and blocks nothing;
        // a pointer living on another output needs nothing either.
        // The visibility test mirrors the composite path's own
        // skip rule, so the two never disagree.
        let (mw0, mh0) = self.mode.size();
        let (px, py) = (comp.ptr_pos.0 as i32, comp.ptr_pos.1 as i32);
        let cursor_here = px >= self.origin.0
            && px < self.origin.0 + mw0 as i32
            && py >= self.origin.1
            && py < self.origin.1 + mh0 as i32;
        let cursor_drawn = !(comp.cursor_hidden.is_some() && comp.cursor_img.is_none());
        if cursor_here && cursor_drawn && !self.hwcursor.active {
            comp.direct_scan_note(self.origin.0, self.origin.1, "blocked: cursor here, hwcursor inactive");
            return false;
        }
        // A drag icon composites outside `scene()` — it must
        // not vanish under a scanned-out buffer.
        if comp.drag.as_ref().is_some_and(|d| d.icon.is_some()) {
            comp.direct_scan_note(self.origin.0, self.origin.1, "blocked: drag icon");
            return false;
        }
        let (mw, mh) = self.mode.size();
        let (w, h) = (mw as u32, mh as u32);
        let cand = comp.direct_scan_candidate(self.origin.0, self.origin.1, w as i32, h as i32);
        let Some(surf) = cand else {
            // Left direct mode — the composited BOs are stale
            // now (they hold the last composited frame, missing
            // every direct-scanned update), so the next
            // composite must repaint in full.
            if self.direct_buf.is_some() {
                self.direct_buf = None;
                super::scanout_share::note_direct(self);
                self.damage_seq += 1;
                self.pending_damage.push_back((self.damage_seq, None));
                tracing::info!(output = %self.name, "client direct scanout: left — composite resumes");
            }
            return false;
        };
        // Extract the dmabuf descriptor + buffer identity from
        // the surface's shown buffer.
        let (buf, dma) = {
            let sd = match surf.data::<crate::compositor::SurfaceData>() {
                Some(sd) => sd,
                None => return false,
            };
            let shown = sd.shown_buf.lock().unwrap();
            let Some(buf) = shown.as_ref() else {
                return false;
            };
            let Some(bi) = buf.data::<BufInfo>() else {
                return false;
            };
            let Some(dma) = bi.dma.as_ref() else {
                return false;
            };
            (
                buf.clone(),
                (
                    dma.fd.as_raw_fd(),
                    dma.offset,
                    dma.stride,
                    dma.modifier,
                    bi.format,
                ),
            )
        };
        let buf_id = buf.id();
        // Same buffer on the CRTC: in-place damage already
        // reaches the screen — just pace the client. The stored
        // object must be ALIVE for this match: object ids can be
        // reused after destruction, so a bare id match could
        // confuse a recycled id with the memory actually scanned.
        if self
            .direct_buf
            .as_ref()
            .is_some_and(|b| b.is_alive() && b.id() == buf_id)
        {
            let _ = comp.present_damage();
            comp.presented_sweep = comp.sweep_no;
            comp.frame_done(&self.name);
            return true;
        }
        // Import cache lookup — games triple-buffer, so keep a
        // handful of entries and let eviction handle churn.
        let fb = match self.client_fb(&buf, dma, w, h) {
            Some(fb) => fb,
            None => return false,
        };
        // Consume this sweep's damage bookkeeping — the whole
        // client buffer presents, so per-output damage is
        // irrelevant to the direct path but must still drain.
        let _ = comp.present_damage();
        self.pending_damage.clear();
        if !self.flip_or_modeset(fb, comp, "direct", comp.tearing_active()) {
            // A false here is usually NOT a rejection: while the
            // previous commit still awaits its completion event
            // the flip slot is simply occupied — the normal state
            // at any steady presentation rate — and the offer
            // succeeds on a later tick. Latching dead on that
            // transient busy killed direct scanout permanently
            // within the first seconds of every session. Only a
            // sustained run of consecutive failures means the
            // driver really cannot scan out this memory; real
            // rejections additionally log inside the flip path
            // itself. Compositing covers the frames in between.
            self.direct_flip_fails += 1;
            if self.direct_flip_fails >= 120 {
                self.direct_dead = true;
                self.direct_buf = None;
                super::scanout_share::note_direct(self);
                tracing::warn!(output = %self.name, "direct scanout disabled — sustained flip rejection");
            }
            return false;
        }
        self.direct_flip_fails = 0;
        // Scanout lifetime anchoring — BEFORE touching direct_buf:
        // record which client buffer this flip puts on the CRTC.
        // The record is what holds wl_buffer.release back until a
        // REPLACING flip completes; the scanout mode ending in
        // between must not matter, because the CRTC does not care
        // what mode the compositor is in. Called after the offer
        // so the modeset bookkeeping inside the flip path cannot
        // clear the record again. A no-op offer (fb unchanged)
        // re-records the same buffer with a fresher sweep — the
        // record then lives slightly longer than strictly needed,
        // which is the safe direction.
        comp.note_scanout_flip(&self.name, buf_id.clone());
        let entering = self.direct_buf.is_none();
        self.direct_buf = Some(buf.clone());
        super::scanout_share::note_direct(self);
        if entering {
            tracing::info!(output = %self.name, "client direct scanout: fullscreen surface owns the CRTC");
        }
        comp.presented_sweep = comp.sweep_no;
        comp.frame_done(&self.name);
        true
    }

    /// Return the framebuffer handle for a client dmabuf,
    /// importing it on first use. Keeps `direct_fbs` bounded —
    /// entries that left the cache are destroyed except the fb
    /// the CRTC may still be scanning (`last_fb`).
    fn client_fb(
        &mut self,
        buf: &wayland_server::protocol::wl_buffer::WlBuffer,
        dma: (i32, u64, u32, u64, u32),
        w: u32,
        h: u32,
    ) -> Option<drm::control::framebuffer::Handle> {
        let buf_id = buf.id();
        // Sweep entries whose buffer object died — a dead object
        // id is free for reuse, so keeping the entry risks a
        // cache hit on entirely different memory. The fb the
        // CRTC may still scan (`last_fb`) stays untouched either
        // way; kernel references keep that memory valid until
        // the replacing flip lands.
        let mut i = 0;
        while i < self.direct_fbs.len() {
            if !self.direct_fbs[i].buf.is_alive()
                && Some(self.direct_fbs[i].fb) != self.last_fb
            {
                let e = self.direct_fbs.remove(i);
                let _ = self.card.destroy_framebuffer(e.fb);
                let _ = self.card.close_buffer(e.gem);
            } else {
                i += 1;
            }
        }
        if let Some(e) = self
            .direct_fbs
            .iter()
            .find(|e| e.buf_id == buf_id && e.buf.is_alive())
        {
            return Some(e.fb);
        }
        let (fd, offset, stride, modifier, fourcc_u32) = dma;
        let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
        let gem = match self.card.prime_fd_to_buffer(borrowed) {
            Ok(g) => g,
            Err(err) => {
                tracing::warn!(?err, "client dmabuf: prime import failed");
                self.direct_dead = true;
                return None;
            }
        };
        let fourcc = match drm::buffer::DrmFourcc::try_from(fourcc_u32) {
            Ok(f) => f,
            Err(_) => {
                let _ = self.card.close_buffer(gem);
                return None;
            }
        };
        let plane = ClientPlane {
            gem,
            w,
            h,
            stride,
            offset: offset as u32,
            format: fourcc,
            modifier,
        };
        let flags = if plane.modifier().is_some() {
            drm::control::FbCmd2Flags::MODIFIERS
        } else {
            drm::control::FbCmd2Flags::empty()
        };
        let fb = match self.card.add_planar_framebuffer(&plane, flags) {
            Ok(f) => f,
            Err(err) => {
                tracing::warn!(?err, modifier, "client dmabuf: addfb2 failed");
                let _ = self.card.close_buffer(gem);
                self.direct_dead = true;
                return None;
            }
        };
        self.direct_fbs.push(ClientFb {
            buf_id,
            buf: buf.clone(),
            gem,
            fb,
        });
        // Bound the cache — evict entries the CRTC can no
        // longer be scanning (never `last_fb`).
        const MAX: usize = 4;
        while self.direct_fbs.len() > MAX {
            let i = self
                .direct_fbs
                .iter()
                .position(|e| Some(e.fb) != self.last_fb)
                .unwrap_or(0);
            let e = self.direct_fbs.remove(i);
            if Some(e.fb) == self.last_fb {
                // Couldn't evict safely — put it back and stop.
                self.direct_fbs.insert(0, e);
                break;
            }
            let _ = self.card.destroy_framebuffer(e.fb);
            let _ = self.card.close_buffer(e.gem);
        }
        Some(fb)
    }
}

/// Tear down every imported client framebuffer — called when
/// the output is dropped or rebuilt so no foreign GEM handle
/// leaks into the next modeset.
impl Output {
    pub(crate) fn clear_direct_fbs(&mut self) {
        for e in self.direct_fbs.drain(..) {
            if Some(e.fb) == self.last_fb {
                continue; // still possibly scanned — leak beats a blank CRTC
            }
            let _ = self.card.destroy_framebuffer(e.fb);
            let _ = self.card.close_buffer(e.gem);
        }
        self.direct_buf = None;
        super::scanout_share::note_direct(self);
    }
}
