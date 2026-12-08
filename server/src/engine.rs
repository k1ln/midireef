//! Wiedergabe-Engine: kompiliert Lanes/Bausteine des Projekts in schnelle
//! Strukturen und spielt sie im Clock-Loop ab (Melodie + Beat für v1).
//!
//! Timing: 24 PPQN. Ein Step-Boundary löst Note-Ons aus; Note-Offs werden
//! global (nach absolutem Puls) verwaltet.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::midi::{MidiOutManager, MIDI_CLOCK, MIDI_START, MIDI_STOP};
use crate::model::{Device, Lane, Project};
use crate::stepseq::{SeqEvent, StepSeqs};

const PPQN: u32 = 24;
/// Obergrenze der Arp-Wiederholungen pro Melodie-Stelle (wie im Editor).
const MAX_ARP_REPEATS: u32 = 10;
const PULSES_PER_WHOLE: u32 = PPQN * 4; // 96 Pulse pro ganze Note

/// Mindestabstand zwischen zwei gesendeten CC-Werten EINES CC-Bausteins — hart
/// gedeckelt (~50/s), unabhängig von BPM/PPQN/LFO-Rate. Das ist der eigentliche
/// Schutz gegen einen überlasteten MIDI-Kanal bei schnellen (Hz-)LFOs: die
/// Engine wertet zwar jeden Puls aus, sendet aber nur, wenn sich der 7-Bit-Wert
/// geändert hat UND dieses Intervall seit dem letzten Send verstrichen ist.
const MIN_CC_SEND_INTERVAL: Duration = Duration::from_millis(20);

// ── Kompilierte Strukturen ──────────────────────────────────────────────────

struct CNote {
    step: u32,
    /// Fließkomma, damit eine frei gezogene Notenlänge (nicht auf ganze
    /// Steps gerastet) erhalten bleibt — in Pulse umgerechnet über
    /// `note_len_pulses`.
    len_steps: f32,
    note: u8,
    vel: u8,
    m: StepMod,
}

/// EIN Beat-Hit an einem Step (mehrere pro Step möglich — z.B. Kick+Hat
/// gleichzeitig). Ersetzt das frühere reine `(note, vel)`-Tupel, um
/// Choke-Gruppe und Step-Modulation mitzuführen.
#[derive(Clone, Copy)]
struct BeatHit {
    note: u8,
    vel: u8,
    m: StepMod,
    /// `BeatLine.chokeGroup` — Hits derselben Gruppe schneiden sich beim
    /// Auslösen gegenseitig ab (Hihat open/closed), s. `Engine::choke`.
    choke_group: Option<u32>,
}

/// Trig-Condition (`shared/model.ts`s `TrigCondition`): zusätzliches Gate
/// neben `StepMod.probability` — ein Hit braucht BEIDE (falls gesetzt), um zu
/// klingen. `First`/`NotFirst`/`Ratio` zählen an `Playback::loops_done` (wie
/// oft der laufende Block schon durchgelaufen ist).
#[derive(Debug, Clone, Copy)]
enum TrigCondition {
    First,
    NotFirst,
    /// Feuert im a-ten von je b Durchläufen — `(a, b)`, 1-basiert.
    Ratio(u32, u32),
    /// Eigene Bedingungs-Wahrscheinlichkeit — unabhängig von `StepMod.probability`.
    Probability(f32),
}

/// Per-Step-/Per-Note-Modulation (`StepMod` in `shared/model.ts`). Fehlende
/// Felder in der Baustein-JSON parsen als "neutral": immer spielen (keine
/// Wahrscheinlichkeit), kein Ratchet (1×), kein Nudge, keine Bedingung.
#[derive(Clone, Copy, Default)]
struct StepMod {
    /// 0..1 — `None` heißt IMMER (100%), s. `shared/model.ts`s `StepMod.probability`.
    probability: Option<f32>,
    /// Retrigger-Anzahl innerhalb des Steps — 1 = kein Ratchet.
    ratchet: u32,
    /// -1..1, Bruchteil eines Steps früher/später (Nudge).
    micro_timing: f32,
    condition: Option<TrigCondition>,
    /// Steps, um die sich dieser Hit PRO DURCHLAUF (`Playback::loops_done`)
    /// weiterschiebt, modulo der Blocklänge in Steps — 0 = kein Drift, klingt
    /// exakt wie zuvor. Erzeugt einen sich über die Bars verschiebenden
    /// Einzel-Hit (Phasing), aktuell nur vom Arp-Baustein gesetzt
    /// (s. `build_note_sequence`).
    drift_steps: i32,
}

/// Ziel einer CC-*Lane*: (Port, Kanal, CC-Nummer), aufgelöst aus dem
/// verknüpften Dashboard-Knob (`Lane.ccControlId` → `LiveControl.mapping`).
#[derive(Clone)]
struct CcTarget {
    port: String,
    channel: u8,
    cc_number: u8,
    /// Id des Dashboard-Knobs — für das `control.valueChanged`-Echo an die UI,
    /// wenn ein nicht-destruktiver Baustein das Ziel auf die Ruhelage zurücksetzt.
    control_id: String,
    /// Ruhewert des Knobs (dessen `value` beim letzten Rebuild). Dahin kehrt ein
    /// nicht-destruktiver CC-Baustein zurück, sobald er nicht mehr spielt.
    rest_value: u8,
}

/// Ein CC-Ziel, das GERADE von einem CC-Baustein bespielt wird. Pro Puls neu
/// markiert (`seen`); wer nach einem Puls nicht markiert ist, hat aufgehört —
/// und wird, falls nicht destruktiv, auf `rest_value` zurückgestellt.
struct CcDrive {
    control_id: String,
    rest_value: u8,
    destructive: bool,
    /// Slot des zuletzt treibenden Bausteins — beim Zurückstellen wird dessen
    /// `cc_send_state` verworfen, damit ein Neustart wieder frisch gegen den
    /// echten Gerätewert (= Ruhelage) vergleicht statt gegen den alten last_val.
    slot_id: String,
    seen: bool,
}

/// Ein kompilierter CC-Layer (LFO/Envelope/Ramp/Random/Stepped) — einmal beim
/// Rebuild aus dem rohen JSON geparst, damit pro Puls keine JSON-Lookups nötig
/// sind. Werte sind immer 0..1 normiert (wie im Modell), Skalierung auf
/// outMin..outMax passiert erst nach dem Kombinieren aller Layer.
enum CcLayerCompiled {
    Lfo {
        enabled: bool,
        combine: String,
        depth: f64,
        offset: f64,
        waveform: String,
        rate_mode: String,
        /// Zyklen pro Takt im Takt-Sync-Modus (×2 = doppelt so schnell wie der
        /// Takt, ×0.5 = ein Zyklus über zwei Takte). Kommt aus `rateMult`,
        /// ältere Layer ohne dieses Feld bekommen `1 / rateBars`.
        rate_mult: f64,
        rate_hz: f64,
        phase: f64,
        /// Selbst gezeichnete Kontur (Wellenform `custom`): gleichmäßig verteilte
        /// Stützwerte 0..1 über EINEN Zyklus, linear interpoliert, zyklisch
        /// geschlossen (der letzte Wert läuft wieder in den ersten).
        shape: Vec<f64>,
        /// Key-Tracking der Rate: 0 = aus. 1 = die Rate verdoppelt sich pro
        /// Oktave über Note 60 (halbiert pro Oktave darunter). Negativ = kehrt
        /// die Richtung um. Braucht eine auslösende Note (`Playback::trigger_note`).
        rate_key_track: f64,
    },
    Envelope {
        enabled: bool,
        combine: String,
        depth: f64,
        offset: f64,
        points: Vec<(u32, f64)>, // nach step sortiert
    },
    Ramp {
        enabled: bool,
        combine: String,
        depth: f64,
        offset: f64,
        from: f64,
        to: f64,
    },
    Random {
        enabled: bool,
        combine: String,
        depth: f64,
        offset: f64,
        every_steps: u32,
        smooth: bool,
    },
    Stepped {
        enabled: bool,
        combine: String,
        depth: f64,
        offset: f64,
        values: Vec<f64>,
    },
}

impl CcLayerCompiled {
    fn enabled(&self) -> bool {
        match self {
            Self::Lfo { enabled, .. }
            | Self::Envelope { enabled, .. }
            | Self::Ramp { enabled, .. }
            | Self::Random { enabled, .. }
            | Self::Stepped { enabled, .. } => *enabled,
        }
    }
    fn combine(&self) -> &str {
        match self {
            Self::Lfo { combine, .. }
            | Self::Envelope { combine, .. }
            | Self::Ramp { combine, .. }
            | Self::Random { combine, .. }
            | Self::Stepped { combine, .. } => combine,
        }
    }
    fn depth(&self) -> f64 {
        match self {
            Self::Lfo { depth, .. }
            | Self::Envelope { depth, .. }
            | Self::Ramp { depth, .. }
            | Self::Random { depth, .. }
            | Self::Stepped { depth, .. } => *depth,
        }
    }
    fn offset(&self) -> f64 {
        match self {
            Self::Lfo { offset, .. }
            | Self::Envelope { offset, .. }
            | Self::Ramp { offset, .. }
            | Self::Random { offset, .. }
            | Self::Stepped { offset, .. } => *offset,
        }
    }

    /// Roh-Wert 0..1 an der aktuellen Position, VOR depth/offset/combine.
    fn eval(&self, ctx: &CcEvalCtx) -> f64 {
        match self {
            Self::Lfo { waveform, rate_mode, rate_mult, rate_hz, phase, shape, rate_key_track, .. } => {
                // Key-Tracking: eine höhere auslösende Note macht den LFO
                // schneller (eine Oktave = ×2 bei rate_key_track = 1).
                let kt = match (*rate_key_track != 0.0).then_some(()).and(ctx.trigger_note) {
                    Some(n) => 2f64.powf((n as f64 - 60.0) / 12.0 * *rate_key_track),
                    None => 1.0,
                };
                let raw_phase = if rate_mode == "hz" {
                    ctx.elapsed_secs * (rate_hz * kt) + phase
                } else {
                    let bars = ctx.global_pulse as f64 / ctx.ppb.max(1) as f64;
                    // Zyklen = Takte × Multiplikator (×2 = zwei Zyklen pro Takt).
                    bars * rate_mult * kt + phase
                };
                if waveform == "custom" {
                    eval_shape(shape, raw_phase)
                } else {
                    eval_waveform(waveform, raw_phase)
                }
            }
            Self::Envelope { points, .. } => eval_envelope(points, ctx.step_pos),
            Self::Ramp { from, to, .. } => {
                let t = ctx.pos as f64 / ctx.len_pulses.max(1) as f64;
                from + (to - from) * t
            }
            // Bewusst die GLOBALE Step-Position: mit der baustein-lokalen käme
            // bei jedem Loop-Durchlauf exakt dieselbe „Zufalls"-Folge heraus
            // (`hash01` ist zustandslos) — ein Random-Layer, der sich jeden
            // Takt wiederholt, ist kein Random.
            Self::Random { every_steps, smooth, .. } => {
                eval_random(*every_steps, *smooth, ctx.global_step_pos)
            }
            Self::Stepped { values, .. } => values.get(ctx.step_index).copied().unwrap_or(0.0),
        }
    }
}

/// Positions-/Zeitkontext für die Layer-Auswertung an einem Puls.
struct CcEvalCtx {
    step_pos: f64,   // fraktionale Step-Position im Baustein — für Envelope
    step_index: usize, // floor(step_pos), für Stepped
    global_step_pos: f64, // Step-Position seit Transport-Start — für Random
    pos: u32,        // Puls-Position im Baustein
    len_pulses: u32,
    global_pulse: u64,
    ppb: u32, // Pulse pro Takt (für taktsynchronen LFO)
    elapsed_secs: f64, // seit Transport-Start (für Hz-LFO)
    trigger_note: Option<u8>, // auslösende Note — für LFO-Key-Tracking (rateKeyTrack)
}

/// Kombiniert alle enabled Layer von unten nach oben (siehe `CcCombineMode` im
/// Modell) zu einem finalen 0..1-Wert.
///
/// Der UNTERSTE aktive Layer ist immer die Basis, sein `combine` wird ignoriert:
/// mit einem Start-Akku von 0 hätten „multiply"/„min" dort sonst zwangsläufig 0
/// ergeben — ein stummer Baustein, dessen Ursache in der UI nirgends sichtbar
/// ist. Die UI zeigt für diesen Layer deshalb „base" statt eines Modus-Buttons.
fn eval_cc_layers(layers: &[CcLayerCompiled], ctx: &CcEvalCtx) -> f64 {
    let mut acc = 0.0f64;
    let mut is_base = true;
    for layer in layers {
        if !layer.enabled() {
            continue;
        }
        // depth skaliert die Bewegung, offset verschiebt sie danach — in dieser
        // Reihenfolge, damit „halbe Tiefe, um 50% angehoben" auch genau das
        // heißt und offset nicht selbst mitskaliert wird.
        let contrib = (layer.eval(ctx) * layer.depth() + layer.offset()).clamp(0.0, 1.0);
        acc = if is_base {
            contrib
        } else {
            match layer.combine() {
                "multiply" => acc * contrib,
                "max" => acc.max(contrib),
                "min" => acc.min(contrib),
                "replace" => contrib,
                _ => acc + contrib, // "add"
            }
        };
        is_base = false;
    }
    acc.clamp(0.0, 1.0)
}

fn eval_waveform(waveform: &str, raw_phase: f64) -> f64 {
    match waveform {
        "sine" => {
            let p = raw_phase.rem_euclid(1.0);
            0.5 + 0.5 * (p * std::f64::consts::TAU).sin()
        }
        "triangle" => {
            let p = raw_phase.rem_euclid(1.0);
            if p < 0.5 {
                2.0 * p
            } else {
                2.0 * (1.0 - p)
            }
        }
        "sawUp" => raw_phase.rem_euclid(1.0),
        "sawDown" => 1.0 - raw_phase.rem_euclid(1.0),
        "square" => {
            if raw_phase.rem_euclid(1.0) < 0.5 {
                1.0
            } else {
                0.0
            }
        }
        "randomSmooth" => {
            let n = raw_phase.floor();
            let frac = raw_phase - n;
            let a = hash01(n as i64);
            let b = hash01(n as i64 + 1);
            a + (b - a) * frac
        }
        _ => 0.5,
    }
}

/// Gezeichnete LFO-Kontur an `raw_phase` (1.0 = ein voller Zyklus). Linear
/// zwischen den Stützwerten, zyklisch: nach dem letzten Wert geht es wieder in
/// den ersten über, damit die Schleife keinen Sprung macht, den man nicht
/// gezeichnet hat. Leere Kontur = Mitte (wie eine unbekannte Wellenform).
fn eval_shape(shape: &[f64], raw_phase: f64) -> f64 {
    let n = shape.len();
    if n == 0 {
        return 0.5;
    }
    let pos = raw_phase.rem_euclid(1.0) * n as f64;
    let i = (pos.floor() as usize).min(n - 1);
    let frac = pos - i as f64;
    let a = shape[i];
    let b = shape[(i + 1) % n];
    a + (b - a) * frac
}

fn eval_envelope(points: &[(u32, f64)], step_pos: f64) -> f64 {
    let Some(&(first_step, first_val)) = points.first() else {
        return 0.0;
    };
    if step_pos <= first_step as f64 {
        return first_val;
    }
    let &(last_step, last_val) = points.last().unwrap();
    if step_pos >= last_step as f64 {
        return last_val;
    }
    for w in points.windows(2) {
        let (s0, v0) = w[0];
        let (s1, v1) = w[1];
        if step_pos >= s0 as f64 && step_pos <= s1 as f64 {
            let span = (s1 as f64 - s0 as f64).max(0.0001);
            let t = (step_pos - s0 as f64) / span;
            return v0 + (v1 - v0) * t;
        }
    }
    last_val
}

fn eval_random(every_steps: u32, smooth: bool, step_pos: f64) -> f64 {
    let span = every_steps.max(1) as f64;
    let bucket = (step_pos / span).floor();
    if !smooth {
        hash01(bucket as i64)
    } else {
        let frac = step_pos / span - bucket;
        let a = hash01(bucket as i64);
        let b = hash01(bucket as i64 + 1);
        a + (b - a) * frac
    }
}

/// Deterministischer Pseudo-Zufallswert 0..1 aus einem Integer-Seed
/// (splitmix64-artige Mischung) — bewusst zustandslos: derselbe Bucket-Index
/// liefert immer denselben Wert, kein mutable RNG-State pro Baustein nötig.
fn hash01(n: i64) -> f64 {
    let mut x = (n as u64) ^ 0x9E37_79B9_7F4A_7C15;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 33;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 33;
    (x >> 11) as f64 / (1u64 << 53) as f64
}

struct CcAutomation {
    out_min: u8,
    out_max: u8,
    /// Ziel der LANE (nicht des Bausteins). `None`, solange die Lane keinen
    /// Knob verknüpft hat — der Baustein spielt dann stumm (wie ein Control
    /// ohne Mapping).
    target: Option<CcTarget>,
    /// `true` = der zuletzt gesendete Wert bleibt stehen. `false` (Standard) =
    /// das Ziel kehrt am Baustein-Ende zur Ruhelage (`CcTarget::rest_value`)
    /// zurück — die Automation ist damit nicht-destruktiv.
    destructive: bool,
    layers: Vec<CcLayerCompiled>,
}

enum CKind {
    Melody(Vec<CNote>),
    /// pro Step eine Liste aus Hits (mehrere Lines können denselben Step treffen)
    Beat(Vec<Vec<BeatHit>>),
    Cc(CcAutomation),
    /// Akkord: mehrere Noten pro Step. Spielt exakt wie `Melody` — der eigene
    /// Zweig existiert nur, damit der Runtime-Snapshot den Typ korrekt meldet.
    Chord(Vec<CNote>),
    /// Arpeggio: aus dem Notenvorrat vorab erzeugte Einzelnoten. Spielt wie
    /// `Melody` (s. `Chord`).
    Arp(Vec<CNote>),
    /// Walker: mehrere Nodes wandern bar-weise durch einen Käfig (s.
    /// `WalkerRuntime`). `.notes` spielt wie `Arp`, wird aber von
    /// `Engine::advance_walkers` bei jeder Bewegung neu gebacken statt einmal
    /// beim Compile zu erstarren.
    Walker(WalkerRuntime),
}

/// Bewegungsmodus einer Walker-Node — `Sequential` läuft bis zur Wand/zum
/// Nachbarn und kehrt dort um ("Ball"), `Random` würfelt bei jeder fälligen
/// Bewegung neu, welche Richtung versucht wird.
#[derive(Clone, Copy, PartialEq)]
enum WalkerMode {
    Sequential,
    Random,
}

/// Laufender Zustand EINER Walker-Node. Lebt in `WalkerRuntime.nodes`
/// (Engine-eigene, NICHT im Projekt-JSON persistierte Laufzeit-Position —
/// vgl. `Playback`), wird von `Engine::advance_walkers` bar-weise
/// fortgeschrieben und bei jedem Baustein-Rebuild über `block_id` aus dem
/// vorherigen `self.lanes` übernommen (s. `Engine::rebuild`).
#[derive(Clone)]
struct WalkerNodeState {
    id: String,
    current_pitch: i32,
    /// Aktuelle Wanderrichtung: +1 (aufwärts) / -1 (abwärts). Bei `Sequential`
    /// die tatsächlich gültige Erinnerung (nach einem Anprall gespiegelt); bei
    /// `Random` nur der zuletzt versuchte Wert, ohne Bedeutung fürs nächste Mal.
    direction: i8,
    /// Absoluter Takt-Index (`global_pulse / ppb`), ab dem die nächste
    /// Bewegung fällig ist.
    next_move_bar: u64,
    step_semitones: i32,
    interval_bars: u32,
    mode: WalkerMode,
}

/// Statischer Käfig + Playback-Settings eines Walker-Bausteins, plus der
/// aktuell wandernden Nodes und dem daraus gebackenen Playback-Muster.
struct WalkerRuntime {
    border_low: i32,
    border_high: i32,
    /// Stets aufsteigend nach `current_pitch` sortiert — die Reihenfolge IST
    /// die Nachbarschaft für die Kollisionsprüfung.
    nodes: Vec<WalkerNodeState>,
    style: String,
    gate_steps: u32,
    rate_steps: u32,
    velocity: u8,
    total_steps: u32,
    /// Aktuell gebackenes Playback-Muster aus den Node-Tonhöhen — wie `Arp`s
    /// Vorrat, aber neu erzeugt bei jeder tatsächlichen Node-Bewegung statt
    /// einmalig beim Compile.
    notes: Vec<CNote>,
}

struct CBlock {
    slot_id: String,
    /// Id des BAUSTEINS (nicht des Slots) — der Baustein-Detail-Editor kennt
    /// nur diese Id und braucht sie im Runtime-Snapshot, um seinen Playhead
    /// zuzuordnen (derselbe Baustein kann in mehreren Lanes laufen).
    block_id: String,
    pulses_per_step: u32,
    len_pulses: u32,
    /// Pulse pro Takt — nur für CC/LFO-Taktsync relevant (0 bei anderen Kinds egal).
    ppb: u32,
    /// Wie oft dieser Block spielt, bevor die Lane laut `play_mode` weiterrückt:
    /// 1 = einmal (1×), N = N-mal (×N), 0 = endlos (∞, rückt nie weiter).
    max_loops: u32,
    channel: u8,
    kind: CKind,
}

/// Letzter gesendeter Wert + Zeitpunkt eines CC-Bausteins, pro Slot — Grundlage
/// des Sende-Rate-Limits (`MIN_CC_SEND_INTERVAL`).
struct CcSendState {
    last_val: Option<u8>,
    last_sent: Instant,
}

/// Eigenständige „▶ Play" im Baustein-Detail: spielt GENAU einen Baustein
/// einmal oder in Schleife ab — unabhängig vom Transport (läuft auch bei
/// Stillstand) und ohne dass er in einer Lane stecken muss. Bewusst NICHT
/// Teil von `Engine::lanes`/`playback`: es gibt immer höchstens eine aktive
/// Vorschau (das aktuell offene Baustein-Detail), ein neuer Start (oder das
/// Schließen des Editors) löst die alte einfach ab.
struct PreviewPlayback {
    /// Für `refresh_preview` — welchen Baustein neu kompilieren, wenn sich das
    /// Projekt ändert (Live-Edits während einer laufenden Schleife).
    block_id: String,
    port: String,
    cb: CBlock,
    /// Position im Baustein — läuft bei `looping` am Ende auf 0 zurück.
    pos: u32,
    /// Freilaufender Puls-Zähler, NIE zurückgesetzt — Grundlage der
    /// Note-Off-Fälligkeiten, damit eine über eine Schleifengrenze klingende
    /// Note nicht mit der neuen Runde verwechselt wird.
    global_pulse: u64,
    /// Sekunden seit Start — Zeitbasis für Hz-LFOs eines CC-Bausteins.
    elapsed_secs: f64,
    looping: bool,
    /// Fällige Note-Offs dieser Vorschau: (Kanal, Note, fällig bei `global_pulse`).
    /// Eigener, kleiner Puffer statt `Engine::pending` — der ist über
    /// `PendingOff::lane_idx` an echte Lanes gebunden.
    pending: Vec<(u8, u8, u64)>,
    /// Rate-Limit-Zustand für CC-Bausteine, analog `CcSendState`.
    cc_last_val: Option<u8>,
    cc_last_sent: Instant,
}

struct CLane {
    id: String,
    port: String,
    enabled: bool,
    /// "sequential" (Default) rückt beim Blockende zum nächsten Slot vor,
    /// "random" springt zu einem zufälligen, "manual" bleibt stehen (repeat)
    /// bis der Slot per `trigger_slot` (Touch) gewechselt wird.
    play_mode: String,
    /// Wann ein per Touch ausgelöster Slot tatsächlich startet:
    /// "immediate" | "nextBeat" | "nextBar" | "nextBlock" (s. `trigger_slot`).
    trigger_quantize: String,
    /// Trigger-Kette: wird ein Slot DIESER Lane ausgelöst, wird zusätzlich
    /// `(laneId, slotId)` mit ausgelöst (auf dessen eigener Quantisierung) —
    /// z.B. Melodie-Lane zündet einen CC-Effekt mit. `None` = keine Kette.
    chain: Option<(String, String)>,
    /// Index (in `Engine::lanes`) einer Melodie-Lane, deren gespielte Noten
    /// das LFO-Key-Tracking dieser (CC-)Lane treiben (`Lane::keytrack_source_lane_id`,
    /// aufgelöst beim Rebuild). `None` = kein internes Keytrack.
    keytrack_source: Option<usize>,
    /// Zusätzlich zum Keytrack: soll die Quell-Lane diese Lane auch
    /// starten/halten (wie ein externer MIDI-Trigger), statt nur die Rate zu
    /// treiben? S. `Lane::keytrack_source_starts`.
    keytrack_source_starts: bool,
    /// MIDI-Kanal dieser Lane — für `press_roll`, das keinen Block braucht.
    channel: u8,
    /// `Lane.swing` — überschreibt `Engine::project_swing`, `None` = Projekt-Default.
    swing: Option<f64>,
    /// `Lane.humanizeTiming`/`humanizeVelocity` (0..1, `None` = aus).
    humanize_timing: Option<f64>,
    humanize_velocity: Option<f64>,
    /// `Lane.pinkTiming` (0..1, `None` = aus), s. `PinkNoise`.
    pink_timing: Option<f64>,
    /// `Lane.echo` — `None` = aus, s. `EchoConfig`.
    echo: Option<EchoConfig>,
    blocks: Vec<CBlock>,
}

#[derive(Clone, Copy)]
struct Playback {
    slot: usize,
    pos: u32, // Pulse-Position im aktuellen Block
    /// Wie oft der aktuelle Block seit dem letzten Slot-Wechsel durchgelaufen
    /// ist — mit `CBlock::max_loops` verglichen, um zu entscheiden, wann die
    /// Lane weiterrückt (sequential/random).
    loops_done: u32,
    /// Monoton steigender Zähler gefeuerter Note-Steps dieser Lane. Die UI
    /// vergleicht ihn zwischen zwei Snapshots und blitzt bei jedem Zuwachs —
    /// so hängt das Aufleuchten an echten Noten und nicht an Step-Grenzen,
    /// die auch leer sein können.
    hits: u32,
    /// Nur für `play_mode` "hold"/"oneShot": ob die Lane gerade läuft. Solche
    /// Lanes sind stumm (`on_pulse` überspringt sie), bis `press_slot` sie
    /// startet; `release_slot` bzw. das Baustein-Ende (oneShot) stoppt sie.
    /// Bei allen anderen Play-Modes immer `true`.
    running: bool,
    /// Nur "hold": die Kachel wird gerade gehalten — am Baustein-Ende von vorn
    /// loopen statt stoppen. `release_slot` setzt es zurück.
    held: bool,
    /// Per Touch ausgelöst, wartet auf die Quantisierungsgrenze. `None` = nichts
    /// vorgemerkt. Ein erneuter Touch überschreibt (letzter Wunsch gewinnt), ein
    /// Touch auf den bereits wartenden Slot nimmt die Vormerkung zurück.
    queued: Option<usize>,
    /// Note, die diese Lane zuletzt ausgelöst hat (MIDI-Trigger). Treibt das
    /// LFO-Key-Tracking von CC-Bausteinen (`rateKeyTrack`). `None` bei Touch-
    /// oder Sequencer-Auslösung ohne Note.
    trigger_note: Option<u8>,
    /// Live-Transponierung in Halbtönen, gesteuert von einem Lane-Keys-Link
    /// (`KeyLink::lane_id`). Kommt beim Spielen ZUSÄTZLICH zum `transpose` des
    /// Slots obendrauf (s. `fire_step`) und bleibt bis zur nächsten Taste
    /// stehen — auch über Rebuilds/Transport-Neustart (Playback wird per Lane-ID
    /// übernommen).
    live_transpose: i32,
    /// „Stay in scale": statt `live_transpose` wandern die Noten um
    /// `(Stufen, Grundton-Pitchclass, Skalen-Intervalle)` Skalenstufen und
    /// bleiben dadurch in der Tonleiter. `Some` verdrängt `live_transpose`.
    live_scale_shift: Option<(i32, u8, &'static [u8])>,
    /// Beat-Repeat/Stutter (`press_repeat`/`release_repeat`): `Some` friert
    /// `pos` ein und loopt stattdessen ein kurzes Fenster der jüngsten
    /// Vergangenheit, bis losgelassen wird — s. `RepeatState`.
    repeat: Option<RepeatState>,
    /// Scatter/Glitch (`press_scatter`/`release_scatter`): `pos` läuft normal
    /// weiter (Timing/Wrap unangetastet), aber JEDER Step-Trigger liest den
    /// Inhalt eines ZUFÄLLIGEN Steps desselben Blocks statt des eigenen —
    /// "welcher Step" wird neu gewürfelt, "wann" bleibt exakt im Raster.
    scatter: bool,
    /// NUR für Auto-Run-Modes (sequential/loop/random/manual), NICHT
    /// "hold"/"oneShot" (die haben dafür schon `running`): die Lane wurde
    /// eben (wieder) eingeschaltet, während der Transport lief, und ihr
    /// `pos` ist ein Zeitpunkt aus der Vergangenheit (s. `rebuild`) — bis
    /// `queued` an der nächsten Quantisierungsgrenze zündet, überspringt
    /// `on_pulse` sie komplett, statt sie ab dem stehengebliebenen `pos`
    /// weiterlaufen zu lassen. `apply_queued` löscht es beim Zünden.
    pending_realign: bool,
}

/// Aktives Beat-Repeat/Stutter EINER Lane: loopt `[window_start,
/// window_start + window_len)` (in Pulsen, innerhalb des laufenden Blocks)
/// endlos, während `Playback::pos` selbst eingefroren bleibt — beim
/// Loslassen läuft die Lane exakt dort weiter, als wäre keine Zeit vergangen.
#[derive(Clone, Copy)]
struct RepeatState {
    window_start: u32,
    window_len: u32,
    cursor: u32,
}

struct PendingOff {
    port: String,
    ch: u8,
    note: u8,
    at: u64, // absoluter Puls
    /// Index der Lane, die dieses Note-Off erzeugt hat — `release_slot` kann so
    /// gezielt die noch offenen Noten genau dieser Lane sofort abschalten.
    lane_idx: usize,
    /// `BeatHit::choke_group`, falls dieses Note-Off zu einem Choke-fähigen
    /// Hit gehört — s. `Engine::choke`.
    choke_group: Option<u32>,
}

/// Ein NOCH NICHT gesendetes Note-On (Humanize-Timing/Micro-Timing/Ratchet-
/// Retrigger verschieben den Zünd-Zeitpunkt in die Zukunft). Wird wie
/// `PendingOff` in `on_pulse` geflusht, sobald `at` erreicht ist — die
/// meisten Hits (kein Shift) kommen nie hier an, sondern senden sofort.
struct PendingOn {
    port: String,
    ch: u8,
    note: u8,
    vel: u8,
    at: u64,
    off_at: u64,
    lane_idx: usize,
    choke_group: Option<u32>,
}

/// Note-Echo/Delay (`Lane.echo`): jede gespielte Note dieser Lane bekommt
/// zusätzlich `repeats` abklingende Wiederholungen im festen `rate_div`-Raster
/// (Hits pro Viertelnote, wie beim Roll) — anders als `StepMod.ratchet`
/// (fest, INNERHALB eines Steps) ein offener, leiser werdender Nachhall.
#[derive(Clone, Copy)]
struct EchoConfig {
    repeats: u32,
    rate_div: u32,
    /// 0..1 — Velocity-Multiplikator PRO Wiederholung (kumulativ: `decay^n`).
    decay: f32,
}

/// Ein gehaltener Roll (`press_roll`/`release_roll`, LaneControl "roll"):
/// retriggert `note` in festem Puls-Abstand, unabhängig vom Sequencer-
/// Playhead der Lane — für Finger-Drumming-Rolls (Snare-Wirbel o.ä.).
struct ActiveRoll {
    /// `LaneControl.id` — eindeutig, unterscheidet mehrere gleichzeitig
    /// gehaltene Rolls (auch auf derselben Lane, unterschiedliche Noten).
    control_key: String,
    port: String,
    ch: u8,
    note: u8,
    vel: u8,
    rate_pulses: u32,
    next_at: u64,
    /// Für `release_slot`/`stop_lane`-artiges Note-Off-Bookkeeping, falls die
    /// Lane parallel gestoppt wird — Rolls hängen sonst an nichts.
    lane_idx: usize,
}

/// Momentaufnahme der Wiedergabe EINER Lane — die Grundlage des UI-Feedbacks
/// ("welcher Baustein läuft gerade, wie weit ist er durch"). Bewusst schlank
/// und ohne Interpolation: gesendet wird nur im UI-Broadcast-Raster (16tel),
/// die Position zwischen zwei Snapshots rechnet die UI selbst weiter
/// (s. ui/src/app/runtime.ts).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneRuntime {
    pub lane_id: String,
    /// `LaneSlot.id` des laufenden Bausteins (nicht die Block-Id — dieselbe
    /// Kachel-Identität, die die UI in `lane.slots` kennt).
    pub slot_id: String,
    /// Id des laufenden Bausteins — Adresse des Baustein-Detail-Feedbacks.
    pub block_id: String,
    /// Art des laufenden Bausteins ("melody" | "beat" | "cc"), damit das UI
    /// das Feedback beschriften kann, ohne das Projekt nachzuschlagen.
    pub kind: &'static str,
    pub pos: u32,
    pub len_pulses: u32,
    pub step: u32,
    pub steps: u32,
    pub hits: u32,
    /// Nur CC-Bausteine: die CC-Nummer, auf die die Lane sendet. `None` heißt
    /// „kein Ziel-Knob verknüpft" — der Baustein läuft, sendet aber nichts.
    /// Genau das soll der offene CC-Editor zeigen können, statt stumm zu wirken.
    pub cc_number: Option<u8>,
    /// Zuletzt tatsächlich GESENDETER 7-Bit-Wert dieses Slots (nicht der eben
    /// berechnete): was hier steht, ging auch über den Port raus.
    pub cc_value: Option<u8>,
    /// Per Touch vorgemerkter Slot, der noch auf seine Quantisierungsgrenze
    /// wartet (s. `trigger_slot`). Die UI markiert diese Kachel als „scharf",
    /// damit sichtbar ist, dass der Griff angekommen ist — sonst wirkt ein
    /// Touch bis zum nächsten Takt wie verschluckt.
    pub queued_slot_id: Option<String>,
    /// Klingt diese Lane gerade wirklich? Für "hold"/"oneShot" ist sie zwischen
    /// den Auslösungen stumm. Der Eintrag wird trotzdem gesendet, sobald etwas
    /// vorgemerkt ist (`queued_slot_id`) — nur so kann die UI die wartende
    /// Kachel markieren. `false` heißt: nur Vormerkung, noch kein Ton.
    pub running: bool,
}

/// Clock-Tempo eines Geräts relativ zum Projekt-Tempo, als Bruch
/// `num/den` Ticks je Basis-Puls (Basis = 24 PPQN): ½ → 1/2, 3× → 3/1.
/// Bewusst nur die Werte der UI-Auswahl (1/10, 1/8, 1/4, 1/2, 1…10) — ein
/// Bruch statt `f64` hält die Tick-Positionen exakt (kein Aufsummieren von
/// Rundungsfehlern, ein 3×-Tick landet genau auf Puls k statt k±ε).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockRate {
    num: u64,
    den: u64,
}

impl ClockRate {
    pub const ONE: ClockRate = ClockRate { num: 1, den: 1 };

    pub fn from_f64(v: f64) -> Self {
        if !v.is_finite() || v <= 0.0 {
            return Self::ONE;
        }
        if v >= 1.0 {
            Self { num: (v.round() as u64).clamp(1, 10), den: 1 }
        } else {
            // Nächster erlaubter Teiler (Abstand im Verhältnis, nicht linear).
            let d = [2u64, 4, 8, 10]
                .into_iter()
                .min_by(|a, b| {
                    let da = (v * *a as f64).ln().abs();
                    let db = (v * *b as f64).ln().abs();
                    da.partial_cmp(&db).unwrap()
                })
                .unwrap();
            Self { num: 1, den: d }
        }
    }

    pub fn as_f64(self) -> f64 {
        self.num as f64 / self.den as f64
    }
}

/// Ein Clock-Ausgang samt Raster.
struct ClockPort {
    port: String,
    rate: ClockRate,
    /// Index des nächsten Ticks (Tick k liegt bei Position k·den/num Basis-
    /// Pulsen). `None` = noch nicht eingerastet (neuer Port / neue Rate mitten
    /// im Lauf): dann beginnt die Zählung am nächsten Raster-Punkt ab jetzt,
    /// statt eine ganze Strecke Ticks nachzuholen.
    next_tick: Option<u64>,
}

impl ClockPort {
    /// Wie viele Ticks sind bis Position `pos` (Basis-Pulse) fällig?
    fn due_ticks(&mut self, pos: f64) -> u32 {
        let ClockRate { num, den } = self.rate;
        let k = *self
            .next_tick
            .get_or_insert_with(|| (pos.max(0.0) * num as f64 / den as f64 - 1e-9).ceil().max(0.0) as u64);
        // Anzahl Ticks mit k·den/num <= pos, d.h. k <= pos·num/den. Das Epsilon
        // fängt Rundung bei exakt auf dem Raster liegendem `pos` ab.
        let upto = (pos * num as f64 / den as f64 + 1e-9).floor();
        if upto < 0.0 || (upto as u64) < k {
            return 0;
        }
        let n = upto as u64 + 1 - k;
        // Nach einem langen Hänger nicht dutzende Ticks auf einmal schicken.
        let n = n.min(num.max(1) * 4);
        self.next_tick = Some(upto as u64 + 1);
        n as u32
    }
}

pub struct Engine {
    midi: MidiOutManager,
    lanes: Vec<CLane>,
    playback: Vec<Playback>,
    pending: Vec<PendingOff>,
    /// Note-Ons mit Verzögerung (Humanize-Timing, Micro-Timing, Ratchet-
    /// Retrigger) — fällig werden sie wie `pending` in `on_pulse` geflusht,
    /// die meisten Hits (kein Shift) umgehen diese Warteschlange komplett und
    /// senden sofort in `fire_step`.
    pending_on: Vec<PendingOn>,
    /// Pink-Noise-Generator je Lane-Index (`Lane.pinkTiming`), lazy angelegt.
    pink: Vec<PinkNoise>,
    gen_seen: u64,
    /// Ports der Devices mit aktiviertem `sendClock` — Clock/Start/Stop gehen
    /// NUR dorthin, nicht an jeden offenen Ausgang (s. `Device::send_clock`).
    clock_ports: Vec<ClockPort>,
    /// Sekunden seit Transport-Start — Basis für frei laufende (Hz-)LFOs,
    /// unabhängig vom BPM-synchronen Puls-Zähler.
    elapsed_secs: f64,
    /// Letzter gesendeter CC-Wert je Slot (Rate-Limit, s. `MIN_CC_SEND_INTERVAL`).
    cc_send_state: HashMap<String, CcSendState>,
    /// Aktuell von CC-Bausteinen bespielte Ziele, Key = (Port, Kanal, CC-Nr).
    /// Grundlage der nicht-destruktiven Rückstellung: fällt ein Ziel aus der
    /// Menge (Baustein zu Ende / Lane gestoppt), geht es zurück auf `rest_value`.
    cc_driven: HashMap<(String, u8, u8), CcDrive>,
    /// Vom Clock-Thread nach dem Puls abzuholen: (controlId, value) — als
    /// `control.valueChanged` an die UI und zurück in `project.controls`,
    /// damit der Dashboard-Knob sichtbar auf die Ruhelage zurückspringt.
    cc_restores: Vec<(String, u8)>,
    /// Läuft der Transport? Bei Stillstand kommen keine Puls-Grenzen mehr, also
    /// startet ein getriggerter Slot dann sofort — sonst würde ein Touch bei
    /// gestopptem Transport scheinbar ins Leere gehen.
    playing: bool,
    /// Pulse pro Takt aus der Projekt-Taktart — Grenze für "nextBar".
    bar_pulses: u32,
    /// Projekt-Default-Swing (0..1) — Lanes ohne eigenen `Lane.swing`-Override
    /// übernehmen ihn. S. `on_pulse`s Step-Boundary-Berechnung.
    project_swing: f64,
    /// Aktive Rolls (`press_roll`/`release_roll`, LaneControl "roll") — pro
    /// Control-Id höchstens einer, unabhängig vom Sequencer-Playhead der Lane.
    rolls: Vec<ActiveRoll>,
    /// Eigenständige Baustein-Vorschau des Baustein-Details (s. `PreviewPlayback`).
    /// `None` = kein Editor mit aktiver „▶ Play" gerade offen.
    preview: Option<PreviewPlayback>,
    /// Fällige Freigaben für `keytrack_source_starts`: (Puls, Ziel-Lane-Index)
    /// — spiegelt `pending` (Note-Offs), nur für das Gate einer keytrack-
    /// gestarteten Lane statt für einen MIDI-Byte-Ausgang.
    pending_gate_releases: Vec<(u64, usize)>,
    /// Wie viele Noten der Keytrack-Quelle eine Ziel-Lane gerade offen halten
    /// (Akkorde zählen mehrfach) — Key = Index in `lanes`. Geht ein Eintrag
    /// auf 0, wird die Lane freigegeben (s. `on_pulse`).
    keytrack_gate_count: HashMap<usize, u32>,
    /// Step-Sequencer („ST"-Ansicht, s. `stepseq.rs`) — laufen neben den
    /// Lanes, teilen sich nur den MIDI-Ausgang.
    seqs: StepSeqs,
    /// Nächster globaler Puls, den `on_pulse` sehen wird — Anker, auf den ein
    /// mitten im Lauf scharf geschalteter Sequencer einrastet.
    next_global_pulse: u64,
}

impl Engine {
    pub fn new() -> Self {
        Self {
            midi: MidiOutManager::new(),
            lanes: Vec::new(),
            playback: Vec::new(),
            pending: Vec::new(),
            pending_on: Vec::new(),
            pink: Vec::new(),
            gen_seen: u64::MAX,
            clock_ports: Vec::new(),
            elapsed_secs: 0.0,
            cc_send_state: HashMap::new(),
            cc_driven: HashMap::new(),
            cc_restores: Vec::new(),
            playing: false,
            bar_pulses: pulses_per_bar("4/4"),
            project_swing: 0.0,
            rolls: Vec::new(),
            preview: None,
            pending_gate_releases: Vec::new(),
            keytrack_gate_count: HashMap::new(),
            seqs: StepSeqs::new(),
            next_global_pulse: 0,
        }
    }

    /// Sendet alle Clock-Ticks, die bis Position `pos` (in Basis-Pulsen seit
    /// Start, Bruchteile erlaubt) fällig sind. Jeder Port hat sein eigenes
    /// Raster (`ClockRate`): schnelle Geräte bekommen mehrere Ticks je
    /// Basis-Puls, langsame nur jeden n-ten.
    pub fn clock_ticks_until(&mut self, pos: f64) {
        for cp in &mut self.clock_ports {
            let n = cp.due_ticks(pos);
            for _ in 0..n {
                self.midi.send(&cp.port, &[MIDI_CLOCK]);
            }
        }
    }

    pub fn transport_start(&mut self) {
        self.reset();
        self.playing = true;
        self.next_global_pulse = 0;
        self.seqs.transport_start(&mut self.midi);
        for cp in &mut self.clock_ports {
            cp.next_tick = Some(0);
            self.midi.send(&cp.port, &[MIDI_START]);
        }
    }

    pub fn transport_stop(&mut self) {
        self.playing = false;
        self.seqs.transport_stop(&mut self.midi);
        for cp in &self.clock_ports {
            self.midi.send(&cp.port, &[MIDI_STOP]);
        }
        self.midi.all_notes_off();
        self.pending.clear();
        self.pending_on.clear();
        self.rolls.clear();
        // Nicht-destruktive CC-Ziele auf ihre Ruhelage zurückstellen — sonst
        // bliebe das Gerät nach dem Stop dort stehen, wo die Automation zuletzt war.
        self.restore_cc_targets(false);
        // Vormerkungen verwerfen: sie beziehen sich auf eine Zeitachse, die es
        // nach dem Stop nicht mehr gibt. `pending_realign` mit — sonst bliebe
        // eine Lane, die beim Stop gerade auf ihre Grenze wartete, auch nach
        // dem nächsten Start für immer stumm (nichts löscht es sonst, `queued`
        // ist ja schon weg).
        for pb in &mut self.playback {
            pb.queued = None;
            pb.pending_realign = false;
        }
    }

    /// Stellt CC-Ziele auf ihre Ruhelage zurück. `only_idle == true`: nur Ziele,
    /// die im letzten Puls NICHT mehr bespielt wurden (laufende bleiben).
    /// `false`: alle (Transport-Stop). Destruktive Ziele bleiben stehen.
    fn restore_cc_targets(&mut self, only_idle: bool) {
        let keys: Vec<(String, u8, u8)> = self
            .cc_driven
            .iter_mut()
            .filter_map(|(k, d)| {
                if only_idle {
                    if d.seen {
                        d.seen = false;
                        return None;
                    }
                } else {
                    d.seen = false;
                }
                Some(k.clone())
            })
            .collect();
        for key in keys {
            let Some(drive) = self.cc_driven.remove(&key) else { continue };
            if drive.destructive {
                continue;
            }
            // Neustart soll wieder gegen den echten Gerätewert vergleichen.
            self.cc_send_state.remove(&drive.slot_id);
            let (port, ch, cc) = key;
            self.midi
                .send(&port, &[0xB0 | (ch - 1), cc, drive.rest_value]);
            self.cc_restores.push((drive.control_id, drive.rest_value));
        }
    }

    /// Vom Clock-Thread nach jedem Puls / Stop abgeholt: Knopf-Rückstellungen,
    /// die als `control.valueChanged` an die UI und ins Projekt gespiegelt werden.
    pub fn take_cc_restores(&mut self) -> Vec<(String, u8)> {
        std::mem::take(&mut self.cc_restores)
    }

    pub fn panic(&mut self) {
        self.seqs.silence(&mut self.midi);
        self.midi.all_notes_off();
        self.pending.clear();
        self.pending_on.clear();
        self.rolls.clear();
    }

    /// Löst den Baustein hinter `slot_id` in der Lane `lane_id` aus — je nach
    /// `Lane.trigger_quantize` sofort oder erst zur nächsten Grenze.
    ///
    /// Sofort passiert es nur bei "immediate" oder wenn der Transport steht
    /// (dann käme nie eine Grenze). Sonst wird der Slot vorgemerkt und
    /// `apply_queued` schaltet ihn auf dem passenden Puls scharf. Ein zweiter
    /// Touch auf dieselbe wartende Kachel nimmt die Vormerkung zurück — sonst
    /// ließe sich ein Fehlgriff bis zum nächsten Takt nicht mehr korrigieren.
    pub fn trigger_slot(&mut self, lane_id: &str, slot_id: &str, note: Option<u8>) {
        self.trigger_slot_depth(lane_id, slot_id, note, 0);
    }

    /// Wie `trigger_slot`, plus Trigger-Kette (`CLane::chain`). `depth` bricht
    /// eine versehentliche Rückkopplung (A→B→A) nach ein paar Sprüngen ab.
    fn trigger_slot_depth(&mut self, lane_id: &str, slot_id: &str, note: Option<u8>, depth: u8) {
        let Some(idx) = self.lanes.iter().position(|l| l.id == lane_id) else {
            return;
        };
        let Some(block_idx) = self.lanes[idx].blocks.iter().position(|b| b.slot_id == slot_id) else {
            return;
        };
        self.playback[idx].trigger_note = note;
        if self.triggers_now(idx) {
            self.playback[idx].queued = None;
            self.start_slot(idx, block_idx);
        } else if self.playback[idx].queued == Some(block_idx) {
            self.playback[idx].queued = None;
        } else {
            self.playback[idx].queued = Some(block_idx);
        }
        self.fire_chain(idx, note, depth);
    }

    /// Zündet die Trigger-Kette der Lane `idx` (falls gesetzt) mit —
    /// als regulärer `trigger_slot` auf der Ziel-Lane (deren eigene
    /// Quantisierung / Play-Mode gelten).
    fn fire_chain(&mut self, idx: usize, note: Option<u8>, depth: u8) {
        if depth >= 8 {
            return;
        }
        if let Some((cl, cs)) = self.lanes[idx].chain.clone() {
            self.trigger_slot_depth(&cl, &cs, note, depth + 1);
        }
    }

    /// Soll dieser Trigger sofort greifen, statt vorgemerkt zu werden?
    /// Nur "immediate" und stehender Transport (dann käme nie eine Grenze) —
    /// jede andere Quantisierung, "nextBlock" eingeschlossen, wartet auf
    /// `apply_queued`.
    fn triggers_now(&self, idx: usize) -> bool {
        match self.lanes[idx].trigger_quantize.as_str() {
            _ if !self.playing => true,
            "immediate" => true,
            _ => false,
        }
    }

    /// Setzt eine Lane auf einen Slot und startet ihn von vorn.
    fn start_slot(&mut self, idx: usize, block_idx: usize) {
        self.playback[idx].slot = block_idx;
        self.playback[idx].pos = 0;
        self.playback[idx].loops_done = 0;
    }

    /// Schaltet vorgemerkte Slots scharf, deren Grenze auf `global_pulse` fällt.
    /// Läuft VOR dem Abspielen des Pulses, damit der neue Baustein denselben
    /// Puls noch als seinen Step 0 spielt — sonst käme er einen Puls zu spät.
    fn apply_queued(&mut self, global_pulse: u64) {
        for idx in 0..self.lanes.len() {
            let Some(block_idx) = self.playback[idx].queued else {
                continue;
            };
            let hit = match self.lanes[idx].trigger_quantize.as_str() {
                "nextBeat" => global_pulse % PPQN as u64 == 0,
                "nextBar" => global_pulse % self.bar_pulses.max(1) as u64 == 0,
                // "Next block": nicht das Ende IRGENDEINES laufenden Bausteins
                // (das war rein lokal an diese eine Lane gebunden und ignorierte
                // jede andere — genau das war die Meldung: Lanes liefen dadurch
                // nicht synchron). Stattdessen der nächste Vielfache der Länge
                // DES NEUEN Bausteins, gezählt ab dem gemeinsamen Nullpunkt
                // (`global_pulse`, wie `nextBar`/`nextBeat`) — die kleinste
                // Grenze, an der der neue Baustein „ins Raster" der anderen
                // passt, unabhängig davon, was diese Lane vorher spielte oder
                // ob sie überhaupt schon klang (löst nebenbei das alte Problem
                // einer stummen hold/oneShot-Lane, die nie ein Ende meldete).
                "nextBlock" => {
                    let len = self.lanes[idx]
                        .blocks
                        .get(block_idx)
                        .map(|b| b.len_pulses.max(1) as u64)
                        .unwrap_or(1);
                    global_pulse % len == 0
                }
                _ => false,
            };
            if hit {
                self.playback[idx].queued = None;
                self.playback[idx].pending_realign = false;
                self.start_slot(idx, block_idx);
                // "oneShot" ist bis zum Auslösen stumm (`running == false`) —
                // beim Scharfschalten muss die Lane also mitlaufen, sonst
                // überspringt `on_pulse` sie weiterhin und man hört nichts.
                if matches!(self.lanes[idx].play_mode.as_str(), "hold" | "oneShot") {
                    self.playback[idx].running = true;
                    self.playback[idx].held = self.lanes[idx].play_mode == "hold";
                }
            }
        }
    }

    /// Touch-Down auf eine Kachel einer "hold"/"oneShot"-Lane: den Baustein von
    /// vorn starten und die (sonst stumme) Lane laufen lassen. Bei "hold" bleibt
    /// sie laufen, solange `held` gesetzt ist; bei "oneShot" stoppt sie am
    /// Baustein-Ende von selbst (siehe `on_pulse`).
    pub fn press_slot(&mut self, lane_id: &str, slot_id: &str, note: Option<u8>) {
        let Some(idx) = self.lanes.iter().position(|l| l.id == lane_id) else {
            return;
        };
        let Some(block_idx) = self.lanes[idx].blocks.iter().position(|b| b.slot_id == slot_id) else {
            return;
        };
        // Anders als `trigger_slot_depth` KEIN `self.playback[idx].trigger_note
        // = note` hier: Start (dieses Gate) und Keytrack (die auslösende Note)
        // sind zwei unabhängig schaltbare Wirkungen derselben Quelle (externe
        // MIDI-Note ODER Keytrack-Quelle) — s. `Lane::keytrack_source_starts`
        // und `control.setTrigger`s `setsKeytrack`. Wer die Note auch fürs
        // Key-Tracking will, ruft zusätzlich `set_trigger_note` auf.
        // "hold" folgt WIE "oneShot" der Quantisierung der Lane (`triggers_now`
        // deckt "immediate" und den stehenden Transport schon als Sofort-Fall
        // ab) — vorher zündete "hold" IMMER sofort, unabhängig von
        // `Lane.trigger_quantize`: eine zur Bar/zum Beat einrastende Lane
        // startete beim Antippen mitten im Takt und blieb fortan dauerhaft
        // gegen alle anderen (gleich langen!) Lanes verschoben, obwohl die
        // Quantisierung genau das verhindern soll. Wer weiterhin sofortiges
        // Ansprechen für eine "hold"-Lane will (kurzes Antippen, bevor die
        // nächste Grenze kommt), stellt deren Quantisierung auf "immediate" —
        // das bleibt unverändert sofort.
        let hold = self.lanes[idx].play_mode == "hold";
        if self.triggers_now(idx) {
            self.playback[idx].queued = None;
            self.start_slot(idx, block_idx);
            self.playback[idx].running = true;
            self.playback[idx].held = hold;
        } else if self.playback[idx].queued == Some(block_idx) {
            self.playback[idx].queued = None; // zweiter Tipp = Vormerkung zurück
        } else {
            self.playback[idx].queued = Some(block_idx);
        }
        // Auch ein Press (MIDI-Note-On auf eine getaktete Lane) zündet die Kette.
        self.fire_chain(idx, note, 1);
    }

    /// Setzt NUR die auslösende Note fürs LFO-Key-Tracking (`rateKeyTrack`)
    /// einer Lane, ohne sie zu starten/stoppen — Gegenstück zu `press_slot`,
    /// wenn eine Quelle (externe MIDI-Note über `control.setTrigger`s
    /// `setsKeytrack`) NUR die Rate treiben soll, ohne die Lane mit zu
    /// gaten. No-op für eine unbekannte Lane.
    pub fn set_trigger_note(&mut self, lane_id: &str, note: Option<u8>) {
        if let Some(idx) = self.lanes.iter().position(|l| l.id == lane_id) {
            self.playback[idx].trigger_note = note;
        }
    }

    /// Setzt die Live-Transponierung einer Lane (Lane-Keys-Link). Wirkt ab dem
    /// nächsten Step; bereits klingende Noten enden mit ihrer eigenen
    /// Tonhöhe. Auf ±48 geklemmt (wie der Slot-Transpose in der UI). No-op für
    /// eine unbekannte Lane.
    pub fn set_live_transpose(&mut self, lane_id: &str, semitones: i32) {
        if let Some(idx) = self.lanes.iter().position(|l| l.id == lane_id) {
            self.playback[idx].live_transpose = semitones.clamp(-48, 48);
            self.playback[idx].live_scale_shift = None;
        }
    }

    /// Wie `set_live_transpose`, aber um Skalenstufen („Stay in scale") —
    /// die Melodie bleibt in der Tonleiter, nur ihre Lage wandert.
    pub fn set_live_scale_shift(&mut self, lane_id: &str, degrees: i32, root_pc: u8, scale: &'static [u8]) {
        if let Some(idx) = self.lanes.iter().position(|l| l.id == lane_id) {
            self.playback[idx].live_transpose = 0;
            self.playback[idx].live_scale_shift = Some((degrees.clamp(-48, 48), root_pc, scale));
        }
    }

    /// Touch-Up auf eine "hold"-Lane: Baustein stoppen, Lane wieder stumm
    /// schalten und alle noch offenen Noten dieser Lane sofort abschalten
    /// (nicht erst zur regulären Off-Fälligkeit). No-op für andere Lanes.
    pub fn release_slot(&mut self, lane_id: &str) {
        let Some(idx) = self.lanes.iter().position(|l| l.id == lane_id) else {
            return;
        };
        // Loslassen (Touch-Up / Note-Off) wirkt NUR im "hold"-Modus als Gate.
        // In allen Auto-Run-Modi (sequential/oneShot/random/manual) läuft ein
        // ausgelöster Baustein durch — ein Note-Off darf ihn nicht abwürgen.
        // Der MIDI-Trigger-Pfad schickt `ReleaseSlot` unabhängig vom Modus
        // (s. `handle_midi_feedback`), also hier aussieben.
        if self.lanes[idx].play_mode != "hold" {
            return;
        }
        // Finger weg, bevor eine Vormerkung scharf wurde: verwerfen, sonst
        // startete die Lane nach dem Loslassen von allein.
        self.playback[idx].queued = None;
        self.playback[idx].running = false;
        self.playback[idx].held = false;
        self.playback[idx].pos = 0;
        self.playback[idx].loops_done = 0;
        self.flush_lane_note_offs(idx);
    }

    /// Stoppt eine Lane sofort, UNABHÄNGIG vom Play-Mode. Anders als
    /// `release_slot` (nur Touch-Up-Semantik für "hold") wirkt das auf jeden
    /// Play-Mode. Aktuell ungenutzt (war das Ziel von Scene-„stop"-Targets) —
    /// bleibt für den geplanten Wiederaufbau der Scenes stehen.
    #[allow(dead_code)]
    pub fn stop_lane(&mut self, lane_id: &str) {
        let Some(idx) = self.lanes.iter().position(|l| l.id == lane_id) else {
            return;
        };
        self.playback[idx].queued = None;
        self.playback[idx].running = false;
        self.playback[idx].held = false;
        self.playback[idx].pos = 0;
        self.playback[idx].loops_done = 0;
        self.flush_lane_note_offs(idx);
    }

    /// Offene Note-Offs EINER Lane herauslösen und pro Port in einem Packet
    /// rausschicken — wie die Batch-Logik in `on_pulse`. Gemeinsamer Kern von
    /// `release_slot` und `stop_lane`.
    fn flush_lane_note_offs(&mut self, idx: usize) {
        let mut off_batches: std::collections::HashMap<String, Vec<u8>> = std::collections::HashMap::new();
        let mut i = 0;
        while i < self.pending.len() {
            if self.pending[i].lane_idx == idx {
                let off = self.pending.swap_remove(i);
                off_batches
                    .entry(off.port)
                    .or_default()
                    .extend_from_slice(&[0x80 | (off.ch - 1), off.note, 0]);
            } else {
                i += 1;
            }
        }
        for (port, bytes) in off_batches {
            self.midi.send(&port, &bytes);
        }
    }

    /// Touch-Down auf einen Beat-Repeat-Baustein-Control: friert die Lane auf
    /// ein Fenster der letzten `steps` Steps ein und loopt es, bis
    /// `release_repeat` kommt. `steps` ist in Bausteinsteps gemeint (1 = das
    /// jüngste 1/x-tel, wobei x die Auflösung des laufenden Blocks ist), nicht
    /// in absoluten Pulsen — so bleibt "1 Step" unabhängig vom BPM/der
    /// Block-Auflösung immer "das letzte Steppchen". Ein bereits aktives
    /// Repeat auf derselben Lane wird ignoriert (kein Re-Trigger mitten drin).
    pub fn press_repeat(&mut self, lane_id: &str, steps: u32) {
        let Some(idx) = self.lanes.iter().position(|l| l.id == lane_id) else {
            return;
        };
        if self.playback[idx].repeat.is_some() || self.lanes[idx].blocks.is_empty() {
            return;
        }
        let slot = self.playback[idx].slot % self.lanes[idx].blocks.len();
        let block = &self.lanes[idx].blocks[slot];
        let len = block.len_pulses.max(1);
        let window_len = (block.pulses_per_step.max(1) * steps.max(1)).min(len);
        let pos = self.playback[idx].pos;
        // Fenster endet GENAU an `pos` (die zuletzt gespielte Vergangenheit),
        // nicht danach — sonst würde ein noch nicht gespielter Step mitgezogen.
        let window_start = (pos + len - window_len % len) % len;
        self.playback[idx].repeat = Some(RepeatState {
            window_start,
            window_len,
            cursor: window_start,
        });
    }

    /// Touch-Up: Repeat beenden, die Lane läuft ab `Playback::pos` weiter —
    /// der stand während des gesamten Haltens still, es ist also kein
    /// „Nachholen" nötig. No-op ohne aktives Repeat.
    pub fn release_repeat(&mut self, lane_id: &str) {
        if let Some(idx) = self.lanes.iter().position(|l| l.id == lane_id) {
            self.playback[idx].repeat = None;
        }
    }

    /// Touch-Down auf einen "scatter"-LaneControl: ab jetzt liest jeder
    /// Step-Trigger dieser Lane den Inhalt eines ZUFÄLLIGEN Steps desselben
    /// Blocks statt des eigenen — Timing/Wrap bleiben exakt im Raster, nur
    /// der Inhalt glitcht. `release_scatter` schaltet zurück auf normal.
    pub fn press_scatter(&mut self, lane_id: &str) {
        if let Some(idx) = self.lanes.iter().position(|l| l.id == lane_id) {
            self.playback[idx].scatter = true;
        }
    }

    pub fn release_scatter(&mut self, lane_id: &str) {
        if let Some(idx) = self.lanes.iter().position(|l| l.id == lane_id) {
            self.playback[idx].scatter = false;
        }
    }

    /// Touch-Down auf einen "roll"-LaneControl: startet sofort einen Hit und
    /// merkt den Roll aktiv vor — `on_pulse` retriggert ihn danach im festen
    /// `rate_pulses`-Abstand, bis `release_roll`. `control_key` (die
    /// `LaneControl.id`) hält mehrere gleichzeitige Rolls auseinander.
    pub fn press_roll(&mut self, control_key: &str, lane_id: &str, note: u8, vel: u8, rate_pulses: u32, global_pulse: u64) {
        let Some(idx) = self.lanes.iter().position(|l| l.id == lane_id) else {
            return;
        };
        if self.rolls.iter().any(|r| r.control_key == control_key) {
            return; // schon gehalten — kein zweiter Start
        }
        let port = self.lanes[idx].port.clone();
        let ch = self.lanes[idx].channel;
        let rate_pulses = rate_pulses.max(1);
        self.midi.send(&port, &[0x90 | (ch - 1), note, vel]);
        self.schedule_note_off(&port, ch, note, global_pulse + rate_pulses as u64, idx, None);
        self.rolls.push(ActiveRoll {
            control_key: control_key.to_string(),
            port,
            ch,
            note,
            vel,
            rate_pulses,
            next_at: global_pulse + rate_pulses as u64,
            lane_idx: idx,
        });
    }

    /// Touch-Up: den Roll mit dieser `control_key` beenden. No-op, wenn
    /// keiner (mehr) läuft.
    pub fn release_roll(&mut self, control_key: &str) {
        self.rolls.retain(|r| r.control_key != control_key);
    }

    /// Sendet rohe MIDI-Bytes an einen Port (für Live-Controls vom Dashboard).
    /// Liefert `false`, wenn der Ausgang nicht erreichbar war.
    pub fn send_raw(&mut self, port: &str, bytes: &[u8]) -> bool {
        self.midi.send(port, bytes)
    }

    fn reset(&mut self) {
        for p in self.playback.iter_mut() {
            p.slot = 0;
            p.pos = 0;
            p.loops_done = 0;
            // "hold"/"oneShot"-Lanes nach einem Transport-Neustart wieder
            // scharf (stumm bis zum nächsten Touch); für alle anderen egal.
            p.running = false;
            p.held = false;
            p.queued = None;
            p.pending_realign = false;
        }
        self.pending.clear();
        self.pending_gate_releases.clear();
        self.keytrack_gate_count.clear();
        self.elapsed_secs = 0.0;
        // Frischer Transport-Start: laufende Rückstell-Buchführung verwerfen
        // (nichts zu senden — die Bausteine fangen ohnehin von vorn an).
        self.cc_driven.clear();
        self.cc_restores.clear();
    }

    /// Rekompiliert bei geänderter Projekt-Generation.
    pub fn rebuild_if_needed(&mut self, project: &Project, generation: u64) {
        if generation == self.gen_seen {
            return;
        }
        self.gen_seen = generation;
        self.rebuild(project);
    }

    fn rebuild(&mut self, project: &Project) {
        // Taktlänge fürs "nextBar"-Raster — die Taktart kann sich im Projekt
        // ändern, also bei jedem Rebuild mitziehen.
        self.bar_pulses = pulses_per_bar(&project.time_signature);
        self.project_swing = project.swing;
        // Bisherige Playback-Positionen je Lane-ID merken.
        let prev: std::collections::HashMap<String, Playback> = self
            .lanes
            .iter()
            .zip(self.playback.iter())
            .map(|(l, p)| (l.id.clone(), *p))
            .collect();
        // ...UND ob sie bis eben (vor diesem Rebuild) lief — `enabled` ist hier
        // schon die kompilierte Fassung, zieht also `Lane.muted`/`Device.muted`
        // mit ein (s. unten). Grundlage für den Realignment-Fall gleich danach.
        let prev_enabled: std::collections::HashMap<String, bool> =
            self.lanes.iter().map(|l| (l.id.clone(), l.enabled)).collect();
        // Bisherige Walker-Node-Positionen je (Baustein-Id, Node-Id) merken —
        // sonst würde JEDE Projekt-Änderung (auch an einem ganz anderen
        // Baustein, oder am eigenen Gate/Rate/Style) jeden Walker zurück auf
        // seine Start-Tonhöhe zwingen, weil `compile_block` Nodes immer
        // frisch aus `startNote` aufbaut. Nur die LAUFENDEN Felder
        // (Tonhöhe/Richtung/Fälligkeit) werden unten übernommen — Config-
        // Felder (Intervall, Schrittgröße, Modus) kommen bewusst aus dem
        // frischen Compile, damit ein Edit an ihnen sofort wirkt.
        let prev_walker: std::collections::HashMap<(String, String), WalkerNodeState> = self
            .lanes
            .iter()
            .flat_map(|l| l.blocks.iter())
            .filter_map(|b| match &b.kind {
                CKind::Walker(w) => Some((b.block_id.clone(), w)),
                _ => None,
            })
            .flat_map(|(block_id, w)| {
                w.nodes
                    .iter()
                    .map(move |n| ((block_id.clone(), n.id.clone()), n.clone()))
            })
            .collect();

        // Ein Port = eine Clock. Teilen sich zwei Geräte einen Port, gewinnt
        // das erste (eine Leitung kann nur ein Tempo tragen).
        let mut clock_ports: Vec<ClockPort> = Vec::new();
        for dev in &project.devices {
            if dev.send_clock && !clock_ports.iter().any(|c| c.port == dev.midi_out_port) {
                let rate = ClockRate::from_f64(dev.clock_rate);
                // Laufenden Tick-Zähler übernehmen, solange sich die Rate nicht
                // ändert — ein Rebuild mitten im Lauf darf die Clock nicht
                // zurücksetzen. Bei neuer Rate (oder neuem Port) rastet der
                // Zähler beim nächsten Tick neu auf die aktuelle Position ein.
                let next_tick = self
                    .clock_ports
                    .iter()
                    .find(|c| c.port == dev.midi_out_port && c.rate == rate)
                    .and_then(|c| c.next_tick);
                clock_ports.push(ClockPort { port: dev.midi_out_port.clone(), rate, next_tick });
            }
        }
        self.clock_ports = clock_ports;

        let mut lanes = Vec::new();
        // Roh-Ids parallel zu `lanes` gesammelt — die Ziel-Lane eines
        // Keytrack-Bezugs kann im flachen Index vor ODER nach der Quelle
        // liegen, also erst nach dem Aufbau aller Lanes zu Indizes auflösen.
        let mut keytrack_source_ids: Vec<Option<String>> = Vec::new();
        // Bausteine liegen projektweit (nicht mehr je Device) — einmal referenzieren.
        let blocks_json = &project.blocks;
        for dev in &project.devices {
            let dev_muted = dev.muted;
            for lane in &dev.lanes {
                let port = if dev.midi_out_port.is_empty() {
                    String::new()
                } else {
                    dev.midi_out_port.clone()
                };
                let lane_channel = lane.channel.clamp(1, 16);
                // CC-Ziel hängt an der Lane, nicht am Baustein — einmal pro
                // Lane auflösen und an alle ihre CC-Bausteine durchreichen.
                let cc_target =
                    resolve_cc_target(&lane.cc_control_id, dev, lane_channel, &project.controls);
                let blocks = compile_slots(&lane.slots, blocks_json, lane_channel, cc_target);
                let chain = lane
                    .chain_slot
                    .as_ref()
                    .map(|c| (c.lane_id.clone(), c.slot_id.clone()));
                keytrack_source_ids.push(lane.keytrack_source_lane_id.clone());
                lanes.push(CLane {
                    id: lane.id.clone(),
                    port,
                    enabled: lane.enabled && !lane.muted && !dev_muted,
                    play_mode: lane.play_mode.clone(),
                    trigger_quantize: lane.trigger_quantize.clone(),
                    chain,
                    keytrack_source: None, // unten aufgelöst
                    keytrack_source_starts: lane.keytrack_source_starts,
                    channel: lane_channel,
                    swing: lane.swing,
                    humanize_timing: lane.humanize_timing,
                    humanize_velocity: lane.humanize_velocity,
                    pink_timing: lane.pink_timing,
                    echo: lane.echo.as_ref().map(|e| EchoConfig {
                        repeats: e.repeats.max(1),
                        rate_div: e.rate_div.max(1),
                        decay: e.decay.clamp(0.0, 1.0) as f32,
                    }),
                    blocks,
                });
            }
        }
        // Ids → Indizes auflösen. Eine gelöschte/unbekannte Quelle verwirft
        // sich selbst (bleibt `None`) statt auf die falsche Lane zu zeigen.
        let resolved: Vec<Option<usize>> = {
            let idx_by_id: HashMap<&str, usize> =
                lanes.iter().enumerate().map(|(i, l)| (l.id.as_str(), i)).collect();
            keytrack_source_ids
                .iter()
                .map(|source_id| source_id.as_deref().and_then(|id| idx_by_id.get(id).copied()))
                .collect()
        };
        for (i, source_idx) in resolved.into_iter().enumerate() {
            lanes[i].keytrack_source = source_idx;
        }

        self.playback = lanes
            .iter()
            .map(|l| {
                let mut pb = prev
                    .get(&l.id)
                    .copied()
                    .unwrap_or(Playback {
                        slot: 0,
                        pos: 0,
                        hits: 0,
                        loops_done: 0,
                        running: false,
                        held: false,
                        queued: None,
                        trigger_note: None,
                        live_transpose: 0,
                        live_scale_shift: None,
                        repeat: None,
                        scatter: false,
                        pending_realign: false,
                    });
                if l.blocks.is_empty() {
                    pb.slot = 0;
                    pb.pos = 0;
                } else {
                    pb.slot %= l.blocks.len();
                    if pb.pos >= l.blocks[pb.slot].len_pulses {
                        pb.pos = 0;
                    }
                }
                // Ein laufendes Beat-Repeat bezieht sich auf Pulse-Offsets DES
                // ALTEN Blocks — nach einem Rebuild (Baustein editiert, Länge
                // geändert) könnten die ungültig sein. Sicherer Reset statt
                // stiller Fehlbedienung; wer noch hält, tippt einfach neu an.
                pb.repeat = None;

                // Lane (wieder) eingeschaltet (an/aus, stumm/laut, Geräte-Mute),
                // während der Transport läuft: `on_pulse` überspringt eine
                // ausgeschaltete Lane komplett — ihr `pos` blieb die ganze Zeit
                // stehen. Ohne Korrektur setzte sie GENAU DORT wieder ein: ein
                // Zeitpunkt aus der Vergangenheit, dauerhaft verschoben gegen
                // jede Lane, die durchgelaufen ist — auch wenn beide Bausteine
                // exakt gleich lang sind (das war die eigentliche Meldung: „die
                // Blocks sind trotz gleicher Länge nicht ausgerichtet"). Wie ein
                // frischer Trigger auf denselben Slot behandeln: sofort bei
                // "immediate", sonst zur nächsten Quantisierungs-Grenze
                // vorgemerkt — dieselbe Regel wie `trigger_slot`/`press_slot`.
                // NUR für Auto-Run-Modes: eine "hold"/"oneShot"-Lane soll durchs
                // bloße Einschalten nicht von selbst lostönen, das bleibt an
                // `press_slot` hängen.
                let gated = matches!(l.play_mode.as_str(), "hold" | "oneShot");
                let was_enabled = prev_enabled.get(&l.id).copied().unwrap_or(l.enabled);
                if self.playing && l.enabled && !was_enabled && !gated && !l.blocks.is_empty() {
                    // "nextBeat"/"nextBar"/"nextBlock" kennt `apply_queued` —
                    // alles Übrige (nur noch "immediate") sofort auflösen.
                    if matches!(l.trigger_quantize.as_str(), "nextBeat" | "nextBar" | "nextBlock") {
                        pb.queued = Some(pb.slot);
                        pb.pending_realign = true;
                    } else {
                        pb.pos = 0;
                        pb.loops_done = 0;
                        pb.queued = None;
                    }
                }
                pb
            })
            .collect();

        // Stale CC-Sende-State (gelöschte/verschobene Slots) verwerfen, damit
        // die Map nicht unbegrenzt wächst.
        let active_slot_ids: std::collections::HashSet<&str> = lanes
            .iter()
            .flat_map(|l| l.blocks.iter().map(|b| b.slot_id.as_str()))
            .collect();
        self.cc_send_state.retain(|k, _| active_slot_ids.contains(k.as_str()));

        // Übernommene Walker-Positionen einsetzen (s. `prev_walker` oben) —
        // erst NACH dem kompletten Lane-Aufbau, damit alle `block_id`s feststehen.
        for lane in lanes.iter_mut() {
            for block in lane.blocks.iter_mut() {
                let CKind::Walker(w) = &mut block.kind else { continue };
                let mut changed = false;
                for node in w.nodes.iter_mut() {
                    if let Some(prev) = prev_walker.get(&(block.block_id.clone(), node.id.clone())) {
                        node.current_pitch = prev.current_pitch.clamp(w.border_low, w.border_high);
                        node.direction = prev.direction;
                        node.next_move_bar = prev.next_move_bar;
                        changed = true;
                    }
                }
                if changed {
                    // Nachbarschaft könnte sich durch übernommene Positionen
                    // verschoben haben (z.B. neue Node dazwischen eingefügt)
                    // — Sortier-Invariante wiederherstellen, dann neu backen.
                    w.nodes.sort_by_key(|n| n.current_pitch);
                    let pool: Vec<u8> = w.nodes.iter().map(|n| n.current_pitch as u8).collect();
                    w.notes = build_note_sequence(
                        &pool, &w.style, w.rate_steps, w.gate_steps, w.velocity, w.total_steps, None, 0,
                    );
                }
            }
        }

        self.lanes = lanes;
    }

    /// Ein Puls Vorlauf: fällige Note-Offs senden, dann pro Lane Steps auslösen.
    /// `dt_secs` = Dauer dieses Pulses in Sekunden (aus dem aktuellen BPM) —
    /// treibt `elapsed_secs`, die Zeitbasis frei laufender (Hz-)LFOs.
    pub fn on_pulse(&mut self, global_pulse: u64, dt_secs: f64) {
        self.elapsed_secs += dt_secs;
        self.next_global_pulse = global_pulse + 1;
        self.seqs.on_global_pulse(&mut self.midi, global_pulse);
        self.advance_walkers(global_pulse);

        // Fällige Note-Offs: pro Ziel-Port zu EINEM Puffer zusammenfassen und in
        // einem einzigen `send()` (= ein CoreMIDI-Packet) rausschicken, statt pro
        // Note einen eigenen IPC-Call — sonst driften gleichzeitige Note-Offs
        // durch OS-Scheduling-Jitter zwischen den einzelnen Calls auseinander.
        let mut off_batches: std::collections::HashMap<String, Vec<u8>> = std::collections::HashMap::new();
        let mut i = 0;
        while i < self.pending.len() {
            if self.pending[i].at <= global_pulse {
                let off = self.pending.swap_remove(i);
                off_batches
                    .entry(off.port)
                    .or_default()
                    .extend_from_slice(&[0x80 | (off.ch - 1), off.note, 0]);
            } else {
                i += 1;
            }
        }
        for (port, bytes) in off_batches {
            self.midi.send(&port, &bytes);
        }

        // Fällige VERSCHOBENE Note-Ons (Humanize-Timing/Nudge/Ratchet, s.
        // `PendingOn`) — spiegelt die Note-Off-Batch oben, plant aber
        // zusätzlich das passende Note-Off nach und choked ggf. die Gruppe.
        let mut on_batches: std::collections::HashMap<String, Vec<u8>> = std::collections::HashMap::new();
        let mut i = 0;
        while i < self.pending_on.len() {
            if self.pending_on[i].at <= global_pulse {
                let on = self.pending_on.swap_remove(i);
                on_batches
                    .entry(on.port.clone())
                    .or_default()
                    .extend_from_slice(&[0x90 | (on.ch - 1), on.note, on.vel]);
                self.schedule_note_off(&on.port, on.ch, on.note, on.off_at, on.lane_idx, on.choke_group);
                if let Some(g) = on.choke_group {
                    self.choke(&on.port, on.ch, g, on.note);
                }
            } else {
                i += 1;
            }
        }
        for (port, bytes) in on_batches {
            self.midi.send(&port, &bytes);
        }

        // Fällige Roll-Retrigger (`press_roll`/`release_roll`) — unabhängig
        // vom Sequencer-Playhead, läuft nur solange die Taste gehalten wird.
        // Fällige Rolls einsammeln (mit NEUEM `next_at`/Off-Fälligkeit) und
        // dabei gleich weiterrücken — `schedule_note_off` braucht `&mut self`
        // und muss deshalb NACH dieser Schleife laufen, nicht während der
        // Leihe von `self.rolls`.
        let mut due_rolls: Vec<(String, u8, u8, u8, u64, usize)> = Vec::new();
        for roll in self.rolls.iter_mut() {
            if roll.next_at <= global_pulse {
                // Off-Fälligkeit = NÄCHSTER Retrigger-Punkt, nicht der aktuelle
                // — sonst bekäme die Note eine Länge von 0.
                let off_at = roll.next_at + roll.rate_pulses as u64;
                due_rolls.push((roll.port.clone(), roll.ch, roll.note, roll.vel, off_at, roll.lane_idx));
                roll.next_at = off_at;
            }
        }
        let mut roll_batches: std::collections::HashMap<String, Vec<u8>> = std::collections::HashMap::new();
        for (port, ch, note, vel, ..) in &due_rolls {
            roll_batches.entry(port.clone()).or_default().extend_from_slice(&[0x90 | (ch - 1), *note, *vel]);
        }
        for (port, bytes) in roll_batches {
            self.midi.send(&port, &bytes);
        }
        for (port, ch, note, _vel, off_at, lane_idx) in due_rolls {
            self.schedule_note_off(&port, ch, note, off_at, lane_idx, None);
        }

        // Fällige Keytrack-Gate-Freigaben (`keytrack_source_starts`): sobald
        // die letzte noch offene Note der Quelle ihr Ende erreicht, die
        // Ziel-Lane freigeben — wie ein Note-Off bei einem externen
        // MIDI-Trigger. Spiegelt die Note-Off-Batch oben, nur fürs Gate statt
        // für MIDI-Bytes.
        let mut i = 0;
        while i < self.pending_gate_releases.len() {
            if self.pending_gate_releases[i].0 <= global_pulse {
                let (_, target_idx) = self.pending_gate_releases.swap_remove(i);
                let count = self.keytrack_gate_count.entry(target_idx).or_insert(0);
                *count = count.saturating_sub(1);
                if *count == 0 {
                    if let Some(target_lane_id) = self.lanes.get(target_idx).map(|l| l.id.clone()) {
                        self.release_slot(&target_lane_id);
                    }
                }
            } else {
                i += 1;
            }
        }

        // Vorgemerkte Trigger, deren Grenze genau jetzt liegt, scharfschalten.
        self.apply_queued(global_pulse);

        for idx in 0..self.lanes.len() {
            if !self.lanes[idx].enabled || self.lanes[idx].blocks.is_empty() {
                continue;
            }
            // "hold"/"oneShot"-Lanes sind stumm, bis `press_slot` sie startet.
            // Eine grad wieder eingeschaltete Auto-Run-Lane wartet ebenso
            // still auf `apply_queued` (s. `Playback::pending_realign`) statt
            // ab ihrem stehengebliebenen `pos` weiterzulaufen.
            let gated = matches!(self.lanes[idx].play_mode.as_str(), "hold" | "oneShot");
            if (gated && !self.playback[idx].running) || self.playback[idx].pending_realign {
                continue;
            }
            let (slot, pos) = {
                let pb = self.playback[idx];
                (pb.slot % self.lanes[idx].blocks.len(), pb.pos)
            };

            // Beat-Repeat aktiv: `pos` bleibt eingefroren (s. `press_repeat`),
            // stattdessen an `cursor` feuern und NUR innerhalb des Fensters
            // weiterrücken — die normale Fortschaltung unten wird übersprungen.
            if let Some(rep) = self.playback[idx].repeat {
                let pps = self.lanes[idx].blocks[slot].pulses_per_step.max(1);
                if rep.cursor % pps == 0 {
                    let step = rep.cursor / pps;
                    self.fire_step(idx, slot, step, global_pulse);
                }
                self.eval_cc_pulse(idx, slot, rep.cursor, global_pulse);
                let mut cursor = rep.cursor + 1;
                if cursor >= rep.window_start + rep.window_len {
                    cursor = rep.window_start;
                }
                self.playback[idx].repeat = Some(RepeatState { cursor, ..rep });
                continue;
            }

            // Step-Boundary? Ungerade Steps ggf. um `swing_pulses` verzögert —
            // Block-Länge/Wrap bleiben unswinged (der Vergleich unten prüft nur,
            // WANN innerhalb des eigenen Step-Fensters gezündet wird), bei
            // Swing 0 identisch zum alten `pos % pps == 0`.
            let pps = self.lanes[idx].blocks[slot].pulses_per_step.max(1);
            let step = pos / pps;
            let in_step = pos % pps;
            let swing = self.lanes[idx].swing.unwrap_or(self.project_swing).clamp(0.0, 1.0);
            let swing_pulses = ((swing * pps as f64 * 0.5).round() as u32).min(pps.saturating_sub(1));
            let trigger_at = if step % 2 == 1 { swing_pulses } else { 0 };
            if in_step == trigger_at {
                // Scatter/Glitch: welcher STEP feuert wird neu gewürfelt, WANN
                // er feuert bleibt exakt im (ggf. geswingten) Raster.
                let fire_step_idx = if self.playback[idx].scatter {
                    let len = self.lanes[idx].blocks[slot].len_pulses.max(1);
                    let total_steps = (len / pps).max(1);
                    let seed = global_pulse
                        .wrapping_mul(0xD1B54A32D192ED03)
                        .wrapping_add(idx as u64);
                    (pseudo_rand(seed) * total_steps as f64) as u32 % total_steps
                } else {
                    step
                };
                self.fire_step(idx, slot, fire_step_idx, global_pulse);
            }

            // CC/LFO: anders als Note-Steps kontinuierlich JEDEN Puls auswerten
            // (nicht nur an Step-Grenzen) — Rate-Limit passiert innerhalb.
            self.eval_cc_pulse(idx, slot, pos, global_pulse);

            // Position fortschreiben, ggf. Block/Slot wechseln.
            let len = self.lanes[idx].blocks[slot].len_pulses.max(1);
            let mut next = pos + 1;
            let mut next_slot = slot;
            if next >= len {
                next = 0;
                // Getakte Lanes: nicht weiterrücken, sondern
                //   oneShot → nach EINEM Durchlauf stoppen (Lane wieder stumm).
                //   hold    → von vorn loopen, solange die Kachel gehalten wird;
                //             das `release_slot` beendet es.
                if gated {
                    if self.lanes[idx].play_mode == "oneShot" {
                        self.playback[idx].running = false;
                    }
                    self.playback[idx].slot = slot;
                    self.playback[idx].pos = 0;
                    continue;
                }
                // Block ist einmal durch. Ob die Lane weiterrückt, entscheiden
                // Play-Mode UND die Loop-Anzahl des Slots:
                //   manual        → bleibt immer stehen (wiederholt current).
                //   max_loops == 0 → ∞, dieser Block loopt endlos, kein Wechsel.
                //   sonst          → nach max_loops Durchläufen weiterrücken;
                //                    "sequential" zum nächsten, "random" zufällig.
                // Eine Vormerkung (jede Quantisierung inkl. "nextBlock") wird
                // NICHT hier aufgelöst — das übernimmt `apply_queued` an ihrer
                // jeweiligen Grenze; diese Fortschaltung läuft unabhängig davon
                // einfach normal weiter, bis es soweit ist.
                let n_blocks = self.lanes[idx].blocks.len();
                let max_loops = self.lanes[idx].blocks[slot].max_loops;
                if self.lanes[idx].play_mode != "manual" && max_loops != 0 {
                    self.playback[idx].loops_done += 1;
                    if self.playback[idx].loops_done >= max_loops {
                        self.playback[idx].loops_done = 0;
                        next_slot = if self.lanes[idx].play_mode == "random" && n_blocks > 1 {
                            // Echt zufällig — darf auch wieder denselben Slot treffen,
                            // statt ihn zwanghaft auszuschließen.
                            let h = global_pulse.wrapping_mul(2654435761).wrapping_add(idx as u64);
                            (h % n_blocks as u64) as usize
                        } else {
                            (slot + 1) % n_blocks
                        };
                    }
                }
            }
            if next_slot != slot {
                self.playback[idx].loops_done = 0;
            }
            self.playback[idx].slot = next_slot;
            self.playback[idx].pos = next;
        }

        // Ziele, die diesen Puls NICHT mehr bespielt wurden (Baustein zu Ende,
        // Lane gestoppt/gewechselt), auf ihre Ruhelage zurückstellen — sofern
        // nicht destruktiv.
        self.restore_cc_targets(true);
    }

    /// Rückt alle Walker-Bausteine bar-weise vor. Für jede Node, deren
    /// `next_move_bar` erreicht ist, wird EIN Bewegungsversuch unternommen:
    /// Anprall an der Nachbar-Node (oder Käfig-Wand) kehrt die Richtung
    /// sofort um ("Ball") und versucht die Bewegung auf der neuen Seite
    /// erneut; bleibt die Node dabei eingeklemmt, passiert diesen Zyklus
    /// nichts (Richtung bleibt umgekehrt, nächster Versuch beim nächsten
    /// fälligen Intervall). Bewegte sich mindestens eine Node, wird das
    /// Playback-Muster des Bausteins aus den neuen Tonhöhen neu gebacken.
    ///
    /// Arbeitet direkt gegen `self.lanes` — kein Full-Project-`rebuild()`
    /// nötig, weil sich hier nur Node-Positionen ändern, nie die statische
    /// Konfiguration (Käfig, Stil, Gate/Rate), die weiterhin nur über einen
    /// Projekt-Edit + `rebuild()` verändert wird.
    fn advance_walkers(&mut self, global_pulse: u64) {
        for lane in self.lanes.iter_mut() {
            for block in lane.blocks.iter_mut() {
                let CKind::Walker(w) = &mut block.kind else { continue };
                let bar = global_pulse / block.ppb.max(1) as u64;
                let mut moved = false;
                let n = w.nodes.len();
                for i in 0..n {
                    if bar < w.nodes[i].next_move_bar {
                        continue;
                    }
                    let low = if i == 0 { w.border_low } else { w.nodes[i - 1].current_pitch };
                    let high = if i + 1 < n { w.nodes[i + 1].current_pitch } else { w.border_high };
                    let interval = w.nodes[i].interval_bars.max(1) as u64;
                    let step_size = w.nodes[i].step_semitones.max(1);

                    let mut dir = match w.nodes[i].mode {
                        WalkerMode::Sequential => w.nodes[i].direction,
                        WalkerMode::Random => {
                            // Aus (Puls, Node-Index) abgeleitet statt aus
                            // einem Thread-RNG — deterministisch, wie
                            // `build_note_sequence`s "random"-Order.
                            let h = pseudo_rand(
                                global_pulse
                                    .wrapping_mul(2654435761)
                                    .wrapping_add(i as u64),
                            );
                            if h < 0.5 { -1 } else { 1 }
                        }
                    };
                    let mut target = w.nodes[i].current_pitch + dir as i32 * step_size;
                    let mut blocked = if dir > 0 { target >= high } else { target <= low };
                    if blocked {
                        // Anprall: Richtung umkehren und auf der anderen
                        // Seite erneut versuchen (Ball an der Wand).
                        dir = -dir;
                        target = w.nodes[i].current_pitch + dir as i32 * step_size;
                        blocked = if dir > 0 { target >= high } else { target <= low };
                    }
                    w.nodes[i].direction = dir;
                    if !blocked {
                        w.nodes[i].current_pitch = target;
                        moved = true;
                    }
                    w.nodes[i].next_move_bar = bar + interval;
                }
                if moved {
                    let pool: Vec<u8> = w.nodes.iter().map(|n| n.current_pitch as u8).collect();
                    w.notes = build_note_sequence(
                        &pool, &w.style, w.rate_steps, w.gate_steps, w.velocity, w.total_steps, None, 0,
                    );
                }
            }
        }
    }

    fn fire_step(&mut self, lane_idx: usize, slot: usize, step: u32, global_pulse: u64) {
        struct Hit {
            note: u8,
            vel: u8,
            len_pulses: u64,
            m: StepMod,
            choke_group: Option<u32>,
        }

        let lane = &self.lanes[lane_idx];
        let port = lane.port.clone();
        let block = &lane.blocks[slot];
        let ch = block.channel;
        let pps = block.pulses_per_step.max(1) as u64;
        let humanize_timing = lane.humanize_timing.unwrap_or(0.0).clamp(0.0, 1.0);
        let humanize_velocity = lane.humanize_velocity.unwrap_or(0.0).clamp(0.0, 1.0);
        let pink_amount = lane.pink_timing.unwrap_or(0.0).clamp(0.0, 1.0);
        let echo = lane.echo;
        // Wie oft der laufende Block seit dem letzten Slot-Wechsel schon
        // durchgelaufen ist — Basis für First/NotFirst/Ratio UND für
        // `StepMod.drift_steps` (Arp-Note wandert pro Loop weiter).
        let loops_done = self.playback[lane_idx].loops_done;
        // Live-Transponierung (Lane-Keys-Link) obendrauf auf den Slot-Transpose,
        // der schon beim Kompilieren in `note` steckt. Gilt für alle Hit-Arten;
        // Note-Offs/Echo/Ratchet nehmen `Hit::note` und sind damit konsistent.
        let live = self.playback[lane_idx].live_transpose;
        let live_scale = self.playback[lane_idx].live_scale_shift;
        let shift = |n: u8| match live_scale {
            Some((deg, root_pc, scale)) => crate::scale::shift_degrees(n, deg, root_pc, scale),
            None => (n as i32 + live).clamp(0, 127) as u8,
        };

        // Step-Inhalt einsammeln, dann senden (Borrow-Konflikt vermeiden).
        let mut raw: Vec<Hit> = Vec::new();
        let is_notey =
            matches!(block.kind, CKind::Melody(_) | CKind::Chord(_) | CKind::Arp(_) | CKind::Walker(_));
        match &block.kind {
            CKind::Melody(notes) | CKind::Chord(notes) | CKind::Arp(notes) => {
                let total_steps = (block.len_pulses / block.pulses_per_step.max(1)).max(1);
                for n in notes {
                    let eff_step = drifted_step(n.step, n.m.drift_steps, loops_done, total_steps);
                    if eff_step == step {
                        raw.push(Hit {
                            note: shift(n.note),
                            vel: n.vel,
                            len_pulses: note_len_pulses(n.len_steps, pps),
                            m: n.m,
                            choke_group: None,
                        });
                    }
                }
            }
            CKind::Walker(w) => {
                // Kein Drift beim Walker — die Bewegung selbst übernimmt
                // dessen Rolle, s. `Engine::advance_walkers`.
                for n in &w.notes {
                    if n.step == step {
                        raw.push(Hit {
                            note: shift(n.note),
                            vel: n.vel,
                            len_pulses: note_len_pulses(n.len_steps, pps),
                            m: n.m,
                            choke_group: None,
                        });
                    }
                }
            }
            CKind::Beat(steps) => {
                if let Some(row) = steps.get(step as usize) {
                    for h in row {
                        raw.push(Hit {
                            note: shift(h.note),
                            vel: h.vel,
                            len_pulses: pps,
                            m: h.m,
                            choke_group: h.choke_group,
                        });
                    }
                }
            }
            // CC-Bausteine haben keine Step-"Hits" — ihr Ausgang wird
            // kontinuierlich in `eval_cc_pulse` erzeugt, nicht hier.
            CKind::Cc(_) => {}
        }

        // `StepMod.probability` UND `.condition` auswürfeln/prüfen — beide
        // müssen zustimmen (falls gesetzt), sonst fällt der Hit für DIESEN
        // Durchlauf komplett weg (kein Ton, kein Keytrack-Impuls).
        // Deterministisch-abhängigkeitsfreier Hash statt `rand`-Crate, s.
        // `pseudo_rand`.
        let hits: Vec<Hit> = raw
            .into_iter()
            .enumerate()
            .filter(|(i, h)| {
                let seed = global_pulse
                    .wrapping_mul(0x9E3779B97F4A7C15)
                    .wrapping_add(lane_idx as u64)
                    .wrapping_add(*i as u64)
                    .wrapping_add(h.note as u64);
                let prob_ok = match h.m.probability {
                    Some(p) => pseudo_rand(seed) < p as f64,
                    None => true,
                };
                let cond_ok = match h.m.condition {
                    None => true,
                    Some(TrigCondition::First) => loops_done == 0,
                    Some(TrigCondition::NotFirst) => loops_done != 0,
                    Some(TrigCondition::Ratio(a, b)) => loops_done % b == (a.saturating_sub(1)),
                    Some(TrigCondition::Probability(p)) => pseudo_rand(seed ^ 0xC0FFEE) < p as f64,
                };
                prob_ok && cond_ok
            })
            .map(|(_, h)| h)
            .collect();

        // Keytrack-Weitergabe: eine Melodie/Chord/Arp-Lane treibt live das
        // LFO-Key-Tracking jeder CC-Lane, die sie als Quelle gewählt hat
        // (`Lane::keytrack_source_lane_id`) — dieselbe `trigger_note`, die
        // sonst nur ein externer MIDI-Trigger setzt (s. `press_slot`). Bei
        // einem Akkord zählt die höchste Note; ohne neue Noten in diesem
        // Step bleibt die zuletzt gehaltene Note stehen (Sample & Hold).
        if is_notey {
            if let Some(top_note) = hits.iter().map(|h| h.note).max() {
                for i in 0..self.lanes.len() {
                    if self.lanes[i].keytrack_source == Some(lane_idx) {
                        self.playback[i].trigger_note = Some(top_note);
                    }
                }
            }
            // `keytrack_source_starts`: dieselbe Quelle darf die Ziel-Lane
            // zusätzlich starten/halten, wie ein externer MIDI-Trigger es
            // täte — unabhängig von der Keytrack-Zuweisung oben. Ref-gezählt
            // über alle Noten dieses Steps (Akkord = mehrere), damit eine
            // "hold"-Ziellane erst beim LETZTEN Note-Ende wieder losgelassen
            // wird, nicht schon beim ersten. Ausgelöst wird per `press_slot`
            // auf den aktuell aktiven Slot der Ziel-Lane — dieselbe Lane
            // entscheidet selbst, was "aktiv" heißt (Quantisierung etc.).
            if !hits.is_empty() {
                for i in 0..self.lanes.len() {
                    if self.lanes[i].keytrack_source != Some(lane_idx)
                        || !self.lanes[i].keytrack_source_starts
                    {
                        continue;
                    }
                    let was_silent = self.keytrack_gate_count.get(&i).copied().unwrap_or(0) == 0;
                    *self.keytrack_gate_count.entry(i).or_insert(0) += hits.len() as u32;
                    for h in &hits {
                        self.pending_gate_releases.push((global_pulse + h.len_pulses, i));
                    }
                    if was_silent && !self.lanes[i].blocks.is_empty() {
                        let block_idx = self.playback[i].slot % self.lanes[i].blocks.len();
                        let target_lane_id = self.lanes[i].id.clone();
                        let target_slot_id = self.lanes[i].blocks[block_idx].slot_id.clone();
                        self.press_slot(&target_lane_id, &target_slot_id, None);
                    }
                }
            }
        }

        // Alle Note-Ons OHNE zeitlichen Versatz (der Normalfall: kein
        // Humanize/Micro-Timing/Ratchet) landen in EINEM Puffer und gehen mit
        // einem einzigen `send()` (= ein CoreMIDI-Packet, ein Timestamp) raus —
        // sonst bekommt jede Note im Akkord ihren eigenen IPC-Call und die Noten
        // driften durch OS-Scheduling-Jitter hörbar auseinander statt scharf
        // gleichzeitig anzukommen. Verschobene Hits (Ratchet-Folgetreffer,
        // Nudge, Humanize) gehen einzeln über `pending_on`.
        // Pink-Noise-Startzeit: EIN Wurf pro Step (alle Noten des Steps — z.B.
        // ein Akkord — bleiben zusammen). Der Puls-Takt kann keine Note vor
        // ihrem Raster-Puls senden; damit „etwas früher" trotzdem geht, wird
        // die Lane um `reach` Pulse fest nach hinten gelegt und der Wurf
        // streut um diesen Punkt (−reach..+reach).
        let pink_shift: i64 = if pink_amount > 0.0 && !hits.is_empty() {
            if self.pink.len() <= lane_idx {
                self.pink.resize_with(lane_idx + 1, || PinkNoise::new(0));
            }
            let reach = pink_reach(pink_amount);
            let n = self.pink[lane_idx].next(global_pulse ^ (lane_idx as u64).wrapping_mul(0x9E37));
            reach + (n * reach as f64).round() as i64
        } else {
            0
        };
        let mut on_bytes = Vec::with_capacity(hits.len() * 3);
        for (i, h) in hits.iter().enumerate() {
            let retriggers = h.m.ratchet.max(1) as u64;
            let span = (h.len_pulses / retriggers).max(1);
            let mut primary_on_at = global_pulse;
            for r in 0..retriggers {
                let seed = global_pulse
                    .wrapping_mul(0xA24BAED4963EE407)
                    .wrapping_add(lane_idx as u64)
                    .wrapping_add(i as u64)
                    .wrapping_add(r)
                    .wrapping_add(h.note as u64);
                let micro = h.m.micro_timing.clamp(-1.0, 1.0) as f64 * pps as f64;
                let human = if humanize_timing > 0.0 {
                    (pseudo_rand(seed ^ 0xA) * 2.0 - 1.0) * humanize_timing * pps as f64
                } else {
                    0.0
                };
                // Nudge/Humanize gilt nur für den ERSTEN Retrigger — Folge-
                // Retrigger bleiben im gleichmäßigen Ratchet-Raster, sonst
                // würde ein Roll unregelmäßig stottern.
                let shift = if r == 0 { (micro + human).round() as i64 + pink_shift } else { 0 };
                let on_at = (global_pulse as i64 + r as i64 * span as i64 + shift).max(0) as u64;
                let off_at = on_at + span;
                if r == 0 {
                    primary_on_at = on_at;
                }

                let mut vel = h.vel;
                if humanize_velocity > 0.0 {
                    let jitter = ((pseudo_rand(seed ^ 0xB) * 2.0 - 1.0) * humanize_velocity * 40.0).round() as i32;
                    vel = (vel as i32 + jitter).clamp(1, 127) as u8;
                }

                if on_at == global_pulse {
                    on_bytes.extend_from_slice(&[0x90 | (ch - 1), h.note, vel]);
                    self.schedule_note_off(&port, ch, h.note, off_at, lane_idx, h.choke_group);
                    if let Some(g) = h.choke_group {
                        self.choke(&port, ch, g, h.note);
                    }
                } else {
                    self.pending_on.push(PendingOn {
                        port: port.clone(),
                        ch,
                        note: h.note,
                        vel,
                        at: on_at,
                        off_at,
                        lane_idx,
                        choke_group: h.choke_group,
                    });
                }
            }

            // Note-Echo/Delay (`Lane.echo`): zusätzlich zum eigentlichen Hit
            // (und seinen Ratchet-Retriggern) abklingende Wiederholungen im
            // festen `rate_div`-Raster einplanen, verankert am PRIMÄREN
            // Zünd-Zeitpunkt (inkl. dessen Nudge/Humanize-Verschiebung).
            if let Some(echo) = echo {
                let interval = (PPQN / echo.rate_div.max(1)).max(1) as u64;
                for n in 1..=echo.repeats {
                    let on_at = primary_on_at + interval * n as u64;
                    let off_at = on_at + interval;
                    let decay_mul = echo.decay.clamp(0.0, 1.0).powi(n as i32);
                    let vel = ((h.vel as f32) * decay_mul).round().clamp(1.0, 127.0) as u8;
                    self.pending_on.push(PendingOn {
                        port: port.clone(),
                        ch,
                        note: h.note,
                        vel,
                        at: on_at,
                        off_at,
                        lane_idx,
                        choke_group: h.choke_group,
                    });
                }
            }
        }
        if !on_bytes.is_empty() {
            self.midi.send(&port, &on_bytes);
            // Sichtbares Lebenszeichen für die UI (s. `LaneRuntime::hits`).
            self.playback[lane_idx].hits = self.playback[lane_idx].hits.wrapping_add(1);
        }
    }

    /// Merkt ein fälliges Note-Off vor — verwirft zuerst eine evtl. schon
    /// wartende Fälligkeit derselben Tonhöhe (Retrigger einer noch klingenden
    /// Note: das alte Off würde sonst mitten in die neue fallen und sie
    /// abwürgen; die neue, spätere beendet beide). Gemeinsamer Kern von
    /// `fire_step`s Sofort-Pfad und dem `pending_on`-Flush in `on_pulse`.
    fn schedule_note_off(&mut self, port: &str, ch: u8, note: u8, at: u64, lane_idx: usize, choke_group: Option<u32>) {
        self.pending.retain(|p| !(p.note == note && p.ch == ch && p.port == port));
        self.pending.push(PendingOff {
            port: port.to_string(),
            ch,
            note,
            at,
            lane_idx,
            choke_group,
        });
    }

    /// Choke-Gruppe (`BeatLine.chokeGroup`): schneidet sofort jede noch
    /// offene Note DERSELBEN Gruppe auf demselben Port/Kanal ab (außer der
    /// gerade neu ausgelösten) — klassisches Hihat-open/closed-Cutoff.
    fn choke(&mut self, port: &str, ch: u8, group: u32, except_note: u8) {
        let mut off_bytes = Vec::new();
        let mut i = 0;
        while i < self.pending.len() {
            let p = &self.pending[i];
            if p.port == port && p.ch == ch && p.choke_group == Some(group) && p.note != except_note {
                let off = self.pending.swap_remove(i);
                off_bytes.extend_from_slice(&[0x80 | (ch - 1), off.note, 0]);
            } else {
                i += 1;
            }
        }
        if !off_bytes.is_empty() {
            self.midi.send(port, &off_bytes);
        }
    }

    /// Wiedergabe-Zustand aller Lanes für die UI. Lanes ohne Bausteine (oder
    /// deaktiviert/gemutet, also von `on_pulse` übersprungen) fallen raus —
    /// dann leuchtet in der Übersicht auch nichts.
    /// Gleicht die Step-Sequencer mit dem Projekt ab (eigener, schlanker Weg
    /// neben `rebuild` — Knob-Ziehen im ST-View soll nicht alle Lanes neu
    /// kompilieren).
    pub fn sync_step_seqs(&mut self, project: &Project) {
        self.seqs.sync(&mut self.midi, project, self.playing, self.next_global_pulse);
    }

    /// Step-/Aktivitäts-Rückmeldungen der Step-Sequencer fürs UI.
    pub fn take_seq_events(&mut self) -> Vec<SeqEvent> {
        self.seqs.take_events()
    }

    pub fn runtime_snapshot(&self) -> Vec<LaneRuntime> {
        let mut out = Vec::with_capacity(self.lanes.len());
        for (idx, lane) in self.lanes.iter().enumerate() {
            if !lane.enabled || lane.blocks.is_empty() {
                continue;
            }
            // Getakte Lanes ("hold"/"oneShot") tauchen nur auf, solange sie
            // wirklich laufen — sonst zeigte die Übersicht einen Dauer-Glow auf
            // einer stummen Lane.
            let gated = matches!(lane.play_mode.as_str(), "hold" | "oneShot");
            let running = !gated || self.playback[idx].running;
            // Stumme getaktete Lane nur dann melden, wenn ein Trigger wartet —
            // sonst zeigte die Übersicht Dauer-Glow auf einer stillen Lane.
            if !running && self.playback[idx].queued.is_none() {
                continue;
            }
            let pb = self.playback[idx];
            let slot = pb.slot % lane.blocks.len();
            let block = &lane.blocks[slot];
            let pps = block.pulses_per_step.max(1);
            let len = block.len_pulses.max(1);
            let (kind, cc_number, cc_value) = match &block.kind {
                CKind::Melody(_) => ("melody", None, None),
                CKind::Beat(_) => ("beat", None, None),
                CKind::Chord(_) => ("chord", None, None),
                CKind::Arp(_) => ("arp", None, None),
                CKind::Walker(_) => ("walker", None, None),
                CKind::Cc(auto) => (
                    "cc",
                    auto.target.as_ref().map(|t| t.cc_number),
                    self.cc_send_state.get(&block.slot_id).and_then(|s| s.last_val),
                ),
            };
            out.push(LaneRuntime {
                lane_id: lane.id.clone(),
                slot_id: block.slot_id.clone(),
                block_id: block.block_id.clone(),
                kind,
                pos: pb.pos.min(len),
                len_pulses: len,
                step: pb.pos / pps,
                steps: (len + pps - 1) / pps,
                hits: pb.hits,
                cc_number,
                cc_value,
                running,
                queued_slot_id: pb
                    .queued
                    .and_then(|q| lane.blocks.get(q))
                    .map(|b| b.slot_id.clone()),
            });
        }
        out
    }

    /// Wertet einen CC-Baustein an der aktuellen Puls-Position aus und sendet
    /// den 7-Bit-Wert, wenn er sich geändert hat UND `MIN_CC_SEND_INTERVAL`
    /// seit dem letzten Send verstrichen ist (Schutz gegen einen überlasteten
    /// MIDI-Kanal bei schnellen Hz-LFOs — s. Konstante oben). No-op für
    /// andere Block-Kinds oder wenn kein Knob verknüpft ist.
    fn eval_cc_pulse(&mut self, lane_idx: usize, slot: usize, pos: u32, global_pulse: u64) {
        let (slot_id, out_min, out_max, target, destructive, value01) = {
            let block = &self.lanes[lane_idx].blocks[slot];
            let CKind::Cc(ref auto) = block.kind else { return };
            let Some(target) = auto.target.clone() else { return };
            let destructive = auto.destructive;
            let pulses_per_step = block.pulses_per_step.max(1) as f64;
            let step_pos = pos as f64 / pulses_per_step;
            let ctx = CcEvalCtx {
                step_pos,
                step_index: step_pos.floor().max(0.0) as usize,
                global_step_pos: global_pulse as f64 / pulses_per_step,
                pos,
                len_pulses: block.len_pulses,
                global_pulse,
                ppb: block.ppb,
                elapsed_secs: self.elapsed_secs,
                trigger_note: self.playback[lane_idx].trigger_note,
            };
            let value01 = eval_cc_layers(&auto.layers, &ctx);
            (block.slot_id.clone(), auto.out_min, auto.out_max, target, destructive, value01)
        };

        // NaN/Inf (etwa aus einer extremen Key-Track-Rate) würde sonst als
        // CC 0 rausgehen — diesen Puls lieber auslassen.
        if !value01.is_finite() {
            return;
        }

        // Dieses Ziel wird JETZT bespielt — für die nicht-destruktive
        // Rückstellung merken (unabhängig davon, ob der Wert gleich rausgeht;
        // das Rate-Limit unten ändert daran nichts). Der Ruhewert wird beim
        // ERSTEN Antreffen festgehalten — spätere Bausteine überschreiben ihn
        // nicht, damit gestapelte Effekte alle zur selben Ausgangslage zurück.
        let key = (target.port.clone(), target.channel, target.cc_number);
        self.cc_driven
            .entry(key)
            .and_modify(|d| {
                d.seen = true;
                d.destructive = destructive;
                d.slot_id = slot_id.clone();
            })
            .or_insert(CcDrive {
                control_id: target.control_id.clone(),
                rest_value: target.rest_value,
                destructive,
                slot_id: slot_id.clone(),
                seen: true,
            });

        let span = out_max as i32 - out_min as i32;
        let val = (out_min as f64 + value01.clamp(0.0, 1.0) * span as f64)
            .round()
            .clamp(0.0, 127.0) as u8;

        let now = Instant::now();
        let state = self.cc_send_state.entry(slot_id).or_insert_with(|| CcSendState {
            last_val: None,
            last_sent: now.checked_sub(MIN_CC_SEND_INTERVAL).unwrap_or(now),
        });
        let changed = state.last_val != Some(val);
        let ready = now.duration_since(state.last_sent) >= MIN_CC_SEND_INTERVAL;
        if changed && ready {
            state.last_val = Some(val);
            state.last_sent = now;
            self.midi.send(&target.port, &[0xB0 | (target.channel - 1), target.cc_number, val]);
        }
    }

    // ── Baustein-Detail „▶ Play" (Vorschau eines einzelnen Bausteins) ──────

    /// Kompiliert `block_id` aus der projektweiten Bibliothek und startet eine
    /// eigenständige Vorschau — läuft unabhängig vom Transport (auch bei
    /// Stillstand) und ohne dass der Baustein in einer Lane stecken muss.
    /// Port/Kanal (und bei CC das Ziel) kommen von einer PASSENDEN Lane, nach
    /// derselben Regel wie `block.previewNote` (`block_preview_target` in
    /// ws.rs): bevorzugt eine Lane, die den Baustein wirklich enthält, sonst
    /// die erste Lane derselben Rolle, sonst irgendeine. Ein `Err` trägt einen
    /// UI-tauglichen Grund, warum es nicht ging.
    pub fn start_block_preview(&mut self, project: &Project, block_id: &str, looping: bool) -> Result<(), String> {
        let (port, cb) = resolve_and_compile_preview(project, block_id, looping)?;
        self.stop_preview();
        let now = Instant::now();
        self.preview = Some(PreviewPlayback {
            block_id: block_id.to_string(),
            port,
            cb,
            pos: 0,
            global_pulse: 0,
            elapsed_secs: 0.0,
            looping,
            pending: Vec::new(),
            cc_last_val: None,
            cc_last_sent: now.checked_sub(MIN_CC_SEND_INTERVAL).unwrap_or(now),
        });
        Ok(())
    }

    /// Nach jedem Rebuild (Projektänderung) aufgerufen: eine laufende
    /// Baustein-Vorschau zeigte sonst weiter den Stand von `start_block_preview`
    /// — Live-Edits am offenen Baustein (Note gesetzt/gelöscht, CC-Layer
    /// verändert, …) blieben unhörbar, solange die Schleife läuft. Kompiliert
    /// neu, behält aber Position, freilaufenden Puls-Zähler und noch fällige
    /// Note-Offs bei — ein Edit soll die laufende Runde nicht abwürgen. Schlägt
    /// die Neuauflösung fehl (Baustein gelöscht, Lane weg, …), endet die
    /// Vorschau sauber statt mit veraltetem Stand weiterzuspielen.
    pub fn refresh_preview(&mut self, project: &Project) {
        let Some(p) = &self.preview else { return };
        let (block_id, looping) = (p.block_id.clone(), p.looping);
        match resolve_and_compile_preview(project, &block_id, looping) {
            Ok((port, cb)) => {
                let p = self.preview.as_mut().expect("checked Some above");
                let len = cb.len_pulses.max(1);
                p.port = port;
                p.cb = cb;
                // Kürzer geworden (z.B. weniger Takte) und der alte Stand
                // zeigt jetzt hinter das Ende: von vorn statt auf eine
                // Position, die es nicht mehr gibt.
                if p.pos >= len {
                    p.pos = 0;
                }
            }
            Err(_) => self.stop_preview(),
        }
    }

    /// Stand der laufenden Baustein-Vorschau für die UI: (Baustein, aktueller
    /// Step). `None`, wenn keine läuft. Die Vorschau ist keine Lane und taucht
    /// deshalb nicht in `lane.runtime` auf — der Playhead der Editoren käme
    /// sonst nie an.
    pub fn preview_status(&self) -> Option<(String, u32)> {
        self.preview
            .as_ref()
            .map(|p| (p.block_id.clone(), p.pos / p.cb.pulses_per_step.max(1)))
    }

    /// Beendet eine laufende Baustein-Vorschau sofort — noch fällige
    /// Note-Offs gehen sofort raus statt erst am regulären Fälligkeitspuls
    /// (der käme ja nie mehr, sobald `on_preview_pulse` nicht mehr tickt).
    pub fn stop_preview(&mut self) {
        if let Some(p) = self.preview.take() {
            if !p.pending.is_empty() {
                let ch = p.cb.channel;
                let mut bytes = Vec::with_capacity(p.pending.len() * 3);
                for (_, note, _) in &p.pending {
                    bytes.extend_from_slice(&[0x80 | (ch - 1), *note, 0]);
                }
                self.midi.send(&p.port, &bytes);
            }
        }
    }

    /// Ein freilaufender Puls der Baustein-Vorschau — unabhängig vom
    /// Transport, im selben BPM-Intervall wie `on_pulse` getickt (s.
    /// `clock.rs`). No-op ohne aktive Vorschau.
    pub fn on_preview_pulse(&mut self, dt_secs: f64) {
        // Freilaufende Step-Sequencer ticken auf demselben unabhängigen Puls.
        self.seqs.on_free_pulse(&mut self.midi);
        let Some(p) = &mut self.preview else { return };
        p.elapsed_secs += dt_secs;
        let global_pulse = p.global_pulse;
        let ch = p.cb.channel;

        // Fällige Note-Offs.
        let mut off_bytes = Vec::new();
        p.pending.retain(|(c, note, at)| {
            if *at <= global_pulse {
                off_bytes.extend_from_slice(&[0x80 | (c - 1), *note, 0]);
                false
            } else {
                true
            }
        });
        if !off_bytes.is_empty() {
            self.midi.send(&p.port, &off_bytes);
        }

        let pps = p.cb.pulses_per_step.max(1);
        let mut finished = false;
        if p.pos % pps == 0 {
            let step = p.pos / pps;
            match &p.cb.kind {
                CKind::Melody(notes) | CKind::Chord(notes) | CKind::Arp(notes) => {
                    let mut on_bytes = Vec::new();
                    for n in notes {
                        if n.step == step {
                            on_bytes.extend_from_slice(&[0x90 | (ch - 1), n.note, n.vel]);
                            p.pending.push((ch, n.note, global_pulse + note_len_pulses(n.len_steps, pps as u64)));
                        }
                    }
                    if !on_bytes.is_empty() {
                        self.midi.send(&p.port, &on_bytes);
                    }
                }
                CKind::Walker(w) => {
                    let mut on_bytes = Vec::new();
                    for n in &w.notes {
                        if n.step == step {
                            on_bytes.extend_from_slice(&[0x90 | (ch - 1), n.note, n.vel]);
                            p.pending.push((ch, n.note, global_pulse + note_len_pulses(n.len_steps, pps as u64)));
                        }
                    }
                    if !on_bytes.is_empty() {
                        self.midi.send(&p.port, &on_bytes);
                    }
                }
                CKind::Beat(steps) => {
                    if let Some(row) = steps.get(step as usize) {
                        let mut on_bytes = Vec::new();
                        for h in row {
                            on_bytes.extend_from_slice(&[0x90 | (ch - 1), h.note, h.vel]);
                            p.pending.push((ch, h.note, global_pulse + pps as u64));
                        }
                        if !on_bytes.is_empty() {
                            self.midi.send(&p.port, &on_bytes);
                        }
                    }
                }
                CKind::Cc(_) => {} // unten, kontinuierlich statt an Step-Grenzen
            }
        }
        if let CKind::Cc(auto) = &p.cb.kind {
            if let Some(target) = auto.target.clone() {
                let pulses_per_step = pps as f64;
                let step_pos = p.pos as f64 / pulses_per_step;
                let ctx = CcEvalCtx {
                    step_pos,
                    step_index: step_pos.floor().max(0.0) as usize,
                    global_step_pos: global_pulse as f64 / pulses_per_step,
                    pos: p.pos,
                    len_pulses: p.cb.len_pulses,
                    global_pulse,
                    ppb: p.cb.ppb,
                    elapsed_secs: p.elapsed_secs,
                    // Eigenständige Vorschau, keine Lane, die sie ausgelöst
                    // haben könnte — kein Key-Tracking.
                    trigger_note: None,
                };
                let value01 = eval_cc_layers(&auto.layers, &ctx);
                if value01.is_finite() {
                    let span = auto.out_max as i32 - auto.out_min as i32;
                    let val = (auto.out_min as f64 + value01.clamp(0.0, 1.0) * span as f64)
                        .round()
                        .clamp(0.0, 127.0) as u8;
                    let now = Instant::now();
                    let changed = p.cc_last_val != Some(val);
                    let ready = now.duration_since(p.cc_last_sent) >= MIN_CC_SEND_INTERVAL;
                    if changed && ready {
                        p.cc_last_val = Some(val);
                        p.cc_last_sent = now;
                        self.midi.send(&p.port, &[0xB0 | (ch - 1), target.cc_number, val]);
                    }
                }
            }
        }

        p.global_pulse += 1;
        p.pos += 1;
        if p.pos >= p.cb.len_pulses.max(1) {
            if p.looping {
                p.pos = 0;
            } else {
                finished = true;
            }
        }
        // Einmal durch und nichts mehr fällig: Vorschau von selbst beenden,
        // statt endlos leer weiterzuticken.
        if finished && p.pending.is_empty() {
            self.preview = None;
        }
    }
}

// ── JSON-Parsing der Bausteine/Slots (aus den freien Value-Feldern) ─────────

#[derive(Deserialize)]
struct SlotJson {
    #[serde(default)]
    id: String,
    #[serde(rename = "blockId")]
    block_id: String,
    #[serde(default)]
    transpose: i32,
    #[serde(default = "one")]
    speed: f64,
    #[serde(rename = "loopMode", default)]
    loop_mode: String,
    #[serde(rename = "loopCount", default)]
    loop_count: u32,
}

fn one() -> f64 {
    1.0
}

/// Gemeinsame optionale `StepMod`-Felder (`shared/model.ts`), per
/// `#[serde(flatten)]` in `MelodyNoteJson`/`BeatStepJson`/`ChordEventJson`
/// eingemischt — genau wie die TS-Interfaces `extends StepMod`.
#[derive(Deserialize, Default)]
struct StepModJson {
    #[serde(default)]
    probability: Option<f32>,
    #[serde(default)]
    ratchet: Option<u32>,
    #[serde(rename = "microTiming", default)]
    micro_timing: Option<f32>,
    /// Roh belassen (String ODER Objekt, `shared/model.ts`s `TrigCondition`)
    /// — `parse_trig_condition` wertet es manuell aus, statt ein
    /// String-oder-Objekt-Serde-Enum zu riskieren.
    #[serde(default)]
    condition: Option<serde_json::Value>,
}

impl StepModJson {
    fn compile(&self) -> StepMod {
        StepMod {
            probability: self.probability,
            ratchet: self.ratchet.unwrap_or(1).max(1),
            micro_timing: self.micro_timing.unwrap_or(0.0).clamp(-1.0, 1.0),
            condition: parse_trig_condition(&self.condition),
            drift_steps: 0,
        }
    }
}

/// `TrigCondition` (`shared/model.ts`) ist ein String-ODER-Objekt-Union
/// ("fill" | "first" | … | `{ratio:[a,b]}` | `{probability:p}`) — manuell
/// aus dem rohen JSON gelesen statt über ein Serde-Enum, das mit dieser
/// Mischung nur fragil zurechtkäme. `"always"` und Unbekanntes ergeben KEIN
/// Gate (immer spielen), genau wie ein fehlendes `condition`-Feld.
fn parse_trig_condition(v: &Option<serde_json::Value>) -> Option<TrigCondition> {
    let v = v.as_ref()?;
    if let Some(s) = v.as_str() {
        return match s {
            "first" => Some(TrigCondition::First),
            "notFirst" => Some(TrigCondition::NotFirst),
            _ => None,
        };
    }
    let obj = v.as_object()?;
    if let Some(r) = obj.get("ratio").and_then(|r| r.as_array()) {
        if r.len() == 2 {
            let a = r[0].as_u64().unwrap_or(1).max(1) as u32;
            let b = r[1].as_u64().unwrap_or(1).max(1) as u32;
            return Some(TrigCondition::Ratio(a.min(b), b));
        }
    }
    if let Some(p) = obj.get("probability").and_then(|p| p.as_f64()) {
        return Some(TrigCondition::Probability(p as f32));
    }
    None
}

#[derive(Deserialize)]
struct MelodyNoteJson {
    step: u32,
    #[serde(rename = "lengthSteps")]
    len_steps: f32,
    note: i32,
    velocity: u8,
    #[serde(flatten)]
    step_mod: StepModJson,
}

#[derive(Deserialize)]
struct BeatStepJson {
    #[serde(default)]
    velocity: u8,
    #[serde(flatten)]
    step_mod: StepModJson,
}

#[derive(Deserialize)]
struct ChordEventJson {
    step: u32,
    #[serde(rename = "lengthSteps", default = "one_u32")]
    len_steps: u32,
    #[serde(default)]
    notes: Vec<i32>,
    #[serde(default = "vel_100")]
    velocity: u8,
    #[serde(flatten)]
    step_mod: StepModJson,
}

fn vel_100() -> u8 {
    100
}
fn arp_up() -> String {
    "up".to_string()
}

#[derive(Deserialize)]
struct EuclidConfigJson {
    enabled: bool,
    pulses: u32,
    steps: u32,
    #[serde(default)]
    rotation: u32,
}

#[derive(Deserialize)]
struct BeatLineJson {
    note: u8,
    #[serde(default)]
    muted: bool,
    steps: Vec<BeatStepJson>,
    /// Optional: Muster euklidisch generieren statt der manuellen `steps`-Velocities.
    #[serde(default)]
    euclid: Option<EuclidConfigJson>,
    /// Choke-Gruppe (Hihat open/closed o.ä.) — s. `Engine::choke`.
    #[serde(rename = "chokeGroup", default)]
    choke_group: Option<u32>,
}

/// Ein Baustein ist reiner INHALT — Noten, Steps, Bewegungs-Layer. Kein Kanal,
/// keine CC-Nummer, kein Ziel: das kommt alles von der Lane bzw. deren Device,
/// damit derselbe Baustein in mehreren Lanes auf unterschiedlichen Kanälen/CCs
/// laufen kann. Altprojekte können solche Felder noch enthalten; serde ignoriert
/// sie hier, `migrate_project` (state.rs) räumt sie beim Laden weg.
#[derive(Deserialize)]
struct BlockJson {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "lengthBars", default = "one_u32")]
    length_bars: u32,
    #[serde(rename = "stepsPerBar", default = "sixteen")]
    steps_per_bar: u32,
    #[serde(rename = "timeSignature", default = "four_four")]
    time_signature: String,
    #[serde(default)]
    notes: Vec<MelodyNoteJson>,
    #[serde(default)]
    lines: Vec<BeatLineJson>,
    #[serde(rename = "outMin", default)]
    out_min: Option<u8>,
    #[serde(rename = "outMax", default)]
    out_max: Option<u8>,
    /// CC: `true` = letzter Wert bleibt stehen; `false`/fehlt (Standard) =
    /// Ziel kehrt am Baustein-Ende zur Ruhelage zurück.
    #[serde(default)]
    destructive: bool,
    #[serde(default)]
    layers: Vec<serde_json::Value>,
    // ── Akkord ──
    #[serde(default)]
    chords: Vec<ChordEventJson>,
    // ── Arp ──
    #[serde(rename = "chordNotes", default)]
    chord_notes: Vec<i32>,
    #[serde(rename = "gateSteps", default = "one_u32")]
    gate_steps: u32,
    #[serde(rename = "rateSteps", default = "one_u32")]
    rate_steps: u32,
    /// Arp-Notenlänge in Prozent des Abstands zwischen zwei Melodie-Stellen
    /// (5..100); hat Vorrang vor `gateSteps` und skaliert mit dem Tempo mit.
    #[serde(rename = "gatePct", default)]
    gate_pct: Option<f32>,
    /// Arp-Swing 0..1: verzögert jede zweite Melodie-Stelle (um `swing` ×
    /// halber Abstand, wie `Lane.swing` beim Step-Raster). Unabhängig vom
    /// Lane-/Projekt-Swing.
    #[serde(default)]
    swing: Option<f32>,
    /// Arp-Wiederholungen je Melodie-Stelle (parallel zu `pattern`, 1..10;
    /// fehlend/kürzer = 1): die Stelle schlägt so oft an, gleichmäßig über
    /// ihren Abstand verteilt (Ratchet); das Gate gilt je Anschlag.
    #[serde(rename = "stepRepeats", default)]
    step_repeats: Option<Vec<u32>>,
    /// Arp-Tempo in Pulsen pro Melodie-Stelle (24 = Viertel, 6 = Sechzehntel,
    /// 3 = 1/32, 4 = 1/16-Triole …), unabhängig vom Raster des Bausteins — so
    /// geht auch "schneller als ein Step". Fehlt es, gilt `rateSteps`.
    #[serde(rename = "ratePulses", default)]
    rate_pulses: Option<u32>,
    #[serde(default = "vel_100")]
    velocity: u8,
    /// Arp-MELODIE: Folge von Indizes in `chordNotes` (die "Quadrate"), je einer
    /// pro `rateSteps`; `-1` = Pause. Die Melodie kennt keine Tonhöhen, nur
    /// Verweise — ändert sich die Tonhöhe eines Quadrats, klingt jede Stelle,
    /// die darauf zeigt, sofort anders. `None` (Altprojekt ohne Melodie) =
    /// jedes Quadrat einmal aufwärts.
    #[serde(default)]
    pattern: Option<Vec<i32>>,
    // ── Walker ──
    #[serde(rename = "borderLow", default = "walker_border_low_default")]
    border_low: i32,
    #[serde(rename = "borderHigh", default = "walker_border_high_default")]
    border_high: i32,
    #[serde(default)]
    nodes: Vec<WalkerNodeJson>,
    /// Walker-Playback-Stil — eigenes Feld statt `direction`, weil er auch
    /// reine Akkord-/Strum-Varianten kennt (s. `WalkerBlock.style` in
    /// `shared/model.ts`).
    #[serde(default = "arp_up")]
    style: String,
}

#[derive(Deserialize, Clone)]
struct WalkerNodeJson {
    id: String,
    #[serde(rename = "startNote")]
    start_note: i32,
    #[serde(rename = "stepSemitones", default = "one_i32")]
    step_semitones: i32,
    #[serde(rename = "intervalBars", default = "one_u32")]
    interval_bars: u32,
    #[serde(default = "walker_mode_sequential")]
    mode: String,
    #[serde(rename = "startDirection", default = "walker_dir_up")]
    start_direction: String,
}

fn walker_border_low_default() -> i32 {
    48
}
fn walker_border_high_default() -> i32 {
    72
}
fn walker_mode_sequential() -> String {
    "sequential".to_string()
}
fn walker_dir_up() -> String {
    "up".to_string()
}
fn one_i32() -> i32 {
    1
}

/// Kürzeste Notenlänge in Steps. Darunter wäre sie kürzer als ein Puls und
/// würde von `note_len_pulses` ohnehin auf einen Puls angehoben.
const MIN_NOTE_LEN_STEPS: f32 = 0.05;

/// Notenlänge in Pulsen — mindestens ein Puls, gerundet statt abgeschnitten,
/// damit eine frei gezogene Länge dort endet, wo sie hingehört.
fn note_len_pulses(len_steps: f32, pps: u64) -> u64 {
    ((len_steps.max(MIN_NOTE_LEN_STEPS) as f64 * pps as f64).round() as u64).max(1)
}

fn one_u32() -> u32 {
    1
}
fn sixteen() -> u32 {
    16
}
fn four_four() -> String {
    "4/4".to_string()
}

pub(crate) fn pulses_per_bar(ts: &str) -> u32 {
    let mut it = ts.split('/');
    let num: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(4);
    let den: u32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(4);
    (num * PULSES_PER_WHOLE / den.max(1)).max(1)
}

/// Maximale Pink-Noise-Abweichung in Pulsen für `amount` 0..1 (1 Puls = 1/24
/// Viertel, ≈ 20 ms bei 125 BPM): 0.01..0.33 → ±1, ..0.66 → ±2, darüber ±3.
fn pink_reach(amount: f64) -> i64 {
    (amount * 3.0).ceil().clamp(1.0, 3.0) as i64
}

/// 1/f-Rauschen (Voss-McCartney, 5 Reihen + weiße Reihe): benachbarte Würfe
/// hängen zusammen, die Abweichung „atmet" über mehrere Steps statt jede Note
/// unabhängig zu streuen — wie ein Mensch, der leicht vor- oder nachzieht.
/// Liefert Werte in −1..1.
struct PinkNoise {
    rows: [f64; 5],
    counter: u32,
    salt: u64,
}

impl PinkNoise {
    fn new(salt: u64) -> Self {
        Self { rows: [0.0; 5], counter: 0, salt }
    }

    fn next(&mut self, seed: u64) -> f64 {
        self.counter = self.counter.wrapping_add(1);
        // Reihe k wird alle 2^k Würfe neu gewürfelt → je tiefer, desto langsamer.
        let row = (self.counter.trailing_zeros() as usize).min(self.rows.len() - 1);
        let s = seed.wrapping_add(self.salt).wrapping_add((self.counter as u64) << 20);
        self.rows[row] = pseudo_rand(s) * 2.0 - 1.0;
        let white = pseudo_rand(s ^ 0x5151) * 2.0 - 1.0;
        let sum: f64 = self.rows.iter().sum::<f64>() + white;
        // Mittel über 6 Quellen ist glockenförmig (σ≈0,24) → aufspreizen, damit
        // der Bereich genutzt wird.
        (sum / 6.0 * 2.2).clamp(-1.0, 1.0)
    }
}

/// Abhängigkeitsfreier Pseudozufall für Wahrscheinlichkeits-/Humanize-Würfe —
/// muss nicht kryptographisch sein, nur hörbar streuen. Splitmix64-artiger
/// Bit-Mix, `seed` treibt sowohl Zeit (`global_pulse`) als auch Identität
/// (Lane/Note/Zweck) rein, damit gleichzeitige Würfe nicht identisch ausfallen.
fn pseudo_rand(seed: u64) -> f64 {
    let mut h = seed.wrapping_add(0x9E3779B97F4A7C15);
    h = (h ^ (h >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94D049BB133111EB);
    h ^= h >> 31;
    (h % 1_000_000) as f64 / 1_000_000.0
}

/// Euklidischer Rhythmus: verteilt `pulses` aktive Schläge so gleichmäßig wie
/// möglich über `steps` Steps (additive/Bresenham-Verteilung — für die hier
/// gebrauchten Muster äquivalent zum rekursiven Bjorklund-Algorithmus),
/// optional um `rotation` Steps verschoben. `pulses` wird auf `steps`
/// geklemmt. Geprüft gegen den Referenzfall E(3,8) = "x..x..x." (Tresillo,
/// s. `groove_tests::euclidean_three_in_eight_is_the_tresillo`).
fn euclidean_pattern(pulses: u32, steps: u32, rotation: u32) -> Vec<bool> {
    let steps = steps.max(1) as usize;
    let pulses = (pulses as usize).min(steps);
    if pulses == 0 {
        return vec![false; steps];
    }
    let mut pattern: Vec<bool> = (0..steps).map(|i| (i * pulses) % steps < pulses).collect();
    let r = rotation as usize % steps;
    pattern.rotate_left(r);
    pattern
}

fn compile_slots(
    slots_json: &serde_json::Value,
    blocks_json: &serde_json::Value,
    lane_channel: u8,
    cc_target: Option<CcTarget>,
) -> Vec<CBlock> {
    let slots: Vec<SlotJson> = serde_json::from_value(slots_json.clone()).unwrap_or_default();
    let blocks: Vec<serde_json::Value> =
        serde_json::from_value(blocks_json.clone()).unwrap_or_default();

    let mut out = Vec::new();
    for slot in slots {
        let Some(bv) = blocks.iter().find(|b| {
            b.get("id").and_then(|v| v.as_str()) == Some(slot.block_id.as_str())
        }) else {
            continue;
        };
        let Ok(block) = serde_json::from_value::<BlockJson>(bv.clone()) else {
            continue;
        };
        if let Some(cb) = compile_block(&block, &slot, lane_channel, &cc_target) {
            out.push(cb);
        }
    }
    out
}

fn compile_block(
    b: &BlockJson,
    slot: &SlotJson,
    lane_channel: u8,
    cc_target: &Option<CcTarget>,
) -> Option<CBlock> {
    let ppb = pulses_per_bar(&b.time_signature);
    let steps_per_bar = b.steps_per_bar.max(1);
    let total_steps = steps_per_bar * b.length_bars.max(1);
    let speed = if slot.speed > 0.0 { slot.speed } else { 1.0 };
    let base_pps = ppb as f64 / steps_per_bar as f64 / speed;
    let pulses_per_step = base_pps.round().max(1.0) as u32;
    let len_pulses = pulses_per_step * total_steps;
    // Loop-Anzahl: off = einmal (1), count = loopCount-mal, loop = endlos (0).
    let max_loops = match slot.loop_mode.as_str() {
        "loop" => 0,
        "count" => slot.loop_count.max(1),
        _ => 1,
    };
    let channel = lane_channel.clamp(1, 16);
    let transpose = slot.transpose;

    let kind = match b.kind.as_str() {
        "melody" => {
            let notes = b
                .notes
                .iter()
                .map(|n| CNote {
                    step: n.step,
                    len_steps: n.len_steps.max(MIN_NOTE_LEN_STEPS),
                    note: (n.note + transpose).clamp(0, 127) as u8,
                    vel: n.velocity.clamp(1, 127),
                    m: n.step_mod.compile(),
                })
                .collect();
            CKind::Melody(notes)
        }
        "beat" => {
            let mut steps: Vec<Vec<BeatHit>> = vec![Vec::new(); total_steps as usize];
            for line in &b.lines {
                if line.muted {
                    continue;
                }
                let note = (line.note as i32 + transpose).clamp(0, 127) as u8;
                let choke_group = line.choke_group;
                match line.euclid.as_ref().filter(|e| e.enabled) {
                    // Muster generieren statt der manuellen Step-Velocities —
                    // die bleiben trotzdem als Velocity-Quelle nutzbar (per
                    // Step-Index modulo Muster-Länge), nur das AN/AUS kommt
                    // jetzt aus dem euklidischen Muster.
                    Some(cfg) => {
                        let pattern = euclidean_pattern(cfg.pulses, cfg.steps, cfg.rotation);
                        let plen = pattern.len().max(1);
                        let slen = line.steps.len().max(1);
                        for i in 0..steps.len() {
                            if pattern[i % plen] {
                                let vel = line
                                    .steps
                                    .get(i % slen)
                                    .map(|s| s.velocity)
                                    .filter(|v| *v > 0)
                                    .unwrap_or(100);
                                steps[i].push(BeatHit { note, vel, m: StepMod::default(), choke_group });
                            }
                        }
                    }
                    None => {
                        for (i, s) in line.steps.iter().enumerate() {
                            if i < steps.len() && s.velocity > 0 {
                                steps[i].push(BeatHit {
                                    note,
                                    vel: s.velocity.clamp(1, 127),
                                    m: s.step_mod.compile(),
                                    choke_group,
                                });
                            }
                        }
                    }
                }
            }
            CKind::Beat(steps)
        }
        "cc" => CKind::Cc(CcAutomation {
            out_min: b.out_min.unwrap_or(0),
            out_max: b.out_max.unwrap_or(127),
            target: cc_target.clone(),
            destructive: b.destructive,
            layers: compile_cc_layers(&b.layers),
        }),
        // Akkord: jeder ChordEvent wird zu mehreren gleichzeitigen Noten am
        // selben Step — von da an identisch zu Melody.
        "chord" => {
            let notes = b
                .chords
                .iter()
                .flat_map(|c| {
                    let step = c.step;
                    let len = c.len_steps.max(1) as f32;
                    let vel = c.velocity.clamp(1, 127);
                    let m = c.step_mod.compile();
                    c.notes.iter().map(move |n| CNote {
                        step,
                        len_steps: len,
                        note: (n + transpose).clamp(0, 127) as u8,
                        vel,
                        m,
                    })
                })
                .collect();
            CKind::Chord(notes)
        }
        // Arp: Quadrate (`chordNotes`, Reihenfolge = Identität, Duplikate
        // erlaubt) + Melodie (`pattern`, Indizes darauf) vorab zu einer
        // Einzelnoten-Folge ausrollen.
        "arp" => {
            let squares: Vec<u8> = b
                .chord_notes
                .iter()
                .map(|n| (n + transpose).clamp(0, 127) as u8)
                .collect();
            let default_pattern: Vec<i32>;
            let pattern: &[i32] = match &b.pattern {
                Some(p) => p,
                None => {
                    default_pattern = (0..squares.len() as i32).collect();
                    &default_pattern
                }
            };
            // Tempo als Bruch in Steps: ratePulses → rp × stepsPerBar / pulsesPerBar,
            // sonst rateSteps ganzzahlig. Die Bruchteile werden unten zu
            // `micro_timing` innerhalb des Steps.
            let rate = match b.rate_pulses.filter(|&rp| rp > 0) {
                Some(rp) => (rp * steps_per_bar, ppb.max(1)),
                None => (b.rate_steps.max(1), 1),
            };
            let rate_steps = rate.0 as f32 / rate.1 as f32;
            let gate = match b.gate_pct {
                Some(pct) => rate_steps * (pct / 100.0).clamp(0.05, 1.0),
                // Eine Note länger als der Abstand zur nächsten würde sich
                // überlappen — bei gesetztem Tempo (`ratePulses`) auf den
                // Abstand begrenzen.
                None if b.rate_pulses.is_some_and(|rp| rp > 0) => (b.gate_steps.max(1) as f32).min(rate_steps),
                None => b.gate_steps.max(1) as f32,
            };
            CKind::Arp(build_arp_pattern(
                &squares,
                pattern,
                rate,
                gate,
                b.swing.unwrap_or(0.0).clamp(0.0, 1.0),
                b.step_repeats.as_deref().unwrap_or(&[]),
                (rate_steps as f64 * base_pps) as f32,
                b.velocity.clamp(1, 127),
                total_steps,
            ))
        }
        // Walker: Nodes aus der JSON in Laufzeit-Zustand wandeln (Positionen
        // starten an `startNote` — echte Wanderung/Übernahme aus einem
        // vorherigen Rebuild passiert erst in `Engine::rebuild`, das diese
        // frisch kompilierten Nodes ggf. durch die alten ersetzt), dann wie
        // beim Arp einmal zu einem Playback-Muster backen.
        "walker" => {
            let border_low = (b.border_low + transpose).clamp(0, 127);
            let border_high = (b.border_high + transpose).clamp(0, 127);
            let mut nodes: Vec<WalkerNodeState> = b
                .nodes
                .iter()
                .map(|n| WalkerNodeState {
                    id: n.id.clone(),
                    current_pitch: (n.start_note + transpose).clamp(border_low, border_high),
                    direction: if n.start_direction == "down" { -1 } else { 1 },
                    // Erst nach einem vollen Intervall die erste Bewegung
                    // versuchen (nicht sofort bei Bar 0) — bei einer
                    // laufenden Lane übernimmt `Engine::rebuild` ohnehin den
                    // echten Fortschritt der vorherigen Kompilierung.
                    next_move_bar: n.interval_bars.max(1) as u64,
                    step_semitones: n.step_semitones.max(1),
                    interval_bars: n.interval_bars.max(1),
                    mode: if n.mode == "random" { WalkerMode::Random } else { WalkerMode::Sequential },
                })
                .collect();
            // Aufsteigend halten — die Reihenfolge IST die Nachbarschaft für
            // die Kollisionsprüfung in `advance_walkers`.
            nodes.sort_by_key(|n| n.current_pitch);
            let pool: Vec<u8> = nodes.iter().map(|n| n.current_pitch as u8).collect();
            let notes = build_note_sequence(
                &pool,
                &b.style,
                b.rate_steps.max(1),
                b.gate_steps.max(1),
                b.velocity.clamp(1, 127),
                total_steps,
                None,
                0,
            );
            CKind::Walker(WalkerRuntime {
                border_low,
                border_high,
                nodes,
                style: b.style.clone(),
                gate_steps: b.gate_steps.max(1),
                rate_steps: b.rate_steps.max(1),
                velocity: b.velocity.clamp(1, 127),
                total_steps,
                notes,
            })
        }
        _ => return None,
    };

    Some(CBlock {
        slot_id: slot.id.clone(),
        block_id: slot.block_id.clone(),
        pulses_per_step,
        len_pulses,
        ppb,
        max_loops,
        channel,
        kind,
    })
}

/// Löst Ziel (Port/Kanal, bei CC auch das Ziel-Knob-CC) für die Baustein-
/// Vorschau auf und kompiliert den Baustein frisch aus der Bibliothek — vom
/// gemeinsam genutzten Code von `Engine::start_block_preview` (frischer Start)
/// UND `Engine::refresh_preview` (Neukompilat bei Live-Edits, Position bleibt
/// stehen). Dieselbe Regel wie `block.previewNote`/`block_preview_target` in
/// ws.rs: bevorzugt eine Lane, die den Baustein wirklich enthält, sonst die
/// erste Lane derselben Rolle, sonst irgendeine.
fn resolve_and_compile_preview(
    project: &Project,
    block_id: &str,
    looping: bool,
) -> Result<(String, CBlock), String> {
    let blocks = project.blocks.as_array().map(|a| a.as_slice()).unwrap_or(&[]);
    let block_json = blocks
        .iter()
        .find(|b| b.get("id").and_then(|v| v.as_str()) == Some(block_id))
        .ok_or_else(|| "This block no longer exists.".to_string())?;
    let block_type = block_json.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if !matches!(block_type, "melody" | "beat" | "cc" | "chord" | "arp" | "walker") {
        return Err(format!("Preview isn't supported for {block_type} blocks yet."));
    }

    let mut found: Option<(&Device, &Lane)> = None;
    let mut same_role: Option<(&Device, &Lane)> = None;
    let mut any: Option<(&Device, &Lane)> = None;
    'outer: for dev in &project.devices {
        for lane in &dev.lanes {
            if any.is_none() {
                any = Some((dev, lane));
            }
            if same_role.is_none() && lane.role == block_type {
                same_role = Some((dev, lane));
            }
            if lane
                .slots
                .as_array()
                .is_some_and(|s| s.iter().any(|slot| slot.get("blockId").and_then(|v| v.as_str()) == Some(block_id)))
            {
                found = Some((dev, lane));
                break 'outer;
            }
        }
    }
    let (dev, lane) = found
        .or(same_role)
        .or(any)
        .ok_or_else(|| "No device/lane set up yet to preview through.".to_string())?;
    if dev.midi_out_port.is_empty() {
        return Err(format!("\"{}\" has no MIDI output port set.", dev.name));
    }
    let channel = lane.channel.clamp(1, 16);
    let cc_target = if block_type == "cc" {
        let target = resolve_cc_target(&lane.cc_control_id, dev, channel, &project.controls);
        if target.is_none() {
            return Err(format!("Lane \"{}\" has no CC target knob set yet.", lane.name));
        }
        target
    } else {
        None
    };

    let block: BlockJson =
        serde_json::from_value(block_json.clone()).map_err(|_| "Could not read this block.".to_string())?;
    let slot = SlotJson {
        id: String::new(),
        block_id: block_id.to_string(),
        transpose: 0,
        speed: 1.0,
        loop_mode: if looping { "loop".to_string() } else { String::new() },
        loop_count: 0,
    };
    let cb = compile_block(&block, &slot, channel, &cc_target).ok_or_else(|| "Could not compile this block.".to_string())?;
    Ok((dev.midi_out_port.clone(), cb))
}

/// Verschiebt `step` um `drift_steps * loops_done` Steps, gewrappt modulo
/// `total_steps` — die Loop-für-Loop-Bewegung eines driftenden Hits
/// (s. `StepMod.drift_steps`). `drift_steps == 0` gibt `step` unverändert
/// zurück (kein Drift, wie zuvor).
fn drifted_step(step: u32, drift_steps: i32, loops_done: u32, total_steps: u32) -> u32 {
    if drift_steps == 0 {
        return step;
    }
    let total = total_steps.max(1) as i64;
    let shifted = step as i64 + drift_steps as i64 * loops_done as i64;
    shifted.rem_euclid(total) as u32
}

/// Rollt eine Arp-Melodie aus: alle `rate` Steps (Bruch `(Zähler, Nenner)`, auch
/// kleiner als 1 für "schneller als ein Step") der nächste Eintrag von
/// `pattern` (Index in `squares`, außerhalb/negativ = Pause), je `gate_steps`
/// lang, die Melodie wiederholt sich, bis `total_steps` voll ist. Mit
/// `repeats[Stelle]` > 1 schlägt diese Stelle mehrfach an (s. unten; fehlt der
/// Eintrag = 1). Liegt eine
/// Stelle zwischen zwei Steps, gehört sie zum Step davor und wird über
/// `StepMod.micro_timing` (Bruchteil eines Steps später) verschoben. Die
/// Tonhöhe wird hier aufgelöst — beim nächsten Rebuild (jede Projekt-
/// Änderung, auch während des Spielens) kommt sie also frisch aus den Quadraten.
fn build_arp_pattern(
    squares: &[u8],
    pattern: &[i32],
    rate: (u32, u32),
    gate_steps: f32,
    swing: f32,
    repeats: &[u32],
    slot_pulses: f32,
    vel: u8,
    total_steps: u32,
) -> Vec<CNote> {
    if pattern.is_empty() || rate.0 == 0 || rate.1 == 0 {
        return Vec::new();
    }
    // Swing: jede zweite Stelle (i ungerade) um `swing` × halber Abstand
    // später. Rechnung in Einheiten von 1/(den × SCALE) Steps, damit sie exakt
    // bleibt (swing in Promille).
    // 252000 = kgV(2000, 1..=10): auch die Wiederholungs-Teiler (bis 10) gehen
    // ohne Rest auf.
    const SCALE: u64 = 252_000;
    let (num, den) = (rate.0 as u64, rate.1 as u64);
    let swing_pm = (swing.clamp(0.0, 1.0) * 1000.0).round() as u64;
    let unit = den * SCALE;
    let end = total_steps as u64 * den;
    let mut out = Vec::new();
    let mut i = 0usize;
    loop {
        let at = i as u64 * num; // Position in 1/den Steps (ungeswingt)
        if at >= end {
            break;
        }
        let delay = if i % 2 == 1 { num * swing_pm * (SCALE / 2000) } else { 0 }; // in 1/unit Steps
        // Hinter das Loop-Ende wandern lassen wäre ein Wrap — stattdessen am Ende festhalten.
        let at_swung = (at * SCALE + delay).min(end * SCALE - 1);
        let idx = pattern[i % pattern.len()];
        if let Some(&note) = usize::try_from(idx).ok().and_then(|k| squares.get(k)) {
            // Platz bis zur nächsten (ungeswingten) Stelle, in 1/unit Steps: die
            // verzögerte Note darf sie nicht überlappen.
            let avail = num * SCALE - delay;
            // Wiederholungen: gleichmäßig über den Platz verteilt, das Gate
            // gilt je Anschlag. Die Engine rastet auf ganze Pulse — mehr
            // Anschläge als Pulse im Platz würden aufeinanderfallen.
            let pulses_avail = slot_pulses * avail as f32 / (num * SCALE) as f32;
            let wanted = repeats.get(i % pattern.len()).copied().unwrap_or(1).clamp(1, MAX_ARP_REPEATS);
            let hits = u64::from(wanted.min((pulses_avail.floor() as u32).max(1)));
            // Ohne Swing/Wiederholung bleibt die Länge unangetastet (auch
            // länger als der Abstand = legato).
            let len_steps = if delay > 0 || hits > 1 { gate_steps.min(avail as f32 / unit as f32) } else { gate_steps };
            for k in 0..hits {
                let at_hit = (at_swung + avail * k / hits).min(end * SCALE - 1);
                out.push(CNote {
                    step: (at_hit / unit) as u32,
                    len_steps: len_steps / hits as f32,
                    note,
                    vel,
                    m: StepMod { micro_timing: (at_hit % unit) as f32 / unit as f32, ..StepMod::default() },
                });
            }
        }
        i += 1;
    }
    out
}

/// Rollt einen Notenvorrat (Arp-Notenvorrat ODER die aktuellen Tonhöhen eines
/// Walker-Bausteins) in eine feste Einzelnoten-Folge aus: alle `rate_steps`
/// Steps die nächste Note laut `style`, je `gate_steps` lang, bis
/// `total_steps` voll ist. Vorab statt zur Laufzeit, damit der Rest der
/// Engine sie wie eine gewöhnliche Melodie behandelt. `"chord"`/`"rollUp"`/
/// `"rollDown"` delegieren an `build_chord_sequence` (mehrere Noten pro Step
/// statt einer Folge).
///
/// `drift_index`/`drift_amount` (nur Arp, Walker übergibt `None`/`0`): die
/// `drift_index`-te Note JEDES Durchlaufs durch den Vorrat (0-basiert)
/// bekommt `drift_amount` Steps Drift (s. `StepMod.drift_steps`) — sie
/// wandert dadurch Loop für Loop über das Stepraster, während der Rest
/// stehen bleibt ("crooked" Phasing).
fn build_note_sequence(
    pool: &[u8],
    style: &str,
    rate_steps: u32,
    gate_steps: u32,
    vel: u8,
    total_steps: u32,
    drift_index: Option<usize>,
    drift_amount: i32,
) -> Vec<CNote> {
    if pool.is_empty() {
        return Vec::new();
    }
    if matches!(style, "chord" | "rollUp" | "rollDown") {
        return build_chord_sequence(pool, style, rate_steps, gate_steps, vel, total_steps);
    }
    // Index-Reihenfolge EINES Durchlaufs durch den Vorrat.
    let order: Vec<usize> = match style {
        "down" => (0..pool.len()).rev().collect(),
        "downUp" if pool.len() > 2 => (0..pool.len())
            .rev()
            .chain(1..pool.len() - 1)
            .collect(),
        "downUp" => (0..pool.len()).rev().collect(),
        "upDown" if pool.len() > 2 => (0..pool.len())
            .chain((1..pool.len() - 1).rev())
            .collect(),
        // "up" | "asPlayed" | "upDown" (≤2 Noten) | Unbekanntes: Vorrat wie
        // gespeichert. „asPlayed" ist die Speicherreihenfolge, weil es beim
        // Sequencer-Baustein kein Live-Anschlagen gibt.
        _ => (0..pool.len()).collect(),
    };
    let random = style == "random";
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut step = 0u32;
    while step < total_steps {
        let idx = if random {
            // Aus dem Step abgeleitet, nicht aus einem Thread-RNG: derselbe
            // Baustein klingt bei jedem Loop gleich und der Audiopfad bleibt
            // deterministisch.
            let h = (step as u64)
                .wrapping_mul(2654435761)
                .wrapping_add(0x9E3779B9);
            (h % pool.len() as u64) as usize
        } else {
            order[i % order.len()]
        };
        let cycle_pos = i % order.len();
        let drift_steps = if drift_index == Some(cycle_pos) { drift_amount } else { 0 };
        out.push(CNote {
            step,
            len_steps: gate_steps as f32,
            note: pool[idx],
            vel,
            m: StepMod { drift_steps, ..StepMod::default() },
        });
        i += 1;
        step += rate_steps;
    }
    out
}

/// `"chord"`/`"rollUp"`/`"rollDown"`: statt einer Einzelnoten-Folge klingen
/// pro `rate_steps`-Fenster ALLE Noten des Vorrats zusammen — bei den
/// Roll-Varianten leicht gegeneinander versetzt (Strum) über
/// `StepMod.micro_timing` statt echtem Step-Versatz, damit sie trotzdem im
/// selben Gate-Fenster liegen und gemeinsam als EIN Anschlag zählen.
fn build_chord_sequence(
    pool: &[u8],
    style: &str,
    rate_steps: u32,
    gate_steps: u32,
    vel: u8,
    total_steps: u32,
) -> Vec<CNote> {
    let n = pool.len().max(1);
    let mut out = Vec::new();
    let mut step = 0u32;
    while step < total_steps {
        for (i, &note) in pool.iter().enumerate() {
            let micro_timing = match style {
                "rollUp" => (i as f32 / n as f32) * 0.5,
                "rollDown" => ((n - 1 - i) as f32 / n as f32) * 0.5,
                _ => 0.0,
            };
            out.push(CNote {
                step,
                len_steps: gate_steps as f32,
                note,
                vel,
                m: StepMod { micro_timing, ..StepMod::default() },
            });
        }
        step += rate_steps;
    }
    out
}

/// Löst `Lane.ccControlId` → `LiveControl` (aus `Project.controls`) → Ziel auf.
/// `None`, wenn kein Knob gewählt ist, das Control kein `kind:"knob"` ist, sein
/// Mapping kein CC ist oder es zu einem ANDEREN Device gehört als die Lane —
/// die Lane spielt dann stumm (wie ein Control ohne Zuordnung, s.
/// `warn_no_mapping`/`warn_no_device` in ws.rs für das Live-Control-Pendant).
///
/// Die Device-Prüfung ist die „nur verbundene CCs"-Regel im Playback: die UI
/// bietet ohnehin nur Knobs dieses Devices an, aber ein Umziehen/Löschen des
/// Knobs darf nicht dazu führen, dass eine Lane still auf ein fremdes Gerät
/// sendet.
///
/// Vom Knob kommt NUR die CC-Nummer („welcher Parameter"). Port und Kanal
/// kommen wie bei jeder anderen Lane von Lane/Device („welches Instrument") —
/// nicht aus dem Mapping des Knobs. Dessen Kanal ist der, auf dem das Gerät beim
/// MIDI-Learn gesendet hat; weicht der vom Empfangskanal ab, ging die Automation
/// unsichtbar ins Leere, weil in der Lane-Zeile nirgends ein Kanal stand.
fn resolve_cc_target(
    cc_control_id: &Option<String>,
    dev: &Device,
    lane_channel: u8,
    controls: &serde_json::Value,
) -> Option<CcTarget> {
    let id = cc_control_id.as_ref()?;
    let ctrl = controls
        .as_array()?
        .iter()
        .find(|c| c.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))?;
    if ctrl.get("kind").and_then(|v| v.as_str()) != Some("knob") {
        return None;
    }
    if ctrl.get("deviceId").and_then(|v| v.as_str()) != Some(dev.id.as_str()) {
        return None;
    }
    let map = ctrl.get("mapping")?;
    if map.get("kind").and_then(|v| v.as_str())? != "cc" {
        return None;
    }
    let cc_number = (map.get("number").and_then(|v| v.as_u64()).unwrap_or(0) as u8).min(127);
    let rest_value = (ctrl.get("value").and_then(|v| v.as_u64()).unwrap_or(0) as u8).min(127);
    Some(CcTarget {
        port: dev.midi_out_port.clone(),
        channel: lane_channel.clamp(1, 16),
        cc_number,
        control_id: id.clone(),
        rest_value,
    })
}

/// Parst die rohen `layers` (aus dem CC-Baustein-JSON) einmal beim Rebuild in
/// die kompilierte Repräsentation (siehe `CcLayerCompiled`).
fn compile_cc_layers(raw: &[serde_json::Value]) -> Vec<CcLayerCompiled> {
    raw.iter().filter_map(compile_cc_layer).collect()
}

fn compile_cc_layer(v: &serde_json::Value) -> Option<CcLayerCompiled> {
    let kind = v.get("kind").and_then(|x| x.as_str())?;
    let enabled = v.get("enabled").and_then(|x| x.as_bool()).unwrap_or(true);
    let combine = v.get("combine").and_then(|x| x.as_str()).unwrap_or("add").to_string();
    let depth = v.get("depth").and_then(|x| x.as_f64()).unwrap_or(1.0);
    let offset = v.get("offset").and_then(|x| x.as_f64()).unwrap_or(0.0);
    match kind {
        "lfo" => Some(CcLayerCompiled::Lfo {
            enabled,
            combine,
            depth,
            offset,
            waveform: v.get("waveform").and_then(|x| x.as_str()).unwrap_or("sine").to_string(),
            rate_mode: v.get("rateMode").and_then(|x| x.as_str()).unwrap_or("bars").to_string(),
            rate_mult: v
                .get("rateMult")
                .and_then(|x| x.as_f64())
                .or_else(|| v.get("rateBars").and_then(|x| x.as_f64()).map(|b| 1.0 / b.max(0.0001)))
                .unwrap_or(1.0)
                .clamp(0.001, 512.0),
            rate_hz: v.get("rateHz").and_then(|x| x.as_f64()).unwrap_or(1.0).max(0.0001),
            phase: v.get("phase").and_then(|x| x.as_f64()).unwrap_or(0.0),
            shape: v
                .get("shape")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().filter_map(|n| n.as_f64()).map(|n| n.clamp(0.0, 1.0)).collect())
                .unwrap_or_default(),
            rate_key_track: v.get("rateKeyTrack").and_then(|x| x.as_f64()).unwrap_or(0.0),
        }),
        "envelope" => {
            let mut points: Vec<(u32, f64)> = v
                .get("points")
                .and_then(|x| x.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|p| {
                            let step = p.get("step")?.as_u64()? as u32;
                            let val = p.get("value")?.as_f64()?;
                            Some((step, val))
                        })
                        .collect()
                })
                .unwrap_or_default();
            points.sort_by_key(|(s, _)| *s);
            Some(CcLayerCompiled::Envelope { enabled, combine, depth, offset, points })
        }
        "ramp" => Some(CcLayerCompiled::Ramp {
            enabled,
            combine,
            depth,
            offset,
            from: v.get("from").and_then(|x| x.as_f64()).unwrap_or(0.0),
            to: v.get("to").and_then(|x| x.as_f64()).unwrap_or(1.0),
        }),
        "random" => Some(CcLayerCompiled::Random {
            enabled,
            combine,
            depth,
            offset,
            every_steps: (v.get("everySteps").and_then(|x| x.as_u64()).unwrap_or(1) as u32).max(1),
            smooth: v.get("smooth").and_then(|x| x.as_bool()).unwrap_or(false),
        }),
        "stepped" => {
            let values = v
                .get("values")
                .and_then(|x| x.as_array())
                .map(|arr| arr.iter().map(|n| n.as_f64().unwrap_or(0.0)).collect())
                .unwrap_or_default();
            Some(CcLayerCompiled::Stepped { enabled, combine, depth, offset, values })
        }
        _ => None,
    }
}

#[cfg(test)]
mod keytrack_starts_tests {
    use super::*;

    /// Baut ein Mini-Projekt: eine Melodie-Lane mit einer Note bei Step 0
    /// (Länge 1 Step), und eine "hold"-CC-Lane, die diese Melodie-Lane als
    /// Keytrack-Quelle MIT `keytrack_source_starts` gewählt hat.
    fn project_with_melody_driven_cc_hold() -> (Project, String, String) {
        let mut project = Project::new("t");
        let mut device = Device::new("dev".to_string(), "port".to_string());

        let mut melody = Lane::new("melody", "Melody".to_string());
        melody.slots = serde_json::json!([{ "id": "ms1", "blockId": "mb" }]);

        let mut cc = Lane::new("cc", "CC".to_string());
        cc.play_mode = "hold".to_string();
        cc.keytrack_source_lane_id = Some(melody.id.clone());
        cc.keytrack_source_starts = true;
        cc.slots = serde_json::json!([{ "id": "cs1", "blockId": "cb" }]);

        let melody_id = melody.id.clone();
        let cc_id = cc.id.clone();
        device.lanes.push(melody);
        device.lanes.push(cc);
        project.devices.push(device);
        project.blocks = serde_json::json!([
            {
                "id": "mb",
                "type": "melody",
                "lengthBars": 1,
                "stepsPerBar": 16,
                "notes": [{ "step": 0, "lengthSteps": 1, "note": 64, "velocity": 100 }],
            },
            { "id": "cb", "type": "cc", "layers": [] },
        ]);
        (project, melody_id, cc_id)
    }

    fn is_running(engine: &Engine, lane_id: &str) -> bool {
        let idx = engine.lanes.iter().position(|l| l.id == lane_id).unwrap();
        engine.playback[idx].running
    }

    /// Eine Note der Keytrack-Quelle muss die "hold"-CC-Lane starten (nicht
    /// nur ihre `trigger_note` setzen) — genau das Verhalten, das bisher nur
    /// ein externer MIDI-Trigger (`press_slot`) auslösen konnte.
    #[test]
    fn keytrack_source_starts_opens_the_hold_gate() {
        let (project, _melody_id, cc_id) = project_with_melody_driven_cc_hold();
        let mut engine = Engine::new();
        engine.rebuild_if_needed(&project, 1);

        assert!(!is_running(&engine, &cc_id), "vor der ersten Note noch stumm");
        engine.on_pulse(0, 0.02); // Step 0: Note-On der Melodie
        assert!(is_running(&engine, &cc_id), "Note-On muss die Hold-Lane öffnen");
    }

    /// Endet die auslösende Note (hier nach 1 Step = 6 Pulse bei 16 Steps/Takt),
    /// muss die Hold-Lane wieder losgelassen werden — wie ein Note-Off bei
    /// einem externen MIDI-Trigger.
    #[test]
    fn keytrack_source_starts_closes_the_gate_on_note_end() {
        let (project, _melody_id, cc_id) = project_with_melody_driven_cc_hold();
        let mut engine = Engine::new();
        engine.rebuild_if_needed(&project, 1);

        for pulse in 0..6 {
            engine.on_pulse(pulse, 0.02);
        }
        assert!(is_running(&engine, &cc_id), "noch innerhalb der Notenlänge");
        engine.on_pulse(6, 0.02); // Note-Ende erreicht
        assert!(!is_running(&engine, &cc_id), "nach Notenende muss die Lane wieder stumm sein");
    }

    /// Bloßes Keytrack (ohne `keytrack_source_starts`) darf die Hold-Lane
    /// weiterhin NICHT starten — die Regression, die den Bug-Report auslöste:
    /// nur die Rate folgt der Melodie, geklungen hat es nie, weil nichts das
    /// Gate je öffnete.
    #[test]
    fn keytrack_without_starts_leaves_the_hold_gate_closed() {
        let (mut project, _melody_id, cc_id) = project_with_melody_driven_cc_hold();
        {
            let cc = project.devices[0].lanes.iter_mut().find(|l| l.id == cc_id).unwrap();
            cc.keytrack_source_starts = false;
        }
        let mut engine = Engine::new();
        engine.rebuild_if_needed(&project, 1);

        engine.on_pulse(0, 0.02);
        assert!(!is_running(&engine, &cc_id), "ohne `starts` bleibt es beim reinen Keytrack");
    }
}

#[cfg(test)]
mod keytrack_tests {
    use super::*;

    fn ctx(trigger_note: Option<u8>, elapsed_secs: f64) -> CcEvalCtx {
        CcEvalCtx {
            step_pos: 0.0,
            step_index: 0,
            global_step_pos: 0.0,
            pos: 0,
            len_pulses: 96,
            global_pulse: 0,
            ppb: 96,
            elapsed_secs,
            trigger_note,
        }
    }

    /// Direkter Test der reinen Rate-Formel aus `CcLayerCompiled::eval` (Hz-Modus,
    /// unabhängig vom MIDI-Ein-/Ausgang): eine Oktave über Note 60 muss bei
    /// `rate_key_track = 1.0` die Rate verdoppeln und damit einen anderen
    /// Momentanwert liefern als ohne Key-Tracking (dieselbe Note 60) oder eine
    /// Oktave darunter.
    #[test]
    fn keytrack_changes_lfo_phase_with_trigger_note() {
        let layer = CcLayerCompiled::Lfo {
            enabled: true,
            combine: "add".into(),
            depth: 1.0,
            offset: 0.0,
            waveform: "sawUp".into(), // linear in der Phase, am einfachsten zu vergleichen
            rate_mode: "hz".into(),
            rate_mult: 1.0,
            rate_hz: 1.0,
            phase: 0.0,
            shape: vec![],
            rate_key_track: 1.0,
        };
        let at = |note: Option<u8>| layer.eval(&ctx(note, 0.37));

        let base = at(Some(60)); // kt = 2^0 = 1
        let octave_up = at(Some(72)); // kt = 2^1 = 2 → doppelte Rate
        let no_note = at(None); // kein Trigger → kt = 1, wie Note 60

        assert_ne!(base, octave_up, "eine Oktave höher muss die LFO-Phase anders treffen");
        assert_eq!(base, no_note, "ohne Trigger-Note verhält sich Key-Track wie Note 60 (kt=1)");
    }

    /// `rate_key_track = 0` (aus) muss die Note komplett ignorieren — sonst
    /// könnte ein Vorzeichen-/Rundungsfehler nur bei genau diesem Wert zufällig
    /// nicht auffallen.
    #[test]
    fn keytrack_off_ignores_trigger_note() {
        let layer = CcLayerCompiled::Lfo {
            enabled: true,
            combine: "add".into(),
            depth: 1.0,
            offset: 0.0,
            waveform: "sawUp".into(),
            rate_mode: "hz".into(),
            rate_mult: 1.0,
            rate_hz: 1.0,
            phase: 0.0,
            shape: vec![],
            rate_key_track: 0.0,
        };
        let low = layer.eval(&ctx(Some(24), 0.37));
        let high = layer.eval(&ctx(Some(96), 0.37));
        assert_eq!(low, high, "rate_key_track = 0 muss die Rate unabhängig von der Note halten");
    }

    fn ctx_at(global_pulse: u64) -> CcEvalCtx {
        CcEvalCtx { global_pulse, ..ctx(None, 0.0) }
    }

    fn synced_saw(rate_mult: f64) -> CcLayerCompiled {
        CcLayerCompiled::Lfo {
            enabled: true,
            combine: "add".into(),
            depth: 1.0,
            offset: 0.0,
            waveform: "sawUp".into(),
            rate_mode: "bars".into(),
            rate_mult,
            rate_hz: 1.0,
            phase: 0.0,
            shape: vec![],
            rate_key_track: 0.0,
        }
    }

    /// ×2 = zwei Zyklen pro Takt: nach einem Viertel Takt steht die Säge bei 0.5,
    /// bei ×0.5 (ein Zyklus über zwei Takte) erst bei 0.125.
    #[test]
    fn rate_multiplier_scales_cycles_per_bar() {
        let quarter_bar = 24; // ppb = 96 in ctx()
        assert!((synced_saw(1.0).eval(&ctx_at(quarter_bar)) - 0.25).abs() < 1e-9);
        assert!((synced_saw(2.0).eval(&ctx_at(quarter_bar)) - 0.5).abs() < 1e-9);
        assert!((synced_saw(0.5).eval(&ctx_at(quarter_bar)) - 0.125).abs() < 1e-9);
        assert!((synced_saw(3.0).eval(&ctx_at(32)) - 0.0).abs() < 1e-9, "3 Zyklen/Takt: nach 1/3 Takt wieder am Anfang");
    }

    /// Ältere Layer kennen nur `rateBars` — das muss weiter dieselbe Geschwindigkeit
    /// ergeben (rateBars 4 = ×0.25), und `rateMult` hat Vorrang.
    #[test]
    fn compile_falls_back_from_rate_bars_to_multiplier() {
        let rate = |v: serde_json::Value| match compile_cc_layer(&v) {
            Some(CcLayerCompiled::Lfo { rate_mult, .. }) => rate_mult,
            _ => panic!("kein LFO"),
        };
        assert!((rate(serde_json::json!({"kind":"lfo","rateBars":4.0})) - 0.25).abs() < 1e-9);
        assert!((rate(serde_json::json!({"kind":"lfo","rateBars":4.0,"rateMult":3.0})) - 3.0).abs() < 1e-9);
        assert!((rate(serde_json::json!({"kind":"lfo"})) - 1.0).abs() < 1e-9);
    }

    /// Gezeichnete Kontur: trifft die Stützwerte, interpoliert dazwischen und
    /// läuft am Zyklusende wieder in den ersten Wert (keine Lücke, kein Panic).
    #[test]
    fn custom_shape_interpolates_and_wraps() {
        let shape = [0.0, 1.0, 0.0, 0.5];
        assert_eq!(eval_shape(&shape, 0.0), 0.0);
        assert_eq!(eval_shape(&shape, 0.25), 1.0);
        assert!((eval_shape(&shape, 0.125) - 0.5).abs() < 1e-9);
        assert!((eval_shape(&shape, 0.875) - 0.25).abs() < 1e-9, "zwischen letztem und erstem Wert");
        assert_eq!(eval_shape(&shape, 1.25), eval_shape(&shape, 0.25), "periodisch");
        assert_eq!(eval_shape(&shape, -0.75), eval_shape(&shape, 0.25), "negative Phase");
        assert_eq!(eval_shape(&[], 0.3), 0.5);
        assert_eq!(eval_shape(&[0.7], 0.9), 0.7);
    }
}

#[cfg(test)]
mod groove_tests {
    use super::*;

    /// Klassiker E(3,8) — der "Tresillo"-Rhythmus (Kuba/Flamenco/Reggaeton) —
    /// muss exakt auf x..x..x. fallen, das gängige Referenzmuster für
    /// euklidische Rhythmus-Generatoren.
    #[test]
    fn euclidean_three_in_eight_is_the_tresillo() {
        let pattern = euclidean_pattern(3, 8, 0);
        assert_eq!(pattern, vec![true, false, false, true, false, false, true, false]);
    }

    /// 0 Pulse → alles aus (kein Off-by-one/Div-by-zero); mehr Pulse als
    /// Steps wird auf "alles an" geklemmt statt zu crashen.
    #[test]
    fn euclidean_edge_cases_dont_panic() {
        assert_eq!(euclidean_pattern(0, 8, 0), vec![false; 8]);
        assert_eq!(euclidean_pattern(9, 8, 0), vec![true; 8]);
        assert_eq!(euclidean_pattern(3, 8, 8), euclidean_pattern(3, 8, 0), "Rotation um die volle Länge = keine Rotation");
    }

    /// Rotation verschiebt das Muster zyklisch, ändert aber nicht seine
    /// Pulsanzahl.
    #[test]
    fn euclidean_rotation_shifts_without_changing_pulse_count() {
        let base = euclidean_pattern(3, 8, 0);
        let rotated = euclidean_pattern(3, 8, 3);
        assert_eq!(rotated.iter().filter(|b| **b).count(), 3);
        assert_ne!(base, rotated);
        assert_eq!(rotated, vec![true, false, false, true, false, true, false, false]);
    }

    /// `pseudo_rand` muss in [0, 1) bleiben und für verschiedene Seeds streuen
    /// (kein entarteter Fall, der immer denselben Wert liefert).
    #[test]
    fn pseudo_rand_stays_in_unit_range_and_varies() {
        let vals: Vec<f64> = (0..100).map(pseudo_rand).collect();
        assert!(vals.iter().all(|v| (0.0..1.0).contains(v)));
        assert!(vals.windows(2).any(|w| w[0] != w[1]), "sollte nicht immer denselben Wert liefern");
    }

    /// `StepMod::default()` (Arp/Euklid-generierte Hits ohne eigene
    /// Modulation) muss "immer spielen, kein Ratchet, kein Nudge" bedeuten.
    #[test]
    fn default_step_mod_is_neutral() {
        let m = StepMod::default();
        assert_eq!(m.probability, None);
        assert_eq!(m.ratchet.max(1), 1);
        assert_eq!(m.micro_timing, 0.0);
        assert_eq!(m.drift_steps, 0);
    }

    /// `drift_steps == 0` (der Default) muss `step` unangetastet lassen, egal
    /// wie oft der Block schon gelaufen ist — sonst würde jeder bestehende
    /// Arp/Melody/Chord-Baustein plötzlich anders klingen.
    #[test]
    fn no_drift_leaves_step_unchanged_across_loops() {
        for loops_done in 0..5 {
            assert_eq!(drifted_step(3, 0, loops_done, 16), 3);
        }
    }

    /// Mit Drift wandert der Hit pro Loop um `drift_steps` weiter und wrapt
    /// modulo der Blocklänge — Grundlage des "crooked" Arp-Phasings: nach
    /// `total_steps / drift_steps` Loops ist er wieder am Ausgangs-Step.
    #[test]
    fn drift_advances_by_amount_per_loop_and_wraps() {
        // step 0, +3 Steps/Loop, 16 Steps lang.
        assert_eq!(drifted_step(0, 3, 0, 16), 0);
        assert_eq!(drifted_step(0, 3, 1, 16), 3);
        assert_eq!(drifted_step(0, 3, 2, 16), 6);
        // 5 * 3 = 15 < 16, noch kein Wrap.
        assert_eq!(drifted_step(0, 3, 5, 16), 15);
        // 6 * 3 = 18 -> wrapt auf 18 % 16 = 2.
        assert_eq!(drifted_step(0, 3, 6, 16), 2);
    }

    /// Negativer Drift läuft rückwärts und muss trotzdem im positiven
    /// Step-Bereich landen (kein negativer Step-Index).
    #[test]
    fn negative_drift_wraps_into_positive_range() {
        assert_eq!(drifted_step(1, -1, 1, 16), 0);
        assert_eq!(drifted_step(1, -1, 2, 16), 15);
    }

    /// `build_note_sequence` darf nur die per `drift_index` ausgewählte Note
    /// EINES Durchlaufs mit Drift versehen — alle anderen bleiben bei 0,
    /// sonst würde das ganze Arp statt eines einzelnen Nodes wandern.
    #[test]
    fn build_arp_drifts_only_the_selected_note_in_each_pass() {
        // Pool aus 3 Noten, up, rate 1, gate 1 -> 3 Noten pro Durchlauf, 2
        // Durchläufe über 6 Steps. drift_index=1 -> die 2. Note jedes
        // Durchlaufs (Steps 1 und 4) driftet, die anderen nicht.
        let notes = build_note_sequence(&[60, 64, 67], "up", 1, 1, 100, 6, Some(1), 2);
        assert_eq!(notes.len(), 6);
        for n in &notes {
            let expected = if n.step == 1 || n.step == 4 { 2 } else { 0 };
            assert_eq!(n.m.drift_steps, expected, "step {} hat falschen Drift", n.step);
        }
    }

    /// `drift_index: None` (kein Feld gesetzt) darf gar keine Note driften
    /// lassen — Bausteine ohne Drift-Konfiguration klingen wie vorher.
    #[test]
    fn build_arp_without_drift_index_drifts_nothing() {
        let notes = build_note_sequence(&[60, 64, 67], "up", 1, 1, 100, 6, None, 5);
        assert!(notes.iter().all(|n| n.m.drift_steps == 0));
    }

    /// Arp-Melodie: Verweise auf Quadrate, Pause bei -1/ungültigem Index, die
    /// Melodie wiederholt sich über die Blocklänge. Dasselbe Quadrat an mehreren
    /// Stellen = dieselbe Tonhöhe; ändert sich das Quadrat, ändern sich alle.
    #[test]
    fn arp_pattern_resolves_squares_and_loops() {
        let pitches = |squares: &[u8]| -> Vec<(u32, u8)> {
            build_arp_pattern(squares, &[0, 1, 0, -1, 7], (2, 1), 1.0, 0.0, &[], 12.0, 100, 12)
                .iter()
                .map(|n| (n.step, n.note))
                .collect()
        };
        // Index 7 existiert nicht -> Pause wie -1. 6 Slots * rate 2 = 12 Steps:
        // Slots 0..5 = [0,1,0,-1,7,0].
        assert_eq!(pitches(&[60, 64]), vec![(0, 60), (2, 64), (4, 60), (10, 60)]);
        // Quadrat 0 um 2 Halbtöne hoch: BEIDE Stellen ziehen mit, Quadrat 1 nicht.
        assert_eq!(pitches(&[62, 64]), vec![(0, 62), (2, 64), (4, 62), (10, 62)]);
        // Leere Melodie -> nichts.
        assert!(build_arp_pattern(&[60], &[], (1, 1), 1.0, 0.0, &[], 6.0, 100, 16).is_empty());
    }

    /// Schneller als ein Step: 1/32 im 16er-Raster = halber Step → jede zweite
    /// Note liegt mit `micro_timing` 0.5 im Step davor; Triole = Drittel-Schritte.
    #[test]
    fn arp_pattern_can_run_faster_than_a_step() {
        let at = |rate: (u32, u32)| -> Vec<(u32, f32)> {
            build_arp_pattern(&[60], &[0], rate, 0.5, 0.0, &[], 6.0, 100, 2).iter().map(|n| (n.step, n.m.micro_timing)).collect()
        };
        assert_eq!(at((1, 2)), vec![(0, 0.0), (0, 0.5), (1, 0.0), (1, 0.5)]);
        assert_eq!(at((2, 3)), vec![(0, 0.0), (0, 2.0 / 3.0), (1, 1.0 / 3.0)]); // Triole: 3 Noten über 2 Steps
        assert_eq!(at((3, 1)), vec![(0, 0.0)]);
    }

    /// Arp-Swing verzögert jede zweite Stelle um `swing` × halber Abstand und
    /// kürzt sie, damit sie die nächste nicht überlappt; Swing 0 ändert nichts.
    #[test]
    fn arp_swing_delays_every_second_note() {
        let run = |swing: f32| -> Vec<(u32, f32, f32)> {
            build_arp_pattern(&[60], &[0], (1, 1), 1.0, swing, &[], 6.0, 100, 4)
                .iter()
                .map(|n| (n.step, n.m.micro_timing, n.len_steps))
                .collect()
        };
        assert_eq!(run(0.0), vec![(0, 0.0, 1.0), (1, 0.0, 1.0), (2, 0.0, 1.0), (3, 0.0, 1.0)]);
        // Swing 1 = halber Abstand später (Step 1 → 1.5).
        assert_eq!(run(1.0), vec![(0, 0.0, 1.0), (1, 0.5, 0.5), (2, 0.0, 1.0), (3, 0.5, 0.5)]);
    }

    /// Wiederholungen je Stelle: die Stelle schlägt n-mal gleichmäßig verteilt
    /// an, das Gate gilt je Anschlag; mehr Anschläge als Pulse im Platz gibt es nicht.
    #[test]
    fn arp_repeats_split_each_note() {
        let run = |reps: u32, slot_pulses: f32, swing: f32| -> Vec<(u32, f32, f32)> {
            build_arp_pattern(&[60], &[0], (1, 1), 0.5, swing, &[reps], slot_pulses, 100, 2)
                .iter()
                .map(|n| (n.step, n.m.micro_timing, n.len_steps))
                .collect()
        };
        assert_eq!(run(1, 6.0, 0.0), vec![(0, 0.0, 0.5), (1, 0.0, 0.5)]);
        assert_eq!(run(2, 6.0, 0.0), vec![(0, 0.0, 0.25), (0, 0.5, 0.25), (1, 0.0, 0.25), (1, 0.5, 0.25)]);
        let thirds = run(3, 6.0, 0.0);
        assert_eq!(thirds.len(), 6);
        assert!((thirds[1].1 - 1.0 / 3.0).abs() < 1e-6 && (thirds[2].1 - 2.0 / 3.0).abs() < 1e-6);
        // 10 Wiederholungen auf 6 Pulse: gedeckelt auf 6 (ein Anschlag je Puls).
        assert_eq!(run(10, 6.0, 0.0).len(), 12);
        assert_eq!(run(10, 24.0, 0.0).len(), 20);
        // Mit Swing teilen sich die Wiederholungen den verkürzten Platz.
        let swung = run(2, 6.0, 1.0);
        assert_eq!(swung[2..], [(1, 0.5, 0.25), (1, 0.75, 0.25)]);
    }

    /// Wiederholungen gelten nur für ihre eigene Stelle (Index in der Melodie),
    /// nicht für jede Stelle auf demselben Quadrat.
    #[test]
    fn arp_repeats_are_per_pattern_step() {
        let out = build_arp_pattern(&[60, 64], &[0, 0, 1], (1, 1), 0.5, 0.0, &[1, 3], 24.0, 100, 6);
        // Melodie-Länge 3, 6 Steps: Stellen 0..5 → Wdh. 1,3,1(fehlt),1,3,1.
        let per_step: Vec<usize> = (0..6).map(|st| out.iter().filter(|n| n.step == st).count()).collect();
        assert_eq!(per_step, vec![1, 3, 1, 1, 3, 1]);
    }

    /// `downUp` ist der Spiegel von `upDown`: startet oben, geht runter, dann
    /// wieder rauf (ohne die Enden zu wiederholen).
    #[test]
    fn build_note_sequence_down_up_mirrors_up_down() {
        let notes = build_note_sequence(&[60, 64, 67, 71], "downUp", 1, 1, 100, 6, None, 0);
        let seq: Vec<u8> = notes.iter().map(|n| n.note).collect();
        assert_eq!(seq, vec![71, 67, 64, 60, 64, 67]);
    }

    /// `"chord"` spielt den ganzen Vorrat gleichzeitig statt einer Folge —
    /// alle Noten teilen sich denselben Step.
    #[test]
    fn build_note_sequence_chord_stacks_all_notes_on_one_step() {
        let notes = build_note_sequence(&[60, 64, 67], "chord", 2, 2, 100, 4, None, 0);
        assert_eq!(notes.len(), 6); // 3 Noten x 2 Durchläufe (Steps 0 und 2)
        assert!(notes.iter().filter(|n| n.step == 0).count() == 3);
        assert!(notes.iter().filter(|n| n.step == 2).count() == 3);
    }

    /// `TrigCondition` ist ein String-oder-Objekt-Union in TS — die manuelle
    /// JSON-Auswertung muss jede Schreibweise treffen, inklusive der
    /// no-op-Fälle ("always", fehlend, unbekannt).
    #[test]
    fn trig_condition_parses_every_shape() {
        let of = |s: &str| parse_trig_condition(&Some(serde_json::json!(s)));
        assert!(matches!(of("first"), Some(TrigCondition::First)));
        assert!(matches!(of("notFirst"), Some(TrigCondition::NotFirst)));
        assert!(of("always").is_none());
        assert!(of("nonsense").is_none());
        assert!(parse_trig_condition(&None).is_none());

        match parse_trig_condition(&Some(serde_json::json!({ "ratio": [1, 4] }))) {
            Some(TrigCondition::Ratio(a, b)) => assert_eq!((a, b), (1, 4)),
            other => panic!("expected Ratio(1, 4), got {other:?}"),
        }
        match parse_trig_condition(&Some(serde_json::json!({ "probability": 0.5 }))) {
            Some(TrigCondition::Probability(p)) => assert!((p - 0.5).abs() < 1e-6),
            other => panic!("expected Probability(0.5), got {other:?}"),
        }
    }
}

#[cfg(test)]
mod walker_tests {
    use super::*;

    /// Baut ein Mini-Projekt mit einer einzelnen Walker-Lane in einem
    /// gegebenen Käfig — `nodes` ist das rohe `WalkerNode[]`-JSON.
    fn project_with_walker(nodes: serde_json::Value, border_low: i32, border_high: i32) -> (Project, String) {
        let mut project = Project::new("t");
        let mut device = Device::new("dev".to_string(), "port".to_string());
        let mut lane = Lane::new("walker", "Walker".to_string());
        lane.slots = serde_json::json!([{ "id": "ws1", "blockId": "wb" }]);
        let lane_id = lane.id.clone();
        device.lanes.push(lane);
        project.devices.push(device);
        project.blocks = serde_json::json!([{
            "id": "wb",
            "type": "walker",
            "lengthBars": 1,
            "stepsPerBar": 16,
            "timeSignature": "4/4",
            "borderLow": border_low,
            "borderHigh": border_high,
            "nodes": nodes,
            "style": "up",
            "gateSteps": 1,
            "rateSteps": 1,
            "velocity": 100,
        }]);
        (project, lane_id)
    }

    fn walker_pitches(engine: &Engine, lane_id: &str) -> Vec<i32> {
        let lane = engine.lanes.iter().find(|l| l.id == lane_id).unwrap();
        let CKind::Walker(w) = &lane.blocks[0].kind else { panic!("expected a walker block") };
        w.nodes.iter().map(|n| n.current_pitch).collect()
    }

    /// TEMP diagnostic: 3 nodes, all defaulting to "up"/interval 1 (matching
    /// what the UI's default block + "+ Add node" actually produce), in a
    /// realistic 2-octave cage. Prints how many distinct positions each node
    /// visits over 200 bars, to check for permanent jamming.
    #[test]
    fn diagnose_multi_node_movement_with_ui_defaults() {
        let (project, lane_id) = project_with_walker(
            serde_json::json!([
                { "id": "a", "startNote": 54, "stepSemitones": 1, "intervalBars": 1, "mode": "sequential", "startDirection": "up" },
                { "id": "b", "startNote": 60, "stepSemitones": 1, "intervalBars": 1, "mode": "sequential", "startDirection": "up" },
                { "id": "c", "startNote": 66, "stepSemitones": 1, "intervalBars": 1, "mode": "sequential", "startDirection": "up" },
            ]),
            48,
            72,
        );
        let mut engine = Engine::new();
        engine.rebuild_if_needed(&project, 1);
        let mut seen: [std::collections::HashSet<i32>; 3] = Default::default();
        for pulse in 0..(96 * 200) {
            engine.on_pulse(pulse, 0.02);
            let pitches = walker_pitches(&engine, &lane_id);
            for i in 0..3 {
                seen[i].insert(pitches[i]);
            }
        }
        println!(
            "distinct positions visited over 200 bars: a={} b={} c={}",
            seen[0].len(),
            seen[1].len(),
            seen[2].len()
        );
        println!("final positions: {:?}", walker_pitches(&engine, &lane_id));
    }

    /// Zwei sequenzielle Nodes in einem engen Käfig (60..64) dürfen einander
    /// UND die Wände über viele Bars hinweg nie erreichen oder überspringen —
    /// die zentrale Garantie von `advance_walkers`s Anprall-Umkehr ("Ball an
    /// der Wand").
    #[test]
    fn nodes_never_cross_neighbors_or_borders_over_many_bars() {
        let (project, lane_id) = project_with_walker(
            serde_json::json!([
                { "id": "a", "startNote": 61, "stepSemitones": 1, "intervalBars": 1, "mode": "sequential", "startDirection": "up" },
                { "id": "b", "startNote": 63, "stepSemitones": 1, "intervalBars": 1, "mode": "sequential", "startDirection": "down" },
            ]),
            60,
            64,
        );
        let mut engine = Engine::new();
        engine.rebuild_if_needed(&project, 1);

        for pulse in 0..(96 * 30) {
            engine.on_pulse(pulse, 0.02);
            let pitches = walker_pitches(&engine, &lane_id);
            assert!(pitches[0] > 60 && pitches[0] < 64, "node a left the cage: {}", pitches[0]);
            assert!(pitches[1] > 60 && pitches[1] < 64, "node b left the cage: {}", pitches[1]);
            assert!(pitches[0] < pitches[1], "nodes crossed at pulse {pulse}: {:?}", pitches);
        }
    }

    /// Ein einzelner Node pendelt zwischen seinen eigenen Käfig-Wänden, ohne
    /// sie je zu berühren (striktes ≥1-Halbton-Gap), bewegt sich aber
    /// tatsächlich hin und her statt an einer Wand steckenzubleiben.
    #[test]
    fn single_node_bounces_between_borders_without_touching_them() {
        let (project, lane_id) = project_with_walker(
            serde_json::json!([
                { "id": "a", "startNote": 62, "stepSemitones": 2, "intervalBars": 1, "mode": "sequential", "startDirection": "up" },
            ]),
            60,
            64,
        );
        let mut engine = Engine::new();
        engine.rebuild_if_needed(&project, 1);

        let mut seen_high = false;
        let mut seen_low = false;
        for pulse in 0..(96 * 30) {
            engine.on_pulse(pulse, 0.02);
            let pitch = walker_pitches(&engine, &lane_id)[0];
            assert!(pitch > 60 && pitch < 64, "node left the cage: {pitch}");
            if pitch >= 62 {
                seen_high = true;
            }
            if pitch <= 62 {
                seen_low = true;
            }
        }
        assert!(seen_high && seen_low, "node should wander across the cage, not sit still");
    }

    /// Editiert ein UNBETEILIGTES Feld (Velocity) mitten in der Wanderung —
    /// simuliert einen Projekt-Edit während des Transports (`rebuild()`s
    /// `prev_walker`-Übernahme). Die Node-Position darf dadurch NICHT auf
    /// `startNote` zurückspringen.
    #[test]
    fn rebuild_from_an_unrelated_edit_keeps_the_walker_position() {
        let (mut project, lane_id) = project_with_walker(
            serde_json::json!([
                { "id": "a", "startNote": 61, "stepSemitones": 1, "intervalBars": 1, "mode": "sequential", "startDirection": "up" },
            ]),
            60,
            64,
        );
        let mut engine = Engine::new();
        engine.rebuild_if_needed(&project, 1);
        // Erste Bewegung ist erst nach einem vollen Intervall fällig (s.
        // `next_move_bar`-Kommentar in `compile_block`s "walker"-Arm) — bis
        // Bar 1 (Puls 96) durchlaufen, nicht nur bis kurz davor.
        for pulse in 0..97 {
            engine.on_pulse(pulse, 0.02);
        }
        let moved_pitch = walker_pitches(&engine, &lane_id)[0];
        assert_ne!(moved_pitch, 61, "node should have moved off its start note by now");

        // Unbeteiligtes Feld ändern (kein Node/Border-Feld) und rebuilden —
        // wie ein Live-Edit an einem ANDEREN Baustein, das trotzdem jeden
        // Walker im Projekt neu kompiliert.
        project.blocks[0]["velocity"] = serde_json::json!(80);
        engine.rebuild_if_needed(&project, 2);
        assert_eq!(
            walker_pitches(&engine, &lane_id)[0],
            moved_pitch,
            "an unrelated rebuild must not reset the walker's live position"
        );
    }
}

#[cfg(test)]
mod clock_rate_tests {
    use super::*;

    /// Simuliert `pulses` Basis-Pulse (Aufruf je Puls + einmal auf halber
    /// Strecke dazwischen, wie der Clock-Thread) und zählt die Ticks.
    fn ticks_over(rate: f64, pulses: u32) -> u32 {
        let mut cp = ClockPort { port: String::new(), rate: ClockRate::from_f64(rate), next_tick: Some(0) };
        let mut total = 0;
        for p in 0..pulses {
            total += cp.due_ticks(p as f64);
            total += cp.due_ticks(p as f64 + 0.5);
        }
        total + cp.due_ticks(pulses as f64 - 0.01) // alles bis kurz vor Puls `pulses`
    }

    #[test]
    fn ticks_per_beat_match_rate() {
        // 96 Basis-Pulse = 4 Beats.
        assert_eq!(ticks_over(1.0, 96), 96);
        assert_eq!(ticks_over(2.0, 96), 192);
        assert_eq!(ticks_over(3.0, 96), 288);
        assert_eq!(ticks_over(10.0, 96), 960);
        assert_eq!(ticks_over(0.5, 96), 48);
        assert_eq!(ticks_over(0.25, 96), 24);
        assert_eq!(ticks_over(0.125, 96), 12);
        assert_eq!(ticks_over(0.1, 96), 10); // ceil(96/10): Ticks bei 0,10,…,90
    }

    #[test]
    fn rate_snaps_to_allowed_values() {
        for (inp, out) in [(0.0, 1.0), (-3.0, 1.0), (f64::NAN, 1.0), (0.3, 0.25), (0.45, 0.5), (0.11, 0.1), (0.12, 0.125), (2.4, 2.0), (99.0, 10.0)] {
            assert_eq!(ClockRate::from_f64(inp).as_f64(), out, "{inp}");
        }
    }

    #[test]
    fn slow_clock_ticks_on_the_grid_and_fast_clock_between_pulses() {
        let mut half = ClockPort { port: String::new(), rate: ClockRate::from_f64(0.5), next_tick: Some(0) };
        assert_eq!(half.due_ticks(0.0), 1); // Tick direkt nach Start
        assert_eq!(half.due_ticks(1.0), 0);
        assert_eq!(half.due_ticks(2.0), 1);
        let mut triple = ClockPort { port: String::new(), rate: ClockRate::from_f64(3.0), next_tick: Some(0) };
        assert_eq!(triple.due_ticks(0.0), 1);
        assert_eq!(triple.due_ticks(0.32), 0);
        assert_eq!(triple.due_ticks(0.34), 1); // 1/3
        assert_eq!(triple.due_ticks(1.0), 2); // 2/3 und 3/3 exakt
    }

    #[test]
    fn unanchored_port_starts_at_next_grid_point() {
        let mut cp = ClockPort { port: String::new(), rate: ClockRate::from_f64(0.5), next_tick: None };
        assert_eq!(cp.due_ticks(5.0), 0); // Raster 0,2,4,6 → nächster Tick bei 6
        assert_eq!(cp.due_ticks(6.0), 1);
    }
}

#[cfg(test)]
mod pink_timing_tests {
    use super::*;

    /// Eine Melodie-Lane mit einer Note bei Step 0 (1 Takt = 96 Pulse), wahlweise
    /// mit Pink-Noise-Startzeit.
    fn project(pink: Option<f64>) -> Project {
        let mut project = Project::new("t");
        let mut device = Device::new("dev".to_string(), "port".to_string());
        let mut melody = Lane::new("melody", "Melody".to_string());
        melody.slots = serde_json::json!([{ "id": "ms1", "blockId": "mb" }]);
        melody.pink_timing = pink;
        device.lanes.push(melody);
        project.devices.push(device);
        project.blocks = serde_json::json!([{
            "id": "mb", "type": "melody", "lengthBars": 1, "stepsPerBar": 16,
            "notes": [{ "step": 0, "lengthSteps": 1, "note": 64, "velocity": 100 }],
        }]);
        project
    }

    /// Verzögerung (in Pulsen) der Note-Ons über 64 Takte: 0 = sofort gesendet,
    /// sonst Abstand des vorgemerkten Note-Ons zum Raster-Puls.
    fn delays(pink: Option<f64>) -> Vec<i64> {
        let mut engine = Engine::new();
        engine.rebuild_if_needed(&project(pink), 1);
        let mut out = Vec::new();
        for bar in 0..64u64 {
            let p = bar * 96;
            let before = engine.pending_on.len();
            engine.on_pulse(p, 0.02);
            // Zwischen den Takten laufen lassen, damit die Warteschlange leerläuft.
            out.push(match engine.pending_on.get(before) {
                Some(on) => on.at as i64 - p as i64,
                None => 0,
            });
            for q in 1..8 {
                engine.on_pulse(p + q, 0.02);
            }
        }
        out
    }

    #[test]
    fn off_by_default_keeps_notes_on_the_grid() {
        assert!(delays(None).iter().all(|d| *d == 0));
    }

    /// Bei voller Stärke streut die Startzeit über ±3 Pulse um die feste
    /// Verzögerung von 3 → Spanne 0..=6, mehrere verschiedene Werte, nie früher
    /// als das Raster.
    #[test]
    fn full_amount_spreads_within_reach() {
        let d = delays(Some(1.0));
        assert!(d.iter().all(|v| (0..=6).contains(v)), "{d:?}");
        let distinct: std::collections::BTreeSet<_> = d.iter().collect();
        assert!(distinct.len() >= 3, "zu wenig Streuung: {d:?}");
    }

    /// Geringe Stärke bleibt eng (±1 Puls → 0..=2).
    #[test]
    fn small_amount_stays_tight() {
        let d = delays(Some(0.2));
        assert!(d.iter().all(|v| (0..=2).contains(v)), "{d:?}");
    }

    /// 1/f-Eigenschaft: aufeinanderfolgende Würfe hängen zusammen — der mittlere
    /// Sprung zwischen Nachbarn ist kleiner als bei unabhängigem Rauschen.
    #[test]
    fn pink_noise_is_correlated_between_neighbours() {
        let mut pink = PinkNoise::new(7);
        let v: Vec<f64> = (0..4000u64).map(|i| pink.next(i * 977)).collect();
        assert!(v.iter().all(|x| (-1.0..=1.0).contains(x)));
        let mean = v.iter().sum::<f64>() / v.len() as f64;
        let var = v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / v.len() as f64;
        let lag1 = v.windows(2).map(|w| (w[0] - mean) * (w[1] - mean)).sum::<f64>() / (v.len() - 1) as f64 / var;
        assert!(lag1 > 0.2, "Nachbarn sollten korrelieren (lag1={lag1})");
        assert!(mean.abs() < 0.15, "Mittelwert sollte um 0 liegen ({mean})");
    }
}
