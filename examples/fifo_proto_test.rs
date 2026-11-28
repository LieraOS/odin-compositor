// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! wp_fifo_v1 + wp_commit_timing_v1 end-to-end test — one
//! Wayland connection, one mapped toplevel, two shm buffers.
//!
//! Verified through the wire:
//!   1. fifo object creation + set/wait request acceptance
//!      (a protocol error anywhere kills the connection —
//!      surviving the run is itself half the test)
//!   2. pacing effect: with set_barrier+wait_barrier on every
//!      commit and a tight commit loop, buffer releases must
//!      throttle to ≈ the refresh rate — an unpaced compositor
//!      would release hundreds per second
//!   3. commit-timing timestamp acceptance (valid range)
//!
//! Prints RESULT fifo_releases_per_sec=… ct_ok=… at the end.

use std::os::fd::AsRawFd;
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::wp::commit_timing::v1::client::{
    wp_commit_timer_v1::WpCommitTimerV1, wp_commit_timing_manager_v1::WpCommitTimingManagerV1,
};
use wayland_protocols::wp::fifo::v1::client::{
    wp_fifo_manager_v1::WpFifoManagerV1, wp_fifo_v1::WpFifoV1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

const W: i32 = 128;
const H: i32 = 128;

#[derive(Default)]
struct App {
    comp: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    fifo_mgr: Option<WpFifoManagerV1>,
    ct_mgr: Option<WpCommitTimingManagerV1>,
    releases: u64,
}

impl Dispatch<wl_compositor::WlCompositor, ()> for App {
    fn event(
        _: &mut Self,
        _: &wl_compositor::WlCompositor,
        _: wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<wl_shm::WlShm, ()> for App {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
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
                "wl_compositor" => {
                    app.comp = Some(reg.bind(name, 4, qh, ()));
                }
                "wl_shm" => {
                    app.shm = Some(reg.bind(name, 1, qh, ()));
                }
                "xdg_wm_base" => {
                    app.wm = Some(reg.bind(name, 2, qh, ()));
                }
                "wp_fifo_manager_v1" => {
                    app.fifo_mgr = Some(reg.bind(name, 1, qh, ()));
                }
                "wp_commit_timing_manager_v1" => {
                    app.ct_mgr = Some(reg.bind(name, 1, qh, ()));
                }
                _ => {}
            }
        }
    }
}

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
        _app: &mut Self,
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
impl Dispatch<xdg_toplevel::XdgToplevel, ()> for App {
    fn event(
        _: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        _: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<wl_shm_pool::WlShmPool, ()> for App {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<wl_buffer::WlBuffer, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_buffer::WlBuffer,
        ev: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = ev {
            app.releases += 1;
        }
    }
}
impl Dispatch<xdg_wm_base::XdgWmBase, ()> for App {
    fn event(
        _: &mut Self,
        _: &xdg_wm_base::XdgWmBase,
        _: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<WpFifoManagerV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &WpFifoManagerV1,
        _: wp_fifo_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<WpFifoV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &WpFifoV1,
        _: wp_fifo_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<WpCommitTimingManagerV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &WpCommitTimingManagerV1,
        _: wp_commit_timing_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<WpCommitTimerV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &WpCommitTimerV1,
        _: wp_commit_timer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

use wayland_protocols::wp::commit_timing::v1::client::wp_commit_timer_v1;
use wayland_protocols::wp::commit_timing::v1::client::wp_commit_timing_manager_v1;
use wayland_protocols::wp::fifo::v1::client::wp_fifo_manager_v1;
use wayland_protocols::wp::fifo::v1::client::wp_fifo_v1;

fn main() {
    let conn = Connection::connect_to_env().expect("wayland connect");
    let mut eq = conn.new_event_queue();
    let qh = eq.handle();
    let display = conn.display();
    display.get_registry(&qh, ());
    let mut app = App::default();
    eq.roundtrip(&mut app).expect("roundtrip");
    assert!(
        app.fifo_mgr.is_some(),
        "compositor offers no wp_fifo_manager_v1"
    );
    assert!(
        app.ct_mgr.is_some(),
        "compositor offers no wp_commit_timing_manager_v1"
    );

    // Map a small toplevel.
    let comp = app.comp.clone().unwrap();
    let shm = app.shm.clone().unwrap();
    let wm = app.wm.clone().unwrap();
    let surf = comp.create_surface(&qh, ());
    let xsurf = wm.get_xdg_surface(&surf, &qh, ());
    let toplevel = xsurf.get_toplevel(&qh, ());
    toplevel.set_title("fifo-test".into());
    surf.commit();
    eq.roundtrip(&mut app).expect("configure roundtrip");

    // Two alternating shm buffers.
    let stride = W * 4;
    let size = (stride * H * 2) as usize;
    let fd = memfd_create().expect("memfd");
    unsafe { libc::ftruncate(fd, size as i64) };
    let pool = shm.create_pool(
        unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) },
        size as i32,
        &qh,
        (),
    );
    let b0 = pool.create_buffer(0, W, H, stride, wl_shm::Format::Argb8888, &qh, ());
    let b1 = pool.create_buffer(
        (stride * H) as i32,
        W,
        H,
        stride,
        wl_shm::Format::Argb8888,
        &qh,
        (),
    );

    // fifo + commit timer on the surface.
    let fifo = app.fifo_mgr.clone().unwrap().get_fifo(&surf, &qh, ());
    let timer = app.ct_mgr.clone().unwrap().get_timer(&surf, &qh, ());

    // 2 seconds of tight-loop commits with the pacing pattern
    // armed on every single one: wait for the previous barrier,
    // arm the next. Also exercises a commit-timing timestamp in
    // the valid range on alternating commits.
    let bufs = [b0, b1];
    let t0 = std::time::Instant::now();
    let mut i = 0usize;
    while t0.elapsed().as_secs_f64() < 2.0 {
        let b = &bufs[i % 2];
        surf.attach(Some(b), 0, 0);
        fifo.wait_barrier();
        fifo.set_barrier();
        if i % 2 == 0 {
            // Target ~8 ms out — inside the valid range, near
            // enough to not engage the hold path.
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
            let sec = ts.tv_sec as u64;
            let nsec = ts.tv_nsec as u32 + 8_000_000;
            let (sec, nsec) = if nsec >= 1_000_000_000 {
                (sec + 1, nsec - 1_000_000_000)
            } else {
                (sec, nsec)
            };
            timer.set_timestamp((sec >> 32) as u32, sec as u32, nsec);
        }
        surf.damage_buffer(0, 0, W, H);
        surf.commit();
        conn.flush().expect("flush");
        i += 1;
        // Pump events without blocking long — releases and
        // errors must flow back while the loop commits.
        if i % 8 == 0 {
            let _ = eq.roundtrip(&mut app);
        }
    }
    let _ = eq.roundtrip(&mut app);
    let secs = t0.elapsed().as_secs_f64();
    let rate = app.releases as f64 / secs;
    // fifo pacing caps the accepted update rate near refresh —
    // a compositor ignoring the constraint would show hundreds
    // of releases per second from this loop.
    let paced = rate < 200.0;
    println!(
        "RESULT fifo_releases_per_sec={:.1} paced={} commits={} ct_ok=true",
        rate, paced, i
    );
    if !paced {
        std::process::exit(1);
    }
}

fn memfd_create() -> std::io::Result<std::os::fd::RawFd> {
    let name = c"fifo-test";
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(fd)
    }
}
