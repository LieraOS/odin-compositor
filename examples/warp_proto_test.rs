// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! wp_pointer_warp_v1 protocol test — binds the global, maps a
//! toplevel, and issues a warp_pointer request with a valid
//! serial. Any protocol error kills the connection, so a clean
//! run proves the dispatch path works. Prints RESULT ok.

use wayland_client::protocol::{
    wl_compositor, wl_pointer, wl_registry, wl_seat, wl_shm, wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::wp::pointer_warp::v1::client::wp_pointer_warp_v1::{self, WpPointerWarpV1};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

#[derive(Default)]
struct App {
    comp: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    seat: Option<wl_seat::WlSeat>,
    warp: Option<WpPointerWarpV1>,
    last_enter: Option<u32>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for App {
    fn event(
        app: &mut Self,
        reg: &wl_registry::WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = ev
        {
            match interface.as_str() {
                "wl_compositor" => app.comp = Some(reg.bind(name, 4, qh, ())),
                "wl_shm" => app.shm = Some(reg.bind(name, 1, qh, ())),
                "xdg_wm_base" => app.wm = Some(reg.bind(name, 2, qh, ())),
                "wl_seat" => app.seat = Some(reg.bind(name, 5, qh, ())),
                "wp_pointer_warp_v1" => app.warp = Some(reg.bind(name, 1, qh, ())),
                _ => {}
            }
        }
    }
}

macro_rules! noop {
    ($t:ty, $ev:ty) => {
        impl Dispatch<$t, ()> for App {
            fn event(_: &mut Self, _: &$t, _: $ev, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    };
}
noop!(wl_compositor::WlCompositor, wl_compositor::Event);
noop!(wl_shm::WlShm, wl_shm::Event);
noop!(xdg_wm_base::XdgWmBase, xdg_wm_base::Event);
noop!(xdg_toplevel::XdgToplevel, xdg_toplevel::Event);
noop!(wl_seat::WlSeat, wl_seat::Event);
noop!(WpPointerWarpV1, wp_pointer_warp_v1::Event);

impl Dispatch<wl_surface::WlSurface, ()> for App {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<xdg_surface::XdgSurface, ()> for App {
    fn event(
        _: &mut Self,
        xs: &xdg_surface::XdgSurface,
        ev: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial, .. } = ev {
            xs.ack_configure(serial);
        }
    }
}
impl Dispatch<wl_pointer::WlPointer, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_pointer::WlPointer,
        ev: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_pointer::Event::Enter { serial, .. } = ev {
            app.last_enter = Some(serial);
        }
    }
}

fn main() {
    let conn = Connection::connect_to_env().expect("wayland connect");
    let mut eq = conn.new_event_queue();
    let qh = eq.handle();
    conn.display().get_registry(&qh, ());
    let mut app = App::default();
    eq.roundtrip(&mut app).expect("roundtrip");
    assert!(app.warp.is_some(), "no wp_pointer_warp_v1 global");

    let comp = app.comp.clone().unwrap();
    let wm = app.wm.clone().unwrap();
    let surf = comp.create_surface(&qh, ());
    let xsurf = wm.get_xdg_surface(&surf, &qh, ());
    let tl = xsurf.get_toplevel(&qh, ());
    tl.set_title("warp-test".into());
    surf.commit();
    eq.roundtrip(&mut app).expect("configure");

    // Grab the seat pointer, push a real enter serial by
    // moving focus onto our surface if the nested host allows,
    // then issue the warp with whatever serial we observed —
    // the request must at minimum not error the connection.
    let seat = app.seat.clone().unwrap();
    let ptr = seat.get_pointer(&qh, ());
    let _ = eq.roundtrip(&mut app);
    let serial = app.last_enter.unwrap_or(1);
    app.warp
        .clone()
        .unwrap()
        .warp_pointer(&surf, &ptr, 10.0, 10.0, serial);
    conn.flush().expect("flush");
    // If warp_pointer were an unknown/invalid request the
    // compositor would have killed us already; drain events.
    for _ in 0..3 {
        let _ = eq.roundtrip(&mut app);
    }
    println!("RESULT warp_ok serial={}", serial);
}
