// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Scanout sharing — the bridge that lets output capture read
//! the frames the compositor already presented, instead of
//! re-compositing the scene on the CPU (which structurally
//! cannot see dmabuf content: those pixels only ever exist
//! inside the GPU).
//!
//! Every output presents into one persistent DRM dumb BO —
//! CPU-mappable by construction, and the exact memory the CRTC
//! scans. This module carries the per-output map address,
//! shared between the backend outputs (writers) and the
//! compositor's screencopy path (reader). Both sides run on
//! the single event-loop thread, so the mutex never contends;
//! it exists only because the type crosses an Arc boundary.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// One output's scanout memory layout, as shared with capture
/// consumers.
pub struct ScanoutEntry {
    /// CPU map base address of the scanout BO, usize-cast —
    /// raw pointers are not Send, and every access happens on
    /// the event-loop thread anyway.
    pub map: usize,
    /// BO pitch in bytes — scanout rows are NOT tightly packed.
    pub pitch: u32,
    /// Output pixel size.
    pub w: i32,
    pub h: i32,
    /// True while a client's own dmabuf owns the CRTC (direct
    /// scanout) — the composited scanout BO is stale then and
    /// capture must fall back to the CPU composite.
    pub direct: bool,
}

/// The shared table, keyed by connector name ("DP-3", ...).
pub type ScanoutShare = Arc<Mutex<HashMap<String, ScanoutEntry>>>;

/// A fresh, empty share — main() hands clones to the compositor
/// state and every backend output.
pub fn new_share() -> ScanoutShare {
    Arc::new(Mutex::new(HashMap::new()))
}

/// Read an output-local rect out of the scanout BO — returns
/// tightly packed XRGB8888 rows (w*4 stride). None when the
/// output has no live scanout share, no scanout BO yet, or a
/// client direct-scanout buffer owns the CRTC (composited
/// content stale — caller falls back to the CPU composite).
///
/// The scanout memory is stable between presents: the CPU copy
/// only writes inside damage clips, so the read below can at
/// worst tear across a present landing mid-read — the same
/// guarantee every production compositor's capture gives.
pub fn read(
    share: &ScanoutShare,
    output: &str,
    lx: i32,
    ly: i32,
    w: i32,
    h: i32,
) -> Option<Vec<u8>> {
    let entry = {
        let table = share.lock().unwrap();
        // Clone the few fields needed — the lock must not be
        // held across the pixel copy.
        table.get(output).map(|e| (e.map, e.pitch, e.w, e.h, e.direct))
    }?;
    let (base, pitch, ow, oh, direct) = entry;
    if direct || base == 0 {
        return None;
    }
    // Clip the requested rect into the output bounds — a
    // capture region hanging off the edge reads nothing
    // outside the BO.
    let x0 = lx.max(0);
    let y0 = ly.max(0);
    let x1 = (lx + w).min(ow);
    let y1 = (ly + h).min(oh);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let cw = (x1 - x0) as usize;
    let ch = (y1 - y0) as usize;
    let mut out = vec![0u8; cw * 4 * ch];
    let pitch = pitch as usize;
    for row in 0..ch {
        let src = unsafe { (base as *const u8).add((y0 as usize + row) * pitch + x0 as usize * 4) };
        let dst = &mut out[row * cw * 4..(row + 1) * cw * 4];
        unsafe {
            std::ptr::copy_nonoverlapping(src, dst.as_mut_ptr(), cw * 4);
        }
    }
    // The clipped copy is smaller than requested when the rect
    // overhangs — callers size their buffer by the request, so
    // pad black rows/columns around the captured area.
    if cw * 4 == (w as usize) * 4 && ch == h as usize {
        return Some(out);
    }
    let mut full = vec![0u8; (w * 4 * h) as usize];
    let dx = (x0 - lx) as usize;
    let dy = (y0 - ly) as usize;
    for row in 0..ch {
        let dst_off = ((dy + row) * w as usize + dx) * 4;
        let src_off = row * cw * 4;
        full[dst_off..dst_off + cw * 4].copy_from_slice(&out[src_off..src_off + cw * 4]);
    }
    Some(full)
}
