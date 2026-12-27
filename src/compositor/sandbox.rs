// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Sandboxed-client policy for privileged Wayland protocols.
//!
//! Clients accepted through a wp_security_context_v1 listener
//! socket carry a sandbox tag on their CData for the connection's
//! whole life (see security_context.rs / backend/secctx.rs). The
//! tag means a sandbox engine — flatpak, snap — vouches for the
//! connection belonging to one confinement instance; it says
//! nothing about the app's intentions. Policy therefore treats
//! every tagged client as untrusted with respect to the
//! compositor's privileged protocol surface:
//!
//!   * screen/window capture (zwlr_screencopy, ext_image_copy_capture)
//!   * clipboard monitoring and seizure (zwlr/ext_data_control)
//!   * input injection (virtual keyboard/pointer)
//!   * input monopolization (input-inhibit, keyboard-shortcuts-inhibit)
//!   * session locking (ext_session_lock — lock surfaces are
//!     client-drawn, so a hostile lock is a phishing kit)
//!   * keylogging-capable input methods (zwp_input_method_v2)
//!   * display reconfiguration (output-management, output-power,
//!     gamma control)
//!   * direct GPU connector access (wp_drm_lease)
//!   * shell surface placement (zwlr_layer_shell — overlay surfaces
//!     can impersonate any desktop UI)
//!   * window/workspace inspection and control (foreign-toplevel,
//!     ext-workspace)
//!
//! This mirrors the reference implementation of the same boundary
//! in wlroots/sway, where the same set is withheld from tagged
//! clients. Sandboxed apps lose nothing they are meant to have:
//! regular clipboard (wl_data_device), xdg-shell, text input and
//! every other unprivileged protocol stay fully functional, and
//! capture/sharing use cases are served by xdg-desktop-portal,
//! which runs as a trusted host process and mediates with user
//! consent.
//!
//! Enforcement is request-level because wayland-server cannot
//! filter registry globals per client: objects are always born
//! (an uninit'd object panics the backend), then answered with the
//! protocol's own honest refusal where one exists (failed /
//! finished / stopped), or held inert where the protocol carries
//! no refusal semantic. Host clients — anything connected through
//! the main socket, including compositor-spawned infrastructure
//! like Xwayland — are entirely unaffected.

use wayland_server::Client;

use super::security_context::SecurityContext;
use super::CData;

/// The pure policy decision: a present security context means the
/// client arrived through a sandbox engine's socket and is denied
/// the privileged surface. Split from the Client lookup so the
/// decision itself stays unit-testable — an inversion here would
/// silently invert the whole boundary.
pub fn ctx_is_sandboxed(ctx: Option<&SecurityContext>) -> bool {
    ctx.is_some()
}

/// Whether `client` is a tagged sandboxed client. Unknown/missing
/// client data means the main socket — untagged, hence trusted:
/// only backend/secctx.rs ever attaches a context, and only for
/// connections accepted on a committed security-context listener.
pub fn sandboxed(client: &Client) -> bool {
    ctx_is_sandboxed(client.get_data::<CData>().and_then(|d| d.ctx.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_ctx() -> SecurityContext {
        SecurityContext {
            sandbox_engine: "org.flatpak".into(),
            app_id: "org.example.App".into(),
            instance_id: "1234567890".into(),
        }
    }

    /// Host connections carry no context — the main wayland
    /// socket never tags, so pid/comm-only clients must always
    /// pass the boundary.
    #[test]
    fn untagged_client_is_not_sandboxed() {
        assert!(!ctx_is_sandboxed(None));
    }

    /// A committed security context on the connection is the
    /// whole and only signal — any engine, any app id.
    #[test]
    fn tagged_client_is_sandboxed() {
        assert!(ctx_is_sandboxed(Some(&fake_ctx())));
    }

    /// Compositor-spawned infrastructure (Xwayland) uses
    /// CData::spawn — it must never carry a context, or the X11
    /// compatibility path would silently lose its protocols.
    #[test]
    fn spawn_identity_is_never_tagged() {
        assert!(crate::compositor::CData::spawn().ctx.is_none());
    }
}
