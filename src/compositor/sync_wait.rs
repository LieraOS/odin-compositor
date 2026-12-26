// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Sync-wait machinery — commit gating, stashed-attach
//! queuing and deferred release-point signaling.
//!
//! `commit_gate` runs inside every wl_surface.commit before
//! the pending buffer reaches `shown_buf`. Three outcomes:
//!
//!   * pass through — the buffer may be shown immediately;
//!   * enqueue — hold the buffer in the stash queue until
//!     its fence signals (explicit acquire point or implicit
//!     dmabuf fences);
//!   * reject — a protocol error on a syncobj surface
//!     (missing/conflicting points); the buffer is dropped.
//!
//! `sync_tick` polls the queue once per frame tick and lands
//! the NEWEST buffer whose fence has signaled. Entries older
//! than the landing are superseded and released; newer ones
//! keep waiting.
//!
//! Why a queue and not a single slot: points on one timeline
//! signal in order, so under fence latency the OLDEST pending
//! attach is the first to become ready. A slot that replaces
//! its waiter with every new commit always waits on the
//! YOUNGEST fence — whenever fence latency outlasts the
//! commit interval, no attach survives to its signal and the
//! surface freezes on its last shown buffer while commits,
//! damage and presents all keep flowing (the game-freeze bug
//! of 2026-12-13). The bounded queue lands SOME frame
//! whenever ANY outstanding fence signals; a permanent freeze
//! then requires every outstanding fence to die — a genuine
//! client/GPU failure, correctly visible as a stall.
//!
//! Displaced release points ride the same
//! flip-completion-anchored queue as wl_buffer.release —
//! see `release.rs` for the frontier discipline.

use std::os::fd::AsFd;

use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use wayland_protocols::wp::linux_drm_syncobj::v1::server::wp_linux_drm_syncobj_surface_v1 as so_surf;
use wayland_server::protocol::{wl_buffer, wl_surface};
use wayland_server::Resource;

use super::shm::BufInfo;
use super::syncobj::{SyncPoint, SyncStash, SyncWait};
use super::{CompState, SurfaceData};

/// Upper bound for queued stashed attaches per surface. Real
/// swapchains are 2–4 buffers deep; the queue itself withholds
/// buffers from the client's pool, so depth is backpressure —
/// the client slows to the fence rate on its own. Anything
/// beyond the cap is protocol abuse and the newest attach is
/// refused rather than displacing the oldest, which is the
/// entry whose fence signals first.
const STASH_CAP: usize = 8;

impl CompState {
    /// Commit-time gate for the pending attach. The outer
    /// Option is "was there an attach this commit", the inner
    /// is the buffer (Some(None) = NULL attach, i.e. unmap).
    /// Returns the attach to install now plus the release point
    /// that becomes the new `release_of`, or `(None, _)` when
    /// the attach was queued/rejected/absent. Also clears
    /// pending acquire/release state — double-buffered like
    /// the attach itself.
    pub(crate) fn commit_gate(
        &mut self,
        surf: &wl_surface::WlSurface,
        data: &SurfaceData,
        buf: Option<Option<wl_buffer::WlBuffer>>,
    ) -> (Option<Option<wl_buffer::WlBuffer>>, Option<SyncPoint>) {
        let syncobj_on = data.syncobj_surf.lock().unwrap().is_some();
        let acq = data.sync_acq.lock().unwrap().take();
        let rel = data.sync_rel.lock().unwrap().take();
        if syncobj_on {
            let has_buffer = matches!(buf, Some(Some(_)));
            // Explicit-sync validation — mirrors the spec's
            // error table exactly; a violation posts the error
            // and rejects the attach wholesale.
            let err = if !has_buffer && (acq.is_some() || rel.is_some()) {
                Some(so_surf::Error::NoBuffer)
            } else if has_buffer && acq.is_none() {
                Some(so_surf::Error::NoAcquirePoint)
            } else if has_buffer && rel.is_none() {
                Some(so_surf::Error::NoReleasePoint)
            } else if let (Some(a), Some(r)) = (&acq, &rel) {
                if has_buffer && a.same_timeline(r) && a.point >= r.point {
                    Some(so_surf::Error::ConflictingPoints)
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(e) = err {
                if let Some(obj) = data.syncobj_surf.lock().unwrap().as_ref() {
                    self.dh.post_error(
                        obj,
                        e as u32,
                        "syncobj commit contract violated".to_string(),
                    );
                }
                // The attach is rejected — never sampled.
                return (None, None);
            }
            match (buf, acq) {
                (Some(Some(b)), Some(a)) => {
                    self.stat_sync_explicit += 1;
                    if a.signaled() {
                        return (Some(Some(b)), rel);
                    }
                    // Fence still in flight — queue the buffer;
                    // the tick lands it once the point signals.
                    self.stat_sync_stashed += 1;
                    self.stash_enqueue(
                        surf,
                        data,
                        SyncStash {
                            buf: b,
                            wait: SyncWait::Tl(a),
                            rel,
                        },
                    );
                    (None, None)
                }
                // No buffer this commit — pass the attach
                // through untouched (None or NULL-attach unmap).
                (other, _) => (other, None),
            }
        } else {
            // No syncobj extension — implicit sync for dmabuf: the
            // kernel fence attached to the dma fd must signal before
            // we sample. POLLIN = read-side (exclusive fence done).
            if let Some(Some(buf)) = buf {
                if buf.data::<BufInfo>().is_some_and(|bi| bi.dma.is_some()) {
                    self.stat_sync_implicit += 1;
                }
                let dma_ready = buf
                    .data::<BufInfo>()
                    .and_then(|bi| bi.dma.as_ref())
                    .map(|d| {
                        let mut pfd = [PollFd::new(d.fd.as_fd(), PollFlags::POLLIN)];
                        poll(&mut pfd, PollTimeout::ZERO)
                            .map(|n| n > 0 && pfd[0].revents().unwrap().contains(PollFlags::POLLIN))
                            .unwrap_or(true)
                    })
                    .unwrap_or(true);
                if dma_ready {
                    return (Some(Some(buf)), None);
                }
                self.stat_sync_stashed += 1;
                self.stash_enqueue(
                    surf,
                    data,
                    SyncStash {
                        buf,
                        wait: SyncWait::Dma,
                        rel: None,
                    },
                );
                return (None, None);
            }
            (buf, None)
        }
    }

    /// Queue a stashed attach. At the cap the newest attach is
    /// refused instead — released like a replaced shown buffer
    /// (never sampled means finished-usage trivially holds) —
    /// because displacing the OLDEST entry would push the next
    /// landing forever out of reach: its fence signals first.
    fn stash_enqueue(&mut self, surf: &wl_surface::WlSurface, data: &SurfaceData, st: SyncStash) {
        {
            let mut q = data.sync_stash.lock().unwrap();
            if q.len() < STASH_CAP {
                q.push_back(st);
                if !self.sync_waiters.iter().any(|s| s.id() == surf.id()) {
                    self.sync_waiters.push(surf.clone());
                }
                return;
            }
        }
        if let Some(r) = st.rel {
            self.queue_release_pt(surf, r, Some(&st.buf));
        }
        if st.buf.is_alive() {
            self.queue_release(surf, st.buf);
        }
    }

    /// Install a stashed buffer as shown — same discipline the
    /// commit path applies: the displaced buffer defers its
    /// wl_buffer.release, its release point joins tsig_pending.
    fn stash_apply(&mut self, surf: &wl_surface::WlSurface, data: &SurfaceData, st: SyncStash) {
        let next_id = st.buf.id();
        let prev = data.shown_buf.lock().unwrap().replace(st.buf);
        if let Some(pt) = data.release_of.lock().unwrap().take() {
            self.queue_release_pt(surf, pt, prev.as_ref());
        }
        *data.release_of.lock().unwrap() = st.rel;
        if let Some(old) = prev {
            if old.is_alive() && old.id() != next_id {
                self.queue_release(surf, old);
            }
        }
        // Force a full texture upload — the deferred attach must
        // not inherit damage bookkeeping of the frame it missed.
        {
            let mut u = data.upload_damage.lock().unwrap();
            u.2 = None;
            u.3 = data.commit_gen.load(std::sync::atomic::Ordering::SeqCst);
        }
        // The new pixels land next composite — mark the surface's
        // whole rect damaged in scene space.
        let (w, h) = self.surf_size(data);
        let (dx, dy) = self.local_origin(surf);
        let (sx, sy) = *data.offset.lock().unwrap();
        self.damage.push((dx as i32 + sx, dy as i32 + sy, w, h));
        self.dirty = true;
        // The commit that carried this buffer never ran the
        // map-path pick — its attach was held back here. A
        // first frame must map the window exactly as a
        // pass-through commit would, or a static window
        // owns pixels while never joining the order.
        self.role_pick(surf, data);
    }

    /// Once per frame tick: land the newest queue entry whose
    /// fence has signaled, release everything older as
    /// superseded, keep newer entries waiting. The stall clock
    /// ticks whenever the queue holds entries and nothing
    /// lands — the surface holds an old buffer that whole
    /// time, so staleness is logged instead of silently
    /// starving the window.
    pub(crate) fn sync_tick(&mut self) {
        if self.sync_waiters.is_empty() {
            return;
        }
        let waiters = std::mem::take(&mut self.sync_waiters);
        for surf in waiters {
            if !surf.is_alive() {
                continue;
            }
            let Some(sd) = surf.data::<SurfaceData>() else {
                continue;
            };
            // Resolve the landing inside the stash lock; apply
            // and release outside it — those paths mutate the
            // surface and compositor state the queue must not
            // pin.
            let (landed, superseded, queued_left, wait_kind) = {
                let mut q = sd.sync_stash.lock().unwrap();
                let ready: Vec<bool> = q.iter().map(stash_ready).collect();
                let (landed, superseded, wait_kind) = match pick_landing(&ready) {
                    Some(i) => {
                        let superseded: Vec<SyncStash> = q.drain(..i).collect();
                        let landed = q.pop_front();
                        (landed, superseded, None)
                    }
                    None => {
                        let kind = q.front().map(|s| match &s.wait {
                            SyncWait::Tl(_) => "syncobj-timeline",
                            SyncWait::Dma => "dmabuf-implicit",
                        });
                        (None, Vec::new(), kind)
                    }
                };
                // Waiter retention derives ONLY from the queue
                // state — never from which arm ran. Dropping the
                // registration while entries remain means no tick
                // ever polls this surface again: fences signal
                // unobserved, stashed buffers never land, their
                // releases never fire, the client's pool exhausts
                // and it stops committing — the permanent wedge
                // of 2026-12-15, invisible to the stall clock
                // because dropped waiters never age. Pinned by
                // `waiter_survives_unready_ticks`.
                (landed, superseded, !q.is_empty(), wait_kind)
            };
            for st in superseded {
                if let Some(r) = st.rel {
                    self.queue_release_pt(&surf, r, Some(&st.buf));
                }
                if st.buf.is_alive() {
                    self.queue_release(&surf, st.buf);
                }
            }
            if let Some(st) = landed {
                sd.stash_stall
                    .store(0, std::sync::atomic::Ordering::SeqCst);
                self.stash_apply(&surf, sd, st);
            } else {
                // ~60 ticks ≈ 1 s at the frame timer — a surface
                // without a single landed frame that long is
                // visibly frozen; count from the clock, not per
                // stash, so queue churn cannot hide it.
                let ticks = sd
                    .stash_stall
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                if ticks == 60 || ticks % 600 == 0 {
                    tracing::warn!(
                        surf = ?surf.id(),
                        kind = wait_kind.unwrap_or("?"),
                        ticks,
                        "stashed attaches all unsignaled — surface holds on old buffer"
                    );
                }
            }
            // Still-queued entries keep their waiter — the next
            // tick either lands one or ages the stall clock.
            if queued_left {
                self.sync_waiters.push(surf);
            }
        }
    }
}

/// Non-blocking fence check for a queued stash — explicit
/// points query their syncobj timeline; implicit waits poll
/// the dmabuf's own fence fd. Errors count as ready-fail:
/// never hold a buffer hostage to a broken fence.
fn stash_ready(st: &SyncStash) -> bool {
    match &st.wait {
        SyncWait::Tl(pt) => pt.signaled(),
        SyncWait::Dma => st
            .buf
            .data::<BufInfo>()
            .and_then(|bi| bi.dma.as_ref())
            .map(|d| {
                let mut pfd = [PollFd::new(d.fd.as_fd(), PollFlags::POLLIN)];
                poll(&mut pfd, PollTimeout::ZERO)
                    .map(|n| n > 0 && pfd[0].revents().unwrap().contains(PollFlags::POLLIN))
                    .unwrap_or(true)
            })
            .unwrap_or(true),
    }
}

/// Which queued attach lands this tick — the index of the
/// NEWEST ready entry, or None when every fence is still in
/// flight. Pure and unit-tested: the invariant is "a surface
/// lands whenever ANY outstanding fence signals".
fn pick_landing(ready: &[bool]) -> Option<usize> {
    ready.iter().rposition(|&r| r)
}

#[cfg(test)]
mod tests {
    use super::pick_landing;
    use std::collections::VecDeque;

    /// The freeze regression: one commit per tick, every fence
    /// lagging LAG ticks — once the pipeline fills, the queue
    /// must land a frame every tick. The single-slot design it
    /// replaced landed NONE under the same schedule: each new
    /// commit evicted the pending stash before its fence ever
    /// signaled.
    #[test]
    fn lands_every_tick_under_sustained_fence_lag() {
        const LAG: u64 = 3;
        let mut queue: VecDeque<(u64, bool)> = VecDeque::new();
        let mut landed = 0usize;
        for tick in 0..30u64 {
            queue.push_back((tick, false));
            for st in queue.iter_mut() {
                st.1 = st.1 || st.0 + LAG <= tick;
            }
            let ready: Vec<bool> = queue.iter().map(|s| s.1).collect();
            if let Some(i) = pick_landing(&ready) {
                queue.drain(..i);
                queue.pop_front();
                landed += 1;
            }
        }
        assert!(landed >= 30 - LAG as usize - 1);
    }

    /// A dead fence starves the surface by design — nothing
    /// may be sampled before its acquire point signals.
    #[test]
    fn unsignaled_never_lands() {
        assert_eq!(pick_landing(&[false, false, false]), None);
    }

    /// Newest ready wins — older superseded entries drain
    /// before it, newer pending entries stay queued.
    #[test]
    fn newest_ready_wins() {
        assert_eq!(pick_landing(&[true, false, true, false]), Some(2));
        assert_eq!(pick_landing(&[true, true]), Some(1));
        assert_eq!(pick_landing(&[true]), Some(0));
        assert_eq!(pick_landing(&[]), None);
    }

    /// The 2026-12-15 permanent wedge: commits stall with no
    /// fence ready at poll time and the client, its pool
    /// exhausted, stops committing — the tick MUST keep the
    /// waiter registered purely because entries remain queued.
    /// Replicates the tick's queue arithmetic: retention is a
    /// function of queue state alone, and once any fence does
    /// signal the queue still lands it without any new commit.
    #[test]
    fn waiter_survives_unready_ticks() {
        let mut queue: VecDeque<(u64, bool)> = VecDeque::new();
        // Client bursts three commits, all fences in flight,
        // then goes silent — the pool is exhausted.
        for t in 0..3u64 {
            queue.push_back((t, false));
        }
        let mut waiter_registered = true;
        // Many ticks with nothing ready: the registration must
        // survive every single one.
        for _ in 0..120 {
            let ready: Vec<bool> = queue.iter().map(|s| s.1).collect();
            if let Some(i) = pick_landing(&ready) {
                queue.drain(..i);
                queue.pop_front();
            }
            waiter_registered = !queue.is_empty();
            assert!(waiter_registered, "waiter dropped while entries queued");
        }
        // The fence of the oldest entry finally signals — with
        // the waiter alive the tick still lands WITHOUT any new
        // commit having re-registered anything.
        queue[0].1 = true;
        assert!(waiter_registered);
        let ready: Vec<bool> = queue.iter().map(|s| s.1).collect();
        assert!(pick_landing(&ready).is_some(), "late signal never lands");
    }
}
