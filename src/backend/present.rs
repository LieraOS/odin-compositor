// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! `Output::present` + `Output::settle` — copy the rendered frame
//! into the scanout dumb buffer (damage-clipped) and flip, plus
//! the idle-tick pass that drains a pipelined backend's in-flight
//! frame. Split from render.rs to keep both files inside the size
//! budget.

use drm::buffer::Buffer as _;
use drm::control::Device as ControlDevice;
use std::os::fd::AsFd;

use super::render::{set_master, union_damage, Output};

impl Output {
    /// Copy pixels into the scanout buffer (damage-clipped) and
    /// present — shared by `frame()` and `settle()`. `px_ptr` is
    /// raw so the backend borrow ends before `&mut self` runs.
    /// `input` feeds the cooperative yield inside long copies —
    /// a ~9 MB write into write-combined scanout can take tens
    /// of ms, and input+cursor must not freeze for it.
    pub(super) fn present_pixels(
        &mut self,
        px_ptr: *const u8,
        clip: Option<&[(i32, i32, i32, i32)]>,
        comp: &mut crate::compositor::CompState,
        input: &mut input::Libinput,
        seq: u64,
        who: &'static str,
    ) -> bool {
        // Returns `false` only for a transient denial the caller
        // should re-offer next tick (EBUSY — a pending flip owns
        // the CRTC until vblank). A denied frame that silently
        // vanishes leaves its wl_surface.frame callbacks
        // unanswered: clients pacing on `done` stall until some
        // unrelated damage arrives — the observed "terminal
        // frozen until a click elsewhere". Everything else
        // (presented, superseded by the seq guard, structural
        // failure) counts as settled — true.
        let (w, h) = self.mode.size();
        let (w, h) = (w as u32, h as u32);
        let px = unsafe { std::slice::from_raw_parts(px_ptr, (w * h * 4) as usize) };
        // Frame dump — BGRA → PPM (RGB) into the state dir, one
        // file per output. Every output dumps once per dump_seq
        // generation, so all monitors are captured, not just the
        // first to present. The readback is host-mapped, so this
        // works on the direct-scanout path too.
        if comp.dump_seq != self.dump_done {
            self.dump_done = comp.dump_seq;
            let dir = std::env::var("XDG_STATE_HOME")
                .map(|d| format!("{d}/odin"))
                .unwrap_or_else(|_| {
                    format!(
                        "{}/.local/state/odin",
                        std::env::var("HOME").unwrap_or_default()
                    )
                });
            let _ = std::fs::create_dir_all(&dir);
            let path = format!("{dir}/dump-{}-{}.ppm", self.origin.0, self.origin.1);
            // px can point into a write-combined dumb-BO mapping —
            // per-pixel reads there stall for seconds (the ~16 s
            // freeze this code used to cause). One bulk copy into
            // cached RAM is orders of magnitude faster; the PPM
            // conversion + disk write then run on a worker thread
            // so the event loop keeps pumping.
            let mut raw = vec![0u8; px.len()];
            raw.copy_from_slice(px);
            std::thread::spawn(move || {
                let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
                out.reserve_exact(raw.len() / 4 * 3);
                for p in raw.chunks_exact(4) {
                    out.extend_from_slice(&[p[2], p[1], p[0]]);
                }
                match std::fs::write(&path, &out) {
                    Ok(()) => tracing::info!(path, "frame dumped"),
                    Err(err) => tracing::warn!(?err, path, "frame dump failed"),
                }
            });
        }
        // Monotonicity guard — with a pipelined backend two
        // callers can offer presents in one pass: `frame_present`
        // (staged) and `settle` (freshly retired). Whichever page
        // -flip loses the EBUSY race drops its frame; if the
        // OLDER offer wins, the screen visibly regresses. Bound
        // every offer by its damage sequence and refuse anything
        // not strictly newer than what the CRTC already shows.
        // MAX bounds come from always-whole-frame backends —
        // they carry no ordering info and always present.
        if self.crtc_set && seq != u64::MAX && seq <= self.presented_seq {
            return true;
        }
        if self.dumb.is_none() {
            tracing::info!("drm: create_dumb_buffer...");
            let mut db =
                match self
                    .card
                    .create_dumb_buffer((w, h), drm::buffer::DrmFourcc::Xrgb8888, 32)
                {
                    Ok(b) => b,
                    Err(err) => {
                        tracing::warn!(?err, "dumb buffer create failed");
                        return true;
                    }
                };
            tracing::info!("drm: dumb buffer ok");
            // depth 24 / bpp 32 matches XRGB8888.
            tracing::info!("drm: add_framebuffer...");
            let fb = match self.card.add_framebuffer(&db, 24, 32) {
                Ok(f) => f,
                Err(err) => {
                    tracing::warn!(?err, "add_framebuffer failed");
                    return true;
                }
            };
            tracing::info!("drm: framebuffer ok");
            // Map the dumb buffer ONCE — the mapping lives for the
            // rest of the session. Per-frame map_dumb_buffer is an
            // ioctl + mmap + munmap churn on ~9 MB.
            let pitch = db.pitch() as usize;
            match self.card.map_dumb_buffer(&mut db) {
                Ok(mut map) => {
                    self.map_ptr = map.as_mut().as_mut_ptr();
                    self.map_pitch = pitch;
                    // Deliberately leaked: munmap only runs on
                    // Drop, and this mapping must outlive `db`'s
                    // borrow — the process exit cleans it up.
                    std::mem::forget(map);
                }
                Err(err) => {
                    tracing::warn!(?err, "dumb buffer map failed");
                    return true;
                }
            }
            self.dumb = Some(db);
            self.fb = Some(fb);
            // The scanout BO exists from here on — capture reads
            // presented frames through the share instead of
            // re-compositing blind to dmabuf content.
            super::scanout_share::register(self);
        }
        // Copy the clip region into the scanout buffer — `None`
        // means the whole frame. Rects arrive in global space.
        let t_copy = std::time::Instant::now();
        {
            let dst = unsafe {
                std::slice::from_raw_parts_mut(self.map_ptr, self.map_pitch * h as usize)
            };
            let mut t_yield = std::time::Instant::now();
            match &clip {
                Some(rects) => {
                    for &(x, y, rw, rh) in rects.iter() {
                        let (x, y) = (x - self.origin.0, y - self.origin.1);
                        let (x0, y0) = (x.max(0), y.max(0));
                        let (x1, y1) = ((x + rw).min(w as i32), (y + rh).min(h as i32));
                        if x1 <= x0 || y1 <= y0 {
                            continue;
                        }
                        let row_bytes = (x1 - x0) as usize * 4;
                        for yy in y0..y1 {
                            let s = (yy as usize * w as usize + x0 as usize) * 4;
                            let d = yy as usize * self.map_pitch + x0 as usize * 4;
                            dst[d..d + row_bytes].copy_from_slice(&px[s..s + row_bytes]);
                            // Yield every ~8 ms — a large clip
                            // into WC scanout can take tens of ms.
                            if t_yield.elapsed().as_millis() >= 8 {
                                t_yield = std::time::Instant::now();
                                let _ = super::input::drain(input, comp);
                                self.sync_cursor(comp);
                            }
                        }
                    }
                }
                None => {
                    let row = (w * 4) as usize;
                    for y in 0..h as usize {
                        let d = y * self.map_pitch;
                        dst[d..d + row].copy_from_slice(&px[y * row..(y + 1) * row]);
                        if t_yield.elapsed().as_millis() >= 8 {
                            t_yield = std::time::Instant::now();
                            let _ = super::input::drain(input, comp);
                            self.sync_cursor(comp);
                        }
                    }
                }
            }
        }
        comp.stat_copy_ms = comp
            .stat_copy_ms
            .max(t_copy.elapsed().as_secs_f64() * 1000.0);
        let fb = self.fb.unwrap();
        // Framebuffer-space dirty rects for needs_dirtyfb drivers
        // (virtio) — the same clip used for the memcpy, clipped to
        // the fb. `None` (structural change) flushes everything;
        // an all-clipped-away set flushes nothing at all.
        let mut fb_rects: Vec<drm::control::ClipRect> = Vec::new();
        match &clip {
            Some(rects) => {
                for &(x, y, rw, rh) in rects.iter() {
                    let x = x - self.origin.0;
                    let y = y - self.origin.1;
                    let (x0, y0) = (x.max(0), y.max(0));
                    let (x1, y1) = ((x + rw).min(w as i32), (y + rh).min(h as i32));
                    if x1 > x0 && y1 > y0 {
                        fb_rects.push(drm::control::ClipRect::new(
                            x0 as u16, y0 as u16, x1 as u16, y1 as u16,
                        ));
                    }
                }
            }
            None => fb_rects.push(drm::control::ClipRect::new(0, 0, w as u16, h as u16)),
        }
        if !self.flip_or_modeset(fb, comp, who, false) {
            return false; // modeset denied — nothing presented
        }
        self.presented_seq = seq;
        comp.presented_sweep = comp.sweep_no;
        // Dirtyfb push after the scanout is pointing at this fb —
        // tells host-backed drivers (virtio) which rects changed.
        let t_dirty = std::time::Instant::now();
        if self.crtc_set && self.needs_dirtyfb && !fb_rects.is_empty() {
            let _ = self.card.dirty_framebuffer(fb, &fb_rects);
        }
        comp.stat_dirty_ms = comp
            .stat_dirty_ms
            .max(t_dirty.elapsed().as_secs_f64() * 1000.0);
        // Clients' frame callbacks fire on the present — the same
        // pacing semantics as the nested backend.
        comp.frame_done(&self.name);
        self.stats.record(
            &self.name,
            clip.is_some(),
            self.flip_denials,
            self.direct_buf.is_some(),
        );
        true
    }

    /// Modeset-or-flip shared by the dumb-copy and direct-scanout
    /// presents: `set_crtc` while the output isn't live yet
    /// (with the master/EACCES retry ladder), `page_flip` when
    /// the fb actually changed, nothing otherwise. Returns false
    /// when nothing reached the CRTC — the caller then skips
    /// frame callbacks so clients don't pace on a failed present.
    pub(crate) fn flip_or_modeset(
        &mut self,
        fb: drm::control::framebuffer::Handle,
        comp: &mut crate::compositor::CompState,
        who: &'static str,
        async_hint: bool,
    ) -> bool {
        let t_flip = std::time::Instant::now();
        // Nonblocking atomic path — probed at output setup; the
        // whole point is that the submission below NEVER parks
        // the event loop inside the driver (nv_drm_atomic_commit
        // accounted for a third of the loop's wall time on
        // NVIDIA). Legacy flips below remain the fallback for
        // drivers without a complete atomic property set.
        if self.atomic.is_some() {
            let ok = self.flip_or_modeset_atomic(fb, comp);
            comp.stat_flip_ms = comp
                .stat_flip_ms
                .max(t_flip.elapsed().as_secs_f64() * 1000.0);
            return ok;
        }
        if !self.crtc_set {
            tracing::info!("drm: set_crtc...");
            if let Err(err) = self.card.set_crtc(
                self.crtc,
                Some(fb),
                (0, 0),
                &[self.conn.handle()],
                Some(self.mode),
            ) {
                // EACCES = not DRM master yet. The old server drops
                // master asynchronously on the VT switch — retry
                // SET_MASTER here; after ~5 s of denials we exit so
                // the display manager restores its greeter instead
                // of leaving the user on a dead black screen.
                if err.raw_os_error() == Some(libc::EACCES) {
                    self.master_denials += 1;
                    if self.master_denials % 60 == 1 {
                        let _ = set_master(self.card.as_fd());
                        tracing::warn!(
                            denials = self.master_denials,
                            "set_crtc EACCES — retried set_master"
                        );
                    }
                    if self.master_denials > 300 {
                        self.fatal = true;
                        tracing::error!("modesetting denied for 5 s — exiting to display manager");
                    }
                } else {
                    tracing::warn!(?err, "set_crtc failed");
                }
                return false;
            }
            self.crtc_set = true;
            self.hwcursor.invalidate_move();
            self.last_fb = Some(fb);
            // Scanout bookkeeping: the modeset lands this slot
            // on the CRTC immediately — it is the scanning BO
            // from here, nothing is in flight.
            if let Some(idx) = self.scanout_idx_of(fb) {
                self.scanout_scanning = Some(idx);
                self.scanout_pending = None;
            }
            // A modeset lands the fb on the CRTC immediately —
            // the release frontier advances right here (no
            // completion event follows).
            comp.note_modeset(&self.name);
            self.master_denials = 0;
            tracing::info!("udev output: mode set, first frame presented");
        } else if self.last_fb != Some(fb) {
            // One pending flip per CRTC — the kernel reports
            // completion through the PageFlip event drained on
            // the frame tick. Skipping while one is in flight is
            // what keeps the offer retry path honest instead of
            // spraying the EBUSY ioctls this used to log; the
            // watchdog unsticks a driver that ate the event.
            if let Some((since, ordinal)) = self.flip_pending {
                if since.elapsed().as_millis() < 500 {
                    return false;
                }
                self.flip_pending = None;
                // The event is lost but the flip did complete —
                // account it in the pairing so the completion
                // counter never falls behind the submission
                // ordinals, or every later flip's event matching
                // shifts out of sync permanently.
                self.flip_completed = self.flip_completed.max(ordinal);
                // Scanout bookkeeping: the pending slot became
                // the scanning one — the flip did land.
                if let Some(idx) = self.scanout_pending.take() {
                    self.scanout_scanning = Some(idx);
                }
                // The event is gone but the flip DID land (the
                // CRTC moved on) — advance the release frontier
                // or queued buffers would wait forever.
                comp.note_flip_landed(&self.name);
                tracing::warn!(
                    output = %self.name,
                    "page_flip event never arrived — retrying anyway"
                );
            }
            // The scanout fb actually changed — flip to it. With
            // the single-front-buffer design this branch never
            // runs after the modeset: every later frame lands in
            // the same BO and the dirtyfb above is the only push
            // virtio needs. A flip on the unchanged fb is a
            // wasted host round-trip (~27 ms on virtio-gpu).
            // wp_tearing_control_v1 — ASYNC flips belong to the
            // DIRECT-scanout path only (the surface that asked
            // for tearing); the composited output always presents
            // at vblank. A tearing hint from any single client
            // used to switch EVERY output's composite flips to
            // ASYNC — immediate mid-scan flips at tick rate,
            // visible as the region flicker around updating
            // windows. Drivers without async support reject it;
            // fall back to the normal flip rather than dropping
            // the frame.
            // EVENT always rides along — the completion clears
            // `flip_pending` and immediately re-offers the
            // newest queued frame.
            let flags = drm::control::PageFlipFlags::EVENT
                | if async_hint {
                    drm::control::PageFlipFlags::ASYNC
                } else {
                    drm::control::PageFlipFlags::empty()
                };
            let first = self.card.page_flip(self.crtc, fb, flags, None);
            let flipped = first.is_ok()
                || (flags.contains(drm::control::PageFlipFlags::ASYNC)
                    && self
                        .card
                        .page_flip(self.crtc, fb, drm::control::PageFlipFlags::EVENT, None)
                        .is_ok());
            if !flipped {
                // EINVAL on a client-imported fb means the driver
                // cannot scan out that layout — the caller marks
                // client direct-scanout dead and composites
                // instead. EBUSY means a legacy-KMS flip is still
                // pending — transient pacing, not a dead CRTC.
                // Never claim a fb the CRTC rejected.
                self.flip_denials += 1;
                if self.flip_denials % 60 == 1 || self.flip_denials <= 3 {
                    tracing::warn!(
                        output = %self.name,
                        denials = self.flip_denials,
                        who,
                        errno = ?first.err().and_then(|e| e.raw_os_error()),
                        "page_flip denied — output keeps showing the previous fb"
                    );
                }
                comp.stat_flip_ms = comp
                    .stat_flip_ms
                    .max(t_flip.elapsed().as_secs_f64() * 1000.0);
                return false;
            }
            self.flip_denials = 0;
            self.last_fb = Some(fb);
            self.flip_submitted += 1;
            self.flip_pending = Some((std::time::Instant::now(), self.flip_submitted));
            // Scanout bookkeeping: the target slot is now
            // flip-pending — the CRTC switches to it at the next
            // vblank, so the drain must not touch it. The OLD
            // scanning slot stays excluded until completion.
            if let Some(idx) = self.scanout_idx_of(fb) {
                self.scanout_pending = Some(idx);
            }
            // The flip is in flight — its parity is untouchable
            // until a newer flip lands, and its kernel event is
            // the deferred-release anchor. Maps to None on the
            // legacy dumb fb, which needs no protection.
            comp.note_flip_submitted(&self.name);
        }
        comp.stat_flip_ms = comp
            .stat_flip_ms
            .max(t_flip.elapsed().as_secs_f64() * 1000.0);
        true
    }

    /// Drain kernel PageFlip completions visible on this output's
    /// card fd — returns every CRTC that completed, NOT filtered
    /// to this output. The card fds are all dups of the seat's
    /// single open, so flips from every output queue on the one
    /// shared event stream: whichever fd reads first must route
    /// by CRTC, or the other outputs' completions get eaten —
    /// the observed "second monitor never finishes a flip".
    pub fn take_flip_events(&mut self) -> Vec<drm::control::crtc::Handle> {
        let mut done = Vec::new();
        let Ok(events) = self.card.receive_events() else {
            return done;
        };
        for e in events {
            if let drm::control::Event::PageFlip(pf) = e {
                done.push(pf.crtc);
            }
        }
        done
    }

    /// Present the in-flight frame once its fence retires —
    /// pipelined backends strand their newest pixels GPU-side
    /// until more damage arrives; this drains them on idle
    /// ticks instead. Runs every event-loop pass: a fence
    /// status check, a clipped copy, a flip. `input` feeds the
    /// copy's cooperative yield like `frame_present`.
    pub fn settle(&mut self, comp: &mut crate::compositor::CompState, input: &mut input::Libinput) {
        // Client direct-scanout owns the CRTC right now — a
        // retired composite frame would overwrite the scanned
        // client buffer with stale pixels. Drain it so the
        // backend's pipeline stays consistent, but never present.
        if self.direct_buf.is_some() {
            self.backend.take_retired(comp, &self.name);
            return;
        }
        let Some(produced) = self.backend.take_retired(comp, &self.name) else {
            return;
        };
        // Only damage inside the just-retired readback may come
        // out of the queue — sets a later submission still has to
        // cover stay put, and non-touching sets drain for free.
        let presentable = self.backend.presentable_seq();
        let (ox, oy) = (self.origin.0, self.origin.1);
        let (w, h) = self.mode.size();
        let mut sets = Vec::new();
        while let Some((s, set)) = self.pending_damage.front() {
            let touched = match set {
                None => true,
                Some(rs) => rs.iter().any(|&(x, y, rw, rh)| {
                    x + rw > ox && y + rh > oy && x < ox + w as i32 && y < oy + h as i32
                }),
            };
            if *s <= presentable || !touched {
                sets.push(self.pending_damage.pop_front().unwrap().1);
            } else {
                break;
            }
        }
        let clip = if self.crtc_set {
            union_damage(sets)
        } else {
            None
        };
        if let Some(rs) = &clip {
            let touched = rs.iter().any(|&(x, y, rw, rh)| {
                x + rw > ox && y + rh > oy && x < ox + w as i32 && y < oy + h as i32
            });
            if !touched {
                comp.frame_done(&self.name);
                return;
            }
        }
        // A denial needs the offer protected, not dropped: the
        // staged frame retries on the next completion event
        // instead of stranding its clients' frame callbacks.
        let ok = match &produced {
            crate::renderer::Produced::Pixels(px) => {
                self.present_pixels(*px, clip.as_deref(), comp, input, presentable, "settle")
            }
            crate::renderer::Produced::Direct(idx) => {
                self.present_direct(*idx, comp, presentable, "settle")
            }
        };
        if !ok {
            self.staged = Some(super::render::StagedPresent {
                produced,
                clip,
                seq: presentable,
            });
        }
    }

    /// Ring-slot index of a framebuffer handle — the scanout
    /// bookkeeping maps flips back to slots; None on the copy
    /// fallback or for client-imported direct-scanout fbs.
    pub(crate) fn scanout_idx_of(&self, fb: drm::control::framebuffer::Handle) -> Option<usize> {
        self.scanout_ring.iter().position(|bo| bo.fb == fb)
    }

    /// Flip a scanout-ring slot straight to the CRTC — the
    /// direct-drain present: the GPU already wrote the frame
    /// into the BO's memory, so presenting is a pure page flip
    /// with zero CPU bytes moved. Same monotonicity guard and
    /// denial contract as the copy path.
    pub(super) fn present_direct(
        &mut self,
        idx: usize,
        comp: &mut crate::compositor::CompState,
        seq: u64,
        who: &'static str,
    ) -> bool {
        let Some(bo) = self.scanout_ring.get(idx) else {
            return true; // ring gone — nothing to offer, settle it
        };
        // Frame dump — same diagnostic as the copy path, reading
        // the ring slot's persistent host mapping instead of a
        // readback: the GPU wrote these bytes, so the dump shows
        // exactly what the CRTC is about to scan.
        if comp.dump_seq != self.dump_done && !bo.map_ptr.is_null() {
            self.dump_done = comp.dump_seq;
            let (w, h) = self.mode.size();
            let (w, h) = (w as usize, h as usize);
            let row = w * 4;
            let mut raw = vec![0u8; row * h];
            for y in 0..h {
                let src = unsafe {
                    std::slice::from_raw_parts(bo.map_ptr.add(y * bo.pitch), row)
                };
                raw[y * row..(y + 1) * row].copy_from_slice(src);
            }
            let dir = std::env::var("XDG_STATE_HOME")
                .map(|d| format!("{d}/odin"))
                .unwrap_or_else(|_| {
                    format!(
                        "{}/.local/state/odin",
                        std::env::var("HOME").unwrap_or_default()
                    )
                });
            let _ = std::fs::create_dir_all(&dir);
            let path = format!("{dir}/dump-{}-{}.ppm", self.origin.0, self.origin.1);
            std::thread::spawn(move || {
                let mut out = format!("P6
{w} {h}
255
").into_bytes();
                out.reserve_exact(raw.len() / 4 * 3);
                for p in raw.chunks_exact(4) {
                    out.extend_from_slice(&[p[2], p[1], p[0]]);
                }
                match std::fs::write(&path, &out) {
                    Ok(()) => tracing::info!(path, "frame dumped"),
                    Err(err) => tracing::warn!(?err, path, "frame dump failed"),
                }
            });
        }
        if self.crtc_set && seq != u64::MAX && seq <= self.presented_seq {
            return true;
        }
        let fb = bo.fb;
        if !self.flip_or_modeset(fb, comp, who, false) {
            return false;
        }
        self.presented_seq = seq;
        comp.presented_sweep = comp.sweep_no;
        // Capture reads the front slot — repoint the share at
        // the BO the flip just put in charge.
        if let Some(share) = &self.scanout_share {
            if let Some(bo) = self.scanout_ring.get(idx) {
                if !bo.map_ptr.is_null() {
                    if let Some(entry) = share.lock().unwrap().get_mut(&self.name) {
                        entry.map = bo.map_ptr as usize;
                        entry.pitch = bo.pitch as u32;
                    }
                }
            }
        }
        // Clients' frame callbacks fire on the present — same
        // pacing semantics as the copy path.
        comp.frame_done(&self.name);
        self.stats.record(&self.name, true, self.flip_denials, self.direct_buf.is_some());
        true
    }
}
