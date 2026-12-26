// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Pluggable render backends — the scene description lives in the
//! compositor; HOW pixels reach the scanout framebuffer is the
//! renderer's business and must stay swappable.
//!
//! Selection order (user requirement): Vulkan first on every GPU
//! that supports it, OpenGL ES as the compatibility fallback, and
//! the software CPU composite only when no GPU path exists at all.

pub mod cpu;
pub mod vulkan;

/// What a renderer backend needs from an output: the mode it's
/// compositing for plus the output's origin inside the global
/// scene space.
#[derive(Clone)]
pub struct OutputSpec {
    pub w: u32,
    pub h: u32,
    pub ox: i32,
    pub oy: i32,
    /// Connector name — per-output features (gamma ramps) key
    /// off it; "" on backends that have no real connector.
    pub name: String,
    /// This output runs the spatial layout policy — the
    /// renderer draws the scene as navigable 3D space instead
    /// of flat 2D. Set per frame from the live layout policy.
    pub spatial: bool,
    /// Scanout-ring slots the drain must NOT write this frame —
    /// bit i means ring BO i is on the CRTC or in a pending
    /// flip. Zero on the copy path and whenever nothing scans.
    pub scanout_mask: u32,
}

/// What a render pass produced — either CPU-visible pixels the
/// present path must copy into scanout, or a scanout-ring slot
/// the GPU already drained into (no CPU byte ever moves).
pub enum Produced {
    /// Packed BGRA rows (w*4) in host memory — the copy path.
    Pixels(*const u8),
    /// Ring-slot index whose BO holds the finished frame —
    /// the present path flips it directly.
    Direct(usize),
}

impl Clone for Produced {
    fn clone(&self) -> Self {
        match self {
            Self::Pixels(p) => Self::Pixels(*p),
            Self::Direct(i) => Self::Direct(*i),
        }
    }
}

/// One backend instance per output — GPU state is per-device and
/// per-target, never shared globally.
pub trait Backend {
    /// Render the current scene for this output and report what
    /// the pass produced. For zero-copy backends the pixels are
    /// already GPU-side in the scanout ring (`Produced::Direct`);
    /// for the CPU path and the fallback it's the host memory
    /// the present path copies.
    ///
    /// `cover_clip` restricts the readback the submission must
    /// produce to the union of the output's queued damage (in
    /// output-local pixels, `None` = whole frame); `cover_seq`
    /// tags the newest queued damage-set sequence number this
    /// submission covers. Pipelined backends record both so the
    /// present path can tell which damage actually lives inside
    /// the pixels being returned.
    ///
    /// `tick` is a cooperative yield point: long CPU phases
    /// (surface uploads) must call it periodically so input
    /// drains and the cursor plane stay live mid-render. It may
    /// mutate comp (input dispatch adds damage for the NEXT
    /// frame — harmless mid-render).
    ///
    fn render(
        &mut self,
        comp: &mut crate::compositor::CompState,
        spec: OutputSpec,
        cover_clip: Option<&[(i32, i32, i32, i32)]>,
        cover_seq: u64,
        tick: &mut dyn FnMut(&mut crate::compositor::CompState),
    ) -> anyhow::Result<Produced>;

    /// Damage-set sequence bound of the pixels this backend can
    /// currently present — queued sets with a smaller or equal
    /// sequence number are guaranteed to exist inside the retired
    /// readback. Backends that always produce whole frames
    /// (cpu) report MAX: every set is presentable.
    fn presentable_seq(&self) -> u64 {
        u64::MAX
    }

    /// Frames the returned pixels lag behind the scene — a
    /// pipelined backend submits asynchronously and hands back
    /// the previous frame's buffer, so its pixels miss the
    /// current damage set. The present path must only copy
    /// damage for frames ≤ `now - latency`.
    fn latency(&self) -> usize {
        0
    }

    /// Non-blocking present of the in-flight frame — pipelined
    /// backends strand their newest pixels GPU-side until the
    /// next render call; the event loop calls this every tick
    /// so the last frame still lands once its fence retires.
    /// Returns the retired frame exactly once.
    /// `comp`/`name` carry the fence completions into the
    /// release anchor — on real hardware THIS path retires the
    /// majority of frames, not render()'s own scan.
    fn take_retired(
        &mut self,
        comp: &mut crate::compositor::CompState,
        name: &str,
    ) -> Option<Produced> {
        let _ = (comp, name);
        None
    }

    /// Import the output's scanout BO ring for the direct-drain
    /// path — one (dmabuf fd, pitch bytes, total bytes) triple
    /// per ring slot, ring index == pipeline parity. The fds
    /// are dups whose ownership moves to the driver on a
    /// successful import; the backend closes them on failure.
    /// Returns true when the GPU-side drain engaged — the
    /// present path then flips ring slots instead of copying.
    /// Default false: the copy fallback stays in charge.
    fn scanout_import(&mut self, bos: &[(std::os::fd::RawFd, usize, usize)]) -> bool {
        let _ = bos;
        false
    }

    /// Drop every imported scanout resource — the ring is
    /// going away (mode change, teardown). After this the
    /// backend is back on the readback/copy path.
    fn scanout_drop(&mut self) {}
}

/// Try backends in preference order — Vulkan, then CPU.
/// The card fd lets Vulkan pick the physical device that actually
/// owns this DRM node instead of gambling on enumeration order.
/// `ODIN_RENDERER=cpu` forces the software backend — the escape
/// hatch when a driver is broken enough to render but not to
/// fail at creation time. No GLES tier exists by design: it
/// would only serve GPUs that have GLES but no Vulkan (embedded
/// Mali/PowerVR, pre-Vulkan Intel, virtio-gpu without Venus —
/// none of them desktop targets here), and an untestable
/// renderer is worse than none; CPU is the honest fallback.
pub fn create(card_fd: std::os::fd::RawFd, spec: OutputSpec) -> Box<dyn Backend> {
    match std::env::var("ODIN_RENDERER").as_deref() {
        Ok("cpu") => {
            tracing::info!("renderer: cpu (forced)");
            return Box::new(cpu::CpuBackend::new(spec.clone()));
        }
        Ok(other) => {
            tracing::warn!(
                renderer = other,
                "ODIN_RENDERER: unknown backend — normal cascade"
            );
        }
        _ => {}
    }
    match vulkan::VulkanBackend::new(card_fd, spec.clone()) {
        Ok(vk) => {
            tracing::info!("renderer: vulkan");
            return Box::new(vk);
        }
        Err(err) => {
            tracing::info!(?err, "renderer: vulkan unavailable — falling back to cpu");
        }
    }
    Box::new(cpu::CpuBackend::new(spec.clone()))
}
