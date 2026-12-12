// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Pointer hit-testing — which surface owns a global point.
//!
//! Hit order: popups first (menus float above windows), then
//! toplevels top→bottom, with input-region and lock-screen
//! gating. `hit_window` resolves popups to their parent so a
//! menu click focuses the owning window.

use wayland_server::protocol::wl_surface;
use wayland_server::Resource;

use super::{CompState, SurfaceData};

impl CompState {
    /// Surface-local hit test: topmost popup first (menus float
    /// above windows), then toplevels in stacking order. Returns
    /// the surface plus the local coordinates of the hit.
    /// Is surface-local point (lx, ly) inside the surface's
    /// input region? None = whole surface (protocol default),
    /// Some(vec![]) = deliberately input-transparent — the
    /// X11 XShape input mask lands here via XWayland, so a
    /// transparent overlay must not eat clicks.
    pub(crate) fn in_region(sd: &SurfaceData, lx: f64, ly: f64) -> bool {
        match &*sd.input_region.lock().unwrap() {
            None => true,
            Some(rects) => rects.iter().any(|&(rx, ry, rw, rh)| {
                lx >= rx as f64 && lx < (rx + rw) as f64 && ly >= ry as f64 && ly < (ry + rh) as f64
            }),
        }
    }

    pub(crate) fn hit(&self, x: f64, y: f64) -> Option<(wl_surface::WlSurface, f64, f64)> {
        // Session locked — the lock surfaces are the only
        // legal pointer targets in the whole scene.
        if self.session_locked() {
            return self.hit_lock(x, y);
        }
        // Zoomed fullscreen — the surface IS the output. Hit
        // math is a straight scale into the stretched quad;
        // the city behind the door gets nothing.
        if let Some(z) = &self.spatial.zoomed {
            if z.is_alive() {
                let zout = self
                    .layout
                    .outputs
                    .values()
                    .find(|o| o.enabled && o.name == self.spatial.zoom_output);
                if let Some(o) = zout {
                    let (px, py) = (x as i32, y as i32);
                    if px >= o.x
                        && px < o.x + o.mode.0 as i32
                        && py >= o.y
                        && py < o.y + o.mode.1 as i32
                    {
                        if let Some(sd) = z.data::<SurfaceData>() {
                            let (sw, sh) = self.surf_size(sd);
                            let lx = (x - o.x as f64) * sw as f64 / o.mode.0 as f64;
                            let ly = (y - o.y as f64) * sh as f64 / o.mode.1 as f64;
                            return Some((z.clone(), lx, ly));
                        }
                    }
                }
            }
        }
        // Spatial output under the pointer — the window tier
        // (toplevels + their popups) is picked by unprojecting
        // the pointer through the camera instead of walking
        // stale 2D rects. Chrome layers and X11 menus stay on
        // the HUD plane and hit-test normally.
        let spatial_here = self.spatial_at(x, y);
        // X11 override-redirect surfaces sit on top of the whole
        // scene — menus must be hit before any xdg popup below.
        for s in self.xpopups.iter().rev() {
            if !self.input_allowed(s.client().as_ref()) {
                continue;
            }
            let Some(sd) = s.data::<SurfaceData>() else {
                continue;
            };
            let (px, py) = *sd.pos.lock().unwrap();
            let (w, h) = self.surf_size(sd);
            if x >= px as f64
                && x < (px + w) as f64
                && y >= py as f64
                && y < (py + h) as f64
                && Self::in_region(sd, x - px as f64, y - py as f64)
            {
                return Some((s.clone(), x - px as f64, y - py as f64));
            }
        }
        // xdg popups on a spatial output live on their parent's
        // billboard — their 2D rects are meaningless there, the
        // ray pick owns them. This loop only runs on 2D outputs.
        if !spatial_here {
            for p in self.popups.iter().rev() {
                // A held input inhibitor turns foreign surfaces
                // into input-ghosts — they must not be found.
                if !self.input_allowed(p.surf.client().as_ref()) {
                    continue;
                }
                // Popups of a hidden-workspace parent can't be hit.
                if !self.popup_tree_visible(&p.parent) {
                    continue;
                }
                let (px, py) = self.popup_abs(p);
                // The hitbox is the LIVE buffer size, not the
                // creation-time positioner size — menus grow and
                // shrink dynamically (scrollable menus, lazy
                // content), and a frozen rect turns the grown
                // area click-through: the click lands in the
                // window below, which both dismisses the menu
                // and clicks the wrong window in one motion.
                let Some(sd) = p.surf.data::<SurfaceData>() else {
                    continue;
                };
                let (bw, bh) = self.surf_size(sd);
                if x >= px as f64
                    && x < (px + bw) as f64
                    && y >= py as f64
                    && y < (py + bh) as f64
                    && Self::in_region(sd, x - px as f64, y - py as f64)
                {
                    return Some((p.surf.clone(), x - px as f64, y - py as f64));
                }
            }
        }
        // Layers above toplevels hit first — notifications and
        // panels sit over windows by definition.
        if let Some(r) = self.hit_layer(
            x,
            y,
            &[
                super::layer::LayerKind::Overlay,
                super::layer::LayerKind::Top,
            ],
        ) {
            return Some(r);
        }
        // Spatial output — the ray pick covers toplevels AND
        // their popups in scene order; a miss falls straight
        // through to bottom/background layers since the stale
        // 2D rects below must never win a click.
        if spatial_here {
            return self.spatial_pick(x, y).or_else(|| {
                self.hit_layer(
                    x,
                    y,
                    &[
                        super::layer::LayerKind::Bottom,
                        super::layer::LayerKind::Background,
                    ],
                )
            });
        }
        for s in self.order.iter().rev() {
            // World-domain law at the hit gate — a click must
            // never land on a window the output does not show.
            if let Some(sd) = s.data::<SurfaceData>() {
                let managed = sd.dom_managed.load(std::sync::atomic::Ordering::SeqCst);
                let city = sd.city.load(std::sync::atomic::Ordering::SeqCst);
                if managed && spatial_here != city {
                    continue;
                }
            }
            // Hidden-workspace windows are click-through ghosts.
            if !self.ws_visible(s) {
                continue;
            }
            if !self.input_allowed(s.client().as_ref()) {
                continue;
            }
            let Some(sd) = s.data::<SurfaceData>() else {
                continue;
            };
            if sd.is_cursor.load(std::sync::atomic::Ordering::SeqCst)
                || sd.minimized.load(std::sync::atomic::Ordering::SeqCst)
            {
                continue;
            }
            let (px, py) = *sd.pos.lock().unwrap();
            let (gx, gy, _, _) = *sd.win_geom.lock().unwrap();
            // Hit-test the surface's effective rect — the client
            // owns the interactive boundary via set_input_region
            // (default: whole buffer INCLUDING the shadow margin,
            // which is exactly where CSD resize grips live).
            let (bw, bh) = self.surf_size(sd);
            let wx = px - gx;
            let wy = py - gy;
            // Subsurfaces can poke outside the parent's rect —
            // above-band children hit before the parent's own
            // pixels, below-band children after it.
            if let Some(r) = self.hit_subs(s, wx, wy, x, y, true) {
                return Some(r);
            }
            if x >= wx as f64
                && x < (wx + bw) as f64
                && y >= wy as f64
                && y < (wy + bh) as f64
                && Self::in_region(sd, x - wx as f64, y - wy as f64)
            {
                return Some((s.clone(), x - wx as f64, y - wy as f64));
            }
            if let Some(r) = self.hit_subs(s, wx, wy, x, y, false) {
                return Some(r);
            }
        }
        // Background and bottom layers are the last resort —
        // clicking the wallpaper still counts as a surface hit.
        self.hit_layer(
            x,
            y,
            &[
                super::layer::LayerKind::Bottom,
                super::layer::LayerKind::Background,
            ],
        )
    }

    /// Is the pointer currently over a surface owned by
    /// `client`? Evaluated at request time, not read from the
    /// cached `focus`: that cache trails the hit-test by a frame
    /// and stays stale while the pointer rests, so a transient
    /// hit flap (chrome band, layer overlap) would otherwise
    /// strand a legitimate set_cursor/SetShape claim — the
    /// surface under the pointer NOW is the ground truth the
    /// protocol defines those requests' validity by.
    pub(crate) fn ptr_over_client(&self, client: &wayland_server::Client) -> bool {
        self.hit(self.ptr_pos.0, self.ptr_pos.1)
            .and_then(|(s, _, _)| s.client())
            .is_some_and(|c| c.id() == client.id())
    }

    /// The xcursor pixel size for the output under the pointer —
    /// theme sizes are nominal at scale 1; on a scaled output a
    /// bare-24 load makes the theme serve a small file whose
    /// hotspot lands offset from the visible glyph.
    pub(crate) fn cursor_px(&self) -> u32 {
        let (px, py) = (self.ptr_pos.0 as i32, self.ptr_pos.1 as i32);
        let scale = self
            .layout
            .outputs
            .values()
            .find(|o| {
                o.enabled
                    && px >= o.x
                    && px < o.x + o.mode.0 as i32
                    && py >= o.y
                    && py < o.y + o.mode.1 as i32
            })
            .map(|o| o.scale)
            .unwrap_or(1.0);
        (24.0 * scale.max(0.5)).ceil() as u32
    }

    /// The window under a point for compositor purposes (focus,
    /// raise) — popups return their parent so a menu click keeps
    /// the owning window focused.
    pub(crate) fn hit_window(&self, x: f64, y: f64) -> Option<(wl_surface::WlSurface, f64, f64)> {
        if let Some((s, lx, ly)) = self.hit(x, y) {
            if self.popups.iter().any(|p| p.surf.id() == s.id()) {
                // Walk the popup chain to its root — a submenu's
                // parent is itself a popup, and focusing THAT
                // would strand keyboard focus on a surface that
                // vanishes with the menu. The owning window at
                // the chain's end is the focus target.
                let mut root = s.clone();
                for _ in 0..8 {
                    match self.popups.iter().find(|p| p.surf.id() == root.id()) {
                        Some(p) => root = p.parent.clone(),
                        None => break,
                    }
                }
                let (ox, oy) = self.local_origin(&root);
                return Some((root, x - ox, y - oy));
            }
            return Some((s, lx, ly));
        }
        None
    }

    /// Pointer focus evaluation — enter/leave fire only on an
    /// actual change, and only to the surface-owning client's
    /// objects (foreign ids in enter are a protocol error).    /// A surface's top-left in global space for coordinate
    /// translation — popups derive it from parent + rel offset.
    pub(crate) fn local_origin(&self, surf: &wl_surface::WlSurface) -> (f64, f64) {
        // Subsurfaces resolve through their parent chain — a
        // child's origin is the parent's buffer origin plus the
        // applied set_position offset.
        if let Some(sd) = surf.data::<SurfaceData>() {
            if let Some(p) = sd.sub_parent.lock().unwrap().clone() {
                if p.is_alive() {
                    let (ox, oy) = *sd.sub_pos.lock().unwrap();
                    let (px, py) = self.local_origin(&p);
                    return (px + ox as f64, py + oy as f64);
                }
            }
        }
        if let Some(pop) = self.popups.iter().find(|p| p.surf.id() == surf.id()) {
            let (ax, ay) = self.popup_abs(pop);
            return (ax as f64, ay as f64);
        }
        surf.data::<SurfaceData>()
            .map(|sd| {
                let (px, py) = *sd.pos.lock().unwrap();
                let (gx, gy, _, _) = *sd.win_geom.lock().unwrap();
                ((px - gx) as f64, (py - gy) as f64)
            })
            .unwrap_or((0.0, 0.0))
    }
}
