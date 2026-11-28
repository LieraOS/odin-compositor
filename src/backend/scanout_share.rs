// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Scanout-share bookkeeping — the write side of the capture
//! bridge. The output registers its scanout BO maps once they
//! exist, then keeps the entry current as flips rotate the
//! scanned parity and direct-scanout takes/releases the CRTC.

use drm::buffer::Buffer as _;

use super::render::Output;

/// Register the output's scanout memory in the share — called
/// once the three scanout BOs are built and rendering into
/// them is live. Replaces any stale entry (mode change rebuilt
/// the buffers).
pub(crate) fn register(out: &Output) {
    let Some(share) = &out.scanout_share else {
        return;
    };
    if out.scan_maps.len() != 3 || out.scan_dbs.len() != 3 {
        return;
    }
    let entry = crate::scanout::ScanoutEntry {
        maps: out.scan_maps.iter().map(|&p| p as usize).collect(),
        pitch: out.scan_dbs[0].pitch(),
        w: out.mode.size().0 as i32,
        h: out.mode.size().1 as i32,
        scanned: out.flipped_parity,
        direct: out.direct_buf.is_some(),
    };
    share.lock().unwrap().insert(out.name.clone(), entry);
}

/// The scanned parity changed — flips and modesets call this
/// right after updating `flipped_parity`.
pub(crate) fn note_scanned(out: &Output) {
    let Some(share) = &out.scanout_share else {
        return;
    };
    if let Some(entry) = share.lock().unwrap().get_mut(&out.name) {
        entry.scanned = out.flipped_parity;
    }
}

/// Direct scanout took or released the CRTC — capture must know
/// the composited parities are stale while a client buffer scans.
pub(crate) fn note_direct(out: &Output) {
    let Some(share) = &out.scanout_share else {
        return;
    };
    if let Some(entry) = share.lock().unwrap().get_mut(&out.name) {
        entry.direct = out.direct_buf.is_some();
    }
}

/// The scanout buffers are going away (mode change, teardown) —
/// drop the entry so capture never reads freed memory. The next
/// successful scanout build re-registers.
pub(crate) fn drop_entry(out: &Output) {
    let Some(share) = &out.scanout_share else {
        return;
    };
    share.lock().unwrap().remove(&out.name);
}
