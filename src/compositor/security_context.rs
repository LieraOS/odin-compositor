// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! wp_security_context_v1 — sandbox-engine security contexts.
//!
//! A sandbox engine (flatpak, snap) hands us a *listening* socket
//! it already bound; clients connecting through it carry the
//! context metadata (sandbox_engine, app_id, instance_id) on their
//! CData for the connection's whole life. The compositor can then
//! group or restrict sandboxed clients — transient seats and other
//! privileged protocols key off this identity.
//!
//! Semantics per spec: set_* fields are write-once (already_set),
//! commit() is one-shot (any later request but destroy is
//! already_used), the fd must be a listening socket
//! (invalid_listen_fd), and a client that itself connected through
//! a context socket may not nest another (nested).

use std::os::fd::{AsFd, OwnedFd};
use std::sync::Mutex;

use tracing::info;
use wayland_protocols::wp::security_context::v1::server::{
    wp_security_context_manager_v1 as scm,
    wp_security_context_manager_v1::WpSecurityContextManagerV1, wp_security_context_v1 as sc,
    wp_security_context_v1::WpSecurityContextV1,
};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New};

use super::{CData, CompState};

pub use wayland_protocols::wp::security_context::v1::server::wp_security_context_manager_v1::WpSecurityContextManagerV1 as WpSecurityContextManager;

/// Attached context metadata — cloned into the CData of every
/// client accepted through the context's socket.
#[derive(Clone, Debug)]
pub struct SecurityContext {
    /// Reverse-DNS sandbox engine ("org.flatpak").
    pub sandbox_engine: String,
    /// Opaque, engine-specific application id (may be empty when
    /// the engine does not require it).
    pub app_id: String,
    /// Opaque, engine-specific per-instance id.
    pub instance_id: String,
}

/// Mutable half of the object udata — the pending record a
/// client fills with set_* until commit hands the fd to the
/// accept queue.
#[derive(Default)]
pub struct PendingInner {
    /// The client's listening socket — taken by commit into the
    /// accept queue, dropped unused if the object dies first.
    fd: Option<OwnedFd>,
    /// Hangup signal fd — the backend stops accepting on this
    /// listener once close_fd reports POLLHUP (spec: acceptance
    /// outlives even the engine client's disconnect).
    close_fd: Option<OwnedFd>,
    engine: Option<String>,
    app: Option<String>,
    inst: Option<String>,
    committed: bool,
}

/// Object udata — Mutex-wrapped like every shared record on
/// this compositor's dispatch objects.
pub type PendingCtx = Mutex<PendingInner>;

impl PendingInner {
    /// Write-once setter shared by all three metadata fields —
    /// post-commit calls raise already_used, second writes raise
    /// already_set, both on the context object itself.
    fn set_once(
        slot: &mut Option<String>,
        committed: bool,
        value: String,
        obj: &WpSecurityContextV1,
        dh: &DisplayHandle,
    ) {
        if committed {
            dh.post_error(
                obj,
                sc::Error::AlreadyUsed as u32,
                "context already committed".into(),
            );
        } else if slot.is_some() {
            dh.post_error(
                obj,
                sc::Error::AlreadySet as u32,
                "metadata already set".into(),
            );
        } else {
            *slot = Some(value);
        }
    }
}

impl GlobalDispatch<WpSecurityContextManagerV1, ()> for CompState {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WpSecurityContextManagerV1>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init::<WpSecurityContextManagerV1, ()>(resource, ());
    }
}

impl Dispatch<WpSecurityContextManagerV1, ()> for CompState {
    fn request(
        _: &mut Self,
        client: &Client,
        res: &WpSecurityContextManagerV1,
        request: scm::Request,
        _: &(),
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            scm::Request::CreateListener {
                listen_fd,
                close_fd,
                id,
            } => {
                // Nested contexts are forbidden — a client that
                // arrived through a context socket must not wrap
                // further clients (privilege-escalation guard).
                if client
                    .get_data::<CData>()
                    .and_then(|d| d.ctx.as_ref())
                    .is_some()
                {
                    dh.post_error(
                        res,
                        scm::Error::Nested as u32,
                        "clients with a security context cannot nest another".into(),
                    );
                    return;
                }
                // The fd must be a bound, listening socket —
                // SO_ACCEPTCONN is the kernel's own verdict.
                let listening =
                    rustix::net::sockopt::socket_acceptconn(&listen_fd).unwrap_or(false);
                if !listening {
                    dh.post_error(
                        res,
                        scm::Error::InvalidListenFd as u32,
                        "listen_fd is not a listening socket".into(),
                    );
                    return;
                }
                init.init::<WpSecurityContextV1, PendingCtx>(
                    id,
                    Mutex::new(PendingInner {
                        fd: Some(listen_fd),
                        close_fd: Some(close_fd),
                        ..PendingInner::default()
                    }),
                );
                info!("security context listener created");
            }
            scm::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<WpSecurityContextV1, PendingCtx> for CompState {
    fn request(
        state: &mut Self,
        _: &Client,
        res: &WpSecurityContextV1,
        request: sc::Request,
        data: &PendingCtx,
        dh: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let mut p = data.lock().unwrap();
        let committed = p.committed;
        match request {
            sc::Request::SetSandboxEngine { name } => {
                PendingInner::set_once(&mut p.engine, committed, name, res, dh);
            }
            sc::Request::SetAppId { app_id } => {
                PendingInner::set_once(&mut p.app, committed, app_id, res, dh);
            }
            sc::Request::SetInstanceId { instance_id } => {
                PendingInner::set_once(&mut p.inst, committed, instance_id, res, dh);
            }
            sc::Request::Commit => {
                if p.committed {
                    dh.post_error(
                        res,
                        sc::Error::AlreadyUsed as u32,
                        "context already committed".into(),
                    );
                    return;
                }
                p.committed = true;
                let Some(fd) = p.fd.take() else { return };
                let Some(close_fd) = p.close_fd.take() else {
                    return;
                };
                let ctx = SecurityContext {
                    sandbox_engine: p.engine.take().unwrap_or_default(),
                    app_id: p.app.take().unwrap_or_default(),
                    instance_id: p.inst.take().unwrap_or_default(),
                };
                // Nonblocking — the backend tick drains accepts
                // until WouldBlock. The queue is the same
                // deferred-apply discipline pending_outops uses:
                // dispatch threads never touch the loop.
                if let Ok(fl) = rustix::fs::fcntl_getfl(fd.as_fd()) {
                    let _ = rustix::fs::fcntl_setfl(fd.as_fd(), fl | rustix::fs::OFlags::NONBLOCK);
                }
                state.secctx_fds.push_back((fd, close_fd, ctx.clone()));
                info!(engine = %ctx.sandbox_engine, app = %ctx.app_id,
                      "security context committed");
            }
            sc::Request::Destroy => {}
            _ => {}
        }
    }
}
