// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Opaque-region coverage — the pure state machine behind the
//! direct-scanout opaqueness proof. No protocol, no IO: a list
//! of opaque rectangles either covers a target area completely
//! or it does not. The scanout candidacy consumes exactly this
//! answer, because a raw scanout bypasses compositing — any
//! pixel the opaque region fails to cover would reach the CRTC
//! unblended, where a translucent pixel scans out black on
//! screen. That mechanism produced the black-output bug, and
//! this module is the regression net pinned against it.

use super::shm::rect_subtract;

/// Does the union of `rects` cover the whole target area
/// `(0, 0, w, h)`? Exact answer, computed by subtracting every
/// opaque rect from the remaining area — whatever survives is
/// uncovered. Surface-local coordinates; with no buffer scaling
/// implemented (scale is always 1) and the scanout candidacy
/// requiring an identity viewport, surface-local IS buffer
/// pixels. Non-positive target dimensions answer false: an
/// empty surface is never a scanout candidate, and conservative
/// is the safe direction.
pub fn opaque_covers(rects: &[(i32, i32, i32, i32)], w: i32, h: i32) -> bool {
    if w <= 0 || h <= 0 {
        return false;
    }
    let mut remaining = vec![(0, 0, w, h)];
    for &(rx, ry, rw, rh) in rects {
        // Zero/negative-area opaque rects are meaningless — the
        // region builder already drops them (spec: a no-op), the
        // skip here keeps the math sound for hand-built state.
        if rw <= 0 || rh <= 0 {
            continue;
        }
        let mut next = Vec::new();
        for &(ax, ay, aw, ah) in &remaining {
            next.extend(rect_subtract(ax, ay, aw, ah, rx, ry, rw, rh));
        }
        remaining = next;
        if remaining.is_empty() {
            return true;
        }
    }
    remaining.is_empty()
}

#[cfg(test)]
mod tests {
    use super::opaque_covers;

    /// THE scanout invariant: a fullscreen translucent shell
    /// overlay (no meaningful opaque region) must never qualify
    /// — its transparent pixels scan out black and occlude the
    /// whole desktop. This is the regression the black-output
    /// investigation proved on live hardware.
    #[test]
    fn translucent_overlay_never_covers() {
        // No opaque region at all.
        assert!(!opaque_covers(&[], 1920, 1200));
        // An opaque region covering only the visible menu rect
        // of a fullscreen transparent overlay — the rest stays
        // translucent and must reject the whole surface.
        assert!(!opaque_covers(&[(400, 300, 600, 400)], 1920, 1200));
    }

    #[test]
    fn single_full_rect_covers() {
        assert!(opaque_covers(&[(0, 0, 1920, 1200)], 1920, 1200));
    }

    #[test]
    fn tiling_rects_cover() {
        // Two halves exactly tiling the target.
        assert!(opaque_covers(
            &[(0, 0, 960, 1200), (960, 0, 960, 1200)],
            1920,
            1200
        ));
        // Four quadrants.
        assert!(opaque_covers(
            &[
                (0, 0, 960, 600),
                (960, 0, 960, 600),
                (0, 600, 960, 600),
                (960, 600, 960, 600),
            ],
            1920,
            1200
        ));
    }

    #[test]
    fn overlapping_rects_cover() {
        // Heavy overlap must not confuse the subtraction.
        assert!(opaque_covers(
            &[(0, 0, 1920, 1200), (100, 100, 500, 500), (0, 0, 1920, 600)],
            1920,
            1200
        ));
    }

    #[test]
    fn hole_anywhere_rejects() {
        // One missing pixel row anywhere in the target.
        assert!(!opaque_covers(
            &[(0, 0, 1920, 600), (0, 601, 1920, 599)],
            1920,
            1200
        ));
        // Missing corner pixel column.
        assert!(!opaque_covers(&[(1, 0, 1919, 1200)], 1920, 1200));
    }

    #[test]
    fn oversized_rects_cover() {
        // Clients may report regions extending beyond the
        // surface — subtraction clips them fine.
        assert!(opaque_covers(&[(-100, -100, 2200, 1400)], 1920, 1200));
    }

    #[test]
    fn degenerate_input_rejects() {
        // Zero/negative-area opaque rects contribute nothing.
        assert!(!opaque_covers(&[(0, 0, 0, 1200), (0, 0, 1920, -5)], 1920, 1200));
        // Non-positive targets are never covered.
        assert!(!opaque_covers(&[(0, 0, 100, 100)], 0, 1200));
        assert!(!opaque_covers(&[(0, 0, 100, 100)], 1920, -1));
    }
}
