// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! CSD edge-coordinate test client — a toplevel shaped like a
//! GTK/Electron window with client-drawn shadows:
//!
//!   buffer 700x500, window geometry (30,25,640,450) — the
//!   shadow band is 30 px left/right and 25 px top/bottom, and
//!   the client's own resize grips live INSIDE that band.
//!
//! It records every wl_pointer enter/motion coordinate and
//! prints them after 8 s:
//!   RESULT csdedge events=[(x,y),...]
//! The harness injects pointer positions at known buffer-local
//! spots (left/right/top/bottom shadow, bottom-right corner) and
//! compares: what the client receives must equal what was
//! injected, on every edge.
//!
//! Run inside a nested odin: WAYLAND_DISPLAY=odin-0

use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_pointer, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// Buffer and geometry the test window uses.
const BW: i32 = 700;
const BH: i32 = 500;
const GEOM: (i32, i32, i32, i32) = (30, 25, 640, 450);

#[derive(Default)]
struct App {
    comp: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    pointer: Option<wl_pointer::WlPointer>,
    events: Vec<(i32, i32)>,
}

impl Dispatch<wayland_client::protocol::wl_registry::WlRegistry, ()> for App {
    fn event(
        app: &mut Self,
        reg: &wayland_client::protocol::wl_registry::WlRegistry,
        event: wayland_client::protocol::wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use wayland_client::protocol::wl_registry::Event as E;
        if let E::Global {
            name, interface, ..
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => app.comp = Some(reg.bind(name, 4, qh, ())),
                "wl_shm" => app.shm = Some(reg.bind(name, 1, qh, ())),
                "xdg_wm_base" => app.wm = Some(reg.bind(name, 3, qh, ())),
                "wl_seat" => app.seat = Some(reg.bind(name, 5, qh, ())),
                _ => {}
            }
        }
    }
}

macro_rules! noop {
    ($($t:ty),+) => {$(
        impl Dispatch<$t, ()> for App {
            fn event(_: &mut Self, _: &$t, _: <$t as wayland_client::Proxy>::Event,
                     _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )+};
}
noop!(
    wl_compositor::WlCompositor,
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_buffer::WlBuffer,
    wl_surface::WlSurface,
    xdg_wm_base::XdgWmBase,
    xdg_toplevel::XdgToplevel
);

impl Dispatch<xdg_surface::XdgSurface, ()> for App {
    fn event(
        _: &mut Self,
        xs: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xs.ack_configure(serial);
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for App {
    fn event(
        app: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) && app.pointer.is_none() {
                app.pointer = Some(seat.get_pointer(qh, ()));
            }
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for App {
    fn event(
        app: &mut Self,
        ptr: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                app.events.push((surface_x.round() as i32, surface_y.round() as i32));
                // A null surface means "hide the pointer" — what
                // YouTube asks for over an idle video (XWayland
                // forwards it verbatim). The harness checks that
                // the compositor treats it as hidden, not default.
                ptr.set_cursor(serial, None, 0, 0);
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => app.events.push((surface_x.round() as i32, surface_y.round() as i32)),
            _ => {}
        }
    }
}

fn main() {
    let conn = Connection::connect_to_env().expect("connect");
    let display = conn.display();
    let mut eq = conn.new_event_queue::<App>();
    let qh = eq.handle();
    let mut app = App::default();
    let _ = display.get_registry(&qh, ());
    eq.roundtrip(&mut app).expect("roundtrip");
    eq.roundtrip(&mut app).expect("seat roundtrip");

    let surf = app.comp.as_ref().unwrap().create_surface(&qh, ());
    let xs = app.wm.as_ref().unwrap().get_xdg_surface(&surf, &qh, ());
    let tl = xs.get_toplevel(&qh, ());
    tl.set_title("csdedge-test".into());
    surf.commit();
    eq.roundtrip(&mut app).expect("map roundtrip");

    // Opaque grey buffer carrying the shadow band — the window
    // geometry marks the inner rect, exactly like a CSD client.
    let path = std::env::temp_dir().join(format!("odin-csdedge-{}", std::process::id()));
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    f.set_len((BW * BH * 4) as u64).unwrap();
    {
        use std::io::Write;
        let mut wf = std::io::BufWriter::new(f.try_clone().unwrap());
        wf.write_all(&vec![0x60u8, 0x60, 0x60, 0xff].repeat((BW * BH) as usize))
            .unwrap();
    }
    let bfd = unsafe { std::os::fd::BorrowedFd::borrow_raw(std::os::fd::AsRawFd::as_raw_fd(&f)) };
    let pool = app
        .shm
        .as_ref()
        .unwrap()
        .create_pool(bfd, BW * BH * 4, &qh, ());
    let buf = pool.create_buffer(0, BW, BH, BW * 4, wl_shm::Format::Argb8888, &qh, ());
    xs.set_window_geometry(GEOM.0, GEOM.1, GEOM.2, GEOM.3);
    surf.attach(Some(&buf), 0, 0);
    surf.commit();
    std::fs::remove_file(&path).ok();

    let start = std::time::Instant::now();
    while start.elapsed().as_secs() < 8 {
        if eq.blocking_dispatch(&mut app).is_err() {
            break;
        }
    }
    println!("RESULT csdedge events={:?}", app.events);
}
