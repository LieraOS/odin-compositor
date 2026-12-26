// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! First real pixels: GBM buffer allocation + EGL/GLES rendering
//! pushed to a CRTC over the legacy modeset path.
//!
//! The pipeline is the standard KMS one every compositor shares:
//! GBM surface (scanout-capable buffers) → EGL surface on top →
//! GLES renders → swap → front BO → drmAddFB → set_crtc/page_flip.
//! Atomic commits replace the legacy call once damage tracking
//! lands — the buffer plumbing is identical either way.

use drm::control::Device as ControlDevice;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

/// Adapter making a session device fd usable as drm::Device.
pub(crate) struct Card(pub(crate) std::os::fd::OwnedFd);
impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
impl drm::Device for Card {}
impl drm::control::Device for Card {}

/// A live output on real hardware: card + crtc + mode + GBM
/// scanout buffer. `frame()` composites the scene into a CPU
/// frame, writes it into the BO, and page-flips — the udev
/// equivalent of the nested present path.
pub struct Output {
    pub(crate) card: Card,
    pub(crate) conn: drm::control::connector::Info,
    /// Kernel connector name — per-output compositor state
    /// (gamma ramp, geometry) keys off it.
    pub(crate) name: String,
    pub(crate) crtc: drm::control::crtc::Handle,
    pub(crate) mode: drm::control::Mode,
    /// This output's origin in global layout space — surfaces and
    /// the pointer are positioned globally, the viewport clips.
    pub(crate) origin: (i32, i32),
    /// CPU-mappable dumb buffer we composite into — always linear
    /// and scanout-capable on every driver, unlike driver-chosen
    /// GBM layouts that legacy add_framebuffer rejects (EINVAL seen
    /// on NVIDIA and virtio-gpu alike).
    pub(crate) dumb: Option<drm::control::dumbbuffer::DumbBuffer>,
    pub(crate) fb: Option<drm::control::framebuffer::Handle>,
    /// fb currently on the CRTC — a page_flip only runs when it
    /// differs, since the single-front-buffer design presents
    /// into one BO and a flip on the unchanged fb is a pure
    /// host round-trip (~27 ms on virtio-gpu).
    pub(crate) last_fb: Option<drm::control::framebuffer::Handle>,
    /// Kernel `VRR_ENABLED` connector property handle — present
    /// only when the driver exposes adaptive sync (amdgpu, i915;
    /// the proprietary nvidia blob does not). The handle itself
    /// is the capability: absent means output-management refuses
    /// adaptive_sync rather than silently dropping it.
    pub(crate) vrr_prop: Option<drm::control::property::Handle>,
    /// Whether VRR is currently switched on — the layout mirrors
    /// this for head.adaptive_sync events.
    pub(crate) vrr_on: bool,
    /// This output's CRTC+connector are leased out to a client
    /// (wp_drm_lease_v1 — VR compositors driving the connector
    /// directly). While set, we own nothing here: no blank, no
    /// flip, no compositing — the kernel answers our ioctls with
    /// EACCES anyway once the lessee takes over.
    pub(crate) leased: bool,
    /// Damage-sequence bound of the pixels currently on the CRTC
    /// (or in flight to it). A pipelined backend can retire a
    /// frame OLDER than what already landed — the present path
    /// drops any offer whose bound is not strictly newer so the
    /// screen can never visibly regress to a stale parity.
    pub(crate) presented_seq: u64,
    /// A page_flip the kernel accepted but hasn't completed —
    /// legacy KMS allows exactly one in flight per CRTC and the
    /// kernel reports completion via a PageFlip event (drained
    /// on the frame tick). Set when the request succeeds;
    /// guessing at pending state is what produced the EBUSY
    /// denial storm, so the kernel's own signal gates retries.
    /// The Instant is a watchdog: a driver that eats the event
    /// unsticks after 500 ms instead of freezing the output.
    /// Pending page flip — the submission instant plus its
    /// ordinal. Events complete flips in strict per-CRTC FIFO
    /// order (the kernel serializes one pending flip per CRTC),
    /// so an event only clears this flip when the completion
    /// counter has reached its ordinal — a late event from an
    /// already-forgotten flip can no longer clear the pending
    /// state of a newer one (the freeze-cascade mechanism).
    pub(crate) flip_pending: Option<(std::time::Instant, u64)>,
    /// Flips submitted on this output — the ordinal stamped
    /// into `flip_pending` at submission time.
    pub(crate) flip_submitted: u64,
    /// Flip completions accounted for this output — advanced
    /// by kernel events and by the watchdog's loss accounting.
    pub(crate) flip_completed: u64,
    pub(crate) crtc_set: bool,
    /// The render backend — vulkan/cpu chosen at creation;
    /// produces the packed BGRA frame this output presents.
    pub(crate) backend: Box<dyn crate::renderer::Backend>,
    /// virtio-gpu only pushes guest memory to the host scanout on
    /// an explicit DRM_MODE_DIRTYFB — real drivers (nvidia, i915,
    /// amdgpu) map dumb buffers coherently and their dirtyfb
    /// implementations are a known wedge risk, so it stays off.
    pub(crate) needs_dirtyfb: bool,
    /// Consecutive set_crtc EACCES failures — used to retry
    /// DRM_IOCTL_SET_MASTER while the old display server releases
    /// the card, then to give up rather than sit on a black screen.
    pub(crate) master_denials: u32,
    /// Consecutive page_flip rejections — EBUSY while a flip is
    /// pending is transient, but a permanent denial would freeze
    /// the output at the last flipped fb; counted so a stall is
    /// visible in the log instead of silently swallowing frames.
    pub(crate) flip_denials: u32,
    /// Per-output presentation counters for the periodic stats log.
    pub(crate) stats: super::output_stats::OutputStats,
    /// Set when modesetting is permanently denied — the event loop
    /// exits cleanly so the display manager takes back over
    /// instead of the user facing a dead black screen.
    pub fatal: bool,
    /// Consecutive backend render failures — at the threshold the
    /// output demotes to the CPU renderer for the rest of the run.
    pub(crate) render_errors: u32,
    /// Per-frame damage sets not yet copied into the dumb buffer,
    /// each tagged with a monotonically increasing sequence
    /// number. A pipelined backend only reads back the union of
    /// whatever was queued at submit time — a set may therefore
    /// be presented only from a readback whose submission covered
    /// it, which is exactly what `seq ≤ backend.presentable_seq()`
    /// tests. Sets that never touch this output need no coverage:
    /// they contribute nothing when they drain, so they leave the
    /// queue unconditionally instead of stalling the pipeline.
    pub(crate) pending_damage: std::collections::VecDeque<(u64, DamageSet)>,
    /// Sequence counter backing `pending_damage` tags.
    pub(crate) damage_seq: u64,
    /// Persistent map of the dumb buffer — `map_dumb_buffer` per
    /// frame is an ioctl + mmap + munmap round trip on ~9 MB of
    /// write-combined memory; mapped once here instead.
    pub(crate) map_ptr: *mut u8,
    /// Dumb buffer pitch — rows in the map may be padded.
    pub(crate) map_pitch: usize,
    /// Rendered frame staged between `frame()` and
    /// `frame_present()` — lets the event loop drain input in
    /// the gap instead of making pointer events wait out the
    /// whole render+copy+present pass.
    pub(crate) staged: Option<StagedPresent>,
    /// Hardware cursor plane for this CRTC — pointer motion
    /// becomes a bare ioctl instead of a composited repaint
    /// once the driver accepts it.
    pub hwcursor: super::hwcursor::HwCursor,
    /// The scanout-share bridge — capture consumers read the
    /// presented frames through it. Set once by the event loop
    /// after construction; None in nested mode (no scanout BO
    /// there).
    pub(crate) scanout_share: Option<crate::scanout::ScanoutShare>,
    /// Atomic-KMS commit state — property handles, mode blob and
    /// the primary plane, discovered once at output setup. `Some`
    /// means presents go out as nonblocking atomic commits and the
    /// legacy flip/modeset ioctls never run on this output; a
    /// commit-time failure drops this back to None once and the
    /// legacy path owns the output from then on.
    pub(crate) atomic: Option<super::atomic::AtomicKms>,
    /// Client dmabufs imported as scanout framebuffers — the
    /// direct-scanout path flips a lone fullscreen surface's own
    /// buffer straight to the CRTC, keyed by wl_buffer id.
    pub(crate) direct_fbs: Vec<super::direct::ClientFb>,
    /// wl_buffer currently scanned out directly — `Some`
    /// while this output presents through client buffers
    /// instead of the composited parity/dumb path. The object
    /// itself is stored, not just its id: object ids can be
    /// reused after destruction, so identity tests on scanned
    /// memory need the object's aliveness, not the bare number.
    pub(crate) direct_buf: Option<wayland_server::protocol::wl_buffer::WlBuffer>,
    /// Client-buffer scanout proven impossible on this output —
    /// stops the import/flip probe from spamming ioctls every
    /// frame after the first rejection.
    pub(crate) direct_dead: bool,
    /// Consecutive direct-scanout flip rejections — a transient
    /// busy flip slot (the previous commit still awaiting its
    /// completion event) must NOT latch `direct_dead`; only a
    /// sustained run of failures means the driver really cannot
    /// scan out client memory. Reset on every successful flip.
    pub(crate) direct_flip_fails: u32,
    /// Last frame-dump generation this output wrote — compared
    /// against CompState::dump_seq so each dump-frame keypress
    /// yields exactly one file per output, whichever order the
    /// outputs present in.
    pub(crate) dump_done: u64,
    /// Direct-drain scanout ring — PARITIES dumb BOs, each
    /// imported into the renderer as a drain target. Empty while
    /// the single-BO cpu-copy fallback owns this output.
    pub(crate) scanout_ring: Vec<ScanoutBo>,
    /// Ring slot whose fb the CRTC scans right now — excluded
    /// from drain targeting; updated when a pending flip
    /// completes (or a modeset lands).
    pub(crate) scanout_scanning: Option<usize>,
    /// Ring slot a flip is in flight toward — also excluded,
    /// because the CRTC switches to it at the next vblank.
    pub(crate) scanout_pending: Option<usize>,
}

/// One scanout-ring slot — a dumb BO plus its framebuffer
/// handle and persistent CPU map (capture/frame-dump read it;
/// the composited present path never does).
pub(crate) struct ScanoutBo {
    pub db: drm::control::dumbbuffer::DumbBuffer,
    pub fb: drm::control::framebuffer::Handle,
    pub map_ptr: *mut u8,
    pub pitch: usize,
    /// Prime fd of the BO — kept so the scanout-share export
    /// and re-import after modesets never re-poke the kernel.
    #[allow(dead_code)]
    pub prime: std::os::fd::OwnedFd,
}

impl Drop for Output {
    /// Kernel objects die with the output — hot-unplug must not
    /// leak GEM handles for the rest of the session. The ring
    /// BOs, the fallback dumb BO and every leftover fb go back
    /// to the kernel here; the renderer's imported references
    /// hold their own dmabuf refs, so destruction order is
    /// irrelevant to memory safety.
    fn drop(&mut self) {
        if let Some(fb) = self.fb.take() {
            let _ = self.card.destroy_framebuffer(fb);
        }
        if let Some(db) = self.dumb.take() {
            let _ = self.card.destroy_dumb_buffer(db);
        }
        for bo in self.scanout_ring.drain(..) {
            let _ = self.card.destroy_framebuffer(bo.fb);
            let _ = self.card.destroy_dumb_buffer(bo.db);
        }
    }
}

/// One frame's damage contribution — `None` marks a structural
/// change that forces a full copy; `Some` is a rect list in
/// global scene space.
pub(crate) type DamageSet = Option<Vec<(i32, i32, i32, i32)>>;

/// A rendered frame waiting for its scanout copy — `frame()`
/// stages one so the event loop can interleave an input drain
/// between the render pass and the copy+present, the two
/// heaviest blocking phases of a frame.
pub(crate) struct StagedPresent {
    /// What the backend produced — host pixels for the copy
    /// path or a scanout-ring slot for the direct flip.
    pub produced: crate::renderer::Produced,
    pub clip: DamageSet,
    /// Damage-sequence bound of the staged pixels — the backend's
    /// `presentable_seq()` at stage time. Feeds the monotonicity
    /// guard in `present()`.
    pub seq: u64,
}

/// Fold per-frame damage sets into one clip — `None` anywhere
/// means a structural change forces a full copy. Sets append
/// in frame order; merging compacts them for the memcpy.
pub(crate) fn union_damage(sets: Vec<DamageSet>) -> DamageSet {
    let mut rects = Vec::new();
    for s in sets {
        match s {
            None => return None,
            Some(rs) => rects.extend(rs),
        }
    }
    Some(crate::compositor::render::merge_damage(rects))
}

/// `DRM_IOCTL_SET_MASTER` — `_IO('d', 0x1e)`. Needed after the VT
/// switch: seatd may have handed us the fd while the greeter still
/// held master, and for the seatd backend the client owns the
/// retry. EINVAL means "already master" and counts as success.
pub(crate) fn set_master(fd: BorrowedFd<'_>) -> std::io::Result<()> {
    const DRM_IOCTL_SET_MASTER: libc::c_ulong = 0x641e;
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), DRM_IOCTL_SET_MASTER as libc::Ioctl) };
    let err = std::io::Error::last_os_error();
    if rc == 0 || err.raw_os_error() == Some(libc::EINVAL) {
        Ok(())
    } else {
        Err(err)
    }
}

impl Output {
    /// True once the CRTC has been modeset — until then the frame
    /// timer must keep calling `frame()` so the EACCES/master
    /// retry path stays alive even without scene damage.
    pub fn presented(&self) -> bool {
        self.crtc_set
    }

    /// Composite the scene into the scanout buffer and present.
    /// `input` feeds the cooperative tick the backend calls
    /// inside long render phases — input events drain and the
    /// cursor plane moves instead of freezing for the whole pass.
    pub fn frame(&mut self, comp: &mut crate::compositor::CompState, input: &mut input::Libinput) {
        // Leased output — the CRTC+connector belong to the
        // lessee (VR client). We own nothing: no blank ioctl, no
        // flip, no compositing — the spec forbids touching leased
        // objects until the lease ends.
        if self.leased {
            return;
        }
        // zwlr_output_power_manager_v1 + output-management
        // disable — a powered-down or config-disabled output
        // blanks its CRTC once (`set_crtc(None)` is the legacy-KMS
        // DPMS equivalent) and skips compositing entirely until
        // it comes back.
        let enabled = comp
            .layout
            .outputs
            .get(&self.name)
            .map(|o| o.enabled)
            .unwrap_or(true);
        let on = enabled && comp.powered(&self.name);
        if !on && self.crtc_set {
            let _ = self.card.set_crtc(self.crtc, None, (0, 0), &[], None);
            self.crtc_set = false;
            self.last_fb = None;
            // Nothing scans anything on a blanked CRTC — the
            // ring bookkeeping must not exclude slots that are
            // provably idle, and any in-flight flip died here.
            self.scanout_scanning = None;
            self.scanout_pending = None;
            // Blanking is a synchronous modeset-class transition:
            // nothing scans anything anymore, every pending flip
            // died with the CRTC. Advancing the frontier here is
            // what lets scanout-anchored releases pass instead of
            // waiting out the 250ms wall-clock cap — there is no
            // vblank left on a blanked output to complete them.
            comp.note_modeset(&self.name);
            tracing::info!(output = %self.name, enabled, "output off — CRTC blanked");
        }
        if !on {
            return; // off: nothing to present
        }
        // Client-buffer direct scanout — a lone fullscreen
        // dmabuf surface covering this output flips its own
        // buffer to the CRTC: no render pass, no readback, no
        // dumb-copy. Handles its own damage bookkeeping and
        // frame_done pacing; returns false whenever the scene
        // needs real compositing.
        if self.direct_frame(comp, input) {
            return;
        }
        let (w, h) = self.mode.size();
        let (w, h) = (w as u32, h as u32);
        // A spatial output composites the live 3D scene — its
        // billboards sample window TEXTURES, so a damage rect in
        // another output's pixel space still means "content this
        // screen shows changed". Global-space rect intersection
        // cannot express that: any non-empty damage set anywhere
        // touches a spatial output and repaints it whole.
        let is_spatial = comp
            .layout
            .outputs
            .get(&self.name)
            .map(|o| o.policy == crate::wm::LayoutPolicy::Spatial)
            .unwrap_or(false);
        // This frame's damage joins the queue BEFORE the render —
        // even a failed render keeps it for the next attempt.
        self.damage_seq += 1;
        let new_seq = self.damage_seq;
        self.pending_damage
            .push_back((new_seq, comp.present_damage()));
        if self.pending_damage.len() > 8 {
            // Cap: a client out-committing the present collapses
            // into one merged set — a heavier copy, never stale.
            // The merged set keeps the newest covered sequence.
            let all: Vec<_> = self.pending_damage.drain(..).collect();
            let max_seq = all.iter().map(|e| e.0).max().unwrap_or(new_seq);
            self.pending_damage.push_back((
                max_seq,
                union_damage(all.into_iter().map(|e| e.1).collect()),
            ));
        }
        // Which damage actually lives inside the pixels the backend
        // can hand out: only sets its last retired submission read
        // back. `latency` stays as a second, conservative bound.
        let presentable = self.backend.presentable_seq();
        let lat = self.backend.latency();
        let (ox, oy) = self.origin;
        let touches = |set: &DamageSet| -> bool {
            match set {
                None => true,
                Some(rs) => {
                    if is_spatial {
                        return !rs.is_empty();
                    }
                    rs.iter().any(|&(x, y, rw, rh)| {
                        x + rw > ox && y + rh > oy && x < ox + w as i32 && y < oy + h as i32
                    })
                }
            }
        };
        // Drain the leading sets that are either provably inside
        // the retired readback or irrelevant to this output —
        // non-touching sets carry no pixels for us either way and
        // must not block coverage bookkeeping forever.
        let usable = self.pending_damage.len().saturating_sub(lat);
        let mut sets: Vec<(u64, DamageSet)> = Vec::new();
        while sets.len() < usable {
            match self.pending_damage.front() {
                Some((s, set)) if *s <= presentable || !touches(set) => {
                    sets.push(self.pending_damage.pop_front().unwrap());
                }
                _ => break,
            }
        }
        let clip = if self.crtc_set {
            if is_spatial {
                // Drained damage anywhere = full scene repaint;
                // nothing drained = no frame at all.
                if sets.is_empty() {
                    Some(Vec::new())
                } else {
                    None
                }
            } else {
                union_damage(sets.iter().map(|e| e.1.clone()).collect())
            }
        } else {
            None // pre-modeset frames are always full
        };
        let touched = match &clip {
            None => true,
            Some(rs) => {
                !rs.is_empty()
                    && rs.iter().any(|&(x, y, rw, rh)| {
                        x + rw > ox && y + rh > oy && x < ox + w as i32 && y < oy + h as i32
                    })
            }
        };
        // Coverage starvation: a queued set that touches this
        // output but is not inside the retired readback can only
        // present once a submission covers it — render even when
        // nothing drains this pass, or the set would stall.
        let needs_cover = self
            .pending_damage
            .iter()
            .any(|(s, set)| *s > presentable && touches(set));
        if !touched && !needs_cover {
            // Drained sets contributed nothing to this output —
            // drop them rather than requeue, so non-touching
            // damage cannot churn the queue forever.
            comp.frame_done(&self.name);
            return;
        }
        // The submission's readback covers the union of everything
        // still queued — output-local pixels, `None` (a structural
        // set in the queue) drains the whole frame.
        let mut cover_rects: Vec<(i32, i32, i32, i32)> = Vec::new();
        let mut cover_full = false;
        for (_, set) in &self.pending_damage {
            match set {
                None => {
                    cover_full = true;
                    break;
                }
                Some(rs) => {
                    cover_rects.extend(rs.iter().map(|&(x, y, rw, rh)| (x - ox, y - oy, rw, rh)))
                }
            }
        }
        let cover_clip: Option<Vec<(i32, i32, i32, i32)>> = if cover_full || is_spatial {
            None
        } else {
            Some(crate::compositor::render::merge_damage(cover_rects))
        };
        let cover_seq = self.pending_damage.back().map(|e| e.0).unwrap_or(0);
        // Render failure must not drop the consumed sets — they go
        // back to the queue so the next frame still repaints them.
        macro_rules! requeue {
            () => {
                for s in sets.into_iter().rev() {
                    self.pending_damage.push_front(s);
                }
            };
        }
        // Scanout-ring exclusion bits for the drain target
        // picker: the BO on the CRTC plus the one a flip is in
        // flight toward must never be written mid-scan. A staged
        // direct present joins the exclusion for exactly as long
        // as it waits for its own flip — overwriting it mid-wait
        // would put half-written memory under the CRTC the
        // moment the retry lands.
        let staged_idx = match &self.staged {
            Some(st) => match st.produced {
                crate::renderer::Produced::Direct(i) => Some(i),
                _ => None,
            },
            None => None,
        };
        let scanout_mask = self
            .scanout_scanning
            .into_iter()
            .chain(self.scanout_pending)
            .chain(staged_idx)
            .fold(0u32, |m, i| m | (1 << i));
        // The backend produces the packed BGRA frame — vulkan when
        // available, cpu last.
        let spec = crate::renderer::OutputSpec {
            w,
            h,
            ox: self.origin.0,
            oy: self.origin.1,
            name: self.name.clone(),
            // Live layout policy — a spatial output draws the
            // navigable 3D scene instead of flat 2D.
            spatial: is_spatial,
            scanout_mask,
        };
        let cover_arg = cover_clip.as_deref();
        let t_render = std::time::Instant::now();
        // Cooperative tick for the backend's long phases — drains
        // input and moves the cursor plane mid-render so pointer
        // latency stays bounded by a few ms, not the whole pass.
        // Captures only the fields it needs, disjoint from
        // `self.backend`.
        let hwc = &mut self.hwcursor;
        let card = &self.card;
        let name = &self.name;
        let crtc = self.crtc;
        let origin = self.origin;
        let mode_size = self.mode.size();
        let mut tick = |c: &mut crate::compositor::CompState| {
            let _ = super::input::drain(input, c);
            super::hwcursor::move_if_active(card, crtc, hwc, c, origin, mode_size, name);
        };
        let produced =
            match self
                .backend
                .render(comp, spec.clone(), cover_arg, cover_seq, &mut tick)
            {
                Ok(p) => {
                    self.render_errors = 0;
                    p
                }
                Err(err) => {
                    self.render_errors += 1;
                    // A renderer that fails repeatedly is demoted to
                    // the CPU path — a dead GPU must never wedge the
                    // session on a black screen. The scanout ring
                    // dies with the GPU backend — cpu copies into
                    // the fallback dumb BO from then on.
                    if self.render_errors >= 3 {
                        tracing::error!(
                            ?err,
                            output = %self.name,
                            "backend failing — demoting to cpu renderer"
                        );
                        self.backend.scanout_drop();
                        // Same kernel-object discipline as
                        // Drop — a demoted output must not
                        // leak its ring for the session.
                        for bo in self.scanout_ring.drain(..) {
                            let _ = self.card.destroy_framebuffer(bo.fb);
                            let _ = self.card.destroy_dumb_buffer(bo.db);
                        }
                        self.scanout_scanning = None;
                        self.scanout_pending = None;
                        self.backend =
                            Box::new(crate::renderer::cpu::CpuBackend::new(spec.clone()));
                        self.render_errors = 0;
                        match self
                            .backend
                            .render(comp, spec.clone(), cover_arg, cover_seq, &mut tick)
                        {
                            Ok(p) => p,
                            Err(err) => {
                                tracing::warn!(?err, "cpu render failed");
                                requeue!();
                                return;
                            }
                        }
                    } else {
                        tracing::warn!(?err, output = %self.name, "backend render failed");
                        requeue!();
                        return;
                    }
                }
            };
        comp.stat_render_ms = comp
            .stat_render_ms
            .max(t_render.elapsed().as_secs_f64() * 1000.0);
        // Stage the present — `frame_present()` completes it after
        // the event loop's interleaved input drain.
        self.staged = Some(StagedPresent {
            produced,
            clip,
            seq: self.backend.presentable_seq(),
        });
    }

    /// Finish a staged frame — copy the pixels into scanout and
    /// present. Runs after the event loop's mid-tick input drain
    /// so pointer events wait at most one render pass, not the
    /// whole render+copy+flip sequence. `input` feeds the same
    /// cooperative yield inside long scanout copies.
    pub fn frame_present(
        &mut self,
        comp: &mut crate::compositor::CompState,
        input: &mut input::Libinput,
    ) {
        let Some(st) = self.staged.take() else {
            return;
        };
        let t_present = std::time::Instant::now();
        let ok = match &st.produced {
            crate::renderer::Produced::Pixels(px) => self.present_pixels(
                *px,
                st.clip.as_deref(),
                comp,
                input,
                st.seq,
                "staged",
            ),
            crate::renderer::Produced::Direct(idx) => {
                self.present_direct(*idx, comp, st.seq, "staged")
            }
        };
        if !ok {
            // Denied before the CRTC (EBUSY — a settle or earlier
            // flip is still in flight). Dropping the frame here
            // strands its wl_surface.frame callbacks: clients
            // pacing on `done` then stop committing and the output
            // freezes until unrelated damage wakes it. Re-stage
            // the frame and re-arm the pass so the retry lands at
            // the next vblank instead.
            self.staged = Some(st);
            comp.dirty = true;
        }
        comp.stat_present_ms = comp
            .stat_present_ms
            .max(t_present.elapsed().as_secs_f64() * 1000.0);
    }
}
