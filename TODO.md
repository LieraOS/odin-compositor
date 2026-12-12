# TODO — Odin

[German version / Deutsche Fassung](TODO_de.md)

## Done

- `ext_pointer_warp` (wp_pointer_warp_v1) — client-requested
  pointer repositioning for games warping the cursor to their
  anchor. Spec rules implemented literally: serial validated
  against real enter serials tracked per client
  (`last_enter_serial`), target bounds-checked inside the
  surface, warp honored only for the focused or implicitly
  grabbed surface and routed through the same ptr_motion path
  as libinput deltas (confine clamping stays correct).
  examples/warp_proto_test verified end-to-end on nested.
- Texture-upload starvation across outputs fixed — the shared
  `SurfaceData.upload_damage` was consumed by EVERY output's
  render pass before the visibility skip, so a surface invisible
  on the rendering output still had its commit damage cleared
  there. With the first output repainting constantly (clock,
  Steam, any activity), the second output's texture cache never
  received the pixels: shm surfaces froze on the non-primary
  monitor until a move forced a cache-miss full upload. Damage
  is now consumed only past the visibility skip, the
  accumulation carries its start generation, and `queue_draw`
  validates it against the texture's cached generation — a
  patch whose rects miss commits another output consumed is
  impossible by construction (full upload instead), which makes
  the per-backend texture caches correct for multi-output
  surfaces as well.
- `dump-frame` no longer freezes the session — the dump read
  ~9 MB pixel-by-pixel out of a write-combined dumb-BO mapping
  and wrote the PPM synchronously inside `present()`, blocking
  the event loop ~8 s per output (~16 s dead input on dual
  monitor). The frame is now bulk-copied into cached RAM once;
  BGRA→PPM conversion and the file write run on a worker
  thread, so the stall shrinks to one memcpy.
- `zwlr_screencopy_v1` captures the REQUESTED output —
  `CaptureOutput`/`CaptureOutputRegion` ignored the `output`
  argument and always captured `primary_rect()`, so tools
  iterating all monitors got the primary screen N times.
  Both requests now resolve the bound wl_output's connector
  name to that output's global-space rect (ext-image-copy-
  capture already did this correctly).
- `dump-frame` now captures every output — the binding used to
  set a boolean that the first presenting output consumed, so a
  multi-monitor session dumped exactly one screen and which one
  depended on present order. The flag is now a `dump_seq`
  generation in `CompState`; each `Output` tracks `dump_done`
  and writes its own `dump-<x>-<y>.ppm` once per generation at
  its next present, so all monitors land in the state dir —
  including an idle output that presents late.
- Vulkan parity retirement picked by cover_seq, not slot index
  — `take_retired`/the render-time retire scan iterated
  parities 0..3 and kept the last-signaled index as "newest",
  but once `cur` wraps, index order is not submission order.
  Presenting the older of two retirees swapped a stale frame
  in for the newest (visible flicker under continuous damage,
  e.g. fullscreen video) and could regress `presentable`,
  which mis-ordered the settle-time damage queue. Both scans
  now select the max-cover_seq retiree and only raise the
  bound.
- Vulkan mid-flight destruction fixed — imported dmabuf
  textures replaced on buffer-id reuse and shm textures
  replaced on commit were destroyed/re-pooled immediately,
  while a previous submission's descriptor set could still
  sample them (GPU use-after-free → VK_ERROR_DEVICE_LOST on
  NVIDIA, then a forced CPU-renderer demotion). Both now go
  through `tex_retire`/`imp_retire` lists drained by the
  existing all-parities-retired sweep.
- `xdg_toplevel_icon_v1`: `immutable` error only on the mutating
  requests (`set_name`, `add_buffer`) — `destroy` must always
  pass since clients drop the icon object right after
  `set_icon` (spec: the icon stays set). Erroring on destroy
  killed Electron apps (Discord/devin-desktop) with
  "error 2: icon is assigned to a toplevel" mid-window-setup.
- CPU-composite `fill_rect` bounds guard — clip rects are
  intersected against surface bounds, never the output, so an
  off-screen rect (x0 ≥ x1) sliced `frame[start..end]`
  backwards and panicked the compositor; hit on GPU-device-loss
  demotion when a 1025×882 Electron window repainted.
- Ordered session teardown — after the event loop stops,
  `backend::teardown::shutdown` kills the Xwayland child
  (SIGTERM→SIGKILL grace; `Child::drop` alone never kills),
  closes listener + display so every client sees a real
  disconnect, releases the seat via `Seat::disable`, and arms a
  10 s watchdog (`_exit`) around the drop cascade — a wedged
  `vkDeviceWaitIdle` can no longer pin the session leader for
  ~50 min while the display manager waits (observed hang).
- `new_id` requests initialise their object on every path —
  error/`failed`/`stopped` replies now leave a valid server-side
  object behind (audit across dmabuf/shm/decoration/syncobj/
  session_lock/fractional-scale/alpha/content-type/tearing/
  input-inhibit/copy-capture/spb). Previously an early error
  return skipped `init` and a later request on that id panicked
  the backend — the process-wide abort that killed the session
  on an Electron `create_immed`.
- Client identity logging — accepts log `pid`+`comm` via
  `SO_PEERCRED`; disconnects log pid/comm/`DisconnectReason`,
  distinguishing client-side exits (`ConnectionClosed`) from
  compositor protocol kills (`ProtocolError`).
- Pointer motion coalescing — raw libinput events set a pending
  flag; `flush_motion` delivers one `wl_pointer.motion` (plus one
  accumulated `relative_motion`) per frame tick, flushed ahead of
  ordered button/axis events. A 1 kHz device no longer floods
  clients into repaint backlogs (menu-hover input stalls).
- Damage-clipped texture uploads restricted to same-buffer
  (damage-only) commits — per the spec both `damage` and
  `damage_buffer` are diffs against the previous frame, never
  against a re-attached buffer's own content, so attaches always
  full-upload; per-buffer damage accumulates across commits that
  outpace frames (>24 rects collapses to full).
- Render-parity coherence: retire->pick->reset->record->submit a
  single parity; blocked set = scanned + flip-pending; no free
  parity re-presents the last retired frame. Fence-reset dead
  parities can no longer wedge the queue into CPU demotion.
- Staged-parity protection (2026-11): a frame whose flip
  the pending gate deferred (re-staged by `frame_present`, or
  settle's offer stashed on denial) holds pixels the CRTC will
  scan on its retry — the render pass must never pick that
  parity as target, or the screen shows the clear color
  mid-draw (the red flicker during window drags). The staged fb
  rides in the blocked set — transiently, only while its flip
  waits. A PERMANENT candidate exclusion (always skipping
  `last_out`) starved the render pipeline instead: blocked(2) +
  retired + permanent = all three parities gone, every render
  collapsed into the n==0 fallback and client uploads stopped
  (Steam's window stayed blank) — reverted same day.
- Composite flips are never ASYNC (2026-11): a single client's
  wp_tearing_control_v1 hint used to switch EVERY output's
  composited page-flips to ASYNC_PAGE_FLIP — immediate mid-scan
  flips at tick rate, visible as region flicker around
  updating windows. ASYNC now belongs to the direct-scanout
  path alone (the surface that asked for tearing), matching
  wlroots semantics; the composited output always presents at
  vblank.
- Event-driven page flips (2026-11): every flip requests
  DRM_MODE_PAGE_FLIP_EVENT; one pending flip per CRTC gates
  re-offers, completions drain once per tick from the shared
  card event stream and route by CRTC — per-output drains would
  let whichever output reads first eat the other's completions
  (the frozen second monitor). A 500ms watchdog unsticks a
  driver that eats the event.
- Offscreen surface culling — surfaces outside an output's
  rect skip upload+draw instead of landing in every output's
  texture cache; per-frame upload volume and counts log as
  `up_kb`/`up_texs` in the present-stats line.
- Client dmabuf → Vulkan import: `zwp_linux_dmabuf_v1` buffers
  (LINEAR, single-plane XR24/AR24) import as sampled images via
  `VkImportMemoryFdInfoKHR` + explicit modifier — zero memcpy
  where clients deliver GPU memory; XRGB views swizzle alpha to
  1. Failed imports mark the buffer id and draw via the mmap'd
  fallback. `up_big` in present-stats names the biggest upload.
- Deferred `wl_buffer.release` — replaced buffers release two
  presented frames after their swap (pending→next→ready), not
  at attach time; dmabuf clients may legally rewrite a released
  buffer instantly, and an early release let them paint over
  pixels a CRTC still scanned (sporadic flicker).
- Per-surface shm textures — the cache keys on wl_surface, not
  wl_buffer: commit damage is a frame diff by spec, so every
  commit (attach included) legitimately patches the persistent
  texture; buffer alternation costs a rect patch instead of a
  full re-upload. `set_window_geometry` w/h now bounds
  hit-testing — shadow margins no longer eat clicks on the
  right/bottom window edges.
- `zxdg_output_v1` now emits the trailing `wl_output.done`
  after its logical-size burst (v3 deprecation rule) — Xwayland
  only recalculates the RANDR/screen geometry on wl_output.done,
  so the X screen stayed 0×0 and clamped every X11 pointer event
  to the origin (Steam, xev, XTEST all dead); verified end-to-end
  that ButtonPress now reaches X windows at exact coordinates
- `zxdg_output_v1` resolves the queried wl_output by its bound
  connector name instead of always reporting the primary rect
- Hardware cursor plane on DRM — `set_cursor2`/`move_cursor`
  with automatic per-output software fallback; pointer motion
  no longer touches the render pipeline
- `wl_surface.set_input_region` honored in every hit-test path —
  XShape masks and transparent overlays pass clicks through
- `_NET_WM_MOVERESIZE` client-initiated move/resize for X11
  titlebar drags (Steam)
- Vulkan texture cache invalidates on buffer-rewrite commits —
  surfaces repainted under the same wl_buffer id upload fresh
- CPU blitter iterates damage ∩ surface ∩ frame bounds directly —
  no more full-surface pixel scans with per-pixel clip skips

- libseat session with DRM/KMS multi-output — disjoint CRTCs,
  global scene coordinate space, per-output compositing
- xdg-shell clients with correct SHM buffer lifecycle
  (`wl_buffer.release`) and frame callbacks
- Client pointer cursors with hotspot support plus compositor
  fallback pointer
- Per-output layout policies — Floating (default) and
  master/stack Tiling per monitor, toggled on the output under
  the pointer; windows adopt the policy of the output their
  center lands on (drop onto Tiling folds into the grid, drop
  onto Floating restores natural size), fullscreen clients are
  exempt; `primary = <connector>`, `policy =` (all monitors)
  and `policy.<name> =` config keys, live config reload via
  inotify on the config dir, unit-tested master/stack tile math
- Configurable keybindings via `~/.config/odin/bindings.conf`
- Damage-driven frame scheduling — frames on scene changes only
- Direct scanout via dmabuf export: the three readback parities
  carry DMA_BUF handles, become DRM framebuffers, and presents
  page-flip with zero CPU copies (CPU-copy path stays as the
  automatic fallback); CRTC/retired parity discipline keeps
  writes off the scanned buffer
- **Client-buffer direct scanout** — a fullscreen surface that
  covers the whole output, has a dmabuf-backed buffer, and sits
  in an otherwise-empty scene imports its dmabuf straight into
  a DRM framebuffer (`direct.rs`): the client's own buffer is
  page-flipped with zero compositor touch — no render, no
  upload, no readback. Scene safety rules out popups, layer
  surfaces, drag icons, sw-cursor fallback and screencopy;
  fb import or flip failure falls back to compositing on the
  next frame. The imported FB keeps a ref on the client buffer
  until the CRTC retires it — wl_buffer.release is held back
  the same way as for readback parities
- **Tearing control** — `wp_tearing_control_v1` async toggle
  honored per surface: a tearing-allowed surface switches the
  page-flip to `PageFlipFlags::ASYNC` (driver permitting) so
  fullscreen games can push frames without vsync wait
- Damage-clipped surface uploads — in-place wl_buffer rewrites
  patch only the client's damage rects into the cached texture
  instead of re-uploading the whole surface
- Cooperative render yields — input drain + hardware cursor
  moves interleave inside long uploads, copies and fence waits,
  bounding pointer latency to ~8 ms under load
- Vulkan renderer end-to-end: device context, graphics pipeline,
  surface texture uploads, compositing, readback — verified by the
  automated `--vk-render-test` on real hardware
- Renderer cascade Vulkan → CPU per output (the GLES
  middle tier was a stub and is removed — honest cascade;
  GLES returns only if real no-Vulkan hardware shows up)
- Session integration: `startodin` wrapper (takes the session
  shell command and passes it through as `-S`),
  wayland-session entry via `startodin`
- XWayland core: async `-wm` socket handshake, substructure
  redirect, `WM_S0` selection claim, composite off-screen
  redirect, `WL_SURFACE_ID` association (client-scoped, with
  cross-channel race resolution), X geometry applied to scene
  placement, real X11 clients verified (`xeyes`, `xclock`),
  click-to-focus and keyboard focus delivery to X surfaces,
  EWMH basics (`_NET_SUPPORTED`, `_NET_SUPPORTING_WM_CHECK`,
  `_NET_ACTIVE_WINDOW` both directions: compositor focus mirrors
  to X, X client activation requests focus the surface),
  ConfigureWindow push-back on move grabs, X-side raise
  mirroring, Wayland→X clipboard bridging (CLIPBOARD claim,
  TARGETS, async pipe transfers — verified with wl-copy and
  X11 SelectionRequest/convert_selection round-trips),
  X→Wayland clipboard via XFIXES SelectionNotify tracking
  (TARGETS negotiation, SelectionRequest pumping into paste
  pipe fds — verified end-to-end with wl-paste against a real
  X11 clipboard owner), `_NET_WM_STATE` application
  (fullscreen/maximized mapped onto window state), X windows
  in tiling layouts
- Focus-on-map (newly mapped toplevels get keyboard focus —
  required for serial-dependent clients like clipboard tools),
  protocol-version gating (`wl_keyboard.repeat_info` only on
  v4+ binds), display-handle safety inside request handlers
- Pointer protocol extensions: `zwp_relative_pointer_v1`
  (unaccelerated deltas for games), `zwp_pointer_constraints_v1`
  (lock/confine incl. regions, lifetime, cursor hint restore),
  `wp_cursor_shape_v1` (Xcursor theme loading, hotspot-correct
  compositing) — verified end-to-end by an automated client
  inside the nested selftest
- `wlr-layer-shell` v4 — anchors, margins, exclusive zones and
  edges, keyboard interactivity, configure/ack placement, all
  four bands in hit-testing and compositing order, exclusive
  zones shrink the tiling area — verified end-to-end with
  swaybg rendering an output-filling background
- Surface role gating: only xdg-toplevel/X-window surfaces join
  the stacking order — aux surfaces (pointer cursors, drag
  icons) committing buffers no longer get tiles or keyboard
  focus (that enter segfaulted real clients)
- Damage-only commits keep the shown buffer (tri-state pending
  attach) — required for clients like swaybg
- Session autostart — `~/.config/odin/autostart` (one command
  per line) and the `-S`/`--session` flag spawn session
  components onto the compositor socket at startup; verified
  in nested mode and correctly skipped during the scripted
  selftest
- One `wl_output` global per layout output — clients see every
  physical monitor as its own object with real position/mode
  (previously a single global hid everything but the primary)
- `zwlr_output_manager_v1` v4 — heads with name/description/
  physical size/mode/position/transform/scale/adaptive-sync
  replayed on bind, configuration transactions with serial
  gating (stale → cancelled), enable/disable/position/mode
  applied to the live layout, validation rejects configs that
  would leave zero outputs — verified end-to-end with
  wlr-randr (head listing, live position apply, --off
  correctly refused on the only output)
- `zwlr_screencopy_manager_v1` — output capture into client SHM
  buffers incl. damage/frame events — verified end-to-end with
  grim producing a 1280×800 PNG that contains the layer-shell
  wallpaper pixels
- `zxdg_output_manager_v1` — logical position/size/name for the
  wl_output; required by capture tools before they accept the
  output
- `zwlr_foreign_toplevel_management_v1` — one handle object per
  mapped toplevel carrying title/app_id/output/state (maximized,
  minimized, activated, fullscreen), replayed to managers that
  bind late; all window ops implemented: activate, close,
  maximize, fullscreen and real minimize (iconified windows
  leave rendering + hit-testing until restored) — verified
  end-to-end by an automated client in the nested selftest
  (minimize/activate/close round-trips)
- `zwlr_gamma_control_manager_v1` — per-output gamma ramps:
  wl_output resolution to connector, 256-entry ramp advertised,
  set_gamma ramp fd validated + read via pread (shared fd offset
  safe), stored per output and applied as a LUT at present like
  a CRTC — screencopy stays pre-gamma; ramp dies with its
  control object — verified by block_proto_test
- `zwlr_input_inhibit_manager_v1` — lock-screen input
  inhibition: single active inhibitor enforced via the
  already_inhibited protocol error, pointer hit-test and
  keyboard routing darken for all other clients while held,
  released on destroy or client death — verified by
  block_proto_test incl. disconnect cleanup
- `zwlr_virtual_pointer_manager_v1` — virtual pointer injection
  (ydotool/wayvnc class): relative + absolute motion mapped
  onto compositor space, buttons and axis events fed through
  the real input paths — verified by block_proto_test
- `zwp_virtual_keyboard_manager_v1` — virtual keyboard
  injection: keymap fd validated, key/modifier events routed
  through key_event like hardware input (bindings, repeat,
  inhibitor gating apply) — verified by block_proto_test
- `zwlr_data_control_manager_v1` v2 — clipboard-manager access:
  device/source/offer objects, selection + primary-selection
  observation, unified SelSrc model so wl_data_device and
  data-control owners share one clipboard incl. X11 bridging —
  verified with wl-copy/wl-paste round-trips
- Drag & drop (`wl_data_device` v3) — full DnD routing:
  start_drag under the implicit-grab rule (a button must be
  held), pointer events suppressed while dragging, per-motion
  re-targeting with drag_enter/motion/leave, mime + action
  negotiation (accept→target, set_actions→action),
  drop→receive→send→finish pipeline, drag icon renders on the
  cursor and never in captures — verified end-to-end by
  dnd_proto_test driving a scripted press/drag/release in the
  nested selftest, with real payload bytes read back
- `zwp_idle_inhibit_manager_v1` — per-surface idle inhibition
  tracked with liveness pruning; the query the future
  DPMS/lock path uses (idle_inhibited)
- `ext_idle_notifier_v1` + `ext_session_lock_v1` +
  `xdg_activation_v1` — session block: seat-timeout idle
  notifications, per-output lock surfaces that render
  exclusively (pixel-verified via screencopy), input
  restriction while locked, unlock + re-lock cycles,
  launch-activation token focus — all verified by
  session_proto_test
- Nested backend: client-request dispatch no longer depends
  on the display poll fd (proved unreliable — requests once
  sat unread for seconds); pump now runs every poll turn
- shm pool mmap failures (e.g. a write-only fd) now warn at
  create_pool instead of silently drawing black
- **`zwp_linux_dmabuf_v1` v3** — GPU-sharable client buffers:
  LINEAR XRGB8888/ARGB8888 single-plane dmabufs are mmap'd into
  the standard blit path; `create_params`/`create`/`create_immed`
  + honest `failed` on unsupported planes/modifiers/formats.
  v4+ feedback objects are intentionally not advertised.
  Verified end-to-end: a memfd-backed dmabuf rendered into a
  live toplevel, `created` + `failed` events correct.
- **`wp_presentation` v2** — per-surface present feedback:
  one-shot `feedback` objects fire `presented` with the real
  CLOCK_MONOTONIC timestamp, the output's wl_output (per-client
  object — cross-client sends are a protocol bug), refresh
  interval and sequence; `discarded` on surface destroy.
  Verified with a presentation-feedback test client (757 feedback events).
- Workspaces (i3 model) — workspaces own outputs, windows
  own workspaces: per-output visible workspace, single
  visibility gate shared by tiling/render/hit/focus-cycle,
  steal-fallback via prev_ws so no output goes blank,
  ws-N/mv-N keybinds (Super+1..9 / Super+Shift+1..9),
  focus follows to the top visible window — verified by a
  scripted selftest: the ws2 frame dump contains no window
  pixels, switching back restores them all
- `zwp_primary_selection_device_manager_v1` — primary
  selection: source/offer/device objects, mime offers, send
  to requester fds, sharing the SelSrc model with
  wl_data_device + data-control — verified with
  wl-copy --primary / wl-paste --primary round-trips
- `ext_workspace_manager_v1` — workspace protocol for
  taskbars/docks: one group per enabled output (output_enter
  resolves the client's own wl_output, retried per tick until
  bound), nine workspaces with stable ids, names, 1-D
  coordinates, capabilities (activate|assign) and state;
  requests queue until `commit`, apply via switch_ws/show_ws
  steal semantics, then `done`; `ws_sync` pushes per-tick
  diffs (state flips, group enter/leave, hotplug groups);
  `stop` → `finished` — verified end-to-end by ws_proto_test
- GPLv3-or-later licensing, English/German documentation
- Layer popups (GTK menus): `xdg_surface.get_popup` with a NULL
  parent used to leave the popup object without object data — a
  hard server panic on next use, reproducibly killed by the
  taskbar's start menu. The object now always initializes and
  `zwlr_layer_surface.get_popup` performs the reparent —
  verified end-to-end by lpop_proto_test
- Shared scene list (`CompState::scene`) — one stacking/visibility
  model consumed by every render backend: layer bands, popups,
  session-lock gating, minimize/workspace filters. Fixed a real
  gap where the Vulkan path drew only toplevels (invisible
  taskbar/panels on hardware) and adds themed cursor textures
  to the Vulkan pointer path
- Vulkan frame pipelining — the backend used to submit and then
  block the event loop on a full GPU roundtrip every frame;
  commit-per-frame clients (GTK menu hover) starved input
  dispatch and the pointer visibly lagged. The drain now
  double-buffers its readback and returns the previous
  frame's completed parity — submits never stall the loop.
  Correctness half of the pipeline: the in-flight frame is
  tracked by fence and `Backend::take_retired` hands it to a
  per-tick settle pass (`Output::settle`) that presents it the
  moment it retires — the last committed frame always lands
  even when no further damage arrives.
  Dead-buffer textures recycle through a size-keyed pool,
  ending a per-commit vkImage allocation churn plus a GPU
  resource leak (evicted textures were never destroyed;
  tex_cache, pool and cursor textures are now destroyed on
  backend drop)
- Present-path damage — the udev output used to memcpy a full
  ~9 MB frame into a write-combined dumb buffer and re-map it on
  every present, which is what actually starved input whenever a
  client committed per frame. The copy now clips to merged
  damage rects through a per-output queue that respects each
  backend's pipeline latency (`Backend::latency`), the dumb map
  is cached for the session, outputs untouched by the damage
  skip render entirely, and cursor updates damage a 128 px
  rect instead of the whole screen. The themed-cursor path also
  stopped hitting the filesystem per SetShape — theme images
  cache per (name, size) in CompState
- Cursor-ownership fix — set_cursor/set_shape now only apply
  from the client the pointer is actually over (the protocol's
  own validity rule), and a pointer-focus change voids the
  previous surface's cursor. Without it the last client shape
  (resize grip, dnd feedback) stayed stuck over windows that
  never re-armed one and over the desktop itself
- Ghost-surface fix — `prune_dead` only ran inside input-event
  dispatch and removed dead surfaces without damaging their
  vacated pixels, so windows of clients that died between
  input events stayed on screen as ghosts forever. The sweep
  now runs every frame tick and damages the scene whenever it
  actually removes an object
- Nested backend honors host sizing — xdg_toplevel.configure
  now rebuilds the memfd frame and the virtual output at the
  assigned extent instead of attaching a fixed 1280x800 buffer
  the host then clipped to the tile (the window showed only a
  corner of itself under tiling hosts)
- Socket instance pick — the compositor binds the first free
  odin-N name after a connect probe separates live instances
  from stale files. Previously a second instance (nested dev
  run) unlinked a running session's socket, silently orphaning
  all future clients. Spawned clients get the real bound name
  via WAYLAND_DISPLAY — verified live: a nested Odin bound
  odin-1 inside a running odin-0 session and ran the full
  selftest without touching it
- `wp_viewporter` — surface crop/scale: double-buffered pending
  state applied at commit, buffer-space damage transformed
  through the src/dst rect math (defaults derived from buffer
  dims), effective viewport size feeds hit-tests and whole-
  surface damage, CPU blit_scaled and Vulkan UV/destination
  draw semantics share one model — verified by vp_proto_test
  with pixel checks through screencopy (crop+stretch, reset)
- xdg_toplevel owner resolution — requests before the first
  commit (set_fullscreen, set_title, set_app_id, maximize)
  used to be silently dropped because the surface only enters
  the stacking order at first buffer attach. The toplevel now
  carries its owning wl_surface as object data — real client
  titles/app-ids reach foreign-toplevel taskbars again
- `wp_fractional_scale_v1` — manager global, per-surface
  preferred_scale fed from the surface's output; output scale
  is a real wm::Output field applied by the output-management
  path — verified via vp_proto_test (scale 120 event)
- `zwp_pointer_gestures_v1` — swipe/pinch gesture objects per
  client, begin/update/end/cancel streams routed to the
  pointer-focus client with serial/time/finger semantics —
  verified by ptr_proto_test (complete gesture streams during
  the nested sweep)
- `zwp_keyboard_shortcuts_inhibit_v1` — per-surface/seat
  inhibitors: active/inactive events on focus change, active
  inhibition forwards every key to the client and suspends
  compositor bindings (quit escape hatch stays) — verified by
  inhibit_proto_test (the C-A-d binding combo reached the
  client's wl_keyboard instead of triggering the binding)
- `zwp_text_input_v3` + `zwp_input_method_v2` — the IME pair:
  text inputs enter immediately when created on an already-
  focused surface (focus transitions alone would leave them
  dangling), enter/leave never cross client boundaries,
  enable+commit activates the IM with surrounding/cause/
  content-type/cursor-rect state and done serials; commit_
  string/preedit/delete apply atomically per IM commit,
  keyboard grab keymap+key/modifier routing, popup surfaces
  anchor at the field's cursor rect in the scene — verified
  end-to-end by ti_proto_test (two connections: IM activate,
  surrounding text, commit_string back, deactivate)
- `wl_touch` — slot-tracked touch points: down hit-tests and
  grabs the surface for the slot's lifetime (implicit-grab
  semantics like the pointer), motion/up/cancel/frame batches
  per client, seat capability advertised, dead-surface slots
  pruned, slot re-use sends an implicit up first — verified
  by ptr_proto_test (down/motion/up/frame batches during the
  sweep)
- Touch-armed grabs — an xdg_toplevel.move/resize request
  quoting a wl_touch.down serial used to arm a pointer grab
  that could never release (no button release ever arrives —
  frozen pointer events, ghost drags). Serial→slot tracking
  now arms touch grabs that release on the finger's up; a
  touch serial whose slot already ended arms nothing at all;
  touch_motion drives the grab like pointer grab_motion does
- `zxdg_decoration_manager_v1` + KDE `server_decoration` —
  CSD/SSD negotiation with duplicate-object and lifetime
  enforcement, and a real SSD renderer behind it: titlebar,
  borders and a close button are compositor-drawn scene items
  (`ssd.rs`), titlebar drags start a move grab, border zones
  start resize grabs, the close button sends
  `xdg_toplevel.close()`. Focus state recolors the titlebar;
  popups/layers/IME surfaces still paint above every frame and
  keep their clicks. Negotiated per client — `Auto`/`Server`
  configure SSD, `Client` keeps CSD; the `decoration =` config
  key steers the default
- `zxdg_foreign_v2` — handle export/import, `set_parent_of`
  cross-client transient-for, importer `destroyed` on parent
  death, restack keeps children above parents; ordinary
  xdg_toplevel.set_parent now feeds the same transient_for
  field and no longer drops pre-map requests
- `wp_single_pixel_buffer_v1` — solid 1×1 buffers backed by a
  real 4-byte anonymous mmap, so attach/commit/blit/upload
  treat them as ordinary buffers
- `wp_alpha_modifier_v1` — double-buffered multiplier
  (u32::MAX = opaque) committed onto SurfaceData; CPU blit
  scales source alpha, Vulkan pushes it to the fragment stage
  at push-constant offset 32
- `wp_content_type_v1` — double-buffered content hints on
  SurfaceData for later renderer/output policy
- `wp_tearing_control_v1` — double-buffered async hint;
  tearing_active feeds PageFlipFlags::ASYNC on the DRM path
  with an automatic fallback to vsync flips on EINVAL
- `zwlr_output_power_manager_v1` — per-connector power state
  in CompState.power; the DRM frame path blanks its CRTC via
  set_crtc(None) and skips compositing, the nested backend
  stops presenting; mode events confirm state
- `xdg_dialog_v1` — set_modal/unset_modal on SurfaceData;
  modal_descendant redirects focus from ancestors to the
  topmost modal transient
- `xdg_system_bell_v1` — ring() writes BEL to the session's
  controlling tty
- `zwp_tablet_manager_v2` — manager → per-seat tablet_seat
  objects; tablets announce name/vid/pid/path on libinput
  hotplug; tools announce type/serial/capabilities on first
  proximity with proximity/motion/pressure/distance/tilt/
  rotation/slider/wheel/tip/button/frame streams routed to
  the surface-owning client; pads announce buttons plus
  ring/strip children in mode groups
- Presentation path overhaul — same-fb page flips removed
  (~27 ms per frame on virtio-gpu), dirtyfb clipped to real
  damage, readback clipped to queued-damage coverage with
  per-parity sequence tracking, render/present split with a
  mid-tick input drain (pointer latency 33 → 18 ms under a
  35-commit/s storm), wl_shm geometry validated at
  create_buffer, pool shrink rejected, screencopy/cursor/vulkan
  upload paths bounds-checked

## Known issues

- **Video freezes while audio continues, mouse movement revives
  it — fix landed 2026-12-10, live verification pending**: frame
  callbacks requested on SUBSURFACES were never answered —
  frame_done drained toplevels, popups, layers, X11 and lock
  surfaces but no subsurface tree. Modern Firefox paces its
  entire video pipeline (NativeLayerWayland, synced subsurfaces)
  off child-layer frame callbacks; once its vsync source moved
  onto a subsurface the pacing circle wedged permanently: client
  waits for the callback, compositor waits for the commit. Any
  incidental damage (cursor, clock tick) flushed the present and
  revived it — the exact reported signature. Fixed by draining
  every shown surface's subsurface tree recursively at present
  (drain_frames_tree in present.rs). Proof chain in the nested
  harness (ODIN_NESTED_TEST=subvideo, examples/subvideo_proto_test.rs
  reproduces the Firefox shape): unfixed compositor freezes the
  client at commits=1 callbacks=0; fixed runs the full watchdog
  window at commits=597 callbacks=596 releases=595 dirty_reuse=0.
  Two adjacent defects surfaced by the same reproduction and
  fixed with it: the nested backend self-accelerated to ~1700
  fps when client commits kept its poll hot (present cadence is
  now capped at ~66 Hz like a physical panel), and the commit
  flood ceiling of 240/s was static — honest frame pacing at
  144 Hz with two surfaces per frame reaches 288/s, so the kill
  would have fired seconds into the first video on high-refresh
  setups; the ceiling now scales to 4x the fastest enabled
  output refresh. NVIDIA note: video on this hardware decodes in
  software on EVERY compositor (proprietary driver, no
  nvidia-vaapi-driver installed) — the high CPU during playback
  is a platform property, not a compositor defect; zero-copy
  NV12 presentation remains an open architecture gap either way.

- **dpkg file-list truncation breaks login — fix landed
  2026-12-09**: hand-assembled minimal packages carried only the
  compositor binary. On upgrade dpkg removes every file that
  vanished from the package list — /usr/bin/startodin-compositor
  was uninstalled silently and the next login died before the
  first log line, straight back to the display manager. The
  package is only ever built by the repo-root build-deb.sh, which
  installs the complete documented set (binary, session launcher,
  desktop entry, portal backend map).

- **Activation-environment poisoning by parallel instances —
  fix landed 2026-12-08, verification on next relog**: every
  compositor instance published its socket into the dbus/systemd
  activation environment unconditionally. A parallel instance
  (test runs on the udev path) clobbered the running session's
  WAYLAND_DISPLAY and DISPLAY with its own dead socket — every
  dbus-activated app in the real session then inherited the
  corpse and failed the gnome-terminal-server way ("cannot open
  display", activation timeout, the window never exists). The
  first attempted fix — publishing only after output
  initialisation — was worse than the disease: the desktop's
  components fire as systemd autostart units within the first
  second and inherit exactly that environment, so a late publish
  is a publish too late and the session comes up empty
  (portal-gtk "cannot open display" in the boot journal).
  The final design keeps the original early ordering — publish
  before the session spawn — and adds the guard that actually
  targets the disease: an instance that finds ANOTHER live
  compositor socket in the runtime directory is parallel, not
  the session, and never publishes. Stale sockets fail their
  connect probe and are ignored; fresh boots know no other
  socket, so the real session publishes exactly as it always did.

- **SSD grips + hover cursor — fix landed, verification
  pending**: `ssd_pick` now hits an invisible GRIP band grown
  around the whole decorated extent (top edge and top corners
  included, previously missing entirely), and
  `ssd_hover_cursor` runs the zone pick every un-grabbed
  motion frame so the pointer signals resizability — themed
  Xcursor per zone, compositor-owned via `ssd_cursor` so
  client shapes still win under last-request-wins. Grabs arm
  their drag glyph at press and re-arm hover at release.
  Needs a live session pass: band feel at screen edges,
  overlapping-frame band priority, theme-name coverage across
  cursor themes.
- **Minimized windows unrestorable — fix landed, verification
  pending**: every restore path raised + focused the surface
  but left `sd.minimized` set, so a minimized window stayed
  invisible while its taskbar entry kept reporting clicks as
  handled. `fth::Request::Activate` (taskbar click), the X11
  `net_active_window` client message and ICCCM `WM_CHANGE_STATE`
  `NormalState` (previously ignored — only `IconicState` was
  handled) now all clear the flag; `_NET_WM_STATE_HIDDEN`
  add/remove/toggle maps onto it too. Only `UnsetMinimized`
  (taskbar right-click "restore") worked before. Needs live
  verification: minimize via taskbar + keyboard, restore via
  click, `_NET_ACTIVE_WINDOW` and `wmctrl -b remove,hidden`.
- **Layer-commit flood froze the session — fix landed,
  soak pending**: a fullscreen layer client (taskbar-owned
  overlay, 1920×1200) burst-committed hundreds of 9 MB buffers
  per minute (19:26–19:54 bursts during taskbar interaction,
  log ends mid-storm 19:54:37) right before the whole machine
  became unresponsive — compositor event loop saturated by
  per-commit texture uploads. Backpressure now lands in
  commit_apply: a sliding 1 s window counts commits per client
  (240/s ceiling — ~4× the fastest refresh, no legitimate
  workload out-commits it), three consecutive flooded windows
  disconnect the client with a wl_display.implementation
  protocol error naming the surface it flooded through.
  One strike warns in the log with the client's comm. Repro
  path to verify: ragnar-taskbar in a bare odin session,
  open/hover task menus repeatedly — the session must survive
  and the flood client must appear in the log.
- **Fullscreen-animation flicker — fix landed, verification
  pending**: the Vulkan parity retirement picked the
  last-iterated slot index as "newest", which is not the
  newest submission once `cur` wraps — presenting the older of
  two retirees (stale frame visible under continuous damage)
  and regressing `presentable`. Both scans now pick max
  cover_seq. Needs a real-session soak test (fullscreen video
  on one output); if it still flickers, next step is a
  frame-dump / parity-choice trace.
- **Session activation environment can go stale — partially
  fixed, teardown gap remains**: `session_env::publish` pushes
  WAYLAND_DISPLAY/DISPLAY/XDG_* into the dbus + systemd user
  environments and now also starts `graphical-session-pre` /
  `graphical-session` targets; the deb ships
  `odin-portals.conf` (gtk default, ScreenCast/Screenshot via
  wlr — Odin's own protocols). Verified live: a wedged
  previous session left `xdg-desktop-portal` running under a
  dead labwc WAYLAND_DISPLAY (loginctl session stuck
  `closing`), and a ragnar-taskbar launch ate 2× 25 s D-Bus
  activation timeouts (~50 s to map) while the systemd job
  queue drained the old session's teardown; fresh activation
  after cleanup: 91 ms. Remaining gap: dbus-daemon-spawned
  services live in the dying session's scope and escape
  target lifecycle — session scripts must not leave a wedged
  `closing` session behind (ragnar teardown hang is the
  observed case, track separately).
- ~~GLES backend was a stub~~ — resolved by removal:
  `src/renderer/gles.rs` deleted, the cascade is honestly
  declared Vulkan → CPU. Target hardware (NVIDIA/AMD/Intel
  desktops) all speak Vulkan; a ~500-line renderer for
  no-Vulkan GPUs that can't be tested is worse than none.
- **`eglSetDamageRegion` spam** — client/driver-side
  (egl-wayland2/egl-x11 lack `EGL_KHR_partial_update`;
  function is a documented no-op on NVIDIA). Not Odin's —
  recorded here so it stops being re-diagnosed.
- ~~**Popups land at the raw anchor position**~~ — SOLVED:
  `set_constraint_adjustment` is stored, the positioner math
  lives in `positioner.rs` as pure unit-tested functions, and
  `resolve_constrained` applies FlipX/FlipY (mirroring anchor
  AND gravity) then SlideX/SlideY against the parent output's
  usable rect. Layer-shell popups re-resolve at reparent time
  against the real layer geometry — the placeholder-parent
  resolution that placed panel menus at wrong positions is
  gone. (`set_reactive` re-solving on parent move remains
  unimplemented.)
- **Window-control hit zones offset on some clients** —
  on some applications the clickable area for
  minimize/maximize/close sits visibly off the drawn button
  (pointer must hover beside the X). Consistent with the CSD
  margin family: grips live inside the invisible buffer
  margin and some toolkits use asymmetric margins — but a
  coordinate-mapping mismatch in the local-space event path
  has not been excluded yet; needs a per-client audit
  (which toolkit, which margins) before it's called
  "expected".
- **`wp_cursor_shape` not reliably applied** — the device
  and `set_shape` dispatch exist, yet shapes clients set
  (e.g. I-beam over text fields) don't always reach the
  screen. The stored-shape → shown-cursor chain (focus gate,
  hwcursor fallback, shape enum mapping) needs auditing.
- **Screen capture silently skips every dmabuf client** —
  root cause of "browser/file manager missing from
  screenshots while GIMP and terminals capture fine".
  `draw_at` (the CPU composite behind all shm captures)
  needs `shown_buf.data::<BufInfo>()`, which only exists on
  `wl_shm` buffers — a dmabuf surface returns `false` and is
  left out with no fallback. `cap_src_rect` has the same
  dependency: a toplevel on a dmabuf resolves to `bw=0` →
  `None` → the capture session reports `stopped`. So both
  paths fail GPU clients identically: per-output captures
  draw everything except dmabuf windows, per-toplevel
  captures refuse them outright. dmabuf = every GPU-
  accelerated client, Wayland-native as much as XWayland/
  glamor — verified with a GTK4 file manager connecting
  natively (GDK_BACKEND=wayland): its GSK GL/Vulkan renderer
  submits dmabuf, so it stays invisible while shm-only GTK3
  apps capture fine. The dump-frame path is unaffected
  because it reads the already-rendered frame, proving the
  pixels exist — the capture path just never asks the GPU
  for them. Fixes owed: (a) resolve toplevel capture rects
  from `pos`+`win_geom` (buffer-type independent), (b) serve
  output captures from the composited frame/readback like
  dump-frame does instead of re-compositing on CPU — which
  also removes the CPU-bound cost below, (c) GPU readback
  per toplevel for the ext-image-copy-capture path.
- **Screen capture is CPU-bound** — the shm blit composites
  the full scene per frame; tools issuing per-toplevel or
  per-output captures multiply that cost (observed as
  "screenshots take noticeably long"). Serving output
  captures from the rendered frame (previous item) or the
  dmabuf/GPU capture path in the roadmap is the fix.
- **CSD shadow margins are expected, not a bug** — resize
  grips living in a client's invisible buffer margin look
  "offset" on thick-shadow sides (typically bottom/right on
  GTK); the hit-test correctly covers the whole buffer.

## Roadmap — replacing labwc on the desktop

The path from session entry to default compositor, in order.
Everything above stays true; this is the sequencing.

- [ ] Daily-UX blockers first (see Known issues):
      ~~xdg_positioner constraint solving~~ (landed: flip/slide
      against the usable output rect, layer-shell reparent
      re-solve, unit-tested), ~~SSD grip zones + hover cursor
      feedback~~ (landed, live
      verification pending), cursor-shape chain
      audit, dbus-update-activation-environment in the session
      wrapper path
- [x] GPU screencopy path (landed): output capture reads the
      scanout dumb BO the GPU rendered into — dmabuf clients
      (Steam, GL Firefox) are visible in captures because their
      pixels never leave the scanout frame. CPU composite remains
      as fallback (nested, client direct-scanout, startup).
- [ ] Settings surface: Ragnar Settings compositor panel drives
      the full option depth (per-output layout policy, bindings,
      input feel, renderer flags) through the config dir — the
      inotify reload that already exists is the apply channel
- [ ] Confirm-and-revert for risky changes: modeset/output
      changes get a watchdog-protected provisional apply — no
      confirm within N seconds restores the last working state
      automatically (the display-settings pattern, one layer
      down so it survives an unusable UI); settings keep a
      last-known-good snapshot for manual rollback
- [ ] Parallel-run soak: Odin as LightDM session entry alongside
      labwc on the production machine; the known-issues list must
      shrink, not grow, across real daily use
- [ ] ISO switch: Odin as the default compositor on the live
      image, labwc kept as a fallback session — the component
      decoupling holds
- [ ] Non-NVIDIA GPU validation (RADV/ANV, NVK on the Liera
      kernel) before the switch ships to users

## Vision — Odin City (the spatial desktop)

The world-domain law (sealed 2026-12-09, supersedes the
workspace-membership law of 2026-12-08): the city is its own
world, never a view of the flat one. A window's domain is
decided ONCE at map time by the launch context — born over a
Spatial output, it is a city citizen for life; anything else is
flat. Nothing crosses in either direction, nothing mirrors,
nothing can be dragged across. Popups inherit their parent's
domain. When the last spatial output leaves the mode the
citizens wait unseen until a city returns — they are NEVER
converted to flat windows (sealed 2026-12-09 after a city
terminal had reappeared as a flat window on the switched-back
monitor). Chrome (panels, lock screen, drag icons) belongs to
no world and answers to its anchor. When every monitor is
spatial they compose ONE shared city.

The tower law (sealed 2026-12-09, superseding the discarded
"glass shell with a window as facade panel inside" model): THE
TOWER IS THE PROGRAM. No window inside the tower, no panel, no
separate content layer — the tower's four outer walls ARE the
program itself all around, upright and unmirrored from every
side. The program is configured to the tower proportions at
birth (tower.width × tower.height, default 800×1700) so the
content fills the walls for real instead of being stretched.
Approaching enlarges naturally, receding shrinks — it always
remains the tower. A roof is a roof.

A working city, not a demo and not a film prop: the proof that
navigable 3D data space is feasible today as a real working
environment. Every line on a facade is true, every tower is a
real place, nothing is decoration pretending to be data. This
chapter is the agreed map — design decisions are settled here,
the phases below are the build order. Settled 2026-12-08.

### The covenant

- The city is a fully functional workspace, never a showcase.
  Programs launch from inside it, work inside it, close inside it.
- No reference to any film. The inspiration is the *idea* of
  navigable data space; the execution is original, modern,
  readable, calm — not 1995 noise.
- Truth over spectacle: the city shows what the machine actually
  holds. A city that displays unplugged storage is a lie, not a
  feature (already the watcher's rule).

### The buildings

- **Big towers** — real storage locations (home, root, mounted
  drives; removable media tinted distinctively, hotplug-honest).
- **Small houses** — the everyday things: frequently opened
  programs and documents. The city counts usage and grows them
  near the centre; the user keeps sovereignty — right-click on a
  small house offers **pin** (stays forever) and **remove** (the
  city may relearn it when usage returns).
- Repetition is allowed and intended: the same directory may
  appear in several places across the city. No global dedup.

### Window towers — programs as buildings

- The tower IS the program (see the tower law above): the four
  outer walls carry the content all around — readable from the
  left exactly as from the right, upright, never mirrored. The
  building never rotates; the everywhere-readability comes from
  the four walls themselves, not a rotating layer.
- Seen from above: a roof is a roof. (Videos/images possibly
  exempted later; not the current intent.)
- Working at it is perfectly normal: keyboard and mouse belong
  to the client, video plays, everything lives — no matter
  which wall you stand in front of.

### The lifecycle

- A new window tower is born at the next free street slot in the
  camera's facing direction — never behind the user, the mental
  map is the city's whole point. Self-started programs arrive
  right in front at near distance.
- The camera then *flies* the user to the tower — flown, not
  teleported; the city stays a place, not a menu.
- Closing the window dissolves the tower and the camera returns
  the user to the street.
- Windows appearing from outside (other starters) join the city
  at a visible forward slot.

### The facades — content on the towers

- Level one lists the place's real first-level entries under
  their true names — directories and files alike.
- Approaching/deepening expands the hierarchy; the camera guides
  the motion so the expansion stays visually coherent.
- Files carry type-family colours: images share one family
  colour, archives one, packages one, documents one, and so on.
- Typography is modern and readable — never the film font.
- Directory content is scanned asynchronously, never on the
  frame tick; huge directories load in stages and say so
  honestly ("and 4,000 more").
- Text infrastructure is its own work package: glyph
  rasterization, atlas textures, line layout in the Vulkan
  spatial pipeline — none of this exists yet.

### Input law inside the city

- Right-click **held on empty space** + mouse motion = swipe-fly
  through the city.
- Right-click **on a building** = city actions (create tower,
  create building, pin/remove small houses, ...).
- The normal desktop context menu does not exist in the city.
- Mouse and keyboard are both first-class citizens.

### Settled corrections (phase 1 scope)

- Programs can be launched from inside the city.
- No monitor pre-positioning: windows join the city regardless
  of when or where they appear.
- Clicking a tower never opens the file manager on another
  monitor — whatever a tower click does happens inside the city.
- Right-click flight replaces the desktop menu in spatial mode.

### Customization

- The user shapes their own city: sky, grid colours, street
  dimensions, camera feel, tower tints — the spatial parameter
  tree over D-Bus is the channel (already landed), Ragnar
  Settings is the first editor surface; a dedicated small tool
  may grow out of it later. The channel never changes, only the
  face.

### The phases — each independently usable and testable

1. [~] Make the city honest — ITERATED 2026-12-08, live
       verification pending: tower clicks no longer fling the
       file manager onto another monitor (the bus signal stays
       the whole answer until facades arrive); the membership
       law landed — spatial outputs own their whole workspace,
       geometry no longer gates; right-drag swipe-flight landed
       (`camera.swipe`), the desktop menu cannot appear inside
       the city. First live test surfaced the empty-wall bug:
       buildings rendered as hollow shells without their window
       faces. Root-caused to two defects — the flat-world
       exclusion had removed city windows from the shared scene
       list the Vulkan path iterates to draw billboards (the CPU
       raster path paints spatial items independently, which is
       why nested could never see it), and the import-starvation
       re-damage skipped spatial geometry so fresh imports could
       starve in an idle city. Both fixed. NOTE 2026-12-09: the
       mirroring rule still described here ("windows render
       where they are positioned AND stand in the city") is
       SUPERSEDED by the world-domain law — nothing mirrors in
       either direction. Nested selftest green incl. spatial
       frame dump and leak check (citizens=2, leaked=0 after
       switching back to Floating)
2. [ ] Text infrastructure — rasterization, glyph atlas, first
       real labels (tower names as the proving ground)
3. [ ] The facade — type-coloured directory content on towers,
       staged loading
4. [~] Window towers — THE TOWER IS THE PROGRAM, LANDED
       2026-12-09 in the nested test, live verification pending:
       four outer walls carry the content, birth configures
       tower proportions (800×1700), roof and edges as
       wireframe, closing via the `close` binding (Super+Q)
       dissolves the tower. Still open inside it: clickable
       close on the tower, the automatic flight lifecycle
       (phase in the lifecycle chapter)
5. [ ] Expansion — deepening into directories with camera
       guidance (the heart of the vision)
6. [ ] Small houses — usage counting, pinning, removal

The technical ground already laid: real clients on 3D quads
under a perspective camera, street layout, Vulkan spatial
pipeline (96-byte push block), ray-pick projection, camera
flight on scroll/drag/touch/keys, the props system providers
push geometry through, the city watcher owning `city/` towers
from /proc/mounts truth, the `zoomed` state the lifecycle
builds on. Chrome stays 2D HUD — panels, menus, IME, cursor.

## Next

- Validate the Vulkan path inside a real session end-to-end
- Full pointer/keyboard focus audit against real applications
- Automated test coverage beyond the Vulkan selftest
- XWayland: XTEST via libei

## Renderer — mid-term

- Zero-copy scanout via DMABUF import and format modifiers
  (extension probing already implemented; client-buffer
  direct scanout landed — see top section)
- Hardware cursor planes
- OpenGL ES fallback backend
- `linux-dmabuf` multi-plane formats (v4 feedback + single-plane
  create landed: format table, `main_device` dev_t, scanout
  tranche — XWayland glamor depends on it)

## Protocols and desktop

- ~~DMABUF screencopy path~~ (landed — capture reads the GPU-rendered scanout BO; dmabuf content visible)
- ~~Protocol gaps for full coverage: adaptive sync/VRR~~ —
  IMPLEMENTED probe-driven (2026-11): the atomic-caps probe
  returns the VRR_ENABLED property handle per connector;
  output-management validation refuses set_adaptive_sync only
  where the driver lacks it, OutOp::AdaptiveSync toggles the
  real kernel property via object-set-property, and
  head.adaptive_sync reports the live state. On the current
  NVIDIA stack the property is absent (probed, logged at
  startup — NV-control metamodes are an X11-only proprietary
  path a direct-DRM compositor cannot use), so requests stay
  refused as honest hardware truth; on amdgpu/i915 the same
  code path enables adaptive sync end-to-end with zero
  changes. ~~wp_security_context_v1~~ (sandbox metadata —
  landed: listener fds polled per tick, context tagged on the
  accepted client's CData, nested contexts and non-listening
  fds refused per spec, live-verified in the nested selftest).
  Remaining protocol gaps: ext_transient_seat_v1 (nested/VM
  sessions — needs per-seat input state: wl_seat resources
  carry no seat identity and all pointer/keyboard focus state
  is single-seat today, so an honest transient seat is the
  multi-seat refactor, not a stub); wp_color_manager_v1 (HDR —
  roadmap tier). ~~wp_drm_lease_v1~~ (VR headsets — landed:
  device global per DRM card grouped by st_rdev, drm_fd +
  connector burst on bind, wrong_device/duplicate_connector/
  empty_lease per spec, submit queues onto the backend tick
  which runs create_lease over connector+CRTC handles — multi-
  connector leases cover all same-card targets, granted leases
  flag the outputs `leased` (frame loop skips them entirely),
  lease-object death or client disconnect revokes, connector
  unplug sends finished + revoke + `withdrawn` while the card
  handle is still reachable; lease_proto_test ships for the
  real-session verify — nested correctly exposes no global)
- Output-management follow-ups: real DRM re-modeset on apply
  (the layout records the mode; the atomic modeset lands in
  the backend), hotplug head/finished events, live primary
  selection
- ~~D-Bus settings interface~~ — landed: `org.liera.Odin` /
  `/org/liera/Odin` serving `org.liera.Odin.Settings` on a
  dedicated zbus thread; handlers never touch CompState (reads
  hit a published snapshot, writes queue as SettingsOps the
  frame tick applies — same deferred-apply discipline as
  lease/outcfg). Verified live over the bus: LayoutPolicies,
  Outputs map, DefaultPolicy property, SetPolicy applies +
  PolicyChanged signal, invalid policy refused with
  InvalidArgs, spatial param set/remove + SpatialParamChanged.
  The spatial parameter tree is the phase-3 editor surface
  for the 3D layout mode. Still open on this line: the
  commit/confirm channel for watchdog-protected provisional
  applies — see roadmap
- ~~Optional SSD renderer for CSD-incapable clients~~ —
  landed: `ssd.rs` frame renderer + decoration negotiation
  pick SSD for `Auto`/`Server`

## Open decisions

- ~~Workspace model semantics (per-output vs. global)~~ —
  decided: i3 model, per-output (implemented)
- [ ] Interactive grabs: XReq::Configure dedup'd per window per tick (raw 1kHz motion flooded the X connection -> Xwayland saturates -> ALL X11 video freezes during drag); native resize configures now coalesced via rs_pending -> one xdg configure per frame tick in flush_motion (the pacing a client can keep up with)
- [ ] Hit-test reverted to input-region/buffer bounds: window_geometry does NOT bound input per spec (CSD shadow margins carry the resize grips; the earlier geometry-strict test removed them entirely)
- [ ] Resize grab start rect now uses window GEOMETRY w/h (was buffer size incl. shadow margins -> configure sizes were off by the margin); matches spec (configure size = geometry space — resizes happen in logical space)
- [ ] grab_end() sends the final non-Resizing configure on grab release (pointer button, touch up, touch cancel) with the coalesced target size — clients previously stayed in Resizing state after release
- [ ] zwp_linux_dmabuf_v1 now advertises the GPU-ENUMERATED sampled modifier set (VkDrmFormatModifierPropertiesListEXT, B8G8R8A8 + SAMPLED_IMAGE) instead of LINEAR-only — measured: XWayland spent ~75% CPU in libpixman during window drags because its buffers fell back to shm/software. Early VkContext::probe_modifiers() runs in main before the Xwayland spawn; validate_and_map accepts the advertised set, tiled buffers skip mmap and go straight to explicit-modifier Vulkan import (import.rs uses dma.modifier now)
- [ ] xwm ConfigureRequest ack now echoes only MASKED fields — an unset x/y in the request carried 0 and the unmasked echo teleported the X window to (0,0) via its own ConfigureNotify (window "vanishes"/jumps to the corner)
- [ ] Loop stall forensics: present stats now report pump_ms (client dispatch), xwm_ms (X event drain + request apply), drain_ms (input callback) alongside input_lag_ms — names the saturating callback during a drag freeze
- [ ] dmabuf import failures log a warning (modifier/size/err) — a broken import path blanks tiled surfaces instead of failing silently; grab_motion warns when a dragged window leaves all outputs
- [ ] xdg_toplevel set_min_size/set_max_size now stored on SurfaceData and enforced by the interactive resize grab (was silently ignored); the fixed corner stays anchored when a min/max clamp moves the origin on left/top edges
- [ ] Nested selftest infrastructure: a headless Wayland host + ODIN_BACKEND=nested runs the full pipeline incl. its own XWayland with zero relogs; test-client shm pools fixed to O_RDWR fds (write-only fds failed server-side mmap → protocol death → all RESULTs were invalid). Selftest now green: relative pointer, confine, swipe, pinch, touch, keyboard-inhibit, foreign-toplevel, workspaces, dnd
- [ ] xdotool/wmctrl inside nested XWayland verified: masked ConfigureRequest resize preserves window position (teleport regression test)
- [ ] syncobj timeline imports now mint handles on Odin's own DRM render node (comp.drm_fd, lazy fallback on nested) — NVIDIA rejects fd_to_handle on the client's exported syncobj fd, which protocol-killed XWayland and every GTK4 client on first import; glxgears-in-nested-Xwayland verified green
- [ ] Vulkan texture-cache eviction gate was dead code: it sat after queue_submit+in_flight[cur]=true, so `!in_flight.any()` never held — imported dmabuf textures accumulated forever (VRAM leak matching the hard-freeze signature). Gate now exempts `cur` — its fresh submission can only sample `live` textures — and opens whenever the older parities retire
- [ ] libinput scroll axes now guarded with has_axis before scroll_value/scroll_value_v120 — unguarded reads logged "client bug: value requested for unset axis" per wheel tick (3899 lines in 4 days of stderr.log)
- [ ] Connector naming now uses interface_id (per-type index → "DP-3") instead of the DRM object id ("DP-107"), and EDID serial prefers the 0xFF string descriptor over the numeric field — the convention clients expect. Output-management clients now see the same names/serials they see elsewhere, so display-profile matching and any persisted primary-monitor setting can no longer be poisoned cross-session
- [ ] Layer surfaces now honor their bound wl_output — layer_output_rect resolved every layer to the primary rect, so taskbar/wallpaper/icon layers all piled onto the primary monitor and the secondary output ran with NO Top/Overlay items at all. On that layerless output a lone fullscreen dmabuf window (Steam) qualified as a direct-scan candidate: the CRTC scanned its buffer while the compositor kept compositing elsewhere — the proven mechanism behind "windows freeze on the second monitor under multi-window conditions" (client commits + frame callbacks + rendered dump all verified healthy). us/place_layer/usable_rect_of now resolve the bound output's connector via the wl_resource udata name; exclusive zones eat into the output the layer is actually on
- [ ] `Layout::set_primary` no longer re-runs the auto side-by-side relayout — the flag drives spawn/fullscreen/layer fallbacks while positions belong to the display profile; relayout would have teleported a right-hand primary to the origin
- [ ] Session primary hint: backend polls $XDG_RUNTIME_DIR/ragnar/xwayland-primary every 30 ticks (~0.5 s) — same file ragnar-display-svc publishes for XWayland — and re-flags the layout primary live; absent file keeps the current flag (advisory, never a reset)
- [ ] page_flip rejections now counted + logged (`flip_denials` — first 3 then every 60th) — a permanently denied flip freezes the output at the last scanned fb with zero log trace, the exact signature of the second-monitor freeze; direct scanout enter/leave is logged too so a stuck client-fb scanout can't hide silently

- [ ] xdg_positioner constraint solving landed — `set_constraint_adjustment` stored; `positioner.rs` holds the placement math as pure functions with 7 unit tests (flip preference, slide clamping, corner anchors, no-bit passthrough); `resolve_constrained` mirrors anchor AND gravity for FlipX/FlipY and clamps SlideX/SlideY against the parent output's usable rect; layer-shell popups re-resolve at reparent against real layer geometry (previously resolved once against the 0x0 placeholder parent — panel menus landed at raw anchor positions)
- [ ] Screencopy reads the GPU-rendered frame — scanout dumb BOs are CPU-mappable by design (`scan_maps` already existed for dumps); `src/scanout.rs` shares per-output map/pitch/scanned-parity between backend and compositor; capture copies the scanned parity rows (dmabuf clients like Steam visible — their pixels never exist in CPU memory, so the per-surface CPU composite structurally could not contain them); CPU composite retained as fallback (nested, client direct-scanout, pre-first-flip); overlay_cursor drawn manually since the hw cursor plane never lands in scanout memory
- [ ] Session-exit path completed — ragnar-session's logout orchestration ended with exit(0) and never terminated the logind session (Odin runs inside session-N.scope and was never told); logout now calls logind TerminateSession (XDG_SESSION_ID, GetSessionByPID fallback) which SIGTERMs the whole scope; Odin handles SIGTERM/SIGINT through a signal-flag + the ordered quit path (src/sigterm.rs) instead of dying mid-frame

- [ ] Session-leader lifetime tie — `odin -S` now follows the wlroots/labwc convention: the session command IS the session leader and its exit ends the compositor. Spawned session children are reaped per tick (`session_leaders`); leader exit sets the clean quit path. This was the missing half of the logout chain — under labwc, ragnar-session's exit ended the session script and labwc followed; Odin kept running headless because nobody watched the child
- [ ] Cursor ownership aligned with wlroots/labwc — focus changes no longer hard-clear the client cursor image; the last armed image stays until the entered client re-arms on `enter` (all toolkits do). XWayland only forwards X-side cursor CHANGES, so the aggressive clear left a window where nobody owned the image and the fallback glyph stuck over X11 windows. SSD chrome shape still clears at the boundary (chrome hover ends by definition)

## Working plan

The compositor-parity audit lives in `PLAN.md` / `PLAN_de.md` —
what every standard compositor does, Odin's status per item,
and the verification order (nested selftest → vptr injection →
xdotool in nested XWayland → instrumented stats → real session
last).
- [ ] wl_subcompositor/wl_subsurface — full core-protocol subsurfaces: sync-mode commit caching (commits hold until the parent's commit applies, spec default), desync, double-buffered set_position/place_above/place_below against a Root-marker z-stack, scene composition + input hit-testing integrated, verified live with a subsurface test client (nested EGL triangle + shm children composite correctly)
- [ ] Protocol coverage audit — wayland-info diff drove: wl_compositor v6, wl_seat v9, wl_shm v2 bumps, zxdg_exporter/importer v1 pair on the shared handle table, dmabuf v4 feedback (main_device/tranches — fixes XWayland glamor: real-session log showed "GBM Wayland interfaces not available" → full software fallback, the drag-stall root cause); then landed: ext_data_control, ext_foreign_toplevel_list, ext_image_copy_capture (+ source managers), wp_linux_drm_syncobj + implicit dmabuf-fence gating, xdg_toplevel_icon, xdg_wm_base v6 (configure_bounds/wm_capabilities/suspended/set_minimized)
- [ ] pointer.rs (524 lines) and render.rs exceed the 400-line rule — split hit-testing/scene-assembly out (structural debt, pre-existing)
- [ ] X11 ConfigureNotify now syncs xwin geometry + sd.pos — override-redirect windows (menus, Firefox doorhangers) self-configure after map; without it they rendered stuck at (0,0). Live X-event trace confirmed: doorhanger created at (0,0,1x1), configured to (359,76,415x164), position previously lost
- [ ] Override-redirect clicks no longer take keyboard focus — hit_window→set_kbd_focus fired SetInputFocus on the popup, the resulting FocusOut at the owning window rolled Firefox doorhangers closed on first click. OR popups now receive the press without focus/raise
- [ ] Output stack rebuilt to hardware truth: EDID base-block parser (make/model/serial from the connector's EDID blob property), real phys_mm + real refresh everywhere (wl_output.geometry/mode, head.physical_size) — the 275×155mm/60Hz/“odin” placeholders are gone
- [ ] Full mode lists advertised: every connector mode becomes a wl_output mode event + zwlr_output_head_v1 mode object so wlr-randr/wdisplays/kanshi see real choices
- [ ] zwlr_output_manager_v1 now reaches hardware: strict validate (mode must be advertised, transform=Normal only, adaptive_sync honoured where VRR_ENABLED is probed) → honest `failed` instead of silent ignore; commit queues OutOps the event loop executes — real re-modeset (buffers torn down, backend rebuilt, crtc re-armed), viewport origin move, immediate CRTC blank on disable
- [ ] Monitor hotplug: udev drm-subsystem monitor in the calloop → hotplug::rescan diffs connectors vs layout — add (right of bounding box, Output::new, wl_output global, head announce), remove (CRTC blank, drop, global withdraw, head.finished), metadata refresh in place; surviving outputs keep their positions
- [ ] Present monotonicity guard — live log proved ~14k `page_flip EBUSY` denials/session: `frame_present` (staged) and `settle` (retired parity) both flipped every pass; whichever lost the pending-flip race dropped its frame, and an older retired fb could win and visibly regress the CRTC. `present()` now bounds every offer by its damage seq (`presented_seq` field) and refuses anything not strictly newer; denial log tags the caller (`staged`/`settle`/`direct`)
- [ ] Cursor-shape denials diagnosed — `wp_cursor_shape SetShape` was being rejected by the pointer-focus gate (`state.focus` != caller's surface); denial/accept logs now carry caller + focus-owner client ids to name the offending pair
- [x] Start-menu placement — layer popups were resolved against a 0x0 placeholder parent at xdg-creation and never re-resolved when zwlr_layer_surface.get_popup reparented them; they now re-solve against the real layer geometry + usable rect
- [x] Logout/session-exit — two missing links fixed: ragnar-session ended the orchestration with exit(0) without ever terminating the logind session (the compositor, running inside session-N.scope, was never told); logout now calls logind TerminateSession which SIGTERMs the whole scope. Odin additionally handles SIGTERM/SIGINT through its ordered quit path instead of dying mid-frame (src/sigterm.rs)
- [ ] EBUSY-dropped frames no longer vanish — `present()` returns retry status; `frame_present` re-stages a denied frame and re-arms `comp.dirty` so the next tick retries instead of stranding the client's `wl_surface.frame` callbacks. Live log showed the freeze signature: ~11 s of `frames=3` while typing, instantly unblocked by unrelated damage — a client pacing on `done` stalls when its frame's flip is dropped
- [ ] Stash-wedge instrumentation — `stashed attach still unsignaled` warn fires when a fenced attach (syncobj timeline or dmabuf implicit) waits >~1 s; suspected mechanism for "one surface frozen while presents flow" on NVIDIA implicit-sync dmabufs. wlroots comparison: same defer design but kernel eventfd wake (`drmSyncobjEventfd`) vs Odin's per-tick poll
- [ ] Event-driven page flips — every flip now requests DRM_MODE_PAGE_FLIP_EVENT; `flip_pending` tracks the kernel's own in-flight state instead of racing blind (the ~14k/session EBUSY storm was self-inflicted double-flipping). `drain_flip_events` runs per tick, clears pending on PageFlip completion and immediately re-offers the newest queued frame — presents ride vblank cadence like wlroots/KWin. 500 ms watchdog unsticks a driver that ate the event. Card fd set O_NONBLOCK so receive_events can't hang the tick
