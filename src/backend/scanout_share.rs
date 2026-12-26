// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Scanout-share bookkeeping — the write side of the capture
//! bridge. The output registers its scanout BO map once the
//! buffer exists, and keeps the direct-scanout flag current as
//! client-buffer scanout takes/releases the CRTC.

use drm::buffer::Buffer as _;

use super::render::Output;

/// Register the output's scanout memory in the share — called
/// once the scanout memory exists. With the direct-drain ring
/// live the registered mapping is the front slot (the one the
/// CRTC scans, or slot 0 before the first flip); `present_direct`
/// repoints it on every later flip. On the copy fallback it is
/// the single persistent dumb BO. Replaces any stale entry
/// (mode change rebuilt the buffers).
pub(crate) fn register(out: &Output) {
    let Some(share) = &out.scanout_share else {
        return;
    };
    let (map, pitch) = if !out.scanout_ring.is_empty() {
        let idx = out.scanout_scanning.unwrap_or(0).min(out.scanout_ring.len() - 1);
        let bo = &out.scanout_ring[idx];
        if bo.map_ptr.is_null() {
            return;
        }
        (bo.map_ptr as usize, bo.pitch as u32)
    } else {
        let Some(db) = &out.dumb else {
            return;
        };
        if out.map_ptr.is_null() {
            return;
        }
        (out.map_ptr as usize, db.pitch())
    };
    let entry = crate::scanout::ScanoutEntry {
        map,
        pitch,
        w: out.mode.size().0 as i32,
        h: out.mode.size().1 as i32,
        direct: out.direct_buf.is_some(),
    };
    share.lock().unwrap().insert(out.name.clone(), entry);
}

/// Direct scanout took or released the CRTC — capture must know
/// the composited scanout BO is stale while a client buffer
/// scans.
pub(crate) fn note_direct(out: &Output) {
    let Some(share) = &out.scanout_share else {
        return;
    };
    if let Some(entry) = share.lock().unwrap().get_mut(&out.name) {
        entry.direct = out.direct_buf.is_some();
    }
}

/// The scanout buffer is going away (mode change, teardown) —
/// drop the entry so capture never reads freed memory. The next
/// successful scanout build re-registers.
pub(crate) fn drop_entry(out: &Output) {
    let Some(share) = &out.scanout_share else {
        return;
    };
    share.lock().unwrap().remove(&out.name);
}
