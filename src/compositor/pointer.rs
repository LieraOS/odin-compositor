// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Pointer path — hit-testing, focus enter/leave, motion,
//! buttons, axis and the window grabs that swallow them.
//!
//! Hit order: popups first (menus float above windows), then
//! toplevels top→bottom. Clicking a popup focuses its parent
//! window — the menu itself is not a focusable toplevel.

use wayland_server::protocol::wl_pointer;
use wayland_server::Resource;

use super::{now_ms, CompState, SurfaceData};

impl CompState {
    /// Pointer focus evaluation — enter/leave fire only on an
    /// actual change, and only to the surface-owning client's
    /// objects (foreign ids in enter are a protocol error).
    pub fn ptr_enter(&mut self, x: f64, y: f64) {
        self.prune_dead();
        let mut top = self.hit(x, y);
        // xdg_popup grab semantics — while any popup lives, its
        // owning client holds the pointer: foreign surfaces are
        // input-transparent for as long as the menu is open.
        // Positional delivery inside the owning client's own
        // surfaces is unaffected, which is exactly what menu-bar
        // hover tracking (File → Edit → View) is built on.
        if self.popup_grab_active() {
            if let Some((s, _, _)) = &top {
                let hit_client = s.client().map(|c| c.id());
                let owned = self.popups.iter().any(|p| {
                    p.grabbed && p.surf.client().map(|c| Some(c.id()) == hit_client).unwrap_or(false)
                });
                if !owned {
                    top = None;
                }
            }
        }
        self.ptr_inside = true;
        let changed = match (&self.focus, &top) {
            (Some(a), Some((b, _, _))) => a.id() != b.id(),
            (None, None) => false,
            _ => true,
        };
        if changed {
            if let Some(old) = self.focus.take() {
                let serial = self.next_serial_pub();
                for p in self.pointers.clone() {
                    if self.client_matches(&old, p.client()) {
                        p.leave(serial, &old);
                        if p.version() >= 5 {
                            p.frame();
                        }
                    }
                }
                // The leaving client's enter is revoked — drop
                // its recorded serial so a late set_cursor or
                // wp_cursor_shape request can't quote a dead
                // enter as pointer ownership.
                if let Some(c) = old.client() {
                    self.last_enter_serial.remove(&c.id());
                }
            }
            if let Some((new, lx, ly)) = &top {
                let serial = self.next_serial_pub();
                let (pos, geom) = new
                    .data::<SurfaceData>()
                    .map(|sd| (*sd.pos.lock().unwrap(), *sd.win_geom.lock().unwrap()))
                    .unwrap_or(((0, 0), (0, 0, 0, 0)));
                tracing::debug!(
                    surf = new.id().protocol_id(),
                    lx,
                    ly,
                    ?pos,
                    ?geom,
                    x = self.ptr_pos.0,
                    y = self.ptr_pos.1,
                    "pointer enter dispatched"
                );
                for p in self.pointers.clone() {
                    if self.client_matches(new, p.client()) {
                        p.enter(serial, new, *lx, *ly);
                        if let Some(c) = p.client() {
                            self.last_enter_serial.insert(c.id(), serial);
                        }
                        if p.version() >= 5 {
                            p.frame();
                        }
                    }
                }
            }
            self.focus = top.map(|(s, _, _)| s);
            // A hidden pointer belongs to the client that hid it —
            // entering anyone else's surface shows it again.
            if let Some(hider) = &self.cursor_hidden {
                let same = self
                    .focus
                    .as_ref()
                    .and_then(|f| f.client())
                    .is_some_and(|c| c.id() == *hider);
                if !same {
                    self.cursor_hidden = None;
                    self.cursor_gen += 1;
                    let (px, py) = (x as i32, y as i32);
                    self.damage.push((px - 64, py - 64, 128, 128));
                    self.dirty = true;
                }
            }
            // Cursor ownership across a focus change — the
            // wlroots/labwc model: the last armed image STAYS
            // until the entered client re-arms via
            // set_cursor/set_shape on `enter`. Every toolkit does
            // re-arm, so the image converges within a frame; but
            // XWayland only forwards X-side cursor CHANGES — a
            // hard clear here left a window where nobody owned
            // the cursor and the fallback glyph stuck (the "X"
            // cursor over X11 windows). Only the compositor's own
            // SSD chrome shape is cleared: chrome hover ends at
            // the surface boundary by definition.
            if self.ssd_cursor.is_some() {
                self.ssd_cursor = None;
                self.cursor_gen += 1;
                let (px, py) = (x as i32, y as i32);
                self.damage.push((px - 64, py - 64, 128, 128));
                self.dirty = true;
            }
            // Focus transitions arm/disarm pointer constraints —
            // a game window re-locks when the cursor re-enters it.
            self.update_constraint();
        }
    }

    /// Absolute pointer motion — grabs swallow it, otherwise it
    /// re-evaluates focus and forwards surface-local motion.
    /// Absolute devices (tablets, nested backend) synthesize the
    /// delta for relative-pointer clients from the position jump.
    /// Absolute-position input for sources without hardware
    /// deltas of their own (tablets, host-mirrored nested input,
    /// virtual pointers): the relative channel is synthesized
    /// from the absolute movement itself, dispatched immediately
    /// with its frame — never batched, see ptr_rel for the
    /// overwrite reasoning.
    pub fn ptr_motion_synth(&mut self, x: f64, y: f64) {
        let dx = x - self.ptr_pos.0;
        let dy = y - self.ptr_pos.1;
        if dx != 0.0 || dy != 0.0 {
            self.rel_motion(dx, dy, dx, dy);
            self.frame_focused();
        }
        self.ptr_motion(x, y);
    }

    pub fn ptr_motion(&mut self, x: f64, y: f64) {
        self.last_input = std::time::Instant::now();
        // A software cursor rides the composite — the old and new
        // spots are damage (128px covers any client cursor
        // surface plus a drag icon riding the pointer). On a
        // hardware plane the move is a bare ioctl: no damage,
        // no render, the scene doesn't even wake for it.
        if self.sw_cursor {
            let (ox, oy) = (self.ptr_pos.0 as i32, self.ptr_pos.1 as i32);
            let (nx0, ny0) = (x as i32, y as i32);
            self.damage.push((ox - 64, oy - 64, 128, 128));
            self.damage.push((nx0 - 64, ny0 - 64, 128, 128));
            self.dirty = true;
        }
        let dx = x - self.ptr_pos.0;
        let dy = y - self.ptr_pos.1;
        if self.locked() {
            return;
        }
        let (x, y) = self.apply_confine(x, y);
        self.ptr_pos = (x, y);
        // An active drag is an implicit grab — pointer events
        // stay silent; only drag events reach the destination.
        if self.drag.is_some() {
            self.drag_motion(x, y);
            return;
        }
        if self.grab_motion(x, y) {
            return;
        }
        // A spatial orbit grab swallows motion like a window
        // grab — deltas steer the camera, no client sees them.
        if self.spatial_fly_motion(dx, dy) {
            return;
        }
        if self.spatial_orbit_motion(dx, dy) {
            return;
        }
        // Defer the client dispatch — flush_motion folds every
        // raw event of this frame into a single motion.
        self.motion_pending = true;
    }

    /// wl_pointer.frame to the pointer objects of the focused
    /// client — the event-group boundary raw-input clients rely
    /// on when no absolute motion is happening (locked pointer).
    pub(crate) fn frame_focused(&self) {
        let Some(surf) = &self.focus else { return };
        for p in self.pointers.clone() {
            if p.version() >= 5 && self.client_matches(surf, p.client()) {
                p.frame();
            }
        }
    }

    /// Deliver the coalesced pointer state — one enter/motion per
    /// frame (and one accumulated relative_motion) instead of one
    /// per raw libinput event. Called at the frame tick and before
    /// any ordered pointer event (button, axis) so event order is
    /// preserved.
    pub fn flush_motion(&mut self) {
        // Coalesced resize configure — one per frame tick while
        // the grab drags, never per raw motion event.
        if let Some((surf, w, h)) = self.rs_pending.take() {
            if surf.is_alive() {
                if let Some(sd) = surf.data::<SurfaceData>() {
                    let prev = sd.tl_states.lock().unwrap().clone();
                    *sd.tl_states.lock().unwrap() =
                        vec![wayland_protocols::xdg::shell::server::xdg_toplevel::State::Resizing];
                    crate::compositor::xdg::configure_tl(self, sd, w, h);
                    *sd.tl_states.lock().unwrap() = prev;
                }
            }
        }
        // The relative stream is dispatched at input time — see
        // ptr_rel / ptr_motion_synth — never batched here: XWayland
        // overwrites its pending delta per relative event, so any
        // batching loses motion.
        if !self.motion_pending {
            return;
        }
        self.motion_pending = false;
        let (x, y) = self.ptr_pos;
        // Implicit grab — a held button anchors the motion stream
        // to the grab surface: coordinates may leave its bounds
        // (negative/oversized lx/ly), which is exactly how
        // toolkits extend rubber-band selections and scrollbar
        // drags beyond the window edge. No enter/leave fires
        // while the anchor holds. Exception: while popups live,
        // positional routing owns the stream (press-drag-release
        // menu navigation — see ptr_button).
        let grab = if self.popup_grab_active() {
            None
        } else {
            self.btn_grab.as_ref().filter(|g| g.is_alive()).cloned()
        };
        if let Some(g) = grab {
            let (ox, oy) = self.local_origin(&g);
            for p in self.pointers.clone() {
                if self.client_matches(&g, p.client()) {
                    p.motion(now_ms(), x - ox, y - oy);
                    if p.version() >= 5 {
                        p.frame();
                    }
                }
            }
        } else {
            self.ptr_enter(x, y);
            if let Some(surf) = self.focus.clone() {
                let (ox, oy) = self.local_origin(&surf);
                for p in self.pointers.clone() {
                    if self.client_matches(&surf, p.client()) {
                        p.motion(now_ms(), x - ox, y - oy);
                        if p.version() >= 5 {
                            p.frame();
                        }
                    }
                }
            }
        }
        // Compositor-chrome hover feedback last so it wins the
        // frame — a grab keeps the shape it was armed with.
        if self.grab.is_none() {
            self.ssd_hover_cursor(x, y);
        }
    }
    pub fn ptr_button(&mut self, button: u32, pressed: bool) {
        self.last_input = std::time::Instant::now();
        // The click belongs to the position where it happened —
        // dispatch pending motion first so enter/motion precede
        // the button on the wire.
        self.flush_motion();
        // Track held buttons — start_drag is only legal with a
        // button down (the implicit-grab rule of the protocol).
        if pressed {
            self.ptr_down += 1;
        } else {
            self.ptr_down = self.ptr_down.saturating_sub(1);
        }
        // A button release during a drag IS the drop — the
        // pointer never sees it as a click.
        if self.drag.is_some() {
            if !pressed {
                self.drag_drop();
            }
            return;
        }
        if !pressed {
            // The release ending a spatial orbit is swallowed —
            // its press never reached a client either.
            if self.spatial_orbit_release(button) {
                return;
            }
            if self.spatial_fly_release(button) {
                return;
            }
            if self.grab.is_some() {
                // Sends the resize's final non-Resizing configure.
                self.grab_end();
                return; // the release that ended a grab is swallowed
            }
        }
        if pressed {
            let (x, y) = self.ptr_pos;
            // Click outside all GRABBED popups → dismiss them.
            // Ungrabbed popups (tooltips) are never dismissed
            // this way — popup_done on an ungrabbed popup is a
            // protocol violation, and the tooltip owns its own
            // lifetime anyway.
            let inside_popup = self
                .hit(x, y)
                .map(|(s, _, _)| self.popups.iter().any(|p| p.grabbed && p.surf.id() == s.id()))
                .unwrap_or(false);
            if !inside_popup && self.popup_grab_active() {
                tracing::info!(x, y, "press dismissed grabbed popups");
                // Popups leave the scene — repaint their
                // footprints with the live buffer size (menus
                // grow past their creation-time positioner size),
                // the rest of the frame is untouched.
                let mut gone = Vec::new();
                for p in &self.popups {
                    if !p.grabbed {
                        continue;
                    }
                    p.obj.popup_done();
                    let (px, py) = self.popup_abs(p);
                    let (bw, bh) = p
                        .surf
                        .data::<super::SurfaceData>()
                        .map(|sd| self.surf_size(sd))
                        .unwrap_or(p.size);
                    self.damage.push((px, py, bw, bh));
                    gone.push(p.obj.id());
                }
                self.popups
                    .retain(|p| !gone.iter().any(|g| *g == p.obj.id()));
            }
            // Compositor chrome first — an SSD titlebar/border
            // click belongs to the compositor's frame, never to
            // the client surface inside it.
            if self.ssd_button(x, y) {
                tracing::info!(x, y, button, "press claimed by ssd chrome");
                return;
            }
            // A pushed scene prop claims the left button first —
            // the click becomes a PropActivated bus signal, never
            // a client event or a camera grab.
            if self.spatial_prop_press(button, x, y) {
                tracing::info!(x, y, button, "press claimed by scene prop");
                return;
            }
            // Empty scene space claims the right button for
            // swipe-flight — inside the city the camera owns
            // this gesture, never the desktop menu.
            if self.spatial_fly_press(button, x, y) {
                tracing::info!(x, y, button, "press claimed by swipe-flight");
                return;
            }
            // Empty scene space claims the left button for the
            // camera orbit — billboard clicks fall through to
            // the normal window path untouched.
            if self.spatial_orbit_press(button, x, y) {
                tracing::info!(x, y, button, "press claimed by camera orbit");
                return;
            }
            if let Some((surf, lx, ly)) = self.hit_window(x, y) {
                // Input forensics — which surface class claims the
                // press. A click that dies before its window shows
                // up here as the wrong class (overlay layer,
                // override-redirect surface, foreign client).
                let class = if self.xpopups.iter().any(|s| s.id() == surf.id()) {
                    "xpopup"
                } else if self.popups.iter().any(|p| p.surf.id() == surf.id()) {
                    "popup"
                } else if self.layer_index(&surf).is_some() {
                    "layer"
                } else if self.order.iter().any(|s| s.id() == surf.id()) {
                    "toplevel"
                } else {
                    "other"
                };
                let matched = self
                    .pointers
                    .iter()
                    .filter(|p| self.client_matches(&surf, p.client()))
                    .count();
                tracing::info!(
                    x,
                    y,
                    lx,
                    ly,
                    class,
                    surf = surf.id().protocol_id(),
                    total = self.pointers.len(),
                    matched,
                    "pointer press target"
                );
                if self.session_locked() {
                    // Lock surfaces get focus but never enter the
                    // stacking order — raise() would leak them
                    // into `order` and tile them after unlock.
                    self.set_kbd_focus(Some(surf));
                } else if self.xpopups.iter().any(|s| s.id() == surf.id()) {
                    // X11 override-redirect windows get the click
                    // (pointer focus already delivers it), but
                    // never keyboard focus or a raise — a
                    // SetInputFocus here would fire FocusOut at
                    // the owning window and roll the popup
                    // (menus, doorhangers) closed instantly.
                } else if self.layer_index(&surf).is_some() {
                    // Layer surfaces never raise — they're not in the
                    // window stack — and only take keyboard focus when
                    // they asked for it (panels: none, launchers:
                    // exclusive/on_demand).
                    if self.layer_wants_kbd(&surf) {
                        self.set_kbd_focus(Some(surf));
                    }
                } else {
                    self.raise(&surf);
                    self.set_kbd_focus(Some(surf));
                }
            } else {
                // The press found no window — on a live desktop
                // that means a covered/stacked-away click and is
                // exactly the datum an activation hunt needs.
                tracing::info!(x, y, button, "pointer press hit no window");
            }
        }
        // The implicit grab decides the target, not the
        // pointer position: whatever surface took the first
        // press of this held sequence owns every button event
        // until the last release — the press itself anchors
        // the grab here at dispatch time.
        if pressed && self.ptr_down == 1 && self.btn_grab.is_none() {
            self.btn_grab = self.focus.clone();
        }
        // Popup grabs OUTRANK the implicit grab — this is the
        // press-drag-release menu navigation case: the press on
        // the menubar anchors the implicit grab, but once the
        // menu is open the popup client owns events positionally,
        // so the release over a menu item reaches the item, not
        // the menubar. Without this override, anchored delivery
        // would strand every item activation on the wrong surface.
        let target = if self.popup_grab_active() {
            self.focus.clone()
        } else {
            self.btn_grab
                .as_ref()
                .filter(|g| g.is_alive())
                .cloned()
                .or_else(|| self.focus.clone())
        };
        if let Some(surf) = target {
            let serial = self.next_serial_pub();
            let st = if pressed {
                wl_pointer::ButtonState::Pressed
            } else {
                wl_pointer::ButtonState::Released
            };
            for p in self.pointers.clone() {
                if self.client_matches(&surf, p.client()) {
                    p.button(serial, now_ms(), button, st);
                    if p.version() >= 5 {
                        p.frame();
                    }
                }
            }
            if pressed {
                self.note_input_probe(&surf, "button");
            }
        }
        // The final release ends the implicit grab — and the
        // pointer focus snaps back to reality: the surface now
        // under the pointer may differ entirely from the grab
        // owner, and its enter must not wait for the next move.
        if !pressed && self.ptr_down == 0 && self.btn_grab.take().is_some() {
            let (x, y) = self.ptr_pos;
            self.ptr_enter(x, y);
        }
    }

    /// Scroll — libinput pointer axis → wl_pointer.axis.
    /// `axis`: 0 = vertical, 1 = horizontal. `source` is the
    /// wl_pointer::AxisSource discriminant — finger-driven
    /// touchpad scroll MUST be tagged Finger or GTK applies
    /// wheel semantics (steps instead of smooth scroll).
    pub fn ptr_axis(&mut self, axis: u32, value: f64, source: u32) {
        self.last_input = std::time::Instant::now();
        // Same ordering rule as buttons — scroll events land at
        // the position the pointer had when they fired.
        self.flush_motion();
        self.dirty = true;
        // Scroll over empty scene space flies the camera —
        // vertical dollies the view axis, horizontal strafes.
        // Over a billboard or layer the event stays with the
        // client, so window scrolling behaves exactly as in 2D.
        if self.spatial_nav_scroll(axis, value) {
            return;
        }
        let Some(surf) = self.focus.clone() else {
            return;
        };
        let ax = if axis == 0 {
            wl_pointer::Axis::VerticalScroll
        } else {
            wl_pointer::Axis::HorizontalScroll
        };
        let src = match source {
            1 => wl_pointer::AxisSource::Finger,
            2 => wl_pointer::AxisSource::Continuous,
            _ => wl_pointer::AxisSource::Wheel,
        };
        for p in self.pointers.clone() {
            if self.client_matches(&surf, p.client()) {
                p.axis(now_ms(), ax, value);
                if p.version() >= 5 {
                    p.axis_source(src);
                    p.frame();
                }
            }
        }
    }
}
