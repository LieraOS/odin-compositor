// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Spatial scene generation — maps the window list into world
//! space and emits draw items for the renderer, plus the slot
//! table the pointer projection picks against.
//!
//! Placement model ("the street"): toplevels alternate left /
//! right along a central axis the camera flies down — the
//! frontmost window stands nearest. Each billboard faces the
//! street centre; xdg popups hug their parent plane. The floor
//! is a line grid — the spatial wallpaper — and the sky is the
//! clear colour. Units are surface pixels; world +Y is up.

use super::math::*;
use super::props::{self, PropSlot};
use crate::compositor::CompState;
use std::collections::HashMap;
use wayland_server::protocol::wl_surface;
use wayland_server::Resource as _;

/// One drawable spatial item. `mvp` maps the unit quad
/// (0,0)-(1,1) into clip space; `tint` is premultiplied —
/// (a,a,a,a) for surfaces (wp_alpha_modifier parity), the
/// colour itself for solids, which sample a 1×1 white texture.
pub struct SpatialItem {
    /// Textured surface billboard (`Some`) or untextured solid
    /// grid quad (`None`). The renderer uploads surface pixels
    /// through the same cache path as 2D draws.
    pub surf: Option<wl_surface::WlSurface>,
    pub mvp: Mat4,
    pub tint: [f32; 4],
}

/// A placeable surface slot — model + inverse for the ray
/// pick, keyed so pick reuses exactly the transform the draw
/// used.
pub struct Slot {
    pub surf: wl_surface::WlSurface,
    pub model: Mat4,
    pub model_inv: Mat4,
    /// Surface buffer size — the local quad spans 0..1, so the
    /// pick needs the pixel extent for surface-local coords.
    pub size: (i32, i32),
}

/// One assembled frame — painter-ordered items (far → near),
/// the pick slots, and the camera matrices.
pub struct SpatialScene {
    pub items: Vec<SpatialItem>,
    /// Surface id → index into `items` — the renderer looks a
    /// 2D-scene surface up here to draw it spatially.
    pub by_surf: HashMap<wayland_server::backend::ObjectId, usize>,
    pub slots: Vec<Slot>,
    /// Prop faces the pointer pick can hit — ids ride along so
    /// activation reports WHICH prop was clicked.
    pub prop_slots: Vec<PropSlot>,
    pub pv_inv: Mat4,
    pub eye: Vec3,
    /// Sky clear colour — the CPU rasterizer needs it inline
    /// (the GPU path pulls it straight from `state.spatial`).
    pub sky: [f32; 4],
}

/// Child-plane matrix for a surface of (cw,ch) at parent-local
/// (rx,ry) surface px, nudged `eps` toward the viewer — shared
/// by xdg popups and subsurfaces riding a billboard.
fn child_on_plane(
    model: &Mat4,
    rx: f32,
    ry: f32,
    cw: f32,
    ch: f32,
    bw: f32,
    bh: f32,
    eps: f32,
) -> Mat4 {
    mul(
        model,
        &mul(
            &translate(rx / bw, ry / bh, -eps),
            &scale(cw / bw, ch / bh, 1.0),
        ),
    )
}

/// Billboard model matrix for a surface of size (w,h) standing
/// on the floor at lateral `x`, depth `z`, yawed `face` to look
/// at the street: unit quad origin at the top-left, v downward.
fn billboard(x: f32, base_y: f32, z: f32, face: f32, w: f32, h: f32) -> Mat4 {
    // Top edge at base_y+h; local v=0 is the texture's top row
    // so the Y scale is negative (v grows downward in world).
    mul(
        &mul(&translate(x, base_y + h, z), &rot_y(face)),
        &scale(w, -h, 1.0),
    )
}

/// Build the scene for one spatial output. `w_px`,`h_px` is the
/// output's pixel size for the aspect ratio; the camera +
/// street params come from `state.spatial`.
pub fn build(state: &CompState, w_px: f32, h_px: f32, out_name: &str) -> SpatialScene {
    let sp = &state.spatial;
    let proj = perspective(sp.fov, (w_px / h_px.max(1.0)).max(0.01), 1.0, 60000.0);
    let view = view(sp.eye, sp.yaw, sp.pitch);
    let pv = mul(&proj, &view);
    // pv⁻¹ = v⁻¹·p⁻¹ — analytic inverses only: the far/near
    // ratio makes numeric inversion too imprecise for picking.
    let pv_inv = mul(&view_inv(sp.eye, sp.yaw, sp.pitch), &persp_inv(&proj));

    // Floor grid — lines down the street axis plus cross lines,
    // out far enough that the horizon reads as depth. The unit
    // quad lives in XY — rot_x 90° lays local v onto world +z.
    let reach = 30_000.0f32;
    let step = sp.grid_step;
    let lw = 2.0f32; // line width in world units
    let mut items: Vec<SpatialItem> = Vec::new();
    let flat = rot_x(std::f32::consts::FRAC_PI_2);
    let solid = |m: Mat4, items: &mut Vec<SpatialItem>| {
        items.push(SpatialItem {
            surf: None,
            mvp: mul(&pv, &m),
            tint: sp.grid_rgba,
        });
    };
    let mut z = -reach;
    while z <= reach {
        // Cross-street line at depth z — a thin quad on y=0.
        solid(
            mul(
                &mul(&translate(-reach, 0.0, z - lw * 0.5), &flat),
                &scale(reach * 2.0, lw, 1.0),
            ),
            &mut items,
        );
        z += step;
    }
    let mut x = -reach;
    while x <= reach {
        // Line parallel to the street axis at lateral x.
        solid(
            mul(
                &mul(&translate(x - lw * 0.5, 0.0, -reach), &flat),
                &scale(lw, reach * 2.0, 1.0),
            ),
            &mut items,
        );
        x += step;
    }

    // Props — the provider-pushed city objects (directory
    // towers, slabs). Pure geometry; painter sort interleaves
    // them with billboards by depth like everything else.
    let mut prop_slots = Vec::new();
    for (id, p) in &sp.props {
        props::emit(id, p, &pv, &mut items, &mut prop_slots);
    }

    // Billboards — topmost window nearest the camera, rows
    // alternate street sides. `order` is back→front stacking,
    // so rev() walks front→back = near→far.
    let mut slots = Vec::new();
    let mut by_surf = HashMap::new();
    let mut i = 0usize;
    for surf in state.order.iter().rev() {
        let Some(sd) = surf.data::<crate::compositor::SurfaceData>() else {
            continue;
        };
        if sd.minimized.load(std::sync::atomic::Ordering::SeqCst) || !state.ws_visible(surf) {
            continue;
        }
        // Per-output city: a window belongs to the scene of the
        // output it is homed on — never into every spatial
        // output at once. Same membership rule the 2D path uses:
        // workspace match plus geometry intersection. Without
        // this filter a browser on the floating monitor floated
        // between this monitor's towers.
        if !state.surf_shown_on(surf, out_name) {
            continue;
        }
        let (bw, bh) = state.surf_size(sd);
        if bw <= 0 || bh <= 0 {
            continue;
        }
        let side = (i % 2) as f32 * 2.0 - 1.0; // 0 → left, 1 → right
        let row = (i / 2) as f32;
        let x = side * sp.street_width;
        let z = -row * sp.row_spacing;
        // Face the street centre — the left row looks right
        // (+X), the right row looks left (−X): rot_y ±90°.
        let face = if side < 0.0 {
            std::f32::consts::FRAC_PI_2
        } else {
            -std::f32::consts::FRAC_PI_2
        };
        let model = billboard(x, 0.0, z, face, bw as f32, bh as f32);
        let alpha = sd.alpha.lock().unwrap().unwrap_or(1.0) as f32;
        let model_inv = invert(&model).unwrap_or_else(identity);
        by_surf.insert(surf.id(), items.len());
        items.push(SpatialItem {
            surf: Some(surf.clone()),
            mvp: mul(&pv, &model),
            tint: [alpha, alpha, alpha, alpha],
        });
        // The tower body — built from the face's own transform,
        // never from assumptions: the billboard's true world
        // corners come out of its model matrix, the body slides
        // off along the face normal pointing away from the
        // street centre. Flush by construction.
        {
            let pt = |lx: f32, ly: f32| {
                let w4 = mul_v4(&model, [lx, ly, 0.0, 1.0]);
                [w4[0], w4[1], w4[2]]
            };
            let c00 = pt(0.0, 0.0);
            let c10 = pt(1.0, 0.0);
            let c01 = pt(0.0, 1.0);
            let c11 = pt(1.0, 1.0);
            let e_lat = [c10[0] - c00[0], c10[1] - c00[1], c10[2] - c00[2]];
            let e_ver = [c01[0] - c00[0], c01[1] - c00[1], c01[2] - c00[2]];
            let w = (e_lat[0] * e_lat[0] + e_lat[1] * e_lat[1] + e_lat[2] * e_lat[2]).sqrt();
            let h = (e_ver[0] * e_ver[0] + e_ver[1] * e_ver[1] + e_ver[2] * e_ver[2]).sqrt();
            // Face normal from the cross product — direction
            // ambiguous, resolved by the street: the body must
            // grow away from the centre line x=0.
            let n = [
                e_lat[1] * e_ver[2] - e_lat[2] * e_ver[1],
                e_lat[2] * e_ver[0] - e_lat[0] * e_ver[2],
                e_lat[0] * e_ver[1] - e_lat[1] * e_ver[0],
            ];
            let nl = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt().max(1e-6);
            let mut off = [
                n[0] / nl * (w * 0.18).clamp(120.0, 480.0),
                n[1] / nl * (w * 0.18).clamp(120.0, 480.0),
                n[2] / nl * (w * 0.18).clamp(120.0, 480.0),
            ];
            // Away from the street centre: the offset's x must
            // carry the window's own side sign.
            if off[0] * side < 0.0 {
                off = [-off[0], -off[1], -off[2]];
            }
            let b00 = [c00[0] + off[0], c00[1] + off[1], c00[2] + off[2]];
            let b10 = [c10[0] + off[0], c10[1] + off[1], c10[2] + off[2]];
            let b01 = [c01[0] + off[0], c01[1] + off[1], c01[2] + off[2]];
            let b11 = [c11[0] + off[0], c11[1] + off[1], c11[2] + off[2]];
            let tint_body = [0.015, 0.07, 0.16, 0.22];
            let tint_edge = [0.20, 0.65, 0.95, 0.85];
            let qf = super::props::quad_from;
            let neg = |v: [f32; 3]| [-v[0], -v[1], -v[2]];
            // Back face plus the four connecting skins — the
            // front is the live texture itself.
            let shells = [
                qf(b00, e_lat, e_ver),
                qf(c00, off, e_ver),
                qf(c10, off, e_ver),
                qf(c01, e_lat, off),
                qf(c00, e_lat, off),
            ];
            let _ = neg;
            for m in shells {
                items.push(SpatialItem {
                    surf: None,
                    mvp: mul(&pv, &m),
                    tint: tint_body,
                });
            }
            // The uprights — what the eye reads as a tower
            // from across the city.
            let lw = (w.min(h) * 0.012).clamp(3.0, 12.0);
            for corner in [c00, c10, b00, b10] {
                let top = [corner[0] + e_ver[0], corner[1] + e_ver[1], corner[2] + e_ver[2]];
                for m in super::props::wire(corner, top, lw) {
                    items.push(SpatialItem {
                        surf: None,
                        mvp: mul(&pv, &m),
                        tint: tint_edge,
                    });
                }
            }
        }
        slots.push(Slot {
            surf: surf.clone(),
            model,
            model_inv,
            size: (bw, bh),
        });
        // xdg popups hug the parent plane — same orientation,
        // offset along the parent's local axes, nudged toward
        // the viewer so they never z-fight the window.
        for p in state
            .popups
            .iter()
            .filter(|p| p.surf.is_alive() && p.parent.id() == surf.id())
        {
            let Some(psd) = p.surf.data::<crate::compositor::SurfaceData>() else {
                continue;
            };
            let (pw, ph) = state.surf_size(psd);
            if pw <= 0 || ph <= 0 {
                continue;
            }
            // Parent-local anchor: rel.x/rel.y are surface px —
            // in unit space that's rel/(w,h); the popup quad is
            // pw/w × ph/h of the parent's extent, −ε in z.
            let m = child_on_plane(
                &model,
                p.rel.0 as f32,
                p.rel.1 as f32,
                pw as f32,
                ph as f32,
                bw as f32,
                bh as f32,
                0.002,
            );
            let m_inv = invert(&m).unwrap_or_else(identity);
            by_surf.insert(p.surf.id(), items.len());
            items.push(SpatialItem {
                surf: Some(p.surf.clone()),
                mvp: mul(&pv, &m),
                tint: [1.0, 1.0, 1.0, 1.0],
            });
            slots.push(Slot {
                surf: p.surf.clone(),
                model: m,
                model_inv: m_inv,
                size: (pw, ph),
            });
        }
        // Subsurfaces ride the billboard like popups — mpv OSDs
        // and GTK shadows must not float at stale 2D coords.
        // sub_pos+offset is parent-surface-relative; nested subs
        // accumulate their own offset on top.
        let mut subs: Vec<(wl_surface::WlSurface, f32, f32, f32)> = Vec::new();
        collect_subs(surf, 0.0, 0.0, 1, &mut subs);
        for (cs, rx, ry, eps) in subs {
            let Some(csd) = cs.data::<crate::compositor::SurfaceData>() else {
                continue;
            };
            let (cw, ch) = state.surf_size(csd);
            if cw <= 0 || ch <= 0 {
                continue;
            }
            let m = child_on_plane(
                &model, rx, ry, cw as f32, ch as f32, bw as f32, bh as f32, eps,
            );
            let m_inv = invert(&m).unwrap_or_else(identity);
            by_surf.insert(cs.id(), items.len());
            items.push(SpatialItem {
                surf: Some(cs.clone()),
                mvp: mul(&pv, &m),
                tint: [1.0, 1.0, 1.0, 1.0],
            });
            slots.push(Slot {
                surf: cs,
                model: m,
                model_inv: m_inv,
                size: (cw, ch),
            });
        }
        i += 1;
    }

    // Painter's order — far items first (clip w == view −z, so
    // larger w = farther) so nearer billboards overdraw; no
    // depth attachment exists on the shared pipeline.
    // Both grids and billboards went into `items` in insertion
    // order; sort by the quad centre's clip w.
    let mut order_idx: Vec<usize> = (0..items.len()).collect();
    order_idx.sort_by(|&a, &b| {
        let wa = mul_v4(&items[a].mvp, [0.5, 0.5, 0.0, 1.0])[3];
        let wb = mul_v4(&items[b].mvp, [0.5, 0.5, 0.0, 1.0])[3];
        wb.partial_cmp(&wa).unwrap_or(std::cmp::Ordering::Equal)
    });
    let items: Vec<SpatialItem> = order_idx
        .into_iter()
        .map(|i| {
            // Move-out via replacement with a cheap stub — items
            // hold WlSurface clones (not Copy).
            std::mem::replace(
                &mut items[i],
                SpatialItem {
                    surf: None,
                    mvp: identity(),
                    tint: [0.0; 4],
                },
            )
        })
        .collect();
    // Re-key the surf→item map for the new order.
    let mut by_surf2 = HashMap::with_capacity(by_surf.len());
    for (idx, it) in items.iter().enumerate() {
        if let Some(s) = it.surf.as_ref() {
            by_surf2.insert(s.id(), idx);
        }
    }
    SpatialScene {
        items,
        by_surf: by_surf2,
        slots,
        prop_slots,
        pv_inv,
        eye: sp.eye,
        sky: sp.sky_rgba,
    }
}

/// Recursively collect a surface's subsurface stack — (child,
/// rel_x, rel_y, eps) in root-surface pixels plus a depth
/// epsilon preserving stack order. Mirrors `push_with_subs`:
/// children before the Root marker go BEHIND the billboard
/// plane (negative eps — the painter sort draws them earlier),
/// children after it ride in front.
fn collect_subs(
    parent: &wl_surface::WlSurface,
    px: f32,
    py: f32,
    depth: u32,
    out: &mut Vec<(wl_surface::WlSurface, f32, f32, f32)>,
) {
    let Some(psd) = parent.data::<crate::compositor::SurfaceData>() else {
        return;
    };
    let mut seen_root = false;
    for entry in psd.sub_stack.lock().unwrap().iter() {
        match entry {
            crate::compositor::SubItem::Root => seen_root = true,
            crate::compositor::SubItem::Child(c) => {
                let Some(csd) = c.data::<crate::compositor::SurfaceData>() else {
                    continue;
                };
                if !csd.mapped.load(std::sync::atomic::Ordering::SeqCst) {
                    continue;
                }
                let (ox, oy) = *csd.sub_pos.lock().unwrap();
                let (sx, sy) = *csd.offset.lock().unwrap();
                let (rx, ry) = (px + (ox + sx) as f32, py + (oy + sy) as f32);
                let eps = if seen_root {
                    0.002 + depth as f32 * 0.0005
                } else {
                    -0.001 - depth as f32 * 0.0005
                };
                out.push((c.clone(), rx, ry, eps));
                collect_subs(c, rx, ry, depth + 1, out);
            }
        }
    }
}

/// The sky clear colour — the spatial scene replaces the 2D
/// clear entirely.
pub fn sky(state: &CompState) -> [f32; 4] {
    state.spatial.sky_rgba
}
