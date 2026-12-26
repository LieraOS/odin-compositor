// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! `Output::new` — open the card through the session, find the
//! named connector, pick a CRTC + preferred mode. Split from
//! render.rs to keep both files inside the size budget.

use anyhow::{Context, Result};
use drm::control::Device as ControlDevice;
use std::os::fd::{AsFd, AsRawFd};
use tracing::info;

use super::render::{set_master, Card, Output};

impl Output {
    /// Open the card through the session, find the named connector,
    /// pick a CRTC + preferred mode. `used` is the set of CRTCs
    /// already claimed by other outputs — two connectors can never
    /// share one. This is the udev-path output the frame source
    /// drives; scanout uses a dumb buffer, so no GBM device is
    /// needed here.
    pub fn new(
        session: &mut crate::session::Session,
        card_path: &std::path::Path,
        conn_name: &str,
        origin: (i32, i32),
        used: &mut std::collections::HashSet<drm::control::crtc::Handle>,
    ) -> Result<Self> {
        let device = session.open_device(card_path)?;
        let card = Card(device);
        // The card fd feeds receive_events on the frame tick —
        // it must never block the loop on an empty event queue.
        if let Ok(fl) = nix::fcntl::fcntl(card.as_fd(), nix::fcntl::FcntlArg::F_GETFL) {
            let fl = nix::fcntl::OFlag::from_bits_truncate(fl);
            let _ = nix::fcntl::fcntl(
                card.as_fd(),
                nix::fcntl::FcntlArg::F_SETFL(fl | nix::fcntl::OFlag::O_NONBLOCK),
            );
        }
        // The seat may have handed us the fd while the previous
        // display server still held DRM master — claim it now that
        // the VT switch revoked theirs. EINVAL inside set_master
        // means "already master" and is fine.
        match set_master(card.as_fd()) {
            Ok(()) => info!("drm: master acquired on {}", card_path.display()),
            Err(err) => tracing::warn!(?err, "drmSetMaster — will retry on EACCES"),
        }
        let handles = card.resource_handles()?;
        let mut found = None;
        for &conn_id in handles.connectors() {
            let conn = card.get_connector(conn_id, true)?;
            let full = super::drm::connector_name(&conn, conn.interface_id());
            if full == conn_name
                && matches!(conn.state(), drm::control::connector::State::Connected)
            {
                found = Some(conn);
                break;
            }
        }
        let conn = found.context("connector not found/connected")?;
        // Driver name → dirtyfb policy: virtio needs the explicit
        // flush; real drivers get coherent dumb buffers without it.
        let card_id = card_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let driver = std::fs::read_link(format!("/sys/class/drm/{card_id}/device/driver"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_default();
        let needs_dirtyfb = driver.contains("virtio");
        let mode = conn
            .modes()
            .iter()
            .find(|m| {
                m.mode_type()
                    .contains(drm::control::ModeTypeFlags::PREFERRED)
            })
            .or_else(|| conn.modes().first())
            .cloned()
            .context("no modes on connector")?;
        // CRTC selection per connector: prefer the CRTC it is
        // already driven by (avoids stealing the sibling output's
        // pipe), else any CRTC a candidate encoder allows that no
        // other output has claimed.
        let current = conn
            .current_encoder()
            .and_then(|enc| card.get_encoder(enc).ok())
            .and_then(|enc| enc.crtc())
            .filter(|c| !used.contains(c));
        let crtc = current
            .or_else(|| {
                conn.encoders()
                    .iter()
                    .filter_map(|&e| card.get_encoder(e).ok())
                    .flat_map(|e| handles.filter_crtcs(e.possible_crtcs()))
                    .find(|c| !used.contains(c))
            })
            .or_else(|| handles.crtcs().iter().find(|c| !used.contains(c)).copied())
            .context("no unused crtc for connector")?;
        used.insert(crtc);
        info!(
            conn = conn_name,
            w = mode.size().0,
            h = mode.size().1,
            driver = driver,
            dirtyfb = needs_dirtyfb,
            x = origin.0,
            y = origin.1,
            "udev output ready"
        );
        let (mw, mh) = mode.size();
        let mut backend = crate::renderer::create(
            card.as_fd().as_raw_fd(),
            crate::renderer::OutputSpec {
                w: mw as u32,
                h: mh as u32,
                ox: origin.0,
                oy: origin.1,
                name: conn_name.to_string(),
                spatial: false,
                scanout_mask: 0,
            },
        );
        // Direct-drain scanout ring — shared with the remodeset
        // path; empty ring means the cpu-copy fallback owns
        // this output.
        let scanout_ring = build_scanout_ring(&card, backend.as_mut(), mw as u32, mh as u32);
        if scanout_ring.is_empty() {
            tracing::info!(
                conn = conn_name,
                "scanout ring unavailable — cpu-copy present path"
            );
        }
        // Atomic-KMS capability probe — reads what VRR/HDR/fence
        // plumbing the driver exposes; groundwork for the atomic
        // commit path, logged once per output. The VRR_ENABLED
        // handle it returns is the adaptive-sync capability —
        // drivers without it (nvidia blob) get None and the
        // feature stays refused end-to-end.
        let vrr_prop = super::drm::probe_atomic(&card, &conn, crtc, conn_name);
        // Nonblocking atomic commits — probe once here; a driver
        // without the full property set keeps the legacy ioctls.
        let atomic = super::atomic::probe(&card, conn.handle(), crtc, &mode);
        if atomic.is_some() {
            tracing::info!(conn = conn_name, "atomic commit path active — nonblocking flips");
        }
        Ok(Self {
            card,
            conn,
            name: conn_name.to_string(),
            crtc,
            mode,
            origin,
            dumb: None,
            fb: None,
            last_fb: None,
            presented_seq: 0,
            flip_pending: None,
            flip_submitted: 0,
            flip_completed: 0,
            crtc_set: false,
            backend,
            needs_dirtyfb,
            master_denials: 0,
            flip_denials: 0,
            fatal: false,
            render_errors: 0,
            pending_damage: std::collections::VecDeque::new(),
            damage_seq: 0,
            staged: None,
            map_ptr: std::ptr::null_mut(),
            map_pitch: 0,
            hwcursor: super::hwcursor::HwCursor::new(),
            scanout_share: None,
            atomic,
            direct_fbs: Vec::new(),
            direct_buf: None,
            direct_dead: false,
            direct_flip_fails: 0,
            stats: super::output_stats::OutputStats::new(),
            dump_done: 0,
            vrr_prop,
            vrr_on: false,
            leased: false,
            scanout_ring,
            scanout_scanning: None,
            scanout_pending: None,
        })
    }
}

/// Build the direct-drain scanout ring for an output — PARITIES
/// dumb BOs, each exported as a PRIME dmabuf and imported by the
/// renderer as its per-parity drain target. With the ring live
/// the GPU writes composited frames straight into scanout memory
/// and presenting is a pure flip: no CPU copy, ever. Any failure
/// — allocation, export, import — tears down what was built and
/// returns empty: the standard shape either lands whole or the
/// cpu-copy fallback stays in charge. Shared by output creation
/// and the remodeset path.
pub(crate) fn build_scanout_ring(
    card: &super::render::Card,
    backend: &mut dyn crate::renderer::Backend,
    w: u32,
    h: u32,
) -> Vec<super::render::ScanoutBo> {
    use drm::buffer::Buffer as _;
    let mut bos = Vec::new();
    for _ in 0..crate::renderer::vulkan::PARITIES {
        let built = (|| -> Option<super::render::ScanoutBo> {
            let mut db = card
                .create_dumb_buffer((w, h), drm::buffer::DrmFourcc::Xrgb8888, 32)
                .ok()?;
            let fb = card.add_framebuffer(&db, 24, 32).ok()?;
            let pitch = db.pitch() as usize;
            let map_ptr = match card.map_dumb_buffer(&mut db) {
                Ok(mut map) => {
                    let p = map.as_mut().as_mut_ptr();
                    // Same lifetime trick as the fallback BO —
                    // the mapping lives for the rest of the run.
                    std::mem::forget(map);
                    p
                }
                Err(_) => return None,
            };
            let prime = card
                .buffer_to_prime_fd(db.handle(), libc::O_CLOEXEC as u32)
                .ok()?;
            Some(super::render::ScanoutBo {
                db,
                fb,
                map_ptr,
                pitch,
                prime,
            })
        })();
        match built {
            Some(bo) => bos.push(bo),
            None => {
                // Partial rings are useless — parity i must map
                // to slot i for every i. Destroy what was built
                // so failed setups don't leak kernel objects.
                for bo in bos.drain(..) {
                    let _ = card.destroy_framebuffer(bo.fb);
                    let _ = card.destroy_dumb_buffer(bo.db);
                }
                return Vec::new();
            }
        }
    }
    let triples: Vec<(std::os::fd::RawFd, usize, usize)> = bos
        .iter()
        .map(|bo| (bo.prime.as_raw_fd(), bo.pitch, bo.pitch * h as usize))
        .collect();
    if backend.scanout_import(&triples) {
        return bos;
    }
    for bo in bos.drain(..) {
        let _ = card.destroy_framebuffer(bo.fb);
        let _ = card.destroy_dumb_buffer(bo.db);
    }
    Vec::new()
}
