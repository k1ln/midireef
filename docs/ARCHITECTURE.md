# MidiReef — Architektur & Konzept

> Touch-only MIDI-Automations-Software im Unterwasser-Look.
> Läuft im Kiosk-Modus auf einem Raspberry Pi 5 mit Touchdisplay.

---

## 1. Grundprinzip: strikte Trennung UI ↔ MIDI-Server

```
┌─────────────────────────────────────────┐        ┌──────────────────────────────────────┐
│  UI  (Browser, Fullscreen Kiosk)         │        │  MIDI-Server  (Rust, Headless)       │
│                                          │        │                                      │
│  • React-Frontend (alle Screens/Touch)   │  WS    │  • Zentrale MIDI-Clock (24 PPQN)     │
│  • PixiJS nur im Hintergrund (§6)        │◄──────►│  • midir + OS-Timestamp-Scheduler    │
│  • Touch-only + Touch-Keyboard           │  JSON  │  • MIDI I/O (Out/In, CC, Notes, PC)  │
│  • Kein Timing, kein MIDI                │        │  • Projekt-Persistenz (JSON-Dateien) │
│  • Nur Darstellung + Bedien-Events       │        │  • MIDI-Learn                        │
└─────────────────────────────────────────┘        └──────────────────────────────────────┘
```

- **Die UI ist „dumm".** Sie sendet Absichten (`play`, `triggerBlock`, `setControlValue`) und rendert den vom Server gepushten Zustand. Kein Timing-Code im Browser.
- **Der Server ist die einzige Zeitquelle.** Er hält Transport, Clock, Scheduling und alle MIDI-Ausgabe.
- **Kommunikation:** WebSocket, JSON-Nachrichten. UI → Server = Commands; Server → UI = State-Patches + hochfrequente Transport-Ticks (gethrottelt auf ~30–60 Hz fürs Rendering, **nicht** die echte Clock).
- **Rendering-Split innerhalb der UI** (siehe §6 für Details): der Browser-Prozess trägt zwei übereinanderliegende Ebenen — `#pixi-bg` (Canvas, `pointer-events: none`) rendert ausschließlich die Unterwasser-Hintergrundszene; `#react-root` (DOM, darüber) ist das komplette interaktive Frontend (Transport, Dashboard, Sequencer Overview, Baustein-Detail/-Bibliothek, Lane-Controls, Touch-Keyboard). Beide Ebenen teilen sich `state.ts`'s `Store` und `net.ts`'s `Net` (framework-agnostische Pub-Sub-Klassen, unverändert) — React hängt sich per `useSyncExternalStore`-Hook daran (`ui/src/app/store.ts`).

---

## 2. Technologie-Entscheidungen

| Bereich        | Wahl                              | Begründung |
|----------------|-----------------------------------|------------|
| Server         | **Rust**                          | Was moderne Open-Source-MIDI-Tools nutzen; kein GC, deterministisches Timing. |
| MIDI-Lib       | **`midir`** (I/O) + **`midly`** (Parsing) | Cross-platform: CoreMIDI (Mac Dev) / ALSA (Pi Deploy), aktiv gepflegt. |
| Timing         | **OS-Timestamping + Look-Ahead**  | ALSA-seq / CoreMIDI dispatchen zeitgestempelt im Kernel → Sub-ms, GC-unabhängig. |
| Web/WS-Layer   | `axum` + `tokio-tungstenite`      | Async WebSocket-Server in Rust, leichtgewichtig. |
| Serialisierung | `serde` / `serde_json`            | Rust-Typen spiegeln [`shared/model.ts`](../shared/model.ts) 1:1. |
| UI-Rendering   | **React (Frontend) + PixiJS (Hintergrund)** | React: native DOM-Layout/Scroll/Events statt Pixi-Hitboxen und Hand-Pixel-Layout für jeden Screen. PixiJS bleibt exklusiv für die WebGL-Partikelszene (§6) — dort lohnt sich das GPU-Rendering wirklich, für Buttons/Listen/Popups nicht. |
| Persistenz     | **JSON-Dateien**                  | Einfach kopierbar (Projekte duplizieren), versionierbar, kein DB-Setup. |

> **Sprach-Trennung ist sauber:** UI ist ein eigener Browser-Prozess (PixiJS/JS), Server ist Rust.
> Beide teilen nur das JSON-Datenmodell über WebSocket — die Rust-Komplexität bleibt im Server.
> Das Datenmodell in [`shared/model.ts`](../shared/model.ts) wird serverseitig via `serde`-Structs gespiegelt.

---

## 3. Timing-Modell (das Herzstück)

- **Auflösung intern:** hoch (z.B. 960 PPQN) für exakte Note-/CC-Platzierung.
- **MIDI-Clock nach außen:** genau **24 PPQN** (Standard), plus `Start` / `Stop` / `Continue` und `Song Position Pointer`.
- **OS-Timestamping (primär):** Events werden **mit absolutem Zeitstempel** an ALSA-seq (Pi) bzw. CoreMIDI (Mac) übergeben. Der Kernel/Treiber dispatcht sie präzise — unabhängig vom App-Scheduling. Das ist der Profi-Ansatz für Sub-ms-Genauigkeit.
- **Look-Ahead-Loop (Rust/`tokio`, füllt den Timestamp-Puffer):**
  1. Loop läuft eng (z.B. alle ~5 ms) auf einem dedizierten Thread.
  2. Engine berechnet alle Events im Fenster `[jetzt, jetzt + 25 ms]`.
  3. Events werden **zeitgestempelt** in die OS-MIDI-Queue geschrieben.
  4. Da Rust keinen GC hat und das OS das finale Dispatch übernimmt, gibt es kein hörbares Eiern.

```
BPM ──► Ticks/Sekunde ──► Look-Ahead-Fenster ──► OS-MIDI-Queue (Timestamp) ──► Hardware
                     └──► UI-Transport-Push (gethrottelt, nur Anzeige)
```

---

## 4. Sequencer-Konzept

```
Projekt
 └─ Device (z.B. "TR-8S")
     ├─ Baustein-Bibliothek  (schwebende Tabelle, 1-1 … 9-9 pro Typ)
     │    ├─ Melodie-Bausteine
     │    ├─ Beat-Bausteine
     │    ├─ CC-Automation-Bausteine
     │    └─ Pattern-Shift-Bausteine
     └─ Lanes (mehrere, an/aus, ein/ausblendbar)
          └─ Slots  → Referenz auf Baustein  + Platzierungs-Overrides
                       (Transpose, Speed, Loop, Trigger-Quantisierung)
```

- **Baustein** = 1+ Takte, läuft bis fertig. Wird ausgelöst per Touch — sofort oder quantisiert zum nächsten Taktanfang.
- **Benennung:** Lanes sind frei benennbar (Touch-Keyboard). Bausteine sind ebenfalls benennbar, aber **max. 6 Zeichen** (kurz & touch-freundlich, `BLOCK_NAME_MAX_LENGTH`).
- **Lane-Abspielmodi:** `sequential` (hintereinander), `random` (zufällig aus den Slots **dieser** Lane), `manual` (nur per Touch).
- **Parallele Lanes:** Mehrere aktive Lanes eines Devices klingen **gleichzeitig** (polyphon pro Device).
- **Referenz + Overrides:** Ein Lane-Slot referenziert den Bibliotheks-Baustein; Änderungen am Original wirken überall. Transpose/Speed/Loop sind Overrides **pro Platzierung**.
- **Skalen-Quantisierung:** Beim Transponieren können Noten optional in eine wählbare Tonleiter gezwungen werden (keine „falschen" Töne). Projekt-Default + optional pro Baustein.
- **In der Lane-Ansicht:** nur Schnellbedienung (Trigger, Transpose, Speed, Mute) — **keine** Noten-Bearbeitung. Noten editiert man im Baustein-Detail.

---

## 4a. Lane-Management

Lanes werden **pro Device frei angelegt** und verwaltet. **Jede Lane ist rein auf genau einen Baustein-Typ festgelegt** — man legt beim Anlegen den Typ fest, und die Lane hostet nur Bausteine dieses Typs. Der Typ bestimmt zugleich, welche **Schnell-Controls** man in ihr anlegen kann.

### Lane-Typ & seine Schnell-Controls

| Lane-Typ | hostet Bausteine | anlegbare Lane-Controls |
|----------|------------------|--------------------------|
| **melody** | nur Melodie | **Noten/Frequenz-Controls** (feste Töne live auslösen), Slot-Trigger, Transpose/Speed |
| **chord** | nur Chord | Noten/Frequenz-Controls, Slot-Trigger |
| **arp** | nur Arp | Noten/Frequenz-Controls, Slot-Trigger |
| **beat** | nur Beat | **Drum-Buttons** (Drum-Note feuern) & **Mute-Buttons** pro Beat-Line |
| **cc** | nur CC-Automation | **Macro-Knobs** (CC live steuern) |
| **programChange** | nur ProgramChange | **MIDI-Signal-Buttons** (PC/Bank senden) |
| **patternShift** | nur PatternShift | **MIDI-Signal-Buttons** (Pattern-Wechsel Aira via PC/CC) |

> Reine Typ-Lanes halten die Bedienung einfach und eindeutig: eine Bassline-Lane, eine Drum-Lane, eine Filter-CC-Lane usw. Man kann pro Device beliebig viele Lanes je Typ anlegen.

### Control-Auslöse-Verhalten
- **momentary** — gedrückt halten: Note-On bei Touch-Down, Note-Off bei Touch-Up.
- **toggle** — an/aus umschalten (bleibt).
- **oneShot** — einmaliger Impuls (z.B. Program-Change senden).

### Verwaltungs-Operationen (alle touch-freundlich)
- **Lane anlegen** (neue Lane mit Rolle wählen), **duplizieren**, **löschen**, **umbenennen** (Touch-Keyboard).
- **Reihenfolge** per Drag ändern; **Farbe** setzen (Codierung im UI).
- **Status pro Lane:** `enabled` (läuft mit), `muted` (stumm, läuft weiter), `solo` (nur Solo-Lanes klingen), `visible` (ein/ausblenden), `collapsed` (Zeile einklappen), `height` (Touch-Größe).
- **Channel-Override** pro Lane (sonst Device-Channel).
- **Controls verwalten:** hinzufügen, bearbeiten, entfernen, per Drag umsortieren; live drücken/loslassen/Wert setzen.

### Beispiel-Layouts
```
Device "TR-8S"
 ├─ Lane "Kick+Snare"   [beat]   → Buttons: [Kick] [Snare] [Clap]  | Mutes: [BD][SD][CH][OH]
 ├─ Lane "Bassline"     [melody] → Noten:  [C1] [G1] [Eb2] [Bb1]   | Slots: [1-1][1-2]
 ├─ Lane "Filter"       [cc]     → Macro:  (Cutoff) (Reso)          | Slots: LFO-Baustein
 └─ Lane "Patterns"     [patternShift] → Signale: [Ptn A] [Ptn B] [Var]
```

Das Datenmodell dazu: `LaneRole` (= `BlockType`, reine Typ-Lanes), `LaneControl` (`NoteControl` / `DrumButtonControl` / `MidiSignalControl` / `MacroKnobControl` / `SlotTriggerControl`) und die `lane.*` / `laneControl.*` Commands in [`shared/model.ts`](../shared/model.ts).

---

## 4b. Controller live auf Synths spielen

Ein angeschlossener Controller soll ohne Umstecken erst den einen, dann den
anderen Synth spielen. Der schnelle Weg dafür sind die **Dashboard „Keys
links"** (§5.2): eine Kachel = ein MIDI-Eingang → ein Ziel-Device, per Tipp
an/aus und per Tipp umgehängt; mehrere dürfen gleichzeitig „LIVE" sein
(ein Controller → mehrere Synths).

- **`KeyLink`** (`shared/model.ts`, `model::KeyLink`) — `{ port, deviceId, enabled, channel?, transpose?, x, y }`.
- **`AppState::forward_key_links`** (`state.rs`) — hängt sich wie `forward_via_routing` in den MIDI-In-Thread (`main.rs`), toleranter Portvergleich (`midi::same_port`), leitet nur Spiel-Nachrichten (Note/PB/AT/CC) weiter.
- UI-Feedback: `keyLink.activity` lässt die Kachel kurz aufblitzen.

### 4b-2. Step-Sequencer („ST", Top-Bar neben SQ/DB)

Korg-SQ-1-artiger Pattern-Spieler mit langen Linien (1–64 Steps, in Seiten zu
16). Pro Step: Pitch/Wert-Knob, Gate, Velocity, Mod + An/Aus. **Mehrere
Sequencer laufen gleichzeitig**, jeder mit eigener Zielliste:

- **Dashboard-Control**: Note-Taster spielen die Step-Tonhöhe (Port/Kanal des
  Controls, mit Velocity + Gate), CC-Controls bekommen den Step-Wert als
  CC-Wert (inkl. Fan-out/Range), Program-Change-Controls wählen das Programm.
- **Device direkt**: Noten oder ein CV-artiger CC-Strom (Pitch → CC 0–127).
- **Sync** (Standard) folgt Play/Stop und liegt auf dem globalen Pulsraster;
  **Free** läuft unabhängig vom Transport (eigener Pulszähler im selben BPM).

Code: `server/src/stepseq.rs` (Modell + `StepSeqs`-Läufer, gehört der `Engine`,
tickt in `on_pulse` bzw. `on_preview_pulse`), `stepSeq.*`-Commands in `ws.rs`
(eigener schlanker Weg: ein `stepSeq.state`-Event pro Änderung statt
Projekt-Snapshot, Abgleich der Engine über `seq_generation`, entprelltes
Speichern), UI in `ui/src/app/stepseq/`. `running` wird beim Laden immer auf
false gesetzt (`migrate_project`).

Darunter liegt weiterhin das **Routing-Hub-Backend** (`RoutingHub` /
`MidiInputSource` / `MidiRoute`, `routing.*`-Commands, `forward_via_routing`)
für gefiltertes/remapptes Routing — aktuell **ohne eigene UI** (der frühere
„RT"-Screen samt Routing-Scenes wurde am 2026-09-06 entfernt, s. §4c) und
wartet auf einen neuen Aufsatz.

```
MiniLab ─┬─► D mini   (KeyLink, LIVE)
         └─► J-6      (KeyLink, per Tipp dazu-/weggeschaltet)
```

---

## 4c. Profi-Sequencing & MIDI-Tiefe

- **Per-Step (`StepMod`):** Probability, **Trig-Conditions** (`1:4`, first/notFirst), **Ratchets/Rolls**, **Micro-Timing** — auf Melodie-/Beat-/Chord-Events.
- **Euclidean-Generator** (`EuclidConfig`) pro Beat-Line; **Choke-Groups** (HiHat-Logik).
- **Swing & Humanize pro Lane** (Timing/Velocity), zusätzlich zum Projekt-Swing. Dazu **Pink-Noise-Startzeit** (`Lane.pinkTiming`): jeder Step beginnt leicht vor/nach/auf dem Raster, die Abweichung folgt 1/f-Rauschen (Voss-McCartney, `PinkNoise` in `engine.rs`) statt weißem Zufall.
- **MIDI-Input-Recording** (`RecordSettings`): Performance in Bausteine aufnehmen, mit Quantize/Overdub/Count-in.
- **Clock-Source** (`ClockSource`): intern **senden**, zu externer MIDI-Clock **syncen**, oder **Ableton Link** (Netzwerk).
- **Volle MIDI-Palette** (`MidiMessageKind`): Note, CC, PC, Pitch-Bend, Channel-/Poly-Aftertouch, **NRPN/RPN**, **SysEx**.
- **Device-Profile** (`DeviceProfile`): benannte CC/PC/NRPN-Maps (z.B. „TR-8S" → „Cutoff" statt „CC 74") — großer Touch-Usability-Gewinn.
- **Panic** (All-Notes-Off), **Undo/Redo**, **Copy/Paste** (Blocks/Lanes), **Control-Snapshots**, **Per-Device-Latenz-Offset**, **CC-Slew/Kurven**, **MPE** (optional).

> **Entfernt am 2026-09-06** (kommt später sauber zurück): **Scenes**,
> **Song/Arrangement-Mode**, **Mod-Matrix** und die **Fill**-Performance-Taste
> samt Trig-Conditions `fill`/`notFill`. Details in [`docs/TODO.md`](./TODO.md).

---

## 5. Bildschirme (Touch-Navigation)

1. **Transport-Leiste (immer oben):** Play/Stop, BPM, Clock-Status, Projekt-Name.
2. **Startbildschirm / Live-Control (Dashboard):** Alle MIDI-Knobs/Buttons/Fader live bedienbar.
   - **Kurzer Tipp auf freie Fläche** → seitliches **„Add"-Menü**: *Center view*,
     *＋ Lane switch*, *＋ Tempo knob*, *＋ Keys link*. Verschwindet wieder beim
     nächsten Tipp, sobald ein anderes Menü aufgeht oder MIDI-Learn startet.
   - **Long-Press auf freie Fläche** → MIDI-Learn startet → eingehende MIDI-Nachricht drücken → Zuordnung → mit **Touch-Keyboard** benennen.
   - Controls per Drag (im „Move"-Modus) auf einen **individuellen Screen** verschiebbar.
   - **„Keys link"**: eine Kachel, die die Tasten eines angeschlossenen
     Controllers live an einen Ziel-Synth schickt — Tipp = Menü
     (Ziel/Kanal/Transpose), „LIVE"-Pille = an/aus, Ziehen = positionieren,
     mehrere gleichzeitig „LIVE" möglich (`KeyLink`, `AppState::forward_key_links`).
3. **Sequencer Overview:** Tabelle aller Devices/Lanes/Bausteine.
4. **Device-Ansicht:** Lanes an/aus, ein-/ausblenden; Baustein-Bibliothek.
5. **Baustein-Detail:** Noten/Beats/CC-Kurven editieren (Melodie, Beat-Lines mit Mute, CC-Layer wie LFO), inkl. Per-Step Probability/Conditions/Ratchets.
6. **Projekt-Verwaltung:** anlegen, kopieren, wechseln.

> Die früheren Screens **Scenes & Song**, **Routing-Hub** und **Mod-Matrix**
> sind aus der UI entfernt (s. §4c). Das Routing-Hub-**Backend** bleibt
> bestehen und wird von den Dashboard-„Keys links" mitgenutzt.

Navigation: Overview → Device → Lane → Baustein (immer tiefer, immer touch-freundlich, große Flächen).

---

## 6. Unterwasser-Look (PixiJS-Hintergrund + React-Frontend)

- **Layering:** `index.html` mountet zwei volle Viewport-Ebenen — `#pixi-bg` (Canvas, `pointer-events: none`, z-index 0) und `#react-root` (DOM, z-index 1, darüber). `ui/src/main.tsx` startet beide: `mountBackground()` (`ui/src/background.ts`) für die Pixi-Seite, `createRoot(...).render(<App />)` (`ui/src/app/App.tsx`) für React.
- **Pixi-Hintergrund** (`ui/src/scene/underwater.ts`, unverändert seit vor dem React-Umbau): Farbverlauf Tiefsee → hellere Oberfläche, Kaustik-Lichtbänder, **Seifenblasen** (aufsteigend), **Plankton**, **Algen** (wiegend, von Krabben/Schnecken abgefressen), **Fische/Haie/Schildkröten/Quallen**. Braucht kein eigenes Interaktionssystem — nichts darin ist tappable.
- **Touch-Ripple** (`ui/src/ui/ripple.ts`): ein `window`-`pointerdown`-Listener prüft `getComputedStyle(target).cursor === "pointer"` auf dem tatsächlich getroffenen DOM-Element (egal ob React-Button, -Tile, -Keyboard-Taste, …) und hängt einen Wassertropfen (weicher Kern + aufblühender Ring) in `.ripple-layer` — ein eigener `<body>`-Layer mit `pointer-events: none` ÜBER beiden Ebenen. Bewusst DOM statt Pixi: in der Hintergrund-Ebene lag der Tropfen hinter jeder deckenden Fläche (Knöpfe, Raster-Zellen, Popups) und war bei Hintergrund-Preset „off" gar nicht zu sehen. Animiert werden nur `transform`/`opacity` (Compositor-only), deshalb läuft er auch bei `data-motion="off"` weiter — der Schalter zielt auf die Dauer-Animationen, nicht auf Bedien-Rückmeldung.
- **React-Frontend** (`ui/src/app/`): jeder Screen ist eine eigene Komponente (`Transport`, `Dashboard`, `overview/Overview`, `BlockDetail`, `BlockLibrary`, `LaneControls`, `TouchKeyboard`, `NotePicker`), Layout per Flexbox/Grid/`overflow: auto` statt Hand-Pixel-Positionierung; `theme.css` spiegelt `theme.ts`'s Palette als CSS-Variablen.
- Performance: die Partikelszene bleibt WebGL/Pixi (Ziel 60 FPS auf dem Pi 5, Fallback-Qualitätsstufe); das Frontend ist normales DOM-Rendering.

---

## 7. Deployment

- **Dev:** macOS (CoreMIDI). Server + UI lokal, Browser im Fenster.
- **Deploy:** Raspberry Pi 5, Chromium im Kiosk-Modus (`--kiosk`), Server als `systemd`-Service, MIDI über ALSA.
- Ein virtuelles Touch-Keyboard wird in der UI implementiert (nicht das OS-Keyboard), damit alles im Look bleibt.
- **Ein Dienst, ein Port:** der Rust-Server liefert unter demselben Port (80) sowohl `/ws` als auch das gebaute UI aus (`MIDIREEF_UI_DIR`, Default `./ui`) — kein nginx, kein zweiter Dienst, der Kiosk zeigt schlicht `http://localhost`.
- **Selbst-Reload nach Deploy:** der Server schickt beim Verbinden `server.hello` mit der Build-Kennung aus `<ui-dir>/.build-id`. Weil `net.ts` nach einem Dienst-Neustart ohnehin reconnected, erkennt die UI eine geänderte Kennung und lädt sich selbst neu — auf einem Kiosk ohne Tastatur die einzige Möglichkeit, an eine neue Version zu kommen. Chromium muss dafür nicht neu starten.
- **WLAN-Access-Point:** Einstellungen → „Wi-Fi access point" lässt den Pi sein eigenes WLAN aufspannen (Name + Passwort in der UI, App selbst ohne Passwort). Der Server hält den Soll-Zustand in `data/network.json` (`net_ap.rs`), die Commands `network.getState` / `network.setAp` und das Event `network.state`. Geschaltet wird über das Einzige, das der Dienst als root darf: `deploy/bin/midireef-net` (locked-down, per `/etc/sudoers.d/midireef-net`), das eine AP-Verbindung `midireef-ap` in NetworkManager schreibt — `802-11-wireless.mode ap`, `ipv4.method shared` (DHCP + NAT + dnsmasq gratis). Clients landen in `10.42.0.0/24`, der Pi ist `10.42.0.1`, die UI also unter `http://10.42.0.1`. Der Pi hat **ein** WLAN-Radio: AP an ⇒ kein WLAN-Uplink mehr (Ethernet-Uplink bleibt und wird an die Clients weitergereicht). Beim Serverstart re-appliziert `main.rs` den gespeicherten Zustand, damit der AP Reboots übersteht.
- **Werkzeuge:** Ersteinrichtung und beide Deploy-Wege (schneller Watch-Loop vs. Release aus Git) stehen in [`deploy/README.md`](../deploy/README.md); Einstieg über das `Makefile` im Repo-Wurzelverzeichnis.

---

## 8. WebSocket-Protokoll (Übersicht)

**UI → Server (Commands):**
`transport.play/stop/setBpm/tapTempo/panic/setClockSource/setMetronome`,
`record.arm/start/stop/setSettings`,
`edit.undo/redo`, `block.copy/paste`, `lane.copy/paste`,
`lane.*` (create/duplicate/delete/rename/reorder/setRole/setColor/setChannel/setEnabled/setVisible/setMuted/setSolo/setCollapsed/setHeight/setPlayMode/setTriggerQuantize/setSwing/setHumanize/setPinkTiming),
`laneControl.*` (add/update/remove/reorder/press/release/setValue), `laneSlot.*`,
`block.*` (trigger/rename/setTranspose/setSpeed/setLoop/setStepMod), `beat.setLineMuted/setEuclid`,
`routing.*` (addSource/updateSource/removeSource/addRoute/updateRoute/removeRoute/setRouteEnabled — Backend-only, keine UI),
`keyLink.*` (add/update/setEnabled/setDevice/move/remove — Dashboard „Keys links"),
`device.setProfile/setLatency`, `profile.*`, `snapshot.save/recall/delete`,
`control.setValue/startLearn/assignName`, `project.create/copy/load/save`.

> Entfernt am 2026-09-06: `scene.*`, `song.*`, `mod.*`, `transport.setFill`
> und `routing.activateScene/saveScene/deleteScene` (s. §4c).

**Server → UI (Events):**
`state.snapshot` (voller Zustand beim Verbinden),
`state.patch` (Teil-Updates),
`transport.tick` (Position, gethrottelt fürs Rendering),
`learn.captured` (eingehende MIDI-Nachricht beim Lernen),
`record.captured` (Aufnahme in Baustein geschrieben),
`routing.activity` / `keyLink.activity` (Route bzw. Keys-Link hat Daten durchgeleitet — UI-Feedback),
`midi.ports` (verfügbare Ein-/Ausgänge).

Das konkrete, typisierte Datenmodell liegt in [`shared/model.ts`](../shared/model.ts).
