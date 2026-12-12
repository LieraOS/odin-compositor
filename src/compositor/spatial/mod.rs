// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! The spatial layout mode — the third `LayoutPolicy`. Real
//! clients stand as billboards along a street the camera flies
//! through — navigation as a place: data you can enter,
//! not a gimmick cube. Chrome — top/overlay layers, X11 menus, IME
//! popups, the cursor — stays on the 2D HUD plane so the
//! desktop keeps working while the scene flies.
//!
//! World convention: +Y up, the street runs down −Z, units are
//! surface pixels so client sizes translate 1:1 into space.
//! Every scene number is a `SetSpatialParam` key — the Ragnar
//! Settings editor owns the look; this file only ships defaults.

pub mod drive;
pub mod gesture;
pub mod math;
pub mod pick;
pub mod city;
pub mod props;
pub mod raster;
pub mod scene;

use std::collections::BTreeMap;
use wayland_server::Resource;

/// Live spatial state — one per CompState (all spatial outputs
/// share the same space; per-output cameras would fragment the
/// user's mental map — the parameter tree could grow
/// `camera.<output>` later without reshaping this).
pub struct SpatialState {
    /// Camera eye position (world units = px).
    pub eye: math::Vec3,
    /// Yaw about +Y — 0 faces down the street (−Z).
    pub yaw: f32,
    /// Pitch — positive looks up.
    pub pitch: f32,
    /// Vertical field of view (radians).
    pub fov: f32,
    /// Street geometry: lateral billboard offset and per-row
    /// depth step.
    pub street_width: f32,
    pub row_spacing: f32,
    /// Logical size of a city window — the tower IS the program,
    /// so every city citizen is configured to this width x height
    /// and its four outer walls carry the content undistorted.
    pub tower_w: f32,
    pub tower_h: f32,
    /// Floor line grid: world step and premultiplied tint.
    pub grid_step: f32,
    pub grid_rgba: [f32; 4],
    /// Sky clear color (premultiplied).
    pub sky_rgba: [f32; 4],
    /// Held camera-drive keys — integrated per tick into eye/
    /// yaw/pitch (arrow keys + PgUp/PgDn).
    pub keys: spatial_keys::Keys,
    /// Frame counter the drive keys last touched — camera
    /// params land instantly, held keys accumulate.
    pub last_drive: std::time::Instant,
    /// Live two-finger camera gesture on a spatial output —
    /// the slot pair + their last global positions. `None`
    /// between gestures; client touches cancel while it runs.
    pub gesture: Option<Gesture>,
    /// Pointer orbit armed — a left-drag that started on empty
    /// scene space grabs the camera until the button releases.
    pub orbit: bool,
    /// Pointer fly armed — a right-drag that started on empty
    /// scene space grabs the camera for swipe-flight until the
    /// button releases. The city's right-button law: held on
    /// empty space it flies, it never opens the desktop menu.
    pub fly: bool,
    /// Camera speed parameters — all three are parameter-tree
    /// keys (`camera.orbit` rad/px, `camera.scroll` units per
    /// scroll unit, `camera.pinch` units per pinch px).
    pub orbit_speed: f32,
    pub scroll_speed: f32,
    pub pinch_speed: f32,
    /// Swipe-flight speed — world units per dragged pixel while
    /// the right-button fly grab is held (`camera.swipe`).
    pub swipe_speed: f32,
    /// Pushed scene objects — the provider-owned city content.
    /// The compositor renders geometry only; what a prop means
    /// is entirely the provider's business.
    pub props: BTreeMap<String, props::Prop>,
    /// City watcher cadence clock — last /proc/mounts scan.
    pub city_scan_at: std::time::Instant,
    /// The zoomed surface — fullscreen on its spatial output
    /// while the city keeps living behind it. `None` is the
    /// city view. Zoom is a camera/layout state only: every
    /// surface is a live GPU texture either way, nothing ever
    /// pauses.
    pub zoomed: Option<wayland_server::protocol::wl_surface::WlSurface>,
    /// The spatial output the zoomed surface was entered on —
    /// only that output renders fullscreen.
    pub zoom_output: String,
    /// Stable skyline slots: location id → avenue slot. Never
    /// reshuffled once assigned, so plug events grow the city
    /// instead of rearranging it.
    pub city_slots: std::collections::HashMap<String, usize>,
}

/// A running two-finger camera gesture — slot ids plus each
/// slot's last global position so motion deltas resolve
/// against the previous frame, not the grab point.
pub struct Gesture {
    pub a: i32,
    pub b: i32,
    pub pa: (f64, f64),
    pub pb: (f64, f64),
}

/// Held-key set for camera flight — the input path feeds
/// key_down/up; the scene generator integrates them into
/// camera motion once per rendered frame.
pub mod spatial_keys {
    /// Bitset over the drive keys — plain flags beat a HashSet
    /// for six possible keys.
    #[derive(Default, Clone, Copy)]
    pub struct Keys(pub u8);
    pub const FWD: u8 = 1;
    pub const BACK: u8 = 2;
    pub const LEFT: u8 = 4;
    pub const RIGHT: u8 = 8;
    pub const UP: u8 = 16;
    pub const DOWN: u8 = 32;
    impl Keys {
        pub fn set(&mut self, bit: u8, on: bool) -> bool {
            let had = self.0 & bit != 0;
            if on {
                self.0 |= bit;
            } else {
                self.0 &= !bit;
            }
            had != on
        }
    }
}

impl Default for SpatialState {
    /// Defaults — the parameter tree overrides any of these;
    /// units are surface pixels, angles in radians.
    fn default() -> Self {
        Self {
            eye: [0.0, 420.0, 900.0],
            yaw: 0.0,
            pitch: -0.10,
            fov: 62f32.to_radians(),
            street_width: 1500.0,
            row_spacing: 1900.0,
            tower_w: 800.0,
            tower_h: 1700.0,
            grid_step: 600.0,
            grid_rgba: [0.05, 0.35, 0.5, 0.55],
            sky_rgba: [0.008, 0.012, 0.03, 1.0],
            keys: spatial_keys::Keys::default(),
            last_drive: std::time::Instant::now(),
            gesture: None,
            orbit: false,
            fly: false,
            orbit_speed: 0.004,
            // Calibrated against live user testing — 100 read as
            // crawling, 200-300 as natural city flight.
            scroll_speed: 250.0,
            pinch_speed: 6.0,
            // Calibrated so one full swipe crosses roughly one
            // street row — repeatable gestures beat fast ones.
            swipe_speed: 6.0,
            props: BTreeMap::new(),
            // Backdated — the first tick scans immediately,
            // so the city is there when the user first looks.
            city_scan_at: std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(3))
                .unwrap_or_else(std::time::Instant::now),
            zoomed: None,
            zoom_output: String::new(),
            city_slots: std::collections::HashMap::new(),
        }
    }
}

/// Parameter keys the D-Bus editor writes — `scene.*` style,
/// `camera.*` motion, `street.*`/`grid.*` geometry. Unknown
/// keys stay in `spatial_cfg` harmlessly (forward-compat), but
/// these are the ones the renderer reads.
fn param_f32(cfg: &BTreeMap<String, String>, key: &str, cur: f32) -> f32 {
    cfg.get(key)
        .and_then(|v| v.parse::<f32>().ok())
        .unwrap_or(cur)
}

/// `#rrggbb` or `#rrggbbaa` → premultiplied floats.
fn param_color(cfg: &BTreeMap<String, String>, key: &str, cur: [f32; 4]) -> [f32; 4] {
    let Some(v) = cfg.get(key) else { return cur };
    let h = v.trim_start_matches('#');
    let p = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).unwrap_or(0) as f32 / 255.0;
    match h.len() {
        6 => {
            let a = 1.0;
            [p(0) * a, p(2) * a, p(4) * a, a]
        }
        8 => {
            let a = p(6);
            [p(0) * a, p(2) * a, p(4) * a, a]
        }
        _ => cur,
    }
}

impl SpatialState {
    /// Pull the parameter tree into live values — called when
    /// `spatial_cfg` changes (settings drain applies each write
    /// and calls this; unchanged writes are idempotent).
    pub fn apply_params(&mut self, cfg: &BTreeMap<String, String>) {
        // camera.fov is stored in DEGREES (editor-friendly) —
        // the fallback converts the live value the same way so
        // an unset param round-trips losslessly.
        self.fov = param_f32(cfg, "camera.fov", self.fov.to_degrees())
            .to_radians()
            .clamp(0.2, 2.6);
        self.yaw = param_f32(cfg, "camera.yaw", self.yaw);
        self.pitch = param_f32(cfg, "camera.pitch", self.pitch).clamp(-1.45, 1.45);
        self.eye[0] = param_f32(cfg, "camera.x", self.eye[0]);
        self.eye[1] = param_f32(cfg, "camera.y", self.eye[1]);
        self.eye[2] = param_f32(cfg, "camera.z", self.eye[2]);
        self.street_width = param_f32(cfg, "street.width", self.street_width).max(200.0);
        self.row_spacing = param_f32(cfg, "street.spacing", self.row_spacing).max(300.0);
        self.tower_w = param_f32(cfg, "tower.width", self.tower_w).clamp(300.0, 2400.0);
        self.tower_h = param_f32(cfg, "tower.height", self.tower_h).clamp(400.0, 6000.0);
        self.grid_step = param_f32(cfg, "grid.step", self.grid_step).max(50.0);
        self.grid_rgba = param_color(cfg, "grid.color", self.grid_rgba);
        self.sky_rgba = param_color(cfg, "scene.bg", self.sky_rgba);
        // Camera drive speeds — scroll units and gesture pixels
        // are different scales, hence three separate rates.
        self.orbit_speed = param_f32(cfg, "camera.orbit", self.orbit_speed).clamp(0.0005, 0.05);
        self.scroll_speed = param_f32(cfg, "camera.scroll", self.scroll_speed).max(1.0);
        self.pinch_speed = param_f32(cfg, "camera.pinch", self.pinch_speed).max(0.1);
        self.swipe_speed = param_f32(cfg, "camera.swipe", self.swipe_speed).max(0.5);
    }
}

/// evdev keycode → camera-drive bit — arrows fly the view,
/// PgUp/PgDn rise and sink. Shared by the press-consume and
/// release-clear paths in key_event so a nav key always frees
/// its bit no matter where the pointer moved to.
pub fn nav_bit(key: u32) -> Option<u8> {
    use spatial_keys as sk;
    match key {
        103 => Some(sk::FWD),   // KEY_UP
        108 => Some(sk::BACK),  // KEY_DOWN
        105 => Some(sk::LEFT),  // KEY_LEFT
        106 => Some(sk::RIGHT), // KEY_RIGHT
        104 => Some(sk::UP),    // KEY_PAGEUP
        109 => Some(sk::DOWN),  // KEY_PAGEDOWN
        _ => None,
    }
}

impl crate::compositor::CompState {
    /// The enabled Spatial-policy output under a global point —
    /// output membership decides whether pointer and nav keys
    /// route through the 3D path at all.
    fn spatial_output_at(&self, x: f64, y: f64) -> Option<&crate::wm::Output> {
        let (px, py) = (x as i32, y as i32);
        self.layout.outputs.values().find(|o| {
            o.enabled
                && o.policy == crate::wm::LayoutPolicy::Spatial
                && px >= o.x
                && px < o.x + o.mode.0 as i32
                && py >= o.y
                && py < o.y + o.mode.1 as i32
        })
    }

    /// Pointer sits inside a spatial output — input routes
    /// through the ray pick, nav keys steer the camera.
    pub(crate) fn spatial_at(&self, x: f64, y: f64) -> bool {
        self.spatial_output_at(x, y).is_some()
    }

    /// Ray pick on the spatial output under the point —
    /// returns surface + surface-local pixel coords exactly
    /// like the 2D hit path.
    pub(crate) fn spatial_pick(
        &self,
        x: f64,
        y: f64,
    ) -> Option<(wayland_server::protocol::wl_surface::WlSurface, f64, f64)> {
        let o = self.spatial_output_at(x, y)?;
        pick::at(
            self,
            o.mode.0 as f32,
            o.mode.1 as f32,
            x - o.x as f64,
            y - o.y as f64,
            &o.name,
        )
    }

    /// Per-tick camera integration — held nav keys move the
    /// eye; any movement damages the scene. Both eventloops
    /// call this after the settings drain. Held bits are
    /// dropped when no spatial output exists anymore so a
    /// mode switch mid-flight can't leave the camera drifting.
    pub(crate) fn spatial_tick(&mut self) {
        let any_spatial = self
            .layout
            .outputs
            .values()
            .any(|o| o.enabled && o.policy == crate::wm::LayoutPolicy::Spatial);
        if !any_spatial {
            // Camera grabs die with the spatial output — a mode
            // switch mid-flight can't leave the pointer or the
            // drive keys silently captured.
            self.spatial.keys.0 = 0;
            self.spatial.orbit = false;
            self.spatial.gesture = None;
        }
        // The zoom dies with its output's spatial mode — a
        // layout switch must never leave a phantom fullscreen
        // gate swallowing the floating desktop's input.
        if self.spatial.zoomed.is_some() {
            let still = self.layout.outputs.values().any(|o| {
                o.enabled
                    && o.name == self.spatial.zoom_output
                    && o.policy == crate::wm::LayoutPolicy::Spatial
            });
            if !still {
                self.spatial.zoomed = None;
                self.spatial.zoom_output.clear();
                self.damage_everything();
            }
        }
        let dt = self.spatial.last_drive.elapsed().as_secs_f32().min(0.1);
        self.spatial.last_drive = std::time::Instant::now();
        if drive::drive(self, dt) {
            self.damage_everything();
        }
        // Zoom dies with its surface — a client quitting must
        // never leave the output black. Same safety rule as
        // the unplugged stick: gone means gone.
        if let Some(z) = &self.spatial.zoomed {
            let gone = !z.is_alive()
                || z
                    .data::<super::SurfaceData>()
                    .map(|sd| sd.minimized.load(std::sync::atomic::Ordering::SeqCst))
                    .unwrap_or(true);
            if gone {
                self.spatial.zoomed = None;
                self.spatial.zoom_output.clear();
                self.damage_everything();
            }
        }
        // The city watcher keeps the skyline honest — towers
        // for real storage locations, appearing on plug-in,
        // vanishing on unplug.
        city::refresh(self);
    }

    /// Ctrl+Esc — the spatial door. Zoomed: step back out into
    /// the city. In the city: enter the billboard under the
    /// pointer and hand it the keyboard — the user meant it.
    pub(crate) fn spatial_zoom_toggle(&mut self) {
        if self.spatial.zoomed.take().is_some() {
            self.spatial.zoom_output.clear();
            self.damage_everything();
            return;
        }
        let (x, y) = self.ptr_pos;
        let Some((surf, _, _)) = self.spatial_pick(x, y) else {
            return;
        };
        let Some(o) = self.spatial_output_at(x, y) else {
            return;
        };
        self.spatial.zoom_output = o.name.clone();
        self.spatial.zoomed = Some(surf.clone());
        self.set_kbd_focus(Some(surf));
        self.damage_everything();
    }
}
