// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Scanout-ring import — the direct-drain half of the Vulkan
//! backend. Each ring slot is a DRM dumb BO exported as a
//! PRIME dmabuf; this module imports that memory as a Vulkan
//! STORAGE buffer plus the drain descriptor set targeting it.
//! With the ring live, the drain compute dispatch writes the
//! finished frame straight into the memory the CRTC scans —
//! the readback-and-cpu-copy path never runs again.

use anyhow::{Context, Result};
use ash::vk;

use super::{VulkanBackend, PARITIES};

/// One imported scanout BO — the Vulkan storage buffer the
/// drain targets plus the descriptor set binding it.
pub(crate) struct ScanoutImp {
    pub buf: vk::Buffer,
    pub mem: vk::DeviceMemory,
    pub ds: vk::DescriptorSet,
    /// Row stride of the BO in pixels — pitch/4, fed into the
    /// drain shader's uniform slot at record time.
    pub stride_px: u32,
}

impl VulkanBackend {
    /// Import one dmabuf as a storage buffer — the probe's
    /// exact sequence: query the fd's memory-type mask, intersect
    /// with the buffer's requirements, allocate with the import
    /// info chained. Ownership of `fd` moves to the driver on
    /// success; on failure the caller still owns it.
    fn import_bo(
        &self,
        fd: std::os::fd::RawFd,
        size: usize,
        stride_px: u32,
    ) -> Result<(vk::Buffer, vk::DeviceMemory)> {
        let dev = &self.ctx.device;
        let buf = unsafe {
            dev.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(size as u64)
                    .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )
        }
        .context("scanout vkCreateBuffer")?;
        let reqs = unsafe { dev.get_buffer_memory_requirements(buf) };
        let ext = ash::khr::external_memory_fd::Device::new(&self.ctx.instance, dev);
        let mut fd_props = vk::MemoryFdPropertiesKHR::default();
        if let Err(err) = unsafe {
            ext.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                fd,
                &mut fd_props,
            )
        } {
            unsafe { dev.destroy_buffer(buf, None) };
            return Err(err).context("scanout get_memory_fd_properties");
        }
        let allowed = reqs.memory_type_bits & fd_props.memory_type_bits;
        if allowed == 0 {
            unsafe { dev.destroy_buffer(buf, None) };
            anyhow::bail!("scanout import: no compatible memory type");
        }
        let ty = allowed.trailing_zeros();
        let mut imp = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(fd);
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
                unsafe { dev.destroy_buffer(buf, None) };
                return Err(err).context("scanout vkAllocateMemory (dmabuf import)");
            }
        };
        if let Err(err) = unsafe { dev.bind_buffer_memory(buf, mem, 0) } {
            unsafe {
                dev.destroy_buffer(buf, None);
                dev.free_memory(mem, None);
            }
            return Err(err).context("scanout vkBindBufferMemory");
        }
        let _ = stride_px;
        Ok((buf, mem))
    }
}

impl VulkanBackend {
    /// Trait implementation lives in render.rs's impl block —
    /// this is the workhorse: import every ring slot, build its
    /// drain descriptor, and only report success when ALL slots
    /// landed (a partial ring would strand the parity mapping).
    pub(crate) fn scanout_import_all(
        &mut self,
        bos: &[(std::os::fd::RawFd, usize, usize)],
    ) -> bool {
        if bos.len() != PARITIES {
            tracing::warn!(
                got = bos.len(),
                want = PARITIES,
                "scanout ring size != parities — copy path stays"
            );
            return false;
        }
        let mut imps: Vec<ScanoutImp> = Vec::new();
        for &(fd, pitch, size) in bos {
            // The import consumes a dup, never the output's own
            // fd — failure or success, the ring's prime fd stays
            // the output's business.
            let dup = unsafe { libc::dup(fd) };
            if dup < 0 {
                tracing::warn!("scanout import: dup failed — copy path stays");
                self.scanout_free(&mut imps);
                return false;
            }
            match self.import_bo(dup, size, (pitch / 4) as u32) {
                Ok((buf, mem)) => {
                    let ds = match self.drain.alloc_ds(
                        &self.ctx.device,
                        self.pipe.sampler,
                        self.target.color.view,
                        buf,
                        size as u64,
                    ) {
                        Ok(ds) => ds,
                        Err(err) => {
                            tracing::warn!(?err, "scanout drain ds alloc failed");
                            unsafe {
                                self.ctx.device.destroy_buffer(buf, None);
                                self.ctx.device.free_memory(mem, None);
                            }
                            self.scanout_free(&mut imps);
                            return false;
                        }
                    };
                    imps.push(ScanoutImp {
                        buf,
                        mem,
                        ds,
                        stride_px: (pitch / 4) as u32,
                    });
                }
                Err(err) => {
                    unsafe { libc::close(dup) };
                    tracing::warn!(?err, "scanout BO import failed — copy path stays");
                    self.scanout_free(&mut imps);
                    return false;
                }
            }
        }
        tracing::info!(
            slots = imps.len(),
            "scanout ring imported — direct drain active, cpu copy eliminated"
        );
        self.scanout = imps;
        true
    }

    /// Free a partially built import vector — error paths only.
    fn scanout_free(&self, imps: &mut Vec<ScanoutImp>) {
        for it in imps.drain(..) {
            unsafe {
                self.ctx.device.destroy_buffer(it.buf, None);
                self.ctx.device.free_memory(it.mem, None);
            }
        }
    }

    /// Drop the live ring — mode change or teardown. The device
    /// is idle when this runs (the caller guarantees no drain
    /// is in flight: teardown does device_wait_idle first, and
    /// mode changes happen between frames on the one loop).
    pub(crate) fn scanout_destroy(&mut self) {
        let imps = std::mem::take(&mut self.scanout);
        for it in imps {
            unsafe {
                self.ctx.device.destroy_buffer(it.buf, None);
                self.ctx.device.free_memory(it.mem, None);
            }
        }
        tracing::info!("scanout ring dropped — copy path re-engaged");
    }

    /// True while the direct-drain ring is imported and usable.
    pub(crate) fn scanout_active(&self) -> bool {
        !self.scanout.is_empty()
    }
}
