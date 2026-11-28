// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! 3D math for the spatial layout mode — the smallest honest
//! set: column-major 4×4 matrices (matching Vulkan clip-space
//! conventions), perspective projection, view transform, and
//! the ray math the pointer projection needs. No external
//! math crate — thirty lines of arithmetic beat a dependency.

/// Column-major 4×4 — `m[col*4 + row]`, the exact layout
/// Vulkan push constants expect.
pub type Mat4 = [f32; 16];
/// A point/vector in world space.
pub type Vec3 = [f32; 3];

/// Identity matrix.
pub fn identity() -> Mat4 {
    [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}

/// a · b — plain matrix product, column-major both sides.
pub fn mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut r = [0.0f32; 16];
    for c in 0..4 {
        for row in 0..4 {
            r[c * 4 + row] = (0..4).map(|k| a[k * 4 + row] * b[c * 4 + k]).sum();
        }
    }
    r
}

/// Translation.
pub fn translate(x: f32, y: f32, z: f32) -> Mat4 {
    let mut m = identity();
    m[12] = x;
    m[13] = y;
    m[14] = z;
    m
}

/// Uniform-free axis scales.
pub fn scale(x: f32, y: f32, z: f32) -> Mat4 {
    let mut m = identity();
    m[0] = x;
    m[5] = y;
    m[10] = z;
    m
}

/// Rotation about Y (yaw) — billboards turn to face the street.
pub fn rot_y(rad: f32) -> Mat4 {
    let (s, c) = rad.sin_cos();
    [
        c, 0.0, -s, 0.0, 0.0, 1.0, 0.0, 0.0, s, 0.0, c, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}

/// Rotation about X — lays unit quads into the floor plane
/// (90° maps local +Y onto world +Z).
pub fn rot_x(rad: f32) -> Mat4 {
    let (s, c) = rad.sin_cos();
    [
        1.0, 0.0, 0.0, 0.0, 0.0, c, s, 0.0, 0.0, -s, c, 0.0, 0.0, 0.0, 0.0, 1.0,
    ]
}

/// Perspective projection — the compositor's clip convention:
/// ndc +1 = screen TOP, depth 0..1. That is the GL-style
/// +y-up mapping the 2D quad path uses (`y0 = 1.0 - y/h*2`
/// lands the quad's top edge on +1), which is what this
/// pipeline presents — the CPU rasterizer and the pointer ray
/// apply the same convention at their pixel-mapping seams.
/// `fov_y` radians, `aspect` w/h.
pub fn perspective(fov_y: f32, aspect: f32, near: f32, far: f32) -> Mat4 {
    let t = 1.0 / (fov_y * 0.5).tan();
    let mut m = [0.0f32; 16];
    m[0] = t / aspect;
    m[5] = t; // +y up — world-up maps to ndc +1 = screen top
    m[10] = far / (near - far);
    m[11] = -1.0;
    m[14] = (far * near) / (near - far);
    m
}

/// View matrix from eye position + yaw/pitch — FPS-style:
/// yaw about world-Y then pitch about the yawed X.
/// forward = (sin(yaw)·cos(pitch), sin(pitch), -cos(yaw)·cos(pitch))
/// pointing toward -Z at yaw 0.
pub fn view(eye: Vec3, yaw: f32, pitch: f32) -> Mat4 {
    let (sy, cy) = yaw.sin_cos();
    let (sp, cp) = pitch.sin_cos();
    // Camera basis: fwd, right (fwd × up), true up.
    let fwd = [sy * cp, sp, -cy * cp];
    let right = [cy, 0.0, sy];
    let up = [
        fwd[1] * right[2] - fwd[2] * right[1],
        fwd[2] * right[0] - fwd[0] * right[2],
        fwd[0] * right[1] - fwd[1] * right[0],
    ];
    let up = [-up[0], -up[1], -up[2]];
    let mut m = identity();
    m[0] = right[0];
    m[4] = right[1];
    m[8] = right[2];
    m[1] = up[0];
    m[5] = up[1];
    m[9] = up[2];
    m[2] = -fwd[0];
    m[6] = -fwd[1];
    m[10] = -fwd[2];
    let rot_inv = m;
    mul(&rot_inv, &translate(-eye[0], -eye[1], -eye[2]))
}

/// Analytic inverse of `view` — the camera transform is rigid
/// (rotation · translate⁻¹), so its inverse is transpose-rotate
/// then translate back: view⁻¹ = T(eye) · Rᵀ. Numerically
/// exact where Gauss-Jordan loses f32 precision.
pub fn view_inv(eye: Vec3, yaw: f32, pitch: f32) -> Mat4 {
    let (sy, cy) = yaw.sin_cos();
    let (sp, cp) = pitch.sin_cos();
    let fwd = [sy * cp, sp, -cy * cp];
    let right = [cy, 0.0, sy];
    let up = [
        fwd[1] * right[2] - fwd[2] * right[1],
        fwd[2] * right[0] - fwd[0] * right[2],
        fwd[0] * right[1] - fwd[1] * right[0],
    ];
    let up = [-up[0], -up[1], -up[2]];
    // Rᵀ — the camera basis rows become columns.
    let mut r = identity();
    r[0] = right[0];
    r[1] = right[1];
    r[2] = right[2];
    r[4] = up[0];
    r[5] = up[1];
    r[6] = up[2];
    r[8] = -fwd[0];
    r[9] = -fwd[1];
    r[10] = -fwd[2];
    mul(&translate(eye[0], eye[1], eye[2]), &r)
}

/// Analytic inverse of `perspective` — the projection maps
/// (x,y,z,1) → (ax, by, cz+d, −z); solving back gives the
/// closed form below. Far/near ratios of ~60000 make the
/// numeric inverse unusable for ray picking; this is exact.
pub fn persp_inv(p: &Mat4) -> Mat4 {
    let (a, b, c, d) = (p[0], p[5], p[10], p[14]);
    let mut m = [0.0f32; 16];
    m[0] = 1.0 / a;
    m[5] = 1.0 / b;
    m[11] = 1.0 / d;
    m[14] = -1.0;
    m[15] = c / d;
    m
}

/// m · v — a point through the matrix, returning the
/// homogeneous result before w-division.
pub fn mul_v4(m: &Mat4, v: [f32; 4]) -> [f32; 4] {
    let mut r = [0.0f32; 4];
    for row in 0..4 {
        r[row] = (0..4).map(|k| m[k * 4 + row] * v[k]).sum();
    }
    r
}

/// Camera-space ray from a screen-space pointer position:
/// `nx`,`ny` in NDC (-1..1), the inverse projection unprojects
/// the near point; the direction is (point - eye).
pub fn ray(mvp_inv: &Mat4, nx: f32, ny: f32, eye: Vec3) -> (Vec3, Vec3) {
    let p = mul_v4(mvp_inv, [nx, ny, 0.0, 1.0]);
    let world = [p[0] / p[3], p[1] / p[3], p[2] / p[3]];
    let dir = [world[0] - eye[0], world[1] - eye[1], world[2] - eye[2]];
    let len = (dir[0] * dir[0] + dir[1] * dir[1] + dir[2] * dir[2]).sqrt();
    if len < 1e-9 {
        return (eye, [0.0, 0.0, -1.0]);
    }
    (eye, [dir[0] / len, dir[1] / len, dir[2] / len])
}

/// General 4×4 inverse — Gauss-Jordan with partial pivoting.
/// Returns None on singular matrices (degenerate projection).
pub fn invert(m: &Mat4) -> Option<Mat4> {
    let mut a = [[0.0f32; 8]; 4];
    for r in 0..4 {
        for c in 0..4 {
            a[r][c] = m[c * 4 + r];
        }
        a[r][4 + r] = 1.0;
    }
    for col in 0..4 {
        let mut best = col;
        for r in col + 1..4 {
            if a[r][col].abs() > a[best][col].abs() {
                best = r;
            }
        }
        if a[best][col].abs() < 1e-12 {
            return None;
        }
        a.swap(col, best);
        let d = a[col][col];
        for c in 0..8 {
            a[col][c] /= d;
        }
        for r in 0..4 {
            if r != col {
                let f = a[r][col];
                for c in 0..8 {
                    a[r][c] -= f * a[col][c];
                }
            }
        }
    }
    let mut out = [0.0f32; 16];
    for c in 0..4 {
        for r in 0..4 {
            out[c * 4 + r] = a[r][4 + c];
        }
    }
    Some(out)
}

/// Ray ↔ unit quad (0,0)-(1,1) lying in the XY plane at z=0,
/// facing +Z — the model-space probe every billboard answers.
/// Returns (world-space hit distance, local u, local v) —
/// model-space t is unusable for ranking under scaling, so the
/// hit point is pushed back through the model matrix.
pub fn ray_unit_quad(
    origin: Vec3,
    dir: Vec3,
    model: &Mat4,
    model_inv: &Mat4,
) -> Option<(f32, f32, f32)> {
    // Pull the ray into model space.
    let o = mul_v4(model_inv, [origin[0], origin[1], origin[2], 1.0]);
    let d4 = mul_v4(model_inv, [dir[0], dir[1], dir[2], 0.0]);
    if d4[2].abs() < 1e-9 {
        return None; // ray parallel to the quad plane
    }
    let t = -o[2] / d4[2];
    if t <= 0.0 {
        return None; // quad behind the eye
    }
    let u = o[0] + d4[0] * t;
    let v = o[1] + d4[1] * t;
    if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
        return None;
    }
    // World-space hit distance for nearest-first ranking.
    let w = mul_v4(model, [u, v, 0.0, 1.0]);
    let hit = [w[0] / w[3], w[1] / w[3], w[2] / w[3]];
    let dist = ((hit[0] - origin[0]).powi(2)
        + (hit[1] - origin[1]).powi(2)
        + (hit[2] - origin[2]).powi(2))
    .sqrt();
    Some((dist, u, v))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P·V must place the camera's eye at the clip origin and
    /// forward points in front of the near plane.
    #[test]
    fn view_places_eye_at_origin() {
        let eye = [10.0, 5.0, 20.0];
        let v = view(eye, 0.0, 0.0);
        let p = mul_v4(&v, [eye[0], eye[1], eye[2], 1.0]);
        assert!((p[0]).abs() < 1e-4 && (p[1]).abs() < 1e-4 && (p[2]).abs() < 1e-4);
        // A point straight ahead (−Z at yaw 0) lands behind the
        // eye in view space (camera looks down −Z).
        let q = mul_v4(&v, [eye[0], eye[1], eye[2] - 10.0, 1.0]);
        assert!(q[2] < -9.9, "fwd point must sit at view -Z, got {}", q[2]);
    }

    /// invert(m) ∘ m = identity on a well-conditioned matrix —
    /// billboard models (translate·rotate·scale) are what the
    /// general inverse actually solves for. Perspective is too
    /// ill-conditioned for f32 Gauss-Jordan; the pv inverse goes
    /// through `persp_inv`/`view_inv` instead, tested below.
    #[test]
    fn invert_roundtrips() {
        let m = mul(
            &mul(&translate(1500.0, 800.0, -3800.0), &rot_y(1.3)),
            &scale(940.0, -1170.0, 1.0),
        );
        let inv = invert(&m).expect("invertible");
        let id = mul(&inv, &m);
        for c in 0..4 {
            for r in 0..4 {
                let want = if c == r { 1.0 } else { 0.0 };
                assert!(
                    (id[c * 4 + r] - want).abs() < 1e-3,
                    "m[{}][{}] = {}",
                    c,
                    r,
                    id[c * 4 + r]
                );
            }
        }
    }

    /// (p·v)⁻¹ · (p·v) = identity via the analytic inverses —
    /// the ray pick's unprojection must stay exact even at the
    /// far/near ratios the scene uses (60000:1).
    #[test]
    fn pv_inv_roundtrips() {
        let p = perspective(60f32.to_radians(), 16.0 / 9.0, 1.0, 60000.0);
        let v = view([0.0, 300.0, 1500.0], 0.3, -0.2);
        let pv = mul(&p, &v);
        let pv_inv = mul(&view_inv([0.0, 300.0, 1500.0], 0.3, -0.2), &persp_inv(&p));
        let id = mul(&pv_inv, &pv);
        for c in 0..4 {
            for r in 0..4 {
                let want = if c == r { 1.0 } else { 0.0 };
                assert!(
                    (id[c * 4 + r] - want).abs() < 1e-3,
                    "m[{}][{}] = {}",
                    c,
                    r,
                    id[c * 4 + r]
                );
            }
        }
    }

    /// A quad facing the camera on the view axis answers a
    /// centered ray with t>0 and u,v inside 0..1.
    #[test]
    fn ray_hits_centered_quad() {
        // Quad 100×100 world units centered at (0,0,-500):
        // model = translate(-50,-50,-500)·scale(100,100,1)
        let model = mul(&translate(-50.0, -50.0, -500.0), &scale(100.0, 100.0, 1.0));
        let inv = invert(&model).unwrap();
        let hit = ray_unit_quad([0.0, 0.0, 0.0], [0.0, 0.0, -1.0], &model, &inv);
        let (t, u, v) = hit.expect("ray must hit");
        assert!((t - 500.0).abs() < 0.5 && (u - 0.5).abs() < 1e-4 && (v - 0.5).abs() < 1e-4);
        // Off-axis rays miss.
        assert!(ray_unit_quad([0.0, 0.0, 0.0], [0.9, 0.0, -1.0], &model, &inv).is_none());
    }
}
