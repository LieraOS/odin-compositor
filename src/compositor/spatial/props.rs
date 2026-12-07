// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later
//
//! Spatial props — pushed scene objects (the city). A prop is
//! pure geometry plus appearance: the compositor never asks
//! what it MEANS — a directory tower, a data slab, a dock —
//! that is the provider's world. Props draw as translucent
//! boxes with crossed wireframe edge ribbons,
//! pick by id, and report activation over D-Bus.
//!
//! Wire format: `SetSceneProp(id, {x,y,z,w,h,d,color,edge})`
//! pushes or replaces; `RemoveSceneProp(id)` clears. Anchor is
//! centre-x / base-y / centre-z; sizes are box extents.

use super::math::*;
use super::scene::SpatialItem;
use std::collections::HashMap;

/// A pushed scene object — geometry + appearance only.
#[derive(Clone)]
pub struct Prop {
    /// Box anchor: centre-x, base-y (floor level), centre-z.
    pub pos: Vec3,
    /// Box extents: width(x), height(y), depth(z).
    pub size: Vec3,
    /// Face tint — premultiplied, translucent.
    pub tint: [f32; 4],
    /// Wireframe edge tint — brighter than the faces.
    pub edge: [f32; 4],
}

/// One prop face the pointer pick can hit — the prop id rides
/// along so activation reports WHO was clicked, not where.
pub struct PropSlot {
    pub id: String,
    pub model: Mat4,
    pub model_inv: Mat4,
}

/// `#rrggbb` / `#rrggbbaa` → premultiplied floats — same wire
/// convention as `grid.color`/`scene.bg`.
fn parse_color(v: &str) -> Option<[f32; 4]> {
    let h = v.trim().trim_start_matches('#');
    let p = |i: usize| -> Option<f32> {
        Some(u8::from_str_radix(h.get(i..i + 2)?, 16).ok()? as f32 / 255.0)
    };
    match h.len() {
        6 => Some([p(0)?, p(2)?, p(4)?, 1.0]),
        8 => {
            let a = p(6)?;
            Some([p(0)? * a, p(2)? * a, p(4)? * a, a])
        }
        _ => None,
    }
}

/// Default edge glow — the face colour boosted toward a hot
/// wireframe line at high alpha.
fn brighten(t: [f32; 4]) -> [f32; 4] {
    let a = 0.9f32;
    [
        ((t[0] * 2.2 + 0.10) * a).min(1.0),
        ((t[1] * 2.2 + 0.10) * a).min(1.0),
        ((t[2] * 2.2 + 0.10) * a).min(1.0),
        a,
    ]
}

/// Field map → Prop. Numbers are parse-checked at the bus
/// boundary so a garbage field can never wedge the scene;
/// unknown keys pass through harmlessly (forward-compat).
pub fn parse(fields: &HashMap<String, String>) -> Result<Prop, String> {
    let num = |k: &str, d: f32| -> Result<f32, String> {
        match fields.get(k) {
            None => Ok(d),
            Some(v) => v
                .trim()
                .parse::<f32>()
                .map_err(|_| format!("prop field '{k}' is not a number: '{v}'")),
        }
    };
    let col = |k: &str, d: [f32; 4]| -> Result<[f32; 4], String> {
        match fields.get(k) {
            None => Ok(d),
            Some(v) => {
                parse_color(v).ok_or_else(|| format!("prop field '{k}' is not a colour: '{v}'"))
            }
        }
    };
    let tint = col("color", [0.12, 0.30, 0.55, 0.35])?;
    Ok(Prop {
        pos: [num("x", 0.0)?, num("y", 0.0)?, num("z", 0.0)?],
        size: [
            num("w", 2400.0)?.max(1.0),
            num("h", 5200.0)?.max(1.0),
            num("d", 1600.0)?.max(1.0),
        ],
        tint,
        edge: col("edge", brighten(tint))?,
    })
}

/// Unit quad mapped onto the world parallelogram
/// `o + u·ax + v·ay`. The z column carries cross(ax,ay) — a
/// zero column would make the matrix singular and break both
/// the pick's inverse and the painter sort's depth probe.
pub(crate) fn quad_from(o: Vec3, ax: Vec3, ay: Vec3) -> Mat4 {
    let zv = [
        ax[1] * ay[2] - ax[2] * ay[1],
        ax[2] * ay[0] - ax[0] * ay[2],
        ax[0] * ay[1] - ax[1] * ay[0],
    ];
    [
        ax[0], ax[1], ax[2], 0.0, ay[0], ay[1], ay[2], 0.0, zv[0], zv[1], zv[2], 0.0, o[0], o[1],
        o[2], 1.0,
    ]
}

/// One edge segment as two crossed thin quads — a single
/// ribbon vanishes seen edge-on; the crossed pair reads as a
/// glowing line from every yaw.
pub(crate) fn wire(a: Vec3, b: Vec3, lw: f32) -> [Mat4; 2] {
    let d = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    let (h, u) = (lw * 0.5, lw);
    if d[0].abs() > 0.5 {
        [
            quad_from([a[0], a[1] - h, a[2]], d, [0.0, u, 0.0]),
            quad_from([a[0], a[1], a[2] - h], d, [0.0, 0.0, u]),
        ]
    } else if d[1].abs() > 0.5 {
        [
            quad_from([a[0] - h, a[1], a[2]], [u, 0.0, 0.0], d),
            quad_from([a[0], a[1], a[2] - h], [0.0, 0.0, u], d),
        ]
    } else {
        [
            quad_from([a[0] - h, a[1], a[2]], [u, 0.0, 0.0], d),
            quad_from([a[0], a[1] - h, a[2]], [0.0, u, 0.0], d),
        ]
    }
}

/// Emit one prop's draw quads and pick slots. Five faces
/// (the bottom sits on the floor) plus twelve wire edges.
pub fn emit(
    id: &str,
    p: &Prop,
    pv: &Mat4,
    items: &mut Vec<SpatialItem>,
    slots: &mut Vec<PropSlot>,
) {
    let [cx, y0, cz] = p.pos;
    let (w, h, d) = (p.size[0], p.size[1], p.size[2]);
    let (x0, x1, z0, z1, y1) = (
        cx - w * 0.5,
        cx + w * 0.5,
        cz - d * 0.5,
        cz + d * 0.5,
        y0 + h,
    );
    // Wire width scales with the box — thin enough to read as a
    // line, thick enough to survive perspective shrink.
    let lw = (w.min(d) * 0.012).clamp(4.0, 36.0);
    let faces = [
        quad_from([x0, y1, z1], [w, 0.0, 0.0], [0.0, -h, 0.0]), // front (+z)
        quad_from([x0, y1, z0], [w, 0.0, 0.0], [0.0, -h, 0.0]), // back (−z)
        quad_from([x0, y1, z0], [0.0, 0.0, d], [0.0, -h, 0.0]), // left (−x)
        quad_from([x1, y1, z1], [0.0, 0.0, -d], [0.0, -h, 0.0]), // right (+x)
        quad_from([x0, y1, z0], [w, 0.0, 0.0], [0.0, 0.0, d]),  // top
    ];
    for m in faces {
        items.push(SpatialItem {
            surf: None,
            mvp: mul(pv, &m),
            tint: p.tint,
        });
        slots.push(PropSlot {
            id: id.to_string(),
            model_inv: invert(&m).unwrap_or_else(identity),
            model: m,
        });
    }
    // The twelve box edges: four verticals, top and bottom rims.
    let c = [
        [x0, y0, z0],
        [x1, y0, z0],
        [x0, y0, z1],
        [x1, y0, z1],
        [x0, y1, z0],
        [x1, y1, z0],
        [x0, y1, z1],
        [x1, y1, z1],
    ];
    let edges = [
        (c[0], c[4]),
        (c[1], c[5]),
        (c[2], c[6]),
        (c[3], c[7]), // verticals
        (c[4], c[5]),
        (c[6], c[7]),
        (c[4], c[6]),
        (c[5], c[7]), // top rim
        (c[0], c[1]),
        (c[2], c[3]),
        (c[0], c[2]),
        (c[1], c[3]), // bottom rim
    ];
    for (a, b) in edges {
        for m in wire(a, b, lw) {
            items.push(SpatialItem {
                surf: None,
                mvp: mul(pv, &m),
                tint: p.edge,
            });
        }
    }
}
