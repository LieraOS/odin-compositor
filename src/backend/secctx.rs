// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Security-context listener drain — committed
//! wp_security_context_v1 sockets queue on `comp.secctx_fds`,
//! the frame tick parks them in `secctx_listeners` and polls
//! nonblocking accepts. Every accepted client carries the
//! context on its CData for the connection's life — the
//! nested-context refusal and any future privileged-protocol
//! gating read it there.

use tracing::{info, warn};

/// Drain the commit queue into the live listener set, then
/// accept everything pending — same per-tick drain discipline
/// the output-ops path uses; ≤16 ms accept latency at 60 Hz.
/// A listener whose close_fd reports POLLHUP is retired: per
/// spec the close signal — not the engine client's lifetime —
/// ends acceptance on its socket.
pub fn drain(state: &mut crate::compositor::CompState) {
    state.secctx_listeners.extend(state.secctx_fds.drain(..));
    // Retire listeners whose close_fd hung up — one zero-timeout
    // poll per listener per tick.
    let mut hup = Vec::new();
    for (i, (_, close, _)) in state.secctx_listeners.iter().enumerate() {
        let mut fds = [rustix::event::PollFd::new(
            close,
            rustix::event::PollFlags::HUP,
        )];
        if rustix::event::poll(
            &mut fds,
            Some(&rustix::event::Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            }),
        )
        .map(|_| fds[0].revents().contains(rustix::event::PollFlags::HUP))
        .unwrap_or(false)
        {
            hup.push(i);
        }
    }
    for i in hup.into_iter().rev() {
        let (_, _, ctx) = state.secctx_listeners.swap_remove(i);
        info!(engine = %ctx.sandbox_engine, "security context listener closed");
    }
    // Accept into a side list first — insert_client needs &mut
    // state while the listener set is only readable.
    let mut accepted = Vec::new();
    for (fd, _, ctx) in &state.secctx_listeners {
        loop {
            match rustix::net::accept(fd) {
                Ok(sock) => accepted.push((sock, ctx.clone())),
                Err(_) => break,
            }
        }
    }
    for (sock, ctx) in accepted {
        let stream = std::os::unix::net::UnixStream::from(sock);
        // Same identity capture as the main-socket accept —
        // pid+comm name the client, ctx tags its sandbox.
        let pid = rustix::net::sockopt::socket_peercred(&stream)
            .map(|c| c.pid.as_raw_nonzero().get())
            .unwrap_or(0);
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .map(|s| s.trim_end().to_string())
            .unwrap_or_default();
        let Some(display) = state.display.as_mut() else {
            return;
        };
        let mut handle = display.handle();
        match handle.insert_client(
            stream,
            std::sync::Arc::new(crate::compositor::CData {
                pid,
                comm: comm.clone(),
                ctx: Some(ctx.clone()),
            }),
        ) {
            Ok(cl) => {
                state.client_names.insert(cl.id(), comm.clone());
                info!(pid, comm, engine = %ctx.sandbox_engine, app = %ctx.app_id,
                      instance = %ctx.instance_id,
                      "sandboxed wayland client connected");
            }
            Err(err) => warn!(?err, pid, "sandboxed client insert failed"),
        }
    }
}
