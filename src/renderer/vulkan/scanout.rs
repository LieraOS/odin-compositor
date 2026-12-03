// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Direct-scanout import — a DRM dumb buffer's dmabuf fd becomes
//! a Vulkan LINEAR image the finished frame is copied into.
//!
//! Import direction, deliberately: the DRM driver allocates
//! scanout memory in its own domain, so the framebuffer is
//! CRTC-compatible by construction. Exporting Vulkan host
//! memory the other way fails at `set_crtc` on drivers whose
//! display engine can't scan generic system memory (observed:
//! EINVAL on NVIDIA).
//!
//! The copy-based design: the scene renders into the device-local
//! color attachment at VRAM speed, then ONE transfer copy moves
//! the damaged region into scanout memory. The earlier design
//! rendered the scene straight into the imported dumb BO — every
//! draw pass then read and wrote uncached host memory across PCIe,
//! which collapsed to multi-hundred-millisecond frames whenever
//! the memory bus was busy (observed: 1.7 s frames during
//! package unpacking on a GTX 1060). The copy moves each byte
//! exactly once, and only for damage.

use super::context::VkContext;
use anyhow::{Context, Result};
use ash::vk;
use std::os::fd::RawFd;

/// A dumb BO imported as a copy-target image. Never rendered
/// into directly — the scanout write is the post-pass transfer
/// copy from the device-local color attachment.
pub struct ScanImg {
    pub image: vk::Image,
    pub mem: vk::DeviceMemory,
    /// Whether the image has been transitioned out of UNDEFINED —
    /// the first copy's barrier must name UNDEFINED as the old
    /// layout, every later one TRANSFER_DST_OPTIMAL, or contents
    /// the parity still needs would be discarded.
    pub layouted: bool,
}

impl ScanImg {
    /// Import `fd` (a LINEAR dmabuf for `w`×`h` BGRA at `pitch`
    /// bytes per row) as a transfer-copy target. Returns an
    /// error whenever the driver can't import this layout — the
    /// caller then stays on the CPU-copy present path.
    pub fn import(ctx: &VkContext, fd: RawFd, w: u32, h: u32, pitch: u32) -> Result<Self> {
        if !ctx.has_modifier_ext || !ctx.has_dma_buf_ext {
            anyhow::bail!("vulkan: modifier/dma-buf extension missing");
        }
        let dev = &ctx.device;
        // The image is declared against the dmabuf's real layout:
        // DRM_FORMAT_MOD_LINEAR, one plane, driver pitch.
        let mut ext_img = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let planes = [vk::SubresourceLayout::default()
            .offset(0)
            .row_pitch(pitch as u64)
            .size(0)
            .array_pitch(0)
            .depth_pitch(0)];
        let mut mod_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(0) // DRM_FORMAT_MOD_LINEAR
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
                    // Copy destination only — the scene is never
                    // rendered into scanout memory directly.
                    .usage(vk::ImageUsageFlags::TRANSFER_DST)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE)
                    .initial_layout(vk::ImageLayout::UNDEFINED)
                    .push_next(&mut ext_img)
                    .push_next(&mut mod_info),
                None,
            )
        }
        .context("vkCreateImage (scanout import)")?;
        let reqs = unsafe { dev.get_image_memory_requirements(image) };
        // Imported memory: the dmabuf fd fills the allocation —
        // any memory type the requirements allow is correct.
        if reqs.memory_type_bits == 0 {
            unsafe { dev.destroy_image(image, None) };
            anyhow::bail!("scanout import: no allowed memory types");
        }
        let ty = reqs.memory_type_bits.trailing_zeros();
        let dup = unsafe { libc::dup(fd) };
        if dup < 0 {
            unsafe { dev.destroy_image(image, None) };
            anyhow::bail!("dup(dmabuf fd) failed");
        }
        let mut imp = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(dup);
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
                    dev.destroy_image(image, None);
                    libc::close(dup);
                }
                return Err(err).context("vkAllocateMemory (dmabuf import)");
            }
        };
        if let Err(err) = unsafe { dev.bind_image_memory(image, mem, 0) } {
            // A partial import must unwind completely — the
            // caller falls back to the CPU-copy path and this
            // state would leak otherwise.
            unsafe {
                dev.destroy_image(image, None);
                dev.free_memory(mem, None);
            }
            return Err(err).context("vkBindImageMemory (scanout import)");
        }
        Ok(Self {
            image,
            mem,
            layouted: false,
        })
    }

    pub fn destroy(&self, dev: &ash::Device) {
        unsafe {
            dev.destroy_image(self.image, None);
            dev.free_memory(self.mem, None);
        }
    }
}

/// Record the scanout copy after the render pass: the finished
/// frame moves from the device-local color attachment into the
/// imported scanout image — one transfer operation per damage
/// rect, batched into a single `vkCmdCopyImage` call.
///
/// `clip` limits the copy to damage rects (output-local pixels)
/// — `None` copies the whole frame. Rects are clamped like the
/// drain path does; overflowing the region table falls back to
/// a full copy so no damage is ever skipped. The parity's
/// accumulated clip guarantees every byte the flip can show is
/// refreshed even though the copy itself is partial.
pub fn record_scan_copy(
    dev: &ash::Device,
    cmd: vk::CommandBuffer,
    color: vk::Image,
    scan: &mut ScanImg,
    w: u32,
    h: u32,
    clip: Option<&[(i32, i32, i32, i32)]>,
) {
    /// Mirrors the drain's slot ceiling — more damage rects than
    /// this copies the full frame instead (correct, just larger).
    const MAX_REGIONS: usize = 32;
    let subresource = vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    };
    let scan_first_write = !scan.layouted;
    let old_layout = if scan.layouted {
        vk::ImageLayout::TRANSFER_DST_OPTIMAL
    } else {
        vk::ImageLayout::UNDEFINED
    };
    unsafe {
        // One barrier batch covers both images: RP writes on the
        // color attachment become transfer-readable, the scanout
        // image lands in its copy layout. The color image stays
        // in GENERAL throughout — same convention the drain uses.
        dev.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[
                vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .image(color)
                    .subresource_range(subresource),
                vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .old_layout(old_layout)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .image(scan.image)
                    .subresource_range(subresource),
            ],
        );
        scan.layouted = true;
        let layers = vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        };
        let region = |x0: i32, y0: i32, x1: i32, y1: i32| {
            vk::ImageCopy::default()
                .src_subresource(layers)
                .src_offset(vk::Offset3D { x: x0, y: y0, z: 0 })
                .dst_subresource(layers)
                .dst_offset(vk::Offset3D { x: x0, y: y0, z: 0 })
                .extent(vk::Extent3D {
                    width: (x1 - x0) as u32,
                    height: (y1 - y0) as u32,
                    depth: 1,
                })
        };
        let full = || region(0, 0, w as i32, h as i32);
        let mut regions: Vec<vk::ImageCopy> = Vec::new();
        // A never-written scanout image must be covered whole:
        // anything outside a clipped first copy would keep the
        // undefined contents the UNDEFINED transition permits.
        match if scan_first_write { None } else { clip } {
            Some(rects) if rects.len() <= MAX_REGIONS => {
                for &(rx, ry, rw, rh) in rects {
                    let x0 = rx.max(0);
                    let y0 = ry.max(0);
                    let x1 = rx.saturating_add(rw).clamp(0, w as i32);
                    let y1 = ry.saturating_add(rh).clamp(0, h as i32);
                    if x1 <= x0 || y1 <= y0 {
                        continue;
                    }
                    regions.push(region(x0, y0, x1, y1));
                }
                if regions.is_empty() {
                    regions.push(full());
                }
            }
            _ => regions.push(full()),
        }
        dev.cmd_copy_image(
            cmd,
            color,
            vk::ImageLayout::GENERAL,
            scan.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &regions,
        );
        // No trailing barrier: the scanout image never leaves
        // TRANSFER_DST_OPTIMAL again, and the next frame's copy
        // re-orders itself through the same barrier pair. The
        // CRTC reads the memory outside Vulkan's visibility
        // rules — ordering against the flip is the fence's job.
    }
}
