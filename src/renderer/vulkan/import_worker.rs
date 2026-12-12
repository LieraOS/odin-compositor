// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Background dmabuf import worker.
//!
//! Why this exists: importing a client dmabuf costs 5-14 ms on
//! the NVIDIA driver (vkAllocateMemory pinning), and streaming
//! clients hand over a FRESH dmabuf every frame — measured ~1800
//! imports in ten minutes of video playback. Run synchronously
//! on the render thread, that cost froze input, cursor motion
//! and frame output for seconds under load. On this dedicated
//! thread the cost is invisible: the render thread draws new
//! frames through the existing mmap'd upload fallback for the
//! few frames an import is in flight, then switches to the
//! zero-copy texture the moment it lands.
//!
//! Thread-safety foundation: Vulkan requires external
//! synchronization per OBJECT, not per device. The worker only
//! creates brand-new images/memory/views that no other thread
//! references yet; the channel hand-off is the happens-before
//! edge, and the render thread is the first and only consumer.
//! The worker never records or submits commands — the layout
//! transition is recorded render-side at adoption time.

use super::target::Tex;
use super::{import, ImpTex};
use crate::compositor::shm::DmaRef;
use anyhow::Result;
use ash::vk;
use std::collections::{HashMap, HashSet};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::mpsc;
use std::thread;
use wayland_server::backend::ObjectId;

/// One import job, fully owned — nothing borrowed may cross
/// the channel. `fd` is a dup the driver takes ownership of;
/// `fd_num` is the original client fd number, which doubles as
/// the buffer identity the draw path validates cache entries
/// against (recycled wl_buffer ids with reused dimensions must
/// not hit a stale import).
struct ImportReq {
    buf_id: ObjectId,
    ino: u64,
    fd: OwnedFd,
    offset: u64,
    stride: u32,
    modifier: u64,
    format: u32,
    w: u32,
    h: u32,
}

/// `Tex` is not auto-`Send` because it carries a raw host
/// mapping pointer. Imported dmabuf images are never host-mapped
/// — the pointer is null — so moving the handles across the
/// channel aliases nothing. The wrapper confines the unsafe
/// claim to exactly this transfer.
pub(crate) struct SendTex(pub(crate) Tex);
unsafe impl Send for SendTex {}

/// A finished import riding back to the render thread. The
/// geometry/modifier fields are pure log context for the
/// failure path — they cost nothing and keep the warning as
/// specific as the old synchronous one was.
struct ImportDone {
    buf_id: ObjectId,
    ino: u64,
    modifier: u64,
    w: u32,
    h: u32,
    result: Result<SendTex>,
}

/// Render-thread handle to the worker: a request sender, the
/// completion receiver, the set of buffer ids currently in
/// flight (so a streaming client never queues the same buffer
/// twice), and the thread handle for shutdown joining.
pub(crate) struct ImportWorker {
    tx: Option<mpsc::Sender<ImportReq>>,
    rx_done: mpsc::Receiver<ImportDone>,
    in_flight: HashSet<ObjectId>,
    handle: Option<thread::JoinHandle<()>>,
}

impl ImportWorker {
    /// Spawn the worker thread. The device clone is cheap —
    /// ash devices are internally reference-counted — and the
    /// extension flags are snapshotted so the worker never
    /// touches the context struct.
    pub(crate) fn spawn(dev: ash::Device, has_modifier_ext: bool, has_dma_buf_ext: bool) -> Self {
        let (tx_req, rx_req) = mpsc::channel::<ImportReq>();
        let (tx_done, rx_done) = mpsc::channel::<ImportDone>();
        let handle = thread::Builder::new()
            .name("odin-import".into())
            .spawn(move || loop {
                let req = match rx_req.recv() {
                    Ok(r) => r,
                    // Sender dropped — the backend is shutting
                    // down; exit the loop and end the thread.
                    Err(_) => break,
                };
                let result = import::create_dma_objects(
                    &dev,
                    has_modifier_ext,
                    has_dma_buf_ext,
                    req.fd,
                    req.offset,
                    req.stride,
                    req.modifier,
                    req.format,
                    req.w,
                    req.h,
                );
                let done = ImportDone {
                    buf_id: req.buf_id,
                    ino: req.ino,
                    modifier: req.modifier,
                    w: req.w,
                    h: req.h,
                    result: result.map(SendTex),
                };
                // A dead completion channel means shutdown —
                // the texture inside the unsent result dies
                // with the worker's device teardown ordering
                // guaranteed by `shutdown` draining first.
                if tx_done.send(done).is_err() {
                    break;
                }
            })
            .expect("vulkan: failed to spawn odin-import thread");
        Self {
            tx: Some(tx_req),
            rx_done,
            in_flight: HashSet::new(),
            handle: Some(handle),
        }
    }

    /// Queue an import for this buffer unless one is already in
    /// flight. Non-blocking and allocation-cheap — the draw path
    /// calls this instead of the old synchronous import and then
    /// simply falls through to the mmap'd upload for the frames
    /// the worker still needs. A failed fd dup skips silently:
    /// the next frame retries, and the fallback covers the gap.
    pub(crate) fn request(&mut self, buf_id: &ObjectId, dma: &DmaRef, w: u32, h: u32) {
        if self.in_flight.contains(buf_id) {
            return;
        }
        let fd = match dma.fd.try_clone() {
            Ok(f) => f,
            Err(_) => return,
        };
        // dma-buf identity is the inode behind the fd — cheap
        // here (once per import) and the only collision-proof
        // key userspace gets for dmabuf memory.
        let ino = unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(dma.fd.as_raw_fd(), &mut st) == 0 {
                st.st_ino
            } else {
                0
            }
        };
        let req = ImportReq {
            buf_id: buf_id.clone(),
            ino,
            fd,
            offset: dma.offset,
            stride: dma.stride,
            modifier: dma.modifier,
            format: dma.format,
            w,
            h,
        };
        if let Some(tx) = &self.tx {
            if tx.send(req).is_ok() {
                self.in_flight.insert(buf_id.clone());
            }
        }
    }

    /// One buffer's flight state — starvation damage must only
    /// chain for genuinely upcoming content, never for a buffer
    /// whose import already failed or never started.
    pub(crate) fn in_flight(&self, buf_id: &ObjectId) -> bool {
        self.in_flight.contains(buf_id)
    }

    /// Adopt every finished import: record its layout
    /// transition into the frame's command buffer (submission
    /// order puts it ahead of any sampling draw), insert it
    /// into the cache, retire the replaced import if one
    /// existed, and mark failures so they never cost a retry
    /// storm. Called once per frame before the surface draws.
    pub(crate) fn poll(
        &mut self,
        dev: &ash::Device,
        cmd: vk::CommandBuffer,
        imp: &mut HashMap<ObjectId, ImpTex>,
        imp_bad: &mut HashSet<ObjectId>,
        imp_retire: &mut Vec<(Tex, u64)>,
        frame_seq: u64,
    ) -> usize {
        let mut adopted = 0usize;
        while let Ok(done) = self.rx_done.try_recv() {
            adopted += 1;
            self.in_flight.remove(&done.buf_id);
            match done.result {
                Ok(st) => {
                    let tex = st.0;
                    import::record_dma_barrier(dev, cmd, tex.image);
                    // Insert even when the buffer already died —
                    // the eviction sweep keys on the live set and
                    // reaps it there, keeping this path simple.
                    // When an older import for the id exists it
                    // retires exactly like the synchronous path
                    // did: deferred, never mid-flight.
                    if let Some(old) = imp.insert(
                        done.buf_id.clone(),
                        ImpTex {
                            tex,
                            ino: done.ino,
                            last_seq: frame_seq,
                        },
                    ) {
                        imp_retire.push((old.tex, frame_seq));
                    }
                }
                Err(e) => {
                    // Same once-per-buffer semantics as before:
                    // a failed import leaves tiled buffers
                    // undrawable via mmap, so log it loud — but
                    // only once per buffer id.
                    tracing::warn!(
                        modifier = done.modifier,
                        w = done.w,
                        h = done.h,
                        err = %e,
                        "dmabuf import failed — surface may be blank"
                    );
                    imp_bad.insert(done.buf_id.clone());
                }
            }
        }
        adopted
    }

    /// Stop the worker for good: close the request channel so
    /// the thread exits its recv, join it, then drain and
    /// destroy any completed-but-never-adopted textures. Must
    /// run before device teardown — the backend's Drop calls
    /// this first, ahead of device_wait_idle.
    pub(crate) fn shutdown(&mut self, dev: &ash::Device) {
        // Taking the sender drops the only clone — the worker's
        // next recv returns Err and the thread exits.
        self.tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        // The thread is dead now; anything still in the
        // completion channel was fully created but never
        // adopted. Destroy it here — leaked device memory is
        // not an acceptable shutdown artifact.
        while let Ok(done) = self.rx_done.try_recv() {
            if let Ok(st) = done.result {
                st.0.destroy(dev, None);
            }
        }
        self.in_flight.clear();
    }
}
