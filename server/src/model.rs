//! Datenmodell (Rust-Spiegel von shared/model.ts, via serde JSON-kompatibel).
//! Für das Grundgerüst zunächst die Kern-Strukturen; wird schrittweise erweitert.

use serde::{Deserialize, Serialize};

pub type Id = String;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Scale {
    pub root: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetronomeConfig {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<Id>,
    pub channel: u8,
    pub accent_note: u8,
    pub note: u8,
    pub count_in_bars: u32,
}

impl Default for MetronomeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            device_id: None,
            channel: 10,
            accent_note: 76,
            note: 77,
            count_in_bars: 1,
        }
    }
}

/// Ziel einer Trigger-Kette: „wird ein Slot dieser Lane ausgelöst, feuere
/// zusätzlich (laneId, slotId)". Sitzt an der Lane, weil dort auch Kanal und
/// CC-Ziel liegen — Bausteine bleiben reiner, wiederverwendbarer Inhalt.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChainSlot {
    pub lane_id: Id,
    pub slot_id: Id,
}

/// Note-Echo/Delay-Konfiguration einer Lane — s. `engine::EchoConfig`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneEcho {
    pub repeats: u32,
    /// Hits pro Viertelnote (wie beim Roll-LaneControl) — 8 = Achtel-Delay.
    pub rate_div: u32,
    /// 0..1 — Velocity-Multiplikator PRO Wiederholung.
    pub decay: f64,
}

/// Glide/Portamento einer Lane. Bewusst KEIN eigenes Pitch-Bend-Timing in der
/// Engine — Midireef spielt externe MIDI-Hardware an, und praktisch jeder
/// Synth hat sein eigenes Portamento-Schaltwerk (CC5 Zeit, CC65 an/aus).
/// `lane.setGlide` sendet diese beiden CCs einmalig auf Kanal/Port der Lane;
/// von da an gleitet JEDE Note, die der Synth selbst legato spielt — echtes
/// Nachbauen der Kurve in der Engine wäre nur eine schlechtere Kopie dessen,
/// was das Zielgerät ohnehin schon kann.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneGlide {
    pub enabled: bool,
    /// CC5-Rohwert (0-127) — wie lange der Synth für den Gleitvorgang braucht.
    pub time_cc: u8,
}

// ── Routing-Hub (externe Controller on-the-fly auf Devices routen) ─────────
// S. docs/ARCHITECTURE.md §4b. Anders als blocks/scenes/songs (bewusst rohes
// JSON, weil die Engine sie nur durchreicht) braucht Routing beim Empfang
// JEDER eingehenden MIDI-Nachricht echte Feld-für-Feld-Logik (Filter,
// Transform) — dafür lohnt sich der getippte Rust-Umweg von Anfang an.

/// Ein physischer MIDI-Eingang (externer Controller), benennbar.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MidiInputSource {
    pub id: Id,
    pub name: String,
    pub port: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_filter: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CcRemapEntry {
    pub from: u8,
    pub to: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteTransform {
    pub device_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_transpose: Option<i32>,
    /// 0..1
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub velocity_scale: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cc_remap: Option<Vec<CcRemapEntry>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteRange {
    pub low: u8,
    pub high: u8,
}

/// Eine Route: leitet gefilterte MIDI-Nachrichten einer Quelle live an ein
/// Device. `message_filter` bleibt rohes JSON (`"all"` ODER eine Liste von
/// Nachrichtenarten) — dieselbe manuelle Auswertung wie schon bei
/// `TrigCondition` in engine.rs, statt ein fragiles String-oder-Array-Enum.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MidiRoute {
    pub id: Id,
    pub name: String,
    pub enabled: bool,
    pub source_id: Id,
    #[serde(default = "all_messages")]
    pub message_filter: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cc_filter: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_range: Option<NoteRange>,
    pub transform: RouteTransform,
}

fn all_messages() -> serde_json::Value {
    serde_json::json!("all")
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RoutingHub {
    #[serde(default)]
    pub sources: Vec<MidiInputSource>,
    #[serde(default)]
    pub routes: Vec<MidiRoute>,
}

/// Ein „Keys link" auf dem Dashboard: leitet die Noten (und Pitch-Bend/
/// Aftertouch/Mod-Wheel) eines physischen MIDI-Eingangs live an ein Ziel-
/// Device weiter — der schnelle Weg, einen angeschlossenen Controller ohne
/// Umstecken auf einen Synth zu spielen und „on the fly" umzuhängen. Mehrere
/// Links dürfen gleichzeitig aktiv sein (ein Controller → mehrere Synths).
/// S. `AppState::forward_key_links` in state.rs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyLink {
    pub id: Id,
    /// Portname des MIDI-Eingangs (toleranter Vergleich, s. `midi::same_port`).
    pub port: String,
    /// Ziel-Device (dessen `midi_out_port`). Leer bei einem Lane-Link (`lane_id`).
    #[serde(default)]
    pub device_id: Id,
    /// Lane-Link: statt Noten an ein Device zu schicken, STEUERT jede gespielte
    /// Note die Transponierung dieser Lane (`Playback::live_transpose`) —
    /// Abstand zur `root_note`. Es gehen dabei keine Noten ans Device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane_id: Option<Id>,
    /// Bezugsnote eines Lane-Links: diese Taste = Transpose 0 (Standard 60).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_note: Option<u8>,
    pub enabled: bool,
    /// Kanal-Remap aufs Zielgerät — `None` = Kanal der Quelle unverändert lassen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<u8>,
    /// Halbton-Transpose auf durchgeleitete Noten; bei einem Lane-Link
    /// verschiebt sie die Bezugsnote (`root_note + transpose` = Transpose 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transpose: Option<i32>,
    /// Lane-Link: „Stay in scale" — Skalenname (`ScaleName`, Grundton = Pitchclass
    /// von `root_note + transpose`). Gesetzt, wandert die Lane um Skalenstufen
    /// statt Halbtöne und bleibt in der Tonleiter. `None`/`chromatic` = Halbtöne.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<String>,
    /// Position auf der Dashboard-Leinwand.
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
}

/// Lane innerhalb eines Devices. Slots/Controls bleiben vorerst als freies JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lane {
    pub id: Id,
    pub name: String,
    pub role: String, // BlockType: melody|beat|cc|programChange|patternShift|chord|arp
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub enabled: bool,
    pub visible: bool,
    pub muted: bool,
    pub solo: bool,
    pub collapsed: bool,
    pub height: f64,
    pub play_mode: String,        // sequential|random|manual
    pub trigger_quantize: String, // immediate|nextBeat|nextBar|nextBlock
    /// MIDI-Kanal dieser Lane (1–16). Der Kanal sitzt ausschließlich an der
    /// Lane — Bausteine sind reiner Inhalt, das Device kennt keinen Kanal mehr.
    /// Sentinel `0` = aus einem Altprojekt geladen, ohne eigenen Kanal;
    /// `migrate_project` füllt ihn beim Laden auf (Baustein-Feld → alter
    /// Device-Kanal → 1).
    #[serde(default)]
    pub channel: u8,
    /// MIDI-EINGANG, von dem aus diese Lane live eingespielt wird (Piano-Rolle
    /// `noteInput`, Live-Aufnahme `record.arm`): nur Noten von genau diesem Port
    /// zählen. `None` = jeder Eingang. Hängt bewusst an der Lane und nicht am
    /// Device — am selben Synth können Lanes von verschiedenen Keyboards
    /// gespielt werden.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub midi_in_port: Option<String>,
    /// Nur für `role == "cc"`: der Ziel-Knob dieser Lane (ein gelerntes
    /// Live-Control aus `Project.controls`, `kind == "knob"`). Die CC-Bausteine
    /// der Lane liefern ausschließlich die BEWEGUNG (0..1) — Port, Kanal und
    /// CC-Nummer kommen aus dem Mapping dieses Knobs. `None` = kein Ziel
    /// gewählt, die Lane spielt stumm. Bewusst hier und nicht am Baustein:
    /// derselbe Baustein soll in mehreren Lanes auf unterschiedliche CCs
    /// laufen können (siehe `resolve_cc_target` in engine.rs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cc_control_id: Option<Id>,
    /// Trigger-Kette: wird ein Slot dieser Lane ausgelöst, wird zusätzlich das
    /// hier hinterlegte `(laneId, slotId)` mit ausgelöst. `None` = keine Kette.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chain_slot: Option<ChainSlot>,
    /// Nur für `role == "cc"`: Id einer Melodie-Lane, deren gespielte Noten
    /// das LFO-Key-Tracking (`rateKeyTrack`) dieser Lane treiben — die
    /// höchste Note jedes Note-Steps setzt laufend `Playback::trigger_note`
    /// (s. `Engine::fire_step`). Alternative zum externen MIDI-Trigger
    /// (`control.setTrigger`), der denselben Wert nur bei einer physisch
    /// gespielten Note setzt. `None` = kein internes Keytrack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keytrack_source_lane_id: Option<Id>,
    /// Zusätzlich zum Keytrack (`keytrack_source_lane_id`): startet/hält die
    /// Quell-Lane diese (Hold/OneShot-)Lane auch aktiv mit, statt nur ihre
    /// Rate zu treiben — wie ein externer MIDI-Trigger, nur ohne MIDI-In.
    /// Unabhängig voneinander schaltbar, weil beides oft getrennt gebraucht
    /// wird (nur Rate folgen vs. auch klingen). `false` = nur Keytrack, wie
    /// bisher.
    #[serde(default)]
    pub keytrack_source_starts: bool,
    /// Swing 0..1 NUR für diese Lane — überschreibt `Project.swing`. `None` =
    /// Projekt-Default gilt (Einstellungen → „lane.setSwing").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swing: Option<f64>,
    /// Humanize: leichte Zufallsstreuung von Timing/Velocity (0..1),
    /// unabhängig voneinander schaltbar (`lane.setHumanize`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub humanize_timing: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub humanize_velocity: Option<f64>,
    /// Pink-Noise-Startzeit (0..1): jeder Step der Lane beginnt ein wenig
    /// vor/nach/auf dem Raster, die Abweichung folgt 1/f-Rauschen (driftet
    /// langsam statt wie weißes Rauschen zu zappeln) — klingt gespielt statt
    /// zufällig. `None` = aus (`lane.setPinkTiming`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pink_timing: Option<f64>,
    /// Note-Echo/Delay — abklingende Wiederholungen jeder gespielten Note
    /// dieser Lane. `None` = aus (`lane.setEcho`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub echo: Option<LaneEcho>,
    /// Glide/Portamento — `None` = nie gesetzt (Synth-Default gilt). Anders
    /// als swing/humanize/echo wirkt das NICHT in der Engine, sondern nur als
    /// gesendete CC5/CC65 (`lane.setGlide`), s. `LaneGlide`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glide: Option<LaneGlide>,
    #[serde(default)]
    pub slots: serde_json::Value,
    #[serde(default)]
    pub controls: serde_json::Value,
}

impl Lane {
    pub fn new(role: &str, name: String) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            role: role.to_string(),
            color: Some(default_role_color(role).to_string()),
            enabled: true,
            visible: true,
            muted: false,
            solo: false,
            collapsed: false,
            height: 64.0,
            play_mode: "sequential".to_string(),
            trigger_quantize: "nextBar".to_string(),
            channel: 1,
            midi_in_port: None,
            cc_control_id: None,
            chain_slot: None,
            keytrack_source_lane_id: None,
            keytrack_source_starts: false,
            swing: None,
            humanize_timing: None,
            humanize_velocity: None,
            pink_timing: None,
            echo: None,
            glide: None,
            slots: serde_json::json!([]),
            controls: serde_json::json!([]),
        }
    }
}

fn default_role_color(role: &str) -> &'static str {
    match role {
        "melody" => "#4fd1c5",
        "beat" => "#f6ad55",
        "cc" => "#63b3ed",
        "programChange" => "#b794f4",
        "patternShift" => "#f687b3",
        "chord" => "#68d391",
        "arp" => "#76e4f7",
        "walker" => "#f6e05e",
        _ => "#9ff0ff",
    }
}

/// Rotierende Default-Farbe für neu angelegte Geräte (`device.create`) — rein
/// zur Wiedererkennung in der dichten Übersicht (Flat-Ansicht), trägt keine
/// eigene Bedeutung wie die rollenbasierten Lane-Farben.
const DEVICE_COLORS: [&str; 8] = [
    "#e06c75", "#61afef", "#98c379", "#d19a66", "#c678dd", "#56b6c2", "#e5c07b", "#be5046",
];

pub fn default_device_color(index: usize) -> &'static str {
    DEVICE_COLORS[index % DEVICE_COLORS.len()]
}

/// Device (Instrument). Die Baustein-Bibliothek liegt seit der Projekt-Umstellung
/// nicht mehr am Device, sondern an `Project.blocks` — ein Baustein ist reiner
/// Inhalt und in jeder Lane jedes Geräts einsetzbar.
fn default_clock_rate() -> f64 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub id: Id,
    pub name: String,
    /// Wiedererkennungsfarbe für die dichte Übersicht (Flat-Ansicht) — rein
    /// visuell, s. `default_device_color`. `None` = aus einem Altprojekt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub midi_out_port: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub midi_in_port: Option<String>,
    /// Nur für die Migration von Altprojekten: früher lag der Default-Kanal am
    /// Device, heute trägt ihn jede Lane selbst. Wird beim Laden aus dem alten
    /// `channel`-Feld gelesen, um Lanes ohne eigenen Kanal einmalig zu füllen
    /// (siehe `migrate_project`), und nie wieder geschrieben.
    #[serde(rename = "channel", default, skip_serializing)]
    pub legacy_channel: Option<u8>,
    pub send_clock: bool,
    /// Tempo der MIDI-Clock, die dieses Gerät bekommt, relativ zum Projekt-BPM:
    /// 1.0 = gleich, 0.5 = halb, 2.0 = doppelt … Erlaubt sind 1/10, 1/8, 1/4,
    /// 1/2 sowie 1…10 (s. `engine::ClockRate`); alles andere wird dort auf den
    /// nächsten erlaubten Wert gerundet. `#[serde(default)]` → Altprojekte = 1×.
    #[serde(default = "default_clock_rate")]
    pub clock_rate: f64,
    /// Schnell-Mute des GANZEN Geräts: alle seine Lanes schweigen (laufen aber
    /// weiter, wie ein einzelnes `Lane.muted`). `#[serde(default)]` → Altprojekte
    /// laden als „nicht gemutet".
    #[serde(default)]
    pub muted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<Id>,
    pub latency_offset_ms: f64,
    /// Nur für die Migration von Altprojekten: früher hielt jedes Device seine
    /// eigene Baustein-Bibliothek. `migrate_project` hebt diese einmalig nach
    /// `Project.blocks` und schreibt sie nie wieder.
    #[serde(rename = "blocks", default, skip_serializing)]
    pub legacy_blocks: serde_json::Value,
    pub lanes: Vec<Lane>,
}

impl Device {
    pub fn new(name: String, midi_out_port: String) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            color: None,
            midi_out_port,
            midi_in_port: None,
            legacy_channel: None,
            send_clock: true,
            clock_rate: 1.0,
            muted: false,
            profile_id: None,
            latency_offset_ms: 0.0,
            legacy_blocks: serde_json::Value::Null,
            lanes: Vec::new(),
        }
    }
}

/// Minimal-Projekt fürs Grundgerüst. Geräte/Lanes/Bausteine folgen inkrementell,
/// bleiben aber als freies JSON erhalten, damit nichts verloren geht.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: Id,
    pub name: String,
    pub bpm: f64,
    pub time_signature: String,
    pub scale: Scale,
    pub swing: f64,

    /// Rohbereiche, die der Server (noch) nicht typisiert verarbeitet, aber persistiert.
    #[serde(default)]
    pub devices: Vec<Device>,
    /// Baustein-Bibliothek des Projekts ("schwebende Tabelle", 9×9-Raster pro Typ).
    /// Ein Baustein ist reiner Inhalt und in jeder Lane jedes Geräts nutzbar; das
    /// Ziel (Kanal/CC) legt die Lane fest. Altprojekte tragen die Bausteine noch
    /// je Device — `migrate_project` hebt sie beim Laden hierher.
    #[serde(default)]
    pub blocks: serde_json::Value,
    #[serde(default)]
    pub device_profiles: serde_json::Value,
    #[serde(default)]
    pub controls: serde_json::Value,
    #[serde(default)]
    pub control_screens: serde_json::Value,
    #[serde(default)]
    pub control_snapshots: serde_json::Value,
    #[serde(default)]
    pub routing: RoutingHub,
    /// Dashboard „Keys links" — schnelle Controller→Synth-Durchleitung.
    #[serde(default)]
    pub key_links: Vec<KeyLink>,
    /// Step-Sequencer („ST"-Ansicht) — s. `stepseq.rs`.
    #[serde(default)]
    pub step_seqs: Vec<crate::stepseq::StepSeq>,

    #[serde(default)]
    pub metronome: MetronomeConfig,

    pub created_at: String,
    pub updated_at: String,
}

impl Project {
    pub fn new(name: &str) -> Self {
        let now = now_iso();
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            bpm: 120.0,
            time_signature: "4/4".to_string(),
            scale: Scale {
                root: "C".to_string(),
                name: "minor".to_string(),
            },
            swing: 0.0,
            devices: Vec::new(),
            blocks: serde_json::json!([]),
            device_profiles: serde_json::json!([]),
            controls: serde_json::json!([]),
            control_screens: serde_json::json!([]),
            control_snapshots: serde_json::json!([]),
            routing: RoutingHub::default(),
            key_links: Vec::new(),
            step_seqs: Vec::new(),
            metronome: MetronomeConfig::default(),
            created_at: now.clone(),
            updated_at: now,
        }
    }
}

/// Woher die Clock kommt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClockSource {
    Internal,
    ExternalMidi,
    Link,
}

/// Laufzeit-Transportzustand (Server-Wahrheit, an UI gepusht).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransportState {
    pub playing: bool,
    pub recording: bool,
    pub bpm: f64,
    pub clock_source: ClockSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_peers: Option<u32>,
    pub bar: u32,
    pub beat: u32,
    pub tick: u32,
    pub ppqn: u32,
}

impl Default for TransportState {
    fn default() -> Self {
        Self {
            playing: false,
            recording: false,
            bpm: 120.0,
            clock_source: ClockSource::Internal,
            link_peers: None,
            bar: 1,
            beat: 1,
            tick: 0,
            ppqn: 24,
        }
    }
}

pub fn now_iso() -> String {
    // Einfacher ISO-Zeitstempel ohne zusätzliche Crate.
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix:{secs}")
}

/// Skaliert einen 0–127-Wert linear in den Bereich `[lo, hi]`. `lo > hi` ist
/// erlaubt (invertierter Regelweg: Knob auf ⇒ Ziel-CC runter).
fn scale_7bit(value: u8, lo: i64, hi: i64) -> u8 {
    let span = hi - lo;
    (lo + (value as i64 * span) / 127).clamp(0, 127) as u8
}

/// Fan-out eines Dashboard-Knobs auf seine `targets` (s. `LiveControl.targets`
/// in `shared/model.ts`): derselbe — bei Endlos-Encodern bereits aufsummierte —
/// 0–127-Wert `value` geht als CC an **mehrere** Ziel-Devices, jedes auf seiner
/// eigenen CC-Nummer (Cutoff ist bei jedem Synth eine andere) und optional in
/// seinen eigenen Wertebereich `min`/`max` skaliert.
///
/// Liefert `(Portname, MIDI-Bytes)` je Ziel. Leere/fehlende Liste ⇒ leerer Vec;
/// der Aufrufer nutzt dann das alte Einzel-`deviceId`-Thru. Fehlt zu einem
/// Ziel das Device, wird es übersprungen (nicht der ganze Fan-out).
pub fn control_target_sends(
    proj: &Project,
    ctrl: &serde_json::Value,
    value: u8,
) -> Vec<(String, Vec<u8>)> {
    let Some(targets) = ctrl.get("targets").and_then(|t| t.as_array()) else {
        return Vec::new();
    };
    // Ziel-Kanal-Default: der Kanal, auf dem der Knob gelernt wurde.
    let default_ch = ctrl
        .get("mapping")
        .and_then(|m| m.get("channel"))
        .and_then(|v| v.as_u64())
        .unwrap_or(1) as u8;

    targets
        .iter()
        .filter_map(|t| {
            let device_id = t.get("deviceId").and_then(|v| v.as_str())?;
            let dev = proj.devices.iter().find(|d| d.id == device_id)?;
            let cc = (t.get("cc").and_then(|v| v.as_u64())? as u8) & 0x7F;
            let ch = t
                .get("channel")
                .and_then(|v| v.as_u64())
                .map(|c| c as u8)
                .unwrap_or(default_ch)
                .clamp(1, 16);
            let lo = t.get("min").and_then(|v| v.as_i64()).unwrap_or(0).clamp(0, 127);
            let hi = t.get("max").and_then(|v| v.as_i64()).unwrap_or(127).clamp(0, 127);
            let scaled = scale_7bit(value, lo, hi);
            Some((dev.midi_out_port.clone(), vec![0xB0 | (ch - 1), cc, scaled]))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_7bit_maps_full_and_inverted_ranges() {
        assert_eq!(scale_7bit(0, 0, 127), 0);
        assert_eq!(scale_7bit(127, 0, 127), 127);
        assert_eq!(scale_7bit(127, 20, 110), 110);
        assert_eq!(scale_7bit(0, 20, 110), 20);
        // Invertierter Regelweg: Knob auf ⇒ Ziel runter.
        assert_eq!(scale_7bit(0, 127, 0), 127);
        assert_eq!(scale_7bit(127, 127, 0), 0);
    }

    #[test]
    fn control_target_sends_fans_out_per_target_cc_and_range() {
        let mut proj = Project::new("t");
        proj.devices = vec![
            Device::new("J-6".into(), "J-6 OUT".into()),
            Device::new("D mini".into(), "D MINI OUT".into()),
        ];
        let (j6, dmini) = (proj.devices[0].id.clone(), proj.devices[1].id.clone());

        let ctrl = serde_json::json!({
            "id": "c1",
            "mapping": { "channel": 3, "kind": "cc", "number": 20 },
            "targets": [
                { "id": "t1", "deviceId": j6, "cc": 74 },
                { "id": "t2", "deviceId": dmini, "cc": 19, "channel": 1, "min": 20, "max": 110 },
                { "id": "t3", "deviceId": "gone", "cc": 1 },
            ],
        });

        let sends = control_target_sends(&proj, &ctrl, 127);
        // Ziel ohne Device fällt raus, nicht der ganze Fan-out.
        assert_eq!(sends.len(), 2);
        // t1: Default-Kanal = Knob-Kanal 3 → Status 0xB2, volle 127.
        assert_eq!(sends[0], ("J-6 OUT".to_string(), vec![0xB2, 74, 127]));
        // t2: eigener Kanal 1 → 0xB0, in 20..110 skaliert.
        assert_eq!(sends[1], ("D MINI OUT".to_string(), vec![0xB0, 19, 110]));
    }

    #[test]
    fn control_target_sends_empty_without_targets() {
        let proj = Project::new("t");
        let ctrl = serde_json::json!({ "id": "c1", "mapping": { "channel": 1, "kind": "cc", "number": 1 } });
        assert!(control_target_sends(&proj, &ctrl, 64).is_empty());
    }

    #[test]
    fn key_link_loads_old_device_links_and_new_lane_links() {
        // Altes Projekt: nur deviceId, weder laneId noch rootNote.
        let old: KeyLink = serde_json::from_value(serde_json::json!({
            "id": "a", "port": "KeyStep", "deviceId": "d1", "enabled": true, "x": 1.0, "y": 2.0
        }))
        .unwrap();
        assert_eq!(old.device_id, "d1");
        assert!(old.lane_id.is_none() && old.root_note.is_none());

        // Lane-Link: deviceId darf fehlen (wird leer), laneId/rootNote kommen mit.
        let lane: KeyLink = serde_json::from_value(serde_json::json!({
            "id": "b", "port": "KeyStep", "laneId": "l1", "rootNote": 48, "enabled": true
        }))
        .unwrap();
        assert!(lane.device_id.is_empty());
        assert_eq!(lane.lane_id.as_deref(), Some("l1"));
        assert_eq!(lane.root_note, Some(48));

        // Und ein Device-Link schreibt die neuen Felder gar nicht erst heraus.
        let out = serde_json::to_value(&old).unwrap();
        assert!(out.get("laneId").is_none() && out.get("rootNote").is_none());
    }
}
