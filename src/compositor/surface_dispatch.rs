// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! wl_surface request dispatch — attach/damage/commit handling.
//! Split from `surface.rs` to keep files under the size budget;
//! SurfaceData and the commit semantics live there.

use wayland_server::protocol::{wl_callback, wl_surface};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, Resource};

use super::{CompState, SurfaceData};
impl Dispatch<wl_surface::WlSurface, SurfaceData> for CompState {
    fn request(
        state: &mut Self,
        _: &Client,
        surf: &wl_surface::WlSurface,
        request: wl_surface::Request,
        data: &SurfaceData,
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_surface::Request::Attach { buffer, .. } => {
                *data.pending_buf.lock().unwrap() = Some(buffer);
            }
            // wl_surface.damage is surface-local space (post-
            // viewport); damage_buffer is buffer space — kept
            // apart so the viewport transform can apply each.
            wl_surface::Request::Damage {
                x,
                y,
                width,
                height,
            } => {
                data.damage.lock().unwrap().push((x, y, width, height));
            }
            wl_surface::Request::DamageBuffer {
                x,
                y,
                width,
                height,
            } => {
                data.buf_damage.lock().unwrap().push((x, y, width, height));
            }
            wl_surface::Request::Offset { x, y } => {
                // v5+: replaces negative attach offsets — accumulate
                // so commit-time placement sees the final value.
                *data.offset.lock().unwrap() = (x, y);
            }
            wl_surface::Request::SetInputRegion { region } => {
                // Snapshot the region's rect union — protocol
                // semantics copy it at request time, later edits
                // to the region object don't leak through.
                *data.input_region.lock().unwrap() = region.map(|r| {
                    r.data::<super::shm::RegionData>()
                        .map(|d| d.rects.lock().unwrap().clone())
                        .unwrap_or_default()
                });
            }
            wl_surface::Request::SetOpaqueRegion { region } => {
                // Snapshot the rect union — protocol semantics
                // copy the region at request time, later edits
                // to the region object don't leak through.
                // Pending state: the committed copy applies at
                // commit, so scanout candidacy never pairs a new
                // region with the pre-commit buffer.
                *data.opaque_pending.lock().unwrap() = Some(region.map(|r| {
                    r.data::<super::shm::RegionData>()
                        .map(|d| d.rects.lock().unwrap().clone())
                        .unwrap_or_default()
                }));
            }
            wl_surface::Request::Commit => {
                // Synchronized subsurfaces HOLD their commit —
                // the state caches until the parent surface's
                // next commit applies it (spec default is sync;
                // that's what makes e.g. a video plane and its
                // UI overlay update atomically).
                if data.sub_parent.lock().unwrap().is_some()
                    && data.sub_sync.load(std::sync::atomic::Ordering::SeqCst)
                {
                    data.sub_cached
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    return;
                }
                Self::commit_apply(state, surf, data);
            }
            wl_surface::Request::Frame { callback } => {
                // Queue on the surface — `done` fires from
                // frame_done() after the frame that composites it
                // is presented. Per-surface queues keep pacing
                // honest per client.
                let cb = init.init::<wl_callback::WlCallback, ()>(callback, ());
                data.frames.lock().unwrap().push((cb, super::now_ms()));
            }
            wl_surface::Request::Destroy => {
                state.damage_everything();
                // A subsurface leaves its parent's stack — the
                // parent's rendering must not hold a dead child.
                if let Some(p) = data.sub_parent.lock().unwrap().take() {
                    if let Some(psd) = p.data::<SurfaceData>() {
                        psd.sub_stack.lock().unwrap().retain(|it| match it {
                            super::SubItem::Child(c) => c.id() != surf.id(),
                            _ => true,
                        });
                    }
                }
                for fb in data.present_fbs.lock().unwrap().drain(..) {
                    if fb.is_alive() {
                        fb.discarded();
                    }
                }
                // `take` hoisted out of the `if let` scrutinee —
                // the guard must drop BEFORE queue_release runs:
                // scan_mask → surf_size re-locks shown_buf and
                // deadlocks against a held guard.
                let shown = data.shown_buf.lock().unwrap().take();
                // Explicit-sync teardown — a dying surface still
                // owes its release point a signal (the client's
                // buffer pool waits on it) and a pending stash
                // a cleanup pass. The release point belongs to
                // the shown buffer — same displaced pixels, same
                // scanout anchor, so it queues with that buffer's
                // identity.
                if let Some(old) = shown {
                    if let Some(pt) = data.release_of.lock().unwrap().take() {
                        state.queue_release_pt(surf, pt, Some(&old));
                    }
                    if old.is_alive() {
                        state.queue_release(surf, old);
                    }
                } else if let Some(pt) = data.release_of.lock().unwrap().take() {
                    state.queue_release_pt(surf, pt, None);
                }
                // Every queued stashed attach is released like a
                // replaced shown buffer — never sampled means
                // finished-usage trivially holds.
                for st in data.sync_stash.lock().unwrap().drain(..) {
                    if let Some(r) = st.rel {
                        state.queue_release_pt(surf, r, Some(&st.buf));
                    }
                    if st.buf.is_alive() {
                        state.queue_release(surf, st.buf);
                    }
                }
                state.sync_waiters.retain(|s| s.id() != surf.id());
                state.ft_closed(surf);
                state.order.retain(|s| s.id() != surf.id());
                state
                    .popups
                    .retain(|p| p.surf.id() != surf.id() && p.parent.id() != surf.id());
                state.remove_layer(surf);
                if state
                    .focus
                    .as_ref()
                    .map(|f| f.id() == surf.id())
                    .unwrap_or(false)
                {
                    state.focus = None;
                }
                if state
                    .kbd_focus
                    .as_ref()
                    .map(|f| f.id() == surf.id())
                    .unwrap_or(false)
                {
                    state.kbd_focus = None;
                }
                if state
                    .cursor_surf
                    .as_ref()
                    .map(|s| s.id() == surf.id())
                    .unwrap_or(false)
                {
                    state.cursor_surf = None;
                    state.cursor_gen += 1;
                }
                // A dying grab anchor ends the implicit grab —
                // the is_alive filter in the dispatch paths is
                // the second line of defence, but the state must
                // not carry dead references any longer than the
                // death itself.
                if state
                    .btn_grab
                    .as_ref()
                    .map(|s| s.id() == surf.id())
                    .unwrap_or(false)
                {
                    state.btn_grab = None;
                }
                // A vacated tile is reclaimed by the survivors.
                state.apply_layout();
            }
            _ => {}
        }
    }
}

impl CompState {
    /// The apply half of wl_surface.commit — pending attach,
    /// viewport/alpha/content/tearing state, damage drain and
    /// the map-path pick. Kept as its own method so sync'd
    /// subsurfaces can run the same apply when their parent's
    /// commit releases them (sub_flush_children).
    pub(crate) fn commit_apply(
        state: &mut CompState,
        surf: &wl_surface::WlSurface,
        data: &SurfaceData,
    ) {
        // Commit-rate accounting first — diagnostics only,
        // the client is never disconnected for flooding.
        state.note_commit(surf);
        // A commit on an already-mapped window that no output
        // shows (minimized, other workspace, off-screen) changes
        // no presented pixel: it must neither mark the scene
        // dirty nor push damage, or its client drives the render
        // loop forever for an image nobody sees. The buffer swap,
        // texture bookkeeping and callbacks below still run.
        let hidden = data.mapped.load(std::sync::atomic::Ordering::SeqCst)
            && !state.commit_visible_anywhere(surf);
        // Any visible commit changes the scene — mark for render.
        if hidden {
            state.stat_hidden_commits += 1;
        } else {
            state.dirty = true;
        }
        // Committed content version — GPU texture caches
        // re-upload buffers rewritten under the same id.
        data.commit_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // New pixels for the live cursor surface — the
        // hardware cursor plane re-uploads on the bump.
        if state
            .cursor_surf
            .as_ref()
            .is_some_and(|s| s.id() == surf.id())
        {
            state.cursor_gen += 1;
            // The cursor surface's own rect is meaningless in
            // scene space — its pixels appear at the pointer.
            // Outputs without a cursor plane composite it into
            // the frame, so the pointer area needs damage or
            // the software cursor shows the stale image.
            let sw_out = state
                .output_under_ptr()
                .is_some_and(|n| !state.hw_cursor.contains(&n));
            if sw_out {
                let (px, py) = (state.ptr_pos.0 as i32, state.ptr_pos.1 as i32);
                state.damage.push((px - 64, py - 64, 128, 128));
            }
        }
        // Only a pending attach replaces the shown buffer;
        // commits without attach keep it (damage-only).
        let pending = data.pending_buf.lock().unwrap().take();
        // Sync gate — explicit (wp_linux_drm_syncobj) validates
        // the point contract and may hold the attach until its
        // acquire fence signals; implicit dmabuf fences stash
        // too. Either way the returned buffer may show NOW and
        // carries the release point the swap installs below.
        let (pending, rel) = state.commit_gate(surf, data, pending);
        // wp_fifo_v1 + wp_commit_timing_v1 — the pending pacing
        // state applies atomically with this commit. A commit
        // gated by wait_barrier while the barrier condition is
        // present is NOT READY: its attach is held aside and
        // lands when the barrier clears at the next present.
        // The same holds for a commit-timing timestamp in the
        // future. Neither gate touches fence-stashed or syncobj
        // commits — explicit-sync clients pace themselves.
        let (fifo_set, fifo_wait) = std::mem::take(&mut *data.fifo_pend.lock().unwrap());
        let ct_ts = data.ct_pend.lock().unwrap().take();
        let mut pending = pending;
        if rel.is_none() {
            if let Some(Some(buf)) = pending.as_ref() {
                let barrier = data.fifo_barrier.load(std::sync::atomic::Ordering::SeqCst);
                let ct_future = ct_ts.map(|(s, n)| {
                    let (cs, cn) = super::commit_timing::clock_now();
                    // Nanosecond-total comparison — the 2 ms
                    // slack keeps "present now" timestamps out
                    // of the stash path.
                    let target = s as u128 * 1_000_000_000 + n as u128;
                    let now = cs as u128 * 1_000_000_000 + cn as u128;
                    target > now + 2_000_000
                });
                if fifo_wait && barrier {
                    // Hold for the refresh boundary — the bool
                    // rides along so a set_barrier in the same
                    // commit arms when the update really latches.
                    // A superseded stash releases normally —
                    // the client's buffer pool must not wedge.
                    if let Some((old_buf, _)) = data.fifo_stash.lock().unwrap().take() {
                        if old_buf.is_alive() {
                            state.queue_release(surf, old_buf);
                        }
                    }
                    *data.fifo_stash.lock().unwrap() = Some((buf.clone(), fifo_set));
                    pending = None;
                } else if ct_future == Some(true) {
                    if let Some((old_buf, ..)) = data.ct_stash.lock().unwrap().take() {
                        if old_buf.is_alive() {
                            state.queue_release(surf, old_buf);
                        }
                    }
                    let (s, n) = ct_ts.unwrap();
                    *data.ct_stash.lock().unwrap() = Some((buf.clone(), s, n));
                    pending = None;
                }
            }
        }
        if fifo_set && pending.is_some() {
            // The barriered update latches now — the condition
            // holds until the first present after it.
            data.fifo_barrier
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if let Some(ts) = ct_ts {
            *data.ct_shown.lock().unwrap() = Some(ts);
        }
        let new_attach = pending.is_some();
        if let Some(next) = pending {
            let next_id = next.as_ref().map(|b| b.id());
            // Queue the buffer we no longer show for a
            // deferred release — without wl_buffer.release
            // the client's pool exhausts after two commits
            // ("all buffers are held by the server"), but
            // releasing at attach time let dmabuf clients
            // repaint a buffer whose pixels still sat in a
            // frame on the CRTC (sporadic flicker). The
            // release goes out after a replacement frame
            // has actually been presented (frame_done).
            let prev = std::mem::replace(&mut *data.shown_buf.lock().unwrap(), next);
            // The displaced release point follows the same
            // deferred-signal staging — GPU provably done. It
            // belongs to the displaced buffer: same pixels,
            // same scanout anchor.
            if let Some(pt) = data.release_of.lock().unwrap().take() {
                state.queue_release_pt(surf, pt, prev.as_ref());
            }
            *data.release_of.lock().unwrap() = rel;
            if let Some(old) = prev {
                if old.is_alive() && next_id != Some(old.id()) {
                    state.queue_release(surf, old);
                }
            }
        }
        // Pending viewport state applies with the commit —
        // double-buffered like the attach itself.
        *data.vp.lock().unwrap() = *data.vp_pending.lock().unwrap();
        // Alpha multiplier + content hint — same
        // double-buffered discipline as the viewport.
        if let Some(a) = data.alpha_pending.lock().unwrap().take() {
            *data.alpha.lock().unwrap() = if a == 1.0 { None } else { Some(a) };
        }
        if let Some(c) = data.ctype_pending.lock().unwrap().take() {
            *data.content_type.lock().unwrap() = c;
        }
        // Opaque region — same double-buffered discipline. The
        // scanout candidacy reads only this committed copy.
        if let Some(r) = data.opaque_pending.lock().unwrap().take() {
            *data.opaque.lock().unwrap() = r;
        }
        // Tearing hint — same double-buffered discipline.
        if let Some(t) = data.tearing_pending.lock().unwrap().take() {
            *data.tearing.lock().unwrap() = t;
        }
        // Toplevel icon — set_icon already snapshotted the pixel
        // copies; the commit only swaps the pointer.
        if let Some(p) = data.icon_pending.lock().unwrap().take() {
            *data.icon.lock().unwrap() = p.unwrap_or_default();
        }
        // Fractional scale: re-announce when the surface's
        // effective output scale moved (output hop or an
        // output-management scale apply).
        super::fractional_scale::refresh(state, surf, data);
        // Drain the client's damage into frame space —
        // an attach without any damage rect means the
        // whole surface changed (spec default).
        let attached = data.shown_buf.lock().unwrap().is_some();
        let surf_dmg: Vec<(i32, i32, i32, i32)> = std::mem::take(&mut *data.damage.lock().unwrap());
        let mut dmg = surf_dmg.clone();
        // damage_buffer rects are buffer-space — a viewport
        // maps them through src-crop + dst-scale into the
        // same surface-local space the rest uses. Same
        // defaults the renderer applies: unset src means
        // the whole buffer, unset dst means src size.
        let vp = *data.vp.lock().unwrap();
        let buf_dims = data
            .shown_buf
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|b| b.data::<super::BufInfo>())
            .map(|bi| (bi.w, bi.h));
        let raw_buf_dmg: Vec<(i32, i32, i32, i32)> =
            std::mem::take(&mut *data.buf_damage.lock().unwrap());
        // Upload clip for the per-SURFACE texture — the
        // texture always mirrors the last shown frame,
        // and per spec BOTH damage kinds describe the
        // diff against exactly that frame. So damage on
        // any commit — attach or damage-only — may patch
        // it; the only blockers are damage we can't map
        // into buffer space (surface-space rects under an
        // active viewport) and the spec's "attach with no
        // damage = whole surface changed" default.
        let vp_active = vp.src.is_some() || vp.dst.is_some();
        let cur_buf = data.shown_buf.lock().unwrap().as_ref().map(|b| b.id());
        let this_dmg: Option<Vec<(i32, i32, i32, i32)>> = if vp_active && !surf_dmg.is_empty() {
            None
        } else {
            let mut all = surf_dmg;
            all.extend_from_slice(&raw_buf_dmg);
            if new_attach && all.is_empty() {
                None
            } else {
                Some(all)
            }
        };
        {
            let mut u = data.upload_damage.lock().unwrap();
            // Accumulate over commits that outpace frames:
            // a patch of only the latest rects leaves
            // stale pixels behind. A pending full upload
            // (u.2 == None) stays full — the renderer marks
            // the state synced (Some(vec![])) once the
            // texture provably holds the latest content.
            // A freshly cleared accumulation (Some(empty) —
            // a renderer consumed it) restarts at THIS commit:
            // u.3 records that start generation so renderers
            // can tell whether the rects cover the diff their
            // own texture cache needs, or miss commits another
            // output already consumed (→ full upload instead).
            let restarting = matches!(u.2.as_ref(), Some(rs) if rs.is_empty());
            if restarting {
                u.3 = data.commit_gen.load(std::sync::atomic::Ordering::SeqCst);
                u.2 = Some(Vec::new());
            }
            match (u.2.is_some(), this_dmg) {
                (true, Some(new)) => {
                    let acc = u.2.as_mut().unwrap();
                    acc.extend_from_slice(&new);
                    // Unbounded rect lists cost more than
                    // a full upload — collapse instead.
                    if acc.len() > 24 {
                        u.2 = None;
                    }
                }
                (true, None) => u.2 = None,
                (false, _) => {}
            }
            u.0 = data.commit_gen.load(std::sync::atomic::Ordering::SeqCst);
            u.1 = cur_buf;
        }
        for (x, y, w, h) in raw_buf_dmg {
            let r = match buf_dims {
                Some((bw, bh)) if vp.src.is_some() || vp.dst.is_some() => {
                    let (sx, sy, sw, sh) = vp.src.unwrap_or((0.0, 0.0, bw as f64, bh as f64));
                    let (dw, dh) = vp.dst.unwrap_or((sw.ceil() as i32, sh.ceil() as i32));
                    let fx = dw as f64 / sw;
                    let fy = dh as f64 / sh;
                    (
                        ((x as f64 - sx) * fx) as i32,
                        ((y as f64 - sy) * fy) as i32,
                        (w as f64 * fx).ceil() as i32,
                        (h as f64 * fy).ceil() as i32,
                    )
                }
                _ => (x, y, w, h),
            };
            dmg.push(r);
        }
        if dmg.is_empty() && attached {
            // Whole-surface damage in surface-local space —
            // the viewport's effective size, not raw buffer
            // dims.
            let (w, h) = state.surf_size(data);
            dmg.push((0, 0, w, h));
        }
        // Damage translates through the SAME origin the
        // renderer uses — popups derive theirs from the
        // parent's position, toplevels from their own.
        let (dx, dy) = state.local_origin(surf);
        let (sx, sy) = *data.offset.lock().unwrap();
        if !hidden {
            for (x, y, w, h) in dmg {
                state
                    .damage
                    .push((dx as i32 + sx + x, dy as i32 + sy + y, w, h));
            }
        }
        // The role-path pick — shared with the deferred
        // landings (sync-fence stash, fifo/commit-timing
        // stash); see role_pick.rs for why one copy must
        // serve all three.
        state.role_pick(surf, data);
        // The surface's own subsurface state (set_position /
        // place_*) is double-buffered — applies with the commit.
        state.sub_apply_state(surf);
        // A sync'd child's cached commit releases when its
        // parent applies one — cascade down the whole subtree.
        state.sub_flush_children(surf);
    }
}
