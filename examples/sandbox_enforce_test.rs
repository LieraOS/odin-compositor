// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! sandbox_enforce_test — end-to-end witness for the sandboxed
//! client boundary. Connects as a host client, creates a
//! security-context listener the way flatpak does, opens a second
//! connection through it (tagged sandboxed) and runs the same
//! three privileged-protocol probes on both connections:
//!
//!   * xdg-output descriptor burst (info feed)
//!   * layer-shell initial configure (overlay placement)
//!   * ext-image-copy-capture session start (screen capture)
//!
//! The HOST connection must observe the normal answers on all
//! three — that is the regression control proving the enforcement
//! did not damage host clients. The TAGGED connection must observe
//! silence on xdg-output and layer-shell, and an explicit
//! `stopped` on the capture session — the honest wire answer.
//! Result lines print as `RESULT <probe> host=<…> sandbox=<…>`
//! plus a final `RESULT overall=PASS|FAIL`.
//!
//! Run against any odin instance: WAYLAND_DISPLAY=<sock> binary.
//! A protocol roundtrip is the witness clock: once it completes,
//! the server has processed everything sent before it, so any
//! event the action was going to produce would have arrived.

use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use wayland_client::protocol::{wl_compositor, wl_output, wl_registry, wl_surface};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1};
use wayland_protocols::wp::security_context::v1::client::{
    wp_security_context_manager_v1::WpSecurityContextManagerV1,
    wp_security_context_v1::WpSecurityContextV1,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1, zxdg_output_v1::ZxdgOutputV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{self, ZwlrLayerShellV1};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1};

const SOCK: &str = "/tmp/odin-sandbox-test.sock";

/// Witness flags — each probe flips its flag when the
/// corresponding server event arrives. Silence after a completed
/// roundtrip is a negative witness, not a missing sample.
#[derive(Default)]
struct App {
    compositor: Option<wl_compositor::WlCompositor>,
    layer_shell: Option<ZwlrLayerShellV1>,
    xdg_output_mgr: Option<ZxdgOutputManagerV1>,
    cap_mgr: Option<ExtImageCopyCaptureManagerV1>,
    cap_src_mgr: Option<ExtOutputImageCaptureSourceManagerV1>,
    secctx_mgr: Option<WpSecurityContextManagerV1>,
    output: Option<wl_output::WlOutput>,
    xdg_pos_seen: bool,
    layer_cfg_seen: bool,
    cap_hello_seen: bool,
    cap_stopped_seen: bool,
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
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(reg.bind(name, version.min(4), qh, ()));
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(reg.bind(name, version.min(4), qh, ()));
                }
                "zxdg_output_manager_v1" => {
                    state.xdg_output_mgr = Some(reg.bind(name, version.min(3), qh, ()));
                }
                "ext_image_copy_capture_manager_v1" => {
                    state.cap_mgr = Some(reg.bind(name, 1, qh, ()));
                }
                "ext_output_image_capture_source_manager_v1" => {
                    state.cap_src_mgr = Some(reg.bind(name, 1, qh, ()));
                }
                "wp_security_context_manager_v1" => {
                    state.secctx_mgr = Some(reg.bind(name, 1, qh, ()));
                }
                "wl_output" => {
                    if state.output.is_none() {
                        state.output = Some(reg.bind(name, version.min(2), qh, ()));
                    }
                }
                _ => {}
            }
        }
    }
}

// Layer-surface events — configure is the host witness that a
// layer surface lives; tagged clients must never see it.
impl Dispatch<ZwlrLayerSurfaceV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure { .. } = event {
            state.layer_cfg_seen = true;
        }
    }
}

// xdg-output events — logical_position is the feed witness.
impl Dispatch<ZxdgOutputV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::Event as E;
        if matches!(event, E::LogicalPosition { .. } | E::LogicalSize { .. }) {
            state.xdg_pos_seen = true;
        }
    }
}

// Capture-session events — the hello burst (buffer_size or
// shm_format) witnesses a live session; `stopped` is the honest
// permanent refusal a sandboxed client must receive instead.
impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event as E;
        match event {
            E::BufferSize { .. } | E::ShmFormat { .. } | E::DmabufFormat { .. } => {
                state.cap_hello_seen = true;
            }
            E::Stopped => state.cap_stopped_seen = true,
            _ => {}
        }
    }
}

macro_rules! silent_dispatch {
    ($t:ty) => {
        impl Dispatch<$t, ()> for App {
            fn event(
                _: &mut Self,
                _: &$t,
                _: <$t as wayland_client::Proxy>::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }
    };
}
silent_dispatch!(wl_compositor::WlCompositor);
silent_dispatch!(wl_output::WlOutput);
silent_dispatch!(wl_surface::WlSurface);
silent_dispatch!(ZwlrLayerShellV1);
silent_dispatch!(ZxdgOutputManagerV1);
silent_dispatch!(ExtImageCopyCaptureManagerV1);
silent_dispatch!(ExtOutputImageCaptureSourceManagerV1);
silent_dispatch!(ExtImageCaptureSourceV1);
silent_dispatch!(WpSecurityContextManagerV1);
silent_dispatch!(WpSecurityContextV1);

/// The three probes, run on whichever connection's queue is
/// passed. Returns the witness flags after roundtrips flush
/// every server answer.
fn probe(conn: &Connection) -> (bool, bool, bool, bool) {
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut app = App::default();
    queue.roundtrip(&mut app).unwrap();

    // Probe 1 — xdg-output feed for the first output.
    if let (Some(mgr), Some(out)) = (&app.xdg_output_mgr, &app.output) {
        let _xo: ZxdgOutputV1 = mgr.get_xdg_output(out, &qh, ());
    }
    // Probe 2 — layer surface on the overlay layer. No commit
    // needed: odin pushes the initial configure at creation.
    if let (Some(ls), Some(comp)) = (&app.layer_shell, &app.compositor) {
        let surf = comp.create_surface(&qh, ());
        let _lsurf: ZwlrLayerSurfaceV1 = ls.get_layer_surface(
            &surf,
            app.output.as_ref(),
            zwlr_layer_shell_v1::Layer::Overlay,
            "sandbox-test".into(),
            &qh,
            (),
        );
    }
    // Probe 3 — capture session on the output source.
    if let (Some(cm), Some(sm), Some(out)) = (&app.cap_mgr, &app.cap_src_mgr, &app.output) {
        let src = sm.create_source(out, &qh, ());
        let _sess: ExtImageCopyCaptureSessionV1 =
            cm.create_session(&src, ext_image_copy_capture_manager_v1::Options::empty(), &qh, ());
    }
    queue.roundtrip(&mut app).unwrap();
    (
        app.xdg_pos_seen,
        app.layer_cfg_seen,
        app.cap_hello_seen,
        app.cap_stopped_seen,
    )
}

fn main() {
    // Engine connection — register a committed security-context
    // listener exactly the way flatpak does.
    let conn = Connection::connect_to_env().unwrap();
    let mut eq = conn.new_event_queue();
    let qh = eq.handle();
    conn.display().get_registry(&qh, ());
    let mut engine = App::default();
    eq.roundtrip(&mut engine).unwrap();
    let mgr = engine.secctx_mgr.clone().expect("no security-context global");

    let _ = std::fs::remove_file(SOCK);
    let listener = std::os::unix::net::UnixListener::bind(SOCK).unwrap();
    let mut fds = [0i32; 2];
    unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    let close_r = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let close_w = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    let ctx: WpSecurityContextV1 = mgr.create_listener(listener.as_fd(), close_r.as_fd(), &qh, ());
    ctx.set_sandbox_engine("dev.test".into());
    ctx.set_app_id("dev.test.sandbox".into());
    ctx.set_instance_id("enforce-test".into());
    ctx.commit();
    eq.roundtrip(&mut engine).unwrap();

    // Host control — a plain main-socket connection, untagged.
    let host = Connection::connect_to_env().unwrap();
    let (hx, hl, hh, hs) = probe(&host);
    println!("RESULT xdg_output host={} sandbox_pending", hx);
    println!("RESULT layer host={} sandbox_pending", hl);
    println!("RESULT capture host(hello)={} host(stopped)={}", hh, hs);

    // Tagged connection — accepted through the security-context
    // listener, carrying the sandbox mark for its whole life.
    let stream = std::os::unix::net::UnixStream::connect(SOCK).unwrap();
    let boxed = Connection::from_socket(stream).unwrap();
    let (sx, sl, sh, ss) = probe(&boxed);
    println!("RESULT xdg_output sandbox_silent={}", !sx);
    println!("RESULT layer sandbox_silent={}", !sl);
    println!("RESULT capture sandbox_stopped={} sandbox_hello={}", ss, sh);

    // Verdict — host must see feed/configure/session-hello while
    // the tagged connection sees silence/silence/stopped.
    let pass = hx && hl && hh && !hs && !sx && !sl && !sh && ss;
    println!("RESULT overall={}", if pass { "PASS" } else { "FAIL" });
    drop(close_w);
    drop(close_r);
    let _ = std::fs::remove_file(SOCK);
}
