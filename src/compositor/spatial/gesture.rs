// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Spatial touch gestures — two fingers on a spatial output fly
//! the camera. Pinch distance dollies along the view axis; the
//! midpoint's drag orbits yaw/pitch with world-follow semantics
//! (the scene tracks the fingers, like dragging a photo).
//!
//! Arming rule: the first finger on a spatial output runs the
//! normal touch path (billboard taps reach clients through the
//! ray pick). A SECOND finger landing on a spatial output arms
//! the gesture — every live client touch cancels, and the slot
//! pair owns the camera until a driving finger lifts. Extra
//! fingers during a gesture are swallowed, never delivered.

use crate::compositor::CompState;
use wayland_server::Resource;

/// Pointer orbit — a left press landing on EMPTY scene space
/// (no billboard, no HUD layer under the pointer) arms a
/// compositor grab: motion orbits the camera with world-follow
/// semantics, the release disarms. Billboard clicks keep the
/// normal window path untouched.
pub(crate) const BTN_LEFT: u32 = 0x110;

/// The right button — inside the city it belongs to the camera,
/// never to a desktop menu.
pub(crate) const BTN_RIGHT: u32 = 0x111;

impl CompState {
    /// Left press on empty space — claims the button for the
    /// orbit grab, swallowing the press (nobody else owns it).
    /// "Empty" means no billboard and no interactive chrome —
    /// the desktop backdrop layer is scene space too, or no
    /// orbit would ever arm where the wallpaper covers.
    pub(crate) fn spatial_orbit_press(&mut self, button: u32, x: f64, y: f64) -> bool {
        if button != BTN_LEFT || self.spatial.orbit {
            return false;
        }
        if !self.spatial_at(x, y) || !self.scene_space_at(x, y) {
            return false;
        }
        self.spatial.orbit = true;
        true
    }

    /// Is the pointer position "empty scene space" — no
    /// billboard, panel or menu under it? The desktop backdrop
    /// layer counts as scene space: it covers the whole output,
    /// so treating it as client-owned would make sky and floor
    /// unreachable for camera input everywhere.
    fn scene_space_at(&self, x: f64, y: f64) -> bool {
        use crate::compositor::layer::LayerKind;
        match self.hit(x, y) {
            None => true,
            Some((surf, _, _)) => self.layers.iter().any(|l| {
                l.surf.id() == surf.id()
                    && matches!(l.kind, LayerKind::Bottom | LayerKind::Background)
            }),
        }
    }

    /// Left press on a pushed scene prop — activates it: the
    /// compositor emits PropActivated on the settings bus and
    /// swallows the press. Props are compositor-owned scene
    /// objects, not clients — nobody else may see the click.
    /// Runs before the orbit arm: a prop hit is activation,
    /// never camera grab.
    pub(crate) fn spatial_prop_press(&mut self, button: u32, x: f64, y: f64) -> bool {
        if button != BTN_LEFT || !self.spatial_at(x, y) {
            return false;
        }
        let Some(o) = self.spatial_output_at(x, y) else {
            return false;
        };
        let (w, h) = (o.mode.0 as f32, o.mode.1 as f32);
        match super::pick::nearest(self, w, h, x - o.x as f64, y - o.y as f64, &o.name.clone()) {
            Some(super::pick::Nearest::Prop(id)) => {
                if let Some(bus) = &self.settings_bus {
                    bus.prop_activated(&id);
                }
                tracing::info!(prop = %id, "scene prop activated");
                // What a tower click MEANS is city business that
                // lives inside the city — facade reading and the
                // descent arrive with phases 3/5. Never the old
                // answer of flinging a file manager onto some
                // other monitor: whatever activation does happens
                // in here, so the click is the bus signal only
                // until the city grows its content.
                true
            }
            _ => false,
        }
    }

    /// The left release ending an orbit is swallowed — the
    /// client never saw the press either.
    pub(crate) fn spatial_orbit_release(&mut self, button: u32) -> bool {
        if button != BTN_LEFT || !self.spatial.orbit {
            return false;
        }
        self.spatial.orbit = false;
        true
    }

    /// Orbit motion — pointer deltas become yaw/pitch exactly
    /// like the touch gesture's midpoint drag. Runs until the
    /// release no matter where the pointer roams.
    pub(crate) fn spatial_orbit_motion(&mut self, dx: f64, dy: f64) -> bool {
        if !self.spatial.orbit {
            return false;
        }
        let rate = self.spatial.orbit_speed as f64;
        let sp = &mut self.spatial;
        // World-follow: dragging right moves the scene right,
        // which is the camera looking left.
        sp.yaw -= (dx * rate) as f32;
        sp.pitch = (sp.pitch + (dy * rate) as f32).clamp(-1.45, 1.45);
        self.damage_everything();
        true
    }

    /// Right press on empty scene space — claims the button for
    /// the swipe-flight grab, swallowing the press. This IS the
    /// city's right-button law: held on empty space the camera
    /// owns the gesture, so the desktop context menu can never
    /// appear inside the city — there is nothing to dismiss it
    /// for. Right presses on buildings fall through to the
    /// normal path untouched.
    pub(crate) fn spatial_fly_press(&mut self, button: u32, x: f64, y: f64) -> bool {
        if button != BTN_RIGHT || self.spatial.fly {
            return false;
        }
        if !self.spatial_at(x, y) || !self.scene_space_at(x, y) {
            return false;
        }
        self.spatial.fly = true;
        true
    }

    /// The right release ending a swipe-flight is swallowed —
    /// the client never saw the press either.
    pub(crate) fn spatial_fly_release(&mut self, button: u32) -> bool {
        if button != BTN_RIGHT || !self.spatial.fly {
            return false;
        }
        self.spatial.fly = false;
        true
    }

    /// Swipe-flight motion — world-follow semantics like a map
    /// grab: pulling downward draws the scene toward you, which
    /// flies the camera forward along the view direction;
    /// horizontal drags strafe. Runs until the release no
    /// matter where the pointer roams.
    pub(crate) fn spatial_fly_motion(&mut self, dx: f64, dy: f64) -> bool {
        if !self.spatial.fly {
            return false;
        }
        let rate = self.spatial.swipe_speed as f64;
        let sp = &mut self.spatial;
        let (sy, cy) = sp.yaw.sin_cos();
        let (spc, cpc) = sp.pitch.sin_cos();
        // Forward is the full view direction — flight goes where
        // you look; strafing stays horizontal so a level drag
        // never digs into the floor.
        let fwd = [sy * cpc, spc, -cy * cpc];
        let right = [cy, 0.0, sy];
        for a in 0..3 {
            let delta = (fwd[a] as f64 * dy - right[a] as f64 * dx) * rate;
            sp.eye[a] += delta as f32;
        }
        // Never sink through the floor — same law the drive
        // keys obey.
        sp.eye[1] = sp.eye[1].max(80.0);
        self.damage_everything();
        true
    }

    /// Scroll on empty scene space — vertical flies the view
    /// axis, horizontal strafes. The hit chain decides who owns
    /// the pointer position: a billboard, panel or menu keeps
    /// client scroll like always, while the desktop backdrop
    /// layer and bare sky/floor are scene space — the camera
    /// owns them. The pointer focus itself is NOT the gate: it
    /// stays on the backdrop over empty space, which would
    /// swallow every wheel tick.
    pub(crate) fn spatial_nav_scroll(&mut self, axis: u32, value: f64) -> bool {
        if value == 0.0 {
            return false;
        }
        let (x, y) = self.ptr_pos;
        if !self.spatial_at(x, y) || !self.scene_space_at(x, y) {
            return false;
        }
        let speed = self.spatial.scroll_speed as f64;
        let sp = &mut self.spatial;
        let (sy, cy) = sp.yaw.sin_cos();
        let (spy, cpy) = sp.pitch.sin_cos();
        let d = (value * speed) as f32;
        if axis == 0 {
            // wl_pointer axis sign: wheel UP (the physical
            // "zoom in" direction) reports NEGATIVE values —
            // forward flight negates, horizontal strafe keeps
            // the physical wheel direction as-is.
            let d = -d;
            let fwd = [sy * cpy, spy, -cy * cpy];
            for a in 0..3 {
                sp.eye[a] += fwd[a] * d;
            }
        } else {
            // Horizontal scroll strafes — view-right stays
            // horizontal regardless of pitch.
            let right = [cy, 0.0, sy];
            for a in 0..3 {
                sp.eye[a] += right[a] * d;
            }
        }
        sp.eye[1] = sp.eye[1].max(80.0);
        self.damage_everything();
        true
    }
}

impl CompState {
    /// Try to arm the camera gesture for a finger landing on a
    /// spatial output. Returns true when the slot was claimed —
    /// the caller must skip the normal touch path then.
    pub(crate) fn spatial_gesture_arm(&mut self, slot: i32, gx: f64, gy: f64) -> bool {
        if !self.spatial_at(gx, gy) {
            return false;
        }
        // A running gesture swallows every further finger —
        // the two driving slots keep ownership until one lifts.
        if self.spatial.gesture.is_some() {
            return true;
        }
        // The partner is the live touch point whose last position
        // also sits on a spatial output — a finger on the 2D
        // output never pairs into a camera gesture.
        let partner = self
            .touch_pts
            .iter()
            .find(|(_, pt)| self.spatial_at(pt.gx, pt.gy))
            .map(|(&s, pt)| (s, pt.gx, pt.gy));
        let Some((a, ax, ay)) = partner else {
            return false;
        };
        // Client grabs release — the gesture owns the slots now.
        self.touch_cancel();
        self.spatial.gesture = Some(super::Gesture {
            a,
            b: slot,
            pa: (ax, ay),
            pb: (gx, gy),
        });
        true
    }

    /// Finger moved inside a running gesture — update the slot's
    /// tracked position and integrate the camera delta. Returns
    /// true when the slot belongs to the gesture (every slot does
    /// once one runs — extra fingers just don't move the camera).
    pub(crate) fn spatial_gesture_motion(&mut self, slot: i32, gx: f64, gy: f64) -> bool {
        let Some(g) = &mut self.spatial.gesture else {
            return false;
        };
        let (prev_a, prev_b) = (g.pa, g.pb);
        match slot {
            s if s == g.a => g.pa = (gx, gy),
            s if s == g.b => g.pb = (gx, gy),
            _ => return true,
        }
        let (na, nb) = (g.pa, g.pb);
        // Midpoint delta — both fingers contribute half each, so
        // a single moving finger still orbits at half rate.
        let dmx = (na.0 + nb.0 - prev_a.0 - prev_b.0) * 0.5;
        let dmy = (na.1 + nb.1 - prev_a.1 - prev_b.1) * 0.5;
        // Pinch delta — spreading fingers flies into the scene.
        let d_prev = (prev_a.0 - prev_b.0).hypot(prev_a.1 - prev_b.1);
        let d_now = (na.0 - nb.0).hypot(na.1 - nb.1);
        let pinch = d_now - d_prev;
        if dmx.abs() < 0.01 && dmy.abs() < 0.01 && pinch.abs() < 0.01 {
            return true;
        }
        let sp = &mut self.spatial;
        // World-follow orbit: dragging right moves the scene
        // right, which is the camera looking left.
        let orbit = sp.orbit_speed as f64;
        let dolly_speed = sp.pinch_speed as f64;
        sp.yaw -= (dmx * orbit) as f32;
        sp.pitch = (sp.pitch + (dmy * orbit) as f32).clamp(-1.45, 1.45);
        let (sy, cy) = sp.yaw.sin_cos();
        let (spy, cpy) = sp.pitch.sin_cos();
        let fwd = [sy * cpy, spy, -cy * cpy];
        let dolly = (pinch * dolly_speed) as f32;
        for a in 0..3 {
            sp.eye[a] += fwd[a] * dolly;
        }
        sp.eye[1] = sp.eye[1].max(80.0);
        self.damage_everything();
        true
    }

    /// A driving finger lifting ends the gesture — the other
    /// finger's later `up` finds no client point and exits
    /// quietly; the next `down` starts a fresh sequence.
    /// Returns true while a gesture owned the slot set.
    pub(crate) fn spatial_gesture_release(&mut self, slot: i32) -> bool {
        let Some(g) = &self.spatial.gesture else {
            return false;
        };
        if g.a == slot || g.b == slot {
            self.spatial.gesture = None;
        }
        true
    }
}
