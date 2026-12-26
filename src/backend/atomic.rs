// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Atomic-KMS present path — the nonblocking commit model every
//! production compositor (wlroots, smithay, kwin) is built on,
//! replacing the legacy page-flip ioctl on drivers where it
//! parks the event loop inside the kernel.
//!
//! Why this exists: the legacy DRM page-flip ioctl is defined
//! as asynchronous — queue the flip, return immediately, deliver
//! the completion as an event. NVIDIA's proprietary driver
//! implements it internally through its atomic-commit engine and
//! *blocks the caller* until the previous flip on that CRTC
//! retires — measurably a third of the main loop's time inside
//! `nv_drm_atomic_commit` on an idle desktop, worse under
//! present load. While the thread sits in that ioctl it does
//! not dispatch clients, does not fire frame callbacks and does
//! not read input: video pacing collapses, input latency
//! spikes, the desktop stutters. wlroots and smithay never pay
//! that cost because they submit `DRM_MODE_ATOMIC_NONBLOCK`
//! commits — the kernel either queues the work instantly or
//! answers EBUSY, and the compositor simply re-offers the frame
//! next tick. This module is that path for odin: one complete
//! state per commit (connector, CRTC mode, primary plane),
//! fallback to the legacy ioctls when the driver cannot do it.

use drm::control;
use std::os::fd::AsFd;

/// Everything an output needs to assemble its atomic commits —
/// object ids, the property handles discovered once at probe
/// time, and the mode blob the CRTC points at. Discovery failure
/// of any single piece means the driver does not offer usable
/// atomic KMS and the output stays on the legacy ioctls.
pub(crate) struct AtomicKms {
    /// Raw object ids the request references — DRM object ids
    /// are never zero, matching the crate's RawResourceHandle.
    conn: std::num::NonZeroU32,
    crtc: std::num::NonZeroU32,
    plane: std::num::NonZeroU32,
    /// Connector property — points at the driving CRTC.
    conn_crtc_id: control::property::Handle,
    /// CRTC properties — mode blob + master active switch.
    crtc_mode_id: control::property::Handle,
    crtc_active: control::property::Handle,
    /// Primary-plane properties — framebuffer binding and the
    /// src/dst rectangles. SRC is fixed-point 16.16 per the
    /// kernel's plane coordinate contract.
    plane_fb_id: control::property::Handle,
    plane_crtc_id: control::property::Handle,
    plane_crtc_x: control::property::Handle,
    plane_crtc_y: control::property::Handle,
    plane_crtc_w: control::property::Handle,
    plane_crtc_h: control::property::Handle,
    plane_src_x: control::property::Handle,
    plane_src_y: control::property::Handle,
    plane_src_w: control::property::Handle,
    plane_src_h: control::property::Handle,
    /// The mode blob property value id the MODE_ID references.
    mode_blob: u64,
    /// Mode pixel dimensions — the plane rectangles never change
    /// for a mode's lifetime, so they are baked into the state.
    w: u32,
    h: u32,
}

/// Look up one property handle on a DRM object by name — the
/// kernel hands out numeric ids per object, so the discovery
/// has to walk the object's property set once.
fn prop_handle(
    card: &impl drm::control::Device,
    obj: impl control::ResourceHandle,
    name: &str,
) -> Option<control::property::Handle> {
    let set = card.get_properties(obj).ok()?;
    for (h, _) in &set {
        if let Ok(info) = card.get_property(*h) {
            if info.name().to_string_lossy() == name {
                return Some(*h);
            }
        }
    }
    None
}

/// Read one property's current value by name — same walk as
/// prop_handle, needed for the plane-type discrimination where
/// the value decides, not just the presence.
fn prop_value(
    card: &impl drm::control::Device,
    obj: impl control::ResourceHandle,
    name: &str,
) -> Option<u64> {
    let set = card.get_properties(obj).ok()?;
    for (h, v) in &set {
        if let Ok(info) = card.get_property(*h) {
            if info.name().to_string_lossy() == name {
                return Some(*v);
            }
        }
    }
    None
}

/// Discover the complete atomic state for one output — plane
/// pick, property handles, mode blob. Returns None when the
/// driver hides any required piece; the caller then keeps the
/// legacy path, so a driver without atomic support costs only
/// this one probe.
pub(crate) fn probe(
    card: &impl drm::control::Device,
    conn: control::connector::Handle,
    crtc: control::crtc::Handle,
    mode: &drm::control::Mode,
) -> Option<AtomicKms> {
    // The kernel hides MODE_ID/ACTIVE/plane properties from
    // clients without the atomic capability — setting the caps
    // is per-fd, idempotent and required before ANY enumeration
    // below can succeed. UNIVERSAL_PLANES exposes primary/cursor
    // as real planes instead of the legacy pseudo-split.
    let _ = card.set_client_capability(drm::ClientCapability::Atomic, true);
    let _ = card.set_client_capability(drm::ClientCapability::UniversalPlanes, true);

    // The primary plane compatible with this CRTC — planes
    // carry a possible-CRTCs bitmask indexed by the card's crtc
    // list position, plus a type property (1 = primary).
    let res = card.resource_handles().ok()?;
    let mut primary = None;
    for ph in card.plane_handles().ok()? {
        let Ok(info) = card.get_plane(ph) else {
            continue;
        };
        if !res.filter_crtcs(info.possible_crtcs()).contains(&crtc) {
            continue;
        }
        // Type property: 1 = primary — the only plane class
        // this path drives; cursor/overlay planes stay with the
        // legacy cursor ioctls for now.
        if prop_value(card, ph, "type") == Some(1) {
            primary = Some(ph);
            break;
        }
    }
    let plane = primary?;

    // Mode blob — the kernel's drm_mode_modeinfo serialization;
    // the drm crate's Mode is layout-compatible by contract.
    let blob_val = card.create_property_blob(mode).ok()?;
    let mode_blob = match blob_val {
        control::property::Value::Blob(id) => id,
        _ => return None,
    };

    let crtc_raw: u32 = crtc.into();
    let conn_raw: u32 = conn.into();
    let plane_raw: u32 = plane.into();
    let (w, h) = mode.size();
    Some(AtomicKms {
        conn: std::num::NonZeroU32::new(conn_raw)?,
        crtc: std::num::NonZeroU32::new(crtc_raw)?,
        plane: std::num::NonZeroU32::new(plane_raw)?,
        conn_crtc_id: prop_handle(card, conn, "CRTC_ID")?,
        crtc_mode_id: prop_handle(card, crtc, "MODE_ID")?,
        crtc_active: prop_handle(card, crtc, "ACTIVE")?,
        plane_fb_id: prop_handle(card, plane, "FB_ID")?,
        plane_crtc_id: prop_handle(card, plane, "CRTC_ID")?,
        plane_crtc_x: prop_handle(card, plane, "CRTC_X")?,
        plane_crtc_y: prop_handle(card, plane, "CRTC_Y")?,
        plane_crtc_w: prop_handle(card, plane, "CRTC_W")?,
        plane_crtc_h: prop_handle(card, plane, "CRTC_H")?,
        plane_src_x: prop_handle(card, plane, "SRC_X")?,
        plane_src_y: prop_handle(card, plane, "SRC_Y")?,
        plane_src_w: prop_handle(card, plane, "SRC_W")?,
        plane_src_h: prop_handle(card, plane, "SRC_H")?,
        mode_blob,
        w: w as u32,
        h: h as u32,
    })
}

impl AtomicKms {
    /// Assemble the full-state commit for one framebuffer —
    /// connector bound to the CRTC, mode + active on the CRTC,
    /// the primary plane pointing at the new fb with the
    /// mode-filling rectangles. Every property travels in one
    /// request so the kernel never sees a half-configured pipe,
    /// and repeating identical state costs nothing.
    fn request(&self, fb: control::framebuffer::Handle) -> control::atomic::AtomicModeReq {
        let mut req = control::atomic::AtomicModeReq::new();
        let fb_raw: u32 = fb.into();
        req.add_raw_property(self.conn, self.conn_crtc_id, self.crtc.get() as u64);
        req.add_raw_property(self.crtc, self.crtc_mode_id, self.mode_blob);
        req.add_raw_property(self.crtc, self.crtc_active, 1);
        req.add_raw_property(self.plane, self.plane_fb_id, fb_raw as u64);
        req.add_raw_property(self.plane, self.plane_crtc_id, self.crtc.get() as u64);
        req.add_raw_property(self.plane, self.plane_crtc_x, 0);
        req.add_raw_property(self.plane, self.plane_crtc_y, 0);
        req.add_raw_property(self.plane, self.plane_crtc_w, self.w as u64);
        req.add_raw_property(self.plane, self.plane_crtc_h, self.h as u64);
        req.add_raw_property(self.plane, self.plane_src_x, 0);
        req.add_raw_property(self.plane, self.plane_src_y, 0);
        // SRC rects are 16.16 fixed point — the kernel contract
        // for plane coordinates, not a scaling choice.
        req.add_raw_property(self.plane, self.plane_src_w, (self.w as u64) << 16);
        req.add_raw_property(self.plane, self.plane_src_h, (self.h as u64) << 16);
        req
    }

    /// Queue a nonblocking commit for `fb` — the whole point of
    /// the path: the kernel either accepts the work instantly or
    /// answers EBUSY, but it never parks the caller inside the
    /// driver. PAGE_FLIP_EVENT delivers completion through the
    /// card fd's event stream exactly like the legacy flip.
    /// ALLOW_MODESET rides along so the very first commit after
    /// output setup is the same shape as every later flip.
    pub(crate) fn commit(
        &self,
        card: &impl drm::control::Device,
        fb: control::framebuffer::Handle,
    ) -> std::io::Result<()> {
        card.atomic_commit(
            control::AtomicCommitFlags::ALLOW_MODESET
                | control::AtomicCommitFlags::PAGE_FLIP_EVENT
                | control::AtomicCommitFlags::NONBLOCK,
            self.request(fb),
        )
        .map(|_| ())
    }
}

impl super::render::Output {
    /// Atomic variant of the modeset/flip decision — one
    /// nonblocking commit covers both, since the request always
    /// carries the complete pipe state. Returns false for the
    /// same transient denials the legacy path reports (flip in
    /// flight, EBUSY, master loss): the caller re-offers the
    /// present next tick and frame callbacks stay honest. A
    /// driver-level rejection retires the atomic path for this
    /// output permanently — the legacy ioctls take over with
    /// the next offer, so atomic support is an optimization,
    /// never a dependency.
    pub(crate) fn flip_or_modeset_atomic(
        &mut self,
        fb: drm::control::framebuffer::Handle,
        comp: &mut crate::compositor::CompState,
    ) -> bool {
        // Same no-op contract as the legacy path: once the CRTC
        // is live, an unchanged fb means there is nothing new to
        // scan out — succeed silently instead of queueing a
        // redundant commit that would occupy the flip slot for
        // a full frame.
        if self.crtc_set && self.last_fb == Some(fb) {
            return true;
        }
        // One pending flip per CRTC — identical to the legacy
        // gate: never offer a second commit while the kernel
        // still owes the completion event for the first.
        if let Some((since, ordinal)) = self.flip_pending {
            if since.elapsed().as_millis() < 500 {
                return false;
            }
            self.flip_pending = None;
            self.flip_completed = self.flip_completed.max(ordinal);
            // Scanout bookkeeping: the lost event's flip did
            // land — the pending slot became the scanning one.
            if let Some(idx) = self.scanout_pending.take() {
                self.scanout_scanning = Some(idx);
            }
            comp.note_flip_landed(&self.name);
            tracing::warn!(
                output = %self.name,
                "atomic flip event never arrived — retrying anyway"
            );
        }
        let first_modeset = !self.crtc_set;
        // End the shared borrow of `atomic` before mutating
        // self — the commit itself only reads the probed state.
        let result = match self.atomic.as_ref() {
            Some(at) => at.commit(&self.card, fb),
            None => return false,
        };
        match result {
            Ok(()) => {
                self.crtc_set = true;
                self.hwcursor.invalidate_move();
                self.last_fb = Some(fb);
                self.flip_submitted += 1;
                self.flip_pending = Some((std::time::Instant::now(), self.flip_submitted));
                // Scanout bookkeeping: every atomic commit is
                // asynchronous — even the first modeset — so the
                // target slot is flip-pending until its event
                // lands, never immediately scanning.
                if let Some(idx) = self.scanout_idx_of(fb) {
                    self.scanout_pending = Some(idx);
                }
                // note_flip_submitted for EVERY commit, first
                // included: unlike the legacy set_crtc the atomic
                // modeset is asynchronous — the fb reaches the
                // screen when the completion event lands, not
                // when the ioctl returns, and the release
                // frontier must not treat buffers as scanned-out
                // before that event.
                comp.note_flip_submitted(&self.name);
                if first_modeset {
                    self.master_denials = 0;
                    tracing::info!(output = %self.name, "udev output: atomic mode set, first frame presented");
                }
                true
            }
            Err(err) => {
                let errno = err.raw_os_error();
                if errno == Some(libc::EACCES) {
                    // Same ladder as the legacy modeset — master
                    // loss around a VT switch is transient.
                    self.master_denials += 1;
                    if self.master_denials % 60 == 1 {
                        let _ = super::render::set_master(self.card.as_fd());
                    }
                    if self.master_denials > 300 {
                        self.fatal = true;
                        tracing::error!("modesetting denied for 5 s — exiting to display manager");
                    }
                    return false;
                }
                if errno == Some(libc::EBUSY) {
                    // The kernel still works on the previous
                    // commit — not an error in a nonblocking
                    // design, just next-tick re-offer.
                    return false;
                }
                // Real rejection. EINVAL on a dmabuf-imported fb
                // means the driver cannot scan out that memory —
                // the same disable-direct-scanout logic the
                // legacy path applies. Anything else means the
                // driver told us atomic commits are not usable
                // after all: retire the path, reset the crtc
                // bookkeeping so the legacy modeset re-runs
                // cleanly, and let the next offer present.
                tracing::warn!(?err, output = %self.name,
                    "atomic commit failed — output falls back to legacy flips");
                self.atomic = None;
                self.crtc_set = false;
                self.last_fb = None;
                // Nothing is in flight and nothing scans — the
                // legacy modeset re-runs from scratch.
                self.scanout_pending = None;
                self.scanout_scanning = None;
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    /// Live-hardware probe — opens the real DRM primary node
    /// read-only in spirit (no modeset, no commit) and runs the
    /// exact production discovery. The verdict decides whether
    /// the atomic path can ever activate on this machine's
    /// driver: without MODE_ID/ACTIVE/primary planes exposed
    /// under the atomic client cap, shipping the code would be
    /// dead weight. Run explicitly:
    /// `cargo test --release probe_live_hardware -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn probe_live_hardware() {
        use drm::control::Device as _;
        let path = std::path::Path::new("/dev/dri/card1");
        if !path.exists() {
            eprintln!("PROBE-SKIP no card1");
            return;
        }
        let file = match std::fs::OpenOptions::new().read(true).write(true).open(path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("PROBE-SKIP open: {e}");
                return;
            }
        };
        let card = crate::backend::render::Card(std::os::fd::OwnedFd::from(file));
        let res = card.resource_handles().expect("resource handles");
        let mut verdict = "PROBE-RESULT none";
        for ch in res.connectors() {
            let Ok(conn) = card.get_connector(*ch, true) else {
                continue;
            };
            if conn.state() != drm::control::connector::State::Connected {
                continue;
            }
            let Some(mode) = conn.modes().first().cloned() else {
                continue;
            };
            let Some(crtc) = conn
                .current_encoder()
                .and_then(|e| card.get_encoder(e).ok())
                .and_then(|e| e.crtc())
            else {
                continue;
            };
            match super::probe(&card, conn.handle(), crtc, &mode) {
                Some(_) => {
                    verdict = "PROBE-RESULT atomic-usable";
                    eprintln!("{verdict} conn={:?}", conn.interface());
                }
                None => {
                    verdict = "PROBE-RESULT atomic-missing";
                    eprintln!("{verdict} conn={:?}", conn.interface());
                }
            }
            break;
        }
        eprintln!("{verdict}");
    }
}
