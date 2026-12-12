// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! CPU spatial rasterizer — perspective-correct texture mapping
//! for the CPU backend and the nested backend, which both
//! composite per-pixel through `CompState::composite`.
//!
//! Each item's screen→local homography is `model_inv · pv_inv`
//! — the same transforms the Vulkan path pushes as constants,
//! computed through the analytic inverses so the far/near ratio
//! costs no precision. Rasterizing is a plain bbox scan: per
//! pixel, unproject to the quad's local (u,v); inside-range
//! pixels sample the surface or take the tint.

use super::math::*;
use super::scene::SpatialScene;
use crate::compositor::{BufInfo, SurfaceData};
use wayland_server::protocol::wl_surface;
use wayland_server::Resource;

/// A resolved surface source — raw buffer pixels plus the
/// viewporter crop, mirroring `draw_at` on the 2D path.
struct Src<'a> {
    ptr: *const u8,
    len: usize,
    stride: i32,
    /// Committed crop window in buffer pixels (vp.src or full).
    crop: (f64, f64, f64, f64),
    _pd: std::marker::PhantomData<&'a ()>,
}

/// Paint the whole spatial scene into `frame` (packed BGRA,
/// `fw`×`fh`, output-local) — sky fill first, then every item
/// in painter order. `clip` is the damage list in output-local
/// coords; `None` repaints everything.
pub(crate) fn paint(
    frame: &mut [u8],
    fw: u32,
    fh: u32,
    scene: &SpatialScene,
    clip: Option<&[(i32, i32, i32, i32)]>,
) {
    // Sky replaces the backdrop entirely — the wallpaper layer
    // never reaches a spatial output.
    let sky = scene.sky;
    fill(frame, fw, fh, 0, 0, fw as i32, fh as i32, premul(sky), clip);
    for item in &scene.items {
        // Projected screen bbox — a quad crossing the near
        // plane (any corner w<=0) is skipped wholesale; clipping
        // billboards against the eye is a later refinement, not
        // something a scanline hack should fake.
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        let mut behind = false;
        for (qx, qy) in [(0.0f32, 0.0f32), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            let p = mul_v4(&item.mvp, [qx, qy, 0.0, 1.0]);
            if p[3] <= 1e-6 {
                behind = true;
                break;
            }
            let sx = (p[0] / p[3] + 1.0) * 0.5 * fw as f32;
            // ndc +1 is screen TOP — pixel row 0.
            let sy = (1.0 - p[1] / p[3]) * 0.5 * fh as f32;
            x0 = x0.min(sx);
            y0 = y0.min(sy);
            x1 = x1.max(sx);
            y1 = y1.max(sy);
        }
        if behind {
            continue;
        }
        // Resolve the source once per item — a real buffer for
        // surfaces, a premultiplied solid for grid/trim quads.
        let src = item.surf.as_ref().and_then(resolve);
        if item.surf.is_some() && src.is_none() {
            continue;
        }
        raster(
            frame,
            fw,
            fh,
            &item.mvp,
            (x0, y0, x1, y1),
            src.as_ref(),
            &item.tint,
            clip,
        );
    }
}

/// Grab the committed pixel source for a surface billboard —
/// the same shm-map the 2D blit path reads, with the vp crop
/// folded in. Buffers without a CPU map (dmabuf-only) skip —
/// the CPU backend can't sample them either.
fn resolve(surf: &wl_surface::WlSurface) -> Option<Src<'static>> {
    let sd = surf.data::<SurfaceData>()?;
    let shown = sd.shown_buf.lock().unwrap();
    let bi = shown.as_ref()?.data::<BufInfo>()?;
    let map = bi.map.lock().unwrap();
    if map.ptr.is_null() || map.ptr as isize == -1 {
        return None;
    }
    let vp = *sd.vp.lock().unwrap();
    let crop = vp.src.unwrap_or((0.0, 0.0, bi.w as f64, bi.h as f64));
    Some(Src {
        ptr: unsafe { map.ptr.offset(bi.offset as isize) },
        len: map.len,
        stride: bi.stride.max(bi.w * 4),
        crop,
        _pd: std::marker::PhantomData,
    })
}

/// Scan the projected bbox — the unit quad lies on its own
/// z=0 plane, so `mvp`'s columns 0,1,3 form a 3×3 projective
/// map (u,v,1)→(X,Y,W); inverting it once gives the exact
/// screen→local homography every pixel resolves through.
/// Damage `clip` rects shrink the painted range exactly like
/// the 2D blits.
#[allow(clippy::too_many_arguments)]
fn raster(
    frame: &mut [u8],
    fw: u32,
    fh: u32,
    mvp: &Mat4,
    bbox: (f32, f32, f32, f32),
    src: Option<&Src>,
    tint: &[f32; 4],
    clip: Option<&[(i32, i32, i32, i32)]>,
) {
    let (fx0, fy0, fx1, fy1) = bbox;
    // Forward homography (u,v,1) → clip (X,Y,W) — column 2 is
    // dropped because the quad lives on local z=0. The inverse
    // maps (nx,ny,1) → (U,V,W) with u=U/W, v=V/W.
    let h = [
        [mvp[0], mvp[4], mvp[12]],
        [mvp[1], mvp[5], mvp[13]],
        [mvp[3], mvp[7], mvp[15]],
    ];
    let Some(hi) = inv3x3(&h) else {
        return;
    };
    // Whole-bbox damage intersection — same contract `intersects`
    // fulfills for rect blits: only damaged parts repaint.
    // Bbox → covered pixels: floor down, ceil up — a sub-pixel
    // quad (thin grid lines at distance) still owns the pixel
    // row it crosses; the per-pixel u,v test gates coverage.
    let rects: Vec<(i32, i32, i32, i32)> = match clip {
        Some(rs) => rs
            .iter()
            .filter_map(|&(rx, ry, rw, rh)| {
                let x = (fx0.floor() as i32).max(rx);
                let y = (fy0.floor() as i32).max(ry);
                let r = (fx1.ceil() as i32).min(rx + rw);
                let b = (fy1.ceil() as i32).min(ry + rh);
                (r > x && b > y).then_some((x, y, r - x, b - y))
            })
            .collect(),
        None => vec![(
            fx0.floor() as i32,
            fy0.floor() as i32,
            (fx1.ceil() - fx0.floor()) as i32,
            (fy1.ceil() - fy0.floor()) as i32,
        )],
    };
    let am = (tint[3].clamp(0.0, 1.0) * 255.0) as u32;
    for (rx, ry, rw, rh) in rects {
        let px0 = rx.max(0);
        let py0 = ry.max(0);
        let px1 = (rx + rw).min(fw as i32);
        let py1 = (ry + rh).min(fh as i32);
        for py in py0..py1 {
            // NDC y — pixel centers; +1 is the top row.
            let ny = 1.0 - ((py as f32 + 0.5) / fh as f32) * 2.0;
            for px in px0..px1 {
                let nx = ((px as f32 + 0.5) / fw as f32) * 2.0 - 1.0;
                // Coverage — unproject the pixel's four corners
                // into quad-local space; the pixel belongs to the
                // quad when the corner set's uv box meets the unit
                // square. Center sampling alone drops sub-pixel-
                // thin quads (grid lines) whose screen band never
                // contains a pixel center; a corner with w<=0
                // means the quad's plane runs behind the eye in
                // that direction — its vanishing side covers the
                // pixel by definition.
                let mut covered = false;
                let (mut umin, mut umax) = (f32::MAX, f32::MIN);
                let (mut vmin, mut vmax) = (f32::MAX, f32::MIN);
                for &(cx, cy) in &[(0.0f32, 0.0f32), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
                    let cx_n = ((px as f32 + cx) / fw as f32) * 2.0 - 1.0;
                    let cy_n = 1.0 - ((py as f32 + cy) / fh as f32) * 2.0;
                    let uw = hi[0][0] * cx_n + hi[0][1] * cy_n + hi[0][2];
                    let vw = hi[1][0] * cx_n + hi[1][1] * cy_n + hi[1][2];
                    let w = hi[2][0] * cx_n + hi[2][1] * cy_n + hi[2][2];
                    if w <= 0.0 {
                        covered = true;
                        break;
                    }
                    let (u, v) = (uw / w, vw / w);
                    umin = umin.min(u);
                    umax = umax.max(u);
                    vmin = vmin.min(v);
                    vmax = vmax.max(v);
                }
                if !covered {
                    covered = umin <= 1.0 && umax >= 0.0 && vmin <= 1.0 && vmax >= 0.0;
                }
                if !covered {
                    continue;
                }
                // Sample at the center's local (u,v), clamped onto
                // the quad — pixels the quad only clips take the
                // nearest edge texel.
                let uw = hi[0][0] * nx + hi[0][1] * ny + hi[0][2];
                let vw = hi[1][0] * nx + hi[1][1] * ny + hi[1][2];
                let w = hi[2][0] * nx + hi[2][1] * ny + hi[2][2];
                let (u, v) = if w > 0.0 {
                    (uw / w, vw / w)
                } else {
                    (0.5, 0.5)
                };
                let (u, v) = (u.clamp(0.0, 1.0), v.clamp(0.0, 1.0));
                let di = (py as usize * fw as usize + px as usize) * 4;
                match src {
                    Some(s) => {
                        // u,v → crop-window texel (vp.src already
                        // buffer-pixel space), nearest neighbor.
                        let (cx, cy, cw, ch) = s.crop;
                        let tx = (cx + u as f64 * cw) as i64;
                        let ty = (cy + v as f64 * ch) as i64;
                        let si = ty * s.stride as i64 + tx * 4;
                        if si < 0 || si as usize + 4 > s.len {
                            continue;
                        }
                        unsafe {
                            let sp = s.ptr.offset(si as isize);
                            let a = *sp.add(3) as u32 * am / 255;
                            blend(frame, di, *sp, *sp.add(1), *sp.add(2), a);
                        }
                    }
                    None => {
                        // Solid quad — tint is premultiplied; the
                        // unpremultiplied write factors alpha out.
                        let a = am;
                        blend(
                            frame,
                            di,
                            unpremul(tint[0], tint[3]),
                            unpremul(tint[1], tint[3]),
                            unpremul(tint[2], tint[3]),
                            a,
                        );
                    }
                }
            }
        }
    }
}

/// 3×3 inverse via the adjugate — the quad's projective map is
/// singular only for degenerate projections (edge-on quads).
/// inv[r][c] = cofactor(c, r) / det — cofactors transposed.
fn inv3x3(m: &[[f32; 3]; 3]) -> Option<[[f32; 3]; 3]> {
    let minor = |r: usize, c: usize| -> f32 {
        // Determinant of the 2×2 submatrix without row r, col c —
        // index order matters (cyclic pairs flip the sign).
        let rows = match r {
            0 => [1, 2],
            1 => [0, 2],
            _ => [0, 1],
        };
        let cols = match c {
            0 => [1, 2],
            1 => [0, 2],
            _ => [0, 1],
        };
        m[rows[0]][cols[0]] * m[rows[1]][cols[1]] - m[rows[0]][cols[1]] * m[rows[1]][cols[0]]
    };
    let cof = |r: usize, c: usize| {
        if (r + c) % 2 == 0 {
            minor(r, c)
        } else {
            -minor(r, c)
        }
    };
    let det = m[0][0] * cof(0, 0) + m[0][1] * cof(0, 1) + m[0][2] * cof(0, 2);
    if det.abs() < 1e-12 {
        return None;
    }
    let mut out = [[0.0f32; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            out[r][c] = cof(c, r) / det;
        }
    }
    Some(out)
}

/// Src-over blend identical to `blit`'s: alpha-weighted source
/// over the existing frame, output alpha pinned opaque.
fn blend(frame: &mut [u8], di: usize, r: u8, g: u8, b: u8, a: u32) {
    if a == 255 {
        frame[di..di + 4].copy_from_slice(&[b, g, r, 0xff]);
    } else if a > 0 {
        let inv = 255 - a;
        for (c, s) in [b, g, r].iter().enumerate() {
            frame[di + c] = ((*s as u32 * a + frame[di + c] as u32 * inv) / 255) as u8;
        }
        frame[di + 3] = 0xff;
    }
}

/// float rgba → premultiplied bytes for the fill path.
fn premul(c: [f32; 4]) -> [u8; 4] {
    let a = c[3].clamp(0.0, 1.0);
    [
        (c[2].clamp(0.0, 1.0) * 255.0) as u8,
        (c[1].clamp(0.0, 1.0) * 255.0) as u8,
        (c[0].clamp(0.0, 1.0) * 255.0) as u8,
        (a * 255.0) as u8,
    ]
}

/// Byte form of a premultiplied float channel — divide the
/// alpha back out so `blend` can re-apply it like source alpha.
fn unpremul(c: f32, a: f32) -> u8 {
    if a <= 1e-6 {
        return 0;
    }
    ((c / a).clamp(0.0, 1.0) * 255.0) as u8
}

/// Solid-rect fill honoring the damage clip — same semantics as
/// composite::fill_rect but with a premultiplied float color
/// blended src-over (the sky is opaque; grid lines could go
/// translucent without a second path).
fn fill(
    frame: &mut [u8],
    fw: u32,
    fh: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    rgba: [u8; 4],
    clip: Option<&[(i32, i32, i32, i32)]>,
) {
    let rects: Vec<(i32, i32, i32, i32)> = match clip {
        Some(rs) => rs
            .iter()
            .filter_map(|&(rx, ry, rw, rh)| {
                let cx = x.max(rx);
                let cy = y.max(ry);
                let r = (x + w).min(rx + rw);
                let b = (y + h).min(ry + rh);
                (r > cx && b > cy).then_some((cx, cy, r - cx, b - cy))
            })
            .collect(),
        None => vec![(x, y, w, h)],
    };
    let a = rgba[3] as u32;
    for (rx, ry, rw, rh) in rects {
        let x0 = rx.max(0);
        let y0 = ry.max(0);
        let x1 = (rx + rw).min(fw as i32);
        let y1 = (ry + rh).min(fh as i32);
        for row in y0..y1 {
            for px in x0..x1 {
                let di = (row as usize * fw as usize + px as usize) * 4;
                blend(frame, di, rgba[2], rgba[1], rgba[0], a);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::math::*;
    use super::super::scene::{SpatialItem, SpatialScene};
    use std::collections::HashMap;

    /// A solid quad placed dead center must paint pixels —
    /// catches unprojection/bbox regressions without a client.
    #[test]
    fn centered_solid_paints() {
        let eye = [0.0f32, 0.0, 500.0];
        let proj = perspective(62f32.to_radians(), 1.0, 1.0, 60000.0);
        let v = view(eye, 0.0, 0.0);
        let pv = mul(&proj, &v);
        let pv_inv = mul(&view_inv(eye, 0.0, 0.0), &persp_inv(&proj));
        // 100×100 quad at world origin facing the camera.
        let model = mul(&translate(-50.0, -50.0, 0.0), &scale(100.0, 100.0, 1.0));
        let scene = SpatialScene {
            items: vec![SpatialItem {
                surf: None,
                mvp: mul(&pv, &model),
                tint: [1.0, 1.0, 1.0, 1.0],
            }],
            by_surf: HashMap::new(),
            faces: HashMap::new(),
            slots: Vec::new(),
            prop_slots: Vec::new(),
            pv_inv,
            eye,
            sky: [0.0, 0.0, 0.0, 1.0],
        };
        let mut frame = vec![0u8; 64 * 64 * 4];
        super::paint(&mut frame, 64, 64, &scene, None);
        let center = &frame[(32 * 64 + 32) * 4..(32 * 64 + 32) * 4 + 4];
        assert_eq!(center, &[255, 255, 255, 255], "center px must paint");
    }
}
