# TODO — Odin

[English version](TODO.md)

Was noch offen ist. Die Implementierungsgeschichte lebt im
Git-Log — diese Datei führt nur noch anstehende Arbeit: zu
behebende Defekte, gelandete Fixes mit ausstehender
Live-Verifikation und die sequenzierte Roadmap.

## Offene Defekte und Lücken

- **Fensterkontroll-Trefferzonen bei manchen Clients
  versetzt** — bei manchen Anwendungen sitzt die klickbare
  Fläche für Minimieren/Maximieren/Schließen sichtbar neben
  dem gezeichneten Knopf (der Pointer muss neben dem X
  schweben), und Resize-Grip-Zonen fühlen sich über die
  Kanten hinweg asymmetrisch an. Konsistent mit der
  CSD-Margin-Familie: Grips leben in der unsichtbaren
  Buffer-Margin und manche Toolkits nutzen asymmetrische
  Margins — aber ein Koordinaten-Mapping-Fehler im
  Local-Space-Event-Pfad ist nicht ausgeschlossen; braucht
  ein Per-Client-Audit (welches Toolkit, welche Margins),
  bevor man es „erwartbar" nennt. Hinweis: CSD-Schatten-
  Margins selbst sind erwartbares Verhalten, kein Bug —
  dicke Schattenseiten (typisch unten/rechts bei GTK)
  wirken versetzt, während der Hit-Test den ganzen Buffer
  korrekt abdeckt.
- **`wp_cursor_shape` nicht zuverlässig angewendet** — Device
  und `set_shape`-Dispatch existieren, aber Shapes, die
  Clients setzen (z.B. I-Beam über Textfeldern), kommen
  nicht immer auf dem Bildschirm an. Die Kette
  Stored-Shape → gezeigter Cursor (Focus-Gate,
  Hwcursor-Fallback, Shape-Enum-Mapping) braucht ein Audit.
  Diagnose-Logging, das das Caller/Focus-Owner-Paar benennt,
  ist vorhanden.
- **Screen-Capture überspringt lautlos jeden dmabuf-Client** —
  die Ursache von „Browser/Dateimanager fehlen auf
  Screenshots, während GIMP und Terminals sauber capturen".
  `draw_at` braucht `shown_buf.data::<BufInfo>()`, das nur
  auf `wl_shm`-Buffern existiert; `cap_src_rect` löst ein
  dmabuf-Toplevel zu `bw=0` → `stopped` auf. Geschuldete
  Fixes: (a) Toplevel-Capture-Rects aus `pos`+`win_geom`
  auflösen (buffer-Typ-unabhängig), (b) Output-Captures aus
  dem komponierten Frame/Readback bedienen wie dump-frame,
  statt auf CPU neu zu kompositieren — was auch die
  CPU-Kosten unten beseitigt, (c) GPU-Readback pro Toplevel
  für den ext-image-copy-capture-Pfad.
- **Screen-Capture ist CPU-bound** — der Shm-Blit
  kompositiert die volle Szene pro Frame; Per-Toplevel- oder
  Per-Output-Captures multiplizieren diese Kosten
  („Screenshots dauern spürbar"). Captures aus dem gerenderten
  Frame bedienen ist der Fix — derselbe Arbeitspunkt wie (b).
- **Zero-Copy-NV12-Videopräsentation** — offene
  Architektur-Lücke. Auf NVIDIA dekodiert Video auf JEDEM
  Compositor in Software (proprietärer Treiber, kein
  nvidia-vaapi-driver), die hohe CPU während der Wiedergabe
  ist also Plattform-Eigenschaft — aber selbst dekodierte
  Frames laufen derzeit durch den Shm-Pfad statt zero-copy
  zu presentieren.
- **Animierte Hintergrundbilder pausieren nicht unter
  Vollbild-Clients** — Livewall-Animationen laufen hinter
  Vollbild-Spielen weiter und verbrennen GPU/CPU für
  unsichtbare Pixel. Die Settings-Oberfläche für einen
  Fullscreen-Pause-Schalter existiert in ragnar-settings;
  die Erkennungskette braucht ein End-to-End-Audit: der
  Compositor-Fullscreen-Zustand ist pro Toplevel exponiert
  (Foreign-Toplevel-State), aber welche Seite nicht darauf
  reagiert — Shell-Komponente oder Compositor-Signal — ist
  unverifiziert.
- **Performance-Messdurchlauf** — strukturiertes Profiling
  vor jeder weiteren Optimierung: Present-Stats melden
  bereits Frame/Pump/XWM/Drain/Input-Lag-Timings, aber die
  disziplinierte Schleife (unter realer Last messen,
  größten Flaschenhals benennen, beheben, nachmessen) hat
  noch niemand gefahren. Kandidaten für Zahlen:
  Textur-Upload-Pfade, Commit-Dispatch-Kosten,
  Szenen-Assembly.
- **Session-Teardown-Lücke** — dbus-daemon-gespannte Dienste
  leben im Scope der sterbenden Session und entkommen dem
  Target-Lifecycle: Session-Skripte dürfen keine verklemmte
  `closing`-Session zurücklassen (der Ragnar-Teardown-Hang
  ist der beobachtete Fall).
- **Popup-`set_reactive`-Neuauflösung unimplementiert** —
  constraint-angepasste Positioner-Mathematik ist fertig und
  unit-getestet, aber Popups lösen sich nicht neu auf, wenn
  sich ihr Parent bewegt.
- **`eglSetDamageRegion`-Spam — nicht unserer, nicht erneut
  diagnostizieren**: Client-/Treiberseite (egl-wayland2/
  egl-x11 fehlt `EGL_KHR_partial_update`; die Funktion ist
  ein dokumentiertes No-op auf NVIDIA). Festgehalten, damit
  das Log-Rauschen nicht wieder untersucht wird.

## Gelandet, Live-Verifikation ausstehend

- **Sandbox-Grenze für privilegierte Protokolle** — über
  `wp_security_context_v1` getaggte Clients (flatpak und
  künftige Sandbox-Engines) wird die privilegierte
  Protokollfläche jetzt verwehrt, entlang der
  wlroots/sway-Referenzmenge: Bildschirmaufzeichnung
  antwortet `failed`/`stopped`, Zwischenablage-Kontrolle
  bleibt in beide Richtungen stumm, virtuelle Eingabe wird
  verworfen, Layer-Flächen mappen nie, Session-Lock wird
  per `finished` abgelehnt, Input-Method-/Foreign-Toplevel-/
  Workspace-/xdg-output-Feeds starten nie,
  Output-Management scheitert bei apply/test, Gamma
  scheitert, Power-/Input-Inhibit/Keyboard-Inhibit/
  DRM-Lease bleiben inert. Host-Clients — alles auf dem
  Haupt-Socket, Portale eingeschlossen — sind unberührt.
  Das Enforcement arbeitet auf Request-Ebene
  (wayland-server kann Registry-Globals nicht pro Client
  filtern) und ist durch die Policy-Unit-Tests in
  `compositor/sandbox.rs` abgesichert. Offen:
  Live-Verifikation mit einem echten Flatpak — Capture
  muss in der Sandbox scheitern, während der Portal-Pfad
  und jede Host-Shell-Komponente weiter funktionieren.
- **Video-Freeze / Firefox-Pacing** — Subsurface-Frame-
  Callbacks werden rekursiv bei Present gedrained; der
  Nested-Repro (Subvideo-Batterie) beweist den
  Pacing-Gleichschritt. Offen: Real-Session-Soak mit echtem
  Firefox-Video.
- **SSD-Grips + Hover-Cursor** — Grip-Band um die ganze
  dekorierte Ausdehnung, thematische Hover-Cursor pro Zone.
  Offen: Band-Gefühl an Bildschirmkanten, Band-Priorität
  überlappender Frames, Theme-Namens-Abdeckung über
  Cursor-Themes.
- **Minimierte Fenster restaurieren** — alle Restore-Pfade
  räumen das Minimized-Flag. Offen: Minimieren per Taskbar +
  Tastatur, Restore per Klick, `_NET_ACTIVE_WINDOW` und
  `wmctrl -b remove,hidden`.
- **Layer-Commit-Flut-Backpressure** — Clients, die über die
  skalierte Decke hinaus fluten, werden nach drei Strikes
  getrennt. Offener Repro: ragnar-taskbar in einer blanken
  Session, Taskmenüs hämmern — die Session muss überleben,
  der Flut-Client muss im Log auftauchen.
- **Fullscreen-Animations-Flicker** — Parity-Retirement
  wählt jetzt max cover_seq. Offen: Real-Session-Soak
  (Vollbild-Video); falls es weiter flickert,
  Frame-Dump/Parity-Trace.
- **Activation-Environment-Guard** — parallele Instanzen
  vergiften die Session-Umgebung nicht mehr. Offen: beim
  nächsten Relog verifizieren, dass Aktivierung läuft und
  keine Guard-Regression zeigt.
- **Scanout-Reengagement** — opportunistisches Direct
  Scanout mit Deckkraft-Beweis gelandet 2026-12-12/13.
  Offen: Vollbild-dmabuf-Clients (Spiele) soaken —
  Engagement muss unsichtbar sein, wenn korrekt, Compositing
  muss bei Kandidatur-Verlust sofort zurückkehren, niemals
  schwarzer Output.
- **Keyboard-Rework** — NumLock/AltGr/CapsLock/Repeat/LEDs
  unit-gepinnt gegen die echte Keymap. Offen: Live-Durchlauf
  auf dem deutschen Layout — @ € {[]} \ ~, Keypad-Ziffern
  unter NumLock, Lock-LEDs auf der physischen Tastatur.
- **Spatial Phase 1 (Stadt-Ehrlichkeit) + Phase 4
  (Fenster-Türme)** — nested-verifiziert. Offen: Live-
  Verifikation in einer echten Spatial-Session; klickbares
  Schließen am Turm und der automatische Flug-Lebenszyklus
  fehlen noch innerhalb von Phase 4.

## Strukturelle Schuld

- **`pointer.rs` und `render.rs` überschreiten die
  400-Zeilen-Regel** — Hit-Testing/Szenen-Assembly
  abspalten (Bestand).

## Roadmap — labwc auf dem Desktop ablösen

Der Reihe nach; alles Obige bleibt wahr.

- [ ] **Daily-UX-Blocker zuerst** — die offenen Defekte oben:
      Cursor-Shape-Audit, Hit-Zonen-Audit, Capture-Pfad.
- [ ] **Settings-Oberflächen-Tiefe** — das Ragnar-Settings-
      Compositor-Panel fährt die volle Options-Tiefe
      (Per-Output-Layout-Policy, Bindings, Input-Feel,
      Renderer-Flags) über das Config-Verzeichnis; der
      Inotify-Reload ist der Apply-Kanal.
- [ ] **Confirm-and-Revert für riskante Änderungen** —
      Modeset-/Output-Änderungen bekommen ein
      watchdog-geschütztes provisorisches Apply; kein
      Confirm innerhalb von N Sekunden stellt den letzten
      funktionierenden Zustand wieder her (das
      Display-Settings-Muster, eine Schicht tiefer);
      Settings halten einen Last-Known-Good-Snapshot.
- [ ] **Output-Management-Rest** — Re-Modeset und Hotplug
      gelandet; noch offen: Live-Primary-Auswahl am
      Output-Manager.
- [ ] **Parallel-Run-Soak** — Odin als LightDM-Session-
      Eintrag neben labwc auf der Produktivmaschine; die
      Known-Issues-Liste muss über reale tägliche Nutzung
      schrumpfen, nicht wachsen.
- [ ] **Nicht-NVIDIA-GPU-Validierung** (RADV/ANV, NVK auf
      dem Liera-Kernel), bevor der Switch zu Benutzern geht.
- [ ] **ISO-Switch** — Odin als Default-Compositor auf dem
      Live-Image, labwc als Fallback-Session behalten.

## Offene Protokoll- und Renderer-Arbeit

- XWayland XTEST via libei
- `ext_transient_seat_v1` — braucht den Multi-Seat-Refactor
  (wl_seat-Ressourcen tragen heute keine Seat-Identität)
- `wp_color_manager_v1` / HDR — Roadmap-Tier
- Scanout-Reife: das 30-Frame-dmabuf-Feedback-Debounce, das
  Clients in scanout-kompatible Allokationen steuert
- `linux-dmabuf` Multi-Plane-Formate
- OpenGL-ES-Fallback-Backend — nur falls echte
  No-Vulkan-Hardware auftaucht (die Kaskade ist Vulkan → CPU
  aus ehrlicher Entscheidung; ein untestbarer Renderer ist
  schlechter als keiner)

## Vision — Odin City: die verbleibenden Phasen

Die besiegelten Gesetze (beide 2026-12-09): das
Welt-Domänen-Gesetz — die Stadt ist ihre eigene Welt, die
Domäne eines Fensters wird einmal bei Map-Zeit entschieden,
nichts kreuzt oder spiegelt in keine Richtung, Bürger einer
entschwundenen Stadt warten unsichtbar und werden niemals
zu flachen Fenstern konvertiert; das Turm-Gesetz — DER TURM
IST DAS PROGRAMM: vier Außenwände tragen den Inhalt
aufrecht und ungespiegelt von jeder Seite, die Geburt
konfiguriert die Turm-Proportionen, ein Dach ist ein Dach.
Chrome (Panels, Lock-Screen, Drag-Icons) gehört keiner Welt;
wenn jeder Monitor spatial ist, komponieren sie EINE
geteilte Stadt. Eingabe-Gesetz: Rechts-Drag auf leerem Raum
swipe-fliegt, Rechtsklick auf einem Gebäude besitzt die
Stadt-Aktionen, das Desktop-Kontextmenü existiert nicht in
der Stadt. Gestaltung läuft über den Spatial-Parameter-Baum
auf D-Bus; der Kanal ändert sich nie, nur das Gesicht.

Noch vorne liegende Phasen:

2. [ ] Text-Infrastruktur — Rasterisierung, Glyph-Atlas,
       erste echte Labels (Turm-Namen als Prüfstein)
3. [ ] Die Fassade — typ-gefärbter Verzeichnis-Inhalt auf
       Türmen, gestuftes Laden, ehrliche Riesen-Verzeichnis-
       Darstellung
5. [ ] Expansion — Vertiefung in Verzeichnisse mit
       Kamera-Führung (das Herz der Vision)
6. [ ] Kleine Häuser — Nutzungszählung, Anpinnen, Entfernen

(Phasen 1 und 4 sind gelandet und stehen in der
Verifikations-Liste oben.)
