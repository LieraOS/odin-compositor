// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Spatial hit-testing — unprojects the 2D pointer through the
//! camera into a world ray and intersects the billboard slots,
//! nearest first. The winner reports surface-local pixel
//! coordinates exactly like the 2D hit path, so pointer enter/
//! motion/buttons and `hit_window` downstream stay unchanged.

use super::math::*;
use super::scene::{build, SpatialScene};
use crate::compositor::CompState;
use wayland_server::protocol::wl_surface;
use wayland_server::Resource as _;

/// Which surface the spatial ray hits on this output —
/// `(surface, local_x, local_y)` in surface pixels, or None
/// when the ray meets only the floor grid.
///
/// `px,py` is the pointer position in output-local pixels.
/// `w,h` is the output's pixel size.
///
/// The scene is rebuilt per call — slots change with the window
/// set anyway, and hit calls happen at pointer-motion rate
/// (bounded by flush_motion per frame), not per raw event.
pub fn at(
    state: &CompState,
    w_px: f32,
    h_px: f32,
    px: f64,
    py: f64,
    out_name: &str,
) -> Option<(wl_surface::WlSurface, f64, f64)> {
    let scene: SpatialScene = build(state, w_px, h_px, out_name);
    // Screen → NDC: x right stays, y flips — the projection's
    // convention has ndc +1 at the screen's top edge.
    let nx = (px as f32 / w_px) * 2.0 - 1.0;
    let ny = 1.0 - (py as f32 / h_px) * 2.0;
    let (origin, dir) = ray(&scene.pv_inv, nx, ny, scene.eye);
    let mut best: Option<(f32, wl_surface::WlSurface, f32, f32)> = None;
    for slot in &scene.slots {
        // A surface can refuse input via its region or because
        // the compositor gates it (inhibitor, dead client) —
        // same contract as the 2D hit path.
        let Some(sd) = slot.surf.data::<crate::compositor::SurfaceData>() else {
            continue;
        };
        if !state.input_allowed(slot.surf.client().as_ref()) {
            continue;
        }
        let Some((dist, u, v)) = ray_unit_quad(origin, dir, &slot.model, &slot.model_inv) else {
            continue;
        };
        let lx = u * slot.size.0 as f32;
        let ly = v * slot.size.1 as f32;
        if !CompState::in_region(sd, lx as f64, ly as f64) {
            continue;
        }
        let better = best.as_ref().map(|(d, ..)| dist < *d).unwrap_or(true);
        if better {
            best = Some((dist, slot.surf.clone(), lx, ly));
        }
    }
    best.map(|(_, s, lx, ly)| (s, lx as f64, ly as f64))
}

/// What the ray meets nearest — a client surface or a pushed
/// scene prop. Occlusion is resolved by world distance, so a
/// tower standing in front of a billboard takes its clicks
/// and vice versa.
pub enum Nearest {
    /// A client surface is closest — client input owns the spot.
    Surf,
    /// Prop id — activation is reported over D-Bus.
    Prop(String),
}

/// Combined pick for the activation path — `at` serves client
/// input delivery and ignores props by design; this one ranks
/// props and surfaces together so a prop occluding a window
/// still gets its click.
pub fn nearest(state: &CompState, w_px: f32, h_px: f32, px: f64, py: f64, out_name: &str) -> Option<Nearest> {
    let scene: SpatialScene = build(state, w_px, h_px, out_name);
    let nx = (px as f32 / w_px) * 2.0 - 1.0;
    let ny = 1.0 - (py as f32 / h_px) * 2.0;
    let (origin, dir) = ray(&scene.pv_inv, nx, ny, scene.eye);
    let mut best_d = f32::INFINITY;
    let mut best: Option<Nearest> = None;
    for slot in &scene.slots {
        let Some(sd) = slot.surf.data::<crate::compositor::SurfaceData>() else {
            continue;
        };
        if !state.input_allowed(slot.surf.client().as_ref()) {
            continue;
        }
        let Some((dist, u, v)) = ray_unit_quad(origin, dir, &slot.model, &slot.model_inv) else {
            continue;
        };
        let lx = u * slot.size.0 as f32;
        let ly = v * slot.size.1 as f32;
        if !CompState::in_region(sd, lx as f64, ly as f64) {
            continue;
        }
        if dist < best_d {
            best_d = dist;
            best = Some(Nearest::Surf);
        }
    }
    for slot in &scene.prop_slots {
        let Some((dist, _, _)) = ray_unit_quad(origin, dir, &slot.model, &slot.model_inv) else {
            continue;
        };
        if dist < best_d {
            best_d = dist;
            best = Some(Nearest::Prop(slot.id.clone()));
        }
    }
    best
}
