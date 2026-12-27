# Odin

Ein eigenständiger Wayland-Compositor in Rust — **kein wlroots,
kein Smithay**. Der komplette Compositor-Stack ist direkt
implementiert: DRM/KMS-Session-Handling, Vulkan-Rendering,
Scene-Modell, Input- und Fokus-Semantik, Fenstermanagement,
Workspaces und ein eigener X-Window-Manager für XWayland. (Die
`wlr-*`-Protokollerweiterungen, die Odin spricht — Layer-Shell,
Screencopy, Output-Management und Freunde — sind öffentliche
Wayland-Protokollspezifikationen, die Odin selbst implementiert,
kein wlroots-Bibliothekscode.)

> **Status: experimentell.** Odin führt echte Wayland- und
> X11-Clients auf echter Hardware aus und wird vom Autor
> täglich produktiv gefahren — Browser, Discord, Steam-Spiele,
> die ganze Kette. Es bleibt eine weiterentwickelte Codebasis:
> Rechne mit rauen Kanten, unbehandelten Randfällen und
> Breaking Changes, besonders auf Hardware und in Workflows,
> die der Autor nicht nutzt. `TODO_de.md` enthält die ehrliche
> Liste dessen, was fertig ist und was nicht.

> **Getestete Hardware: NVIDIA** (proprietärer Treiber,
> 580.x-Serie). Der Renderer nutzt keine herstellerspezifischen
> Vulkan-Features — aber kein anderer GPU-Anbieter wurde bisher
> getestet, AMD-/Intel-Berichte sind willkommen.

![Eine laufende Odin-Session — Master/Stack-Tiling auf dem
linken Output, Floating auf dem rechten](docs/screenshot.png)

[English version](README.md) ·
[Protokoll-Unterstützung](PROTOCOLS_de.md) · [TODO](TODO_de.md)

## Highlights

- **Direkte DRM/KMS-Session** — läuft auf einem echten VT über
  libseat/seatd, kein Eltern-Compositor nötig; kann parallel zu
  einer bestehenden Session auf einem zweiten VT sitzen
- **Vulkan-Renderer** — Damage-Tracking pro Surface, Retained
  Rendering, Zero-Copy-Präsentation: die CRTC flipped die
  eigenen GPU-Images des Renderers direkt, kein Blit
  dazwischen. Client-Buffer-Direct-Scanout engagiert
  opportunistisch, pro Frame: wenn ein alleiniger
  Vollbild-DMABUF-Client den ganzen Output bedeckt, flipped
  sein eigener Buffer direkt auf die CRTC — kein Render, kein
  Upload, kein Readback dazwischen. Die Kandidatur ist strikt
  (oberstes Szenen-Item, exakt modusgroß, Alpha 1.0,
  XR24/AR24 und nachweislich deckender Inhalt — ein
  transluzentes Pixel würde schwarz scannen), und
  wl_buffer-Releases verankern pro Buffer auf der
  Scanout-Vollendung, sodass ein Client niemals Speicher
  recyceln kann, den die CRTC noch scannt. Jeder
  Kandidatur-Bruch fällt im nächsten Frame aufs Compositing
  zurück. CPU-Fallback, wenn kein GPU-Pfad existiert
- **Frame-Pacing** — Buffer-Releases verankern auf der GPU-
  Render-Vollendung mit Fence-Ordinal-Buchführung über alle
  Retirement-Pfade, das moderne `wp_fifo`/`wp_commit_timing`-
  Pacing-Paar für mesa/gamescope-artige Clients und ein
  Release-Drain mit 250-ms-Schranke, selbst wenn nichts
  damagt
- **Protokoll-korrekter Input** — implizite Tasten-Grabs
  verankern Drags bei ihrem Client bis zum Release, Popup-
  Grabs beschränken das Menü-Routing so, wie GTK und Qt
  darauf bauen, spec-korrekte Positioner-Mathematik in den
  richtigen Koordinatenrahmen — verifiziert gegen Live-
  Wire-Mitschnitte echter Toolkits
- **Eigener XWM** — XWayland-Clients sind gleichberechtigte
  Bürger: Fensterung, Fokus, Override-Redirects, EWMH-Basics
  und Clipboard-Bridging in beide Richtungen
- **Layouts pro Monitor** — jeder Output fährt unabhängig
  Floating (Standard), Master/Stack-Tiling oder den
  Spatial-3D-Modus, live umschaltbar ohne Neustart; ein über
  Monitorgrenzen gezogenes Fenster übernimmt die Policy des
  Ziels; Vollbild-Clients sitzen dem Grid grundsätzlich fern
- **Spatial-3D-Modus** — eine befahrbare Stadt pro Output:
  Fenster stehen als Türme entlang einer Straße, jeder
  Speicherort der Maschine wird ein eigenes Gebäude — Home,
  das Root-Dateisystem, jeder gemountete Datenträger, ein
  USB-Stick im Moment des Einsteckens — und externe Werkzeuge
  schieben eigene Szenenobjekte über D-Bus nach. Die Kamera
  fliegt per Scroll, Drag, Touch-Gesten oder Tasten — siehe
  [Spatial-Modus](#spatial-modus)
- **D-Bus-Settings-Kanal** — `org.liera.Odin` auf dem
  Session-Bus stellt Layout-Policies, die Output-Map und den
  kompletten Spatial-Parameterbaum für Shells und
  Settings-Werkzeuge bereit
- **Workspaces** — i3-Modell: Workspaces besitzen Outputs,
  Fenster besitzen Workspaces
- **Rund 50 Wayland-Protokolle** — Layer-Shell, Session-Lock,
  Screencopy und Image-Copy-Capture, explizite Synchronisation
  via drm-syncobj, das fifo/commit-timing-Pacing-Paar,
  DRM-Leasing für VR, Security-Kontexte, Output-Management,
  IME, Tablet-Input und mehr: die volle Liste mit
  Implementierungsnotizen und ehrlichem Verifikationsstand
  steht in [PROTOCOLS_de.md](PROTOCOLS_de.md)
- **Hardware-Cursor-Plane** — Pointer-Bewegung ist ein
  `MOVE_CURSOR`-Ioctl statt eines Composite; Treiber ohne
  Cursor-Plane fallen automatisch auf den Software-Cursor
  zurück
- **Portals verdrahtet** — die mitgelieferte
  `odin-portals.conf` routet Bildschirmfreigabe und
  Screenshots ans `xdg-desktop-portal-wlr`-Backend (Odin
  spricht `zwlr_screencopy_v1` und
  `ext_image_copy_capture_v1`) und alles andere an GTK —
  Screen-Sharing in Videocalls läuft damit auf dem
  üblichen Portal-Weg, sobald dieses Backend installiert ist

## Sandbox-Grenze

Clients, die über `wp_security_context_v1` getaggt sind —
heute Flatpak-Apps, künftig jede Sandbox-Engine — wird die
privilegierte Protokollfläche des Compositors verwehrt.
Die Menge folgt der wlroots/sway-Referenzgrenze:

- Bildschirm- und Fensteraufzeichnung (`zwlr_screencopy`,
  `ext_image_copy_capture`) scheitert ehrlich auf der
  Leitung
- Zwischenablage-Kontrolle (`zwlr`/`ext_data_control`)
  bleibt in beide Richtungen stumm
- Eingabe-Injektion (virtuelle Tastatur/Pointer) wird
  verworfen
- Layer-Shell-Flächen mappen nie — Overlays können keine
  Desktop-UI imitieren
- Session-Lock, Input-Method, Output-Management und
  -Power, Gamma-Kontrolle, Tastatur-/Input-Inhibition,
  DRM-Leasing, Foreign-Toplevel-, Workspace- und
  xdg-output-Feeds werden abgelehnt oder inert gehalten

Reguläre App-Protokolle — xdg-shell, die normale
Zwischenablage, Texteingabe, Tablet, dmabuf — sind
unberührt, ebenso jeder Host-Client: Portale vermitteln
Capture und Sharing für Sandboxed-Apps mit Nutzerzustimmung,
Shell-Komponenten behalten ihren privilegierten Zugriff.
Die Enforcement-Entscheidungen leben in
`compositor/sandbox.rs`, ein Prädikat für alle
Protokollmodule.

## Voraussetzungen

- Linux mit `seatd` (oder einem anderen funktionierenden
  libseat-Backend)
- Systembibliotheken: `libinput`, `libudev`, `xkbcommon`,
  `libdrm`
- Eine Vulkan-fähige GPU samt Treiber für den beschleunigten
  Pfad (entwickelt und getestet auf NVIDIA; der Code nutzt
  keine herstellerspezifischen Features — alles, was die
  benötigten Vulkan-/dmabuf-Schnittstellen anbietet, sollte
  funktionieren)
- Rust-Toolchain (Edition 2021) — Shader werden zur Build-Zeit
  via `naga` nach SPIR-V kompiliert, keine externe Shader-
  Toolchain nötig
- Optional: `xdg-desktop-portal` + `xdg-desktop-portal-wlr`
  für Bildschirmfreigabe und Screenshots in sandboxed Clients
  (die `odin-portals.conf`-Backend-Map installiert das Paket
  mit)

## Installation und Start

### 1. Bauen

```sh
cargo build --release
```

### 1b. Oder das .deb-Paket bauen

```sh
./build-deb.sh
sudo dpkg -i ~/odin-compositor_*_amd64.deb
```

Das Paket trägt den vollständigen Session-Dateisatz —
Compositor-Binary, Session-Launcher, Desktop-Eintrag,
Portal-Backend-Map. Niemals ein abgespecktes Paket von Hand
zusammenstellen: dpkg entfernt Dateien, die bei einem Upgrade
aus der Liste verschwinden — das deinstalliert den
Session-Launcher und bricht den Login.

### 2. Session-Dateien installieren

```sh
sudo install -Dm755 target/release/odin-compositor /usr/bin/odin-compositor
sudo install -Dm755 session/startodin-compositor /usr/bin/startodin-compositor
sudo install -Dm644 session/odin.desktop \
    /usr/share/wayland-sessions/odin.desktop
```

`startodin-compositor` nimmt die Session-Shell entgegen, die gestartet
wird, sobald der Compositor läuft — die mitgelieferte
Desktop-Datei fährt eine nackte Session (nur Compositor);
Desktop-Umgebungen übergeben ihr eigenes Session-Kommando,
z.B. `startodin-compositor my-session`. Ausloggen, im Display-Manager
**Odin** wählen, einloggen.

Gut zu wissen vor dem ersten Versuch:

- **Beenden:** `C-A-q` oder `C-A-Backspace` — beim ersten
  Test im Kopf behalten
- **Terminal:** Binding in `~/.config/odin/bindings.conf`
  setzen (wird beim ersten Start mit Defaults angelegt) — die
  Default-Datei bindet `C-A-t` auf `weston-terminal`; auf das
  eigene Terminal zeigen
- **Autostart:** `~/.config/odin/autostart` führt pro Zeile
  ein Shell-Kommando aus, sobald die Session steht (Panels,
  Hintergrund, Session-Komponenten).
  `odin-compositor -S "<Kommando>"` ist das
  Kommandozeilen-Äquivalent
- **Logs:** `~/.local/state/odin/` — `odin.log` plus
  `stderr.log` für Client-Ausgaben; bei Fehlverhalten zuerst
  hier schauen

### 3. Ohne Logout ausprobieren

Auf einem freien VT läuft Odin neben einer bestehenden
Session — libseat arbitriert die Geräte. Oder verschachtelt
als Fenster starten:

```sh
# Verschachtelt in einer laufenden Wayland-Session:
ODIN_BACKEND=nested ./target/release/odin-compositor

# Skriptgesteuerter Selbsttest — startet echte Clients, treibt
# Input, dumppt den komponierten Frame für Pixelchecks:
ODIN_BACKEND=nested ODIN_NESTED_TEST=1 ./target/release/odin-compositor

# Vulkan-Device/Kontext auf dieser Maschine prüfen:
./target/release/odin-compositor --vk-probe /dev/dri/card1

# Voller Pipeline-Test — Upload, Draw, Readback, Pixelcheck:
./target/release/odin-compositor --vk-render-test /dev/dri/card1
```

Der verschachtelte Harness ist das Regressions-Rückgrat —
skriptgesteuerte Clients gegen die echte Protokoll-
Implementierung, Pixel-Dumps und Protokoll-Assertions
pro Batterie:

| `ODIN_NESTED_TEST` | Was geprüft wird |
|--------------------|------------------|
| `1` | Hauptbatterie: xdg-shell-Lebenszyklus, Layer-Shell-Smoke, Pointer-Constraints/Relative-Motion, Foreign-Toplevel-Ops, Drag & Drop, Workspaces, Keyboard-Shortcuts-Inhibit, X11-Fenster — mit skriptgesteuertem Input auf festem Tick-Plan und PPM-Frame-Dumps |
| `subvideo` | Firefox-förmige Pacing-Reproduktion: gesyncte Subsurfaces, Frame-Callbacks, Drei-Buffer-Pools — assertet, dass Commits/Callbacks/Releases im Gleichschritt bleiben, ohne jede Dirty-Reuse |
| `csdedge` | Client-decorierte Randfälle inklusive Cursor-Verstecken |
| `xev` | Input-Zustellungs-Verifikation gegen einen echten xev-Client |

Jenseits der Batterien trägt `examples/` 20 skriptgesteuerte
Protokoll-Testclients — `fifo_proto_test` (fifo +
commit-timing End-to-End), `dnd_proto_test` (Drag & Drop),
`secctx_proto_test` (Security-Kontexte), `warp_proto_test`,
`lease_proto_test`, `ws_proto_test`, `dmabuf_proto_test`
und weitere — jeder verifiziert sein Protokoll durch die
Leitung gegen eine laufende Compositor-Instanz.

## Konfiguration

`~/.config/odin/bindings.conf`, ein Binding pro Zeile:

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

Modifikatoren: `C` Strg, `A` Alt, `S` Shift, `W` Super.
`primary` benennt den primären Output, `policy` setzt das
Layout pro Output oder global, `decoration` wählt den
Standard der CSD/SSD-Verhandlung. Die Datei wird überwacht
und live neu angewendet.

### Binding-Aktionen

Der komplette aktuelle Satz — bewusst klein; Odin ist ein
Compositor, keine Shell. Er wächst, wenn echte Bedürfnisse
auftauchen:

| Aktion | Wirkung |
|--------|---------|
| `spawn <Kommando>` | Client starten (erbt `WAYLAND_DISPLAY`, plus `DISPLAY`, sobald Xwayland läuft) |
| `cycle-focus` | Tastaturfokus durch die Fenster rotieren |
| `close` | Fokussiertes Fenster zum Schließen auffordern (Standard `Super+Q`; in der Stadt verschwindet sein Turm) |
| `zoom-spatial` | Die Spatial-Tür (Standard `Strg+Esc`): in den Turm unter dem Pointer eintreten — die Tastatur folgt — oder zurück in die Stadt treten |
| `toggle-layout` | Output unter dem Pointer zwischen Floating und Tiling umschalten |
| `ws-<n>` | Fokussierten Output auf Workspace `n` schalten (1–9) |
| `mv-<n>` | Fokussiertes Fenster auf Workspace `n` schicken (1–9) |
| `dump-frame` | Komponierten Frame nach `~/.local/state/odin/` dumpen |
| `quit` | Session beenden (greift auch bei gesperrtem Bildschirm) |

Alles andere — Lautstärketasten, Launcher, Screenshots — ist
ein `spawn <Kommando>` vom Lieblingswerkzeug entfernt.

## Spatial-Modus

Die dritte Layout-Policy verwandelt einen Output in eine
befahrbare Stadt: Himmel, ein zum Horizont laufendes
perspektivisches Boden-Grid und eine Straße, die die Kamera
entlangfliegt.

**Fenster sind Türme.** Jedes Toplevel wird ein Gebäude,
dessen vier Außenwände die Fensterpixel tragen — jede Wand
von außen lesbar, nie gespiegelt, sodass man von jedem
Standpunkt dasselbe Bild trifft. Der Grundriss ist ein
Quadrat so breit wie das Fenster, die Höhe folgt der
Fensterhöhe, und der Client wird bei Geburt auf die
Proportionen seines Turms konfiguriert, sodass nie etwas
gestreckt wird. Türme alternieren links und rechts entlang
der Straße, das vorderste Fenster steht am nächsten; Popups
und Subsurfaces schmiegen sich an die Wand ihres Elternturms.

**Speicher ist Architektur.** Ein Watcher verwandelt die
echten Speicherorte der Maschine in eigene Gebäude: Das
Home-Verzeichnis ist ein Turm, das Root-Dateisystem ist ein
Turm, jeder gemountete Datenträger ist ein Turm — und ein
eingesteckter USB-Stick erscheint als Turm im Moment des
Mountens und verschwindet im Moment seines Verschwindens.
Diese Datentürme zeichnen als transluzente Boxen mit
gekreuzten Wireframe-Kantenbändern, gespeist aus
`/proc/mounts` — die Wahrheit des Kernels, keine
udev-Subscription, die man verpassen könnte.

**Die Stadt ist erweiterbar.** Externe Programme schieben
eigene Szenenobjekte über D-Bus nach — `SetSceneProp(id, …)`
mit Position, Ausdehnung, Farbe und Kantenstil,
`RemoveSceneProp` räumt ab. Der Compositor fragt nie, was
ein Prop bedeutet; er zeichnet es, pickt es, und wenn der
Nutzer eines anklickt, meldet er die Id als `PropActivated`-
Signal zurück — der Provider entscheidet, was Aktivierung
bedeutet. Docks, Dateimanager und Dashboards bauen darauf
auf.

Umschalten pro Output zur Laufzeit über D-Bus:

```sh
busctl --user call org.liera.Odin /org/liera/Odin \
    org.liera.Odin.Settings SetPolicy ss HDMI-A-1 spatial
```

(oder persistent `policy.HDMI-A-1 = spatial` in
`bindings.conf`).

| Eingabe | Wirkung |
|---------|---------|
| Scroll auf leerem Szenenraum | Entlang der Blickachse fliegen (horizontales Scrollen strafed) |
| Links-Drag auf leerem Szenenraum | Kamera orbitieren — die Welt folgt dem Pointer |
| Rechts-Drag auf leerem Szenenraum | Swipe-Flug durch die Stadt — nach unten ziehen fliegt vorwärts, seitwärts strafed (`camera.swipe` stimmt die Rate). In der Stadt gehört die rechte Taste der Kamera: Das Desktop-Kontextmenü existiert dort nicht |
| Zwei Finger (Touchscreen) | Pinch fliegt, Mittelpunkts-Drag orbitiert |
| `W` + Pfeile / `BildUp`/`BildDn` | Tastatur-Fallback: fliegen/drehen/steigen |
| Klick / Tap auf einen Turm | Fenster fokussieren; Tastenanschläge erreichen den Client |
| Klick auf ein Prop | Sendet `PropActivated` auf dem Bus — nie Fenster-Input |

Die Besitzregel: Türme, Panels und Menüs behalten ihre
Eingabe — Scroll über einem Fenster ist Fenster-Scroll. Leerer
Szenenraum (Himmel, Boden, die Desktop-Backdrop) gehört der
Kamera.

Das Mitgliedschaftsgesetz: Solange ein Output spatial läuft,
lebt sein ganzer Workspace in der Stadt — Fenster gesellen sich
hinzu, egal wann oder wo sie erscheinen. Die Stadt ist eine
parallele, eigenständige Ansicht: Nichts wird je auf den
flachen Outputs versteckt — ein Fenster, das auf einem
Floating-Monitor liegt, zeichnet dort wie immer und steht
zugleich als Gebäude in der Stadt. Auf dem Spatial-Output
selbst ersetzt das Gebäude die flache Zeichnung, sodass dort
nichts je doppelt erscheint. Was in der Stadt geboren wird,
bleibt in ihr — seine flache Position landet auf der Region des
Spatial-Outputs, für jeden flachen Monitor unsichtbar. Die
Workspace-Nummer ist die Grenze zwischen den Welten: Was rein
in 2D leben soll, wandert auf einen anderen Workspace.

Szenen- und Kamera-Parameter sind zur Laufzeit über denselben
Bus einstellbar — `scene.bg`, `camera.fov`,
`camera.orbit`, `camera.scroll`, `camera.swipe`,
`camera.pinch`, `camera.pitch`, `camera.yaw`, `street.width`,
`street.spacing`, `tower.width`, `tower.height`,
`grid.color`, `grid.step` und weitere:

```sh
busctl --user call org.liera.Odin /org/liera/Odin \
    org.liera.Odin.Settings SetSpatialParam ss camera.fov 75.0
```

## Architektur

| Modul | Zuständigkeit |
|-------|---------------|
| `src/compositor/` | Wayland-Protokoll-Implementierung: Globals, Surface-Lebenszyklus, Grabs und Popup-Routing, Layer-Shell, Seat-Input, Pointer-Erweiterungen, Cursor-Shapes, Zwischenablage, Render-Reihenfolge, Fenster-Operationen |
| `src/compositor/release.rs`, `backpressure.rs`, `starve_scan.rs` | Buffer-Lebenszyklus: Release-Verankerung auf GPU-Render-Vollendung, Fence-Ordinal-Buchführung, Client-Backpressure und Starvation-Erkennung |
| `src/compositor/spatial/` | Die Stadt: Szenen-Generierung (Fenster als Türme), der Mount-Watcher, der Speicherorte zu Gebäuden macht, D-Bus-Props, Kamera-Mathematik und -Steuerung, Ray-Picking, Gesten, CPU-Rasterizer |
| `src/compositor/settings.rs`, `src/dbus.rs` | Der `org.liera.Odin`-Session-Bus-Dienst — Policy-/Parameter-Reads über einen publizierten Snapshot, Writes als Queue für den Frame-Tick, `PropActivated`-Signalisierung |
| `src/wm.rs` | Layout-Policies und Output-Layout (Floating, Master/Stack-Tiling, Spatial, primärer Output) |
| `src/backend/` | Plattformseite: DRM/KMS-Outputs (Atomic-Commit-Pfad), libinput, Event-Loop, GPU-Probing, verschachteltes Backend, Nested-Selbsttest-Harness |
| `src/renderer/` | Austauschbare Render-Backends: `vulkan/` (primär), `cpu/` (Fallback) |
| `src/scanout.rs`, `src/backend/direct.rs` | Client-Direct-Scanout-Kandidatur und -Engagement — opportunistisch pro Frame, mit dem Deckkraft-Beweis in `src/compositor/opaque_cover.rs` |
| `src/xwm/` | X-Window-Manager für XWayland: Verbindungs-Handshake, Event-Dispatch, EWMH, Selection-Bridging, X-Socket-Lebenszyklus |
| `src/session.rs` | Seat-/VT-Verwaltung via libseat |
| `src/xcursor.rs`, `src/cursor.rs` | XCursor-Theme-Laden und der Software-Pointer-Cursor |
| `src/config.rs` | Keybinding- und Einstellungs-Parser |
| `src/log.rs` | Persistentes Tracing nach `~/.local/state/odin/` |
| `examples/` | 20 skriptgesteuerte Protokoll-Testclients plus Virtual-Input-Injektionswerkzeuge — die Verifikationsfläche |
| `shaders/` | Shader-Quellen, kompiliert von `build.rs` |

Die Renderer-Wahl läuft pro Output: Vulkan zuerst, CPU, wenn
kein GPU-Pfad existiert.

## Roadmap

Der volle Stand steht in `TODO.md` / `TODO_de.md` — offene
Defekte, ausstehende Verifikationen, die sequenzierte Roadmap.
Die Kurzversion dessen, was noch kommt:

- **Reife des Client-Direct-Scanout** — das Engagement ist
  seit dem Lebensdauer-Rework live (Release-Verankerung pro
  Buffer, Deckkraft-Beweis); was es noch von wlroots-Reife
  trennt, ist das 30-Frame-dmabuf-Feedback-Debounce, das
  Clients in scanout-kompatible Allokationen steuert, statt
  Kandidatur-Brüche Frame für Frame zu entdecken
- Output-Management-Folgepunkte: echtes DRM-Re-Modeset beim
  Apply, Hotplug-Events, Live-Primary-Selection am
  Output-Manager (Adaptive Sync ist bereits probe-getrieben —
  auf amdgpu/i915 Ende-zu-Ende aktiviert, ehrlich verweigert,
  wo dem Treiber die Property fehlt)
- XWayland-XTEST via libei
- ext_transient_seat (braucht den Multi-Seat-Refactor),
  Color-Management/HDR
- OpenGL-ES-Fallback-Backend — kehrt nur zurück, wenn echte
  Vulkan-lose Hardware auftaucht
- Mehrjahres-Validierung — Odin ist durch verschachtelte
  Selbsttests, 20 Protokoll-Testclients und den täglichen
  Einsatz des Autors verifiziert, noch nicht durch Jahre
  davon

## Ziele

- **Vollständig, nicht nur funktionsfähig** — alles, was
  einen Compositor ausmacht, lebt in diesem Baum:
  Protokoll-Handling, Scene-Graph, Renderer, Input, Fokus,
  Fenstermanagement, Workspaces, Multi-Monitor, XWayland.
  Ziel ist volle Feature-Abdeckung, nicht volle Bugfreiheit.
- **Kein geliehener Kern** — kein wlroots, kein Smithay.
  Jedes Frame und jedes Event läuft durch Code, den dieses
  Projekt von Ende zu Ende versteht — genau deshalb werden
  Bugs hier gefixt statt upstream gemeldet.
- **Performance als Feature** — Vulkan-first-Rendering,
  damage-gesteuerte Frame-Scheduling, Release-Verankerung,
  die nie einen Client-Pool verhungern lässt, Zero-Copy-
  Pfade, wo immer die Hardware sie hergibt — und die
  Disziplin, jeden einzelnen hinter eine bewiesene
  Invariante zu stellen: Direct Scanout engagiert nur, wenn
  pixelidentische Ausgabe garantiert ist, nicht wann immer
  es bloß wahrscheinlich aussieht.

## Lizenz

Copyright (C) 2026 Jörg Schröder.

GPL-3.0-or-later — siehe `LICENSE`.
