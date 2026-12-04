// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! The city watcher — turns real storage locations into towers.
//!
//! What a tower MEANS here: a place the user keeps data, not a
//! block device. The home directory is a tower even though it
//! usually lives inside the root filesystem; the root filesystem
//! is a tower; every mounted drive is a tower; a plugged USB
//! stick appears as a tower the moment the system mounts it —
//! and vanishes the moment it is gone, because a city that shows
//! storage you unplugged is a lie, not a feature.
//!
//! Data source is `/proc/mounts`, re-read on a slow cadence.
//! That sounds humble, but it is exactly the right contract:
//! mount state is the kernel's truth, hotplug and unmount both
//! surface there, and no udev subscription can ever be missed
//! or leak. The watcher owns exactly the prop ids it creates
//! (the `city/` prefix) — provider-pushed props from D-Bus or
//! later Ragnar integration are never touched.

use super::math::Vec3;
use super::props::Prop;
use crate::compositor::CompState;
use std::collections::HashMap;

/// Prop id prefix owned by the watcher — everything else in
/// the scene map belongs to external providers.
const PREFIX: &str = "city/";

/// Rescan cadence — mount changes are rare, and two seconds is
/// far below human plug-in reaction time.
const SCAN_MS: u128 = 2000;

/// Tower footprint and the street geometry they line up on —
/// calibrated against the live-tested proportions (visible and
/// readable at the default camera without dwarfing billboards).
const TOWER_W: f32 = 700.0;
const TOWER_H: f32 = 2400.0;
const TOWER_D: f32 = 700.0;
const ROW_X: f32 = 1800.0;
const ROW_Z0: f32 = -3500.0;
const ROW_SPACING: f32 = 2500.0;

/// Fixed-location tint — deep translucent blue, cyan-hot edges.
const FIXED_TINT: [f32; 4] = [0.02, 0.09, 0.20, 0.19];
const FIXED_EDGE: [f32; 4] = [0.25, 0.75, 1.0, 0.9];
/// Removable media read as green-shifted — you can tell the
/// stick from the disk across the city, Gibson-panel style.
const REMOVABLE_TINT: [f32; 4] = [0.02, 0.16, 0.10, 0.19];
const REMOVABLE_EDGE: [f32; 4] = [0.25, 1.0, 0.65, 0.9];

/// One storage location the city should show, distilled from
/// /proc/mounts plus the always-present home entry.
struct Location {
    /// Stable identity — the mount target ("home", "/", or the
    /// media path). Identity survives re-scans; the slot index
    /// a tower occupies is assigned once per identity and never
    /// reshuffled by later plug events.
    id: String,
    /// Removable media (anything mounted under the user-media
    /// directories) — drives the tint and is the hotplug set.
    removable: bool,
}

/// Read /proc/mounts and distill the city-worthy locations.
/// Real filesystems only: source is a /dev node, target is the
/// root or a user-media path. Pseudo filesystems, boot noise
/// and system infrastructure never become towers. Home is
/// always present — it is the user's centre regardless of how
/// the disks are partitioned.
fn scan_locations() -> Vec<Location> {
    let mut out = vec![Location {
        id: "home".into(),
        removable: false,
    }];
    let Ok(mounts) = std::fs::read_to_string("/proc/mounts") else {
        return out;
    };
    for line in mounts.lines() {
        let mut f = line.split_whitespace();
        let (Some(src), Some(target)) = (f.next(), f.next()) else {
            continue;
        };
        if !src.starts_with("/dev/") {
            continue;
        }
        let removable = target.starts_with("/run/media/") || target.starts_with("/media/");
        if target == "/" {
            out.push(Location {
                id: "/".into(),
                removable: false,
            });
        } else if removable {
            // Kernel escapes spaces and friends in mountpoint
            // paths (\040 etc.) — identity stability matters
            // more than display beauty here, so keep the raw
            // form: the id is never user-visible as text yet.
            out.push(Location {
                id: target.to_string(),
                removable: true,
            });
        }
    }
    out
}

/// Where tower `slot` stands — pairs alternating street sides
/// marching into depth, the Gibson avenue. Slot assignment is
/// persistent per location id (kept in the spatial state), so
/// plugging a stick never reshuffles the existing skyline.
fn slot_pos(slot: usize) -> Vec3 {
    let side = (slot % 2) as f32 * 2.0 - 1.0;
    let row = (slot / 2) as f32;
    [side * ROW_X, 0.0, ROW_Z0 - row * ROW_SPACING]
}

/// Compose the prop for one location — geometry from its slot,
/// appearance from its kind.
fn tower_prop(pos: Vec3, removable: bool) -> Prop {
    Prop {
        pos,
        size: [TOWER_W, TOWER_H, TOWER_D],
        tint: if removable { REMOVABLE_TINT } else { FIXED_TINT },
        edge: if removable { REMOVABLE_EDGE } else { FIXED_EDGE },
    }
}

/// Reconcile the scene with reality — the watcher heart. Runs
/// inside `spatial_tick` but does its own cadence: scan, diff
/// against the owned prefix set, add new towers at their stable
/// slots, drop towers whose location vanished (the unplug
/// safety rule), leave everything external untouched.
pub fn refresh(state: &mut CompState) {
    if state.spatial.city_scan_at.elapsed().as_millis() < SCAN_MS {
        return;
    }
    state.spatial.city_scan_at = std::time::Instant::now();

    let locations = scan_locations();
    let wanted: HashMap<String, bool> = locations
        .iter()
        .map(|l| (l.id.clone(), l.removable))
        .collect();

    // Vanished locations drop out — id prefix-scoped so only
    // the watcher's own towers are ever removed here.
    let gone: Vec<String> = state
        .spatial
        .props
        .keys()
        .filter(|k| {
            k.starts_with(PREFIX) && !wanted.contains_key(k.trim_start_matches(PREFIX))
        })
        .cloned()
        .collect();
    for id in &gone {
        state.spatial.props.remove(id);
        state.spatial.city_slots.remove(id.trim_start_matches(PREFIX));
    }

    // New locations take the lowest free slot — stable forever
    // after, so the skyline grows but never jumps around.
    let mut added = 0usize;
    for loc in &locations {
        let key = format!("{PREFIX}{}", loc.id);
        if state.spatial.props.contains_key(&key) {
            continue;
        }
        added += 1;
        let mut slot = 0usize;
        while state.spatial.city_slots.values().any(|s| *s == slot) {
            slot += 1;
        }
        state.spatial.city_slots.insert(loc.id.clone(), slot);
        state.spatial.props.insert(key, tower_prop(slot_pos(slot), loc.removable));
    }

    // Any change at all invalidates the frame — the city is
    // visible even when nothing else moves. Tracked exactly:
    // a same-scan swap keeps the prop count stable, so length
    // comparison alone would miss it.
    if !gone.is_empty() || added > 0 {
        state.damage_everything();
    }
}
