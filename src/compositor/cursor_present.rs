// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Cursor-surface presentation bookkeeping — frame pacing and
//! damage for the one surface that reaches an output without
//! ever joining the scene's stacking order.
//!
//! The cursor surface is presented like any other content: the
//! hardware plane or the software composite samples it on
//! whichever output the pointer sits. wl_surface.frame is the
//! presentation clock clients pace their cursor updates against
//! — Xwayland above all serializes X cursor changes through it,
//! so a cursor surface starved of callbacks stops updating after
//! its first image: the shape the pointer entered with sticks no
//! matter where it hovers. wlroots avoids the wedge by keeping
//! the cursor inside its scene tree, whose frame_done walk
//! covers every presented surface; odin composites the cursor
//! outside the order and must drain it explicitly.

use wayland_server::Resource;

use super::CompState;

impl CompState {
    /// Name of the enabled output the pointer position falls
    /// into — the cursor's presentation surface for frame
    /// pacing. Global coordinates, same space every window
    /// rect uses.
    pub(crate) fn output_under_ptr(&self) -> Option<String> {
        let (px, py) = (self.ptr_pos.0 as i32, self.ptr_pos.1 as i32);
        self.layout
            .outputs
            .values()
            .find(|o| {
                o.enabled
                    && px >= o.x
                    && px < o.x + o.mode.0 as i32
                    && py >= o.y
                    && py < o.y + o.mode.1 as i32
            })
            .map(|o| o.name.clone())
    }

    /// Drain the cursor surface's frame callbacks when this
    /// output presents — but only if this output is where the
    /// pointer (and with it the cursor pixels) actually is.
    /// Multi-output correctness matches the toplevel rule: a
    /// surface is paced by the output presenting it, never by
    /// one it does not appear on.
    pub(crate) fn cursor_frame_done(&mut self, out_name: &str, now: u32) {
        let Some(cs) = self.cursor_surf.clone() else {
            return;
        };
        if !cs.is_alive() {
            return;
        }
        if self.output_under_ptr().as_deref() != Some(out_name) {
            return;
        }
        super::present::drain_frames_tree(&cs, now);
    }
}
