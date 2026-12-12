// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Subsurface video-pacing test client — reproduces the way
//! Firefox drives video on Wayland (NativeLayerWayland,
//! synced subsurfaces, VSync derived from the CHILD layer's
//! frame callbacks):
//!
//!   - a static toplevel (the "browser window"),
//!   - one SYNCED subsurface inside it (the "video plane"),
//!   - the video commits strictly paced by frame callbacks
//!     requested ON THE SUBSURFACE — never the toplevel,
//!   - a 3-buffer recycling pool, exactly like a player's:
//!     a buffer is reused after wl_buffer.release; reuse of an
//!     unreleased buffer is counted as `dirty_reuse` — the
//!     artifact-producing fallback real pipelines hit when
//!     release timing breaks.
//!
//! The parent commits after every child commit because synced
//! subsurface state only applies when the parent commits —
//! the same forced-parent-commit dance Mozilla performs.
//!
//! Watchdog prints the verdict after 9 s regardless of pacing:
//!   RESULT subvideo commits=N callbacks=C releases=R dirty_reuse=D
//! A healthy compositor shows callbacks tracking commits at
//! frame rate; a broken one freezes the video at frame 1-2
//! (callbacks=0) — the user's "video picture freezes, audio
//! continues, mouse movement revives it" defect.
//!
//! Run inside a nested odin: WAYLAND_DISPLAY=odin-0

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_shm, wl_shm_pool, wl_subcompositor, wl_subsurface,
    wl_surface,
};
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// Frame pacing counters — shared with the watchdog thread.
#[derive(Default)]
struct Stats {
    commits: AtomicU32,
    callbacks: AtomicU32,
    releases: AtomicU32,
    dirty_reuse: AtomicU32,
}

struct App {
    comp: Option<wl_compositor::WlCompositor>,
    subcomp: Option<wl_subcompositor::WlSubcompositor>,
    shm: Option<wl_shm::WlShm>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    stats: Arc<Stats>,
    /// The rotating frame index — drives color and buffer pick.
    frame_no: u32,
    /// Pool state per recycling slot: the buffer plus whether
    /// the compositor has released it since the last attach.
    pool: Vec<(wl_buffer::WlBuffer, Arc<std::sync::atomic::AtomicBool>)>,
    /// Our video plane — needed in the callback handler to
    /// attach+commit the next frame.
    video: Option<wl_surface::WlSurface>,
    /// The browser window — committed after every child commit
    /// (synced subsurface flush), mimicking Firefox.
    parent: Option<wl_surface::WlSurface>,
    /// Backing files keep the shm memory alive; paths unlinked
    /// after pool creation.
    _backing: Vec<std::fs::File>,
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
                "wl_compositor" => {
                    app.comp = Some(reg.bind(name, 4, qh, ()));
                }
                "wl_subcompositor" => {
                    app.subcomp = Some(reg.bind(name, 1, qh, ()));
                }
                "wl_shm" => {
                    app.shm = Some(reg.bind(name, 1, qh, ()));
                }
                "xdg_wm_base" => {
                    app.wm = Some(reg.bind(name, 3, qh, ()));
                }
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
    wl_subcompositor::WlSubcompositor,
    wl_shm::WlShm,
    wl_shm_pool::WlShmPool,
    wl_subsurface::WlSubsurface,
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
        // Acknowledge configures — the compositor's resize-at-map
        // and tiling configures must not stall on us.
        if let xdg_surface::Event::Configure { serial } = event {
            xs.ack_configure(serial);
        }
    }
}

/// Per-surface commit bookkeeping: the video plane handler
/// drives the whole pacing loop. Userdata carries nothing —
/// the App reaches everything through its own fields.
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

/// wl_buffer.release — the compositor hands the buffer back.
/// Per-buffer flag so the recycling loop can tell free from
/// in-use: reuse of a non-released buffer is the artifact
/// producer and counted as dirty.
impl Dispatch<wl_buffer::WlBuffer, Arc<std::sync::atomic::AtomicBool>> for App {
    fn event(
        app: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        free: &Arc<std::sync::atomic::AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            free.store(true, Ordering::SeqCst);
            app.stats.releases.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// The frame callback — this is THE measurement. Firefox paces
/// video off child-layer callbacks; we do the same. Every done
/// counts and immediately drives the next video frame.
impl Dispatch<wl_callback::WlCallback, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            let n = app.stats.callbacks.fetch_add(1, Ordering::SeqCst) + 1;
            // Progress telemetry — a run cut short still tells
            // whether pacing flowed while it lasted.
            if n % 120 == 0 {
                let c = app.stats.commits.load(Ordering::SeqCst);
                let r = app.stats.releases.load(Ordering::SeqCst);
                let d = app.stats.dirty_reuse.load(Ordering::SeqCst);
                println!("PROGRESS subvideo commits={c} callbacks={n} releases={r} dirty_reuse={d}");
            }
            commit_video_frame(app, qh);
        }
    }
}

/// One video frame cycle: pick the next pool buffer (counting
/// dirty reuse), attach to the subsurface, request the pacing
/// callback ON THE SUBSURFACE, commit child then parent — the
/// synced-flush dance Firefox performs per frame.
fn commit_video_frame(app: &mut App, qh: &QueueHandle<App>) {
    let (Some(video), Some(parent)) = (app.video.as_ref(), app.parent.as_ref()) else {
        return;
    };
    app.frame_no += 1;
    let slot = (app.frame_no % app.pool.len() as u32) as usize;
    let (buf, free) = &app.pool[slot];
    if !free.load(Ordering::SeqCst) {
        app.stats.dirty_reuse.fetch_add(1, Ordering::SeqCst);
    }
    free.store(false, Ordering::SeqCst);
    video.attach(Some(buf), 0, 0);
    // Damage the whole plane — players mark the full frame.
    video.damage(0, 0, 320, 180);
    video.frame(qh, ());
    video.commit();
    // Synced subsurface state only lands when the parent
    // commits — Mozilla forces exactly this parent commit
    // from the child callback as well.
    parent.commit();
    app.stats.commits.fetch_add(1, Ordering::SeqCst);
}

/// Allocate one shm buffer of 320x180 filled with a rotating
/// solid — the frame number lands in the pixel content, so a
/// stale scanout is even visible in dumps.
fn make_buffer(
    app: &mut App,
    qh: &QueueHandle<App>,
    seed: u8,
) -> (wl_buffer::WlBuffer, Arc<std::sync::atomic::AtomicBool>) {
    let (w, h) = (320u32, 180u32);
    let path = std::env::temp_dir().join(format!(
        "odin-subvideo-{}-{seed}",
        std::process::id()
    ));
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    f.set_len((w * h * 4) as u64).unwrap();
    {
        use std::io::Write;
        let mut wf = std::io::BufWriter::new(f.try_clone().unwrap());
        // BGRA byte order on little-endian ARGB8888 — distinct
        // bright solids per slot, so buffer mixups read as
        // flashing wrong colors.
        let px = match seed % 3 {
            0 => vec![0xffu8, 0x30, 0x30, 0xff],
            1 => vec![0x30u8, 0xff, 0x30, 0xff],
            _ => vec![0x30u8, 0x30, 0xff, 0xff],
        };
        wf.write_all(&px.repeat((w * h) as usize)).unwrap();
    }
    let bfd = unsafe { std::os::fd::BorrowedFd::borrow_raw(std::os::fd::AsRawFd::as_raw_fd(&f)) };
    let pool = app
        .shm
        .as_ref()
        .unwrap()
        .create_pool(bfd, (w * h * 4) as i32, qh, ());
    let free = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let buf = pool.create_buffer(
        0,
        w as i32,
        h as i32,
        (w * 4) as i32,
        wl_shm::Format::Argb8888,
        qh,
        free.clone(),
    );
    app._backing.push(f);
    std::fs::remove_file(&path).ok();
    (buf, free)
}

fn main() {
    let conn = Connection::connect_to_env().expect("connect");
    let display = conn.display();
    let mut eq = conn.new_event_queue();
    let qh = eq.handle();
    let stats = Arc::new(Stats::default());
    let mut app = App {
        comp: None,
        subcomp: None,
        shm: None,
        wm: None,
        stats: stats.clone(),
        frame_no: 0,
        pool: Vec::new(),
        video: None,
        parent: None,
        _backing: Vec::new(),
    };
    let _ = display.get_registry(&qh, ());
    eq.roundtrip(&mut app).expect("roundtrip");

    // The browser window — a static dark toplevel, committed
    // once per video frame afterwards (synced flush). It MUST
    // carry real pixels: an xdg toplevel only maps on its first
    // buffer attach, and an unmapped parent keeps the whole
    // subsurface tree invisible — exactly what Firefox's UI
    // surface avoids by always having content.
    let parent = app.comp.as_ref().unwrap().create_surface(&qh, ());
    let xs = app.wm.as_ref().unwrap().get_xdg_surface(&parent, &qh, ());
    let tl = xs.get_toplevel(&qh, ());
    tl.set_title("subvideo-test".into());
    parent.commit();
    eq.roundtrip(&mut app).expect("map roundtrip");
    {
        // Static parent content — dark grey 400x300, the page
        // around the video.
        let (pw, ph) = (400u32, 300u32);
        let path = std::env::temp_dir().join(format!("odin-subvideo-parent-{}", std::process::id()));
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        f.set_len((pw * ph * 4) as u64).unwrap();
        {
            use std::io::Write;
            let mut wf = std::io::BufWriter::new(f.try_clone().unwrap());
            wf.write_all(&vec![0x20u8, 0x20, 0x20, 0xff].repeat((pw * ph) as usize))
                .unwrap();
        }
        let bfd =
            unsafe { std::os::fd::BorrowedFd::borrow_raw(std::os::fd::AsRawFd::as_raw_fd(&f)) };
        let pool = app
            .shm
            .as_ref()
            .unwrap()
            .create_pool(bfd, (pw * ph * 4) as i32, &qh, ());
        let pbuf = pool.create_buffer(
            0,
            pw as i32,
            ph as i32,
            (pw * 4) as i32,
            wl_shm::Format::Argb8888,
            &qh,
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        );
        parent.attach(Some(&pbuf), 0, 0);
        parent.commit();
        app._backing.push(f);
        std::fs::remove_file(&path).ok();
    }
    eq.roundtrip(&mut app).expect("parent content roundtrip");

    // The video plane — synced subsurface at (40,60), default
    // sync mode made explicit, matching Firefox's layers.
    let video = app.comp.as_ref().unwrap().create_surface(&qh, ());
    let sub = app
        .subcomp
        .as_ref()
        .unwrap()
        .get_subsurface(&video, &parent, &qh, ());
    sub.set_sync();
    sub.set_position(40, 60);

    // Three-buffer recycling pool — the classic player pool.
    for seed in 0..3u8 {
        let (buf, free) = make_buffer(&mut app, &qh, seed);
        app.pool.push((buf, free));
    }
    app.video = Some(video);
    app.parent = Some(parent);

    // Watchdog — the pacing loop is event-driven, so a dead
    // callback chain means total silence; the verdict must be
    // printed either way. 9 s is ~540 frames at 60 Hz.
    {
        let stats = stats.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(9));
            let c = stats.commits.load(Ordering::SeqCst);
            let cb = stats.callbacks.load(Ordering::SeqCst);
            let r = stats.releases.load(Ordering::SeqCst);
            let d = stats.dirty_reuse.load(Ordering::SeqCst);
            println!("RESULT subvideo commits={c} callbacks={cb} releases={r} dirty_reuse={d}");
            std::process::exit(0);
        });
    }

    // Kick the first frame — every subsequent one rides the
    // subsurface frame callback, exactly like Firefox's vsync.
    commit_video_frame(&mut app, &qh);
    loop {
        if eq.blocking_dispatch(&mut app).is_err() {
            break;
        }
    }
}
