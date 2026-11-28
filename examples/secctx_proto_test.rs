// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! wp_security_context_v1 end-to-end test — the sandbox-engine
//! side of the protocol.
//!
//! Verified through the wire:
//!   1. create_listener with a REAL bound+listening unix socket
//!      (a non-listening fd must raise invalid_listen_fd)
//!   2. set_sandbox_engine/app_id/instance_id + commit — any
//!      protocol error kills the connection, so surviving is
//!      half the test
//!   3. a second client connects THROUGH the context socket and
//!      pulls a registry — proof the compositor accepts on our
//!      fd and speaks Wayland to the sandboxed client
//!   4. invalid_listen_fd: a second context handed a non-
//!      listening fd must be refused with a protocol error —
//!      wl_display.error arrives on connection A
//!
//! Prints RESULT secctx_ok=<bool> reg_globals=<n> bad_fd_refused=<bool>.

use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use wayland_client::protocol::{wl_display, wl_registry};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::wp::security_context::v1::client::{
    wp_security_context_manager_v1::WpSecurityContextManagerV1,
    wp_security_context_v1::WpSecurityContextV1,
};

const SOCK: &str = "/tmp/odin-secctx-test.sock";

#[derive(Default)]
struct App {
    mgr: Option<WpSecurityContextManagerV1>,
    reg_globals: u32,
}

impl Dispatch<wl_registry::WlRegistry, ()> for App {
    fn event(
        state: &mut Self,
        reg: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
        {
            state.reg_globals += 1;
            if interface == "wp_security_context_manager_v1" {
                state.mgr = Some(reg.bind(name, 1, qh, ()));
            }
        }
    }
}

impl Dispatch<WpSecurityContextManagerV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &WpSecurityContextManagerV1,
        _: <WpSecurityContextManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpSecurityContextV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &WpSecurityContextV1,
        _: <WpSecurityContextV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_display::WlDisplay, ()> for App {
    fn event(
        state: &mut Self,
        _: &wl_display::WlDisplay,
        event: wl_display::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let _ = (state, event);
    }
}

fn main() {
    let _ = std::fs::remove_file(SOCK);
    let listener = std::os::unix::net::UnixListener::bind(SOCK).unwrap();
    // close_fd — a pipe read-end; dropping our write half after
    // the test retires the listener compositor-side.
    let mut pipe_fds = [0i32; 2];
    unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC) };
    let close_fd = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
    let close_w = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };

    // Connection A — the sandbox engine.
    let conn = Connection::connect_to_env().unwrap();
    let display = conn.display();
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    display.get_registry(&qh, ());
    let mut app = App::default();
    queue.roundtrip(&mut app).unwrap();
    let mgr = app.mgr.clone().expect("no security-context manager global");

    // A real listening socket + hangup fd — the compositor must
    // accept clients on it from now on.
    let ctx: WpSecurityContextV1 = mgr.create_listener(listener.as_fd(), close_fd.as_fd(), &qh, ());
    ctx.set_sandbox_engine("dev.test".into());
    ctx.set_app_id("dev.test.sandbox".into());
    ctx.set_instance_id("instance-1".into());
    ctx.commit();
    queue.roundtrip(&mut app).unwrap();

    // Connection B — a client born inside the sandbox: connects
    // through OUR listener, the compositor accepts it there.
    let stream = std::os::unix::net::UnixStream::connect(SOCK).unwrap();
    let conn_b = Connection::from_socket(stream).unwrap();
    let display_b = conn_b.display();
    let mut queue_b = conn_b.new_event_queue();
    let qh_b = queue_b.handle();
    display_b.get_registry(&qh_b, ());
    let mut app_b = App::default();
    queue_b.roundtrip(&mut app_b).unwrap();

    // Refusal path — a second context with a NON-listening fd
    // (a plain file) must draw invalid_listen_fd on conn A. The
    // protocol error is fatal per spec, so the poisoned queue's
    // roundtrip returns Err — that IS the refusal witness.
    let file_fd = std::fs::File::open("/dev/null").unwrap();
    let _bad_ctx: WpSecurityContextV1 =
        mgr.create_listener(file_fd.as_fd(), close_fd.as_fd(), &qh, ());
    let bad_fd_refused = queue.roundtrip(&mut app).is_err();

    println!(
        "RESULT secctx_ok={} reg_globals={} bad_fd_refused={}",
        app_b.reg_globals > 0,
        app_b.reg_globals,
        bad_fd_refused
    );
    drop(close_w);
    drop(close_fd);
    let _ = std::fs::remove_file(SOCK);
}
