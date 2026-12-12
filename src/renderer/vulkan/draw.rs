// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-surface draw queueing — texture upload through the
//! wl_buffer cache plus clip-space math for one quad.

use super::context;
use super::target::Tex;
use super::import_worker::ImportWorker;
use super::{upload, upload_dma, ImpTex, OutputSpec};
use crate::compositor::shm::DmaRef;
use anyhow::Result;
use std::os::fd::AsRawFd;
use ash::vk;


/// A queued draw — descriptor set + clip rect + uv rect. The
/// texture lives in the backend's cache keyed by wl_buffer id,
/// so pointer-only frames never touch the GPU allocator.
pub(super) struct Draw {
    pub(super) ds: vk::DescriptorSet,
    pub(super) ndc: [f32; 4],
    /// Texture-space crop — [0,0,1,1] draws the whole texture;
    /// wp_viewporter src rects land here.
    pub(super) uv: [f32; 4],
    /// wp_alpha_modifier multiplier — pushed to the fragment
    /// stage at offset 32 of the push-constant block.
    pub(super) alpha: f32,
    /// Spatial payload — when set, this draw goes through the
    /// spatial pipeline: (mvp, tint, ord) where ord is the
    /// painter index (far→near) the scene generator assigned.
    pub(super) sp: Option<([f32; 16], [f32; 4], u32)>,
}

/// What the draw's quad means in output space — the 2D path
/// carries a global rect, the spatial path a ready projection
/// plus the tint and painter index.
pub(super) enum Geo {
    /// Global scene rect — ndc gets computed per output.
    Ndc { px: i32, py: i32, dw: i32, dh: i32 },
    /// Projected unit quad — the spatial scene's mvp + tint +
    /// painter order.
    Spatial {
        mvp: [f32; 16],
        tint: [f32; 4],
        ord: u32,
    },
}

/// Push the finished draw — the two paths share every upload
/// step and differ only in the payload they carry.
fn push_draw(
    draws: &mut Vec<Draw>,
    spec: &OutputSpec,
    geo: &Geo,
    ds: vk::DescriptorSet,
    uv: [f32; 4],
    alpha: f32,
) {
    match geo {
        Geo::Ndc { px, py, dw, dh } => {
            // Global coords → output-local → clip space. NDC y
            // runs bottom→top on this driver stack — verified by
            // the half-screen selftest. Window top maps to +1.
            let (w, h) = (spec.w as f32, spec.h as f32);
            let x0 = (*px - spec.ox) as f32 / w * 2.0 - 1.0;
            let y0 = 1.0 - (*py - spec.oy) as f32 / h * 2.0;
            let x1 = (*px + *dw - spec.ox) as f32 / w * 2.0 - 1.0;
            let y1 = 1.0 - (*py + *dh - spec.oy) as f32 / h * 2.0;
            draws.push(Draw {
                ds,
                ndc: [x0, y0, x1, y1],
                uv,
                alpha,
                sp: None,
            });
        }
        Geo::Spatial { mvp, tint, ord } => {
            draws.push(Draw {
                ds,
                ndc: [0.0; 4],
                uv,
                alpha: 0.0,
                sp: Some((*mvp, *tint, *ord)),
            });
        }
    }
}

/// Queue one texture-backed quad: upload into the wl_buffer
/// cache on first sight, allocate a descriptor set, compute
/// clip-space coords from global scene position. `dw`,`dh` is
/// the quad's on-screen extent — the viewport's dst size can
/// differ from the buffer dims. A free function taking field
/// refs — `render` holds `&self.ctx.device` for its whole body,
/// so `&mut self` methods can't borrow.
#[allow(clippy::too_many_arguments)]
pub(super) fn queue_draw(
    ctx: &context::VkContext,
    pipe: &super::pipeline::Pipe,
    cmd: vk::CommandBuffer,
    ds_pool: vk::DescriptorPool,
    arena: &mut Option<super::target::Arena>,
    tex_cache: &mut std::collections::HashMap<wayland_server::backend::ObjectId, (u64, Tex)>,
    tex_pool: &mut std::collections::HashMap<(u32, u32), Vec<Tex>>,
    draws: &mut Vec<Draw>,
    live: &mut std::collections::HashSet<wayland_server::backend::ObjectId>,
    spec: &OutputSpec,
    buf_id: wayland_server::backend::ObjectId,
    // The surface's committed content version — a mismatch
    // means the client rewrote this buffer id and the cached
    // texture holds stale pixels.
    gen: u64,
    src: *const u8,
    stride: usize,
    sw: i32,
    sh: i32,
    geo: &Geo,
    uv: [f32; 4],
    alpha: f32,
    // Buffer-space damage of this commit — `Some` lets a
    // dimension-matching cached texture patch only the changed
    // rows instead of a full re-upload. `None` = full upload.
    damage: Option<&[(i32, i32, i32, i32)]>,
    // The commit generation the damage accumulation started at.
    // The patch is valid for THIS backend's cache only when the
    // cached texture's generation is not older than that start —
    // otherwise commits another output consumed and cleared are
    // missing from the rects, and a patch would bake stale
    // pixels into the texture. Damage state is shared across
    // outputs while texture caches are per-backend, so this
    // check is the correctness boundary.
    dmg_since: u64,
    // DMA staging — `Some` uploads through
    // `vkCmdCopyBufferToImage` into OPTIMAL/VRAM textures,
    // `None` keeps the memcpy-into-linear fallback.
    mut staging: Option<&mut upload_dma::Staging>,
    // dmabuf descriptor + the import cache when this wl_buffer
    // wraps GPU memory — `Some` tries the zero-copy image import
    // before falling back to the mmap'd upload path.
    dma: Option<&DmaRef>,
    imp: &mut std::collections::HashMap<wayland_server::backend::ObjectId, ImpTex>,
    imp_worker: &mut ImportWorker,
    // Surface → last drawn buffer id, for the never-invisible
    // fallback while a fresh import is in flight.
    imp_surf: &mut std::collections::HashMap<
        wayland_server::backend::ObjectId,
        wayland_server::backend::ObjectId,
    >,
    imp_bad: &mut std::collections::HashSet<wayland_server::backend::ObjectId>,
    // Replaced textures land here — destroyed/re-pooled only at
    // the retirement sweep so an in-flight submission's descriptor
    // set never points at freed memory.
    tex_retire: &mut Vec<(Tex, u64)>,
    // Frame sequence of the current render pass — tags retired
    // textures so their destruction waits out the pipeline.
    frame_seq: u64,
    // The drawing surface's id — the shm texture cache keys on
    // it, NOT the wl_buffer id: the texture mirrors the last
    // shown frame, so commit damage (a frame diff by spec) can
    // always patch it no matter which buffer was attached.
    // A/B buffer alternation then costs a rect patch instead
    // of a full re-upload every frame.
    surf_key: wayland_server::backend::ObjectId,
    // Starvation report: when the current frame's import is
    // genuinely in flight and nothing could be drawn, the
    // surface's global rect lands here so the frame chain
    // keeps itself alive for exactly this region — never
    // a fullscreen flood for one waiting window.
    starved: &mut Vec<(i32, i32, i32, i32)>,
) -> Result<()> {
    {
        live.insert(surf_key.clone());
        live.insert(buf_id.clone());
        // dmabuf path: the texture IS the client's memory —
        // imported once per (id, fd), every later commit just
        // re-samples. No upload ever runs for these buffers.
        if let Some(d) = dma {
            // Identity is the wl_buffer id alone: one buffer
            // object wraps exactly one dmabuf for its whole
            // lifetime, and a zero-copy import never needs
            // redoing — the texture IS the client's memory and
            // rewrites are visible without any re-import. An
            // fd-number comparison here was meaningless (every
            // frame dup's a fresh descriptor whose number never
            // matches the one stored at import time) and
            // poisonous: it re-requested every import every
            // frame, flooded the worker, and starved second
            // outputs into an import-reap-import loop where no
            // frame ever landed.
            // The cache now deliberately outlives scene presence
            // (grace eviction) — pooled buffers recommit after a
            // frame or two out of view, and object ids recycle
            // after client-side destroys. The dma-buf inode is
            // the collision-proof identity: one fstat per drawn
            // surface per frame — microseconds against an object
            // creation.
            let cur_ino = unsafe {
                let mut st: libc::stat = std::mem::zeroed();
                if libc::fstat(d.fd.as_raw_fd(), &mut st) == 0 {
                    st.st_ino
                } else {
                    0
                }
            };
            let need_new = imp
                .get(&buf_id)
                .map(|it| it.tex.w != sw as u32 || it.tex.h != sh as u32 || it.ino != cur_ino)
                .unwrap_or(true);
            if need_new && !imp_bad.contains(&buf_id) {
                // Import creation runs on the worker thread —
                // 5-14 ms per buffer must never stall this frame.
                // Until the finished texture lands in the cache
                // (adopted at frame start), the draw falls through
                // to the mmap'd upload path below: same pixels,
                // just not zero-copy yet.
                imp_worker.request(&buf_id, d, sw.max(0) as u32, sh.max(0) as u32);
            }
            if let Some(it) = imp.get_mut(&buf_id) {
                it.last_seq = frame_seq;
                // This texture is what the surface shows now —
                // remember it as the fallback frame for future
                // in-flight commits.
                imp_surf.insert(surf_key.clone(), buf_id.clone());
                let ds = upload::alloc_ds(&ctx.device, pipe, ds_pool, it.tex.view)?;
                push_draw(draws, spec, geo, ds, uv, alpha);
                return Ok(());
            }
            // The fresh commit's import is still on the worker.
            // A compositor surface shows its previous frame or
            // its new frame — never nothing: draw the texture
            // this surface last landed, if it is still cached.
            // The one-frame-stale pixels are imperceptible; an
            // invisible window is not. The fallback's buffer id
            // joins the live set so the eviction sweep cannot
            // reap the texture out from under this very draw.
            if let Some(prev) = imp_surf.get(&surf_key).cloned() {
                if let Some(it) = imp.get_mut(&prev) {
                    it.last_seq = frame_seq;
                    live.insert(prev);
                    let ds = upload::alloc_ds(&ctx.device, pipe, ds_pool, it.tex.view)?;
                    push_draw(draws, spec, geo, ds, uv, alpha);
                    return Ok(());
                }
            }
            // Genuinely new surface (or its fallback already
            // evicted) and no CPU view — nothing to draw yet.
            // Import refused → drop into the mmap'd path below.
        }
        // No CPU view and no imported texture — nothing to draw.
        // When the missing pixels are genuinely on their way
        // (import in flight, not failed, not absent), report
        // the starvation: the render loop re-damages exactly
        // this rect so adoption gets its frame even after the
        // user's input goes quiet.
        if src.is_null() {
            if dma.is_some() && imp_worker.in_flight(&buf_id) {
                // The re-damage keeps the frame chain alive until
                // the import lands. 2D rects damage where the
                // window sits; a city billboard has no meaningful
                // 2D rect — its home is the whole spatial output,
                // so the output's own rect carries the chain.
                // Without this the chain died the moment the
                // scene went idle: the adoption at frame start
                // never ran again and the building's face stayed
                // empty forever.
                match geo {
                    Geo::Ndc { px, py, dw, dh } => starved.push((*px, *py, *dw, *dh)),
                    Geo::Spatial { .. } => {
                        starved.push((spec.ox, spec.oy, spec.w as i32, spec.h as i32))
                    }
                }
            }
            return Ok(());
        }
        let stale = tex_cache
            .get(&surf_key)
            .map(|(g, _)| *g != gen)
            .unwrap_or(true);
        if stale {
            // New frame with client-reported damage: patch the
            // persistent texture in place — it holds exactly the
            // frame the rects diff against. Anything else takes
            // the full-upload path (size change, damage-less
            // attach, viewport, or an untracked state).
            let can_patch = damage.is_some()
                && tex_cache
                    .get(&surf_key)
                    .is_some_and(|(g, t)| *g >= dmg_since && t.w == sw as u32 && t.h == sh as u32);
            if can_patch {
                let (g, tex) = tex_cache.get_mut(&surf_key).unwrap();
                // A device-local texture has no host pointer —
                // it patches via staging+copy; a linear one via
                // direct row memcpy.
                if tex.ptr.is_null() {
                    if let Some(st) = staging.as_deref_mut() {
                        upload_dma::upload_rects_dma(
                            ctx,
                            cmd,
                            st,
                            tex,
                            src,
                            stride,
                            damage.unwrap(),
                        )?;
                    }
                } else {
                    upload::upload_rects(ctx, cmd, tex, src, stride, damage.unwrap());
                }
                *g = gen;
            } else {
                let fresh = match staging.as_deref_mut() {
                    Some(st) => {
                        upload_dma::upload_tex_dma(ctx, cmd, st, src, stride, sw, sh, tex_pool)?
                    }
                    None => {
                        upload::upload_tex(ctx, cmd, src, stride, sw, sh, tex_pool, arena.as_mut())?
                    }
                };
                // The replaced texture may still be sampled by an
                // in-flight submission — defer pooling/destroy to
                // the retirement sweep instead of recycling live
                // GPU memory.
                if let Some((_, old)) = tex_cache.insert(surf_key.clone(), (gen, fresh)) {
                    tex_retire.push((old, frame_seq));
                }
            }
        }
        let tex = &tex_cache[&surf_key].1;
        let ds = upload::alloc_ds(&ctx.device, pipe, ds_pool, tex.view)?;
        push_draw(draws, spec, geo, ds, uv, alpha);
        Ok(())
    }
}

/// Queue one compositor-owned solid rect — the SSD frame parts
/// and future chrome draw as a 1×1 texture scaled to the rect,
/// so the existing quad pipeline carries them unchanged. One
/// texture per distinct color, created on first sight and kept
/// for the backend's life; descriptor sets allocate per draw
/// like every other path.
#[allow(clippy::too_many_arguments)]
pub(super) fn queue_fill(
    ctx: &context::VkContext,
    pipe: &super::pipeline::Pipe,
    ds_pool: vk::DescriptorPool,
    fills: &mut std::collections::HashMap<u32, Tex>,
    spec: &OutputSpec,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    rgba: [u8; 4],
    draws: &mut Vec<Draw>,
) -> Result<()> {
    if w <= 0 || h <= 0 {
        return Ok(());
    }
    let key = u32::from_le_bytes(rgba);
    if let std::collections::hash_map::Entry::Vacant(e) = fills.entry(key) {
        e.insert(upload::upload_once(ctx, 1, 1, &rgba)?);
    }
    let tex = &fills[&key];
    let ds = upload::alloc_ds(&ctx.device, pipe, ds_pool, tex.view)?;
    // Global coords → output-local → clip space — the same
    // transform queue_draw applies to client quads.
    let (fw, fh) = (spec.w as f32, spec.h as f32);
    let x0 = (x - spec.ox) as f32 / fw * 2.0 - 1.0;
    let y0 = 1.0 - (y - spec.oy) as f32 / fh * 2.0;
    let x1 = (x + w - spec.ox) as f32 / fw * 2.0 - 1.0;
    let y1 = 1.0 - (y + h - spec.oy) as f32 / fh * 2.0;
    draws.push(Draw {
        ds,
        ndc: [x0, y0, x1, y1],
        uv: [0.0, 0.0, 1.0, 1.0],
        alpha: 1.0,
        sp: None,
    });
    Ok(())
}

/// Queue one spatial solid quad — grid/floor geometry rides a
/// shared 1×1 white texture so `texel * tint` is the colour
/// (same trick as queue_fill, spatial push layout instead).
pub(super) fn queue_spatial_solid(
    ctx: &context::VkContext,
    pipe: &super::pipeline::Pipe,
    ds_pool: vk::DescriptorPool,
    fills: &mut std::collections::HashMap<u32, Tex>,
    mvp: [f32; 16],
    tint: [f32; 4],
    ord: u32,
    draws: &mut Vec<Draw>,
) -> Result<()> {
    let key = u32::from_le_bytes([255, 255, 255, 255]);
    if let std::collections::hash_map::Entry::Vacant(e) = fills.entry(key) {
        e.insert(upload::upload_once(ctx, 1, 1, &[255, 255, 255, 255])?);
    }
    let tex = &fills[&key];
    let ds = upload::alloc_ds(&ctx.device, pipe, ds_pool, tex.view)?;
    draws.push(Draw {
        ds,
        ndc: [0.0; 4],
        uv: [0.0, 0.0, 1.0, 1.0],
        alpha: 0.0,
        sp: Some((mvp, tint, ord)),
    });
    Ok(())
}
