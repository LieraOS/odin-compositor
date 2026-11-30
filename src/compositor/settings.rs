// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Settings-bus apply — the frame tick drains queued
//! `SettingsOp`s from the D-Bus service and applies them to the
//! live layout, same deferred-apply discipline as lease and
//! output-management ops. After applying, the published
//! snapshot is rewritten and the change signal goes out, so
//! Ragnar Settings sees every state flip — no matter whether
//! it came from D-Bus, a keybinding or a config reload.

use tracing::{info, warn};

use super::CompState;

/// One spatial-param apply — kept as its own step so the drain
/// stays readable when the spatial renderer lands (phase 2
/// reads `state.spatial_cfg`).
fn apply_spatial(state: &mut CompState, key: String, value: Option<String>) {
    match value {
        Some(v) => {
            state.spatial_cfg.insert(key.clone(), v.clone());
            if let Some(bus) = &state.settings_bus {
                bus.spatial_changed(&key, &v);
            }
            info!(key = %key, value = %v, "spatial param set");
        }
        None => {
            state.spatial_cfg.remove(&key);
            if let Some(bus) = &state.settings_bus {
                bus.spatial_changed(&key, "");
            }
            info!(key = %key, "spatial param removed");
        }
    }
    // Pull the whole parameter tree into the live camera/scene
    // state — apply is idempotent so one write refresh cheaply.
    state.spatial.apply_params(&state.spatial_cfg);
    state.damage_everything();
}

/// Drain queued settings ops + republish the snapshot — called
/// once per frame tick from every backend eventloop. Ops were
/// already validated by the D-Bus handler (from_str), so a
/// parse failure here is impossible; the log still records it.
pub fn drain(state: &mut CompState) {
    if state.settings_bus.is_none() {
        // Early-start ordering: the session bus address can
        // arrive after compositor init — one deferred retry,
        // then the drain is a no-op for the session.
        if !state.settings_bus_retried {
            state.settings_bus_retried = true;
            state.settings_bus = crate::dbus::spawn();
        }
        return;
    }
    let mut layout_dirty = false;
    // Collect first — the borrow on settings_bus ends before we
    // mutate layout.
    let ops: Vec<crate::dbus::SettingsOp> = {
        let Some(bus) = state.settings_bus.as_ref() else {
            return;
        };
        bus.ops.try_iter().collect()
    };
    for op in ops {
        match op {
            crate::dbus::SettingsOp::SetPolicy { output, policy } => {
                let Some(pol) = crate::wm::LayoutPolicy::from_str(&policy) else {
                    warn!(policy, "settings: unparseable policy slipped through");
                    continue;
                };
                let changed = match &output {
                    // None → the default baseline; existing
                    // outputs keep their own policies.
                    None => {
                        state.layout.set_policy(pol);
                        true
                    }
                    Some(name) => {
                        // "" already resolved by the handler to
                        // None; a name either hits a live output
                        // or is refused.
                        if let Some(out) = state.layout.outputs.get_mut(name.as_str()) {
                            out.policy = pol;
                            true
                        } else {
                            warn!(output = %name, "settings: policy for unknown output refused");
                            false
                        }
                    }
                };
                if changed {
                    let sig_out = output.clone().unwrap_or_default();
                    info!(output = %sig_out, policy = ?pol, "settings: policy applied");
                    if let Some(bus) = state.settings_bus.as_ref() {
                        bus.policy_changed(&sig_out, pol.as_str());
                    }
                    layout_dirty = true;
                }
            }
            crate::dbus::SettingsOp::SetSpatialParam { key, value } => {
                apply_spatial(state, key, Some(value))
            }
            crate::dbus::SettingsOp::RemoveSpatialParam { key } => apply_spatial(state, key, None),
            // Scene props are pure spatial state — no layout
            // apply, just a repaint.
            crate::dbus::SettingsOp::SetSceneProp { id, prop } => {
                info!(id = %id, "settings: scene prop set");
                state.spatial.props.insert(id, prop);
                state.damage_everything();
            }
            crate::dbus::SettingsOp::RemoveSceneProp { id } => {
                info!(id = %id, "settings: scene prop removed");
                state.spatial.props.remove(&id);
                state.damage_everything();
            }
        }
    }
    if layout_dirty {
        state.apply_layout();
        state.flush_clients();
    }
    publish(state);
}

/// Republish the snapshot — runs every tick while the bus is
/// up so keybinding toggles, hotplug and config reloads all
/// reflect in what D-Bus readers see, not just D-Bus writes.
fn publish(state: &mut CompState) {
    let Some(bus) = state.settings_bus.as_ref() else {
        return;
    };
    let mut snap = bus.snap.write().unwrap();
    snap.default_policy = state.layout.policy.as_str().to_string();
    snap.outputs = state
        .layout
        .outputs
        .iter()
        .map(|(k, o)| (k.clone(), o.policy.as_str().to_string()))
        .collect();
    snap.spatial = state.spatial_cfg.clone();
}
