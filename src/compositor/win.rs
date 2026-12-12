// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Window management — stacking-order operations, focus cycling
//! and the per-output tiling policy.
//!
//! Tiling contract: a window belongs to the output containing its
//! position and tiles strictly inside that output's rect — tiled
//! windows never cross monitor boundaries (floating ones may).

use tracing::info;
use wayland_protocols::xdg::shell::server::xdg_toplevel;
use wayland_server::protocol::wl_surface;
use wayland_server::Resource;

use super::{CompState, SurfaceData};

impl CompState {
    /// Alt-Tab — rotate the bottom normal surface to the top and
    /// hand it the keyboard focus. Cursor-role surfaces never take
    /// part: they are not windows.
    pub fn cycle_focus(&mut self) {
        self.prune_dead();
        // A window participates only while visible — cycling to a
        // minimized one would focus a surface that isn't drawn.
        // Snapshot the visible workspace ids once — the closure
        // below can't borrow self while order mutates.
        let visible_ws: Vec<u8> = self
            .layout
            .outputs
            .values()
            .filter(|o| o.enabled)
            .map(|o| o.ws)
            .collect();
        let focusable = |s: &wl_surface::WlSurface| {
            s.data::<SurfaceData>()
                .map(|sd| {
                    !sd.is_cursor.load(std::sync::atomic::Ordering::SeqCst)
                        && !sd.minimized.load(std::sync::atomic::Ordering::SeqCst)
                        && visible_ws.contains(&*sd.ws.lock().unwrap())
                })
                .unwrap_or(false)
        };
        let pos = self.order.iter().position(&focusable);
        if let Some(idx) = pos {
            let s = self.order.remove(idx);
            self.order.push(s);
            self.restack_transients();
        }
        let top = self.order.iter().rev().find(|s| focusable(s)).cloned();
        self.set_kbd_focus(top);
        self.damage_everything();
    }

    /// Live floating↔tiling flip for the output under the
    /// pointer — every monitor owns its policy independently
    /// ("this screen tiles"), never a global mode. apply_layout
    /// then tiles the flipped-to-tiling output and restores
    /// floating geometry on a flipped-to-floating one.
    /// Ask the focused window to close — the same polite
    /// xdg_toplevel.close the titlebar button sends, reachable
    /// from the keyboard so it works in the city, where windows
    /// have no 2D titlebar. The client decides (unsaved-changes
    /// dialogs stay possible); once it unmaps, its tower
    /// disappears with it.
    pub fn close_focused(&mut self) {
        let Some(s) = self.kbd_focus.clone() else {
            return;
        };
        if let Some(sd) = s.data::<SurfaceData>() {
            if let Some(tl) = sd.xdg_tl.lock().unwrap().as_ref() {
                tl.close();
            }
        }
    }

    pub fn toggle_layout(&mut self) {
        let (px, py) = (self.ptr_pos.0 as i32, self.ptr_pos.1 as i32);
        let Some(name) = self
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
            .or_else(|| {
                self.layout
                    .outputs
                    .values()
                    .find(|o| o.primary && o.enabled)
            })
            .map(|o| o.name.clone())
        else {
            return;
        };
        let Some(out) = self.layout.outputs.get_mut(&name) else {
            return;
        };
        out.policy = out.policy.toggle();
        info!(output = %name, policy = ?out.policy, "layout policy switched");
        self.apply_layout();
        self.flush_clients();
    }

    /// Re-apply user settings to the live layout — called at
    /// startup and on every config reload (bindings.conf changed
    /// under us). Primary flips only the flag: positions stay
    /// where output-management or auto-layout put them — a flag
    /// change must never clobber a user-arranged monitor setup.
    /// Policies: explicit `policy.<name>` wins, else the
    /// `policy =` all-monitors default; outputs the config says
    /// nothing about keep their runtime policy.
    pub fn apply_cfg(&mut self) {
        if let Some(p) = self.cfg.primary.clone() {
            if self.layout.outputs.contains_key(&p) {
                for o in self.layout.outputs.values_mut() {
                    o.primary = o.name == p;
                }
            }
        }
        let def = self.cfg.default_policy;
        if let Some(pol) = def {
            // The configured default also becomes the layout's
            // baseline — outputs added later inherit it even if
            // they have no explicit config entry.
            self.layout.policy = pol;
        }
        for (name, o) in self.layout.outputs.iter_mut() {
            if let Some(pol) = self.cfg.out_policy.get(name).copied().or(def) {
                o.policy = pol;
            }
        }
    }

    /// The window runs fullscreen — xdg state on native clients,
    /// _NET_WM_STATE_FULLSCREEN mirrored for X windows. Games and
    /// players stay out of the tiling grid by contract.
    pub(crate) fn is_fullscreen(&self, surf: &wl_surface::WlSurface) -> bool {
        let Some(sd) = surf.data::<SurfaceData>() else {
            return false;
        };
        if sd
            .tl_states
            .lock()
            .unwrap()
            .contains(&xdg_toplevel::State::Fullscreen)
        {
            return true;
        }
        if let Some(wid) = *sd.xwin.lock().unwrap() {
            return self.xwins.get(&wid).map(|x| x.fullscreen).unwrap_or(false);
        }
        false
    }

    /// Hand a window back to the floating world: clear its tile
    /// flag and restore either the saved geometry (policy switch
    /// — the window returns to where the user last floated it)
    /// or just the natural size (drag-out — it stays where the
    /// user dropped it).
    fn float_restore(&mut self, surf: &wl_surface::WlSurface, restore_pos: bool) {
        let Some(sd) = surf.data::<SurfaceData>() else {
            return;
        };
        sd.tiled.store(false, std::sync::atomic::Ordering::SeqCst);
        if let Some(wid) = *sd.xwin.lock().unwrap() {
            if let Some(xw) = self.xwins.get_mut(&wid) {
                if let Some((x, y, w, h)) = xw.saved_geo.take() {
                    if restore_pos {
                        xw.x = x;
                        xw.y = y;
                    }
                    // The natural size always comes back — the
                    // user expects their window's own dimensions
                    // again once it leaves the grid.
                    xw.w = w;
                    xw.h = h;
                    *sd.pos.lock().unwrap() = (xw.x, xw.y);
                    self.xreqs.push(crate::xwm::XReq::Configure {
                        win: wid,
                        x: xw.x,
                        y: xw.y,
                        w: Some(w),
                        h: Some(h),
                    });
                }
            }
            return;
        }
        if restore_pos {
            if let Some(p) = sd.float_pos.lock().unwrap().take() {
                *sd.pos.lock().unwrap() = p;
            }
        }
        // Explicit 0×0 = "client chooses" — reset the stored size
        // first so configure_tl doesn't keep the tile dimensions.
        *sd.cfg_size.lock().unwrap() = (0, 0);
        crate::compositor::xdg::configure_tl(self, sd, 0, 0);
    }

    /// A move grab just released — the drop output's policy takes
    /// over the window: landing on a Tiling monitor folds it into
    /// that grid (apply_layout assigns its slot), landing a tiled
    /// window on a Floating monitor frees it at the drop point.
    pub(crate) fn drop_policy(&mut self, surf: &wl_surface::WlSurface) {
        let Some(sd) = surf.data::<SurfaceData>() else {
            return;
        };
        let tiled = sd.tiled.load(std::sync::atomic::Ordering::SeqCst);
        let Some(out) = self.output_of(surf) else {
            return;
        };
        match out.policy {
            crate::wm::LayoutPolicy::Tiling => self.apply_layout(),
            crate::wm::LayoutPolicy::Floating if tiled => {
                self.float_restore(surf, false);
            }
            _ => {}
        }
    }

    /// Mapped xdg toplevels in stacking order — cursor and aux
    /// surfaces never carry a toplevel role object.
    /// Same as toplevels, but only windows on a workspace some
    /// output shows — tiling and focus cycling live here.
    fn ws_toplevels(&self) -> Vec<wl_surface::WlSurface> {
        self.toplevels()
            .into_iter()
            .filter(|s| {
                // City citizens are no tiling material — the
                // street layout owns them, the flat arrangement
                // must never move them.
                let city = s
                    .data::<SurfaceData>()
                    .is_some_and(|sd| sd.city.load(std::sync::atomic::Ordering::SeqCst));
                !city && self.ws_visible(s)
            })
            .collect()
    }

    fn toplevels(&self) -> Vec<wl_surface::WlSurface> {
        self.order
            .iter()
            .filter(|s| {
                s.data::<SurfaceData>()
                    .map(|sd| {
                        CompState::has_window_role(sd)
                            && sd.mapped.load(std::sync::atomic::Ordering::SeqCst)
                    })
                    .unwrap_or(false)
            })
            .cloned()
            .collect()
    }

    /// The output rect containing a window — membership decides
    /// by the window's current position; fresh windows (pos 0,0)
    /// and windows straddling boundaries go to whichever output
    /// holds their center, falling back to primary.

    /// Geometry-only variant of `surf_shown_on` for surfaces that
    /// are not workspace-bound (layers, X11 override-redirect):
    /// visible wherever their rect intersects the output bounds.
    /// Minimized state does not apply to these types.
    pub(crate) fn geo_shown_on(&self, surf: &wl_surface::WlSurface, out_name: &str) -> bool {
        let Some(sd) = surf.data::<SurfaceData>() else {
            return false;
        };
        let Some(out) = self.layout.outputs.get(out_name) else {
            return false;
        };
        if !out.enabled {
            return false;
        }
        // World-domain law, geometric twin of surf_shown_on —
        // a rect can never intersect an output whose world the
        // window does not live in.
        let city = sd.city.load(std::sync::atomic::Ordering::SeqCst);
        if sd.dom_managed.load(std::sync::atomic::Ordering::SeqCst)
            && matches!(out.policy, crate::wm::LayoutPolicy::Spatial) != city
        {
            return false;
        }
        let (px, py) = *sd.pos.lock().unwrap();
        let (bw, bh) = sd
            .shown_buf
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|b| b.data::<super::BufInfo>())
            .map(|bi| (bi.w, bi.h))
            .unwrap_or((0, 0));
        if bw <= 0 || bh <= 0 {
            // Sizeless but present — rather pace it than freeze it.
            return true;
        }
        let (ox, oy) = (out.x, out.y);
        let (ow, oh) = (out.mode.0 as i32, out.mode.1 as i32);
        px + bw > ox && py + bh > oy && px < ox + ow && py < oy + oh
    }

    /// Whether `surf`'s pixels actually participate in the frame
    /// `out_name` presents — the frame-callback visibility gate.
    /// A surface counts when it is not minimized, lives on the
    /// workspace this output currently shows, and its rect
    /// intersects the output bounds. Everything else must NOT
    /// receive frame callbacks from this output's present:
    /// feeding them anyway paces clients whose content nobody
    /// sees into continuous redraws — the self-sustaining
    /// commit/present loop that burned double-digit CPU at idle.
    pub(crate) fn surf_shown_on(&self, surf: &wl_surface::WlSurface, out_name: &str) -> bool {
        let Some(sd) = surf.data::<SurfaceData>() else {
            return false;
        };
        if sd.minimized.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        let Some(out) = self.layout.outputs.get(out_name) else {
            return false;
        };
        if !out.enabled {
            return false;
        }
        // The world-domain law — the city is its own world, never
        // a view of the flat one. Spatial outputs show exactly the
        // city citizens, flat outputs exactly the flat windows,
        // and nothing crosses in either direction. For city
        // citizens the workspace and the 2D rect are both
        // meaningless — the street layout owns their presence.
        let city = sd.city.load(std::sync::atomic::Ordering::SeqCst);
        // Chrome — panels, lock screen, drag icons — is no
        // citizen of either world: it answers to its anchor,
        // not the domain law, or spatial outputs would freeze
        // every animated panel anchored there.
        if !sd.dom_managed.load(std::sync::atomic::Ordering::SeqCst) {
            return true;
        }
        if matches!(out.policy, crate::wm::LayoutPolicy::Spatial) {
            return city;
        }
        if city {
            return false;
        }
        // Workspace match — a window on another workspace never
        // lands in this output's frame, no matter the geometry.
        if *sd.ws.lock().unwrap() != out.ws {
            return false;
        }
        // Geometry intersection — the draw position formula is
        // scene()'s: pos minus CSD margin plus client offset.
        // Exactness is irrelevant here; only a clear miss may
        // exclude the surface, never a borderline overlap.
        let (px, py) = *sd.pos.lock().unwrap();
        let (gx, gy, gw, gh) = *sd.win_geom.lock().unwrap();
        let (sx, sy) = *sd.offset.lock().unwrap();
        let x = px - gx + sx;
        let y = py - gy + sy;
        let (mut w, mut h) = (gw, gh);
        if w <= 0 || h <= 0 {
            // No window geometry yet (unconfigured xdg) — fall
            // back to the shown buffer's size.
            let (bw, bh) = sd
                .shown_buf
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|b| b.data::<super::BufInfo>())
                .map(|bi| (bi.w, bi.h))
                .unwrap_or((0, 0));
            w = bw;
            h = bh;
        }
        if w <= 0 || h <= 0 {
            // Sizeless but mapped — treat as potentially visible
            // rather than starving its callbacks forever.
            return true;
        }
        let (ox, oy) = (out.x, out.y);
        let (ow, oh) = (out.mode.0 as i32, out.mode.1 as i32);
        x + w > ox && y + h > oy && x < ox + ow && y < oy + oh
    }

    /// Whether a commit on `surf` can change any pixel an output
    /// presents. Subsurfaces resolve to their root; only roots that
    /// are ordered windows are judged — layers, popups, cursors,
    /// lock surfaces and anything unknown answer true, so the gate
    /// can only ever suppress work for a window that is provably
    /// minimized, on a workspace no output shows, or off every
    /// output. Visibility transitions (workspace switch, minimize,
    /// move) raise full structural damage themselves, so skipping
    /// the damage of a hidden commit loses nothing.
    pub(crate) fn commit_visible_anywhere(&self, surf: &wl_surface::WlSurface) -> bool {
        let mut root = surf.clone();
        // Depth-bounded walk: a malformed cycle must not hang.
        for _ in 0..32 {
            let parent = root
                .data::<SurfaceData>()
                .and_then(|sd| sd.sub_parent.lock().unwrap().clone());
            match parent {
                Some(p) => root = p,
                None => break,
            }
        }
        if !self.order.iter().any(|s| s.id() == root.id()) {
            return true;
        }
        if self.session_locked() {
            return true;
        }
        self.layout
            .outputs
            .keys()
            .any(|name| self.surf_shown_on(&root, name) || self.geo_shown_on(&root, name))
    }

    pub(crate) fn output_of(&self, surf: &wl_surface::WlSurface) -> Option<crate::wm::Output> {
        let sd = surf.data::<SurfaceData>()?;
        // Popup surfaces never carry a pos of their own — their
        // chain-resolved geometry position is the only truthful
        // answer. Feeding (0,0) here parks every submenu's
        // constraint solving on the primary output's usable rect.
        let (px, py) = if self.popups.iter().any(|p| p.surf.id() == surf.id()) {
            self.geom_pos_of(surf, 0)
        } else {
            *sd.pos.lock().unwrap()
        };
        let (bw, bh) = sd
            .shown_buf
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|b| b.data::<super::BufInfo>())
            .map(|bi| (bi.w, bi.h))
            .unwrap_or((0, 0));
        let cx = px + bw / 2;
        let cy = py + bh / 2;
        self.layout
            .outputs
            .values()
            .find(|o| {
                cx >= o.x && cx < o.x + o.mode.0 as i32 && cy >= o.y && cy < o.y + o.mode.1 as i32
            })
            .cloned()
            .or_else(|| {
                self.layout
                    .outputs
                    .values()
                    .find(|o| o.primary)
                    .or_else(|| self.layout.outputs.values().next())
                    .cloned()
            })
    }

    /// Re-arrange all toplevels under each output's own policy —
    /// a window obeys the policy of the monitor holding its
    /// center: Tiling outputs slot their members into the grid,
    /// Floating outputs hand previously-tiled members their
    /// saved geometry back. Fullscreen clients sit the grid out
    /// by contract (games, video players).
    pub fn apply_layout(&mut self) {
        // The city's citizens never leave it: with no spatial
        // output left they simply wait, unseen, for a city to
        // return — a program started in the city must not
        // surface on a flat monitor. Keyboard focus must not
        // wait with them though: keystrokes would vanish into
        // a window nobody can see, so focus moves to a flat
        // window (or nowhere) while the city is away.
        if !self
            .layout
            .outputs
            .values()
            .any(|o| o.enabled && matches!(o.policy, crate::wm::LayoutPolicy::Spatial))
        {
            let focus_is_city = self
                .kbd_focus
                .as_ref()
                .and_then(|f| f.data::<SurfaceData>())
                .is_some_and(|sd| sd.city.load(std::sync::atomic::Ordering::SeqCst));
            if focus_is_city {
                let next = self
                    .order
                    .iter()
                    .rev()
                    .find(|s| {
                        s.data::<SurfaceData>().is_some_and(|sd| {
                            !sd.city.load(std::sync::atomic::Ordering::SeqCst)
                                && !sd.minimized.load(std::sync::atomic::Ordering::SeqCst)
                        }) && self.ws_visible(s)
                    })
                    .cloned();
                self.set_kbd_focus(next);
            }
        }
        self.damage_everything();
        // Only visible-workspace windows participate — hidden
        // ones hold their geometry until the workspace returns.
        let wins = self.ws_toplevels();
        // Group by the output containing each window's CENTER —
        // position decides membership, so a dragged window joins
        // the monitor it was dropped on.
        let mut groups: std::collections::BTreeMap<
            String,
            (crate::wm::LayoutPolicy, Vec<wl_surface::WlSurface>),
        > = Default::default();
        for w in &wins {
            if self.is_fullscreen(w) {
                continue;
            }
            if let Some(out) = self.output_of(w) {
                groups
                    .entry(out.name)
                    .or_insert_with(|| (out.policy, Vec::new()))
                    .1
                    .push(w.clone());
            }
        }
        for (name, (policy, members)) in groups {
            if !self.layout.outputs.contains_key(&name) {
                continue;
            }
            if matches!(
                policy,
                crate::wm::LayoutPolicy::Floating | crate::wm::LayoutPolicy::Spatial
            ) {
                // Floating and Spatial outputs don't tile — freed
                // windows get their saved floating geometry back
                // (the billboard shows a window's real buffer
                // size); already-floating ones are left exactly
                // where the user put them.
                for surf in &members {
                    let was_tiled = surf
                        .data::<SurfaceData>()
                        .map(|sd| sd.tiled.load(std::sync::atomic::Ordering::SeqCst))
                        .unwrap_or(false);
                    if was_tiled {
                        self.float_restore(surf, true);
                    }
                }
                continue;
            }
            // Layer-shell exclusive zones (panels) shrink THIS
            // output's usable rect — tiles must never slide under
            // a panel, and every window tiles inside its own
            // monitor, not the primary's.
            let rect = self.usable_rect_of(&name);
            let tiles = crate::wm::tiles(rect, members.len());
            for (surf, tile) in members.iter().zip(tiles.iter()) {
                let Some(sd) = surf.data::<SurfaceData>() else {
                    continue;
                };
                sd.tiled.store(true, std::sync::atomic::Ordering::SeqCst);
                if let Some(wid) = *sd.xwin.lock().unwrap() {
                    // X window — no xdg configure; save the pre-tile
                    // geometry once, move the X window itself and
                    // point the surface at the tile.
                    if let Some(xw) = self.xwins.get_mut(&wid) {
                        if xw.saved_geo.is_none() {
                            xw.saved_geo = Some((xw.x, xw.y, xw.w, xw.h));
                        }
                        xw.x = tile.x;
                        xw.y = tile.y;
                        xw.w = tile.w;
                        xw.h = tile.h;
                    }
                    *sd.pos.lock().unwrap() = (tile.x, tile.y);
                    self.xreqs.push(crate::xwm::XReq::Configure {
                        win: wid,
                        x: tile.x,
                        y: tile.y,
                        w: Some(tile.w),
                        h: Some(tile.h),
                    });
                } else {
                    {
                        let mut fp = sd.float_pos.lock().unwrap();
                        if fp.is_none() {
                            *fp = Some(*sd.pos.lock().unwrap());
                        }
                        // SSD frames take the tile's outer margin
                        // — the tile rect covers decoration AND
                        // content, so pos/configure shrink by
                        // titlebar + borders on every side.
                        let ssd = self.ssd_on(sd);
                        let (bx, by) =
                            (super::ssd::BORDER, super::ssd::TITLE_H + super::ssd::BORDER);
                        *sd.pos.lock().unwrap() = if ssd {
                            (tile.x + bx, tile.y + by)
                        } else {
                            (tile.x, tile.y)
                        };
                        let (cw, ch) = if ssd {
                            (
                                (tile.w as i32 - super::ssd::BORDER * 2).max(64),
                                (tile.h as i32 - super::ssd::TITLE_H - super::ssd::BORDER * 2)
                                    .max(64),
                            )
                        } else {
                            (tile.w as i32, tile.h as i32)
                        };
                        crate::compositor::xdg::configure_tl(self, sd, cw, ch);
                    }
                }
                info!(
                    output = %name,
                    x = tile.x,
                    y = tile.y,
                    w = tile.w,
                    h = tile.h,
                    "retile configure"
                );
            }
        }
        self.flush_clients();
    }
}
