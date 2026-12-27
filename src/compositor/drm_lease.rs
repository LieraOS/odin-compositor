// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! wp_drm_lease_v1 — DRM leasing for VR compositors (Monado,
//! SteamVR) and other clients that must drive a connector
//! directly, bypassing the compositor entirely.
//!
//! Flow per spec: the device global hands out a dup of the card
//! fd plus one connector object per leaseable connector; the
//! client accumulates connectors on a lease request and submits;
//! a granted lease gets lease_fd once, a denied one gets
//! finished. The object's lifetime IS the lease lifetime —
//! destroy or client death queues a revoke, and while a
//! connector is leased the compositor must not touch its CRTC.
//!
//! The protocol layer never calls ioctls — submits and revokes
//! queue onto CompState and the backend tick executes them
//! against the real outputs, same deferred-apply discipline as
//! output-management ops.

use std::num::NonZeroU32;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Mutex;

use tracing::{info, warn};
use wayland_protocols::wp::drm_lease::v1::server::{
    wp_drm_lease_connector_v1 as dlc, wp_drm_lease_connector_v1::WpDrmLeaseConnectorV1,
    wp_drm_lease_device_v1 as dld, wp_drm_lease_device_v1::WpDrmLeaseDeviceV1,
    wp_drm_lease_request_v1 as dlr, wp_drm_lease_request_v1::WpDrmLeaseRequestV1,
    wp_drm_lease_v1 as dl, wp_drm_lease_v1::WpDrmLeaseV1,
};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

use super::CompState;

pub use wayland_protocols::wp::drm_lease::v1::server::wp_drm_lease_v1::WpDrmLeaseV1 as Lease;

/// One leaseable connector the device advertises.
#[derive(Clone)]
pub struct LeaseConn {
    /// Kernel connector name (DP-3) — connector.name event.
    pub name: String,
    /// Human description from EDID — connector.description.
    pub desc: String,
    /// Raw DRM connector object id — connector.connector_id and
    /// the handle the backend leases.
    pub raw_id: u32,
}

/// The populated device — the backend fills this once outputs
/// exist (card fd dup + connector list); the global binds read
/// it. None means no DRM device: bind still answers, but the
/// connector burst is empty and submits land as finished.
pub struct LeaseDev {
    /// Dup of the DRM card fd — the drm_fd event's payload.
    pub fd: OwnedFd,
    /// Every leaseable connector on the device.
    pub conns: Vec<LeaseConn>,
}

/// What a successful create_lease hands back — the lessee id to
/// revoke with and the conns the lease took.
#[derive(Default)]
pub struct LeaseHold {
    /// Kernel lessee id — set by the backend after create_lease.
    pub lessee: Option<NonZeroU32>,
    /// The connector raw ids this lease covers — the backend
    /// un-leases the matching outputs on revoke.
    pub conns: Vec<u32>,
    /// Whether lease_fd already went out — destroy before the
    /// backend answers must not queue a bogus revoke.
    pub granted: bool,
}

/// Connector-object udata — which advertised connector it is.
pub type ConnData = u32;
/// Request-object udata — the accumulated raw connector ids.
pub type ReqData = Mutex<Vec<u32>>;
/// Lease-object udata — backend fills it after the ioctl.
pub type HoldData = Mutex<LeaseHold>;

impl GlobalDispatch<WpDrmLeaseDeviceV1, ()> for CompState {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        client: &Client,
        resource: New<WpDrmLeaseDeviceV1>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let dev = init.init::<WpDrmLeaseDeviceV1, ()>(resource, ());
        // The device burst: drm_fd first, then every connector
        // object (each sends name/description/connector_id/done
        // at creation), then the device done. Connector objects
        // are minted in the binding client's namespace — a bare
        // dh.create_resource would never reach it.
        if let Some(d) = state.lease_dev.as_ref() {
            if let Ok(fd) = rustix::io::dup(d.fd.as_fd()) {
                dev.drm_fd(fd.as_fd());
            }
            for c in &d.conns {
                let conn = client
                    .create_resource::<WpDrmLeaseConnectorV1, ConnData, CompState>(
                        &state.dh,
                        dev.version(),
                        c.raw_id,
                    )
                    .ok();
                if let Some(conn) = conn {
                    conn.name(c.name.clone());
                    conn.description(c.desc.clone());
                    conn.connector_id(c.raw_id);
                    conn.done();
                    // Track it — a later connector unplug sends
                    // `removed` on every live object for it.
                    state.lease_conn_objs.push(conn);
                }
            }
            // Objects whose client went away carry no destructor —
            // prune dead handles so the unplug walk stays small.
            state.lease_conn_objs.retain(|c| c.is_alive());
        }
        dev.done();
    }
}

impl Dispatch<WpDrmLeaseDeviceV1, ()> for CompState {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WpDrmLeaseDeviceV1,
        request: dld::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            dld::Request::CreateLeaseRequest { id } => {
                init.init::<WpDrmLeaseRequestV1, ReqData>(id, Mutex::new(Vec::new()));
            }
            // release is a destructor — nothing else to do; the
            // device object dies with the request itself.
            dld::Request::Release => {}
            _ => {}
        }
    }
}

impl Dispatch<WpDrmLeaseConnectorV1, ConnData> for CompState {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WpDrmLeaseConnectorV1,
        _: dlc::Request,
        _: &ConnData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}

impl Dispatch<WpDrmLeaseRequestV1, ReqData> for CompState {
    fn request(
        state: &mut Self,
        client: &Client,
        res: &WpDrmLeaseRequestV1,
        request: dlr::Request,
        data: &ReqData,
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        let mut conns = data.lock().unwrap();
        match request {
            dlr::Request::RequestConnector { connector } => {
                let raw = *connector
                    .data::<ConnData>()
                    .expect("connector object without udata");
                // One device — a connector we never advertised
                // belongs to a different device entirely.
                let ours = state
                    .lease_dev
                    .as_ref()
                    .map(|d| d.conns.iter().any(|c| c.raw_id == raw))
                    .unwrap_or(false);
                if !ours {
                    dh.post_error(
                        res,
                        dlr::Error::WrongDevice as u32,
                        "connector belongs to a different lease device".into(),
                    );
                } else if conns.contains(&raw) {
                    dh.post_error(
                        res,
                        dlr::Error::DuplicateConnector as u32,
                        "connector requested twice".into(),
                    );
                } else {
                    conns.push(raw);
                }
            }
            dlr::Request::Submit { id } => {
                if conns.is_empty() {
                    dh.post_error(
                        res,
                        dlr::Error::EmptyLease as u32,
                        "lease submitted with no connectors".into(),
                    );
                    return;
                }
                let list = std::mem::take(&mut *conns);
                let lease = init.init::<WpDrmLeaseV1, HoldData>(
                    id,
                    Mutex::new(LeaseHold {
                        conns: list.clone(),
                        ..LeaseHold::default()
                    }),
                );
                // Sandboxed clients never lease DRM connectors —
                // direct scanout hardware access is a host
                // privilege. `finished` without a lease fd is the
                // protocol's own denial answer.
                if super::sandbox::sandboxed(client) {
                    lease.finished();
                    return;
                }
                info!(connectors = ?list, "drm lease request submitted");
                // The backend tick performs the ioctl against the
                // real output — grant → lease_fd, deny → finished.
                state.lease_reqs.push_back((lease, list));
            }
            _ => {}
        }
    }
}

impl Dispatch<WpDrmLeaseV1, HoldData> for CompState {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WpDrmLeaseV1,
        _: dl::Request,
        _: &HoldData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }

    /// The lease object's death revokes the kernel lease — the
    /// client's destroy, its disconnect, or a finished lease
    /// all end here; the backend tick runs the real revoke.
    fn destroyed(
        state: &mut Self,
        _: wayland_backend::server::ClientId,
        object: &WpDrmLeaseV1,
        data: &HoldData,
    ) {
        let hold = data.lock().unwrap();
        if let (Some(lessee), true) = (hold.lessee, hold.granted) {
            state.lease_kills.push((lessee, hold.conns.clone()));
        }
        // Out of the live set — a connector unplug after this
        // must not re-finish a dead object.
        state.lease_live.retain(|l| l.id() != object.id());
    }
}

/// Register the device global once outputs exist — called from
/// main after output init, when the card fd and connector list
/// are known. Dynamic globals are legal: clients get them via
/// the registry.global event.
pub fn register(state: &mut CompState, dev: LeaseDev) {
    let Some(disp) = state.display.as_ref() else {
        warn!("drm_lease: no display — device global not registered");
        return;
    };
    let handle = disp.handle();
    state.lease_dev = Some(dev);
    handle.create_global::<CompState, WpDrmLeaseDeviceV1, ()>(1, ());
    info!("drm lease device registered");
}
