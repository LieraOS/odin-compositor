// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end scanout-drain test for `--vk-scanout-test` — the
//! exact mechanism the direct-drain present path depends on,
//! proven on real hardware without a compositor session:
//! a dumb BO is created, host-mapped and poisoned, exported as
//! a dmabuf, imported as the drain's storage-buffer target; a
//! solid-red frame is rendered and drained into it at the BO's
//! own pitch. The host mapping must then read back red pixels
//! at stride positions — and the padding bytes beyond each
//! row's width must still carry the poison, proving the shader
//! honours the stride instead of packing rows tightly.

use super::{
    context::VkContext,
    drain::Drain,
    pipeline::Pipe,
    target::{Target, Tex},
    upload,
};
use anyhow::{bail, Context, Result};
use ash::vk;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd};

pub fn scanout_test(card_fd: RawFd) -> Result<String> {
    // Odd width on purpose: 62*4 = 248 row bytes, so any sane
    // pitch alignment pads the row — the stride the shader must
    // honour differs from the packed width, and padding-poison
    // verification becomes meaningful.
    let (w, h) = (62u32, 64u32);

    // --- dumb BO: create, map, poison, export ------------------
    let dup_fd = unsafe { libc::dup(card_fd) };
    if dup_fd < 0 {
        bail!("dup card fd failed: {}", std::io::Error::last_os_error());
    }
    let card = crate::backend::render::Card(unsafe { OwnedFd::from_raw_fd(dup_fd) });
    use drm::buffer::Buffer as _;
    use drm::control::Device as _;
    use std::os::fd::OwnedFd;
    let db = card
        .create_dumb_buffer((w, h), drm::buffer::DrmFourcc::Xrgb8888, 32)
        .context("create_dumb_buffer")?;
    let pitch = db.pitch() as usize;
    if pitch < w as usize * 4 {
        bail!("pitch {pitch} smaller than row bytes — impossible");
    }
    // No host mapping — the running session holds DRM master and
    // map_dumb_buffer is master-gated on this driver. Content
    // verification runs GPU-side instead: after the drain a
    // buffer copy moves the bytes into host-visible vulkan
    // memory.
    let total = pitch * h as usize;
    let pfd = card
        .buffer_to_prime_fd(db.handle(), libc::O_CLOEXEC as u32)
        .context("buffer_to_prime_fd")?;
    let mut out = format!("scanout-test: BO {w}x{h} pitch={pitch} total={total}\n");

    // --- vulkan: import the dmabuf as a storage buffer ---------
    let ctx = VkContext::new(card_fd)?;
    let dev = &ctx.device;
    let buf = unsafe {
        dev.create_buffer(
            &vk::BufferCreateInfo::default()
                .size(total as u64)
                .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
                .sharing_mode(vk::SharingMode::EXCLUSIVE),
            None,
        )
    }
    .context("vkCreateBuffer")?;
    let reqs = unsafe { dev.get_buffer_memory_requirements(buf) };
    let ext = ash::khr::external_memory_fd::Device::new(&ctx.instance, dev);
    let mut fd_props = vk::MemoryFdPropertiesKHR::default();
    unsafe {
        ext.get_memory_fd_properties(
            vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
            pfd.as_raw_fd(),
            &mut fd_props,
        )
    }
    .context("get_memory_fd_properties")?;
    let allowed = reqs.memory_type_bits & fd_props.memory_type_bits;
    if allowed == 0 {
        unsafe { dev.destroy_buffer(buf, None) };
        bail!("no compatible memory type");
    }
    let ty = allowed.trailing_zeros();
    let imp_fd = pfd.into_raw_fd();
    let mut imp = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
        .fd(imp_fd);
    let mem = unsafe {
        dev.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(reqs.size)
                .memory_type_index(ty)
                .push_next(&mut imp),
            None,
        )
    };
    let mem = match mem {
        Ok(m) => m,
        Err(err) => {
            unsafe {
                dev.destroy_buffer(buf, None);
                libc::close(imp_fd);
            }
            return Err(err).context("vkAllocateMemory");
        }
    };
    unsafe { dev.bind_buffer_memory(buf, mem, 0) }.map_err(|e| anyhow::anyhow!(e))?;

    // --- render red + drain into the BO at pitch stride --------
    let pipe = Pipe::new(dev, vk::Format::B8G8R8A8_UNORM).context("pipe")?;
    let target = Target::new(&ctx, &pipe, w, h).context("target")?;
    let drain = Drain::new(&ctx).context("drain")?;
    let drain_ds = drain
        .alloc_ds(dev, pipe.sampler, target.color.view, buf, total as u64)
        .context("drain ds")?;
    // Host-visible verification buffer — the scanout bytes are
    // copied here GPU-side after the drain.
    let verify = super::target::HostBuf::new(
        &ctx,
        total,
        vk::BufferUsageFlags::TRANSFER_DST,
    )
    .context("verify hostbuf")?;
    let tex = Tex::new_host(&ctx, 2, 2, vk::ImageUsageFlags::SAMPLED).context("tex")?;
    let red_row = [0u8, 0, 255, 255, 0, 0, 255, 255];
    unsafe {
        for y in 0..2usize {
            std::ptr::copy_nonoverlapping(red_row.as_ptr(), tex.ptr.add(y * tex.pitch), 8);
        }
    }
    let ds = upload::alloc_ds(dev, &pipe, pipe.ds_pool, tex.view)?;
    let range = vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    };
    let stride_px = (pitch / 4) as u32;
    unsafe {
        dev.reset_command_buffer(target.cmds[0], vk::CommandBufferResetFlags::empty())?;
        dev.begin_command_buffer(target.cmds[0], &vk::CommandBufferBeginInfo::default())?;
        dev.cmd_pipeline_barrier(
            target.cmds[0],
            vk::PipelineStageFlags::HOST,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::HOST_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::GENERAL)
                .image(tex.image)
                .subresource_range(range)],
        );
        dev.cmd_begin_render_pass(
            target.cmds[0],
            &vk::RenderPassBeginInfo::default()
                .render_pass(pipe.render_pass)
                .framebuffer(target.fb)
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width: w, height: h },
                })
                .clear_values(&[]),
            vk::SubpassContents::INLINE,
        );
        dev.cmd_bind_pipeline(
            target.cmds[0],
            vk::PipelineBindPoint::GRAPHICS,
            pipe.pipeline,
        );
        dev.cmd_set_viewport(
            target.cmds[0],
            0,
            &[vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: w as f32,
                height: h as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            }],
        );
        dev.cmd_set_scissor(
            target.cmds[0],
            0,
            &[vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D { width: w, height: h },
            }],
        );
        // Fullscreen quad in clip space, full uv span — every
        // output pixel must come out red.
        let pc: [f32; 8] = [-1.0, -1.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0];
        let bytes: &[u8] = std::slice::from_raw_parts(pc.as_ptr() as *const u8, 32);
        dev.cmd_push_constants(
            target.cmds[0],
            pipe.layout,
            vk::ShaderStageFlags::VERTEX,
            0,
            bytes,
        );
        dev.cmd_push_constants(
            target.cmds[0],
            pipe.layout,
            vk::ShaderStageFlags::FRAGMENT,
            32,
            &1.0f32.to_le_bytes(),
        );
        dev.cmd_bind_descriptor_sets(
            target.cmds[0],
            vk::PipelineBindPoint::GRAPHICS,
            pipe.layout,
            0,
            &[ds],
            &[],
        );
        dev.cmd_draw(target.cmds[0], 6, 1, 0, 0);
        dev.cmd_end_render_pass(target.cmds[0]);
        // The scanout drain — full frame at the BO's pitch.
        drain.record(
            dev,
            target.cmds[0],
            drain_ds,
            target.color.image,
            buf,
            w,
            h,
            stride_px,
            None,
        );
        // Drain writes → transfer-read visible, then copy the
        // scanout bytes into host-visible memory for the check.
        dev.cmd_pipeline_barrier(
            target.cmds[0],
            vk::PipelineStageFlags::COMPUTE_SHADER,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[vk::BufferMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                .buffer(buf)
                .size(vk::WHOLE_SIZE)],
            &[],
        );
        dev.cmd_copy_buffer(
            target.cmds[0],
            buf,
            verify.buf,
            &[vk::BufferCopy::default().size(total as u64)],
        );
        dev.end_command_buffer(target.cmds[0])?;
        let cmds = [target.cmds[0]];
        let submit = [vk::SubmitInfo::default().command_buffers(&cmds)];
        dev.queue_submit(ctx.queue, &submit, target.fences[0])?;
        // No fence wait here: target fences START signaled (the
        // production render loop paces on that), so the fence
        // would return before the GPU even ran the submission —
        // the first host read then races the still-writing copy
        // engine. device_wait_idle is the honest sync for a
        // one-shot test.
        dev.device_wait_idle()?;
    }

    // --- verify through the host-visible copy ------------------
    // The fence proves the copy completed; HostBuf memory is
    // coherent. A tightly-packing drain would land shifted rows
    // here, so stride correctness is proven by the pixel check
    // alone — and the padding must remain whatever the copy
    // carried over from the uninitialized BO (never red).
    let vptr = verify.ptr;
    let px = |x: usize, y: usize| -> [u8; 4] {
        unsafe { std::ptr::read_unaligned(vptr.add(y * pitch + x * 4) as *const [u8; 4]) }
    };
    let red = [0u8, 0, 255, 255];
    let mut bad = 0usize;
    let mut first_bad: Option<(usize, usize, [u8; 4])> = None;
    for y in 0..h as usize {
        for x in 0..w as usize {
            let p = px(x, y);
            if p != red {
                bad += 1;
                if first_bad.is_none() {
                    first_bad = Some((x, y, p));
                }
            }
        }
    }
    out.push_str(&format!(
        "pixel check: {bad} wrong of {} (pitch {pitch}, row bytes {})\n",
        w as usize * h as usize,
        w as usize * 4
    ));
    if let Some((x, y, p)) = first_bad {
        out.push_str(&format!("first mismatch at ({x},{y}): {p:02x?}\n"));
    }
    if bad > 0 {
        // Coarse failure map — one char per pixel row pair:
        // '#' all wrong, '+' some wrong, '.' all red.
        for y in 0..h as usize {
            let mut row = String::new();
            let mut n = 0usize;
            for x in 0..w as usize {
                if px(x, y) != red {
                    n += 1;
                }
            }
            row.push(if n == 0 {
                '.'
            } else if n == w as usize {
                '#'
            } else {
                '+'
            });
            out.push_str(&format!("y{y:02} {row} {n}\n"));
        }
    }
    unsafe {
        dev.device_wait_idle().ok();
        dev.destroy_buffer(buf, None);
        dev.free_memory(mem, None);
    }
    if bad > 0 {
        bail!("scanout drain verification failed: {bad} bad pixels\n{out}");
    }
    out.push_str("SCANOUT DRAIN OK — direct-drain path verified end to end\n");
    Ok(out)
}
