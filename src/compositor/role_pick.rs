// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Role-path pick for a surface whose shown buffer just
//! changed — the tail of every commit that lands pixels.
//!
//! Shared by all three landing paths: the direct commit
//! (surface_dispatch::commit_apply), the sync-fence stash
//! release (sync_wait::stash_apply) and the fifo/commit-timing
//! stash release (fifo::pace_land). A window whose first frame
//! waited on a fence must map exactly as if the commit had
//! passed the gate at once — without this the surface owns
//! pixels nobody ever sees: it never joins the order, hit
//! testing or focus, and a static window stays invisible
//! forever.

use wayland_server::protocol::wl_surface;
use wayland_server::Resource;

use super::{CompState, SurfaceData};

impl CompState {
    /// Install the surface into its role path once it owns a
    /// shown buffer: layer surfaces run their configure/ack
    /// cascade, X11 override-redirects float at their X11
    /// geometry, real window roles join the order through
    /// map_window, and aux surfaces (cursor images, drag
    /// icons) only raise their mapped flag. Every branch is
    /// idempotent — steady-state commits re-run this pick on
    /// each frame without effect.
    pub(crate) fn role_pick(&mut self, surf: &wl_surface::WlSurface, data: &SurfaceData) {
        let shown = data.shown_buf.lock().unwrap().is_some();
        if !shown {
            return;
        }
        let was_mapped = data.mapped.load(std::sync::atomic::Ordering::SeqCst);
        let cursor = data.is_cursor.load(std::sync::atomic::Ordering::SeqCst);
        let is_popup = self.popups.iter().any(|p| p.surf.id() == surf.id());
        let is_xpopup = self.xwin_or(surf);
        if self.layer_index(surf).is_some() {
            // Layer surfaces map through their own
            // configure/ack handshake — never through the
            // toplevel cascade.
            self.commit_layer(surf);
        } else if is_xpopup {
            // X11 override-redirect: floats at its X11
            // geometry, never joins order or tiling.
            self.map_xpopup(surf);
        } else if !cursor && !is_popup && Self::has_window_role(data) {
            self.map_window(surf);
        } else {
            // Aux surface (cursor image, drag icon, …) —
            // has content but no window role; it never
            // joins the order, hit-testing or focus.
            data.mapped.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        // A menu that materializes under the RESTING pointer
        // owns the focus from its first frame — waiting for the
        // next motion event would leave the menu hoverless
        // until the user twitches, which is exactly the
        // "menu only reacts once I move" failure. Re-evaluate
        // at the map transition only; steady-state commits
        // leave the enter/leave stream alone.
        if !was_mapped
            && (is_popup || is_xpopup)
            && data.mapped.load(std::sync::atomic::Ordering::SeqCst)
        {
            let (px, py) = self.ptr_pos;
            self.ptr_enter(px, py);
        }
    }
}
