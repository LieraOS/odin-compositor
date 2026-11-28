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
pub fn build(state: &CompState, w_px: f32, h_px: f32) -> SpatialScene {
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

/// Drive the camera from held keys — called once per tick;
/// `dt` seconds. Forward moves along the view direction,
/// left/right yaw the camera, PgUp/PgDn rise/sink. All speeds
/// are world units/sec and rad/sec — plain constants beat more
/// parameters here.
pub fn drive(state: &mut CompState, dt: f32) -> bool {
    let k = state.spatial.keys.0;
    if k == 0 || dt <= 0.0 {
        return false;
    }
    use super::spatial_keys as sk;
    let sp = &mut state.spatial;
    let (sy, cy) = sp.yaw.sin_cos();
    let (sp_, cp) = sp.pitch.sin_cos();
    let fwd = [sy * cp, sp_, -cy * cp];
    let speed = 1400.0f32;
    if k & sk::FWD != 0 {
        for a in 0..3 {
            sp.eye[a] += fwd[a] * speed * dt;
        }
    }
    if k & sk::BACK != 0 {
        for a in 0..3 {
            sp.eye[a] -= fwd[a] * speed * dt;
        }
    }
    let yaw_rate = 1.6f32;
    if k & sk::LEFT != 0 {
        sp.yaw -= yaw_rate * dt;
    }
    if k & sk::RIGHT != 0 {
        sp.yaw += yaw_rate * dt;
    }
    let lift = 900.0f32;
    if k & sk::UP != 0 {
        sp.eye[1] += lift * dt;
    }
    if k & sk::DOWN != 0 {
        // Never sink through the floor.
        sp.eye[1] = (sp.eye[1] - lift * dt).max(80.0);
    }
    true
}
