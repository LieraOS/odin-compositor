// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later
//
//! Camera drive — integrates the held nav-key bits into eye/
//! yaw/pitch once per rendered frame. Split from scene.rs so
//! the scene generator stays under the file-size budget.

use crate::compositor::CompState;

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
