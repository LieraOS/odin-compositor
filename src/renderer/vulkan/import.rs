// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Client dmabuf import — a wl_buffer wrapping a dmabuf becomes
//! a sampled VkImage bound to the client's own memory: zero
//! memcpy, zero staging, and the texture content tracks the
//! buffer live because it IS the buffer. This is what turns
//! fullscreen XWayland/EGL clients from an ~8 MB-per-frame CPU
//! readback over PCIe into a bare image import.
//!
//! Split into two halves because the object creation runs on
//! the import worker thread while the layout transition must be
//! recorded by the render thread into its own command buffer:
//!
//! - `create_dma_objects` — vkCreateImage/vkAllocateMemory/
//!   vkBindImageMemory/vkCreateImageView. This is the expensive
//!   part (measured 5-14 ms per import on NVIDIA, and video
//!   playback streams a fresh dmabuf every frame). Vulkan
//!   requires external synchronization per OBJECT, not per
//!   device, so creating independent images concurrently with
//!   rendering is spec-legal.
//! - `record_dma_barrier` — the UNDEFINED→GENERAL layout
//!   transition, recorded by the render thread when it adopts
//!   a finished import. Recording is cheap; ordering inside
//!   the submission guarantees the barrier completes before
//!   any sampling draw.

use super::target::Tex;
use anyhow::{Context, Result};
use ash::vk;
use std::os::fd::{IntoRawFd, OwnedFd};

/// fourcc 'XR24' — XRGB needs the alpha channel forced opaque
/// in the view swizzle (the X bits are undefined).
const FMT_XRGB8888: u32 = 0x3432_5258;

/// Create the image/memory/view triple for a single-plane
/// dmabuf. Runs on the import worker thread — takes the raw
/// device, never a command buffer. `fd` is the dup'd plane fd
/// the driver takes ownership of on success; on any failure it
/// is closed here. Returns Err on any driver refusal — the
/// caller marks the buffer id and the draw path falls back to
/// the mmap'd upload.
pub(crate) fn create_dma_objects(
    dev: &ash::Device,
    has_modifier_ext: bool,
    has_dma_buf_ext: bool,
    fd: OwnedFd,
    offset: u64,
    stride: u32,
    modifier: u64,
    format: u32,
    w: u32,
    h: u32,
) -> Result<Tex> {
    if !has_modifier_ext || !has_dma_buf_ext {
        anyhow::bail!("vulkan: modifier/dma-buf extension missing");
    }
    // Cost probe, worker-side now: the import cost no longer
    // stalls the render thread, but the numbers still tell how
    // much latency a fresh frame carries before it can draw
    // zero-copy — and whether the worker keeps up with video.
    let t_import = std::time::Instant::now();
    let mut ext_img = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    // Explicit-modifier declaration: the client's modifier —
    // LINEAR for shm-exported buffers, a tiled driver modifier
    // (e.g. NVIDIA block-linear) for real GPU allocations.
    // dmabuf.rs already rejected anything outside the sampled
    // set, so the driver accepts this create.
    let planes = [vk::SubresourceLayout::default()
        .offset(offset)
        .row_pitch(stride as u64)
        .size(0)
        .array_pitch(0)
        .depth_pitch(0)];
    let mut mod_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
        .drm_format_modifier(modifier)
        .plane_layouts(&planes);
    let image = unsafe {
        dev.create_image(
            &vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::B8G8R8A8_UNORM)
                .extent(vk::Extent3D {
                    width: w,
                    height: h,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(vk::ImageUsageFlags::SAMPLED)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .push_next(&mut ext_img)
                .push_next(&mut mod_info),
            None,
        )
    }
    .context("vkCreateImage (dmabuf import)")?;
    let reqs = unsafe { dev.get_image_memory_requirements(image) };
    if reqs.memory_type_bits == 0 {
        unsafe { dev.destroy_image(image, None) };
        anyhow::bail!("dmabuf import: no allowed memory types");
    }
    // Dedicated + imported: the fd's own memory backs the image.
    let ty = reqs.memory_type_bits.trailing_zeros();
    let dup = fd.into_raw_fd();
    let mut imp = vk::ImportMemoryFdInfoKHR::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
        .fd(dup);
    let mut ded = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let mem = unsafe {
        dev.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(reqs.size)
                .memory_type_index(ty)
                .push_next(&mut ded)
                .push_next(&mut imp),
            None,
        )
    };
    let mem = match mem {
        Ok(m) => m,
        Err(err) => {
            unsafe {
                dev.destroy_image(image, None);
                libc::close(dup);
            }
            return Err(err).context("vkAllocateMemory (dmabuf import)");
        }
    };
    if let Err(err) = unsafe { dev.bind_image_memory(image, mem, 0) } {
        unsafe {
            dev.destroy_image(image, None);
            dev.free_memory(mem, None);
        }
        return Err(err).context("vkBindImageMemory (dmabuf import)");
    }
    // XRGB has no real alpha bits — pin the channel to 1 in the
    // view so sampling never multiplies garbage into the blend.
    let a_swizzle = if format == FMT_XRGB8888 {
        vk::ComponentSwizzle::ONE
    } else {
        vk::ComponentSwizzle::IDENTITY
    };
    let view = unsafe {
        dev.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(vk::Format::B8G8R8A8_UNORM)
                .components(vk::ComponentMapping {
                    r: vk::ComponentSwizzle::IDENTITY,
                    g: vk::ComponentSwizzle::IDENTITY,
                    b: vk::ComponentSwizzle::IDENTITY,
                    a: a_swizzle,
                })
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                }),
            None,
        )
    };
    let view = match view {
        Ok(v) => v,
        Err(err) => {
            unsafe {
                dev.destroy_image(image, None);
                dev.free_memory(mem, None);
            }
            return Err(err).context("vkCreateImageView (dmabuf import)");
        }
    };
    let ms = t_import.elapsed().as_secs_f64() * 1000.0;
    if ms > 3.0 {
        tracing::warn!(
            ms = (ms * 10.0).round() / 10.0,
            w,
            h,
            "slow dmabuf import — worker-side latency for fresh frames"
        );
    }
    Ok(Tex::imported(image, mem, view, w, h))
}

/// Record the one-time UNDEFINED→GENERAL layout transition for
/// a freshly imported image. Render-thread only: the barrier
/// lands in the frame's own command buffer ahead of every draw
/// that samples the texture, so submission order alone is the
/// synchronization. Afterwards the image stays GENERAL for its
/// whole life (same layout discipline as pooled upload
/// textures).
pub(crate) fn record_dma_barrier(dev: &ash::Device, cmd: vk::CommandBuffer, image: vk::Image) {
    unsafe {
        dev.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::SHADER_READ)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::GENERAL)
                .image(image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                })],
        );
    }
}
