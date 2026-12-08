//! LFO-Layer eines CC-Bausteins: Kontur (Schnellwahl ODER selbst gezeichnet) und
//! Geschwindigkeit relativ zum Takt (frei wählbarer Multiplikator) bzw. frei in Hz.
//!
//! Die Kontur ist immer EIN Zyklus. Wie schnell der durchlaufen wird, bestimmt
//! entweder der Takt (Zyklen pro Takt: ×2 = doppelt so schnell, ×0.5 = ein
//! Zyklus über zwei Takte, ×0.1 = über zehn) oder, ohne Sync, Hz.

import { useEffect, useRef, useState } from "react";
import type { CcLayer } from "../../state";
import { Button } from "../widgets/Button";
import { Knob } from "../widgets/Knob";
import { useWheelPicker } from "../widgets/WheelPicker";
import { useTouchKeyboard } from "../TouchKeyboard";

/** Stützwerte einer gezeichneten Kontur — der Server akzeptiert bis 256. */
const SHAPE_POINTS = 64;
/** Schnellwahl der Geschwindigkeit (Zyklen pro Takt). */
const RATE_CHIPS = [0.1, 0.25, 0.5, 1, 2, 3, 4, 8];
const MULT_MIN = 0.001;
const MULT_MAX = 512;

type Preset = { id: string; label: string };
const PRESETS: Preset[] = [
  { id: "sine", label: "sine" },
  { id: "triangle", label: "tri" },
  { id: "sawUp", label: "saw ↑" },
  { id: "sawDown", label: "saw ↓" },
  { id: "square", label: "square" },
  { id: "randomSmooth", label: "random" },
];

/** Dieselben Kurven wie `eval_waveform` im Server, als n Stützwerte. Gleiche
 *  Phasenlage (sine startet in der Mitte und steigt) — wer eine Vorlage in die
 *  Zeichnung übernimmt, bekommt also genau das, was vorher lief. */
function sampleShape(id: string, n = SHAPE_POINTS): number[] {
  const out: number[] = [];
  // Zufall: ein paar Ankerwerte, dazwischen linear — wirkt wie der LFO-Typ.
  const anchors = Array.from({ length: 8 }, () => Math.random());
  for (let i = 0; i < n; i++) {
    const p = i / n;
    switch (id) {
      case "triangle":
        out.push(p < 0.5 ? 2 * p : 2 * (1 - p));
        break;
      case "sawUp":
        out.push(p);
        break;
      case "sawDown":
        out.push(1 - p);
        break;
      case "square":
        out.push(p < 0.5 ? 1 : 0);
        break;
      case "randomSmooth": {
        const x = p * anchors.length;
        const a = anchors[Math.floor(x) % anchors.length];
        const b = anchors[(Math.floor(x) + 1) % anchors.length];
        out.push(a + (b - a) * (x - Math.floor(x)));
        break;
      }
      default:
        out.push(0.5 + 0.5 * Math.sin(p * Math.PI * 2));
    }
  }
  return out;
}

/** SVG-Polylinie für eine Kontur, geschlossen (Endpunkt = erster Wert). */
function shapePoints(shape: number[], w: number, h: number, pad = 0): string {
  const n = shape.length;
  if (n === 0) return "";
  const pts: string[] = [];
  for (let i = 0; i <= n; i++) {
    const v = shape[i % n];
    pts.push(`${((i / n) * w).toFixed(1)},${(pad + (1 - v) * (h - pad * 2)).toFixed(1)}`);
  }
  return pts.join(" ");
}

function ShapeIcon({ shape }: { shape: number[] }) {
  return (
    <svg width={44} height={20} viewBox="0 0 44 20" style={{ display: "block" }}>
      <polyline points={shapePoints(shape, 44, 20, 2)} fill="none" stroke="currentColor" strokeWidth={1.8} strokeLinejoin="round" />
    </svg>
  );
}

/** Aus dem Preset-Namen die Icon-Kontur — Zufall bleibt dafür fest, sonst flackert das Icon. */
const ICON_SHAPES: Record<string, number[]> = {
  sine: sampleShape("sine", 32),
  triangle: sampleShape("triangle", 32),
  sawUp: sampleShape("sawUp", 32),
  sawDown: sampleShape("sawDown", 32),
  square: sampleShape("square", 32),
  randomSmooth: [0.3, 0.45, 0.7, 0.9, 0.8, 0.45, 0.15, 0.2, 0.5, 0.75, 0.6, 0.3].flatMap((v, i, a) => {
    const nx = a[(i + 1) % a.length];
    return [v, v + (nx - v) / 3, v + ((nx - v) * 2) / 3];
  }),
  custom: [0.1, 0.5, 0.2, 0.9, 0.6, 0.15, 0.55, 0.1],
};

/** Zahl oder Bruch ("0.3", "0,3", "1/3") → Multiplikator; sonst null. */
function parseMult(text: string): number | null {
  const t = text.trim().replace(",", ".");
  const frac = t.match(/^(\d*\.?\d+)\s*\/\s*(\d*\.?\d+)$/);
  const n = frac ? Number(frac[1]) / Number(frac[2]) : Number(t);
  if (!Number.isFinite(n) || n <= 0) return null;
  return Math.min(MULT_MAX, Math.max(MULT_MIN, n));
}

/** Kurz, ohne Nachkommastellen-Salat: 0.1 · 0.333 · 3 · 12.5 */
function fmtNum(n: number): string {
  return String(Number(n.toPrecision(3)));
}

function describeRate(mult: number): string {
  if (Math.abs(mult - 1) < 1e-9) return "1 cycle per bar";
  if (mult > 1) return `${fmtNum(mult)} cycles per bar`;
  return `1 cycle every ${fmtNum(1 / mult)} bars`;
}

function Field({ label, sub, children }: { label: string; sub?: string; children: React.ReactNode }) {
  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 6, marginBottom: 16 }}>
      <span style={{ fontSize: 11, fontWeight: 700, letterSpacing: 0.4, color: "var(--pal-text-dim)" }}>{label.toUpperCase()}</span>
      {children}
      {sub && <span style={{ fontSize: 11, lineHeight: 1.4, color: "var(--pal-text-dim)", maxWidth: 560 }}>{sub}</span>}
    </div>
  );
}

const CHIP_ROW: React.CSSProperties = { display: "flex", flexWrap: "wrap", gap: 6, alignItems: "center" };

/** Freihand-Zeichenfläche für genau einen Zyklus. Fingerbreit ziehen setzt die
 *  Werte unter dem Finger (Lücken bei schnellem Wischen werden linear gefüllt);
 *  die linke und rechte Kante sind derselbe Punkt, weil die Kontur im Kreis läuft. */
function DrawPad({ shape, onChange }: { shape: number[]; onChange: (s: number[]) => void }) {
  const W = 640;
  const H = 160;
  const [draft, setDraft] = useState<number[] | null>(null);
  const work = useRef<number[]>(shape);
  const drawing = useRef(false);
  const lastIdx = useRef<number | null>(null);
  const lastSent = useRef(0);

  // Der Server schickt die gespeicherte Kontur zurück — sobald nicht mehr
  // gezeichnet wird, gilt wieder sie statt des lokalen Entwurfs.
  useEffect(() => {
    if (!drawing.current) setDraft(null);
  }, [shape]);

  const shown = draft ?? shape;

  const apply = (e: React.PointerEvent<SVGSVGElement>) => {
    const rect = e.currentTarget.getBoundingClientRect();
    const n = work.current.length;
    const fx = Math.min(1, Math.max(0, (e.clientX - rect.left) / rect.width));
    const v = Math.min(1, Math.max(0, 1 - (e.clientY - rect.top) / rect.height));
    const idx = Math.min(n - 1, Math.floor(fx * n));
    const from = lastIdx.current ?? idx;
    const prevVal = lastIdx.current === null ? v : work.current[from];
    const next = work.current.slice();
    const span = Math.abs(idx - from) || 1;
    const dir = idx >= from ? 1 : -1;
    for (let k = 0; k <= span; k++) {
      const i = from + dir * k;
      next[i] = prevVal + (v - prevVal) * (k / span);
    }
    work.current = next;
    lastIdx.current = idx;
    setDraft(next);
    const now = performance.now();
    if (now - lastSent.current > 70) {
      lastSent.current = now;
      onChange(next);
    }
  };

  return (
    <svg
      viewBox={`0 0 ${W} ${H}`}
      preserveAspectRatio="none"
      style={{
        width: "100%",
        maxWidth: 560,
        height: 150,
        display: "block",
        background: "var(--pal-step-off)",
        border: "1px solid var(--pal-step-border)",
        touchAction: "none",
        cursor: "crosshair",
      }}
      onPointerDown={(e) => {
        e.currentTarget.setPointerCapture(e.pointerId);
        drawing.current = true;
        work.current = shape.slice();
        lastIdx.current = null;
        apply(e);
      }}
      onPointerMove={(e) => {
        if (drawing.current) apply(e);
      }}
      onPointerUp={() => {
        if (!drawing.current) return;
        drawing.current = false;
        lastIdx.current = null;
        lastSent.current = performance.now();
        onChange(work.current);
      }}
      onPointerCancel={() => {
        drawing.current = false;
        lastIdx.current = null;
        setDraft(null);
      }}
    >
      {[0.25, 0.5, 0.75].map((x) => (
        <line key={x} x1={x * W} x2={x * W} y1={0} y2={H} stroke="rgba(255,255,255,0.1)" strokeWidth={1} vectorEffect="non-scaling-stroke" />
      ))}
      <line x1={0} x2={W} y1={H / 2} y2={H / 2} stroke="rgba(255,255,255,0.14)" strokeWidth={1} vectorEffect="non-scaling-stroke" />
      <polyline
        points={shapePoints(shown, W, H, 3)}
        fill="none"
        stroke="var(--pal-btn-active)"
        strokeWidth={3}
        strokeLinejoin="round"
        vectorEffect="non-scaling-stroke"
      />
    </svg>
  );
}

export function LfoDetail({ layer, patch }: { layer: CcLayer; patch: (p: object) => void }) {
  const wheel = useWheelPicker();
  const openKeyboard = useTouchKeyboard();

  const waveform = layer.waveform ?? "sine";
  const synced = (layer.rateMode ?? "bars") !== "hz";
  const mult = layer.rateMult ?? 1 / Math.max(0.0001, layer.rateBars ?? 1);
  const rateHz = layer.rateHz ?? 1;
  const phasePct = Math.round((layer.phase ?? 0) * 100);
  const keyTrack = layer.rateKeyTrack ?? 0;
  const drawn = layer.shape && layer.shape.length > 1 ? layer.shape : undefined;
  // Bereich der LFO-Bewegung 0..127. Kein eigenes Feld: der Layer rechnet
  // roh × depth + offset, also ist min = offset und max = offset + depth. So
  // bleiben die Depth-/Off-Regler in der Layer-Zeile und diese Knobs immer
  // deckungsgleich. min > max ist erlaubt (kehrt die Kontur um).
  const lo01 = layer.offset ?? 0;
  const hi01 = lo01 + (layer.depth ?? 1);
  const rangeMin = Math.round(Math.min(1, Math.max(0, lo01)) * 127);
  const rangeMax = Math.round(Math.min(1, Math.max(0, hi01)) * 127);
  const setRange = (min: number, max: number) => patch({ offset: min / 127, depth: (max - min) / 127 });
  const isPresetMult = RATE_CHIPS.some((c) => Math.abs(c - mult) < 1e-9);

  const pickWave = (id: string) => patch({ waveform: id });
  const startDrawing = () => {
    // Erste Benutzung: mit dem aktuellen Preset als Vorlage beginnen statt mit
    // einer leeren Fläche — man verbiegt etwas Vorhandenes.
    if (drawn) patch({ waveform: "custom" });
    else patch({ waveform: "custom", shape: sampleShape(PRESETS.some((p) => p.id === waveform) ? waveform : "sine") });
  };

  const typeRate = () =>
    openKeyboard(fmtNum(mult), 8, (v) => {
      if (v === null) return;
      const n = parseMult(v);
      if (n !== null) patch({ rateMult: n });
    });

  return (
    <div>
      <Field
        label="Shape"
        sub={
          waveform === "custom"
            ? "Draw one cycle with your finger — it loops. Left and right edge are the same point, so the loop closes by itself."
            : "Pick a quick shape, or ✎ draw to write your own (starts from the shape you had)."
        }
      >
        <div style={CHIP_ROW}>
          {PRESETS.map((p) => (
            <Button
              key={p.id}
              variant={waveform === p.id ? "active" : "default"}
              style={{ width: 74, height: 46, display: "flex", flexDirection: "column", alignItems: "center", justifyContent: "center", gap: 1, fontSize: 11 }}
              onClick={() => pickWave(p.id)}
            >
              <ShapeIcon shape={ICON_SHAPES[p.id]} />
              {p.label}
            </Button>
          ))}
          <Button
            variant={waveform === "custom" ? "active" : "default"}
            style={{ width: 74, height: 46, display: "flex", flexDirection: "column", alignItems: "center", justifyContent: "center", gap: 1, fontSize: 11 }}
            onClick={startDrawing}
          >
            <ShapeIcon shape={drawn ?? ICON_SHAPES.custom} />✎ draw
          </Button>
        </div>
        {waveform === "custom" && drawn && (
          <>
            <DrawPad shape={drawn} onChange={(s) => patch({ shape: s })} />
            <div style={{ ...CHIP_ROW, marginTop: 2 }}>
              <span style={{ fontSize: 11, color: "var(--pal-text-dim)" }}>Start over from</span>
              {PRESETS.map((p) => (
                <Button key={p.id} style={{ width: 58, height: 30, fontSize: 11 }} onClick={() => patch({ shape: sampleShape(p.id) })}>
                  {p.label}
                </Button>
              ))}
            </div>
          </>
        )}
      </Field>

      <Field
        label="Speed"
        sub={
          synced
            ? "Locked to the clock, so it follows the BPM. ×1 = one cycle per bar · ×2 = twice as fast · ×0.5 = one cycle over two bars · ×0.1 = over ten bars."
            : "Free-running: a fixed speed in cycles per second, ignores tempo. ~2–8 Hz reads as a wobble, past ~25 it aliases into a chop/buzz."
        }
      >
        <div style={CHIP_ROW}>
          <Button
            variant={synced ? "active" : "default"}
            style={{ width: 120, height: 40, fontSize: 13 }}
            onClick={() => patch({ rateMode: synced ? "hz" : "bars" })}
          >
            {synced ? "⏱ Clock sync" : "Free (Hz)"}
          </Button>
          {synced ? (
            <>
              {RATE_CHIPS.map((c) => (
                <Button
                  key={c}
                  variant={Math.abs(c - mult) < 1e-9 ? "active" : "default"}
                  style={{ width: 54, height: 40, fontSize: 14 }}
                  onClick={() => patch({ rateMult: c })}
                >
                  ×{c}
                </Button>
              ))}
              <Button
                variant={isPresetMult ? "default" : "active"}
                style={{ width: 96, height: 40, fontSize: 13 }}
                title="Type any value, e.g. 0.3, 1.5 or 1/3"
                onClick={typeRate}
              >
                {isPresetMult ? "⌨ other…" : `⌨ ×${fmtNum(mult)}`}
              </Button>
            </>
          ) : (
            <Knob
              label="Rate"
              value={Math.round(rateHz * 100)}
              min={5}
              max={12700}
              step={5}
              unit=" Hz"
              format={(v) => (v / 100).toFixed(2)}
              onChange={(n) => patch({ rateHz: n / 100 })}
            />
          )}
        </div>
        {synced && <span style={{ fontSize: 13, fontWeight: 600 }}>= {describeRate(mult)}</span>}
      </Field>

      <Field
        label="Range"
        sub="Lowest and highest value the LFO sweeps between (0–127, relative to the block's Min/Max above). Min above Max flips the shape upside down. Same thing as Depth/Off in the layer row."
      >
        <div style={{ display: "flex", gap: 16 }}>
          <Knob label="Min" value={rangeMin} min={0} max={127} dragPx={360} onChange={(n) => setRange(n, rangeMax)} />
          <Knob label="Max" value={rangeMax} min={0} max={127} dragPx={360} onChange={(n) => setRange(rangeMin, n)} />
        </div>
      </Field>

      <div style={{ display: "flex", gap: 24, flexWrap: "wrap", alignItems: "flex-start" }}>
        <Field label="Phase" sub="Where in the cycle it starts. Use it to line the dive up with the downbeat.">
          <Knob label="Phase" value={phasePct} min={0} max={100} unit="%" onChange={(n) => patch({ phase: n / 100 })} />
        </Field>
        <Field label="Key-track" sub="Speed follows the triggering note: higher note = faster. 1.00 = one octave up doubles the rate. 0 = fixed.">
          <Button
            variant={keyTrack !== 0 ? "active" : "default"}
            style={{ width: 150, height: 36, fontSize: 13 }}
            onClick={() =>
              wheel({
                title: "Key-track",
                min: 0,
                max: 400,
                value: Math.round(keyTrack * 100),
                format: (v) => (v === 0 ? "off" : `${(v / 100).toFixed(2)}×/oct`),
                onPick: (n) => patch({ rateKeyTrack: n / 100 }),
              })
            }
          >
            {keyTrack === 0 ? "off" : `${keyTrack.toFixed(2)}×/oct`}
          </Button>
        </Field>
      </div>
    </div>
  );
}
