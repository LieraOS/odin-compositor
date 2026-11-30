// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! D-Bus settings interface — the neutral channel every
//! settings component (Ragnar Settings today, anything else
//! tomorrow) talks to. Per the project's decoupling rule the
//! bus exposes compositor STATE, never internals: wire strings
//! map through `wm::LayoutPolicy`'s from_str/as_str contract.
//!
//! Topology: a dedicated thread owns the zbus connection and
//! serves `org.liera.Odin.Settings` at /org/liera/Odin.
//! Handlers never touch CompState — reads go to a published
//! `SettingsSnap` snapshot (Arc<RwLock>, refreshed by the
//! compositor), writes enqueue `SettingsOp`s the frame tick
//! drains and applies. Change signals emit from the apply
//! side through a cloned async Connection + zbus::block_on —
//! emitting is rare (user-driven) and signals are small.

use std::collections::{BTreeMap, HashMap};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, RwLock};

use tracing::{info, warn};

/// Object path + interface name of the settings service.
pub const PATH: &str = "/org/liera/Odin";
pub const IFACE: &str = "org.liera.Odin.Settings";
/// Well-known bus name — the primary session compositor owns
/// it; a nested test instance that can't claim it just runs
/// without the service (logged, never fatal).
pub const NAME: &str = "org.liera.Odin";

/// The published settings view — CompState rewrites this after
/// every change; D-Bus handlers read only here.
#[derive(Default)]
pub struct SettingsSnap {
    /// Baseline policy for outputs without an override.
    pub default_policy: String,
    /// Live per-output policies (connector name → wire string).
    pub outputs: BTreeMap<String, String>,
    /// Spatial-mode parameters (phase-3 editor surface) — a
    /// free-form key→value tree the spatial renderer consumes.
    pub spatial: BTreeMap<String, String>,
}

/// A write the D-Bus side validated and queued — the frame
/// tick applies it to the live layout.
pub enum SettingsOp {
    /// Set the layout policy: `None` = the default baseline,
    /// `Some(output)` = that connector's own policy.
    SetPolicy {
        output: Option<String>,
        policy: String,
    },
    /// Set one spatial-mode parameter.
    SetSpatialParam { key: String, value: String },
    /// Remove one spatial-mode parameter (back to default).
    RemoveSpatialParam { key: String },
    /// Push or replace a scene prop (a city object — the
    /// provider owns its meaning entirely).
    SetSceneProp {
        id: String,
        prop: crate::compositor::spatial::props::Prop,
    },
    /// Remove a scene prop.
    RemoveSceneProp { id: String },
}

/// The compositor-side handle: snapshot + ops receiver +
/// the connection used to emit change signals.
pub struct SettingsBus {
    /// Shared snapshot the handlers read.
    pub snap: Arc<RwLock<SettingsSnap>>,
    /// Queued writes — drained by the frame tick.
    pub ops: Receiver<SettingsOp>,
    conn: zbus::Connection,
}

impl SettingsBus {
    /// Emit a signal — called from the compositor thread on
    /// actual applies (rare); block_on is safe here because
    /// this thread is not a zbus executor.
    fn emit(&self, member: &'static str, body: (&str, &str)) {
        let conn = self.conn.clone();
        let res = zbus::block_on(conn.emit_signal(None::<&str>, PATH, IFACE, member, &body));
        if let Err(e) = res {
            warn!(member, error = %e, "settings signal emit failed");
        }
    }

    /// PolicyChanged(output, policy) — output "" means the
    /// default baseline changed.
    pub fn policy_changed(&self, output: &str, policy: &str) {
        self.emit("PolicyChanged", (output, policy));
    }

    /// SpatialParamChanged(key, value) — value "" means the
    /// key was removed.
    pub fn spatial_changed(&self, key: &str, value: &str) {
        self.emit("SpatialParamChanged", (key, value));
    }

    /// PropActivated(id) — the user clicked a pushed scene
    /// object; the provider decides what that means (fly to,
    /// open, expand).
    pub fn prop_activated(&self, id: &str) {
        let conn = self.conn.clone();
        let res = zbus::block_on(conn.emit_signal(None::<&str>, PATH, IFACE, "PropActivated", &id));
        if let Err(e) = res {
            warn!(error = %e, "prop-activated signal emit failed");
        }
    }
}

/// The object served at /org/liera/Odin — handlers are pure:
/// reads hit the snapshot, writes validate + enqueue.
struct OdinSettings {
    snap: Arc<RwLock<SettingsSnap>>,
    ops: SyncSender<SettingsOp>,
}

fn bad_policy(v: &str) -> zbus::fdo::Error {
    zbus::fdo::Error::InvalidArgs(format!(
        "unknown layout policy '{v}' — valid: {}",
        crate::wm::LayoutPolicy::all_str().join(", ")
    ))
}

#[zbus::interface(name = "org.liera.Odin.Settings")]
impl OdinSettings {
    /// Every valid layout-policy wire name — settings UIs
    /// populate choices from this instead of hardcoding.
    async fn layout_policies(&self) -> Vec<String> {
        crate::wm::LayoutPolicy::all_str()
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    /// Baseline policy (applies to outputs without override).
    #[zbus(property)]
    async fn default_policy(&self) -> String {
        self.snap.read().unwrap().default_policy.clone()
    }

    #[zbus(property)]
    async fn set_default_policy(&self, policy: &str) -> zbus::fdo::Result<()> {
        if crate::wm::LayoutPolicy::from_str(policy).is_none() {
            return Err(bad_policy(policy));
        }
        self.enqueue(SettingsOp::SetPolicy {
            output: None,
            policy: policy.into(),
        })
    }

    /// The live policy of one output ("" if the output or its
    /// override doesn't exist — the default then applies).
    async fn policy(&self, output: &str) -> String {
        let snap = self.snap.read().unwrap();
        snap.outputs
            .get(output)
            .cloned()
            .unwrap_or_else(|| snap.default_policy.clone())
    }

    /// Set one output's policy — "" as output selects the
    /// primary. The policy applies to that connector only.
    async fn set_policy(&self, output: &str, policy: &str) -> zbus::fdo::Result<()> {
        if crate::wm::LayoutPolicy::from_str(policy).is_none() {
            return Err(bad_policy(policy));
        }
        let out = if output.is_empty() {
            None
        } else {
            Some(output.to_string())
        };
        self.enqueue(SettingsOp::SetPolicy {
            output: out,
            policy: policy.into(),
        })
    }

    /// All live outputs and their policies — settings UIs
    /// build the per-monitor list from this.
    async fn outputs(&self) -> HashMap<String, String> {
        self.snap
            .read()
            .unwrap()
            .outputs
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// The whole spatial parameter tree.
    async fn spatial_params(&self) -> HashMap<String, String> {
        self.snap
            .read()
            .unwrap()
            .spatial
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Push or replace a scene prop — the city objects the
    /// provider draws into the world (directory towers, slabs).
    /// Fields: x,y,z anchor (centre-x / base-y / centre-z),
    /// w,h,d extents, color=#rrggbb(aa) face tint,
    /// edge=#rrggbb(aa) wireframe tint. Unknown fields pass.
    async fn set_scene_prop(
        &self,
        id: &str,
        fields: HashMap<String, String>,
    ) -> zbus::fdo::Result<()> {
        if id.is_empty() || id.len() > 128 {
            return Err(zbus::fdo::Error::InvalidArgs(
                "prop id must be 1..=128 chars".into(),
            ));
        }
        let prop = crate::compositor::spatial::props::parse(&fields)
            .map_err(zbus::fdo::Error::InvalidArgs)?;
        self.enqueue(SettingsOp::SetSceneProp {
            id: id.into(),
            prop,
        })
    }

    /// Remove a scene prop — a missing id is a no-op, not an
    /// error (provider and compositor can disagree briefly).
    async fn remove_scene_prop(&self, id: &str) -> zbus::fdo::Result<()> {
        self.enqueue(SettingsOp::RemoveSceneProp { id: id.into() })
    }

    /// Set one spatial parameter — empty value removes it.
    async fn set_spatial_param(&self, key: &str, value: &str) -> zbus::fdo::Result<()> {
        if key.is_empty() || key.len() > 128 || value.len() > 4096 {
            return Err(zbus::fdo::Error::InvalidArgs(
                "key must be 1..=128 chars, value ≤4096".into(),
            ));
        }
        if value.is_empty() {
            self.enqueue(SettingsOp::RemoveSpatialParam { key: key.into() })
        } else {
            self.enqueue(SettingsOp::SetSpatialParam {
                key: key.into(),
                value: value.into(),
            })
        }
    }

    /// Emitted when a policy apply lands — `output` "" means
    /// the default baseline changed.
    #[zbus(signal)]
    async fn policy_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        output: &str,
        policy: &str,
    ) -> zbus::Result<()>;

    /// Emitted when a spatial parameter apply lands — `value`
    /// "" means the key was removed.
    #[zbus(signal)]
    async fn spatial_param_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        key: &str,
        value: &str,
    ) -> zbus::Result<()>;

    /// Emitted when the user clicks a scene prop — the provider
    /// reacts (fly-to, open, expand).
    #[zbus(signal)]
    async fn prop_activated(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        id: &str,
    ) -> zbus::Result<()>;
}

impl OdinSettings {
    /// Bounded enqueue — a jammed compositor turns the setter
    /// call into a D-Bus error instead of blocking the handler.
    fn enqueue(&self, op: SettingsOp) -> zbus::fdo::Result<()> {
        self.ops
            .try_send(op)
            .map_err(|_| zbus::fdo::Error::Failed("compositor busy — try again".into()))
    }
}

/// Spawn the settings service — returns the compositor-side
/// handle or None when the session bus is unreachable or the
/// well-known name is taken (a nested test instance just runs
/// without it). The connection lives on a dedicated thread;
/// handlers run on zbus's internal executor and only ever
/// touch the Arc'd snapshot / the ops channel.
pub fn spawn() -> Option<SettingsBus> {
    let snap = Arc::new(RwLock::new(SettingsSnap::default()));
    let (tx, rx) = mpsc::sync_channel(64);
    let snap2 = snap.clone();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Option<zbus::Connection>>(1);
    std::thread::Builder::new()
        .name("odin-dbus".into())
        .spawn(move || {
            let res: zbus::Result<zbus::Connection> = zbus::block_on(async {
                let conn = zbus::Connection::session().await?;
                conn.object_server()
                    .at(
                        PATH,
                        OdinSettings {
                            snap: snap2,
                            ops: tx,
                        },
                    )
                    .await?;
                conn.request_name(NAME).await?;
                Ok(conn)
            });
            match res {
                Ok(conn) => {
                    info!("dbus settings service up: {} {}", NAME, PATH);
                    let _ = ready_tx.send(Some(conn));
                    // Park — the internal executor threads serve
                    // requests; the thread stays alive to own them.
                    loop {
                        std::thread::park();
                    }
                }
                Err(e) => {
                    warn!(error = %e, "dbus settings service unavailable");
                    let _ = ready_tx.send(None);
                }
            }
        })
        .ok()?;
    let conn = ready_rx.recv().ok()??;
    Some(SettingsBus {
        snap,
        ops: rx,
        conn,
    })
}
