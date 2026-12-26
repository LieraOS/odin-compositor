// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Dumb-BO → Vulkan buffer import probe — the feasibility gate
//! for the direct-drain scanout path. Creates a real dumb BO on
//! the DRM node, exports it as a PRIME dmabuf, imports that fd
//! as device memory bound to a STORAGE buffer — exactly what a
//! direct-drain target needs — and reports the memory type it
//! landed on. Proves the mechanism on real hardware before the
//! render path is rebuilt around it.

use anyhow::{Context, Result};
use ash::vk;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};

use super::context::VkContext;

pub fn boimport_probe(card_fd: RawFd, w: u32, h: u32) -> Result<String> {
    // Dup the caller's fd — the Card wrapper owns its fd and
    // would close the probe input on drop.
    let dup_fd = unsafe { libc::dup(card_fd) };
    if dup_fd < 0 {
        anyhow::bail!("dup card fd failed: {}", std::io::Error::last_os_error());
    }
    let card = crate::backend::render::Card(unsafe { OwnedFd::from_raw_fd(dup_fd) });
    use drm::buffer::Buffer as _;
    use drm::control::Device as _;
    let db = card
        .create_dumb_buffer((w, h), drm::buffer::DrmFourcc::Xrgb8888, 32)
        .context("create_dumb_buffer")?;
    let pitch = db.pitch();
    let pfd = card
        .buffer_to_prime_fd(db.handle(), libc::O_CLOEXEC as u32)
        .context("buffer_to_prime_fd")?;
    let mut out = format!(
        "dumb BO {w}x{h} pitch={pitch} bytes={} -> dmabuf fd {}\n",
        pitch as u64 * h as u64,
        pfd.as_raw_fd()
    );

    // Vulkan side: a STORAGE buffer covering the BO, then import
    // the dmabuf's memory and bind it.
    let ctx = VkContext::new(card_fd)?;
    let dev = &ctx.device;
    let buf = unsafe {
        dev.create_buffer(
            &vk::BufferCreateInfo::default()
                .size(pitch as u64 * h as u64)
                .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
                .sharing_mode(vk::SharingMode::EXCLUSIVE),
            None,
        )
    }
    .context("vkCreateBuffer")?;
    let reqs = unsafe { dev.get_buffer_memory_requirements(buf) };
    out.push_str(&format!(
        "buf reqs: size={} align={} type_bits={:#x}\n",
        reqs.size, reqs.alignment, reqs.memory_type_bits
    ));

    // Which memory types may the fd's memory land on? The
    // intersection with the buffer's own mask decides whether
    // a drain target can be imported at all.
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
    out.push_str(&format!(
        "fd allows types {:#x} — compatible mask {:#x}\n",
        fd_props.memory_type_bits, allowed
    ));
    if allowed == 0 {
        unsafe { dev.destroy_buffer(buf, None) };
        anyhow::bail!("no compatible memory type — direct drain impossible");
    }
    let ty = allowed.trailing_zeros();
    let ty_props = ctx.mem_props.memory_types[ty as usize].property_flags;
    out.push_str(&format!("import lands on type {ty} flags {ty_props:?}\n"));

    // Ownership of the fd moves to the driver on success; on
    // failure it stays ours and must be closed manually.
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
            return Err(err).context("vkAllocateMemory (dmabuf import)");
        }
    };
    if let Err(err) = unsafe { dev.bind_buffer_memory(buf, mem, 0) } {
        unsafe {
            dev.destroy_buffer(buf, None);
            dev.free_memory(mem, None);
        }
        return Err(err).context("vkBindBufferMemory (dmabuf import)");
    }
    out.push_str("IMPORT OK — direct drain target feasible\n");
    unsafe {
        dev.destroy_buffer(buf, None);
        dev.free_memory(mem, None);
    }
    Ok(out)
}
