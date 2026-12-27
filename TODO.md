# TODO — Odin

[German version / Deutsche Fassung](TODO_de.md)

What is still open. Implementation history lives in the git
log — this file tracks only work ahead: defects to fix,
landed fixes awaiting live verification, and the sequenced
roadmap.

## Open defects and gaps

- **Window-control hit zones offset on some clients** — on
  some applications the clickable area for
  minimize/maximize/close sits visibly off the drawn button
  (pointer must hover beside the X), and resize grip zones
  feel asymmetric across edges. Consistent with the CSD
  margin family: grips live inside the invisible buffer
  margin and some toolkits use asymmetric margins — but a
  coordinate-mapping mismatch in the local-space event path
  has not been excluded yet; needs a per-client audit
  (which toolkit, which margins) before it's called
  "expected". Note: CSD shadow margins themselves are
  expected behavior, not a bug — thick-shadow sides
  (typically bottom/right on GTK) look offset while the
  hit-test correctly covers the whole buffer.
- **`wp_cursor_shape` not reliably applied** — the device
  and `set_shape` dispatch exist, yet shapes clients set
  (e.g. I-beam over text fields) don't always reach the
  screen. The stored-shape → shown-cursor chain (focus gate,
  hwcursor fallback, shape enum mapping) needs auditing.
  Diagnostic logging naming the caller/focus-owner pair is
  in place.
- **Screen capture silently skips every dmabuf client** —
  root cause of "browser/file manager missing from
  screenshots while GIMP and terminals capture fine".
  `draw_at` needs `shown_buf.data::<BufInfo>()`, which only
  exists on `wl_shm` buffers; `cap_src_rect` resolves a
  dmabuf toplevel to `bw=0` → `stopped`. Fixes owed:
  (a) resolve toplevel capture rects from `pos`+`win_geom`
  (buffer-type independent), (b) serve output captures from
  the composited frame/readback like dump-frame does instead
  of re-compositing on CPU — which also removes the CPU
  cost below, (c) GPU readback per toplevel for the
  ext-image-copy-capture path.
- **Screen capture is CPU-bound** — the shm blit composites
  the full scene per frame; per-toplevel or per-output
  captures multiply that cost ("screenshots take noticeably
  long"). Serving output captures from the rendered frame is
  the fix — same work item as (b) above.
- **Zero-copy NV12 video presentation** — open architecture
  gap. On NVIDIA video decodes in software on EVERY
  compositor (proprietary driver, no nvidia-vaapi-driver),
  so the high CPU during playback is a platform property —
  but even decoded frames currently upload through the shm
  path instead of presenting zero-copy.
- **Animated wallpapers don't pause under fullscreen
  clients** — livewall animations keep running behind
  fullscreen games, burning GPU/CPU for invisible pixels.
  The settings surface for a fullscreen-pause switch exists
  in ragnar-settings; the detection chain needs auditing
  end to end: compositor fullscreen state is exposed per
  toplevel (foreign-toplevel state), but which side fails
  to act on it — shell component or compositor signal — is
  unverified.
- **Performance measurement pass** — structured profiling
  before any further optimization: present stats already
  report frame/pump/xwm/drain/input-lag timings, but nobody
  has yet run the disciplined loop (measure under real
  load, identify the largest bottleneck, fix, re-measure).
  Candidates to put numbers on: texture upload paths,
  commit dispatch cost, scene assembly.
- **Session teardown gap** — dbus-daemon-spawned services
  live in the dying session's scope and escape target
  lifecycle: session scripts must not leave a wedged
  `closing` session behind (the ragnar teardown hang is the
  observed case).
- **Popup `set_reactive` re-solving unimplemented** —
  constraint-adjusted positioner math is done and unit-
  tested, but popups do not re-resolve when their parent
  moves.
- **`eglSetDamageRegion` spam — not ours, do not
  re-diagnose**: client/driver-side (egl-wayland2/egl-x11
  lack `EGL_KHR_partial_update`; the function is a
  documented no-op on NVIDIA). Recorded so the log noise
  stops being re-investigated.

## Landed, live verification pending

- **Sandbox boundary for privileged protocols** — clients
  tagged through `wp_security_context_v1` (flatpak and
  future sandbox engines) are now denied the privileged
  protocol surface, mirroring the wlroots/sway reference
  set: screen capture answers `failed`/`stopped`, clipboard
  control stays silent both ways, virtual input is dropped,
  layer surfaces never map, session-lock is refused
  `finished`, input-method/foreign-toplevel/workspace/
  xdg-output feeds never start, output management fails on
  apply/test, gamma fails, power/input-inhibit/keyboard-
  inhibit/DRM-lease stay inert. Host clients — everything
  on the main socket, portals included — are unaffected.
  Enforcement is request-level (wayland-server cannot
  filter registry globals per client) and pinned by the
  policy unit tests in `compositor/sandbox.rs`. Open:
  live verification with a real flatpak — capture must
  fail inside the sandbox while the portal path and every
  host shell component keep working.
- **Video freeze / Firefox pacing** — subsurface frame
  callbacks are drained recursively at present; the nested
  repro (subvideo battery) proves the pacing lockstep. Open:
  real-session soak on actual Firefox video.
- **SSD grips + hover cursor** — grip band around the whole
  decorated extent, themed hover cursors per zone. Open:
  band feel at screen edges, overlapping-frame band
  priority, theme-name coverage across cursor themes.
- **Minimized windows restore** — all restore paths clear
  the minimized flag. Open: minimize via taskbar + keyboard,
  restore via click, `_NET_ACTIVE_WINDOW` and
  `wmctrl -b remove,hidden`.
- **Layer-commit flood backpressure** — clients flooding
  past the scaled ceiling are disconnected after three
  strikes. Open repro: ragnar-taskbar in a bare session,
  hammer task menus — session must survive, flood client
  must appear in the log.
- **Fullscreen-animation flicker** — parity retirement now
  picks max cover_seq. Open: real-session soak (fullscreen
  video); if it still flickers, frame-dump/parity trace.
- **Activation-environment guard** — parallel instances no
  longer poison the session's environment. Open: verify on
  next relog that activation works and no guard regression
  shows.
- **Scanout re-engagement** — opportunistic direct scanout
  with the opaqueness proof landed 2026-12-12/13. Open:
  soak fullscreen dmabuf clients (games) — engagement must
  be invisible when correct, compositing must resume
  instantly on candidacy loss, no black output ever.
- **Keyboard rework** — NumLock/AltGr/CapsLock/repeat/LEDs
  unit-pinned against the real keymap. Open: live pass on
  the German layout — @ € {[]} \ ~, keypad digits under
  NumLock, lock LEDs on the physical keyboard.
- **Spatial phase 1 (city honesty) + phase 4 (window
  towers)** — nested-verified. Open: live verification in a
  real spatial session; clickable close on the tower and
  the automatic flight lifecycle are still missing inside
  phase 4.

## Structural debt

- **`pointer.rs` and `render.rs` exceed the 400-line rule** —
  split hit-testing/scene assembly out (pre-existing).

## Roadmap — replacing labwc on the desktop

In order; everything above stays true.

- [ ] **Daily-UX blockers first** — the open defects above:
      cursor-shape audit, hit-zone audit, capture path.
- [ ] **Settings surface depth** — the Ragnar Settings
      compositor panel drives the full option depth
      (per-output layout policy, bindings, input feel,
      renderer flags) through the config dir; the inotify
      reload is the apply channel.
- [ ] **Confirm-and-revert for risky changes** — modeset/
      output changes get a watchdog-protected provisional
      apply; no confirm within N seconds restores the last
      working state (the display-settings pattern, one layer
      down); settings keep a last-known-good snapshot.
- [ ] **Output-management remainder** — re-modeset and
      hotplug landed; still open: live primary selection on
      the output manager.
- [ ] **Parallel-run soak** — Odin as LightDM session entry
      alongside labwc on the production machine; the
      known-issues list must shrink, not grow, across real
      daily use.
- [ ] **Non-NVIDIA GPU validation** (RADV/ANV, NVK on the
      Liera kernel) before the switch ships to users.
- [ ] **ISO switch** — Odin as default compositor on the
      live image, labwc kept as fallback session.

## Open protocol and renderer work

- XWayland XTEST via libei
- `ext_transient_seat_v1` — needs the multi-seat refactor
  (wl_seat resources carry no seat identity today)
- `wp_color_manager_v1` / HDR — roadmap tier
- Scanout maturity: the 30-frame dmabuf-feedback debounce
  steering clients into scanout-compatible allocations
- `linux-dmabuf` multi-plane formats
- OpenGL ES fallback backend — only if real no-Vulkan
  hardware shows up (the cascade is Vulkan → CPU by honest
  decision; an untestable renderer is worse than none)

## Vision — Odin City: the remaining phases

The sealed laws (both 2026-12-09): the world-domain law —
the city is its own world, a window's domain is decided once
at map time, nothing crosses or mirrors in either direction,
citizens of a departed city wait unseen and are never
converted to flat windows; the tower law — THE TOWER IS THE
PROGRAM: four outer walls carry the content upright and
unmirrored from every side, birth configures tower
proportions, a roof is a roof. Chrome (panels, lock screen,
drag icons) belongs to no world; when every monitor is
spatial they compose one shared city. Input law: right-drag
on empty space swipe-flies, right-click on a building owns
city actions, the desktop context menu does not exist in the
city. Customization runs through the spatial parameter tree
over D-Bus; the channel never changes, only the face.

Phases still ahead:

2. [ ] Text infrastructure — rasterization, glyph atlas,
       first real labels (tower names as the proving ground)
3. [ ] The facade — type-coloured directory content on
       towers, staged loading, honest huge-directory
       presentation
5. [ ] Expansion — deepening into directories with camera
       guidance (the heart of the vision)
6. [ ] Small houses — usage counting, pinning, removal

(Phases 1 and 4 are landed and live in the verification
list above.)
