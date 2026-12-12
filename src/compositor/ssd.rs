// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Server-side decorations — the compositor-drawn frame for
//! toplevels that negotiated (or were assigned) SSD: a
//! titlebar, a thin border, resize grips at every edge and a
//! close button. The client's content rect stays untouched;
//! the frame is pure margin around `sd.pos`, so hit-testing
//! and layout adjustments live entirely on our side.
//!
//! Drawing happens via `SceneItem::Fill` slots — every
//! renderer (CPU composite + Vulkan) paints the same solid
//! quads, so no font or widget toolkit is involved.

use wayland_protocols::xdg::shell::server::xdg_toplevel;
use wayland_server::protocol::wl_surface::WlSurface;
use wayland_server::Resource;

use super::render::SceneItem;
use super::{CompState, SurfaceData};

/// Titlebar height in surface pixels.
pub(crate) const TITLE_H: i32 = 24;
/// Border thickness on the left/right/bottom edges.
pub(crate) const BORDER: i32 = 1;
/// Invisible resize-grip thickness — wider than the drawn
/// border so edge/corner grabs are comfortable to hit.
pub(crate) const GRIP: i32 = 6;
/// Close-button square size, centered in the titlebar.
pub(crate) const BTN: i32 = 16;

/// The frame's part under the pointer — drives the action a
/// press starts: move (titlebar), close (button), resize
/// (every edge and corner).
#[derive(Clone, Copy)]
pub(crate) enum SsdZone {
    Title,
    Close,
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl SsdZone {
    /// Map the zone to the protocol resize edge a grab needs.
    pub(crate) fn edge(&self) -> xdg_toplevel::ResizeEdge {
        use xdg_toplevel::ResizeEdge as E;
        match self {
            Self::Top => E::Top,
            Self::Bottom => E::Bottom,
            Self::Left => E::Left,
            Self::Right => E::Right,
            Self::TopLeft => E::TopLeft,
            Self::TopRight => E::TopRight,
            Self::BottomLeft => E::BottomLeft,
            Self::BottomRight => E::BottomRight,
            _ => E::None,
        }
    }

    /// Xcursor theme names for the hover feedback, most
    /// preferred first — themes disagree on naming, same
    /// fallback chain shape_names uses in cursor_shape.rs.
    pub(crate) fn cursor_names(&self) -> &'static [&'static str] {
        match self {
            Self::Title => &["default", "left_ptr"],
            Self::Close => &["pointer", "hand2", "hand1"],
            Self::Top => &["n-resize", "top_side"],
            Self::Bottom => &["s-resize", "bottom_side"],
            Self::Left => &["w-resize", "left_side"],
            Self::Right => &["e-resize", "right_side"],
            Self::TopLeft => &["nw-resize", "top_left_corner"],
            Self::TopRight => &["ne-resize", "top_right_corner"],
            Self::BottomLeft => &["sw-resize", "bottom_left_corner"],
            Self::BottomRight => &["se-resize", "bottom_right_corner"],
        }
    }

    /// The cursor while a grab of this zone is held — drags
    /// keep the shape they started with since the pointer may
    /// leave the zone mid-drag.
    pub(crate) fn grab_cursor_names(&self) -> &'static [&'static str] {
        match self {
            Self::Title => &["move", "dnd-move", "fleur"],
            _ => self.cursor_names(),
        }
    }
}

/// Frame palette — BGRA premultiplied, the same byte order
/// every renderer consumes.
const BORDER_C: [u8; 4] = [30, 30, 32, 255];
const TITLE_ON: [u8; 4] = [148, 100, 48, 255]; // focused: warm blue
const TITLE_OFF: [u8; 4] = [64, 64, 66, 255]; // unfocused: flat gray
const BTN_C: [u8; 4] = [64, 72, 168, 255]; // close: muted red (BGR)

impl CompState {
    /// Whether this surface wears a compositor frame right now:
    /// the negotiated/assigned SSD flag plus the runtime rules —
    /// fullscreen drops its frame, XWayland keeps its own,
    /// non-toplevels never had one.
    pub(crate) fn ssd_on(&self, sd: &SurfaceData) -> bool {
        if !sd.ssd.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        if sd.xwin.lock().unwrap().is_some() {
            return false; // X11 decorations are Xwm's business
        }
        !sd.tl_states
            .lock()
            .unwrap()
            .contains(&xdg_toplevel::State::Fullscreen)
    }

    /// The decorated extent in global space — the content rect
    /// (position + presented size) grown by the frame margins.
    pub(crate) fn ssd_rect(&self, sd: &SurfaceData) -> (i32, i32, i32, i32) {
        let (px, py) = *sd.pos.lock().unwrap();
        let (w, h) = self.surf_size(sd);
        (
            px - BORDER,
            py - TITLE_H - BORDER,
            w + BORDER * 2,
            h + TITLE_H + BORDER * 2,
        )
    }

    /// The close button's rect inside the decorated extent —
    /// right-aligned in the titlebar band, vertically centered.
    fn ssd_btn(ext: (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
        let (dx, dy, dw, _) = ext;
        (
            dx + dw - BORDER - BTN - 4,
            dy + (TITLE_H - BTN) / 2,
            BTN,
            BTN,
        )
    }

    /// Which window's frame (if any) owns this global point —
    /// topmost first, same stacking order the scene draws.
    /// Returns the surface plus the frame zone, or `None` when
    /// the point is over client content or nothing framed.
    ///
    /// The pick area is the decorated extent grown by GRIP on
    /// every side — an invisible band outside the drawn frame
    /// that makes the 1px border actually grabbable, the same
    /// way CSD clients put their grips in the shadow margin.
    /// Overlapping windows below lose the band through the
    /// caller's over-frame gate: visible content always wins.
    pub(crate) fn ssd_pick(&self, x: f64, y: f64) -> Option<(WlSurface, SsdZone)> {
        for surf in self.order.iter().rev() {
            let Some(sd) = surf.data::<SurfaceData>() else {
                continue;
            };
            if !self.ssd_on(sd)
                || sd.minimized.load(std::sync::atomic::Ordering::SeqCst)
                || sd.city.load(std::sync::atomic::Ordering::SeqCst)
                || !self.ws_visible(surf)
            {
                continue;
            }
            let (dx, dy, dw, dh) = self.ssd_rect(sd);
            let (px, py) = (x as i32, y as i32);
            // The invisible grip band extends GRIP px outward on
            // every edge — the drawn frame alone is too thin.
            if px < dx - GRIP || px >= dx + dw + GRIP || py < dy - GRIP || py >= dy + dh + GRIP {
                continue;
            }
            // Inside the decorated extent — the content itself
            // starts below the titlebar and inside the border.
            let (cx, cy) = *sd.pos.lock().unwrap();
            let (cw, ch) = self.surf_size(sd);
            let in_content = px >= cx && px < cx + cw && py >= cy && py < cy + ch;
            if in_content {
                continue; // the client's own area — not our frame
            }
            // The titlebar band counts as title/button only
            // inside the drawn extent; past its sides it's a
            // corner resize like any other outer band point.
            let (bx, by, bw, bh) = Self::ssd_btn((dx, dy, dw, dh));
            if px >= bx && px < bx + bw && py >= by && py < by + bh {
                return Some((surf.clone(), SsdZone::Close));
            }
            if py >= dy && py < cy && px >= dx && px < dx + dw {
                return Some((surf.clone(), SsdZone::Title));
            }
            // Resize territory — corners first so diagonal
            // drags are as easy as edge drags. The outer band
            // takes part in every test: a point GRIP px past an
            // edge counts as on that edge.
            let left = px < cx;
            let right = px >= cx + cw;
            let top = py < cy;
            let bottom = py >= cy + ch - GRIP;
            let zone = match (left, right, top, bottom) {
                (true, _, true, _) => SsdZone::TopLeft,
                (_, true, true, _) => SsdZone::TopRight,
                (true, _, _, true) => SsdZone::BottomLeft,
                (_, true, _, true) => SsdZone::BottomRight,
                (true, _, _, _) => SsdZone::Left,
                (_, true, _, _) => SsdZone::Right,
                (_, _, true, _) => SsdZone::Top,
                _ => SsdZone::Bottom,
            };
            return Some((surf.clone(), zone));
        }
        None
    }

    /// Pointer press on compositor chrome — raise + focus the
    /// window, then act per zone: titlebar starts a move grab,
    /// the close button closes the toplevel, every edge or
    /// corner starts a resize grab. Returns `true` when the
    /// press landed on a frame and was consumed here.
    ///
    /// Surfaces drawn above every frame — popups, X11
    /// override-redirects, layers, IME popups — keep their
    /// clicks: when the topmost hit isn't frame territory the
    /// dispatch defers to the normal client path.
    /// Whether the topmost thing under the point is frame
    /// territory — surfaces drawn above every frame (popups,
    /// X11 override-redirects, layers, IME popups) keep their
    /// clicks and their cursors. Shared by the button path and
    /// the hover feedback so both gate identically.
    fn over_frame(&self, x: f64, y: f64) -> bool {
        match self.hit(x, y) {
            None => true,
            Some((s, _, _)) => {
                !(self.popups.iter().any(|p| p.surf.id() == s.id())
                    || self.xpopups.iter().any(|p| p.id() == s.id())
                    || self.layer_index(&s).is_some()
                    || self.im_popups.iter().any(|p| p.surf.id() == s.id()))
            }
        }
    }

    pub(crate) fn ssd_button(&mut self, x: f64, y: f64) -> bool {
        if !self.over_frame(x, y) {
            return false;
        }
        let Some((surf, zone)) = self.ssd_pick(x, y) else {
            return false;
        };
        self.raise(&surf);
        self.set_kbd_focus(Some(surf.clone()));
        let Some(sd) = surf.data::<SurfaceData>() else {
            return true; // chrome swallowed the press regardless
        };
        match zone {
            SsdZone::Close => {
                self.title_press = None;
                if let Some(tl) = sd.xdg_tl.lock().unwrap().as_ref() {
                    tl.close();
                }
            }
            SsdZone::Title => {
                // Double-click on the titlebar toggles maximize —
                // the universal chrome gesture every desktop has.
                // The second press must not start another move
                // grab or the toggle would drag the window it
                // just resized.
                let now = std::time::Instant::now();
                let dbl = self
                    .title_press
                    .as_ref()
                    .is_some_and(|&(ref id, t, px, py)| {
                        *id == surf.id()
                            && now.duration_since(t).as_millis() < 400
                            && (px as f64 - x).abs() < 8.0
                            && (py as f64 - y).abs() < 8.0
                    });
                if dbl {
                    self.title_press = None;
                    let maxed = sd
                        .tl_states
                        .lock()
                        .unwrap()
                        .contains(&xdg_toplevel::State::Maximized);
                    self.set_maximized_state(sd, !maxed);
                    self.damage_everything();
                    return true;
                }
                self.title_press = Some((surf.id(), now, x as i32, y as i32));
                let (wx, wy) = *sd.pos.lock().unwrap();
                self.grab = Some(super::seat::Grab {
                    surf,
                    kind: super::seat::GrabKind::Move {
                        dx: x - wx as f64,
                        dy: y - wy as f64,
                    },
                    touch: None,
                });
            }
            zone => {
                // A press on any non-title zone ends a pending
                // double-click window.
                self.title_press = None;
                let (wx, wy) = *sd.pos.lock().unwrap();
                let (ww, wh) = self.surf_size(sd);
                // Resizing flag on the toplevel like the
                // client-driven path — the grab release sends
                // the final non-Resizing configure.
                let mut st = sd.tl_states.lock().unwrap();
                let resizing = xdg_toplevel::State::Resizing;
                if !st.contains(&resizing) {
                    st.push(resizing);
                }
                drop(st);
                self.grab = Some(super::seat::Grab {
                    surf,
                    kind: super::seat::GrabKind::Resize {
                        edges: zone.edge(),
                        start: (wx, wy, ww, wh),
                        anchor: (x, y),
                    },
                    touch: None,
                });
            }
        }
        // The drag keeps the shape it started with — hover
        // feedback is suspended while a grab owns the pointer.
        if !matches!(zone, SsdZone::Close) {
            self.set_cursor_named(zone.grab_cursor_names());
        }
        true
    }

    /// Hover feedback for compositor chrome — runs once per
    /// frame from flush_motion so the pointer signals
    /// resizability over grips instead of staying the client
    /// arrow. Compositor-owned: ssd_cursor tracks the applied
    /// name so unchanged zones stay a no-op (no cursor_gen bump,
    /// no hwcursor re-upload per frame) and leaving the frame
    /// revokes the image without stomping a client-set shape.
    pub(crate) fn ssd_hover_cursor(&mut self, x: f64, y: f64) {
        let names = if self.over_frame(x, y) {
            self.ssd_pick(x, y).map(|(_, z)| z.cursor_names())
        } else {
            None
        };
        match names {
            Some(n) => self.set_cursor_named(n),
            None => {
                if self.ssd_cursor.take().is_some() {
                    self.cursor_img = None;
                    self.cursor_gen += 1;
                    let (px, py) = (self.ptr_pos.0 as i32, self.ptr_pos.1 as i32);
                    self.damage.push((px - 64, py - 64, 128, 128));
                    self.dirty = true;
                }
            }
        }
    }

    /// Set the themed cursor by name list (first hit wins) and
    /// mark the image compositor-owned. No-ops while the same
    /// glyph is already up. A theme miss releases ownership so
    /// the default arrow returns instead of a stale zone glyph.
    fn set_cursor_named(&mut self, names: &[&str]) {
        let px = self.cursor_px();
        for name in names {
            let key = (name.to_string(), px);
            let img = self
                .cursor_cache
                .entry(key)
                .or_insert_with(|| crate::xcursor::load(name, px))
                .clone();
            if let Some(img) = img {
                if self.ssd_cursor.as_deref() == Some(*name) && self.cursor_img.is_some() {
                    return; // same chrome glyph already up — nothing to do
                }
                self.cursor_img = Some(img);
                self.cursor_hidden = None;
                self.ssd_cursor = Some(name.to_string());
                self.cursor_gen += 1;
                // A 128px rect at the pointer covers the old and
                // new glyph.
                let (px, py) = (self.ptr_pos.0 as i32, self.ptr_pos.1 as i32);
                self.damage.push((px - 64, py - 64, 128, 128));
                self.dirty = true;
                return;
            }
        }
        // No theme image for this shape — drop our claim so a
        // stale zone cursor can't linger.
        if self.ssd_cursor.take().is_some() {
            self.cursor_img = None;
            self.cursor_gen += 1;
        }
    }

    /// The frame's draw slots, emitted just before the window's
    /// own surface item so content paints over the frame's
    /// center. Three quads: the whole decorated extent in
    /// border color (the visible border is what the other two
    /// rects leave uncovered), the titlebar band in the
    /// focus-dependent color, and the close button.
    pub(crate) fn ssd_fills(&self, surf: &WlSurface) -> Vec<SceneItem> {
        let Some(sd) = surf.data::<SurfaceData>() else {
            return Vec::new();
        };
        if !self.ssd_on(sd) {
            return Vec::new();
        }
        let (dx, dy, dw, dh) = self.ssd_rect(sd);
        let focused = self.kbd_focus.as_ref().is_some_and(|f| f.id() == surf.id());
        let title_c = if focused { TITLE_ON } else { TITLE_OFF };
        let (bx, by, bw, bh) = Self::ssd_btn((dx, dy, dw, dh));
        vec![
            SceneItem::Fill {
                x: dx,
                y: dy,
                w: dw,
                h: dh,
                rgba: BORDER_C,
            },
            SceneItem::Fill {
                x: dx,
                y: dy,
                w: dw,
                h: TITLE_H,
                rgba: title_c,
            },
            SceneItem::Fill {
                x: bx,
                y: by,
                w: bw,
                h: bh,
                rgba: BTN_C,
            },
        ]
    }
}
