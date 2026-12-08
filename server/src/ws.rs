//! WebSocket-Endpunkt: empfängt Commands (UI → Server) und pusht Events
//! (Server → UI). Command-Dispatch fürs Grundgerüst: Transport + Projekt.

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::IntoResponse;
use futures_util::{SinkExt, StreamExt};

use crate::audio;
use crate::clock::ClockCommand;
use crate::display;
use crate::github;
use crate::midi;
use crate::midifile;
use crate::td3;
use crate::model::{ClockSource, Device, Lane, Project};
use crate::net_ap;
use crate::state::AppState;

/// Port, auf dem der Server lauscht — gleiche Ableitung wie in `main.rs`. Geht
/// nur in die `network.state`-Anzeige ein (die Beitritts-URL des AP).
fn server_port() -> u16 {
    std::env::var("MIDIREEF_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8787)
}

/// Ermittelt den Ist-Zustand des WLAN-AP (blockierend: `sudo`/`nmcli`) und
/// broadcastet `network.state` an alle Clients. Läuft in einem Task, damit der
/// Command-Loop nicht wartet.
fn broadcast_network_state(state: &AppState) {
    let cfg = state.network.lock().unwrap().clone();
    let events = state.events.clone();
    let port = server_port();
    tokio::spawn(async move {
        let active = if net_ap::supported() {
            tokio::task::spawn_blocking(net_ap::status)
                .await
                .map(|(a, _)| a)
                .unwrap_or(false)
        } else {
            false
        };
        let _ = events.send(net_ap::state_event(&cfg, port, active));
    });
}

/// Broadcastet `display.state` an alle Clients. Anders als beim WLAN-AP gibt
/// es keinen separaten Ist-Zustand zu erfragen — `apply()` meldet Erfolg/
/// Misserfolg schon synchron zurück —, daher reicht ein direkter Send.
fn broadcast_display_state(state: &AppState) {
    let cfg = *state.display.lock().unwrap();
    let _ = state.events.send(display::state_event(&cfg));
}

/// Baut `audio.state` aus dem aktuellen `AppState` — Ein-/Ausgangsliste,
/// gewählte Geräte, laufende Aufnahme/Wiedergabe (falls eine), gespeicherte
/// Aufnahmen.
fn audio_state_event(state: &AppState) -> serde_json::Value {
    let cfg = state.audio.lock().unwrap().clone();
    let active = state.audio_recording.lock().unwrap();
    let playing = state.audio_playback.lock().unwrap();
    audio::state_event(&cfg, active.as_ref(), playing.as_ref(), &state.data_dir)
}

fn broadcast_audio_state(state: &AppState) {
    let _ = state.events.send(audio_state_event(state));
}

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

/// Kennung des ausgelieferten UI-Builds. Das Deploy-Skript schreibt
/// `<ui-dir>/.build-id` (Git-SHA + Zeitstempel); fehlt die Datei — etwa im
/// Vite-Dev-Betrieb, wo HMR das Nachladen übernimmt — bleibt die Kennung
/// konstant und es wird nie neu geladen.
fn ui_build_id() -> String {
    let dir = std::env::var("MIDIREEF_UI_DIR").unwrap_or_else(|_| "./ui".into());
    std::fs::read_to_string(std::path::Path::new(&dir).join(".build-id"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "dev".into())
}

async fn handle_socket(socket: WebSocket, state: AppState) {
    let (mut sender, mut receiver) = socket.split();
    let mut rx = state.events.subscribe();

    // Beim Verbinden zuerst die Build-Kennung: der Client vergleicht sie mit
    // der, die beim Laden der Seite galt, und lädt sich bei Abweichung neu.
    // Da `net.ts` nach einem Server-Neustart automatisch reconnected, reicht
    // ein Deploy + Dienst-Neustart, damit der Kiosk-Browser die neue UI holt —
    // ohne Chromium neu zu starten.
    let hello = serde_json::json!({ "t": "server.hello", "uiBuild": ui_build_id() });
    let _ = sender.send(Message::Text(hello.to_string())).await;

    // Beim Verbinden: verfügbare MIDI-Ports + voller Zustand.
    let (outputs, inputs) = midi::list_ports();
    let ports = serde_json::json!({ "t": "midi.ports", "outputs": outputs, "inputs": inputs });
    let _ = sender.send(Message::Text(ports.to_string())).await;
    let _ = sender
        .send(Message::Text(state.snapshot_event().to_string()))
        .await;
    let list = serde_json::json!({
        "t": "project.list",
        "projects": state.list_projects(),
        "currentId": state.project.lock().unwrap().id.clone(),
    });
    let _ = sender.send(Message::Text(list.to_string())).await;

    // WLAN-Access-Point-Zustand — wie midi.ports nur an diesen Client. Der
    // Ist-Zustand (`active`) kommt blockierend vom Helfer, daher spawn_blocking.
    {
        let cfg = state.network.lock().unwrap().clone();
        let active = if net_ap::supported() {
            tokio::task::spawn_blocking(net_ap::status)
                .await
                .map(|(a, _)| a)
                .unwrap_or(false)
        } else {
            false
        };
        let evt = net_ap::state_event(&cfg, server_port(), active);
        let _ = sender.send(Message::Text(evt.to_string())).await;
    }

    // Display-Drehungs-Zustand — wie network.state nur an diesen Client.
    {
        let cfg = *state.display.lock().unwrap();
        let evt = display::state_event(&cfg);
        let _ = sender.send(Message::Text(evt.to_string())).await;
    }

    // GitHub-Backup-Konfiguration — wie network.state nur an diesen Client.
    {
        let cfg = state.github.lock().unwrap().clone();
        let evt = github::state_event(&cfg);
        let _ = sender.send(Message::Text(evt.to_string())).await;
    }

    // Audio-Aufnahme-Zustand — wie network.state nur an diesen Client.
    {
        let evt = audio_state_event(&state);
        let _ = sender.send(Message::Text(evt.to_string())).await;
    }

    // Task: Broadcast-Events an diesen Client weiterleiten.
    let forward = tokio::spawn(async move {
        while let Ok(evt) = rx.recv().await {
            if sender.send(Message::Text(evt.to_string())).await.is_err() {
                break;
            }
        }
    });

    // Eingehende Commands verarbeiten.
    while let Some(Ok(msg)) = receiver.next().await {
        if let Message::Text(txt) = msg {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) {
                dispatch(&state, val);
            }
        }
    }

    forward.abort();
    // Verbindung weg: ein noch armierter Piano-Roll-Editor kann nichts mehr
    // eintragen — und seine gehaltenen Töne würden sonst hängen bleiben.
    set_note_input(&state, None);
}

fn dispatch(state: &AppState, cmd: serde_json::Value) {
    let t = cmd.get("t").and_then(|v| v.as_str()).unwrap_or("");
    match t {
        "transport.play" => state.clock.send(ClockCommand::Play),
        "transport.stop" => state.clock.send(ClockCommand::Stop),
        "transport.tapTempo" => state.clock.send(ClockCommand::TapTempo),
        "transport.panic" => state.clock.send(ClockCommand::Panic),
        "transport.setBpm" => {
            if let Some(bpm) = cmd.get("bpm").and_then(|v| v.as_f64()).filter(|v| v.is_finite()) {
                // Dieselbe Grenze wie im Clock-Thread — sonst stünde im Projekt
                // ein Wert, den die Clock nie spielt.
                let bpm = bpm.clamp(crate::clock::MIN_BPM, crate::clock::MAX_BPM);
                state.project.lock().unwrap().bpm = bpm;
                state.clock.send(ClockCommand::SetBpm(bpm));
            }
        }
        // Projekt-Default-Swing (0..1) — Lanes ohne eigenen `Lane.swing`
        // übernehmen ihn, s. `Engine::on_pulse`s Step-Boundary-Berechnung.
        // Wirkt erst nach dem nächsten Rebuild (Generation-Bump via
        // `broadcast_snapshot`), also spürbar, aber nicht spürbar verzögert.
        "project.setSwing" => {
            if let Some(swing) = cmd.get("swing").and_then(|v| v.as_f64()) {
                state.project.lock().unwrap().swing = swing.clamp(0.0, 1.0);
                broadcast_snapshot(state);
            }
        }
        "transport.setClockSource" => {
            let src = match cmd.get("source").and_then(|v| v.as_str()) {
                Some("externalMidi") => ClockSource::ExternalMidi,
                Some("link") => ClockSource::Link,
                _ => ClockSource::Internal,
            };
            state.clock.send(ClockCommand::SetClockSource(src));
        }
        // ── Server-Wartung (Einstellungen → Server) ──
        "server.log" => {
            let _ = state.events.send(serde_json::json!({
                "t": "server.logLines",
                "lines": crate::logbuf::recent(),
            }));
        }
        "server.restart" => {
            tracing::warn!("Server-Neustart auf Anforderung der UI");
            let _ = state.events.send(serde_json::json!({ "t": "server.restarting" }));
            // Kurz warten, damit das Event noch rausgeht; dann Prozess beenden —
            // systemd (`Restart=always`) startet ihn in ~1 s neu, die UI
            // reconnected von selbst (net.ts).
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(250));
                std::process::exit(0);
            });
        }
        "project.save" => {
            if let Err(e) = state.save_project() {
                tracing::warn!("Projekt speichern fehlgeschlagen: {e}");
            }
            broadcast_project_list(state);
        }
        "project.list" => broadcast_project_list(state),
        "project.create" => {
            let name = cmd
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("Neues Projekt");
            switch_project(state, Project::new(name), true);
        }
        "project.copy" => {
            // Dupliziert das GEÖFFNETE Projekt (nicht `sourceId` von Platte) —
            // so wandern auch noch nicht gespeicherte Änderungen mit in die
            // Kopie, und man landet direkt in ihr statt im Original.
            let mut copy = state.project.lock().unwrap().clone();
            copy.id = uuid::Uuid::new_v4().to_string();
            copy.name = cmd
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{} Kopie", copy.name));
            copy.created_at = crate::model::now_iso();
            switch_project(state, copy, true);
        }
        "project.load" => {
            if let Some(id) = cmd.get("projectId").and_then(|v| v.as_str()) {
                match state.load_project(id) {
                    Ok(p) => switch_project(state, p, true),
                    Err(e) => tracing::warn!("Projekt laden fehlgeschlagen: {e}"),
                }
            }
        }
        "project.rename" => {
            if let Some(name) = str_field(&cmd, "name") {
                state.project.lock().unwrap().name = name;
                broadcast_snapshot(state);
                broadcast_project_list(state);
            }
        }
        "project.delete" => {
            if let Some(id) = str_field(&cmd, "projectId") {
                if let Err(e) = state.delete_project_file(&id) {
                    tracing::warn!("Projekt löschen fehlgeschlagen: {e}");
                }
                let is_current = state.project.lock().unwrap().id == id;
                if is_current {
                    // Das offene Projekt wurde gelöscht — auf das nächstneuere
                    // wechseln (sonst zeigt die UI ein Projekt, das es nicht
                    // mehr gibt, und der nächste Auto-Save legt es wieder an).
                    // `save_current: false`, sonst schriebe genau dieser
                    // Auto-Save die gerade gelöschte Datei zurück.
                    let next = crate::state::load_most_recent_project_from(&state.data_dir)
                        .unwrap_or_else(|| Project::new("MidiReef"));
                    switch_project(state, next, false);
                } else {
                    broadcast_project_list(state);
                }
            }
        }
        // ── Devices ──
        "device.create" => {
            let name = cmd
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let port = cmd
                .get("midiOutPort")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            {
                let mut proj = state.project.lock().unwrap();
                let idx = proj.devices.len();
                let n = name.unwrap_or_else(|| format!("Device {}", idx + 1));
                let mut dev = Device::new(n, port);
                dev.color = Some(crate::model::default_device_color(idx).to_string());
                proj.devices.push(dev);
            }
            broadcast_snapshot(state);
        }
        "device.rename" => {
            if let (Some(id), Some(name)) = (str_field(&cmd, "deviceId"), str_field(&cmd, "name")) {
                with_device(state, &id, |d| d.name = name.clone());
            }
        }
        "device.setColor" => {
            if let (Some(id), Some(color)) = (str_field(&cmd, "deviceId"), str_field(&cmd, "color")) {
                with_device(state, &id, |d| d.color = Some(color.clone()));
            }
        }
        "device.delete" => {
            if let Some(id) = str_field(&cmd, "deviceId") {
                state.project.lock().unwrap().devices.retain(|d| d.id != id);
                broadcast_snapshot(state);
            }
        }
        "device.setPort" => {
            if let (Some(id), Some(port)) =
                (str_field(&cmd, "deviceId"), str_field(&cmd, "midiOutPort"))
            {
                with_device(state, &id, |d| d.midi_out_port = port.clone());
            }
        }
        "device.setSendClock" => {
            if let (Some(id), Some(on)) = (
                str_field(&cmd, "deviceId"),
                cmd.get("sendClock").and_then(|v| v.as_bool()),
            ) {
                with_device(state, &id, |d| d.send_clock = on);
            }
        }
        "device.setClockRate" => {
            if let (Some(id), Some(rate)) = (
                str_field(&cmd, "deviceId"),
                cmd.get("clockRate").and_then(|v| v.as_f64()),
            ) {
                // Auf einen erlaubten Wert einrasten (s. `ClockRate`), damit nie
                // etwas Unsinniges im Projekt landet.
                let rate = crate::engine::ClockRate::from_f64(rate).as_f64();
                with_device(state, &id, |d| d.clock_rate = rate);
            }
        }
        // Schnell-Mute des ganzen Geräts — alle Lanes schweigen (s.
        // `dev_muted` in engine.rs), Positionen laufen weiter.
        "device.setMuted" => {
            if let (Some(id), Some(on)) = (
                str_field(&cmd, "deviceId"),
                cmd.get("muted").and_then(|v| v.as_bool()),
            ) {
                with_device(state, &id, |d| d.muted = on);
            }
        }
        // ── Lanes ──
        "lane.create" => {
            if let Some(device_id) = str_field(&cmd, "deviceId") {
                let role = str_field(&cmd, "role").unwrap_or_else(|| "melody".to_string());
                let name = str_field(&cmd, "name");
                {
                    let mut proj = state.project.lock().unwrap();
                    // Starter-Baustein zuerst in die projektweite Bibliothek.
                    let mut starter_slot: Option<String> = None;
                    if let Some(mut block) = default_block_for(&role) {
                        if let Some((row, col)) = next_free_slot(&proj.blocks, &role) {
                            block["slot"] =
                                serde_json::json!({ "type": role, "row": row, "col": col });
                            let block_id = block
                                .get("id")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_string();
                            if let Some(arr) = proj.blocks.as_array_mut() {
                                arr.push(block);
                            }
                            starter_slot = Some(block_id);
                        }
                    }
                    if let Some(d) = proj.devices.iter_mut().find(|d| d.id == device_id) {
                        let n = name
                            .clone()
                            .unwrap_or_else(|| format!("Lane {}", d.lanes.len() + 1));
                        let mut lane = Lane::new(&role, n);
                        if let Some(block_id) = starter_slot {
                            lane.slots = serde_json::json!([demo_slot(&block_id)]);
                        }
                        d.lanes.push(lane);
                    }
                }
                broadcast_snapshot(state);
            }
        }
        "lane.rename" => lane_str(state, &cmd, "name", |l, v| l.name = v),
        "lane.setColor" => lane_str(state, &cmd, "color", |l, v| l.color = Some(v)),
        "lane.delete" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                {
                    let mut proj = state.project.lock().unwrap();
                    for d in proj.devices.iter_mut() {
                        d.lanes.retain(|l| l.id != lane_id);
                    }
                }
                broadcast_snapshot(state);
            }
        }
        "lane.setEnabled" => lane_bool(state, &cmd, "enabled", |l, v| l.enabled = v),
        "lane.setVisible" => lane_bool(state, &cmd, "visible", |l, v| l.visible = v),
        "lane.setMuted" => lane_bool(state, &cmd, "muted", |l, v| l.muted = v),
        "lane.setSolo" => lane_bool(state, &cmd, "solo", |l, v| l.solo = v),
        "lane.setCollapsed" => lane_bool(state, &cmd, "collapsed", |l, v| l.collapsed = v),
        "lane.setPlayMode" => lane_str(state, &cmd, "mode", |l, v| l.play_mode = v),
        // immediate | nextBeat | nextBar | nextBlock — s. Engine::trigger_slot.
        "lane.setTriggerQuantize" => {
            lane_str(state, &cmd, "quantize", |l, v| l.trigger_quantize = v)
        }
        // MIDI-Kanal der Lane (1–16). Sitzt bewusst hier und nicht am Baustein:
        // Bausteine sind reiner Inhalt und sollen in mehreren Lanes auf
        // verschiedenen Kanälen wiederverwendbar sein.
        "lane.setChannel" => {
            if let (Some(lane_id), Some(ch)) = (
                str_field(&cmd, "laneId"),
                cmd.get("channel").and_then(|v| v.as_u64()),
            ) {
                let ch = (ch as u8).clamp(1, 16);
                with_lane(state, &lane_id, |l| l.channel = ch);
            }
        }
        // MIDI-Eingang einer Lane für das Live-Einspielen (Piano-Rolle,
        // Live-Aufnahme). `port` null/leer = jeder Eingang.
        "lane.setMidiIn" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                let port = str_field(&cmd, "port").filter(|p| !p.is_empty());
                with_lane(state, &lane_id, |l| l.midi_in_port = port.clone());
            }
        }
        // Ziel-Knob einer CC-Lane setzen (controlId null → Ziel lösen). Erlaubt
        // sind NUR gelernte Knobs, die zum Device dieser Lane gehören und ein
        // CC-Mapping haben — alles andere hätte kein sendbares Ziel und würde
        // in der Engine ohnehin verworfen (s. `resolve_cc_target`).
        "lane.setCcControl" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                let control_id = str_field(&cmd, "controlId");
                {
                    let mut proj = state.project.lock().unwrap();
                    let allowed = match &control_id {
                        Some(cid) => lane_can_target_control(&proj, &lane_id, cid),
                        None => true,
                    };
                    if allowed {
                        if let Some(l) = find_lane_mut(&mut proj, &lane_id) {
                            l.cc_control_id = control_id;
                        }
                    }
                }
                broadcast_snapshot(state);
            }
        }
        // Trigger-Kette einer Lane setzen/lösen: wird ein Slot DIESER Lane
        // ausgelöst, feuert zusätzlich (targetLaneId, targetSlotId) mit — z.B.
        // eine Melodie-Lane, die einen CC-Effekt mitzündet. Fehlt eines der
        // Ziel-Felder (oder null) → Kette entfernen.
        "lane.setChainSlot" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                let target_lane = str_field(&cmd, "targetLaneId");
                let target_slot = str_field(&cmd, "targetSlotId");
                with_lane(state, &lane_id, |l| {
                    l.chain_slot = match (target_lane.clone(), target_slot.clone()) {
                        (Some(tl), Some(ts)) => Some(crate::model::ChainSlot {
                            lane_id: tl,
                            slot_id: ts,
                        }),
                        _ => None,
                    };
                });
            }
        }
        // Swing NUR für diese Lane setzen — fehlt `swing` im Kommando, löst es
        // den Override wieder (Projekt-Default gilt wieder). S. `Engine::on_pulse`s
        // Step-Boundary-Berechnung.
        "lane.setSwing" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                let swing = cmd.get("swing").and_then(|v| v.as_f64());
                with_lane(state, &lane_id, |l| l.swing = swing);
            }
        }
        // Humanize (Timing/Velocity, je 0..1, unabhängig setzbar) — fehlendes
        // Feld löst dessen Override (aus). S. `Engine::fire_step`.
        "lane.setHumanize" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                let timing = cmd.get("timing").and_then(|v| v.as_f64());
                let velocity = cmd.get("velocity").and_then(|v| v.as_f64());
                with_lane(state, &lane_id, |l| {
                    l.humanize_timing = timing;
                    l.humanize_velocity = velocity;
                });
            }
        }
        // Pink-Noise-Startzeit (0..1; fehlend/0 = aus). S. `PinkNoise`.
        "lane.setPinkTiming" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                let amount = cmd.get("amount").and_then(|v| v.as_f64()).filter(|a| *a > 0.0).map(|a| a.min(1.0));
                with_lane(state, &lane_id, |l| l.pink_timing = amount);
            }
        }
        // Note-Echo/Delay setzen/lösen (fehlendes/`null` `echo` löst es) —
        // abklingende Wiederholungen jeder gespielten Note dieser Lane.
        "lane.setEcho" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                let echo = cmd.get("echo").filter(|v| !v.is_null()).and_then(|v| {
                    serde_json::from_value::<crate::model::LaneEcho>(v.clone()).ok()
                });
                with_lane(state, &lane_id, |l| l.echo = echo.clone());
            }
        }
        // Glide/Portamento setzen — sendet CC65 (an/aus) + bei "an" CC5 (Zeit)
        // EINMALIG auf Port/Kanal der Lane. Kein Engine-Timing: der Synth
        // gleitet danach jede legato gespielte Note selbst (s. `LaneGlide`).
        "lane.setGlide" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                let glide = cmd.get("glide").filter(|v| !v.is_null()).and_then(|v| {
                    serde_json::from_value::<crate::model::LaneGlide>(v.clone()).ok()
                });
                let port_ch = {
                    let proj = state.project.lock().unwrap();
                    find_lane(&proj, &lane_id).map(|(dev, lane)| lane_port_channel(dev, lane))
                };
                if let Some((port, ch)) = port_ch {
                    if !port.is_empty() {
                        let on = glide.as_ref().is_some_and(|g| g.enabled);
                        state
                            .clock
                            .send(ClockCommand::Midi(port.clone(), vec![0xB0 | (ch - 1), 65, if on { 127 } else { 0 }]));
                        if let Some(g) = &glide {
                            if g.enabled {
                                state.clock.send(ClockCommand::Midi(port, vec![0xB0 | (ch - 1), 5, g.time_cc.min(127)]));
                            }
                        }
                    }
                }
                with_lane(state, &lane_id, |l| l.glide = glide.clone());
            }
        }
        // Keytrack-Quelle einer CC-Lane setzen/lösen (sourceLaneId null → lösen):
        // die gewählte Melodie-Lane treibt fortan mit ihren gespielten Noten das
        // LFO-Key-Tracking (`rateKeyTrack`) dieser Lane — s. `Engine::fire_step`.
        // Nur Melodie-Lanes sind ein gültiges Ziel (sonst hätte „key" keine
        // Bedeutung).
        "lane.setKeytrackSource" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                let source_lane_id = str_field(&cmd, "sourceLaneId");
                {
                    let mut proj = state.project.lock().unwrap();
                    let allowed = match &source_lane_id {
                        Some(sid) => find_lane(&proj, sid).map(|(_, l)| l.role == "melody").unwrap_or(false),
                        None => true,
                    };
                    if allowed {
                        if let Some(l) = find_lane_mut(&mut proj, &lane_id) {
                            l.keytrack_source_lane_id = source_lane_id;
                        }
                    }
                }
                broadcast_snapshot(state);
            }
        }
        // Ob die Keytrack-Quelle (`keytrack_source_lane_id`) diese Lane
        // zusätzlich auch startet/hält, statt nur ihre Rate zu treiben — s.
        // `Lane::keytrack_source_starts`. Unabhängig von `lane.setKeytrackSource`
        // schaltbar (zwei getrennte Wirkungen derselben Quelle).
        "lane.setKeytrackStarts" => {
            if let (Some(lane_id), Some(starts)) =
                (str_field(&cmd, "laneId"), cmd.get("starts").and_then(|v| v.as_bool()))
            {
                {
                    let mut proj = state.project.lock().unwrap();
                    if let Some(l) = find_lane_mut(&mut proj, &lane_id) {
                        l.keytrack_source_starts = starts;
                    }
                }
                broadcast_snapshot(state);
            }
        }
        // ── MIDI-Learn (Startbildschirm) ──
        "learn.start" => {
            state
                .learn_armed
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = state.events.send(serde_json::json!({ "t": "learn.armed", "armed": true }));
        }
        "learn.cancel" => {
            state
                .learn_armed
                .store(false, std::sync::atomic::Ordering::Relaxed);
            let _ = state.events.send(serde_json::json!({ "t": "learn.armed", "armed": false }));
        }
        // Linkt ein gelerntes Keyboard-Control live an eine Melodie-Lane
        // (siehe `AppState::forward_to_recorder` / `ClockCommand::RecordNoteIn`).
        // Erneuter Aufruf mit denselben Werten hebt die Zuordnung wieder auf.
        "record.arm" => {
            if let (Some(control_id), Some(lane_id)) =
                (str_field(&cmd, "controlId"), str_field(&cmd, "laneId"))
            {
                let (channel, source_ports) = {
                    let proj = state.project.lock().unwrap();
                    let ctrl = find_control(&proj, &control_id);
                    let channel = ctrl.as_ref().and_then(|c| {
                        let m = c.get("mapping")?;
                        if m.get("kind").and_then(|v| v.as_str()) != Some("note") {
                            return None;
                        }
                        m.get("channel").and_then(|v| v.as_u64()).map(|v| v as u8)
                    });
                    let lane = proj
                        .devices
                        .iter()
                        .flat_map(|d| d.lanes.iter())
                        .find(|l| l.id == lane_id)
                        .cloned();
                    (channel, lane)
                };
                let source_ports = source_ports.map(|l| crate::state::lane_input_ports(&l)).unwrap_or_default();
                let Some(channel) = channel else {
                    tracing::debug!("record.arm: Control „{control_id}“ hat kein Note-Mapping");
                    return;
                };
                let mut armed = state.record_armed.lock().unwrap();
                let now_armed = match &*armed {
                    Some(a) if a.control_id == control_id && a.lane_id == lane_id => {
                        *armed = None;
                        None
                    }
                    _ => {
                        let arm = crate::state::RecordArm { control_id: control_id.clone(), lane_id: lane_id.clone(), channel, source_ports: source_ports.clone() };
                        *armed = Some(arm);
                        Some((control_id, lane_id))
                    }
                };
                drop(armed);
                let _ = state.events.send(serde_json::json!({
                    "t": "record.armState",
                    "controlId": now_armed.as_ref().map(|(c, _)| c),
                    "laneId": now_armed.as_ref().map(|(_, l)| l),
                }));
            }
        }
        // Melodie-Editor: Piano-Rolle auf Eingabe schalten. Solange ein Baustein
        // armiert ist, meldet der MIDI-Eingangs-Thread jede Note als
        // `noteInput.note` an die UI (s. `AppState::forward_note_input`) und
        // spielt sie auf dem Ziel des Bausteins mit. `blockId: null` (oder ein
        // Wechsel auf einen anderen Baustein) entwaffnet.
        "noteInput.listen" => {
            set_note_input(state, str_field(&cmd, "blockId").as_deref());
        }
        "control.assignName" => {
            if let (Some(id), Some(name)) =
                (str_field(&cmd, "controlId"), str_field(&cmd, "name"))
            {
                state.rename_control(&id, &name);
                broadcast_snapshot(state);
            }
        }
        "control.move" => {
            if let (Some(id), Some(x), Some(y)) = (
                str_field(&cmd, "controlId"),
                cmd.get("x").and_then(|v| v.as_f64()),
                cmd.get("y").and_then(|v| v.as_f64()),
            ) {
                {
                    let mut proj = state.project.lock().unwrap();
                    if let Some(c) = find_control_mut(&mut proj, &id) {
                        c["x"] = serde_json::json!(x);
                        c["y"] = serde_json::json!(y);
                    }
                }
                broadcast_snapshot(state);
            }
        }
        // Dashboard-Control an einen Lane-Slot binden: eine passende eingehende
        // Note löst dann diesen Slot aus (s. `handle_midi_feedback`). `laneId`
        // oder `slotId` fehlt/null → Bindung entfernen.
        "control.setTrigger" => {
            if let Some(id) = str_field(&cmd, "controlId") {
                let lane = str_field(&cmd, "laneId");
                let slot = str_field(&cmd, "slotId");
                // Zwei unabhängig schaltbare Wirkungen derselben eingehenden
                // Note (s. `Lane::keytrack_source_starts` fürs melodiebasierte
                // Gegenstück): `starts` presst/löst den Ziel-Slot,
                // `setsKeytrack` treibt nur dessen `rateKeyTrack`-Note. Fehlen
                // sie im Kommando (ältere UI/Reload), bleiben beide an — das
                // ist das bisherige, feste Verhalten von `press_slot`.
                let sets_keytrack = cmd.get("setsKeytrack").and_then(|v| v.as_bool()).unwrap_or(true);
                let starts = cmd.get("starts").and_then(|v| v.as_bool()).unwrap_or(true);
                {
                    let mut proj = state.project.lock().unwrap();
                    if let Some(c) = find_control_mut(&mut proj, &id) {
                        match (lane, slot) {
                            (Some(l), Some(s)) => {
                                c["trigger"] = serde_json::json!({
                                    "laneId": l,
                                    "slotId": s,
                                    "enabled": true,
                                    "setsKeytrack": sets_keytrack,
                                    "starts": starts,
                                });
                            }
                            _ => {
                                if let Some(o) = c.as_object_mut() {
                                    o.remove("trigger");
                                }
                            }
                        }
                    }
                }
                broadcast_snapshot(state);
            }
        }
        // Trigger-Bindung scharf/aus schalten, ohne sie zu entfernen.
        "control.setTriggerEnabled" => {
            if let (Some(id), Some(on)) = (
                str_field(&cmd, "controlId"),
                cmd.get("enabled").and_then(|v| v.as_bool()),
            ) {
                {
                    let mut proj = state.project.lock().unwrap();
                    if let Some(c) = find_control_mut(&mut proj, &id) {
                        if let Some(t) = c.get_mut("trigger").and_then(|t| t.as_object_mut()) {
                            t.insert("enabled".to_string(), serde_json::json!(on));
                        }
                    }
                }
                broadcast_snapshot(state);
            }
        }
        "control.setSize" => {
            if let (Some(id), Some(w), Some(h)) = (
                str_field(&cmd, "controlId"),
                cmd.get("w").and_then(|v| v.as_f64()),
                cmd.get("h").and_then(|v| v.as_f64()),
            ) {
                {
                    let mut proj = state.project.lock().unwrap();
                    if let Some(c) = find_control_mut(&mut proj, &id) {
                        c["w"] = serde_json::json!(w.clamp(60.0, 400.0));
                        c["h"] = serde_json::json!(h.clamp(60.0, 400.0));
                    }
                }
                broadcast_snapshot(state);
            }
        }
        "control.setDevice" => {
            if let Some(id) = str_field(&cmd, "controlId") {
                let device_id = str_field(&cmd, "deviceId");
                {
                    let mut proj = state.project.lock().unwrap();
                    if let Some(c) = find_control_mut(&mut proj, &id) {
                        c["deviceId"] = match &device_id {
                            Some(d) => serde_json::json!(d),
                            None => serde_json::Value::Null,
                        };
                    }
                }
                broadcast_snapshot(state);
            }
        }
        "control.delete" => {
            if let Some(id) = str_field(&cmd, "controlId") {
                {
                    let mut proj = state.project.lock().unwrap();
                    if let Some(arr) = proj.controls.as_array_mut() {
                        arr.retain(|c| c.get("id").and_then(|v| v.as_str()) != Some(id.as_str()));
                    }
                }
                broadcast_snapshot(state);
            }
        }
        // Dashboard-Taster OHNE MIDI: schaltet eine Lane scharf/stumm
        // (`lane.enabled`) — wie der ▶/■-Knopf der Sequencer-Übersicht, nur
        // frei auf dem Dashboard plazierbar. Kein Mapping, kein MIDI-Ausgang;
        // das Umschalten selbst läuft weiter über `lane.setEnabled`.
        "control.addLaneToggle" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                let mut proj = state.project.lock().unwrap();
                let name = proj
                    .devices
                    .iter()
                    .flat_map(|d| d.lanes.iter())
                    .find(|l| l.id == lane_id)
                    .map(|l| l.name.clone());
                if let Some(name) = name {
                    const SIZE: f64 = 78.0;
                    let (x, y) = crate::state::next_free_position(&proj, SIZE);
                    let ctrl = serde_json::json!({
                        "id": uuid::Uuid::new_v4().to_string(),
                        "name": name,
                        "kind": "laneButton",
                        "laneToggle": { "laneId": lane_id },
                        "screenId": "main",
                        "x": x,
                        "y": y,
                        "w": SIZE,
                        "h": SIZE,
                    });
                    if !proj.controls.is_array() {
                        proj.controls = serde_json::json!([]);
                    }
                    proj.controls.as_array_mut().unwrap().push(ctrl);
                    drop(proj);
                    broadcast_snapshot(state);
                }
            }
        }
        // Dashboard-Regler OHNE MIDI: ein großer Knob, den man mit dem
        // Finger "scratcht" (vertikal ziehen wie jeder andere Regler), der
        // aber `transport.setBpm` treibt statt einer CC — komplett clientseitig
        // in ControlWidget.tsx behandelt (kein `control.setValue`, keine
        // Mapping-Auflösung). Höchstens einer gleichzeitig: ein zweiter Tipp
        // wählt nur den schon vorhandenen aus, statt Klone anzuhäufen.
        "control.addTempoKnob" => {
            let mut proj = state.project.lock().unwrap();
            let already_exists = proj
                .controls
                .as_array()
                .is_some_and(|arr| arr.iter().any(|c| c.get("kind").and_then(|v| v.as_str()) == Some("tempo")));
            if !already_exists {
                const SIZE: f64 = 150.0;
                let (x, y) = crate::state::next_free_position(&proj, SIZE);
                let ctrl = serde_json::json!({
                    "id": uuid::Uuid::new_v4().to_string(),
                    "name": "Tempo",
                    "kind": "tempo",
                    "screenId": "main",
                    "x": x,
                    "y": y,
                    "w": SIZE,
                    "h": SIZE,
                });
                if !proj.controls.is_array() {
                    proj.controls = serde_json::json!([]);
                }
                proj.controls.as_array_mut().unwrap().push(ctrl);
            }
            drop(proj);
            broadcast_snapshot(state);
        }
        "control.press" => {
            if let Some(id) = str_field(&cmd, "controlId") {
                let proj = state.project.lock().unwrap();
                if let Some((port, bytes)) = control_trigger(&proj, &id, true) {
                    if !has_device(&proj, &id) {
                        warn_no_device(state, &id);
                    }
                    state.clock.send(ClockCommand::Midi(port, bytes));
                }
            }
        }
        "control.release" => {
            if let Some(id) = str_field(&cmd, "controlId") {
                let proj = state.project.lock().unwrap();
                if let Some((port, bytes)) = control_trigger(&proj, &id, false) {
                    state.clock.send(ClockCommand::Midi(port, bytes));
                }
            }
        }
        "control.setKind" => {
            if let (Some(id), Some(kind)) = (str_field(&cmd, "controlId"), str_field(&cmd, "kind")) {
                let mut proj = state.project.lock().unwrap();
                if let Some(c) = find_control_mut(&mut proj, &id) {
                    c["kind"] = serde_json::json!(kind);
                    // "keyboard": kein einzelner Taster, sondern die Aktivität
                    // des GANZEN physischen Keyboards — Mapping auf "jede Note
                    // auf diesem Kanal" weiten, statt an der einen beim Lernen
                    // zufällig gedrückten Taste hängen zu bleiben.
                    if kind == "keyboard" {
                        if let Some(m) = c.get_mut("mapping").and_then(|m| m.as_object_mut()) {
                            if m.get("kind").and_then(|v| v.as_str()) == Some("note") {
                                m.remove("number");
                            }
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Endlos-/Relativ-Encoder: wie der eingehende CC-Wert eines Knobs
        // gedeutet wird — `"absolute"` (roher 0–127-Wert) oder eine der drei
        // Relativ-Kodierungen `"rel-2c"` / `"rel-offset"` / `"rel-signed"`
        // (Schritt wird auf den aktuellen Wert addiert, s. `midi::relative_step`).
        "control.setEncoder" => {
            if let (Some(id), Some(mode)) = (str_field(&cmd, "controlId"), str_field(&cmd, "encoder")) {
                {
                    let mut proj = state.project.lock().unwrap();
                    if let Some(c) = find_control_mut(&mut proj, &id) {
                        if let Some(m) = c.get_mut("mapping").and_then(|m| m.as_object_mut()) {
                            if mode == "absolute" {
                                m.remove("encoder");
                            } else {
                                m.insert("encoder".into(), serde_json::json!(mode));
                            }
                        }
                    }
                }
                broadcast_snapshot(state);
            }
        }
        // Fan-out-Ziele eines Knobs (`LiveControl.targets`): derselbe Knob-Wert
        // fährt zusätzlich die (unterschiedlichen) Cutoff-CCs mehrerer Synths.
        // Ideal für einen Endlos-Encoder, der „alle Filter zugleich" regelt.
        "control.addTarget" => {
            if let (Some(id), Some(device_id), Some(cc)) = (
                str_field(&cmd, "controlId"),
                str_field(&cmd, "deviceId"),
                cmd.get("cc").and_then(|v| v.as_u64()),
            ) {
                {
                    let mut proj = state.project.lock().unwrap();
                    if let Some(c) = find_control_mut(&mut proj, &id) {
                        let entry = serde_json::json!({
                            "id": uuid::Uuid::new_v4().to_string(),
                            "deviceId": device_id,
                            "cc": (cc as u8 & 0x7F),
                            "min": 0,
                            "max": 127,
                        });
                        match c.get_mut("targets").and_then(|t| t.as_array_mut()) {
                            Some(arr) => arr.push(entry),
                            None => c["targets"] = serde_json::json!([entry]),
                        }
                    }
                }
                broadcast_snapshot(state);
            }
        }
        "control.updateTarget" => {
            if let (Some(id), Some(target_id)) =
                (str_field(&cmd, "controlId"), str_field(&cmd, "targetId"))
            {
                {
                    let mut proj = state.project.lock().unwrap();
                    if let Some(t) = find_control_mut(&mut proj, &id)
                        .and_then(|c| c.get_mut("targets"))
                        .and_then(|t| t.as_array_mut())
                        .and_then(|arr| {
                            arr.iter_mut()
                                .find(|t| t.get("id").and_then(|v| v.as_str()) == Some(target_id.as_str()))
                        })
                        .and_then(|t| t.as_object_mut())
                    {
                        if let Some(v) = str_field(&cmd, "deviceId") {
                            t.insert("deviceId".into(), serde_json::json!(v));
                        }
                        for key in ["cc", "channel", "min", "max"] {
                            if let Some(n) = cmd.get(key).and_then(|v| v.as_u64()) {
                                t.insert(key.into(), serde_json::json!(n));
                            }
                        }
                    }
                }
                broadcast_snapshot(state);
            }
        }
        "control.removeTarget" => {
            if let (Some(id), Some(target_id)) =
                (str_field(&cmd, "controlId"), str_field(&cmd, "targetId"))
            {
                {
                    let mut proj = state.project.lock().unwrap();
                    if let Some(arr) = find_control_mut(&mut proj, &id)
                        .and_then(|c| c.get_mut("targets"))
                        .and_then(|t| t.as_array_mut())
                    {
                        arr.retain(|t| t.get("id").and_then(|v| v.as_str()) != Some(target_id.as_str()));
                    }
                }
                broadcast_snapshot(state);
            }
        }
        "control.setValue" => {
            if let (Some(id), Some(value)) = (
                str_field(&cmd, "controlId"),
                cmd.get("value").and_then(|v| v.as_u64()),
            ) {
                let value = value.min(127) as u8;
                let mut proj = state.project.lock().unwrap();
                if let Some(c) = find_control_mut(&mut proj, &id) {
                    c["value"] = serde_json::json!(value);
                }
                let cc = control_cc(&proj, &id);
                let has_dev = has_device(&proj, &id);
                // Fan-out an mehrere Synths (`LiveControl.targets`) — greift
                // genauso beim Touch wie beim physischen Encoder (s.
                // `handle_midi_feedback`).
                let target_sends = find_control(&proj, &id)
                    .map(|c| crate::model::control_target_sends(&proj, &c, value))
                    .unwrap_or_default();
                drop(proj);
                if !target_sends.is_empty() {
                    for (port, bytes) in target_sends {
                        state.clock.send(ClockCommand::Midi(port, bytes));
                    }
                } else {
                    match cc {
                        Some((port, ch, num)) => {
                            if !has_dev {
                                warn_no_device(state, &id);
                            }
                            state
                                .clock
                                .send(ClockCommand::Midi(port, vec![0xB0 | (ch - 1), num, value]));
                        }
                        None => warn_no_mapping(state, &id),
                    }
                }
                // Echo back like `lane_control_set_value`/`handle_midi_feedback` do —
                // without this, a second connected client (or this same one, once it
                // stops shadowing `ctrl.value` with its own drag state) never sees the
                // knob actually move.
                let _ = state.events.send(serde_json::json!({
                    "t": "control.valueChanged",
                    "controlId": id,
                    "value": value,
                }));
            }
        }
        // ── Lane-Controls (Schnellbedienung: Drum-Buttons, Macro-Knobs, …) ──
        "laneControl.add" => {
            if let (Some(lane_id), Some(mut control)) =
                (str_field(&cmd, "laneId"), cmd.get("control").cloned())
            {
                let mut proj = state.project.lock().unwrap();
                // Ein Macro-Knob fernsteuert einen gelernten Knob DIESES Devices
                // (s. `lane_control_set_value`) — ein anderes Ziel wäre nicht
                // verbunden und würde beim Ziehen ins Leere senden.
                let macro_ok = control.get("kind").and_then(|v| v.as_str()) != Some("macroKnob")
                    || control
                        .get("controlId")
                        .and_then(|v| v.as_str())
                        .is_some_and(|cid| lane_can_target_control(&proj, &lane_id, cid));
                if macro_ok {
                    if let Some(lane) = find_lane_mut(&mut proj, &lane_id) {
                        if !lane.controls.is_array() {
                            lane.controls = serde_json::json!([]);
                        }
                        let order = lane.controls.as_array().map(|a| a.len()).unwrap_or(0);
                        control["id"] = serde_json::json!(uuid::Uuid::new_v4().to_string());
                        control["order"] = serde_json::json!(order);
                        lane.controls.as_array_mut().unwrap().push(control);
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "laneControl.update" => {
            if let (Some(lane_id), Some(control_id), Some(patch)) = (
                str_field(&cmd, "laneId"),
                str_field(&cmd, "controlId"),
                cmd.get("patch").cloned(),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(lane) = find_lane_mut(&mut proj, &lane_id) {
                    if let Some(c) = find_lane_control_mut(lane, &control_id) {
                        if let (Some(obj), Some(patch_obj)) = (c.as_object_mut(), patch.as_object()) {
                            for (k, v) in patch_obj {
                                obj.insert(k.clone(), v.clone());
                            }
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "laneControl.remove" => {
            if let (Some(lane_id), Some(control_id)) =
                (str_field(&cmd, "laneId"), str_field(&cmd, "controlId"))
            {
                let mut proj = state.project.lock().unwrap();
                if let Some(lane) = find_lane_mut(&mut proj, &lane_id) {
                    if let Some(arr) = lane.controls.as_array_mut() {
                        arr.retain(|c| c.get("id").and_then(|v| v.as_str()) != Some(control_id.as_str()));
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "laneControl.press" => {
            if let (Some(lane_id), Some(control_id)) =
                (str_field(&cmd, "laneId"), str_field(&cmd, "controlId"))
            {
                lane_control_trigger(state, &lane_id, &control_id, true);
            }
        }
        "laneControl.release" => {
            if let (Some(lane_id), Some(control_id)) =
                (str_field(&cmd, "laneId"), str_field(&cmd, "controlId"))
            {
                lane_control_trigger(state, &lane_id, &control_id, false);
            }
        }
        // Live-FX-Direktzugriff (Sequencer-Übersicht → 🎛 → "Live FX"-Zeile):
        // dieselben Effekte wie die `beatRepeat`/`scatter`-LaneControl-Kinds,
        // aber OHNE erst einen Control anlegen zu müssen — für "sofort auf
        // jede Lane anwendbar" statt "vorher einrichten".
        "lane.pressBeatRepeat" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                let steps = cmd.get("steps").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
                state.clock.send(ClockCommand::PressBeatRepeat(lane_id, steps));
            }
        }
        "lane.releaseBeatRepeat" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                state.clock.send(ClockCommand::ReleaseBeatRepeat(lane_id));
            }
        }
        "lane.pressScatter" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                state.clock.send(ClockCommand::PressScatter(lane_id));
            }
        }
        "lane.releaseScatter" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                state.clock.send(ClockCommand::ReleaseScatter(lane_id));
            }
        }
        "laneControl.setValue" => {
            if let (Some(lane_id), Some(control_id), Some(value)) = (
                str_field(&cmd, "laneId"),
                str_field(&cmd, "controlId"),
                cmd.get("value").and_then(|v| v.as_u64()),
            ) {
                lane_control_set_value(state, &lane_id, &control_id, value.min(127) as u8);
            }
        }
        "block.trigger" => {
            if let (Some(lane_id), Some(slot_id)) =
                (str_field(&cmd, "laneId"), str_field(&cmd, "slotId"))
            {
                state.clock.send(ClockCommand::TriggerSlot(lane_id, slot_id, None));
            }
        }
        "block.press" => {
            if let (Some(lane_id), Some(slot_id)) =
                (str_field(&cmd, "laneId"), str_field(&cmd, "slotId"))
            {
                state.clock.send(ClockCommand::PressSlot(lane_id, slot_id, None));
            }
        }
        "block.release" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                state.clock.send(ClockCommand::ReleaseSlot(lane_id));
            }
        }
        "block.rename" => {
            if let (Some(id), Some(name)) = (str_field(&cmd, "blockId"), str_field(&cmd, "name")) {
                let name: String = name.chars().take(6).collect();
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    b["name"] = serde_json::json!(name);
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Baustein-Bibliothek: legt einen neuen Baustein direkt an einer
        // gewählten (row, col) im 9×9-Raster an (Baustein-Bibliothek-Screen,
        // im Unterschied zu `lane.addBlock`, das die nächste freie Zelle nimmt).
        // No-op, wenn die Zelle schon belegt ist.
        "block.createAt" => {
            if let (Some(block_type), Some(row), Some(col)) = (
                str_field(&cmd, "blockType"),
                cmd.get("row").and_then(|v| v.as_u64()),
                cmd.get("col").and_then(|v| v.as_u64()),
            ) {
                let mut proj = state.project.lock().unwrap();
                let occupied = proj.blocks.as_array().map(|arr| {
                    arr.iter().any(|b| {
                        b.get("type").and_then(|v| v.as_str()) == Some(block_type.as_str())
                            && b.get("slot").and_then(|s| s.get("row")).and_then(|v| v.as_u64()) == Some(row)
                            && b.get("slot").and_then(|s| s.get("col")).and_then(|v| v.as_u64()) == Some(col)
                    })
                }).unwrap_or(false);
                if !occupied {
                    if let Some(mut block) = default_block_for(&block_type) {
                        block["slot"] = serde_json::json!({ "type": block_type, "row": row, "col": col });
                        if let Some(arr) = proj.blocks.as_array_mut() {
                            arr.push(block);
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Baustein-Bibliothek: entfernt einen Baustein endgültig und räumt
        // dangling Lane-Slot-Referenzen in ALLEN Lanes ALLER Devices auf.
        "block.delete" => {
            if let Some(id) = str_field(&cmd, "blockId") {
                let mut proj = state.project.lock().unwrap();
                if let Some(arr) = proj.blocks.as_array_mut() {
                    arr.retain(|b| b.get("id").and_then(|v| v.as_str()) != Some(id.as_str()));
                }
                for d in proj.devices.iter_mut() {
                    for lane in d.lanes.iter_mut() {
                        if let Some(slots) = lane.slots.as_array_mut() {
                            slots.retain(|s| s.get("blockId").and_then(|v| v.as_str()) != Some(id.as_str()));
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Baustein-Bibliothek: verschiebt einen bestehenden Baustein auf eine
        // andere (row, col) im 9×9-Raster seines Typs — no-op, wenn die
        // Zielzelle schon von einem ANDEREN Baustein belegt ist.
        "block.move" => {
            if let (Some(id), Some(row), Some(col)) = (
                str_field(&cmd, "blockId"),
                cmd.get("row").and_then(|v| v.as_u64()),
                cmd.get("col").and_then(|v| v.as_u64()),
            ) {
                let mut proj = state.project.lock().unwrap();
                let block_type = proj
                    .blocks
                    .as_array()
                    .and_then(|arr| arr.iter().find(|b| b.get("id").and_then(|v| v.as_str()) == Some(id.as_str())))
                    .and_then(|b| b.get("type").and_then(|v| v.as_str()))
                    .map(str::to_string);
                if let Some(block_type) = block_type {
                    let occupied_by_other = proj.blocks.as_array().map(|arr| {
                        arr.iter().any(|b| {
                            b.get("id").and_then(|v| v.as_str()) != Some(id.as_str())
                                && b.get("type").and_then(|v| v.as_str()) == Some(block_type.as_str())
                                && b.get("slot").and_then(|s| s.get("row")).and_then(|v| v.as_u64()) == Some(row)
                                && b.get("slot").and_then(|s| s.get("col")).and_then(|v| v.as_u64()) == Some(col)
                        })
                    }).unwrap_or(false);
                    if !occupied_by_other {
                        if let Some(b) = proj.blocks.as_array_mut().and_then(|arr| {
                            arr.iter_mut().find(|b| b.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
                        }) {
                            b["slot"] = serde_json::json!({ "type": block_type, "row": row, "col": col });
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Generischer Skalarfeld-Setter für Baustein-Felder, die keine
        // strukturelle Array-Logik brauchen (Kanal-Override, sourceControlId,
        // baseNote, direction, gateSteps, rateSteps, velocity, …).
        // `value: null` löscht das Feld (z.B. Kanal-Override zurücksetzen).
        "block.setField" => {
            if let (Some(id), Some(field)) = (str_field(&cmd, "blockId"), str_field(&cmd, "field"))
            {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    match cmd.get("value") {
                        Some(serde_json::Value::Null) | None => {
                            if let Some(obj) = b.as_object_mut() {
                                obj.remove(&field);
                            }
                        }
                        Some(v) => b[field.clone()] = v.clone(),
                    }
                    // Arp: Tempo der Melodie bzw. "Fit bar" angefasst → Länge nachziehen.
                    if matches!(field.as_str(), "rateSteps" | "ratePulses" | "fitBar") && b.get("type").and_then(|v| v.as_str()) == Some("arp") {
                        arp_fit_length(b);
                    }
                }
                drop(proj);
                broadcast_snapshot_throttled(state);
            }
        }
        // Baustein-Raster: Länge in Takten und/oder Auflösung (Substeps pro
        // Takt) ändern. Beides sitzt am Baustein selbst (BlockBase), gilt also
        // für jede Lane, in der er steckt. Der Inhalt wandert mit — sonst
        // stünden nach einem Auflösungswechsel alle Noten auf der falschen Zeit
        // und die neuen Steps wären nicht bespielbar (`beat.toggleStep` /
        // `cc.setStepValue` fassen nur vorhandene Array-Indizes an).
        "block.setLength" => {
            if let Some(id) = str_field(&cmd, "blockId") {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    let old_spb = block_u32(b, "stepsPerBar", 16).max(1);
                    let old_bars = block_u32(b, "lengthBars", 1).max(1);
                    let new_spb = cmd
                        .get("stepsPerBar")
                        .and_then(|v| v.as_u64())
                        .map(|v| (v as u32).clamp(MIN_STEPS_PER_BAR, MAX_STEPS_PER_BAR))
                        .unwrap_or(old_spb);
                    let new_bars = cmd
                        .get("lengthBars")
                        .and_then(|v| v.as_u64())
                        .map(|v| (v as u32).clamp(1, MAX_LENGTH_BARS))
                        .unwrap_or(old_bars);
                    if (new_spb, new_bars) != (old_spb, old_bars) {
                        b["stepsPerBar"] = serde_json::json!(new_spb);
                        b["lengthBars"] = serde_json::json!(new_bars);
                        refit_block_content(b, old_spb, new_spb, new_spb * new_bars);
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Baustein-Detail (1601-Ansicht): Länge FREI in Steps, 8…128. Anders als
        // `block.setLength` (ganze Takte × Auflösung) bleibt die Auflösung des
        // Bausteins stehen und der Baustein wird ein einziger Takt aus `steps`
        // Steps: die Taktart folgt (z.B. 12 Sechzehntel = 12/16), damit die
        // Engine denselben Puls pro Step behält. Inhalt wird NICHT verschoben —
        // hinten Abgeschnittenes fällt weg, neue Steps sind leer.
        "block.setStepCount" => {
            if let (Some(id), Some(steps)) = (str_field(&cmd, "blockId"), cmd.get("steps").and_then(|v| v.as_u64())) {
                let steps = (steps as u32).clamp(MIN_STEP_COUNT, MAX_STEP_COUNT);
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    let old_spb = block_u32(b, "stepsPerBar", 16).max(1);
                    let old_ts = b.get("timeSignature").and_then(|v| v.as_str()).unwrap_or("4/4").to_string();
                    let pps = (crate::engine::pulses_per_bar(&old_ts) / old_spb).max(1);
                    // Ein Step = `pps` Pulse; ein Sechzehntel = 6. Zähler in
                    // Sechzehnteln, auf ganze gerundet.
                    let numerator = ((pps * steps) as f64 / 6.0).round().max(1.0) as u32;
                    b["stepsPerBar"] = serde_json::json!(steps);
                    b["lengthBars"] = serde_json::json!(1);
                    b["timeSignature"] = serde_json::json!(format!("{numerator}/16"));
                    refit_block_content(b, steps, steps, steps);
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Baustein-Detail (1601-Ansicht): Zufalls-Melodie. Ersetzt ALLE Noten des
        // Bausteins (s. `randseq.rs`); die UI fragt vorher nach.
        "melody.randomize" => {
            if let Some(id) = str_field(&cmd, "blockId") {
                let f = |k: &str, d: f64| cmd.get(k).and_then(|v| v.as_f64()).unwrap_or(d);
                let scale = cmd.get("scale").and_then(|v| v.as_str()).and_then(crate::scale::intervals);
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    let total = block_u32(b, "stepsPerBar", 16).max(1) * block_u32(b, "lengthBars", 1).max(1);
                    let params = crate::randseq::Params {
                        style: crate::randseq::Style::from_name(cmd.get("style").and_then(|v| v.as_str()).unwrap_or("random")),
                        low: f("low", 48.0) as i32,
                        span: (f("span", 24.0) as i32).clamp(0, 127),
                        grid: (f("grid", 1.0) as i32).clamp(1, 12),
                        root: (f("root", 0.0) as i32).rem_euclid(12) as u8,
                        scale,
                        density: f("density", 0.7),
                        accent: f("accent", 0.3),
                        tie: f("tie", 0.15),
                        seed: cmd.get("seed").and_then(|v| v.as_u64()).unwrap_or(1),
                        total_steps: total,
                    };
                    b["notes"] = serde_json::Value::Array(crate::randseq::generate(&params));
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Baustein-Detail: neue Note an einem Step hinzufügen. Ein Step kann
        // mehrere gleichzeitige Noten tragen (Akkord-Stack im Melodie-Editor,
        // wächst per "+" nach unten) — Engine/`fire_step` feuert ohnehin schon
        // alle Noten mit gleichem `step` zusammen. Adressiert wird eine Note
        // über (step, Tonhöhe); ein Duplikat an derselben Tonhöhe wird ignoriert.
        "melody.addNote" => {
            if let (Some(id), Some(step), Some(note)) = (
                str_field(&cmd, "blockId"),
                cmd.get("step").and_then(|v| v.as_u64()),
                cmd.get("note").and_then(|v| v.as_u64()),
            ) {
                let note = note.min(127);
                // Anschlag und Länge dürfen mitkommen — beim Einspielen über
                // die Piano-Rolle (`noteInput`) stehen beide schon fest, und
                // drei Kommandos je gespielter Note wären drei Snapshots.
                let velocity = cmd
                    .get("velocity")
                    .and_then(|v| v.as_u64())
                    .map(|v| v.clamp(1, 127));
                // Länge darf krumm sein (frei gezogen, nicht auf ganze Steps
                // gerastet) — die Engine rechnet sie in Pulse um.
                let length = cmd
                    .get("lengthSteps")
                    .and_then(|v| v.as_f64())
                    .map(|v| v.clamp(0.05, 512.0));
                // Versatz INNERHALB des Steps (0..1): wo genau zwischen zwei
                // Steps die Note beginnt. Nur nach hinten — die Engine kann
                // eine Note nicht früher spielen als ihren Step (kein
                // Vorlauf), ein negativer Wert würde einfach sofort klingen.
                let micro = cmd
                    .get("microTiming")
                    .and_then(|v| v.as_f64())
                    .map(|v| v.clamp(0.0, 1.0));
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if !b["notes"].is_array() {
                        b["notes"] = serde_json::json!([]);
                    }
                    if let Some(arr) = b["notes"].as_array_mut() {
                        let existing = arr.iter_mut().find(|n| {
                            n.get("step").and_then(|v| v.as_u64()) == Some(step)
                                && n.get("note").and_then(|v| v.as_u64()) == Some(note)
                        });
                        match existing {
                            // Dieselbe Tonhöhe am selben Step noch einmal
                            // gespielt: kein zweiter Eintrag (die Note gibt es
                            // nur einmal), aber mitgeschickter Anschlag/Länge
                            // schreiben die vorhandene um — beim Einspielen ist
                            // das erneute Anschlagen genau diese Absicht.
                            Some(n) => {
                                if let Some(v) = velocity {
                                    n["velocity"] = serde_json::json!(v);
                                }
                                if let Some(l) = length {
                                    n["lengthSteps"] = length_json(l);
                                }
                                if let Some(m) = micro {
                                    set_micro_timing(n, m);
                                }
                            }
                            None => {
                                let mut n = serde_json::json!({
                                    "step": step,
                                    "lengthSteps": length_json(length.unwrap_or(1.0)),
                                    "note": note,
                                    "velocity": velocity.unwrap_or(100),
                                });
                                if let Some(m) = micro {
                                    set_micro_timing(&mut n, m);
                                }
                                arr.push(n);
                            }
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Baustein-Detail: eine bestimmte Note an einem Step entfernen (Step
        // kann mehrere Noten haben — identifiziert über step+Tonhöhe).
        "melody.removeNote" => {
            if let (Some(id), Some(step), Some(note)) = (
                str_field(&cmd, "blockId"),
                cmd.get("step").and_then(|v| v.as_u64()),
                cmd.get("note").and_then(|v| v.as_u64()),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(arr) = b["notes"].as_array_mut() {
                        arr.retain(|n| {
                            !(n.get("step").and_then(|v| v.as_u64()) == Some(step)
                                && n.get("note").and_then(|v| v.as_u64()) == Some(note))
                        });
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Baustein-Detail: ALLE Noten dieses Bausteins auf einen Schlag
        // entfernen (die UI fragt vorher nach — das hier räumt ohne Rückfrage).
        "melody.clear" => {
            if let Some(id) = str_field(&cmd, "blockId") {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    b["notes"] = serde_json::json!([]);
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Baustein-Detail: Tonhöhe einer bestehenden Note am Step ändern
        // (identifiziert über die bisherige Tonhöhe). No-op, wenn die Ziel-
        // Tonhöhe am selben Step schon durch eine andere Note belegt ist.
        "melody.setNotePitch" => {
            if let (Some(id), Some(step), Some(note), Some(new_note)) = (
                str_field(&cmd, "blockId"),
                cmd.get("step").and_then(|v| v.as_u64()),
                cmd.get("note").and_then(|v| v.as_u64()),
                cmd.get("newNote").and_then(|v| v.as_u64()),
            ) {
                let new_note = new_note.min(127);
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(arr) = b["notes"].as_array_mut() {
                        let collision = arr.iter().any(|n| {
                            n.get("step").and_then(|v| v.as_u64()) == Some(step)
                                && n.get("note").and_then(|v| v.as_u64()) == Some(new_note)
                        });
                        if !collision {
                            if let Some(n) = arr.iter_mut().find(|n| {
                                n.get("step").and_then(|v| v.as_u64()) == Some(step)
                                    && n.get("note").and_then(|v| v.as_u64()) == Some(note)
                            }) {
                                n["note"] = serde_json::json!(new_note);
                            }
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Baustein-Detail: Dauer (in Steps) einer bestimmten Note am Step
        // ändern — z.B. für gehaltene Pad-/Bass-Noten statt nur kurzer
        // Stakkato-Hits (identifiziert über step+Tonhöhe).
        "melody.setNoteLength" => {
            if let (Some(id), Some(step), Some(note), Some(len)) = (
                str_field(&cmd, "blockId"),
                cmd.get("step").and_then(|v| v.as_u64()),
                cmd.get("note").and_then(|v| v.as_u64()),
                cmd.get("lengthSteps").and_then(|v| v.as_f64()),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(arr) = b["notes"].as_array_mut() {
                        if let Some(n) = arr.iter_mut().find(|n| {
                            n.get("step").and_then(|v| v.as_u64()) == Some(step)
                                && n.get("note").and_then(|v| v.as_u64()) == Some(note)
                        }) {
                            n["lengthSteps"] = length_json(len.clamp(0.05, 512.0));
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Baustein-Detail: Anschlagstärke einer bestimmten Note am Step
        // (identifiziert über step+Tonhöhe). Untergrenze 1, nicht 0: eine Note
        // mit Velocity 0 IST auf dem Draht ein Note-Off — sie würde gar nicht
        // klingen, und zum Entfernen gibt es `melody.removeNote`.
        "melody.setNoteVelocity" => {
            if let (Some(id), Some(step), Some(note), Some(vel)) = (
                str_field(&cmd, "blockId"),
                cmd.get("step").and_then(|v| v.as_u64()),
                cmd.get("note").and_then(|v| v.as_u64()),
                cmd.get("velocity").and_then(|v| v.as_u64()),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(arr) = b["notes"].as_array_mut() {
                        if let Some(n) = arr.iter_mut().find(|n| {
                            n.get("step").and_then(|v| v.as_u64()) == Some(step)
                                && n.get("note").and_then(|v| v.as_u64()) == Some(note)
                        }) {
                            n["velocity"] = serde_json::json!(vel.clamp(1, 127));
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot_throttled(state);
            }
        }
        // Baustein-Detail: eine Tonhöhe live anspielen (Klaviatur am Rand der
        // Piano-Rolle). Läuft — wie die Live-Controls — an der Engine vorbei
        // direkt auf den Port, verändert also NICHTS am Projekt: kein
        // Snapshot, kein Autosave, nur Note-On/Note-Off.
        "block.previewNote" => {
            if let (Some(id), Some(note), Some(on)) = (
                str_field(&cmd, "blockId"),
                cmd.get("note").and_then(|v| v.as_u64()),
                cmd.get("on").and_then(|v| v.as_bool()),
            ) {
                let note = note.min(127) as u8;
                let vel = cmd
                    .get("velocity")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(100)
                    .clamp(1, 127) as u8;
                let proj = state.project.lock().unwrap();
                if let Some((port, ch)) = block_preview_target(&proj, &id) {
                    let bytes = if on {
                        vec![0x90 | (ch - 1), note, vel]
                    } else {
                        vec![0x80 | (ch - 1), note, 0]
                    };
                    state.clock.send(ClockCommand::Midi(port, bytes));
                }
            }
        }
        // Baustein-Detail: „▶ Play" — den offenen Baustein einmal oder in
        // Schleife abspielen, unabhängig vom Transport und ohne dass er in
        // einer Lane stecken muss (s. `Engine::start_block_preview`).
        "block.play" => {
            if let Some(id) = str_field(&cmd, "blockId") {
                let looping = cmd.get("loop").and_then(|v| v.as_bool()).unwrap_or(false);
                state.clock.send(ClockCommand::PlayBlockPreview(id, looping));
            }
        }
        // „■ Stop" bzw. Editor geschlossen: eine laufende Baustein-Vorschau
        // sofort beenden.
        "block.stopPreview" => {
            state.clock.send(ClockCommand::StopBlockPreview);
        }
        // MIDI-Dateien: Bibliothek auflisten (`midi.files`), eine Datei mit allen
        // Noten zum Auswählen öffnen (`midi.file`).
        "midi.list" => {
            let _ = state.events.send(serde_json::json!({
                "t": "midi.files",
                "files": midifile::list(&state.data_dir),
            }));
        }
        "midi.open" => {
            if let Some(file) = str_field(&cmd, "file") {
                let evt = match midifile::open(&state.data_dir, &file) {
                    Ok(p) => midifile::to_event(&file, &p),
                    Err(message) => serde_json::json!({ "t": "midi.error", "file": file, "message": message }),
                };
                let _ = state.events.send(evt);
            }
        }
        // Ausschnitt einer MIDI-Datei als Melodie-Baustein. Ohne `blockId` wird
        // ein neuer Baustein im nächsten freien Melodie-Feld angelegt, mit
        // `blockId` bekommt ein vorhandener (Probe-)Baustein den neuen Inhalt.
        // `listen` startet danach gleich die Vorschau (wie "▶ Play" im Editor).
        "midi.toBlock" => handle_midi_to_block(state, &cmd),
        // Acid-Pattern für den Behringer TD-3 als Melodie-Baustein (Entwurf).
        "td3.toBlock" => handle_td3_to_block(state, &cmd),
        // Baustein-Detail: Step einer Beat-Line an/aus (velocity 0/100).
        "beat.toggleStep" => {
            if let (Some(id), Some(line_id), Some(step)) = (
                str_field(&cmd, "blockId"),
                str_field(&cmd, "lineId"),
                cmd.get("step").and_then(|v| v.as_u64()),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(line) = find_beat_line_mut(b, &line_id) {
                        if let Some(s) = line["steps"].as_array_mut().and_then(|a| a.get_mut(step as usize)) {
                            let on = s.get("velocity").and_then(|v| v.as_u64()).unwrap_or(0) > 0;
                            s["velocity"] = serde_json::json!(if on { 0 } else { 100 });
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "beat.setLineMuted" => {
            if let (Some(id), Some(line_id), Some(muted)) = (
                str_field(&cmd, "blockId"),
                str_field(&cmd, "lineId"),
                cmd.get("muted").and_then(|v| v.as_bool()),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(line) = find_beat_line_mut(b, &line_id) {
                        line["muted"] = serde_json::json!(muted);
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Anzeigename einer Drum-Line (z.B. "Kick" → "808"). Rein kosmetisch,
        // die Engine liest für diese Line nur `note`/`steps`/`muted`.
        "beat.setLineName" => {
            if let (Some(id), Some(line_id), Some(name)) = (
                str_field(&cmd, "blockId"),
                str_field(&cmd, "lineId"),
                str_field(&cmd, "name"),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(line) = find_beat_line_mut(b, &line_id) {
                        line["name"] = serde_json::json!(name);
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Welche MIDI-Note diese Drum-Line schickt (0–127). Der Engine-Zweig für
        // Beat liest `line.note` direkt (s. `compile_block`), also reicht das
        // Umschreiben im Projekt.
        "beat.setLineNote" => {
            if let (Some(id), Some(line_id), Some(note)) = (
                str_field(&cmd, "blockId"),
                str_field(&cmd, "lineId"),
                cmd.get("note").and_then(|v| v.as_u64()),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(line) = find_beat_line_mut(b, &line_id) {
                        line["note"] = serde_json::json!(note.min(127));
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Euklidischen Rhythmus-Generator einer Beat-Line setzen (ersetzt die
        // manuellen Step-An/Aus, solange `enabled` — Velocities bleiben aber
        // Quelle für die Lautstärke, s. `compile_block`s "beat"-Zweig).
        "beat.setEuclid" => {
            if let (Some(id), Some(line_id), Some(euclid)) = (
                str_field(&cmd, "blockId"),
                str_field(&cmd, "lineId"),
                cmd.get("euclid").cloned(),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(line) = find_beat_line_mut(b, &line_id) {
                        line["euclid"] = euclid;
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Choke-Gruppe einer Beat-Line setzen/lösen (`chokeGroup: null` löst
        // sie) — Lines derselben Gruppe schneiden sich beim Auslösen
        // gegenseitig ab (Hihat open/closed), s. `Engine::choke`.
        "beat.setChokeGroup" => {
            if let (Some(id), Some(line_id)) = (str_field(&cmd, "blockId"), str_field(&cmd, "lineId")) {
                let choke_group = cmd.get("chokeGroup").and_then(|v| v.as_u64());
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(line) = find_beat_line_mut(b, &line_id) {
                        match choke_group {
                            Some(g) => line["chokeGroup"] = serde_json::json!(g),
                            None => {
                                if let Some(obj) = line.as_object_mut() {
                                    obj.remove("chokeGroup");
                                }
                            }
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Chord-Detail: Note bei (step, note) im Akkord an diesem Step an/aus.
        // Gleiches Piano-Roll-Grid wie Melodie, aber mehrere Noten pro Step
        // (ChordEvent.notes) statt einzelner MelodyNote-Einträge.
        "chord.toggleNote" => {
            if let (Some(id), Some(step), Some(note)) = (
                str_field(&cmd, "blockId"),
                cmd.get("step").and_then(|v| v.as_u64()),
                cmd.get("note").and_then(|v| v.as_u64()),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if !b["chords"].is_array() {
                        b["chords"] = serde_json::json!([]);
                    }
                    if let Some(arr) = b["chords"].as_array_mut() {
                        let idx = arr.iter().position(|c| c.get("step").and_then(|v| v.as_u64()) == Some(step));
                        if let Some(i) = idx {
                            let notes = arr[i]["notes"].as_array_mut().unwrap();
                            let ni = notes.iter().position(|n| n.as_u64() == Some(note));
                            match ni {
                                Some(j) => {
                                    notes.remove(j);
                                }
                                None => notes.push(serde_json::json!(note)),
                            }
                            if arr[i]["notes"].as_array().map(|a| a.is_empty()).unwrap_or(false) {
                                arr.remove(i);
                            }
                        } else {
                            arr.push(serde_json::json!({
                                "step": step,
                                "lengthSteps": 1,
                                "notes": [note],
                                "velocity": 100,
                            }));
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Arp: "Quadrate" (`chordNotes`, Tonhöhen, Reihenfolge = Identität,
        // Duplikate erlaubt) und die Melodie (`pattern`, Indizes auf die
        // Quadrate, -1 = Pause) sind getrennte Dinge. Eine Tonhöhen-Änderung
        // am Quadrat zieht jede Melodie-Stelle mit, die darauf zeigt — auch
        // während des Spielens (broadcast_snapshot → Engine-Rebuild).
        "arp.addSquare" => {
            if let Some(id) = str_field(&cmd, "blockId") {
                let note = cmd.get("note").and_then(|v| v.as_i64());
                with_arp(state, &id, |squares, _| {
                    // Ohne Wunschton: zwei Halbtöne über dem letzten Quadrat.
                    let n = note
                        .unwrap_or_else(|| squares.last().map(|&l| l as i64 + 2).unwrap_or(60))
                        .clamp(0, 127);
                    if squares.len() < MAX_ARP_SQUARES {
                        squares.push(n);
                    }
                });
            }
        }
        "arp.setSquare" | "arp.shiftSquare" => {
            if let (Some(id), Some(i)) = (
                str_field(&cmd, "blockId"),
                cmd.get("index").and_then(|v| v.as_u64()),
            ) {
                let note = cmd.get("note").and_then(|v| v.as_i64());
                let delta = cmd.get("delta").and_then(|v| v.as_i64());
                let fine = cmd.get("fine").and_then(|v| v.as_bool()).unwrap_or(false);
                with_arp_scaled(state, &id, |squares, _, scale| {
                    let scale = if fine { None } else { scale }; // Halbtonschritt trotz Skala
                    if let Some(cur) = squares.get_mut(i as usize) {
                        let next = match (note, delta) {
                            (Some(n), _) => n,
                            (None, Some(d)) => arp_step_pitch(*cur, d, scale),
                            _ => *cur,
                        };
                        *cur = next.clamp(0, 127);
                    }
                });
            }
        }
        // Quadrat löschen: seine Melodie-Stellen werden Pausen, die Indizes
        // dahinter rücken nach.
        "arp.removeSquare" => {
            if let (Some(id), Some(i)) = (
                str_field(&cmd, "blockId"),
                cmd.get("index").and_then(|v| v.as_u64()),
            ) {
                let i = i as i64;
                with_arp(state, &id, |squares, pattern| {
                    if (i as usize) < squares.len() {
                        squares.remove(i as usize);
                        for p in pattern.iter_mut() {
                            if *p == i {
                                *p = -1;
                            } else if *p > i {
                                *p -= 1;
                            }
                        }
                    }
                });
            }
        }
        // Melodie-Stelle setzen (`square` = Index oder -1 für Pause); `index`
        // == Länge hängt eine neue Stelle an.
        "arp.setStep" => {
            if let (Some(id), Some(i), Some(sq)) = (
                str_field(&cmd, "blockId"),
                cmd.get("index").and_then(|v| v.as_u64()),
                cmd.get("square").and_then(|v| v.as_i64()),
            ) {
                with_arp(state, &id, |squares, pattern| arp_set_step(squares, pattern, i as usize, sq));
            }
        }
        // Einspielen von einem MIDI-Eingang: Quadrat mit dieser Tonhöhe suchen
        // (sonst ein neues anlegen) und die Melodie-Stelle `index` darauf
        // setzen — ein Schritt, damit schnell gespielte Noten nicht auf einem
        // veralteten Quadrat-Index landen.
        "arp.playIn" => {
            if let (Some(id), Some(i), Some(note)) = (
                str_field(&cmd, "blockId"),
                cmd.get("index").and_then(|v| v.as_u64()),
                cmd.get("note").and_then(|v| v.as_i64()),
            ) {
                with_arp(state, &id, |squares, pattern| arp_play_in(squares, pattern, i as usize, note));
            }
        }
        // Pfeile an EINER Melodie-Stelle: nur diese Stelle wird um `delta`
        // Halbtöne verschoben (s. `arp_shift_step`) — im Gegensatz zu
        // `arp.shiftSquare`, das jede Stelle auf dem Quadrat mitzieht.
        "arp.shiftStep" => {
            if let (Some(id), Some(i), Some(delta)) = (
                str_field(&cmd, "blockId"),
                cmd.get("index").and_then(|v| v.as_u64()),
                cmd.get("delta").and_then(|v| v.as_i64()),
            ) {
                let fine = cmd.get("fine").and_then(|v| v.as_bool()).unwrap_or(false);
                with_arp_scaled(state, &id, |squares, pattern, scale| {
                    arp_shift_step(squares, pattern, i as usize, delta, if fine { None } else { scale })
                });
            }
        }
        // Anschläge (Ratchet) EINER Melodie-Stelle, 1..10.
        "arp.setStepRepeats" => {
            if let (Some(id), Some(i), Some(n)) = (
                str_field(&cmd, "blockId"),
                cmd.get("index").and_then(|v| v.as_u64()),
                cmd.get("repeats").and_then(|v| v.as_u64()),
            ) {
                with_arp_reps(state, &id, |reps, len| {
                    if (i as usize) < len {
                        reps.resize(len, 1);
                        reps[i as usize] = n.clamp(1, 10);
                    }
                });
            }
        }
        // Letzte Melodie-Stelle weg (`index` fehlt) oder die an `index`.
        "arp.removeStep" => {
            if let Some(id) = str_field(&cmd, "blockId") {
                let index = cmd.get("index").and_then(|v| v.as_u64());
                edit_arp_reps(state, &id, |reps| match index {
                    Some(i) if (i as usize) < reps.len() => {
                        reps.remove(i as usize);
                    }
                    Some(_) => {}
                    None => {
                        reps.pop();
                    }
                });
                with_arp(state, &id, |_, pattern| match index {
                    Some(i) if (i as usize) < pattern.len() => {
                        pattern.remove(i as usize);
                    }
                    Some(_) => {}
                    None => {
                        pattern.pop();
                    }
                });
            }
        }
        // Zufällige Melodie aus den vorhandenen Quadraten (Seed kommt von der UI).
        "arp.randomize" => {
            if let Some(id) = str_field(&cmd, "blockId") {
                let seed = cmd.get("seed").and_then(|v| v.as_u64()).unwrap_or(1);
                edit_arp_reps(state, &id, |reps| reps.clear()); // neue Melodie, neue (keine) Wiederholungen
                with_arp_scaled(state, &id, |squares, pattern, scale| arp_randomize(squares, pattern, scale, seed));
            }
        }
        "arp.clearSteps" => {
            if let Some(id) = str_field(&cmd, "blockId") {
                edit_arp_reps(state, &id, |reps| reps.clear());
                with_arp(state, &id, |_, pattern| pattern.clear());
            }
        }
        // Walker-Detail: welche Wand (unten/oben) des Käfigs verschieben.
        "walker.setBorder" => {
            if let (Some(id), Some(which), Some(note)) = (
                str_field(&cmd, "blockId"),
                str_field(&cmd, "which"),
                cmd.get("note").and_then(|v| v.as_u64()),
            ) {
                let field = if which == "high" { "borderHigh" } else { "borderLow" };
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    b[field] = serde_json::json!(note);
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Walker-Detail: neue Node hinzufügen — Reihenfolge/Abstand zu
        // Nachbarn/Wänden stellt der Editor beim Setzen von `startNote` her
        // (s. `WalkerEditor`); die Engine sortiert Nodes beim Kompilieren
        // ohnehin nach aktueller Tonhöhe.
        "walker.addNode" => {
            if let (Some(id), Some(start_note)) = (
                str_field(&cmd, "blockId"),
                cmd.get("startNote").and_then(|v| v.as_u64()),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if !b["nodes"].is_array() {
                        b["nodes"] = serde_json::json!([]);
                    }
                    if let Some(arr) = b["nodes"].as_array_mut() {
                        arr.push(serde_json::json!({
                            "id": uuid::Uuid::new_v4().to_string(),
                            "startNote": start_note,
                            "stepSemitones": 1,
                            "intervalBars": 1,
                            "mode": "sequential",
                            "startDirection": "up",
                        }));
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "walker.removeNode" => {
            if let (Some(id), Some(node_id)) = (str_field(&cmd, "blockId"), str_field(&cmd, "nodeId")) {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(arr) = b["nodes"].as_array_mut() {
                        arr.retain(|n| n.get("id").and_then(|v| v.as_str()) != Some(node_id.as_str()));
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Generischer Feld-Setter EINER Node (startNote/stepSemitones/
        // intervalBars/mode/startDirection) — spiegelt `block.setField`, nur
        // adressiert über (blockId, nodeId) statt nur blockId.
        "walker.setNodeField" => {
            if let (Some(id), Some(node_id), Some(field)) = (
                str_field(&cmd, "blockId"),
                str_field(&cmd, "nodeId"),
                str_field(&cmd, "field"),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(arr) = b["nodes"].as_array_mut() {
                        if let Some(n) = arr
                            .iter_mut()
                            .find(|n| n.get("id").and_then(|v| v.as_str()) == Some(node_id.as_str()))
                        {
                            match cmd.get("value") {
                                Some(serde_json::Value::Null) | None => {
                                    if let Some(obj) = n.as_object_mut() {
                                        obj.remove(&field);
                                    }
                                }
                                Some(v) => n[field] = v.clone(),
                            }
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot_throttled(state);
            }
        }
        // CC-Detail: Layer-Verwaltung (mehrere Layer, "von unten nach oben
        // kombiniert" — LFO/Envelope/Ramp/Random/Stepped, siehe CcLayer im
        // Modell). Werte in Layern sind IMMER 0..1 normiert (nicht 0-127) —
        // die endgültige Skalierung auf outMin..outMax passiert erst beim
        // Zusammensetzen der Layer (Engine, folgt später).
        "cc.addLayer" => {
            if let (Some(id), Some(kind)) = (str_field(&cmd, "blockId"), str_field(&cmd, "kind")) {
                let steps = cmd.get("steps").and_then(|v| v.as_u64()).unwrap_or(16) as usize;
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if !b["layers"].is_array() {
                        b["layers"] = serde_json::json!([]);
                    }
                    if let Some(layer) = default_cc_layer(&kind, steps) {
                        if let Some(arr) = b["layers"].as_array_mut() {
                            arr.push(layer);
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "cc.removeLayer" => {
            if let (Some(id), Some(layer_id)) = (str_field(&cmd, "blockId"), str_field(&cmd, "layerId")) {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(arr) = b["layers"].as_array_mut() {
                        arr.retain(|l| l.get("id").and_then(|v| v.as_str()) != Some(layer_id.as_str()));
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "cc.moveLayer" => {
            if let (Some(id), Some(layer_id), Some(dir)) = (
                str_field(&cmd, "blockId"),
                str_field(&cmd, "layerId"),
                str_field(&cmd, "dir"),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(arr) = b["layers"].as_array_mut() {
                        if let Some(i) = arr.iter().position(|l| l.get("id").and_then(|v| v.as_str()) == Some(layer_id.as_str())) {
                            let j = if dir == "up" { i.checked_sub(1) } else { (i + 1 < arr.len()).then_some(i + 1) };
                            if let Some(j) = j {
                                arr.swap(i, j);
                            }
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Patcht beliebige Skalarfelder eines Layers (enabled/combine/depth/
        // offset/waveform/rateBars/phase/from/to/everySteps/smooth, …).
        "cc.updateLayer" => {
            if let (Some(id), Some(layer_id), Some(patch)) = (
                str_field(&cmd, "blockId"),
                str_field(&cmd, "layerId"),
                cmd.get("patch").cloned(),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(layer) = find_cc_layer_mut(b, &layer_id) {
                        if let (Some(obj), Some(patch_obj)) = (layer.as_object_mut(), patch.as_object()) {
                            for (k, v) in patch_obj {
                                // Gezeichnete LFO-Kontur: Länge deckeln, Werte auf 0..1.
                                if k == "shape" {
                                    if let Some(arr) = v.as_array() {
                                        let clean: Vec<serde_json::Value> = arr
                                            .iter()
                                            .take(256)
                                            .filter_map(|n| n.as_f64())
                                            .map(|n| serde_json::json!(n.clamp(0.0, 1.0)))
                                            .collect();
                                        obj.insert(k.clone(), serde_json::Value::Array(clean));
                                    }
                                    continue;
                                }
                                obj.insert(k.clone(), v.clone());
                            }
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot_throttled(state);
            }
        }
        "cc.setStepValue" => {
            if let (Some(id), Some(layer_id), Some(step), Some(value)) = (
                str_field(&cmd, "blockId"),
                str_field(&cmd, "layerId"),
                cmd.get("step").and_then(|v| v.as_u64()),
                cmd.get("value").and_then(|v| v.as_f64()),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(layer) = find_cc_layer_mut(b, &layer_id) {
                        if let Some(values) = layer["values"].as_array_mut() {
                            if let Some(slot) = values.get_mut(step as usize) {
                                *slot = serde_json::json!(value.clamp(0.0, 1.0));
                            }
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot_throttled(state);
            }
        }
        // Envelope-Layer: Punkt bei `step` anlegen/ändern/löschen (value=null → löschen).
        "cc.setEnvelopePoint" => {
            if let (Some(id), Some(layer_id), Some(step)) = (
                str_field(&cmd, "blockId"),
                str_field(&cmd, "layerId"),
                cmd.get("step").and_then(|v| v.as_u64()),
            ) {
                let value = cmd.get("value").and_then(|v| v.as_f64());
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if let Some(layer) = find_cc_layer_mut(b, &layer_id) {
                        if !layer["points"].is_array() {
                            layer["points"] = serde_json::json!([]);
                        }
                        if let Some(arr) = layer["points"].as_array_mut() {
                            let idx = arr.iter().position(|p| p.get("step").and_then(|v| v.as_u64()) == Some(step));
                            match (idx, value) {
                                (Some(i), Some(v)) => arr[i]["value"] = serde_json::json!(v.clamp(0.0, 1.0)),
                                (Some(i), None) => {
                                    arr.remove(i);
                                }
                                (None, Some(v)) => arr.push(serde_json::json!({ "step": step, "value": v.clamp(0.0, 1.0) })),
                                (None, None) => {}
                            }
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot_throttled(state);
            }
        }
        // ProgramChange-Detail: Event bei `step` anlegen/ändern/löschen (program=null → löschen).
        "programChange.setEvent" => {
            if let (Some(id), Some(step)) =
                (str_field(&cmd, "blockId"), cmd.get("step").and_then(|v| v.as_u64()))
            {
                let program = cmd.get("program").and_then(|v| v.as_u64());
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if !b["events"].is_array() {
                        b["events"] = serde_json::json!([]);
                    }
                    if let Some(arr) = b["events"].as_array_mut() {
                        let idx = arr.iter().position(|e| e.get("atStep").and_then(|v| v.as_u64()) == Some(step));
                        match (idx, program) {
                            (Some(i), Some(p)) => arr[i]["program"] = serde_json::json!(p.min(127)),
                            (Some(i), None) => {
                                arr.remove(i);
                            }
                            (None, Some(p)) => arr.push(serde_json::json!({ "atStep": step, "program": p.min(127) })),
                            (None, None) => {}
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // PatternShift-Detail: Nachricht bei `step` anlegen/ändern/löschen (kind=null → löschen).
        "patternShift.setEvent" => {
            if let (Some(id), Some(step)) =
                (str_field(&cmd, "blockId"), cmd.get("step").and_then(|v| v.as_u64()))
            {
                let kind = str_field(&cmd, "kind");
                let data1 = cmd.get("data1").and_then(|v| v.as_u64());
                let data2 = cmd.get("data2").and_then(|v| v.as_u64());
                let mut proj = state.project.lock().unwrap();
                if let Some(b) = find_block_mut(&mut proj, &id) {
                    if !b["messages"].is_array() {
                        b["messages"] = serde_json::json!([]);
                    }
                    if let Some(arr) = b["messages"].as_array_mut() {
                        let idx = arr.iter().position(|m| m.get("atStep").and_then(|v| v.as_u64()) == Some(step));
                        match (idx, &kind) {
                            (Some(i), Some(k)) => {
                                arr[i]["kind"] = serde_json::json!(k);
                                arr[i]["data1"] = serde_json::json!(data1.unwrap_or(0).min(127));
                                if let Some(d2) = data2 {
                                    arr[i]["data2"] = serde_json::json!(d2.min(127));
                                } else if let Some(o) = arr[i].as_object_mut() {
                                    o.remove("data2");
                                }
                            }
                            (Some(i), None) => {
                                arr.remove(i);
                            }
                            (None, Some(k)) => {
                                let mut msg = serde_json::json!({
                                    "atStep": step,
                                    "kind": k,
                                    "data1": data1.unwrap_or(0).min(127),
                                });
                                if let Some(d2) = data2 {
                                    msg["data2"] = serde_json::json!(d2.min(127));
                                }
                                arr.push(msg);
                            }
                            (None, None) => {}
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "lane.addBlock" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                {
                    let mut proj = state.project.lock().unwrap();
                    let role = proj.devices.iter().find_map(|d| {
                        d.lanes
                            .iter()
                            .find(|l| l.id == lane_id)
                            .map(|l| l.role.clone())
                    });
                    if let Some(role) = role {
                        if let Some(mut block) = default_block_for(&role) {
                            if let Some((row, col)) = next_free_slot(&proj.blocks, &role) {
                                block["slot"] =
                                    serde_json::json!({ "type": role, "row": row, "col": col });
                                let bid = block
                                    .get("id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or_default()
                                    .to_string();
                                if let Some(arr) = proj.blocks.as_array_mut() {
                                    arr.push(block);
                                }
                                for d in proj.devices.iter_mut() {
                                    if let Some(l) = d.lanes.iter_mut().find(|l| l.id == lane_id) {
                                        if let Some(sl) = l.slots.as_array_mut() {
                                            sl.push(demo_slot(&bid));
                                        }
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                broadcast_snapshot(state);
            }
        }
        // Fügt einen BESTEHENDEN Baustein aus der projektweiten Bibliothek als
        // neuen Slot in eine Lane ein — anders als `lane.addBlock`, das immer
        // einen frischen Baustein anlegt. Nur erlaubt, wenn Baustein-Typ und
        // Lane-Rolle übereinstimmen.
        "laneSlot.add" => {
            if let (Some(lane_id), Some(block_id)) = (str_field(&cmd, "laneId"), str_field(&cmd, "blockId")) {
                let mut proj = state.project.lock().unwrap();
                let role = proj.devices.iter().find_map(|d| {
                    d.lanes
                        .iter()
                        .find(|l| l.id == lane_id)
                        .map(|l| l.role.clone())
                });
                if let Some(role) = role {
                    let block_matches = proj
                        .blocks
                        .as_array()
                        .map(|arr| {
                            arr.iter().any(|b| {
                                b.get("id").and_then(|v| v.as_str()) == Some(block_id.as_str())
                                    && b.get("type").and_then(|v| v.as_str()) == Some(role.as_str())
                            })
                        })
                        .unwrap_or(false);
                    if block_matches {
                        for d in proj.devices.iter_mut() {
                            if let Some(l) = d.lanes.iter_mut().find(|l| l.id == lane_id) {
                                if let Some(sl) = l.slots.as_array_mut() {
                                    sl.push(demo_slot(&block_id));
                                }
                                break;
                            }
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Per-Slot-Felder — jede Lane kann denselben Baustein mehrfach mit
        // unterschiedlichem Transpose/Speed/Loop einsetzen, daher hängen
        // diese drei am Slot (laneId+slotId), nicht am Baustein selbst.
        "block.setTranspose" => {
            if let (Some(lane_id), Some(slot_id), Some(transpose)) = (
                str_field(&cmd, "laneId"),
                str_field(&cmd, "slotId"),
                cmd.get("transpose").and_then(|v| v.as_i64()),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(lane) = find_lane_mut(&mut proj, &lane_id) {
                    if let Some(arr) = lane.slots.as_array_mut() {
                        if let Some(slot) = arr.iter_mut().find(|s| s.get("id").and_then(|v| v.as_str()) == Some(slot_id.as_str())) {
                            slot["transpose"] = serde_json::json!(transpose);
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "block.setSpeed" => {
            if let (Some(lane_id), Some(slot_id), Some(speed)) = (
                str_field(&cmd, "laneId"),
                str_field(&cmd, "slotId"),
                cmd.get("speed").and_then(|v| v.as_f64()),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(lane) = find_lane_mut(&mut proj, &lane_id) {
                    if let Some(arr) = lane.slots.as_array_mut() {
                        if let Some(slot) = arr.iter_mut().find(|s| s.get("id").and_then(|v| v.as_str()) == Some(slot_id.as_str())) {
                            slot["speed"] = serde_json::json!(speed);
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "block.setLoop" => {
            if let (Some(lane_id), Some(slot_id), Some(loop_mode)) = (
                str_field(&cmd, "laneId"),
                str_field(&cmd, "slotId"),
                str_field(&cmd, "loop"),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(lane) = find_lane_mut(&mut proj, &lane_id) {
                    if let Some(arr) = lane.slots.as_array_mut() {
                        if let Some(slot) = arr.iter_mut().find(|s| s.get("id").and_then(|v| v.as_str()) == Some(slot_id.as_str())) {
                            slot["loopMode"] = serde_json::json!(loop_mode);
                            if let Some(count) = cmd.get("count").and_then(|v| v.as_i64()) {
                                slot["loopCount"] = serde_json::json!(count);
                            }
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Tauscht den Baustein eines bestehenden Slots aus — Slot-ID und
        // Slot-Felder (transpose/speed/loopMode) bleiben erhalten, nur
        // blockId wechselt. Gleiche Validierung wie laneSlot.add (Typ muss
        // zur Lane-Rolle passen).
        "laneSlot.setBlock" => {
            if let (Some(lane_id), Some(slot_id), Some(block_id)) = (
                str_field(&cmd, "laneId"),
                str_field(&cmd, "slotId"),
                str_field(&cmd, "blockId"),
            ) {
                let mut proj = state.project.lock().unwrap();
                let role = proj.devices.iter().find_map(|d| {
                    d.lanes
                        .iter()
                        .find(|l| l.id == lane_id)
                        .map(|l| l.role.clone())
                });
                if let Some(role) = role {
                    let block_matches = proj
                        .blocks
                        .as_array()
                        .map(|arr| {
                            arr.iter().any(|b| {
                                b.get("id").and_then(|v| v.as_str()) == Some(block_id.as_str())
                                    && b.get("type").and_then(|v| v.as_str()) == Some(role.as_str())
                            })
                        })
                        .unwrap_or(false);
                    if block_matches {
                        for d in proj.devices.iter_mut() {
                            if let Some(l) = d.lanes.iter_mut().find(|l| l.id == lane_id) {
                                if let Some(sl) = l.slots.as_array_mut() {
                                    if let Some(slot) = sl.iter_mut().find(|s| {
                                        s.get("id").and_then(|v| v.as_str()) == Some(slot_id.as_str())
                                    }) {
                                        slot["blockId"] = serde_json::json!(block_id);
                                    }
                                }
                                break;
                            }
                        }
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "laneSlot.remove" => {
            if let (Some(lane_id), Some(slot_id)) = (str_field(&cmd, "laneId"), str_field(&cmd, "slotId")) {
                let mut proj = state.project.lock().unwrap();
                if let Some(lane) = find_lane_mut(&mut proj, &lane_id) {
                    if let Some(arr) = lane.slots.as_array_mut() {
                        arr.retain(|s| s.get("id").and_then(|v| v.as_str()) != Some(slot_id.as_str()));
                    }
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // Bausteinkette einer Lane umsortieren (Kachel nach links/rechts
        // schieben). `orderedSlotIds` gibt die neue Reihenfolge vor; nicht
        // gelistete Slots hängen sich in bisheriger Reihenfolge hinten an.
        "laneSlot.reorder" => {
            if let Some(lane_id) = str_field(&cmd, "laneId") {
                let ordered: Vec<String> = cmd
                    .get("orderedSlotIds")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                    .unwrap_or_default();
                if !ordered.is_empty() {
                    let mut proj = state.project.lock().unwrap();
                    if let Some(lane) = find_lane_mut(&mut proj, &lane_id) {
                        if let Some(arr) = lane.slots.as_array_mut() {
                            let rank = |s: &serde_json::Value| -> usize {
                                s.get("id")
                                    .and_then(|v| v.as_str())
                                    .and_then(|id| ordered.iter().position(|o| o == id))
                                    .unwrap_or(usize::MAX)
                            };
                            arr.sort_by_key(rank);
                        }
                    }
                    drop(proj);
                    broadcast_snapshot(state);
                }
            }
        }
        // ── Routing-Hub (externe Controller on-the-fly auf Devices routen) ──
        // `project.routing` ist getippter Rust (s. model.rs), nicht rohes
        // JSON wie blocks/scenes/songs — die eingehende MIDI-Weiterleitung
        // (`AppState::forward_via_routing`) braucht echte Feld-für-Feld-Logik
        // bei JEDER Nachricht, das lohnt den Umweg von Anfang an.
        "routing.addSource" => {
            if let Some(mut source) =
                cmd.get("source").and_then(|v| serde_json::from_value::<crate::model::MidiInputSource>(v.clone()).ok())
            {
                source.id = uuid::Uuid::new_v4().to_string();
                state.project.lock().unwrap().routing.sources.push(source);
                broadcast_snapshot(state);
            }
        }
        "routing.updateSource" => {
            if let Some(source) =
                cmd.get("source").and_then(|v| serde_json::from_value::<crate::model::MidiInputSource>(v.clone()).ok())
            {
                let mut proj = state.project.lock().unwrap();
                if let Some(s) = proj.routing.sources.iter_mut().find(|s| s.id == source.id) {
                    *s = source;
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "routing.removeSource" => {
            if let Some(id) = str_field(&cmd, "sourceId") {
                let mut proj = state.project.lock().unwrap();
                proj.routing.sources.retain(|s| s.id != id);
                // Verwaiste Routen (Quelle gelöscht) gleich mit aufräumen —
                // sonst zeigen sie auf nichts mehr und blieben als Geister stehen.
                proj.routing.routes.retain(|r| r.source_id != id);
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "routing.addRoute" => {
            if let Some(mut route) =
                cmd.get("route").and_then(|v| serde_json::from_value::<crate::model::MidiRoute>(v.clone()).ok())
            {
                route.id = uuid::Uuid::new_v4().to_string();
                state.project.lock().unwrap().routing.routes.push(route);
                broadcast_snapshot(state);
            }
        }
        "routing.updateRoute" => {
            if let Some(route) =
                cmd.get("route").and_then(|v| serde_json::from_value::<crate::model::MidiRoute>(v.clone()).ok())
            {
                let mut proj = state.project.lock().unwrap();
                if let Some(r) = proj.routing.routes.iter_mut().find(|r| r.id == route.id) {
                    *r = route;
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "routing.removeRoute" => {
            if let Some(id) = str_field(&cmd, "routeId") {
                let mut proj = state.project.lock().unwrap();
                proj.routing.routes.retain(|r| r.id != id);
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "routing.setRouteEnabled" => {
            if let (Some(id), Some(enabled)) =
                (str_field(&cmd, "routeId"), cmd.get("enabled").and_then(|v| v.as_bool()))
            {
                let mut proj = state.project.lock().unwrap();
                if let Some(r) = proj.routing.routes.iter_mut().find(|r| r.id == id) {
                    r.enabled = enabled;
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // ── Dashboard „Keys links" (Controller → Synth, schnell umhängbar) ──
        // Eigenes, schlankes Modell (`model::KeyLink`) — die eingehende
        // Note-Weiterleitung (`AppState::forward_key_links`) läuft bei JEDER
        // MIDI-Nachricht, das lohnt getippten Rust statt rohem JSON.
        "keyLink.add" => {
            let port = str_field(&cmd, "port").unwrap_or_default();
            let device_id = str_field(&cmd, "deviceId").unwrap_or_default();
            // Ziel ist ENTWEDER ein Device (Noten durchreichen) ODER eine Lane
            // (Taste steuert deren Transpose, s. `KeyLink::lane_id`).
            let lane_id = str_field(&cmd, "laneId").filter(|l| !l.is_empty());
            if !port.is_empty() && (!device_id.is_empty() || lane_id.is_some()) {
                let mut proj = state.project.lock().unwrap();
                proj.key_links.push(crate::model::KeyLink {
                    id: uuid::Uuid::new_v4().to_string(),
                    port,
                    device_id: if lane_id.is_some() { String::new() } else { device_id },
                    lane_id,
                    root_note: None,
                    enabled: true,
                    channel: None,
                    transpose: None,
                    scale: None,
                    x: cmd.get("x").and_then(|v| v.as_f64()).unwrap_or(24.0),
                    y: cmd.get("y").and_then(|v| v.as_f64()).unwrap_or(24.0),
                });
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "keyLink.update" => {
            if let Some(link) =
                cmd.get("link").and_then(|v| serde_json::from_value::<crate::model::KeyLink>(v.clone()).ok())
            {
                let mut proj = state.project.lock().unwrap();
                if let Some(l) = proj.key_links.iter_mut().find(|l| l.id == link.id) {
                    *l = link;
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "keyLink.setEnabled" => {
            if let (Some(id), Some(enabled)) =
                (str_field(&cmd, "linkId"), cmd.get("enabled").and_then(|v| v.as_bool()))
            {
                let mut proj = state.project.lock().unwrap();
                if let Some(l) = proj.key_links.iter_mut().find(|l| l.id == id) {
                    l.enabled = enabled;
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "keyLink.setDevice" => {
            if let (Some(id), Some(device_id)) = (str_field(&cmd, "linkId"), str_field(&cmd, "deviceId")) {
                let mut proj = state.project.lock().unwrap();
                if let Some(l) = proj.key_links.iter_mut().find(|l| l.id == id) {
                    l.device_id = device_id;
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "keyLink.move" => {
            if let (Some(id), Some(x), Some(y)) = (
                str_field(&cmd, "linkId"),
                cmd.get("x").and_then(|v| v.as_f64()),
                cmd.get("y").and_then(|v| v.as_f64()),
            ) {
                let mut proj = state.project.lock().unwrap();
                if let Some(l) = proj.key_links.iter_mut().find(|l| l.id == id) {
                    l.x = x;
                    l.y = y;
                }
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        "keyLink.remove" => {
            if let Some(id) = str_field(&cmd, "linkId") {
                let mut proj = state.project.lock().unwrap();
                proj.key_links.retain(|l| l.id != id);
                drop(proj);
                broadcast_snapshot(state);
            }
        }
        // ── Step-Sequencer („ST"-Ansicht) ──────────────────────────────────
        t if t.starts_with("stepSeq.") => handle_step_seq(state, t, &cmd),
        // ── WLAN-Access-Point ──────────────────────────────────────────────
        "network.getState" => broadcast_network_state(state),
        "network.setAp" => {
            let enabled = cmd.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            let ssid = cmd
                .get("ssid")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let password = cmd
                .get("password")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let cfg = net_ap::NetworkConfig { ap_enabled: enabled, ssid, password };

            if let Err(msg) = net_ap::validate(&cfg) {
                let _ = state
                    .events
                    .send(serde_json::json!({ "t": "network.error", "message": msg }));
            } else if !net_ap::supported() {
                let _ = state.events.send(serde_json::json!({
                    "t": "network.error",
                    "message": "WLAN-Access-Point gibt es nur auf dem Pi.",
                }));
            } else {
                *state.network.lock().unwrap() = cfg.clone();
                if let Err(e) = net_ap::save(&state.data_dir, &cfg) {
                    tracing::warn!("network.json speichern fehlgeschlagen: {e}");
                }
                let events = state.events.clone();
                let port = server_port();
                // `nmcli` setzt die Schnittstelle neu auf (Sekunden) — im Task,
                // damit der Command-Loop weiterläuft. Ergebnis geht als
                // network.state (bzw. network.error) an alle Clients.
                tokio::spawn(async move {
                    let apply_cfg = cfg.clone();
                    let res = tokio::task::spawn_blocking(move || net_ap::apply(&apply_cfg))
                        .await
                        .unwrap_or_else(|e| Err(format!("Task abgebrochen: {e}")));
                    match res {
                        Ok(()) => {
                            let active = tokio::task::spawn_blocking(net_ap::status)
                                .await
                                .map(|(a, _)| a)
                                .unwrap_or(cfg.ap_enabled);
                            let _ = events.send(net_ap::state_event(&cfg, port, active));
                        }
                        Err(msg) => {
                            let _ = events.send(
                                serde_json::json!({ "t": "network.error", "message": msg }),
                            );
                            let _ = events.send(net_ap::state_event(&cfg, port, false));
                        }
                    }
                });
            }
        }
        // ── Display-Drehung ──────────────────────────────────────────────────
        "display.getState" => broadcast_display_state(state),
        "display.setRotation" => {
            let rotation = cmd.get("rotation").and_then(|v| v.as_u64()).unwrap_or(0);
            let rotation = match rotation {
                0 | 90 | 180 | 270 => rotation as u16,
                _ => 0,
            };
            let cfg = display::DisplayConfig { rotation };

            if !display::supported() {
                let _ = state.events.send(serde_json::json!({
                    "t": "display.error",
                    "message": "Display-Drehung gibt es nur auf dem Pi.",
                }));
            } else {
                *state.display.lock().unwrap() = cfg;
                if let Err(e) = display::save(&state.data_dir, &cfg) {
                    tracing::warn!("display.json speichern fehlgeschlagen: {e}");
                }
                let events = state.events.clone();
                tokio::spawn(async move {
                    let res = tokio::task::spawn_blocking(move || display::apply(&cfg))
                        .await
                        .unwrap_or_else(|e| Err(format!("Task abgebrochen: {e}")));
                    match res {
                        Ok(()) => {
                            let _ = events.send(display::state_event(&cfg));
                        }
                        Err(msg) => {
                            let _ = events.send(
                                serde_json::json!({ "t": "display.error", "message": msg }),
                            );
                            let _ = events.send(display::state_event(&cfg));
                        }
                    }
                });
            }
        }
        // ── GitHub-Backup ──────────────────────────────────────────────────
        "github.getConfig" => {
            let cfg = state.github.lock().unwrap().clone();
            let _ = state.events.send(github::state_event(&cfg));
        }
        "github.setConfig" => {
            let mut cfg = state.github.lock().unwrap().clone();
            // Token nur überschreiben, wenn eins mitkommt — so kann man Repo/Branch
            // ändern, ohne das schon gespeicherte Token erneut eintippen zu müssen.
            // Ein eigenes `clearToken` löst es ausdrücklich, statt still leer zu laufen.
            if let Some(token) = cmd.get("token").and_then(|v| v.as_str()) {
                if !token.is_empty() {
                    cfg.token = token.to_string();
                }
            }
            if cmd.get("clearToken").and_then(|v| v.as_bool()).unwrap_or(false) {
                cfg.token.clear();
            }
            if let Some(owner) = cmd.get("owner").and_then(|v| v.as_str()) {
                cfg.owner = owner.trim().to_string();
            }
            if let Some(repo) = cmd.get("repo").and_then(|v| v.as_str()) {
                cfg.repo = repo.trim().to_string();
            }
            if let Some(branch) = cmd.get("branch").and_then(|v| v.as_str()) {
                cfg.branch = branch.trim().to_string();
            }
            if let Err(e) = github::save(&state.data_dir, &cfg) {
                tracing::warn!("github.json speichern fehlgeschlagen: {e}");
            }
            *state.github.lock().unwrap() = cfg.clone();
            let _ = state.events.send(github::state_event(&cfg));
        }
        "github.push" => {
            let cfg = state.github.lock().unwrap().clone();
            if !cfg.configured() {
                let _ = state.events.send(serde_json::json!({
                    "t": "github.pushResult",
                    "ok": false,
                    "message": "GitHub is not configured yet — set token, owner and repo first.",
                }));
            } else {
                // Das offene Projekt zuerst auf Platte bringen, sonst pusht der
                // Lauf unten den Stand VOR den letzten Änderungen.
                if let Err(e) = state.save_project() {
                    tracing::warn!("Projekt vor GitHub-Push speichern fehlgeschlagen: {e}");
                }
                let _ = state
                    .events
                    .send(serde_json::json!({ "t": "github.pushing" }));
                let events = state.events.clone();
                let data_dir = state.data_dir.clone();
                tokio::spawn(async move {
                    let evt = match github::push_all_projects(&cfg, &data_dir).await {
                        Ok(summary) => {
                            let ok = summary.failed.is_empty();
                            let message = if ok {
                                format!(
                                    "Pushed {} project{} to {}/{}.",
                                    summary.pushed,
                                    if summary.pushed == 1 { "" } else { "s" },
                                    cfg.owner,
                                    cfg.repo
                                )
                            } else {
                                let details = summary
                                    .failed
                                    .iter()
                                    .map(|(name, err)| format!("{name}: {err}"))
                                    .collect::<Vec<_>>()
                                    .join("; ");
                                format!(
                                    "Pushed {} of {} project(s); failed — {details}",
                                    summary.pushed,
                                    summary.pushed + summary.failed.len()
                                )
                            };
                            serde_json::json!({ "t": "github.pushResult", "ok": ok, "message": message })
                        }
                        Err(msg) => {
                            serde_json::json!({ "t": "github.pushResult", "ok": false, "message": msg })
                        }
                    };
                    let _ = events.send(evt);
                });
            }
        }
        // ── Audio-Aufnahme + -Wiedergabe (Transport → RC) ────────────────────
        "audio.getState" => broadcast_audio_state(state),
        "audio.setInput" => {
            let device = cmd
                .get("device")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .filter(|s| !s.is_empty());
            let mut cfg = state.audio.lock().unwrap().clone();
            cfg.input_device = device;
            if let Err(e) = audio::save(&state.data_dir, &cfg) {
                tracing::warn!("audio.json speichern fehlgeschlagen: {e}");
            }
            *state.audio.lock().unwrap() = cfg;
            broadcast_audio_state(state);
        }
        "audio.setOutput" => {
            let device = cmd
                .get("device")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .filter(|s| !s.is_empty());
            let mut cfg = state.audio.lock().unwrap().clone();
            cfg.output_device = device;
            if let Err(e) = audio::save(&state.data_dir, &cfg) {
                tracing::warn!("audio.json speichern fehlgeschlagen: {e}");
            }
            *state.audio.lock().unwrap() = cfg;
            broadcast_audio_state(state);
        }
        // Lautstärke der Wiedergabe (`audio.play.start`) — nicht am Testton
        // beteiligt, der bleibt bewusst eine feste Referenzlautstärke.
        "audio.setPlaybackGain" => {
            if let Some(gain) = cmd.get("gain").and_then(|v| v.as_f64()) {
                let mut cfg = state.audio.lock().unwrap().clone();
                cfg.playback_gain = (gain as f32).clamp(audio::PLAYBACK_GAIN_MIN, audio::PLAYBACK_GAIN_MAX);
                if let Err(e) = audio::save(&state.data_dir, &cfg) {
                    tracing::warn!("audio.json speichern fehlgeschlagen: {e}");
                }
                *state.audio.lock().unwrap() = cfg;
                broadcast_audio_state(state);
            }
        }
        // Startet die Aufnahme auf einem eigenen Thread (blockierend, bis der
        // Stream wirklich läuft — daher `spawn_blocking`, damit der Command-
        // Loop währenddessen weiterläuft). No-op, wenn schon eine Aufnahme
        // läuft: nur EINE gleichzeitig (v1).
        "audio.record.start" => {
            if state.audio_recording.lock().unwrap().is_some() {
                tracing::debug!("audio.record.start: schon eine Aufnahme aktiv");
            } else {
                let device = state.audio.lock().unwrap().input_device.clone();
                let events = state.events.clone();
                let data_dir = state.data_dir.clone();
                let audio_recording = state.audio_recording.clone();
                let audio_playback = state.audio_playback.clone();
                let audio_cfg = state.audio.clone();
                tokio::spawn(async move {
                    let events_blocking = events.clone();
                    let data_dir_blocking = data_dir.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        audio::start_recording(device, data_dir_blocking, events_blocking)
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("Task abgebrochen: {e}")));
                    match result {
                        Ok(active) => {
                            *audio_recording.lock().unwrap() = Some(active);
                        }
                        Err(msg) => {
                            let _ = events.send(serde_json::json!({ "t": "audio.error", "message": msg }));
                        }
                    }
                    let cfg = audio_cfg.lock().unwrap().clone();
                    let active = audio_recording.lock().unwrap();
                    let playing = audio_playback.lock().unwrap();
                    let _ = events.send(audio::state_event(&cfg, active.as_ref(), playing.as_ref(), &data_dir));
                });
            }
        }
        // Signalisiert dem Aufnahme-Thread den Stopp (er schließt die WAV-Datei
        // ab und meldet die aktualisierte Liste selbst per `audio.recordings`)
        // und blendet die laufende Aufnahme sofort aus der UI aus.
        "audio.record.stop" => {
            let stopped = state.audio_recording.lock().unwrap().take();
            if let Some(active) = stopped {
                active.stop();
            }
            broadcast_audio_state(state);
        }
        // Spielt eine gespeicherte Aufnahme über den gewählten (oder System-
        // Standard-)Ausgang des SERVERS ab — echte Hardware-Wiedergabe, anders
        // als der `<audio>`-Player im Browser (s. RecordingsPopup.tsx in der
        // UI). Läuft schon eine Wiedergabe, wird sie zuerst gestoppt: nur EINE
        // gleichzeitig, wie bei der Aufnahme.
        "audio.play.start" => {
            let Some(file) = str_field(&cmd, "file") else { return };
            if let Some(active) = state.audio_playback.lock().unwrap().take() {
                active.stop();
            }
            let (device, gain) = {
                let cfg = state.audio.lock().unwrap();
                (cfg.output_device.clone(), cfg.playback_gain)
            };
            let events = state.events.clone();
            let data_dir = state.data_dir.clone();
            let audio_recording = state.audio_recording.clone();
            let audio_playback = state.audio_playback.clone();
            let audio_cfg = state.audio.clone();
            tokio::spawn(async move {
                let events_blocking = events.clone();
                let data_dir_blocking = data_dir.clone();
                let file_blocking = file.clone();
                let result = tokio::task::spawn_blocking(move || {
                    audio::start_playback(file_blocking, device, gain, data_dir_blocking, events_blocking)
                })
                .await
                .unwrap_or_else(|e| Err(format!("Task abgebrochen: {e}")));
                match result {
                    Ok(active) => {
                        *audio_playback.lock().unwrap() = Some(active);
                    }
                    Err(msg) => {
                        let _ = events.send(serde_json::json!({ "t": "audio.error", "message": msg }));
                    }
                }
                let cfg = audio_cfg.lock().unwrap().clone();
                let active = audio_recording.lock().unwrap();
                let playing = audio_playback.lock().unwrap();
                let _ = events.send(audio::state_event(&cfg, active.as_ref(), playing.as_ref(), &data_dir));
            });
        }
        "audio.play.stop" => {
            let stopped = state.audio_playback.lock().unwrap().take();
            if let Some(active) = stopped {
                active.stop();
            }
            broadcast_audio_state(state);
        }
        "audio.recordings.delete" => {
            if let Some(file) = str_field(&cmd, "file") {
                if let Err(e) = audio::delete_recording(&state.data_dir, &file) {
                    tracing::warn!("Aufnahme löschen fehlgeschlagen: {e}");
                }
                broadcast_audio_state(state);
            }
        }
        // Liest eine Aufnahme durch und meldet ihren Spitzenpegel — Diagnose,
        // ob eine unhörbare Aufnahme an der Aufnahme selbst (stummer/falscher
        // Eingang) oder an der Wiedergabe liegt, s. `audio::peak_of_recording`.
        // Liest die ganze Datei, daher `spawn_blocking` statt den Command-Loop
        // zu blockieren.
        "audio.recordings.peek" => {
            if let Some(file) = str_field(&cmd, "file") {
                let data_dir = state.data_dir.clone();
                let events = state.events.clone();
                tokio::spawn(async move {
                    let file_for_result = file.clone();
                    let result = tokio::task::spawn_blocking(move || audio::peak_of_recording(&data_dir, &file))
                        .await
                        .unwrap_or_else(|e| Err(format!("Task abgebrochen: {e}")));
                    let evt = match result {
                        Ok(peak) => serde_json::json!({ "t": "audio.recordingPeak", "file": file_for_result, "peak": peak }),
                        Err(e) => serde_json::json!({ "t": "audio.recordingPeak", "file": file_for_result, "error": e }),
                    };
                    let _ = events.send(evt);
                });
            }
        }
        // Testet nacheinander jeden sichtbaren Eingang und meldet dessen
        // Spitzenpegel (`audio.probeStart`/`audio.probeResult`, zuletzt
        // `audio.probeDone`) — hilft, mehrdeutig benannte Einträge
        // auseinanderzuhalten (ins richtige Mikro sprechen, zusehen, wo der
        // Pegel ausschlägt). Läuft auf einem eigenen Thread (blockiert
        // ~300ms PRO Eingang), der Command-Loop wartet nicht darauf.
        "audio.probeInputs" => audio::probe_inputs(state.events.clone()),
        // Kurzer 440-Hz-Testton über den gewählten Ausgang — unabhängig von
        // jeder Aufnahme, s. `audio::play_test_tone` fürs Warum.
        "audio.testOutput" => {
            let device = state.audio.lock().unwrap().output_device.clone();
            audio::play_test_tone(device, state.events.clone());
        }
        other => {
            // Noch nicht implementierte Commands werden geloggt, aber ignoriert.
            tracing::debug!("Command (noch) nicht behandelt: {other}");
        }
    }
}

/// `midi.toBlock` — siehe Kommentar am Command.
fn handle_midi_to_block(state: &AppState, cmd: &serde_json::Value) {
    let fail = |message: String| {
        let _ = state.events.send(serde_json::json!({ "t": "midi.error", "message": message }));
    };
    let Some(file) = str_field(cmd, "file") else { return };
    let tracks: Vec<usize> = cmd
        .get("tracks")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_u64().map(|n| n as usize)).collect())
        .unwrap_or_default();
    let (Some(start), Some(end)) = (
        cmd.get("startBeat").and_then(|v| v.as_f64()),
        cmd.get("endBeat").and_then(|v| v.as_f64()),
    ) else {
        return fail("Select a range first.".into());
    };
    let parsed = match midifile::open(&state.data_dir, &file) {
        Ok(p) => p,
        Err(m) => return fail(m),
    };
    let sel = match midifile::select_notes(&parsed, &tracks, start, end) {
        Ok(s) => s,
        Err(m) => return fail(m),
    };
    let note_count = sel.notes.len();
    let length_bars = sel.length_bars;
    let truncated = sel.truncated;
    let name: String = str_field(cmd, "name").unwrap_or_default().chars().take(6).collect();

    let block_id = match upsert_melody_draft(
        state,
        str_field(cmd, "blockId"),
        MelodyDraft {
            notes: sel.notes,
            length_bars: sel.length_bars,
            steps_per_bar: sel.steps_per_bar,
            time_signature: sel.time_signature,
            name,
        },
    ) {
        Ok(id) => id,
        Err(m) => return fail(m),
    };
    broadcast_snapshot(state);
    if cmd.get("listen").and_then(|v| v.as_bool()).unwrap_or(false) {
        let looping = cmd.get("loop").and_then(|v| v.as_bool()).unwrap_or(false);
        state.clock.send(ClockCommand::PlayBlockPreview(block_id.clone(), looping));
    }
    let _ = state.events.send(serde_json::json!({
        "t": "midi.blockReady",
        "blockId": block_id,
        "noteCount": note_count,
        "lengthBars": length_bars,
        "truncated": truncated,
    }));
}

/// Inhalt eines (Probe-)Melodie-Bausteins, den `upsert_melody_draft` setzt.
struct MelodyDraft {
    notes: Vec<serde_json::Value>,
    length_bars: u32,
    steps_per_bar: u32,
    time_signature: &'static str,
    /// Leer = Namen unverändert lassen.
    name: String,
}

/// Legt einen Melodie-Baustein im nächsten freien Melodie-Feld an (ohne
/// `existing`) bzw. überschreibt den Inhalt des vorhandenen. Gemeinsamer Kern
/// der Import-/Generator-Dialoge (`midi.toBlock`, `td3.toBlock`), die beide
/// erst einen Entwurf zum Probehören anlegen und ihn bei Änderungen nachziehen.
fn upsert_melody_draft(state: &AppState, existing: Option<String>, draft: MelodyDraft) -> Result<String, String> {
    let mut proj = state.project.lock().unwrap();
    let apply = |b: &mut serde_json::Value| {
        b["notes"] = serde_json::Value::Array(draft.notes.clone());
        b["lengthBars"] = serde_json::json!(draft.length_bars);
        b["stepsPerBar"] = serde_json::json!(draft.steps_per_bar);
        b["timeSignature"] = serde_json::json!(draft.time_signature);
        if !draft.name.is_empty() {
            b["name"] = serde_json::json!(draft.name);
        }
    };
    match existing {
        Some(id) => match find_block_mut(&mut proj, &id) {
            Some(b) if b["type"] == "melody" => {
                apply(b);
                Ok(id)
            }
            _ => Err("That block no longer exists.".into()),
        },
        None => {
            let used: std::collections::HashSet<(u64, u64)> = proj
                .blocks
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter(|b| b["type"] == "melody")
                        .filter_map(|b| Some((b["slot"]["row"].as_u64()?, b["slot"]["col"].as_u64()?)))
                        .collect()
                })
                .unwrap_or_default();
            let Some((row, col)) = (1..=9u64).flat_map(|r| (1..=9u64).map(move |c| (r, c))).find(|p| !used.contains(p)) else {
                return Err("The melody library is full (9×9).".into());
            };
            let mut b = blank_melody_block();
            b["slot"] = serde_json::json!({ "type": "melody", "row": row, "col": col });
            apply(&mut b);
            let id = b["id"].as_str().unwrap_or_default().to_string();
            if let Some(arr) = proj.blocks.as_array_mut() {
                arr.push(b);
            }
            Ok(id)
        }
    }
}

/// `td3.toBlock` — Acid-Pattern für den Behringer TD-3 erzeugen (s. `td3.rs`)
/// und als Melodie-Baustein ablegen, sonst wie `midi.toBlock`: ohne `blockId`
/// neuer Entwurf, mit `blockId` wird der Entwurf umgeschrieben, `listen`
/// startet die Vorschau. Antwort: `td3.blockReady` mit dem Pattern zur Anzeige.
fn handle_td3_to_block(state: &AppState, cmd: &serde_json::Value) {
    let params = td3::Params::from_cmd(cmd);
    // Mit `pattern` (vom Dialog nach Handbearbeitung/Eingabe geschickt) wird
    // nichts gewürfelt, sondern genau dieses Pattern übernommen.
    let generated = match cmd.get("pattern") {
        Some(v) => match td3::from_pattern(v) {
            Some(g) => g,
            None => {
                let _ = state.events.send(serde_json::json!({ "t": "td3.error", "message": "That pattern isn't valid." }));
                return;
            }
        },
        None => td3::generate(&params),
    };
    let bars = generated.bars.len() as u32;
    let notes = td3::to_notes(&generated);
    let note_count = notes.len();
    let name: String = str_field(cmd, "name").unwrap_or_default().chars().take(6).collect();

    let block_id = match upsert_melody_draft(
        state,
        str_field(cmd, "blockId"),
        MelodyDraft {
            notes,
            length_bars: bars,
            steps_per_bar: td3::STEPS,
            time_signature: "4/4",
            name,
        },
    ) {
        Ok(id) => id,
        Err(message) => {
            let _ = state.events.send(serde_json::json!({ "t": "td3.error", "message": message }));
            return;
        }
    };
    broadcast_snapshot(state);
    if cmd.get("listen").and_then(|v| v.as_bool()).unwrap_or(false) {
        let looping = cmd.get("loop").and_then(|v| v.as_bool()).unwrap_or(false);
        state.clock.send(ClockCommand::PlayBlockPreview(block_id.clone(), looping));
    }
    let _ = state.events.send(serde_json::json!({
        "t": "td3.blockReady",
        "blockId": block_id,
        "noteCount": note_count,
        "lengthBars": bars,
        "pattern": td3::to_pattern_json(&generated),
    }));
}

fn str_field(cmd: &serde_json::Value, key: &str) -> Option<String> {
    cmd.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

/// Schickt die Liste aller gespeicherten Projekte (+ID des offenen) an alle
/// Clients — Grundlage des Projekt-Menüs hinter dem Zahnrad. Bewusst nur auf
/// Anfrage bzw. nach Projekt-Operationen statt in jedem Snapshot: dafür
/// müsste bei JEDER Änderung das Projektverzeichnis eingelesen werden.
fn broadcast_project_list(state: &AppState) {
    let projects = state.list_projects();
    let current_id = state.project.lock().unwrap().id.clone();
    let _ = state.events.send(serde_json::json!({
        "t": "project.list",
        "projects": projects,
        "currentId": current_id,
    }));
}

/// Wechselt das geöffnete Projekt.
///
/// Vorher wird die Wiedergabe gestoppt und ein Panic geschickt: die Engine
/// hält Noten und Slot-Positionen des ALTEN Projekts: ohne Stop liefen die
/// gehaltenen Noten weiter, ohne dass es die zugehörigen Bausteine noch gibt.
/// Ein per `record.arm` armiertes Aufnahmeziel zeigt aus demselben Grund auf
/// eine Lane, die es nicht mehr gibt, und wird ebenfalls gelöst.
///
/// `save_current` sichert das bisherige Projekt zuvor auf Platte — false nur,
/// wenn dessen Datei gerade absichtlich gelöscht wurde (`project.delete`).
fn switch_project(state: &AppState, proj: Project, save_current: bool) {
    if save_current {
        if let Err(e) = state.save_project() {
            tracing::warn!("Auto-Save vor Projektwechsel fehlgeschlagen: {e}");
        }
    }
    state.clock.send(ClockCommand::Stop);
    state.clock.send(ClockCommand::Panic);

    let bpm = proj.bpm;
    *state.project.lock().unwrap() = proj;
    state.clock.send(ClockCommand::SetBpm(bpm));

    *state.record_armed.lock().unwrap() = None;
    let _ = state.events.send(
        serde_json::json!({ "t": "record.armState", "controlId": null, "laneId": null }),
    );
    // Dasselbe für eine offene Piano-Roll-Eingabe: ihr Baustein gehört zum
    // alten Projekt.
    set_note_input(state, None);

    broadcast_snapshot(state); // legt das neue Projekt gleich auf Platte an
    broadcast_project_list(state);
}

// ── Step-Sequencer ─────────────────────────────────────────────────────────
// Eigener, schlanker Weg statt `broadcast_snapshot`: ein Knob-Zug im ST-View
// feuert viele Commands, und ein voller Lane-Rebuild + Projekt-Snapshot an alle
// Clients je Zwischenwert wäre genau das, was `STREAMED_SNAPSHOT_INTERVAL` oben
// verhindern soll. Hier geht nur der EINE geänderte Sequencer als Event raus,
// die Engine gleicht ihre Läufer über `seq_generation` ab, gespeichert wird
// einmal kurz nach dem letzten Command.

const SEQ_SAVE_DELAY: std::time::Duration = std::time::Duration::from_millis(400);

fn schedule_seq_save(state: &AppState) {
    if state.seq_save_pending.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return; // ein Speichern ist schon eingeplant, es nimmt den neuesten Stand mit
    }
    let state = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(SEQ_SAVE_DELAY).await;
        state.seq_save_pending.store(false, std::sync::atomic::Ordering::Release);
        if let Err(e) = state.save_project() {
            tracing::warn!("Auto-Save (Step-Sequencer) fehlgeschlagen: {e}");
        }
    });
}

fn seq_changed(state: &AppState, seq: &crate::stepseq::StepSeq) {
    state.seq_generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _ = state.events.send(serde_json::json!({ "t": "stepSeq.state", "seq": seq }));
    schedule_seq_save(state);
}

/// Ändert EINEN Sequencer unter dem Projekt-Lock, normalisiert ihn und meldet ihn.
fn with_step_seq<F: FnOnce(&mut crate::stepseq::StepSeq)>(state: &AppState, seq_id: &str, f: F) {
    let updated = {
        let mut proj = state.project.lock().unwrap();
        proj.step_seqs.iter_mut().find(|s| s.id == seq_id).map(|s| {
            f(s);
            s.normalize();
            s.clone()
        })
    };
    if let Some(seq) = updated {
        seq_changed(state, &seq);
    }
}

fn rand_below(n: u64) -> u64 {
    (uuid::Uuid::new_v4().as_u128() % n.max(1) as u128) as u64
}

fn handle_step_seq(state: &AppState, t: &str, cmd: &serde_json::Value) {
    use crate::stepseq::{SeqStep, SeqTarget, StepSeq, MAX_STEPS};
    let seq_id = str_field(cmd, "seqId").unwrap_or_default();
    match t {
        "stepSeq.create" => {
            let new = {
                let mut proj = state.project.lock().unwrap();
                let name = str_field(cmd, "name")
                    .map(|n| n.trim().to_string())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| format!("Seq {}", proj.step_seqs.len() + 1));
                let mut s = StepSeq::new(&name);
                // Bequemer Start: gleich aufs erste Device zielen (Noten, Kanal 1).
                if let Some(d) = proj.devices.first() {
                    s.targets.push(SeqTarget::Device {
                        device_id: d.id.clone(),
                        channel: 1,
                        mode: "note".to_string(),
                        cc: 74,
                        mod_cc: None,
                    });
                }
                proj.step_seqs.push(s.clone());
                s
            };
            seq_changed(state, &new);
        }
        "stepSeq.duplicate" => {
            let copy = {
                let mut proj = state.project.lock().unwrap();
                proj.step_seqs.iter().find(|s| s.id == seq_id).cloned().map(|mut c| {
                    c.id = uuid::Uuid::new_v4().to_string();
                    c.name = format!("{} copy", c.name);
                    c.running = false;
                    proj.step_seqs.push(c.clone());
                    c
                })
            };
            if let Some(c) = copy {
                seq_changed(state, &c);
            }
        }
        "stepSeq.delete" => {
            let removed = {
                let mut proj = state.project.lock().unwrap();
                let before = proj.step_seqs.len();
                proj.step_seqs.retain(|s| s.id != seq_id);
                proj.step_seqs.len() != before
            };
            if removed {
                state.seq_generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let _ = state.events.send(serde_json::json!({ "t": "stepSeq.deleted", "seqId": seq_id }));
                schedule_seq_save(state);
            }
        }
        "stepSeq.setRunning" => {
            if let Some(running) = cmd.get("running").and_then(|v| v.as_bool()) {
                with_step_seq(state, &seq_id, |s| s.running = running);
            }
        }
        // Skalare Felder (Name, Farbe, Länge, Raster, Richtung, Swing, …) in einem Rutsch.
        "stepSeq.set" => {
            let Some(patch) = cmd.get("patch").and_then(|v| v.as_object()) else { return };
            with_step_seq(state, &seq_id, |s| {
                if let Some(n) = patch.get("name").and_then(|v| v.as_str()) {
                    let n: String = n.trim().chars().take(24).collect();
                    if !n.is_empty() {
                        s.name = n;
                    }
                }
                match patch.get("color") {
                    Some(serde_json::Value::String(c)) => s.color = Some(c.clone()),
                    Some(serde_json::Value::Null) => s.color = None,
                    _ => {}
                }
                if let Some(v) = patch.get("free").and_then(|v| v.as_bool()) {
                    s.free = v;
                }
                if let Some(v) = patch.get("length").and_then(|v| v.as_u64()) {
                    s.length = v.min(MAX_STEPS as u64) as u32;
                }
                if let Some(v) = patch.get("rate").and_then(|v| v.as_str()) {
                    s.rate = v.to_string();
                }
                if let Some(v) = patch.get("direction").and_then(|v| v.as_str()) {
                    s.direction = v.to_string();
                }
                if let Some(v) = patch.get("swing").and_then(|v| v.as_f64()) {
                    s.swing = v;
                }
                if let Some(v) = patch.get("transpose").and_then(|v| v.as_i64()) {
                    s.transpose = v.clamp(-48, 48) as i32;
                }
            });
        }
        "stepSeq.setStep" => {
            let (Some(idx), Some(patch)) = (
                cmd.get("step").and_then(|v| v.as_u64()),
                cmd.get("patch").and_then(|v| v.as_object()),
            ) else {
                return;
            };
            with_step_seq(state, &seq_id, |s| {
                let Some(st) = s.steps.get_mut(idx as usize) else { return };
                if let Some(v) = patch.get("on").and_then(|v| v.as_bool()) {
                    st.on = v;
                }
                if let Some(v) = patch.get("pitch").and_then(|v| v.as_u64()) {
                    st.pitch = v.min(127) as u8;
                }
                if let Some(v) = patch.get("velocity").and_then(|v| v.as_u64()) {
                    st.velocity = v.clamp(1, 127) as u8;
                }
                if let Some(v) = patch.get("gate").and_then(|v| v.as_f64()) {
                    st.gate = v;
                }
                if let Some(v) = patch.get("mod").and_then(|v| v.as_u64()) {
                    st.modulation = v.min(127) as u8;
                }
            });
        }
        "stepSeq.setTargets" => {
            if let Some(targets) = cmd
                .get("targets")
                .and_then(|v| serde_json::from_value::<Vec<SeqTarget>>(v.clone()).ok())
            {
                with_step_seq(state, &seq_id, |s| s.targets = targets);
            }
        }
        // Zufall über die ganze Linie: `what` = pitch | velocity | gate | on.
        "stepSeq.randomize" => {
            let what = str_field(cmd, "what").unwrap_or_default();
            let lo = cmd.get("min").and_then(|v| v.as_u64()).unwrap_or(48).min(127);
            let hi = cmd.get("max").and_then(|v| v.as_u64()).unwrap_or(72).min(127).max(lo);
            with_step_seq(state, &seq_id, |s| {
                let len = s.length as usize;
                for st in s.steps.iter_mut().take(len) {
                    match what.as_str() {
                        "pitch" => st.pitch = (lo + rand_below(hi - lo + 1)) as u8,
                        "velocity" => st.velocity = (60 + rand_below(68)) as u8,
                        "gate" => st.gate = 0.15 + rand_below(86) as f64 / 100.0,
                        "on" => st.on = rand_below(100) < 70,
                        _ => {}
                    }
                }
            });
        }
        "stepSeq.clear" => {
            with_step_seq(state, &seq_id, |s| {
                let len = s.length as usize;
                for st in s.steps.iter_mut().take(len) {
                    *st = SeqStep::default();
                }
            });
        }
        // Linie um `by` Steps rotieren (positiv = nach hinten).
        "stepSeq.shift" => {
            let by = cmd.get("by").and_then(|v| v.as_i64()).unwrap_or(1);
            with_step_seq(state, &seq_id, |s| {
                let len = (s.length as usize).min(s.steps.len());
                if len > 1 {
                    let k = by.rem_euclid(len as i64) as usize;
                    s.steps[..len].rotate_right(k);
                }
            });
        }
        _ => {}
    }
}

fn broadcast_snapshot(state: &AppState) {
    state.bump_generation();
    let _ = state.events.send(state.snapshot_event());
    // Sicherheitsnetz: strukturelle Änderungen (Device/Control/Lane/…) landen
    // sofort auf Platte, damit ein Server-Neustart nichts verwirft. Häufige
    // Wert-Änderungen (CC-Ziehen, Note-Press) laufen NICHT hierüber.
    if let Err(e) = state.save_project() {
        tracing::warn!("Auto-Save fehlgeschlagen: {e}");
    }
}

/// Deckel für `broadcast_snapshot`, wenn Aufrufe im Sekunden-Vielfachen kommen
/// können (CC-Step-/Envelope-Balken, Note-Velocity-Balken — ein Ziehen feuert
/// einen Command pro Pointer-Move). `broadcast_snapshot` ist teuer: voller
/// Engine-Rebuild ALLER Lanes (`Engine::rebuild`) + JSON-Snapshot an jeden
/// Client + Autosave auf Platte. Ungedrosselt lief das bei jedem
/// Zwischenwert — bei laufendem Transport nahm das dem Clock-Thread (derselbe
/// `generation`-Check läuft dort ~alle 1ms) reihenweise Zeit weg und man hörte
/// es als Timing-Ruckler, nicht nur als zähe UI.
///
/// Der Wert selbst steht beim Aufruf schon im Projekt (der Handler setzt ihn
/// VOR diesem Aufruf) — hier wird nur der teure Teil gedeckelt. Innerhalb des
/// Fensters wird EIN Nachzügler eingeplant, damit der letzte Wert eines
/// Ziehens nicht unveröffentlicht hängen bleibt, auch wenn danach nichts mehr
/// kommt.
const STREAMED_SNAPSHOT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(40);

fn broadcast_snapshot_throttled(state: &AppState) {
    let now = std::time::Instant::now();
    let ready = {
        let mut last = state.last_streamed_snapshot.lock().unwrap();
        let ready = last.map(|t| now.duration_since(t) >= STREAMED_SNAPSHOT_INTERVAL).unwrap_or(true);
        if ready {
            *last = Some(now);
        }
        ready
    };
    if ready {
        broadcast_snapshot(state);
        return;
    }
    if state
        .snapshot_pending
        .swap(true, std::sync::atomic::Ordering::AcqRel)
    {
        return; // Nachzügler für dieses Fenster schon eingeplant.
    }
    let state = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(STREAMED_SNAPSHOT_INTERVAL).await;
        state.snapshot_pending.store(false, std::sync::atomic::Ordering::Release);
        *state.last_streamed_snapshot.lock().unwrap() = Some(std::time::Instant::now());
        broadcast_snapshot(&state);
    });
}

fn with_device<F: FnMut(&mut Device)>(state: &AppState, device_id: &str, mut f: F) {
    {
        let mut proj = state.project.lock().unwrap();
        if let Some(d) = proj.devices.iter_mut().find(|d| d.id == device_id) {
            f(d);
        }
    }
    broadcast_snapshot(state);
}

/// Obergrenze für die Länge einer Arp-Melodie (Stellen).
const MAX_ARP_PATTERN: usize = 64;

/// Obergrenze für die Zahl der Quadrate eines Arps.
const MAX_ARP_SQUARES: usize = 32;

/// Melodie-Stelle `index` auf Quadrat `square` setzen (außerhalb/negativ =
/// Pause); `index == pattern.len()` hängt eine neue Stelle an, alles dahinter
/// wird ignoriert.
fn arp_set_step(squares: &[i64], pattern: &mut Vec<i64>, index: usize, square: i64) {
    let sq = if square >= 0 && (square as usize) < squares.len() { square } else { -1 };
    if index < pattern.len() {
        pattern[index] = sq;
    } else if index == pattern.len() && pattern.len() < MAX_ARP_PATTERN {
        pattern.push(sq);
    }
}

/// Obergrenze für die automatisch gewählte Länge ("Fit bar"), in Takten.
const MAX_ARP_FIT_BARS: u32 = 64;

/// "Fit bar": Bausteinlänge (Takte) so wählen, dass die Melodie (Stellen ×
/// `rateSteps` Steps) ohne Abschneiden aufgeht — die kleinste Taktzahl, deren
/// Step-Zahl ein Vielfaches der Melodie-Länge ist (6 Stellen im 16er-Raster →
/// 3 Takte, 8 oder 16 → 1 Takt). So landet jeder Loop-Neustart exakt auf der
/// Taktgrenze und die Melodie wird nie mittendrin abgebrochen. Wäre das mehr als
/// `MAX_ARP_FIT_BARS` Takte, genügt, dass die Melodie einmal hineinpasst.
/// Aus mit `fitBar: false`; leere Melodie lässt die Länge unverändert.
fn arp_fit_length(b: &mut serde_json::Value) {
    if b.get("fitBar").and_then(|v| v.as_bool()) == Some(false) {
        return;
    }
    let len = match b.get("pattern").and_then(|v| v.as_array()) {
        Some(p) => p.len(),
        None => b.get("chordNotes").and_then(|v| v.as_array()).map_or(0, |a| a.len()),
    } as u32;
    if len == 0 {
        return;
    }
    let spb = block_u32(b, "stepsPerBar", 16).max(1);
    let ts = b.get("timeSignature").and_then(|v| v.as_str()).unwrap_or("4/4").to_string();
    let ppb = crate::engine::pulses_per_bar(&ts).max(1);
    // Alles in 1/spb Pulsen, damit auch krumme Raster ohne Rundung aufgehen:
    // eine Melodie-Stelle dauert `ratePulses` Pulse (sonst `rateSteps` Steps
    // à ppb/spb Pulse), ein Takt hat ppb × spb solcher Einheiten.
    let per_step = match b.get("ratePulses").and_then(|v| v.as_u64()).filter(|&r| r > 0) {
        Some(rp) => rp as u32 * spb,
        None => block_u32(b, "rateSteps", 1).max(1) * ppb,
    };
    let span = len * per_step;
    fn gcd(a: u32, b: u32) -> u32 {
        if b == 0 { a } else { gcd(b, a % b) }
    }
    let bar_units = ppb * spb;
    let mut bars = span / gcd(span, bar_units);
    if bars > MAX_ARP_FIT_BARS {
        bars = span.div_ceil(bar_units);
    }
    let bars = bars.clamp(1, MAX_LENGTH_BARS);
    if block_u32(b, "lengthBars", 1) != bars {
        b["lengthBars"] = serde_json::json!(bars);
    }
}

/// Skala eines Arp-Bausteins als (Grundton-Pitchclass, Intervalle); `None` =
/// keine Skala oder chromatisch → ▲/▼ gehen in Halbtönen.
type ArpScale = Option<(u8, &'static [u8])>;

fn arp_scale(block: &serde_json::Value) -> ArpScale {
    let sc = block.get("scale")?;
    let intervals = crate::scale::intervals(sc.get("name")?.as_str()?)?;
    Some((crate::scale::root_pc(sc.get("root")?.as_str()?)?, intervals))
}

/// `pitch` um `delta` Pfeil-Schritte verschieben: Skalentöne, wenn der Arp
/// eine Skala hat, sonst Halbtöne.
fn arp_step_pitch(pitch: i64, delta: i64, scale: ArpScale) -> i64 {
    match scale {
        Some((root_pc, intervals)) => crate::scale::step_in_scale(pitch, delta, root_pc, intervals),
        None => (pitch + delta).clamp(0, 127),
    }
}

/// Eine Melodie-Stelle um `delta` Halbtöne (mit Skala: Skalentöne) verschieben, OHNE andere Stellen
/// mitzuziehen. Ist sie die einzige auf ihrem Quadrat, wandert das Quadrat
/// selbst (kein Müll-Quadrat pro Tipper). Teilt sie sich das Quadrat mit
/// anderen, zeigt sie danach auf das erste Quadrat mit der neuen Tonhöhe —
/// ein neues, falls es keins gibt. Pausen und Indizes ohne Quadrat bleiben
/// unberührt.
fn arp_shift_step(squares: &mut Vec<i64>, pattern: &mut Vec<i64>, index: usize, delta: i64, scale: ArpScale) {
    let Some(&sq) = pattern.get(index) else { return };
    let Some(&pitch) = usize::try_from(sq).ok().and_then(|k| squares.get(k)) else { return };
    let target = arp_step_pitch(pitch, delta, scale);
    if target == pitch {
        return;
    }
    let shared = pattern.iter().filter(|&&p| p == sq).count() > 1;
    if !shared {
        squares[sq as usize] = target;
        return;
    }
    let dest = match squares.iter().position(|&n| n == target) {
        Some(i) => i,
        None if squares.len() < MAX_ARP_SQUARES => {
            squares.push(target);
            squares.len() - 1
        }
        None => return,
    };
    pattern[index] = dest as i64;
}

/// Zufällige Melodie: gleich lang wie die bisherige (leer → 8 Stellen), jede
/// Stelle ein zufälliges Quadrat, ~15 % Pausen, nie zweimal dasselbe Quadrat
/// direkt hintereinander (soweit es mehrere gibt). Hat der Arp weniger als drei
/// Quadrate, werden zuerst fünf Skalentöne aufwärts ab C4 (mit Skala: ab dem
/// Grundton) als Quadrate angelegt — sonst gäbe es nichts zu kombinieren.
fn arp_randomize(squares: &mut Vec<i64>, pattern: &mut Vec<i64>, scale: ArpScale, seed: u64) {
    let mut rng = crate::td3::Rng(seed);
    if squares.len() < 3 {
        let (root_pc, intervals): (u8, &[u8]) = scale.unwrap_or((0, &[0, 2, 4, 7, 9]));
        let mut n = 60 + root_pc as i64;
        if n > 66 {
            n -= 12;
        }
        let mut notes = vec![n];
        while notes.len() < 5 {
            let next = crate::scale::step_in_scale(*notes.last().unwrap(), 1, root_pc, intervals);
            notes.push(next);
        }
        // Der Grundton selbst ist nur dann ein Skalenton, wenn 0 in den Intervallen steht.
        squares.clear();
        squares.extend(notes);
    }
    let len = if pattern.is_empty() { 8 } else { pattern.len() }.min(MAX_ARP_PATTERN);
    let mut out = Vec::with_capacity(len);
    let mut prev = -1i64;
    for _ in 0..len {
        if rng.chance(0.15) {
            out.push(-1);
            continue;
        }
        let mut sq = rng.below(squares.len()) as i64;
        if squares.len() > 1 && sq == prev {
            sq = (sq + 1 + rng.below(squares.len() - 1) as i64) % squares.len() as i64;
        }
        prev = sq;
        out.push(sq);
    }
    *pattern = out;
}

/// Eingespielte Note: erstes Quadrat mit dieser Tonhöhe, sonst ein neues
/// (solange Platz ist), dann die Melodie-Stelle `index` darauf. Ein Index
/// hinter dem Ende hängt an: die UI zählt ihren Cursor schneller hoch, als
/// Schnappschüsse zurückkommen, und zwei schnell gespielte Noten dürfen sich
/// nicht gegenseitig überschreiben.
fn arp_play_in(squares: &mut Vec<i64>, pattern: &mut Vec<i64>, index: usize, note: i64) {
    let note = note.clamp(0, 127);
    let sq = match squares.iter().position(|&n| n == note) {
        Some(i) => i,
        None if squares.len() < MAX_ARP_SQUARES => {
            squares.push(note);
            squares.len() - 1
        }
        None => return,
    };
    arp_set_step(squares, pattern, index.min(pattern.len()), sq as i64);
}

/// Liest die Wiederholungen je Melodie-Stelle (`stepRepeats`) eines Arp-Bausteins.
fn arp_reps_of(b: &serde_json::Value) -> Vec<u64> {
    b.get("stepRepeats")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().map(|x| x.as_u64().unwrap_or(1).clamp(1, 10)).collect())
        .unwrap_or_default()
}

/// Schreibt `stepRepeats` zurück; nur Einsen (= Standard) werden gar nicht gespeichert.
fn arp_store_reps(b: &mut serde_json::Value, mut reps: Vec<u64>) {
    while reps.last() == Some(&1) {
        reps.pop();
    }
    if reps.is_empty() {
        if let Some(o) = b.as_object_mut() {
            o.remove("stepRepeats");
        }
    } else {
        b["stepRepeats"] = serde_json::json!(reps);
    }
}

/// Ändert nur `stepRepeats` (ohne Snapshot) — für Befehle, die die Melodie
/// verschieben (Stelle löschen/leeren); der anschließende `with_arp`-Aufruf
/// sendet den Snapshot.
fn edit_arp_reps<F: FnOnce(&mut Vec<u64>)>(state: &AppState, block_id: &str, f: F) {
    let mut proj = state.project.lock().unwrap();
    let Some(b) = find_block_mut(&mut proj, block_id) else { return };
    if b.get("type").and_then(|v| v.as_str()) != Some("arp") {
        return;
    }
    let mut reps = arp_reps_of(b);
    f(&mut reps);
    arp_store_reps(b, reps);
}

/// Wie `edit_arp_reps`, reicht die Melodie-Länge durch und sendet den Snapshot.
fn with_arp_reps<F: FnOnce(&mut Vec<u64>, usize)>(state: &AppState, block_id: &str, f: F) {
    {
        let mut proj = state.project.lock().unwrap();
        let Some(b) = find_block_mut(&mut proj, block_id) else { return };
        if b.get("type").and_then(|v| v.as_str()) != Some("arp") {
            return;
        }
        let len = match b.get("pattern").and_then(|v| v.as_array()) {
            Some(p) => p.len(),
            None => b.get("chordNotes").and_then(|v| v.as_array()).map_or(0, |a| a.len()),
        };
        let mut reps = arp_reps_of(b);
        f(&mut reps, len);
        arp_store_reps(b, reps);
    }
    broadcast_snapshot(state);
}

/// Bearbeitet die Quadrate (`chordNotes`) und die Melodie (`pattern`) eines
/// Arp-Bausteins als Zahlenlisten und schreibt sie zurück. Ein Altprojekt ohne
/// `pattern` bekommt hier erst seine implizite Melodie (jedes Quadrat einmal
/// aufwärts), damit der erste Edit sie nicht verwirft. Danach Snapshot →
/// Engine-Rebuild: wirkt auch bei laufendem Transport sofort.
fn with_arp<F: FnOnce(&mut Vec<i64>, &mut Vec<i64>)>(state: &AppState, block_id: &str, f: F) {
    with_arp_scaled(state, block_id, |squares, pattern, _| f(squares, pattern));
}

/// Wie `with_arp`, reicht aber zusätzlich die Skala des Bausteins durch.
fn with_arp_scaled<F: FnOnce(&mut Vec<i64>, &mut Vec<i64>, ArpScale)>(state: &AppState, block_id: &str, f: F) {
    {
        let mut proj = state.project.lock().unwrap();
        let Some(b) = find_block_mut(&mut proj, block_id) else { return };
        if b.get("type").and_then(|v| v.as_str()) != Some("arp") {
            return;
        }
        let nums = |v: Option<&serde_json::Value>| -> Option<Vec<i64>> {
            v?.as_array().map(|a| a.iter().filter_map(|x| x.as_i64()).collect())
        };
        let mut squares = nums(b.get("chordNotes")).unwrap_or_default();
        let mut pattern = nums(b.get("pattern")).unwrap_or_else(|| (0..squares.len() as i64).collect());
        let scale = arp_scale(b);
        f(&mut squares, &mut pattern, scale);
        b["chordNotes"] = serde_json::json!(squares);
        b["pattern"] = serde_json::json!(pattern);
        arp_fit_length(b);
    }
    broadcast_snapshot(state);
}

fn with_lane<F: FnMut(&mut Lane)>(state: &AppState, lane_id: &str, mut f: F) {
    {
        let mut proj = state.project.lock().unwrap();
        for d in proj.devices.iter_mut() {
            if let Some(l) = d.lanes.iter_mut().find(|l| l.id == lane_id) {
                f(l);
                break;
            }
        }
    }
    broadcast_snapshot(state);
}

fn lane_bool<F: FnMut(&mut Lane, bool)>(
    state: &AppState,
    cmd: &serde_json::Value,
    key: &str,
    mut f: F,
) {
    if let (Some(id), Some(v)) = (str_field(cmd, "laneId"), cmd.get(key).and_then(|v| v.as_bool())) {
        with_lane(state, &id, |l| f(l, v));
    }
}

fn lane_str<F: FnMut(&mut Lane, String)>(
    state: &AppState,
    cmd: &serde_json::Value,
    key: &str,
    mut f: F,
) {
    if let (Some(id), Some(v)) = (str_field(cmd, "laneId"), str_field(cmd, key)) {
        with_lane(state, &id, |l| f(l, v.clone()));
    }
}

// ── Baustein-Helfer (Baustein-Detail-Editor) ────────────────────────────────

/// Sucht einen Baustein anhand seiner ID in der projektweiten Bibliothek
/// (`project.blocks`). IDs sind global eindeutig — die ID allein reicht.
/// Notenlänge als JSON: GANZE Steps bleiben ganze Zahlen (so wie Projekte sie
/// schon immer gespeichert haben und so, wie die Tests sie vergleichen), nur
/// frei gezogene Längen werden zu Kommazahlen. Auf drei Stellen gerundet —
/// feiner als ein Puls wird eine Länge ohnehin nie.
pub(crate) fn length_json(len: f64) -> serde_json::Value {
    let r = (len * 1000.0).round() / 1000.0;
    if r.fract() == 0.0 {
        serde_json::json!(r as u64)
    } else {
        serde_json::json!(r)
    }
}

/// Setzt den Versatz innerhalb des Steps an einer Note (`StepMod.microTiming`);
/// 0 entfernt das Feld wieder, statt eine überflüssige `0.0` zu speichern.
pub(crate) fn set_micro_timing(note: &mut serde_json::Value, micro: f64) {
    let r = (micro * 1000.0).round() / 1000.0;
    if r > 0.0 {
        note["microTiming"] = serde_json::json!(r);
    } else if let Some(o) = note.as_object_mut() {
        o.remove("microTiming");
    }
}

fn find_block_mut<'a>(proj: &'a mut Project, block_id: &str) -> Option<&'a mut serde_json::Value> {
    proj.blocks
        .as_array_mut()?
        .iter_mut()
        .find(|b| b.get("id").and_then(|v| v.as_str()) == Some(block_id))
}

/// Grenzen für `block.setLength`. Die Auflösung bleibt bewusst grob geklemmt:
/// die Engine rechnet `pulsesPerBar / stepsPerBar` und rundet — jenseits von 64
/// Substeps pro Takt wird daraus bei 4/4 (96 Pulses) ohnehin nur noch Jitter.
const MIN_STEPS_PER_BAR: u32 = 1;
const MAX_STEPS_PER_BAR: u32 = 64;
const MAX_LENGTH_BARS: u32 = 1024;
/// Grenzen für `block.setStepCount` (1601-Ansicht).
const MIN_STEP_COUNT: u32 = 8;
const MAX_STEP_COUNT: u32 = 128;

fn block_u32(b: &serde_json::Value, key: &str, default: u32) -> u32 {
    b.get(key).and_then(|v| v.as_u64()).unwrap_or(default as u64) as u32
}

/// Passt den Inhalt eines Bausteins an ein neues Raster an.
///
/// Zwei verschiedene Bewegungen, je nach Art des Inhalts:
///  • EREIGNISSE (Noten, Akkorde, Beat-Trigger, PC-/Pattern-Events) behalten
///    ihren Zeitpunkt: ihre Step-Nummer wird mit `new_spb / old_spb` skaliert.
///    Eine Verdopplung der Auflösung schiebt die Snare also von Step 4 auf 8 —
///    sie klingt an derselben Stelle, nur mit feinerem Raster dazwischen.
///  • VERLÄUFE (Stepped-CC-Werte) werden neu abgetastet (Sample & Hold), sonst
///    stünden zwischen den alten Werten Nullen und die Kurve wäre zerhackt.
///
/// Alles hinter `total` (= neue Gesamt-Stepzahl) fällt weg; Beat-Arrays und
/// Stepped-Werte werden exakt auf `total` gebracht, damit die Editoren die
/// neuen Steps auch anfassen können.
fn refit_block_content(b: &mut serde_json::Value, old_spb: u32, new_spb: u32, total: u32) {
    let scale = new_spb as f64 / old_spb as f64;
    let at = |step: u64| -> u64 { (step as f64 * scale).round() as u64 };
    let dur = |len: u64| -> u64 { ((len as f64 * scale).round() as u64).clamp(1, total as u64) };
    let dur_len = |len: f64| -> f64 { (len * scale).clamp(0.05, total as f64) };

    // Melodie / Akkorde: Position + Länge mitziehen, hinten Abgeschnittenes weg.
    for key in ["notes", "chords"] {
        if let Some(arr) = b.get_mut(key).and_then(|v| v.as_array_mut()) {
            for ev in arr.iter_mut() {
                if let Some(step) = ev.get("step").and_then(|v| v.as_u64()) {
                    // Eine Note mit Versatz im Step (`microTiming`) behält ihren
                    // ZEITPUNKT: Step + Versatz wird skaliert und wieder zerlegt —
                    // sonst rutschte sie bei jedem Auflösungswechsel gegen das
                    // Raster. Ohne Versatz bleibt es beim Runden auf einen Step.
                    let micro = ev.get("microTiming").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    if micro > 0.0 {
                        let t = (step as f64 + micro) * scale;
                        let new_step = (t + 1e-9).floor();
                        ev["step"] = serde_json::json!(new_step as u64);
                        set_micro_timing(ev, (t - new_step).max(0.0));
                    } else {
                        ev["step"] = serde_json::json!(at(step));
                    }
                }
                if let Some(len) = ev.get("lengthSteps").and_then(|v| v.as_f64()) {
                    ev["lengthSteps"] = length_json(dur_len(len));
                }
            }
            arr.retain(|ev| ev.get("step").and_then(|v| v.as_u64()).unwrap_or(0) < total as u64);
        }
    }

    // Program-Change / Pattern-Shift: nur eine Position, kein Länge-Feld.
    for key in ["events", "messages"] {
        if let Some(arr) = b.get_mut(key).and_then(|v| v.as_array_mut()) {
            for ev in arr.iter_mut() {
                if let Some(step) = ev.get("atStep").and_then(|v| v.as_u64()) {
                    ev["atStep"] = serde_json::json!(at(step));
                }
            }
            arr.retain(|ev| ev.get("atStep").and_then(|v| v.as_u64()).unwrap_or(0) < total as u64);
        }
    }

    // Beat: pro Line ein frisches Array der neuen Länge. Nur GESETZTE Steps
    // wandern mit (velocity > 0) — beim Verkleinern der Auflösung fallen sonst
    // Treffer auf leere Nachbarn und löschen sich gegenseitig aus.
    if let Some(lines) = b.get_mut("lines").and_then(|v| v.as_array_mut()) {
        for line in lines.iter_mut() {
            let old_steps = line
                .get("steps")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let mut new_steps: Vec<serde_json::Value> =
                (0..total).map(|_| serde_json::json!({ "velocity": 0 })).collect();
            for (i, s) in old_steps.iter().enumerate() {
                let t = at(i as u64) as usize;
                if t < new_steps.len() && s.get("velocity").and_then(|v| v.as_u64()).unwrap_or(0) > 0 {
                    new_steps[t] = s.clone();
                }
            }
            line["steps"] = serde_json::Value::Array(new_steps);
        }
    }

    // CC-Layer: Stepped neu abtasten, Envelope-Punkte wie Ereignisse verschieben,
    // Random-Intervall im selben Verhältnis mitziehen.
    if let Some(layers) = b.get_mut("layers").and_then(|v| v.as_array_mut()) {
        for layer in layers.iter_mut() {
            match layer.get("kind").and_then(|v| v.as_str()) {
                Some("stepped") => {
                    let old_values: Vec<f64> = layer
                        .get("values")
                        .and_then(|v| v.as_array())
                        .map(|a| a.iter().map(|v| v.as_f64().unwrap_or(0.0)).collect())
                        .unwrap_or_default();
                    let values: Vec<serde_json::Value> = (0..total as usize)
                        .map(|i| {
                            let src = (i as f64 / scale).floor() as usize;
                            serde_json::json!(old_values.get(src).copied().unwrap_or(0.0))
                        })
                        .collect();
                    layer["values"] = serde_json::Value::Array(values);
                }
                Some("envelope") => {
                    if let Some(points) = layer.get_mut("points").and_then(|v| v.as_array_mut()) {
                        for p in points.iter_mut() {
                            if let Some(step) = p.get("step").and_then(|v| v.as_u64()) {
                                p["step"] = serde_json::json!(at(step));
                            }
                        }
                        points.retain(|p| p.get("step").and_then(|v| v.as_u64()).unwrap_or(0) < total as u64);
                    }
                }
                Some("random") => {
                    if let Some(every) = layer.get("everySteps").and_then(|v| v.as_u64()) {
                        layer["everySteps"] = serde_json::json!(dur(every));
                    }
                }
                _ => {}
            }
        }
    }

    // Arp: Gate/Rate sind Step-Längen, also ebenfalls auflösungsabhängig.
    for key in ["gateSteps", "rateSteps"] {
        if let Some(v) = b.get(key).and_then(|v| v.as_u64()) {
            b[key] = serde_json::json!(dur(v));
        }
    }
}

fn find_beat_line_mut<'a>(block: &'a mut serde_json::Value, line_id: &str) -> Option<&'a mut serde_json::Value> {
    block
        .get_mut("lines")?
        .as_array_mut()?
        .iter_mut()
        .find(|l| l.get("id").and_then(|v| v.as_str()) == Some(line_id))
}

fn find_cc_layer_mut<'a>(block: &'a mut serde_json::Value, layer_id: &str) -> Option<&'a mut serde_json::Value> {
    block
        .get_mut("layers")?
        .as_array_mut()?
        .iter_mut()
        .find(|l| l.get("id").and_then(|v| v.as_str()) == Some(layer_id))
}

/// Neuer Layer mit sinnvollen Defaults für seine Art (siehe `CcLayer` im
/// Modell — alle Werte 0..1 normiert, unabhängig von `outMin`/`outMax`).
fn default_cc_layer(kind: &str, steps: usize) -> Option<serde_json::Value> {
    let base = serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "kind": kind,
        "enabled": true,
        "combine": "add",
        "depth": 1.0,
        "offset": 0.0,
    });
    let mut layer = base;
    match kind {
        "lfo" => {
            layer["waveform"] = serde_json::json!("sine");
            layer["rateMode"] = serde_json::json!("bars");
            layer["rateBars"] = serde_json::json!(1.0);
            layer["rateMult"] = serde_json::json!(1.0);
            layer["rateHz"] = serde_json::json!(1.0);
            layer["phase"] = serde_json::json!(0.0);
        }
        "envelope" => {
            layer["points"] = serde_json::json!([]);
        }
        "ramp" => {
            layer["from"] = serde_json::json!(0.0);
            layer["to"] = serde_json::json!(1.0);
        }
        "random" => {
            layer["everySteps"] = serde_json::json!(1);
            layer["smooth"] = serde_json::json!(false);
        }
        "stepped" => {
            layer["values"] = serde_json::json!(vec![0.0f64; steps]);
        }
        _ => return None,
    }
    Some(layer)
}

/// Erste freie (row, col)-Position im 9×9-Raster dieses Bausteintyps
/// (row-major: 1-1, 1-2, …, 9-9). `None`, wenn alle 81 Zellen belegt sind.
/// `blocks` ist die projektweite Bibliothek (`project.blocks`).
fn next_free_slot(blocks: &serde_json::Value, block_type: &str) -> Option<(u8, u8)> {
    let taken: std::collections::HashSet<(u8, u8)> = blocks
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some(block_type))
                .filter_map(|b| {
                    let slot = b.get("slot")?;
                    let row = slot.get("row")?.as_u64()? as u8;
                    let col = slot.get("col")?.as_u64()? as u8;
                    Some((row, col))
                })
                .collect()
        })
        .unwrap_or_default();
    for row in 1u8..=9 {
        for col in 1u8..=9 {
            if !taken.contains(&(row, col)) {
                return Some((row, col));
            }
        }
    }
    None
}

// ── Lane-Control-Helfer (Schnellbedienung) ─────────────────────────────────

fn find_lane<'a>(proj: &'a Project, lane_id: &str) -> Option<(&'a Device, &'a Lane)> {
    for d in &proj.devices {
        if let Some(l) = d.lanes.iter().find(|l| l.id == lane_id) {
            return Some((d, l));
        }
    }
    None
}

fn find_lane_mut<'a>(proj: &'a mut Project, lane_id: &str) -> Option<&'a mut Lane> {
    for d in proj.devices.iter_mut() {
        if let Some(l) = d.lanes.iter_mut().find(|l| l.id == lane_id) {
            return Some(l);
        }
    }
    None
}

/// Ob `control_id` ein zulässiges CC-Ziel für diese Lane ist: ein gelernter
/// Knob mit CC-Mapping, der zum SELBEN Device gehört wie die Lane. Gemeinsame
/// Regel für `lane.setCcControl` und den Macro-Knob eines Lane-Controls —
/// „in Lanes nur CCs wählen, die auch verbunden sind".
fn lane_can_target_control(proj: &Project, lane_id: &str, control_id: &str) -> bool {
    let Some((dev, _)) = find_lane(proj, lane_id) else { return false };
    let Some(ctrl) = find_control(proj, control_id) else { return false };
    ctrl.get("kind").and_then(|v| v.as_str()) == Some("knob")
        && ctrl.get("deviceId").and_then(|v| v.as_str()) == Some(dev.id.as_str())
        && ctrl
            .get("mapping")
            .and_then(|m| m.get("kind"))
            .and_then(|v| v.as_str())
            == Some("cc")
}

fn find_lane_control<'a>(lane: &'a Lane, control_id: &str) -> Option<&'a serde_json::Value> {
    lane.controls
        .as_array()?
        .iter()
        .find(|c| c.get("id").and_then(|v| v.as_str()) == Some(control_id))
}

fn find_lane_control_mut<'a>(lane: &'a mut Lane, control_id: &str) -> Option<&'a mut serde_json::Value> {
    lane.controls
        .as_array_mut()?
        .iter_mut()
        .find(|c| c.get("id").and_then(|v| v.as_str()) == Some(control_id))
}

/// (Port, Kanal) für eine Lane — der Kanal sitzt an der Lane, der Port am Device.
fn lane_port_channel(dev: &Device, lane: &Lane) -> (String, u8) {
    let ch = lane.channel.clamp(1, 16);
    (dev.midi_out_port.clone(), ch)
}

/// Wohin ein Probeton aus dem Baustein-Detail geht (Port, Kanal 1–16).
///
/// Ein Baustein trägt selbst KEIN Ziel — kein Port, kein Kanal (s. `BlockBase`
/// in shared/model.ts): das Ziel sitzt an der Lane. Zum Anspielen wird deshalb
/// die erste Lane gesucht, die diesen Baustein wirklich in einem Slot hat —
/// das ist das Gerät, auf dem er beim Abspielen auch klingt. Steckt er noch in
/// keiner Lane (frisch aus der Bibliothek), tut es die erste Lane mit passender
/// Rolle, sonst die erste Lane überhaupt: zum Vorhören ist irgendein hörbares
/// Ziel besser als Stille.
fn block_preview_target(proj: &Project, block_id: &str) -> Option<(String, u8)> {
    block_target_lane(proj, block_id).map(|(dev, lane)| lane_port_channel(dev, lane))
}

/// Die Lane hinter `block_preview_target` (Regeln dort) — samt Device.
fn block_target_lane<'a>(proj: &'a Project, block_id: &str) -> Option<(&'a Device, &'a Lane)> {
    let role = proj
        .blocks
        .as_array()
        .and_then(|a| a.iter().find(|b| b.get("id").and_then(|v| v.as_str()) == Some(block_id)))
        .and_then(|b| b.get("type").and_then(|v| v.as_str()))
        .map(str::to_string);

    let mut by_role: Option<(&'a Device, &'a Lane)> = None;
    let mut any: Option<(&'a Device, &'a Lane)> = None;
    for dev in &proj.devices {
        for lane in &dev.lanes {
            let uses_block = lane.slots.as_array().is_some_and(|slots| {
                slots
                    .iter()
                    .any(|s| s.get("blockId").and_then(|v| v.as_str()) == Some(block_id))
            });
            if uses_block {
                return Some((dev, lane));
            }
            if by_role.is_none() && role.as_deref() == Some(lane.role.as_str()) {
                by_role = Some((dev, lane));
            }
            if any.is_none() {
                any = Some((dev, lane));
            }
        }
    }
    by_role.or(any)
}

/// Armiert (bzw. entwaffnet mit `None`) die Noten-Eingabe der Piano-Rolle.
///
/// Beim Entwaffnen bekommt jede Note, die das Mithören noch hält, ihr
/// Note-Off — ein Editor, den man mitten im Akkord schließt, dürfte sonst
/// einen Ton stehen lassen, den nur noch Panic beendet.
fn set_note_input(state: &AppState, block_id: Option<&str>) {
    let (echo, source_ports) = block_id
        .map(|id| {
            let proj = state.project.lock().unwrap();
            match block_target_lane(&proj, id) {
                // Nur der gewählte Eingang der Ziel-Lane darf einspielen
                // (s. `NoteInputArm`).
                Some((dev, lane)) => (
                    Some(lane_port_channel(dev, lane)),
                    crate::state::lane_input_ports(lane),
                ),
                None => (None, Vec::new()),
            }
        })
        .unwrap_or((None, Vec::new()));

    let previous = {
        let mut guard = state.note_input.lock().unwrap();
        let previous = guard.take();
        *guard = block_id.map(|id| crate::state::NoteInputArm {
            block_id: id.to_string(),
            echo,
            held: std::collections::HashSet::new(),
            source_ports,
        });
        previous
    };

    if let Some(prev) = previous {
        if let Some((port, ch)) = prev.echo {
            for note in prev.held {
                state
                    .clock
                    .send(ClockCommand::Midi(port.clone(), vec![0x80 | (ch - 1), note, 0]));
            }
        }
    }

    let _ = state.events.send(serde_json::json!({
        "t": "noteInput.armed",
        "blockId": block_id,
    }));
}

/// Feuert ein Lane-Control live (Press/Release) — Drum-Trigger, Mute-Toggle,
/// Noten-Control oder MIDI-Signal-Button. Läuft am Playback-Engine vorbei,
/// direkt wie die Live-Controls im Dashboard.
fn lane_control_trigger(state: &AppState, lane_id: &str, control_id: &str, pressed: bool) {
    let (port, ch, kind, action, note, vel, target_block, target_line, message, repeat_steps, rate_div) = {
        let proj = state.project.lock().unwrap();
        let Some((dev, lane)) = find_lane(&proj, lane_id) else { return };
        let Some(ctrl) = find_lane_control(lane, control_id) else { return };
        let (port, ch) = lane_port_channel(dev, lane);
        let kind = ctrl.get("kind").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let action = ctrl.get("action").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let note = ctrl.get("note").and_then(|v| v.as_u64()).unwrap_or(60) as u8;
        let vel = ctrl.get("velocity").and_then(|v| v.as_u64()).unwrap_or(100) as u8;
        let target_block = ctrl.get("targetBlockId").and_then(|v| v.as_str()).map(str::to_string);
        let target_line = ctrl.get("targetLineId").and_then(|v| v.as_str()).map(str::to_string);
        let message = ctrl.get("message").cloned();
        let repeat_steps = ctrl.get("steps").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
        // "roll": Hits pro Viertelnote (4 = Sechzehntel, 8 = 32tel, …).
        let rate_div = ctrl.get("rateDiv").and_then(|v| v.as_u64()).unwrap_or(4) as u32;
        (port, ch, kind, action, note, vel, target_block, target_line, message, repeat_steps, rate_div)
    };

    match kind.as_str() {
        "beatRepeat" => {
            if pressed {
                state.clock.send(ClockCommand::PressBeatRepeat(lane_id.to_string(), repeat_steps));
            } else {
                state.clock.send(ClockCommand::ReleaseBeatRepeat(lane_id.to_string()));
            }
        }
        "roll" => {
            if pressed {
                // PPQN = 24 (protokollweite Konstante, s. server/src/clock.rs).
                let rate_pulses = (24u32 / rate_div.max(1)).max(1);
                state.clock.send(ClockCommand::PressRoll(
                    control_id.to_string(),
                    lane_id.to_string(),
                    note,
                    vel,
                    rate_pulses,
                ));
            } else {
                state.clock.send(ClockCommand::ReleaseRoll(control_id.to_string()));
            }
        }
        "scatter" => {
            if pressed {
                state.clock.send(ClockCommand::PressScatter(lane_id.to_string()));
            } else {
                state.clock.send(ClockCommand::ReleaseScatter(lane_id.to_string()));
            }
        }
        "drumButton" if action == "trigger" => {
            let bytes = if pressed {
                vec![0x90 | (ch - 1), note, vel]
            } else {
                vec![0x80 | (ch - 1), note, 0]
            };
            state.clock.send(ClockCommand::Midi(port, bytes));
        }
        "drumButton" if action == "muteToggle" => {
            if pressed {
                if let (Some(bid), Some(lid)) = (target_block, target_line) {
                    let mut proj = state.project.lock().unwrap();
                    if let Some(b) = find_block_mut(&mut proj, &bid) {
                        if let Some(line) = find_beat_line_mut(b, &lid) {
                            let cur = line.get("muted").and_then(|v| v.as_bool()).unwrap_or(false);
                            line["muted"] = serde_json::json!(!cur);
                        }
                    }
                    drop(proj);
                    broadcast_snapshot(state);
                }
            }
        }
        "note" => {
            let bytes = if pressed {
                vec![0x90 | (ch - 1), note, vel]
            } else {
                vec![0x80 | (ch - 1), note, 0]
            };
            state.clock.send(ClockCommand::Midi(port, bytes));
        }
        "midiSignal" => {
            if let Some(msg) = message {
                if let Some(bytes) = message_bytes(ch, &msg, pressed) {
                    state.clock.send(ClockCommand::Midi(port, bytes));
                }
            }
        }
        _ => {}
    }
}

/// Setzt den Wert eines Macro-Knobs einer Lane. Der Macro-Knob ist nur eine
/// Fernbedienung für einen gelernten Dashboard-Knob (`controlId`): Wert, Kanal
/// und CC-Nummer liegen dort, damit Lane und Dashboard denselben Regler zeigen
/// statt zwei Wahrheiten zu führen — und damit hier gar kein freies CC gewählt
/// werden kann, das an keinem Gerät hängt.
///
/// Bewusst OHNE `broadcast_snapshot`: beim Ziehen kommen sehr viele Werte
/// hintereinander: ein voller Snapshot (inkl. Autosave) pro Wert wäre unnötige
/// Last — dieselbe Überlegung wie bei `control.setValue`.
fn lane_control_set_value(state: &AppState, lane_id: &str, control_id: &str, value: u8) {
    let target_id = {
        let proj = state.project.lock().unwrap();
        let Some((_, lane)) = find_lane(&proj, lane_id) else { return };
        let Some(ctrl) = find_lane_control(lane, control_id) else { return };
        ctrl.get("controlId")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    let Some(target_id) = target_id else { return };

    let mut proj = state.project.lock().unwrap();
    if let Some(c) = find_control_mut(&mut proj, &target_id) {
        c["value"] = serde_json::json!(value);
    }
    let cc = control_cc(&proj, &target_id);
    drop(proj);

    match cc {
        Some((port, ch, num)) => {
            state
                .clock
                .send(ClockCommand::Midi(port, vec![0xB0 | (ch - 1), num, value]));
            let _ = state.events.send(serde_json::json!({
                "t": "control.valueChanged",
                "controlId": target_id,
                "value": value,
            }));
        }
        None => warn_no_mapping(state, &target_id),
    }
}

/// Baut MIDI-Bytes aus einer `PatternMessage` für Press/Release eines
/// MidiSignalControl. Release ist nur bei `kind=="note"` sinnvoll (Note-Off) —
/// PC/CC/PitchBend feuern als einmaliger Impuls beim Press.
fn message_bytes(channel: u8, msg: &serde_json::Value, pressed: bool) -> Option<Vec<u8>> {
    let kind = msg.get("kind").and_then(|v| v.as_str())?;
    let ch = channel.clamp(1, 16) - 1;
    let data1 = msg.get("data1").and_then(|v| v.as_u64()).unwrap_or(0) as u8;
    let data2 = msg.get("data2").and_then(|v| v.as_u64()).unwrap_or(127) as u8;
    match kind {
        "note" => Some(if pressed {
            vec![0x90 | ch, data1, data2]
        } else {
            vec![0x80 | ch, data1, 0]
        }),
        "cc" if pressed => Some(vec![0xB0 | ch, data1, data2]),
        "programChange" if pressed => Some(vec![0xC0 | ch, data1]),
        "pitchBend" if pressed => {
            let v14 = msg.get("value14").and_then(|v| v.as_u64()).unwrap_or(8192) as u16;
            Some(vec![0xE0 | ch, (v14 & 0x7F) as u8, ((v14 >> 7) & 0x7F) as u8])
        }
        _ => None,
    }
}

// ── Control-Helfer (Live-Controls) ─────────────────────────────────────────

fn find_control_mut<'a>(proj: &'a mut Project, id: &str) -> Option<&'a mut serde_json::Value> {
    proj.controls
        .as_array_mut()?
        .iter_mut()
        .find(|c| c.get("id").and_then(|v| v.as_str()) == Some(id))
}

fn find_control(proj: &Project, id: &str) -> Option<serde_json::Value> {
    proj.controls
        .as_array()?
        .iter()
        .find(|c| c.get("id").and_then(|v| v.as_str()) == Some(id))
        .cloned()
}

/// Ob dem Control ein Ziel-Device zugewiesen ist (sonst geht MIDI nur an den virtuellen Port).
fn has_device(proj: &Project, id: &str) -> bool {
    find_control(proj, id)
        .and_then(|c| c.get("deviceId").cloned())
        .map(|v| v.is_string())
        .unwrap_or(false)
}

/// Warnt die UI, dass ein Control kein Ziel-Device hat — gedrosselt, damit ein
/// gezogener CC-Regler (viele setValue-Events/Sekunde) die UI nicht flutet.
fn warn_no_device(state: &AppState, control_id: &str) {
    const COOLDOWN: std::time::Duration = std::time::Duration::from_secs(3);
    let mut last = state.last_device_warning.lock().unwrap();
    let now = std::time::Instant::now();
    if last.map(|t| now.duration_since(t) < COOLDOWN).unwrap_or(false) {
        return;
    }
    *last = Some(now);
    let _ = state.events.send(serde_json::json!({
        "t": "control.sendError",
        "controlId": control_id,
        "message": "No device assigned — pick one via \"Device …\" in the context menu, otherwise sound only goes to the virtual port.",
    }));
}

/// Warnt die UI, dass ein Control noch keine CC-Zuordnung hat — z.B. ein
/// frisch angelegter Makro-Knopf, der noch nie per MIDI-Learn belegt wurde.
/// Ohne diese Meldung verschwindet `control.setValue` sonst lautlos: der
/// `value` im Projekt-State ändert sich (UI zeigt Bewegung), aber es geht
/// kein einziges Byte raus, ohne dass irgendwas das meldet. Gleiches
/// Cooldown-Timing wie `warn_no_device` (viele setValue-Events beim Ziehen).
fn warn_no_mapping(state: &AppState, control_id: &str) {
    const COOLDOWN: std::time::Duration = std::time::Duration::from_secs(3);
    let mut last = state.last_device_warning.lock().unwrap();
    let now = std::time::Instant::now();
    if last.map(|t| now.duration_since(t) < COOLDOWN).unwrap_or(false) {
        return;
    }
    *last = Some(now);
    let _ = state.events.send(serde_json::json!({
        "t": "control.sendError",
        "controlId": control_id,
        "message": "This control has no CC mapping yet — long-press it and MIDI-learn a knob/fader to send it out.",
    }));
}

/// Ziel-Port eines Controls: Device-Port oder leer (→ virtueller Port).
fn control_port(proj: &Project, ctrl: &serde_json::Value) -> String {
    control_device(proj, ctrl).map(|d| d.midi_out_port.clone()).unwrap_or_default()
}

fn control_device<'a>(proj: &'a Project, ctrl: &serde_json::Value) -> Option<&'a Device> {
    let did = ctrl.get("deviceId").and_then(|v| v.as_str())?;
    proj.devices.iter().find(|d| d.id == did)
}

/// MIDI-Bytes für Press/Release eines Taster-Controls — abhängig vom
/// gelernten Mapping-Typ:
///  - `note`: Note-On (press) / Note-Off (release).
///  - `cc`: nur wenn der Nutzer das CC explizit als Taster gewählt hat
///    (`ctrl.kind == "button"`, siehe `control.setKind`) — sonst ist es ein
///    Drehregler und läuft über `control.setValue`/`control_cc`. Sendet
///    127 (press) / 0 (release), wie ein typischer Controller-Taster.
///  - `programChange`: nur press (PC kennt kein Release).
///
/// Kanal kommt bewusst IMMER aus dem beim Lernen aufgezeichneten Mapping,
/// nicht vom zugewiesenen Device: ein Keyboard wie das P-6 kann Noten auf
/// unterschiedlichen Kanälen senden (Zonen/Parts), und genau der beim Lernen
/// erfasste Kanal ist der, den das Zielgerät für *diese* Note tatsächlich
/// erwartet. Ein Device-Kanal als Override hat früher genau das kaputt
/// gemacht (Kanal 4 wurde durch den alten Geräte-Kanal 11 überschrieben).
fn control_trigger(proj: &Project, id: &str, pressed: bool) -> Option<(String, Vec<u8>)> {
    let ctrl = find_control(proj, id)?;
    // "keyboard"-Controls sind eine reine Live-Aktivitäts-Anzeige (matchen
    // jede Note ihres Kanals) — kein einzelner Ton zum Antippen.
    if ctrl.get("kind").and_then(|v| v.as_str()) == Some("keyboard") {
        return None;
    }
    let map = ctrl.get("mapping")?;
    let kind = map.get("kind").and_then(|v| v.as_str())?;
    let ch = (map.get("channel").and_then(|v| v.as_u64()).unwrap_or(1) as u8).clamp(1, 16);
    let num = map.get("number").and_then(|v| v.as_u64()).unwrap_or(0) as u8;
    let port = control_port(proj, &ctrl);
    match kind {
        "note" => {
            let bytes = if pressed {
                vec![0x90 | (ch - 1), num, 100]
            } else {
                vec![0x80 | (ch - 1), num, 0]
            };
            Some((port, bytes))
        }
        "cc" if ctrl.get("kind").and_then(|v| v.as_str()) == Some("button") => {
            let val = if pressed { 127 } else { 0 };
            Some((port, vec![0xB0 | (ch - 1), num, val]))
        }
        "programChange" if pressed => Some((port, vec![0xC0 | (ch - 1), num])),
        _ => None,
    }
}

/// (Port, Kanal 1–16, CC-Nummer) falls das Control CC sendet.
fn control_cc(proj: &Project, id: &str) -> Option<(String, u8, u8)> {
    let ctrl = find_control(proj, id)?;
    let map = ctrl.get("mapping")?;
    if map.get("kind").and_then(|v| v.as_str())? != "cc" {
        return None;
    }
    let ch = (map.get("channel").and_then(|v| v.as_u64()).unwrap_or(1) as u8).clamp(1, 16);
    let num = map.get("number").and_then(|v| v.as_u64()).unwrap_or(1) as u8;
    Some((control_port(proj, &ctrl), ch, num))
}

// ── Default-Inhalte für neu angelegte Bausteine ─────────────────────────────
// `slot` wird bewusst NICHT hier gesetzt — der Aufrufer weist per
// `next_free_slot` die nächste freie (row, col) im 9×9-Raster des Typs zu.

fn demo_slot(block_id: &str) -> serde_json::Value {
    serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "blockId": block_id,
        "transpose": 0,
        "speed": 1,
        // "off" (einmal), NICHT "loop": sonst rückt "sequential"/"random" nie
        // weiter, weil der Slot nie fertig wird (bei nur einem Slot in der
        // Lane unsichtbar, da er ohnehin zu sich selbst zurück-wrapped).
        "loopMode": "off",
        "loopCount": 0,
    })
}

fn default_block_for(role: &str) -> Option<serde_json::Value> {
    match role {
        "melody" => Some(blank_melody_block()),
        "beat" => Some(blank_beat_block()),
        "cc" => Some(default_cc_block()),
        "chord" => Some(default_chord_block()),
        "arp" => Some(default_arp_block()),
        "walker" => Some(default_walker_block()),
        "programChange" => Some(default_program_change_block()),
        "patternShift" => Some(default_pattern_shift_block()),
        _ => None,
    }
}

/// Leerer Baustein — jeder neu angelegte Melodie-Baustein startet ohne Noten
/// (nicht mehr mit einer festen Demo-Bassline geklont), damit "+" jedes Mal
/// wirklich etwas Neues anlegt statt derselben Kachel mit anderer ID.
fn blank_melody_block() -> serde_json::Value {
    serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "type": "melody",
        "name": "Mel",
        "lengthBars": 1,
        "timeSignature": "4/4",
        "stepsPerBar": 16,
        "notes": [],
    })
}

/// Leerer Baustein mit drei benannten, aber stummen Lines (Kick/Snare/Hat) —
/// das Beat-Editor-Grid kann bislang keine Lines hinzufügen/entfernen, daher
/// müssen die Lines vorhanden sein; das Muster selbst ist aber leer, nicht
/// die feste Demo-Groove-Kopie.
fn blank_beat_block() -> serde_json::Value {
    let line = |name: &str, note: u8| {
        let steps: Vec<serde_json::Value> = (0..16).map(|_| serde_json::json!({ "velocity": 0 })).collect();
        serde_json::json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "name": name,
            "note": note,
            "muted": false,
            "steps": steps,
        })
    };
    serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "type": "beat",
        "name": "Beat",
        "lengthBars": 1,
        "timeSignature": "4/4",
        "stepsPerBar": 16,
        "lines": [line("Kick", 36), line("Snare", 38), line("Hat", 42)],
    })
}

/// Ein CC-Baustein beschreibt NUR die Bewegung (Layer + Wertebereich). Wohin
/// sie geht — Gerät, Kanal, CC-Nummer — entscheidet die Lane über ihren
/// Ziel-Knob (`Lane.ccControlId`), damit derselbe Baustein in mehreren Lanes
/// auf unterschiedlichen CCs laufen kann.
fn default_cc_block() -> serde_json::Value {
    serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "type": "cc",
        "name": "CC",
        "lengthBars": 1,
        "timeSignature": "4/4",
        "stepsPerBar": 16,
        "outMin": 0,
        "outMax": 127,
        "layers": [{
            "id": uuid::Uuid::new_v4().to_string(),
            "kind": "stepped",
            "enabled": true,
            "combine": "replace",
            "depth": 1.0,
            "offset": 0.0,
            "values": vec![0.0f64; 16],
        }],
    })
}

fn default_chord_block() -> serde_json::Value {
    serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "type": "chord",
        "name": "Chord",
        "lengthBars": 1,
        "timeSignature": "4/4",
        "stepsPerBar": 16,
        "baseNote": 60,
        "chords": [],
    })
}

fn default_arp_block() -> serde_json::Value {
    serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "type": "arp",
        "name": "Arp",
        "lengthBars": 1,
        "timeSignature": "4/4",
        "stepsPerBar": 16,
        // Quadrate (Tonhöhen) + Melodie (Indizes darauf) — s. `with_arp`.
        "chordNotes": [60, 64, 67],
        "pattern": [0, 1, 2, 1],
        "gateSteps": 1,
        "rateSteps": 1,
        "velocity": 100,
    })
}

/// Ein neuer Walker startet mit einem Käfig aus einer Oktave (C3..C5) und
/// einer Node in der Mitte, die takt-weise einen Halbton nach oben wandert —
/// hörbar direkt nach dem Anlegen, ohne dass erst ein Käfig konfiguriert
/// werden muss.
fn default_walker_block() -> serde_json::Value {
    serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "type": "walker",
        "name": "Walk",
        "lengthBars": 1,
        "timeSignature": "4/4",
        "stepsPerBar": 16,
        "borderLow": 48,
        "borderHigh": 72,
        "nodes": [{
            "id": uuid::Uuid::new_v4().to_string(),
            "startNote": 60,
            "stepSemitones": 1,
            "intervalBars": 1,
            "mode": "sequential",
            "startDirection": "up",
        }],
        "style": "up",
        "gateSteps": 1,
        "rateSteps": 1,
        "velocity": 100,
    })
}

fn default_program_change_block() -> serde_json::Value {
    serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "type": "programChange",
        "name": "PC",
        "lengthBars": 1,
        "timeSignature": "4/4",
        "stepsPerBar": 16,
        "events": [],
    })
}

fn default_pattern_shift_block() -> serde_json::Value {
    serde_json::json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "type": "patternShift",
        "name": "Ptn",
        "lengthBars": 1,
        "timeSignature": "4/4",
        "stepsPerBar": 16,
        "messages": [],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Einspielen: eine Tonhöhe, die es schon als Quadrat gibt, wird
    /// wiederverwendet (nicht verdoppelt); eine neue legt ein Quadrat an. Die
    /// Stelle wird gesetzt bzw. am Ende angehängt (auch bei einem Index hinter
    /// dem Ende).
    #[test]
    fn arp_play_in_reuses_or_creates_squares() {
        let mut squares = vec![60, 64];
        let mut pattern = vec![0, 1];
        arp_play_in(&mut squares, &mut pattern, 2, 64); // vorhandenes Quadrat B
        assert_eq!((squares.clone(), pattern.clone()), (vec![60, 64], vec![0, 1, 1]));
        arp_play_in(&mut squares, &mut pattern, 3, 67); // neues Quadrat C
        assert_eq!((squares.clone(), pattern.clone()), (vec![60, 64, 67], vec![0, 1, 1, 2]));
        arp_play_in(&mut squares, &mut pattern, 0, 67); // bestehende Stelle ersetzen
        assert_eq!(pattern, vec![2, 1, 1, 2]);
        arp_play_in(&mut squares, &mut pattern, 9, 60); // hinter dem Ende: anhängen
        assert_eq!(pattern, vec![2, 1, 1, 2, 0]);
        // Ein Quadrat, das sich zuvor kreuzte, bleibt eigenständig: das ERSTE
        // mit passender Tonhöhe gewinnt.
        let mut sq = vec![60, 60];
        let mut pat = vec![];
        arp_play_in(&mut sq, &mut pat, 0, 60);
        assert_eq!(pat, vec![0]);
    }

    /// Pfeile an einer Stelle: allein auf ihrem Quadrat → das Quadrat wandert;
    /// geteilt → nur diese Stelle zieht um (auf ein vorhandenes oder neues
    /// Quadrat), die anderen bleiben; Pausen und die Grenzen 0/127 bleiben stehen.
    #[test]
    fn arp_shift_step_changes_only_that_step() {
        // Quadrat A (60) wird von Stelle 0 UND 2 benutzt, B (64) nur von Stelle 1.
        let mut squares = vec![60, 64];
        let mut pattern = vec![0, 1, 0];
        arp_shift_step(&mut squares, &mut pattern, 1, 1, None); // allein → B selbst
        assert_eq!((squares.clone(), pattern.clone()), (vec![60, 65], vec![0, 1, 0]));
        arp_shift_step(&mut squares, &mut pattern, 2, 5, None); // geteilt, 60+5=65 existiert schon → zeigt dorthin
        assert_eq!((squares.clone(), pattern.clone()), (vec![60, 65], vec![0, 1, 1]));
        arp_shift_step(&mut squares, &mut pattern, 0, 2, None); // jetzt allein auf A → A wandert
        assert_eq!((squares.clone(), pattern.clone()), (vec![62, 65], vec![0, 1, 1]));
        arp_shift_step(&mut squares, &mut pattern, 2, 3, None); // geteilt mit 1, 65+3=68 neu
        assert_eq!((squares.clone(), pattern.clone()), (vec![62, 65, 68], vec![0, 1, 2]));
        // Pause, Index hinter dem Ende, Grenze: nichts passiert.
        let mut sq = vec![127];
        let mut pat = vec![-1, 0];
        arp_shift_step(&mut sq, &mut pat, 0, 1, None);
        arp_shift_step(&mut sq, &mut pat, 9, 1, None);
        arp_shift_step(&mut sq, &mut pat, 1, 1, None);
        assert_eq!((sq, pat), (vec![127], vec![-1, 0]));
    }

    /// Mit Skala gehen die Pfeile von Skalenton zu Skalenton — in jeder
    /// Tonart; ohne (oder "chromatic") bleibt es bei Halbtönen.
    #[test]
    fn arp_arrows_follow_the_blocks_scale() {
        let a_minor_pent = serde_json::json!({ "scale": { "root": "A", "name": "pentatonicMinor" } });
        let sc = arp_scale(&a_minor_pent);
        assert!(sc.is_some());
        assert_eq!(arp_step_pitch(69, 1, sc), 72); // A → C
        assert_eq!(arp_step_pitch(72, -1, sc), 69);
        let mut squares = vec![69, 76];
        let mut pattern = vec![0, 1, 0];
        arp_shift_step(&mut squares, &mut pattern, 1, 1, sc); // allein: E → G
        assert_eq!(squares, vec![69, 79]);
        assert!(arp_scale(&serde_json::json!({ "scale": { "root": "C", "name": "chromatic" } })).is_none());
        assert!(arp_scale(&serde_json::json!({})).is_none());
        assert_eq!(arp_step_pitch(60, 1, None), 61);
    }

    #[test]
    fn arp_fit_length_makes_the_loop_end_on_a_bar_line() {
        let fit = |len: usize, rate: u32, spb: u32, extra: serde_json::Value| {
            let mut b = serde_json::json!({
                "type": "arp", "pattern": vec![0; len], "rateSteps": rate, "stepsPerBar": spb, "lengthBars": 1,
            });
            if let (Some(o), Some(e)) = (b.as_object_mut(), extra.as_object()) {
                o.extend(e.clone());
            }
            arp_fit_length(&mut b);
            b["lengthBars"].as_u64().unwrap()
        };
        let none = serde_json::json!({});
        assert_eq!(fit(8, 1, 16, none.clone()), 1);
        assert_eq!(fit(16, 1, 16, none.clone()), 1);
        assert_eq!(fit(6, 1, 16, none.clone()), 3); // 48 Steps = 8 × 6
        assert_eq!(fit(5, 2, 16, none.clone()), 5); // 10 Steps pro Durchlauf → 80 Steps
        assert_eq!(fit(32, 1, 16, none.clone()), 2);
        assert_eq!(fit(0, 1, 16, none.clone()), 1); // leer: unverändert
        assert_eq!(fit(6, 1, 16, serde_json::json!({ "fitBar": false })), 1); // aus
        // Zu lang für "geht genau auf": einmal hineinpassen genügt.
        // Tempo in Pulsen: 1/32 (3 Pulse) × 16 Stellen = 48 Pulse = ½ Takt → 1 Takt;
        // 1/16-Triole (4) × 6 Stellen = 24 Pulse → 1 Takt; 1/8 (12) × 5 Stellen = 60 → 5 Takte.
        assert_eq!(fit(16, 1, 16, serde_json::json!({ "ratePulses": 3 })), 1);
        assert_eq!(fit(6, 1, 16, serde_json::json!({ "ratePulses": 4 })), 1);
        assert_eq!(fit(5, 1, 16, serde_json::json!({ "ratePulses": 12 })), 5);
        assert_eq!(fit(97, 1, 16, none), 7); // 97 Steps: 97 Takte wären zu viel → 7 Takte
    }

    #[test]
    fn arp_randomize_builds_a_valid_melody_in_the_scale() {
        let a_minor_pent = serde_json::json!({ "scale": { "root": "A", "name": "pentatonicMinor" } });
        let sc = arp_scale(&a_minor_pent);
        // Ohne Quadrate: fünf Skalentöne ab dem Grundton, Melodie mit 8 Stellen.
        let (mut squares, mut pattern) = (vec![], vec![]);
        arp_randomize(&mut squares, &mut pattern, sc, 42);
        assert_eq!(squares, vec![57, 60, 62, 64, 67]); // A3 C D E G
        assert_eq!(pattern.len(), 8);
        assert!(pattern.iter().all(|&p| (-1..squares.len() as i64).contains(&p)));
        for w in pattern.windows(2) {
            assert!(w[0] < 0 || w[0] != w[1], "same square twice in a row: {pattern:?}");
        }
        // Vorhandene Quadrate und Länge bleiben; anderer Seed → andere Melodie.
        let mut sq = vec![60, 64, 67];
        let mut pat = vec![0; 12];
        arp_randomize(&mut sq, &mut pat, None, 1);
        assert_eq!((sq.clone(), pat.len()), (vec![60, 64, 67], 12));
        let first = pat.clone();
        arp_randomize(&mut sq, &mut pat, None, 2);
        assert_ne!(first, pat);
    }

    /// Obergrenze der Quadrate: ist sie erreicht, wird für eine unbekannte
    /// Tonhöhe weder ein Quadrat noch eine Stelle angelegt.
    #[test]
    fn arp_play_in_respects_square_cap() {
        let mut squares: Vec<i64> = (0..MAX_ARP_SQUARES as i64).collect();
        let mut pattern = vec![];
        arp_play_in(&mut squares, &mut pattern, 0, 100);
        assert_eq!(squares.len(), MAX_ARP_SQUARES);
        assert!(pattern.is_empty());
    }

    /// Auflösung verdoppeln: die Musik bleibt an derselben Stelle, nur das
    /// Raster darum wird feiner.
    #[test]
    fn doubling_the_resolution_keeps_events_in_time() {
        let mut block = serde_json::json!({
            "type": "melody",
            "notes": [{ "step": 0, "lengthSteps": 2, "note": 60, "velocity": 100 },
                      { "step": 4, "lengthSteps": 1, "note": 63, "velocity": 100 }],
        });
        refit_block_content(&mut block, 16, 32, 32);
        let notes = block["notes"].as_array().unwrap();
        assert_eq!(notes[0]["step"], 0);
        assert_eq!(notes[0]["lengthSteps"], 4);
        assert_eq!(notes[1]["step"], 8);
        assert_eq!(notes[1]["lengthSteps"], 2);
    }

    /// Beat-Lines bekommen exakt die neue Gesamtlänge — sonst könnten die
    /// hinzugekommenen Steps im Editor nicht angetippt werden (`beat.toggleStep`
    /// greift nur auf vorhandene Indizes zu).
    #[test]
    fn beat_lines_are_resized_and_hits_move_with_the_grid() {
        let steps: Vec<serde_json::Value> = (0..16)
            .map(|i| serde_json::json!({ "velocity": if i == 4 { 100 } else { 0 } }))
            .collect();
        let mut block = serde_json::json!({ "type": "beat", "lines": [{ "steps": steps }] });
        refit_block_content(&mut block, 16, 32, 64); // 32 Substeps, 2 Takte
        let out = block["lines"][0]["steps"].as_array().unwrap();
        assert_eq!(out.len(), 64);
        assert_eq!(out[8]["velocity"], 100);
        assert_eq!(out[4]["velocity"], 0);
    }

    /// Kürzen (2 Takte → 1) schneidet hinten ab, statt Events auf den letzten
    /// Step zu stapeln. Die Auflösung bleibt dabei gleich, die Positionen auch.
    #[test]
    fn shrinking_drops_events_past_the_new_end() {
        let mut block = serde_json::json!({
            "type": "programChange",
            "events": [{ "atStep": 4, "program": 1 }, { "atStep": 20, "program": 2 }],
        });
        refit_block_content(&mut block, 16, 16, 16);
        let events = block["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["atStep"], 4);
    }

    /// Stepped-CC ist ein Verlauf, kein Ereignis: neu abtasten (Sample & Hold),
    /// damit zwischen den alten Werten keine Nullen stehen.
    #[test]
    fn stepped_cc_values_are_resampled() {
        let mut block = serde_json::json!({
            "type": "cc",
            "layers": [{ "kind": "stepped", "values": [0.25, 0.5] }],
        });
        refit_block_content(&mut block, 2, 4, 4);
        assert_eq!(
            block["layers"][0]["values"],
            serde_json::json!([0.25, 0.25, 0.5, 0.5])
        );
    }
}

#[cfg(test)]
mod free_timing_tests {
    use super::*;

    #[test]
    fn whole_lengths_stay_integers_and_free_ones_become_decimals() {
        assert_eq!(length_json(2.0), 2);
        assert_eq!(length_json(1.9999), 2);
        assert_eq!(length_json(1.5), serde_json::json!(1.5));
        assert_eq!(length_json(0.3333333), serde_json::json!(0.333));
    }

    #[test]
    fn micro_timing_zero_removes_the_field() {
        let mut n = serde_json::json!({ "step": 3, "note": 60 });
        set_micro_timing(&mut n, 0.25);
        assert_eq!(n["microTiming"], 0.25);
        set_micro_timing(&mut n, 0.0);
        assert!(n.get("microTiming").is_none());
    }

    #[test]
    fn resolution_change_scales_fractional_note_lengths() {
        let mut b = serde_json::json!({
            "notes": [{ "step": 4, "lengthSteps": 1.5, "microTiming": 0.5, "note": 60, "velocity": 100 }],
        });
        // 16 → 32 Steps pro Takt: 4,5 alte Steps = 9,0 neue — dieselbe Zeit.
        refit_block_content(&mut b, 16, 32, 32);
        let n = &b["notes"][0];
        assert_eq!(n["step"], 9);
        assert!(n.get("microTiming").is_none());
        assert_eq!(n["lengthSteps"], 3);

        // 16 → 24: 4,5 → 6,75 — Step 6 plus Dreiviertel.
        let mut b = serde_json::json!({
            "notes": [{ "step": 4, "lengthSteps": 1, "microTiming": 0.5, "note": 60, "velocity": 100 }],
        });
        refit_block_content(&mut b, 16, 24, 24);
        let n = &b["notes"][0];
        assert_eq!(n["step"], 6);
        assert_eq!(n["microTiming"], 0.75);
    }
}
