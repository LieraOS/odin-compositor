// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Jörg Schröder

//! Per-output presentation counters, logged once per window at info
//! level. One line every few seconds per output — never per frame —
//! so the log shows how each monitor was presented (full or partial
//! copies, flip denials, direct scanout) while another output is busy.

use std::time::{Duration, Instant};

/// Length of one reporting window.
const WINDOW: Duration = Duration::from_secs(5);

/// Counters for one output over the current window.
pub(crate) struct OutputStats {
    window_start: Instant,
    presents: u32,
    partial: u32,
    full: u32,
}

impl OutputStats {
    pub(crate) fn new() -> Self {
        Self {
            window_start: Instant::now(),
            presents: 0,
            partial: 0,
            full: 0,
        }
    }

    /// Record one successful present. `partial` is true when only a
    /// clipped region was copied (or a bare flip ran); `flip_denials`
    /// and `direct` are sampled at the time of the call.
    pub(crate) fn record(&mut self, output: &str, partial: bool, flip_denials: u32, direct: bool) {
        self.presents += 1;
        if partial {
            self.partial += 1;
        } else {
            self.full += 1;
        }
        if self.window_start.elapsed() >= WINDOW {
            tracing::info!(
                output,
                presents = self.presents,
                partial = self.partial,
                full = self.full,
                flip_denials,
                direct,
                "output present stats"
            );
            *self = Self::new();
        }
    }
}
