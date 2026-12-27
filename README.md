# Odin

An independent Wayland compositor written in Rust — **no
wlroots, no Smithay**. The full compositor stack is implemented
directly: DRM/KMS session handling, Vulkan rendering, scene
model, input and focus semantics, window management, workspaces,
and an own X window manager for XWayland. (The `wlr-*` protocol
extensions Odin implements — layer-shell, screencopy, output
management and friends — are public Wayland protocol
specifications Odin speaks itself, not wlroots library code.)

> **Status: experimental.** Odin runs real Wayland and X11
> clients on real hardware and is daily-driven by its author
> — browser, Discord, Steam games, the whole chain. It is
> still an evolving codebase: expect rough edges, unhandled
> corner cases and breaking changes, especially on hardware
> and workflows the author does not use. See `TODO.md` for
> the honest list of what is still open; the implementation history lives in the git log.

> **Tested hardware: NVIDIA** (proprietary driver, 580.x
> series). The renderer uses no vendor-specific Vulkan
> features — but no other GPU vendor has been exercised yet,
> so AMD/Intel reports are welcome.

![A live Odin session — master/stack tiling on the left
output, floating on the right](docs/screenshot.png)

[German version / Deutsche Fassung](README_de.md) ·
[Protocol support](PROTOCOLS.md) · [TODO](TODO.md)

## Highlights

- **Direct DRM/KMS session** — runs on a real VT via
  libseat/seatd, no parent compositor required; can sit on a
  second VT next to an existing session
- **Vulkan renderer** — per-surface damage tracking, retained
  rendering, zero-copy presentation: the CRTC page-flips the
  renderer's own GPU images directly, no blit in between.
  Client-buffer direct scanout engages opportunistically,
  per frame: when a lone fullscreen dmabuf client covers the
  whole output, its own buffer page-flips straight to the
  CRTC — no render, no upload, no readback in between. The
  candidacy is strict (topmost scene item, exactly
  mode-sized, alpha 1.0, XR24/AR24, and content provably
  opaque — a translucent pixel would scan out black), and
  wl_buffer releases anchor per-buffer on scanout completion,
  so the client can never recycle memory the CRTC still
  scans. Any mismatch falls back to compositing on the next
  frame. CPU fallback when no GPU path exists
- **Frame pacing** — buffer releases anchor on GPU render
  completion with fence-ordinal bookkeeping across every
  retirement path, the modern `wp_fifo`/`wp_commit_timing`
  pacing pair for mesa/gamescope-class clients, and a
  release drain bounded at 250 ms even when nothing damages
- **Protocol-correct input** — implicit button grabs anchor
  drags to their client until release, popup grabs confine
  menu routing the way GTK and Qt build on, spec-correct
  positioner math in the right coordinate frames — verified
  against live wire captures of real toolkits
- **Own XWM** — XWayland clients are first-class citizens:
  windowing, focus, override-redirects, EWMH basics and
  clipboard bridging in both directions
- **Per-monitor layouts** — every output independently runs
  floating (default), master/stack tiling or the spatial 3D
  mode, switchable live without a restart; a window dragged
  across monitors adopts the destination's policy; fullscreen
  clients always bypass the grid
- **Spatial 3D mode** — a navigable city per output: windows
  stand as towers along a street, every storage location of
  the machine becomes a building of its own — home, the root
  filesystem, every mounted drive, a USB stick the moment it
  is plugged in — and external tools push their own scene
  objects over D-Bus. The camera flies via scroll, drag,
  touch gestures or keys — see [Spatial mode](#spatial-mode)
- **D-Bus settings channel** — `org.liera.Odin` on the session
  bus exposes layout policies, the output map and the whole
  spatial parameter tree to shells and settings tools
- **Workspaces** — i3 model: workspaces own outputs, windows
  own workspaces
- **Roughly 50 Wayland protocols** — layer-shell,
  session-lock, screencopy and image-copy-capture, explicit
  sync via drm-syncobj, the fifo/commit-timing pacing pair,
  DRM leasing for VR, security contexts, output management,
  IME, tablet input and more: see
  [PROTOCOLS.md](PROTOCOLS.md) for the full list with
  implementation notes and honest verification status
- **Hardware cursor plane** — pointer motion is a
  `MOVE_CURSOR` ioctl, not a composite; drivers without a
  cursor plane fall back to the software cursor automatically
- **Portals wired** — the shipped `odin-portals.conf` routes
  screen sharing and screenshots to the
  `xdg-desktop-portal-wlr` backend (Odin speaks
  `zwlr_screencopy_v1` and `ext_image_copy_capture_v1`) and
  everything else to GTK, so screen sharing in video calls
  works the standard portal way once that backend is
  installed

## Sandbox boundary

Clients tagged through `wp_security_context_v1` — flatpak
apps today, any sandbox engine tomorrow — are denied the
compositor's privileged protocol surface. The set mirrors
the wlroots/sway reference boundary:

- screen and window capture (`zwlr_screencopy`,
  `ext_image_copy_capture`) fails honestly on the wire
- clipboard control (`zwlr`/`ext_data_control`) stays
  silent in both directions
- input injection (virtual keyboard/pointer) is dropped
- layer-shell surfaces never map, so overlays cannot
  impersonate desktop UI
- session lock, input method, output management and
  power, gamma control, keyboard/input inhibition,
  DRM leasing, foreign-toplevel, workspace and
  xdg-output feeds are refused or held inert

Regular app protocols — xdg-shell, the standard clipboard,
text input, tablet, dmabuf — are unaffected, and so is
every host client: portals mediate capture and sharing
for sandboxed apps with user consent, shell components
keep their privileged access. Enforcement decisions live
in `compositor/sandbox.rs`, one predicate for every
protocol module.

## Requirements

- Linux with `seatd` (or another working libseat backend)
- System libraries: `libinput`, `libudev`, `xkbcommon`,
  `libdrm`
- A Vulkan-capable GPU and driver for the accelerated path
  (developed and tested on NVIDIA; the code uses no
  vendor-specific features — anything implementing the
  required Vulkan/dmabuf interfaces should work)
- Rust toolchain (edition 2021) — shaders are compiled to
  SPIR-V at build time via `naga`, no external shader
  toolchain needed
- Optional: `xdg-desktop-portal` + `xdg-desktop-portal-wlr`
  for screen sharing and screenshots in sandboxed clients
  (the `odin-portals.conf` backend map is installed by the
  package)

## Install and run

### 1. Build

```sh
cargo build --release
```

### 1b. Or build the .deb package

```sh
./build-deb.sh
sudo dpkg -i ~/odin-compositor_*_amd64.deb
```

The package carries the complete session file set — compositor
binary, session launcher, desktop entry, portal backend map.
Never hand-assemble a stripped package: dpkg removes files that
vanish from the list during an upgrade, which uninstalls the
session launcher and breaks login.

### 2. Install the session files

```sh
sudo install -Dm755 target/release/odin-compositor /usr/bin/odin-compositor
sudo install -Dm755 session/startodin-compositor /usr/bin/startodin-compositor
sudo install -Dm644 session/odin.desktop \
    /usr/share/wayland-sessions/odin.desktop
```

`startodin-compositor` accepts the session shell to launch once the
compositor is up — the shipped desktop file runs a bare
session (compositor only); desktop environments pass their
own session command, e.g. `startodin-compositor my-session`. Log out,
pick **Odin** in your display manager, log in.

Useful to know up front:

- **Quit bindings:** `C-A-q` or `C-A-Backspace` — keep these
  in mind on a first try
- **Terminal:** seed a binding in `~/.config/odin/bindings.conf`
  (created with defaults on first start) — the default file
  binds `C-A-t` to `weston-terminal`; point it at your
  terminal of choice
- **Autostart:** `~/.config/odin/autostart` runs one shell
  command per line once the session is up (panels, wallpaper,
  session components). `odin-compositor -S "<command>"` is the
  command-line equivalent
- **Logs:** `~/.local/state/odin/` — `odin.log` plus
  `stderr.log` for client output; check these first when
  something misbehaves

### 3. Try it without logging out

On a free VT, Odin can run next to an existing session —
libseat arbitrates the devices. Or run it nested as a window:

```sh
# Nested inside a running Wayland session:
ODIN_BACKEND=nested ./target/release/odin-compositor

# Scripted self-test — spawns real clients, drives input,
# dumps the composed frame for pixel checks:
ODIN_BACKEND=nested ODIN_NESTED_TEST=1 ./target/release/odin-compositor

# Verify Vulkan device/context on this machine:
./target/release/odin-compositor --vk-probe /dev/dri/card1

# Full pipeline test — upload, draw, readback, pixel check:
./target/release/odin-compositor --vk-render-test /dev/dri/card1
```

The nested harness is the regression backbone — scripted
clients against the real protocol implementation, pixel
dumps and protocol assertions per battery:

| `ODIN_NESTED_TEST` | What it exercises |
|--------------------|-------------------|
| `1` | Main battery: xdg-shell lifecycle, layer-shell smoke, pointer constraints/relative motion, foreign-toplevel ops, drag & drop, workspaces, keyboard-shortcuts-inhibit, X11 windows — with scripted input on a fixed tick schedule and PPM frame dumps |
| `subvideo` | Firefox-shaped pacing reproduction: synced subsurfaces, frame callbacks, three-buffer pools — asserts commits/callbacks/releases stay in lockstep with zero dirty reuse |
| `csdedge` | Client-decorated edge cases including cursor hiding |
| `xev` | Input delivery verification against a real xev client |

Beyond the batteries, `examples/` carries 20 scripted
protocol test clients — `fifo_proto_test` (fifo +
commit-timing end-to-end), `dnd_proto_test` (drag & drop),
`secctx_proto_test` (security contexts), `warp_proto_test`,
`lease_proto_test`, `ws_proto_test`, `dmabuf_proto_test`
and friends — each verifying its protocol through the wire
against a live compositor instance.

## Configuration

`~/.config/odin/bindings.conf`, one binding per line:

```
C-A-t = spawn weston-terminal
A-Tab = cycle-focus
C-A-Space = toggle-layout
C-A-q = quit
C-A-Backspace = quit
C-A-d = dump-frame
W-1..9 = ws-1..9
W-S-1..9 = mv-1..9
primary = DP-3
policy = floating
policy.HDMI-A-1 = tiling
decoration = auto
```

Modifiers: `C` Ctrl, `A` Alt, `S` Shift, `W` Super.
`primary` names the primary output, `policy` sets the layout
per output or globally, `decoration` picks the CSD/SSD
negotiation default. The file is watched and re-applied
live.

### Binding actions

The complete current set — deliberately small; Odin is a
compositor, not a shell. It grows as real needs show up:

| Action | Effect |
|--------|--------|
| `spawn <command>` | Launch a client (inherits `WAYLAND_DISPLAY`, and `DISPLAY` once Xwayland is up) |
| `cycle-focus` | Cycle keyboard focus through windows |
| `close` | Ask the focused window to close (default `Super+Q`; in the city its tower disappears) |
| `zoom-spatial` | The spatial door (default `Ctrl+Esc`): enter the tower under the pointer — keyboard follows — or step back out into the city |
| `toggle-layout` | Flip the pointer's output between floating and tiling |
| `ws-<n>` | Switch the output under focus to workspace `n` (1–9) |
| `mv-<n>` | Send the focused window to workspace `n` (1–9) |
| `dump-frame` | Dump the composed frame to `~/.local/state/odin/` |
| `quit` | End the session (works even while the screen is locked) |

Everything else — volume keys, launchers, screenshots — is
one `spawn <command>` away from your favourite tool.

## Spatial mode

The third layout policy turns an output into a navigable
city: a sky, a perspective floor grid receding to the
horizon, and a street the camera flies down.

**Windows are towers.** Every toplevel becomes a building
whose four outer walls carry the window's pixels — each
wall readable from outside, never mirrored, so wherever you
stand you meet the same picture. The footprint is a square
as wide as the window, the height follows the window's
height, and the client is configured to its tower's
proportions at birth so nothing is ever stretched. Towers
alternate left and right along the street, the frontmost
window standing nearest; popups and subsurfaces hug their
parent's face.

**Storage is architecture.** A watcher turns the machine's
real storage locations into buildings of their own: the
home directory is a tower, the root filesystem is a tower,
every mounted drive is a tower — and a plugged USB stick
appears as a tower the moment the system mounts it and
vanishes the moment it is gone. These data towers draw as
translucent boxes with crossed wireframe edge ribbons,
fed from `/proc/mounts` — the kernel's truth, no udev
subscription to miss.

**The city is extensible.** External programs push their
own scene objects over D-Bus — `SetSceneProp(id, …)` with
position, extents, color and edge style, `RemoveSceneProp`
clears. The compositor never asks what a prop means; it
draws it, picks it, and when the user clicks one it reports
the id back as a `PropActivated` signal — the provider
decides what activation means. Docks, filesystem browsers
and dashboards build on this.

Switch per output at runtime over D-Bus:

```sh
busctl --user call org.liera.Odin /org/liera/Odin \
    org.liera.Odin.Settings SetPolicy ss HDMI-A-1 spatial
```

(or persist `policy.HDMI-A-1 = spatial` in `bindings.conf`).

| Input | Effect |
|-------|--------|
| Scroll on empty scene space | Fly along the view axis (horizontal scroll strafes) |
| Left-drag on empty scene space | Orbit the camera — the world follows the pointer |
| Right-drag on empty scene space | Swipe-fly through the city — pull down to fly forward, sideways to strafe (`camera.swipe` tunes the rate). Inside the city the right button belongs to the camera: the desktop context menu does not exist there |
| Two fingers (touchscreen) | Pinch flies, midpoint drag orbits |
| `W` + arrows / `PgUp`/`PgDn` | Keyboard fallback: fly/turn/raise |
| Click / tap a tower | Focus the window; typing reaches the client |
| Click a prop | Emits `PropActivated` on the bus — never window input |

The ownership rule: towers, panels and menus keep their
input — scrolling over a window is window scrolling. Empty
scene space (sky, floor, the desktop backdrop) belongs to the
camera.

The membership law: while an output runs spatial, its whole
workspace lives in the city — windows join no matter when or
where they appear. The city is a parallel, autonomous view:
nothing is ever hidden from the flat outputs — a window
positioned on a floating monitor renders there as always and
stands in the city as a building at the same time. On the
spatial output itself the building replaces the flat draw, so
nothing ever doubles there. What is born inside the city stays
inside it — its flat position lands on the spatial output's
own region, invisible to every flat monitor. The workspace
number is the border between the worlds: what you want purely
in 2D goes to another workspace.

Scene and camera parameters are runtime-tunable over the same
bus — `scene.bg`, `camera.fov`,
`camera.orbit`, `camera.scroll`, `camera.swipe`,
`camera.pinch`, `camera.pitch`, `camera.yaw`, `street.width`,
`street.spacing`, `tower.width`, `tower.height`,
`grid.color`, `grid.step` and friends:

```sh
busctl --user call org.liera.Odin /org/liera/Odin \
    org.liera.Odin.Settings SetSpatialParam ss camera.fov 75.0
```

## Architecture

| Module | Responsibility |
|--------|----------------|
| `src/compositor/` | Wayland protocol implementation: globals, surface lifecycle, grabs and popup routing, layer-shell, seat input, pointer extensions, cursor shapes, clipboard, rendering order, window operations |
| `src/compositor/release.rs`, `backpressure.rs`, `starve_scan.rs` | Buffer lifecycle: release anchoring on GPU render completion, fence-ordinal bookkeeping, client backpressure and starvation detection |
| `src/compositor/spatial/` | The city: scene generation (windows as towers), the mount watcher that turns storage locations into buildings, D-Bus props, camera math and drive, ray picking, gestures, CPU rasterizer |
| `src/compositor/settings.rs`, `src/dbus.rs` | The `org.liera.Odin` session-bus service — policy/param reads over a published snapshot, writes queued for frame-tick apply, `PropActivated` signalling |
| `src/wm.rs` | Layout policies and output layout (floating, master/stack tiling, spatial, primary output) |
| `src/backend/` | Platform side: DRM/KMS outputs (atomic commit path), libinput, event loop, GPU probing, nested backend, nested selftest harness |
| `src/renderer/` | Swappable render backends: `vulkan/` (primary), `cpu/` (fallback) |
| `src/scanout.rs`, `src/backend/direct.rs` | Client direct-scanout candidacy and engagement — opportunistic per frame, with the opaqueness proof in `src/compositor/opaque_cover.rs` |
| `src/xwm/` | X window manager for XWayland: connection handshake, event dispatch, EWMH, selection bridging, X socket lifecycle |
| `src/session.rs` | Seat/VT management via libseat |
| `src/xcursor.rs`, `src/cursor.rs` | XCursor theme loading and the software pointer cursor |
| `src/config.rs` | Keybinding and settings parser |
| `src/log.rs` | Persistent tracing to `~/.local/state/odin/` |
| `examples/` | 20 scripted protocol test clients plus virtual-input injection tools — the verification surface |
| `shaders/` | Shader sources, compiled by `build.rs` |

Renderer selection is per output: Vulkan first, CPU when no
GPU path exists.

## Roadmap

The full status lives in `TODO.md` / `TODO_de.md` — open
defects, pending verifications, the sequenced roadmap. The
short version of what is still ahead:

- **Client direct scanout maturity** — engagement is live
  since the lifetime rework (per-buffer release anchoring,
  opaqueness proof); what still separates it from wlroots
  maturity is the 30-frame dmabuf-feedback debounce that
  steers clients into scanout-compatible allocations instead
  of discovering candidacy mismatch frame by frame
- Output-management follow-ups: real DRM re-modeset on apply,
  hotplug events, live primary selection on the output
  manager (adaptive sync is already probe-driven — enabled
  end-to-end on amdgpu/i915, honestly refused where the
  driver lacks the property)
- XWayland XTEST via libei
- ext_transient_seat (needs the multi-seat refactor),
  color management/HDR
- OpenGL ES fallback backend — returns only if real
  no-Vulkan hardware shows up
- Multi-year validation — Odin is verified through nested
  self-tests, 20 protocol test clients and the author's
  daily use, not yet by years of it

## Goals

- **Complete, not just working** — everything a compositor
  owns lives in this tree: protocol handling, scene graph,
  renderer, input, focus, window management, workspaces,
  multi-monitor, XWayland. The target is full feature
  coverage, not full bug-freedom.
- **No borrowed core** — no wlroots, no Smithay. Every frame
  and every event runs through code this project understands
  end to end — which is also why bugs get fixed here instead
  of reported upstream.
- **Performance as a feature** — Vulkan-first rendering,
  damage-driven frame scheduling, release anchoring that
  never starves a client pool, zero-copy paths wherever the
  hardware allows them — and the discipline to gate every
  one of them behind a proven invariant: direct scanout
  engages only when pixel-identical output is guaranteed,
  not whenever it merely looks likely.

## License

Copyright (C) 2026 Jörg Schröder.

GPL-3.0-or-later — see `LICENSE`.
