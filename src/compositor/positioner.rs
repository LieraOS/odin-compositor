// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! xdg-positioner — popup placement math. The client fills a
//! Positioner before get_popup; at popup creation the inputs are
//! snapshotted (PosSpec) and resolved to a parent-relative offset,
//! with the constraint_adjustment bits (flip/slide) applied
//! against the parent output's usable rect. Pure functions only —
//! no compositor state — so the solver is unit-testable.

use wayland_protocols::xdg::shell::server::xdg_positioner;

/// Positioner state — the client fills this before get_popup;
/// at popup creation we resolve it to a parent-relative offset.
/// Anchor/Gravity have no Default impl upstream, hence manual.
pub(crate) struct Positioner {
    pub size: std::sync::Mutex<(i32, i32)>,
    pub anchor_rect: std::sync::Mutex<(i32, i32, i32, i32)>,
    pub anchor: std::sync::Mutex<xdg_positioner::Anchor>,
    pub gravity: std::sync::Mutex<xdg_positioner::Gravity>,
    pub offset: std::sync::Mutex<(i32, i32)>,
    /// Constraint-adjustment bits — what to do when the raw
    /// anchor+gravity placement crosses the usable output rect.
    pub adjustment: std::sync::Mutex<xdg_positioner::ConstraintAdjustment>,
}

impl Default for Positioner {
    fn default() -> Self {
        Self {
            size: Default::default(),
            anchor_rect: Default::default(),
            anchor: std::sync::Mutex::new(xdg_positioner::Anchor::None),
            gravity: std::sync::Mutex::new(xdg_positioner::Gravity::None),
            offset: Default::default(),
            adjustment: std::sync::Mutex::new(xdg_positioner::ConstraintAdjustment::empty()),
        }
    }
}

/// Copy snapshot of a positioner's inputs — the Popup carries it
/// so a later reparent (zwlr_layer_surface.get_popup claims the
/// popup after xdg creation resolved it against the placeholder
/// parent) can re-solve the placement against the REAL parent
/// geometry and constraints.
#[derive(Clone, Copy)]
pub(crate) struct PosSpec {
    pub size: (i32, i32),
    pub anchor_rect: (i32, i32, i32, i32),
    pub anchor: xdg_positioner::Anchor,
    pub gravity: xdg_positioner::Gravity,
    pub offset: (i32, i32),
    pub adjustment: xdg_positioner::ConstraintAdjustment,
}

impl Positioner {
    /// Snapshot the positioner inputs for later re-solve.
    pub(crate) fn spec(&self) -> PosSpec {
        PosSpec {
            size: *self.size.lock().unwrap(),
            anchor_rect: *self.anchor_rect.lock().unwrap(),
            anchor: *self.anchor.lock().unwrap(),
            gravity: *self.gravity.lock().unwrap(),
            offset: *self.offset.lock().unwrap(),
            adjustment: *self.adjustment.lock().unwrap(),
        }
    }
}

/// Anchor semantics (xdg-shell): the anchor edge/point of the
/// anchor_rect is where the popup's gravity-opposite edge lands.
/// Pure — the constraint solver retries flipped variants without
/// touching the mutexed positioner state.
fn geometry(spec: PosSpec, parent_size: (i32, i32)) -> (i32, i32) {
    let (w, h) = spec.size;
    let (rx, ry, rw, rh) = spec.anchor_rect;
    // Default anchor rect: the whole parent surface.
    let (rx, ry, rw, rh) = if rw == 0 && rh == 0 {
        (0, 0, parent_size.0, parent_size.1)
    } else {
        (rx, ry, rw, rh)
    };
    let anchor = spec.anchor;
    use xdg_positioner::Anchor as A;
    // Point on the anchor rect the popup attaches to.
    let (ax, ay) = match anchor {
        A::Top | A::TopLeft | A::TopRight => (anchor_x(anchor, rx, rw), ry),
        A::Bottom | A::BottomLeft | A::BottomRight => (anchor_x(anchor, rx, rw), ry + rh),
        A::Left | A::Right => (anchor_x(anchor, rx, rw), ry + rh / 2),
        _ => (rx + rw / 2, ry + rh / 2),
    };
    let (ox, oy) = spec.offset;
    let gravity = spec.gravity;
    use xdg_positioner::Gravity as G;
    // Which corner of the popup sits on the anchor point —
    // gravity pulls the popup away from it.
    let (px, py) = match gravity {
        G::Bottom | G::BottomLeft | G::BottomRight => (ax - gravity_dx(gravity, w), ay),
        G::Top | G::TopLeft | G::TopRight => (ax - gravity_dx(gravity, w), ay - h),
        G::Left | G::Right => (ax - gravity_dx(gravity, w), ay - h / 2),
        _ => (ax - w / 2, ay - h / 2),
    };
    (px + ox, py + oy)
}

/// Full placement — raw anchor+gravity geometry, then the
/// constraint_adjustment bits against the parent output's usable
/// rect (in global space; `parent_pos` is the parent's global
/// origin):
///
/// - **Flip\*/FlipY** mirrors anchor and gravity on that axis —
///   a menu anchored below a bottom-edge button opens upward
///   instead. Only taken when the flipped rect fits the usable
///   rect; otherwise the raw placement stands and slide runs.
/// - **SlideX/SlideY** shifts the popup back inside the usable
///   rect along that axis, keeping its geometry.
/// - **Resize\*** bits are accepted and stored but not acted on
///   — no known toolkit depends on popup resizing.
///
/// Returns the parent-relative offset post-solve and the size.
pub(crate) fn resolve_constrained(
    spec: PosSpec,
    parent_size: (i32, i32),
    parent_pos: (i32, i32),
    usable: (i32, i32, u32, u32),
) -> ((i32, i32), (i32, i32)) {
    use xdg_positioner::ConstraintAdjustment as CA;
    let (ux, uy, uw, uh) = (usable.0, usable.1, usable.2 as i32, usable.3 as i32);
    let (w, h) = spec.size;
    let (mut rx, mut ry) = geometry(spec, parent_size);
    // --- X axis: flip first (spec order), slide as the fallback.
    let crosses_x = parent_pos.0 + rx < ux || parent_pos.0 + rx + w > ux + uw;
    if crosses_x && spec.adjustment.contains(CA::FlipX) {
        let mut f = spec;
        f.anchor = flip_anchor_x(spec.anchor);
        f.gravity = flip_gravity_x(spec.gravity);
        let (fx, fy) = geometry(f, parent_size);
        let gx = parent_pos.0 + fx;
        if gx >= ux && gx + w <= ux + uw {
            (rx, ry) = (fx, fy);
        }
    }
    if crosses_x && spec.adjustment.contains(CA::SlideX) {
        // Clamp the global x into [ux, ux+uw-w] by shifting rel.
        let gx = parent_pos.0 + rx;
        if gx < ux {
            rx += ux - gx;
        }
        let over = parent_pos.0 + rx + w - (ux + uw);
        if over > 0 {
            rx -= over;
        }
    }
    // --- Y axis: same pair, vertical (the classic menu case —
    // a start menu or context menu near the screen bottom
    // flips upward).
    let crosses_y = parent_pos.1 + ry < uy || parent_pos.1 + ry + h > uy + uh;
    if crosses_y && spec.adjustment.contains(CA::FlipY) {
        let mut f = spec;
        f.anchor = flip_anchor_y(spec.anchor);
        f.gravity = flip_gravity_y(spec.gravity);
        let (fx, fy) = geometry(f, parent_size);
        let gy = parent_pos.1 + fy;
        if gy >= uy && gy + h <= uy + uh {
            (rx, ry) = (fx, fy);
        }
    }
    if crosses_y && spec.adjustment.contains(CA::SlideY) {
        let gy = parent_pos.1 + ry;
        if gy < uy {
            ry += uy - gy;
        }
        let over = parent_pos.1 + ry + h - (uy + uh);
        if over > 0 {
            ry -= over;
        }
    }
    ((rx, ry), (w, h))
}

/// Mirror the anchor horizontally — the anchor edge/point moves
/// to the opposite side of the anchor rect on the x axis.
fn flip_anchor_x(a: xdg_positioner::Anchor) -> xdg_positioner::Anchor {
    use xdg_positioner::Anchor as A;
    match a {
        A::Left => A::Right,
        A::Right => A::Left,
        A::TopLeft => A::TopRight,
        A::TopRight => A::TopLeft,
        A::BottomLeft => A::BottomRight,
        A::BottomRight => A::BottomLeft,
        other => other,
    }
}

/// Mirror the anchor vertically.
fn flip_anchor_y(a: xdg_positioner::Anchor) -> xdg_positioner::Anchor {
    use xdg_positioner::Anchor as A;
    match a {
        A::Top => A::Bottom,
        A::Bottom => A::Top,
        A::TopLeft => A::BottomLeft,
        A::TopRight => A::BottomRight,
        A::BottomLeft => A::TopLeft,
        A::BottomRight => A::TopRight,
        other => other,
    }
}

/// Mirror gravity horizontally — the popup now grows away from
/// the opposite edge.
fn flip_gravity_x(g: xdg_positioner::Gravity) -> xdg_positioner::Gravity {
    use xdg_positioner::Gravity as G;
    match g {
        G::Left => G::Right,
        G::Right => G::Left,
        G::TopLeft => G::TopRight,
        G::TopRight => G::TopLeft,
        G::BottomLeft => G::BottomRight,
        G::BottomRight => G::BottomLeft,
        other => other,
    }
}

/// Mirror gravity vertically.
fn flip_gravity_y(g: xdg_positioner::Gravity) -> xdg_positioner::Gravity {
    use xdg_positioner::Gravity as G;
    match g {
        G::Top => G::Bottom,
        G::Bottom => G::Top,
        G::TopLeft => G::BottomLeft,
        G::TopRight => G::BottomRight,
        G::BottomLeft => G::TopLeft,
        G::BottomRight => G::TopRight,
        other => other,
    }
}

fn anchor_x(a: xdg_positioner::Anchor, rx: i32, rw: i32) -> i32 {
    use xdg_positioner::Anchor as A;
    match a {
        A::TopLeft | A::BottomLeft | A::Left => rx,
        A::TopRight | A::BottomRight | A::Right => rx + rw,
        _ => rx + rw / 2,
    }
}

/// Horizontal displacement of the popup's left edge relative to
/// the anchor point. The spec: "the child surface will be placed
/// TOWARDS the specified gravity" — right-gravity grows the popup
/// rightward off the anchor point (left edge ON it, dx=0),
/// left-gravity grows it leftward (right edge on it, dx=w). An
/// inversion here mirrors every menu across its anchor — GTK
/// menus land exactly their own width left of where they belong.
fn gravity_dx(g: xdg_positioner::Gravity, w: i32) -> i32 {
    use xdg_positioner::Gravity as G;
    match g {
        G::TopLeft | G::BottomLeft | G::Left => w,
        G::TopRight | G::BottomRight | G::Right => 0,
        _ => w / 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wayland_protocols::xdg::shell::server::xdg_positioner::{
        Anchor, ConstraintAdjustment as CA, Gravity,
    };

    /// Builder shortcut — most fields default to the common
    /// "menu drops below its button" case; tests override what
    /// they exercise.
    fn spec() -> PosSpec {
        PosSpec {
            size: (200, 300),
            anchor_rect: (10, 10, 100, 30),
            anchor: Anchor::Bottom,
            gravity: Gravity::Bottom,
            offset: (0, 0),
            adjustment: CA::empty(),
        }
    }

    #[test]
    fn raw_placement_below_anchor() {
        // anchor=Bottom picks the bottom edge of the anchor rect
        // (y = 10+30 = 40), gravity=Bottom grows the popup down.
        let (rel, size) = resolve_constrained(spec(), (400, 400), (0, 0), (0, 0, 1920, 1080));
        assert_eq!(rel.1, 40, "popup top sits on the rect's bottom edge");
        assert_eq!(
            rel.0,
            10 + 100 / 2 - 200 / 2,
            "centered horizontally on the anchor"
        );
        assert_eq!(size, (200, 300));
    }

    #[test]
    fn zero_anchor_rect_defaults_to_parent() {
        let mut s = spec();
        s.anchor_rect = (0, 0, 0, 0);
        let (rel, _) = resolve_constrained(s, (400, 400), (0, 0), (0, 0, 1920, 1080));
        assert_eq!(rel.1, 400, "bottom edge of the full parent");
    }

    #[test]
    fn flip_y_when_crossing_bottom_edge() {
        // Parent sits at the screen bottom: raw placement lands
        // the popup mostly off-screen; FlipY must mirror anchor
        // and gravity — the menu opens upward above the rect.
        let mut s = spec();
        s.adjustment = CA::FlipY;
        // parent global pos y=800; usable height 1080 — raw popup
        // spans 840..1140, crossing 1080.
        let (rel, _) = resolve_constrained(s, (400, 400), (0, 800), (0, 0, 1920, 1080));
        // flipped: anchor=Top of rect (y=10), gravity=Top → popup
        // bottom at the anchor point → rel.y = 10 - 300 = -290.
        assert_eq!(rel.1, 10 - 300, "menu flipped upward above the anchor rect");
    }

    #[test]
    fn no_flip_without_the_bit() {
        // Same crossing geometry but no FlipY bit — the raw
        // off-screen placement must survive unchanged.
        let (rel, _) = resolve_constrained(spec(), (400, 400), (0, 800), (0, 0, 1920, 1080));
        assert_eq!(rel.1, 40, "no adjustment bits, no correction");
    }

    #[test]
    fn slide_x_back_inside_right_edge() {
        let mut s = spec();
        s.adjustment = CA::SlideX;
        // Parent at x=1800: raw popup global x = 1800+10+50-100=1760,
        // width 200 → ends at 1960 > 1920 → must slide 40px left.
        let (rel, _) = resolve_constrained(s, (400, 400), (1800, 0), (0, 0, 1920, 1080));
        assert_eq!(
            1800 + rel.0 + 200,
            1920,
            "popup right edge clamped to the usable edge"
        );
    }

    #[test]
    fn flip_preferred_over_slide_when_both_set() {
        let mut s = spec();
        s.adjustment = CA::FlipY | CA::SlideY;
        let (rel, _) = resolve_constrained(s, (400, 400), (0, 800), (0, 0, 1920, 1080));
        // Flip ran first and the flipped rect fits (10-300 →
        // global 510..810 inside 0..1080) → no slide after it.
        assert_eq!(rel.1, -290);
    }

    #[test]
    fn corner_anchor_edges() {
        let mut s = spec();
        s.anchor = Anchor::BottomRight;
        s.gravity = Gravity::BottomRight;
        let (rel, _) = resolve_constrained(s, (400, 400), (0, 0), (0, 0, 1920, 1080));
        // anchor point = right edge x=110, bottom y=40;
        // gravity BottomRight: the popup is placed TOWARDS
        // bottom-right (spec) — its top-LEFT corner sits on the
        // point → x = 110, y = 40.
        assert_eq!(rel, (110, 40));
    }

    #[test]
    fn gravity_bottom_left_grows_leftward() {
        // The mirrored corner: bottom_left gravity places the
        // popup towards bottom-left — its top-RIGHT corner on
        // the anchor point.
        let mut s = spec();
        s.anchor = Anchor::BottomLeft;
        s.gravity = Gravity::BottomLeft;
        let (rel, _) = resolve_constrained(s, (400, 400), (0, 0), (0, 0, 1920, 1080));
        // anchor point = left edge x=10, bottom y=40;
        // popup grows leftward → x = 10 - 200 = -190.
        assert_eq!(rel, (-190, 40));
    }
}
