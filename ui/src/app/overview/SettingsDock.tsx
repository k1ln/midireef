//! Seiten-Menü der Sequencer-Übersicht — alle Einstellungen einer Lane bzw.
//! eines Geräts, angedockt rechts wie das BlockDock. Die Lane-/Geräte-Zeilen
//! selbst tragen nur noch EINEN Knopf (den Namen); ein Tipp darauf öffnet
//! dieses Menü mit großen, touch-sicheren Schaltern.

import { useState } from "react";
import type { Device, Lane } from "../../state";
import { useSend, useStoreValue } from "../store";
import { useTouchKeyboard } from "../TouchKeyboard";
import { useLocalPref } from "../useLocalPref";
import { Button } from "../widgets/Button";
import { SelectMenu, type SelectOption } from "../widgets/SelectMenu";
import { TRANSPORT_H } from "../layout";

const CHANNEL_OPTIONS: SelectOption<number>[] = Array.from({ length: 16 }, (_, i) => ({
  value: i + 1,
  label: `Ch ${i + 1}`,
}));

const NO_INPUTS: string[] = [];

const CLOCK_RATE_OPTIONS: SelectOption<number>[] = [
  { value: 0.1, label: "÷10 (1/10)" },
  { value: 0.125, label: "÷8 (1/8)" },
  { value: 0.25, label: "÷4 (1/4)" },
  { value: 0.5, label: "÷2 (1/2)" },
  { value: 1, label: "1× (project tempo)" },
  ...Array.from({ length: 9 }, (_, i) => ({ value: i + 2, label: `${i + 2}×` })),
];

const PLAY_MODE_OPTIONS: SelectOption<string>[] = [
  { value: "sequential", label: "▶ Sequential — run through blocks in order" },
  { value: "random", label: "⇄ Random — jump to a random block" },
  { value: "manual", label: "✋ Manual — repeat the current block" },
  { value: "hold", label: "✊ Hold — silent until a tile is held; plays only while held" },
  { value: "oneShot", label: "① One-shot — silent; one tap plays a tile once through" },
];
const PLAY_MODE_SHORT: Record<string, string> = {
  sequential: "▶ Sequential",
  random: "⇄ Random",
  manual: "✋ Manual",
  hold: "✊ Hold",
  oneShot: "① One-shot",
};

const QUANTIZE_OPTIONS: SelectOption<string>[] = [
  { value: "immediate", label: "⚡ Immediate — start the moment you tap" },
  { value: "nextBeat", label: "♩ Next beat — snap to the next beat" },
  { value: "nextBar", label: "| Next bar — snap to the next bar (stays in sync)" },
  { value: "nextBlock", label: "⊣ Next block — snap to a multiple of this block's own length (stays in sync)" },
];
const QUANTIZE_SHORT: Record<string, string> = {
  immediate: "⚡ Immediate",
  nextBeat: "♩ Next beat",
  nextBar: "| Next bar",
  nextBlock: "⊣ Next block",
};

function DockShell({
  title,
  sub,
  onClose,
  onRename,
  children,
}: {
  title: string;
  sub?: string;
  onClose: () => void;
  /** Rename sitzt als „✎" in der Kopfzeile statt als eigene Zeile — auf dem
   *  480px-Display zählt jede gesparte Zeile (das Menü scrollte sonst). */
  onRename?: () => void;
  children: React.ReactNode;
}) {
  return (
    <div className="settings-dock" style={{ top: TRANSPORT_H }}>
      <div className="settings-dock-head">
        <span className="settings-dock-title" title={title}>
          {title}
        </span>
        {onRename && (
          <Button variant="alt" className="settings-dock-icon" title="Rename" onClick={onRename}>
            ✎
          </Button>
        )}
        <Button variant="alt" className="settings-dock-icon" title="Close" onClick={onClose}>
          ✕
        </Button>
      </div>
      {sub && <div className="settings-dock-sub">{sub}</div>}
      {children}
    </div>
  );
}

function Field({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <div className="settings-dock-field">
      <div className="settings-dock-label">{label}</div>
      {children}
    </div>
  );
}

/** Wiedererkennungsfarbe einer Lane bzw. eines Geräts — dieselbe Palette für
 *  beide, damit Lane- und Geräte-Farben in der dichten Übersicht (Flat-
 *  Ansicht) unterscheidbar bleiben (s. `FlatOverview`). */
export const SWATCH_COLORS = [
  "#4fd1c5", "#f6ad55", "#63b3ed", "#b794f4", "#f687b3", "#68d391", "#76e4f7",
  "#e06c75", "#61afef", "#98c379", "#d19a66", "#c678dd", "#56b6c2", "#e5c07b", "#be5046",
];

function ColorSwatchRow({ value, onChange }: { value?: string; onChange: (c: string) => void }) {
  return (
    <div className="settings-dock-swatches">
      {SWATCH_COLORS.map((c) => (
        <button
          key={c}
          type="button"
          className={`settings-dock-swatch${value === c ? " selected" : ""}`}
          style={{ background: c }}
          title={c}
          aria-label={`Color ${c}`}
          onClick={() => onChange(c)}
        />
      ))}
    </div>
  );
}

function Toggle({ on, onLabel, offLabel, onToggle }: { on: boolean; onLabel: string; offLabel: string; onToggle: () => void }) {
  return (
    <Button variant={on ? "active" : "alt"} className="settings-dock-row" onClick={onToggle}>
      {on ? onLabel : offLabel}
    </Button>
  );
}

/** 0..1-Wert in 10%-Schritten, für Swing/Humanize. `value === null` heißt
 *  "Projekt-Default" (nur Swing) — die ↺-Taste kehrt dahin zurück. Auch von
 *  ProjectSettings.tsx genutzt (Projekt-Default-Swing). */
export function GrooveRow({
  label,
  value,
  onChange,
  allowInherit,
}: {
  label: string;
  value: number | null;
  onChange: (v: number | null) => void;
  allowInherit?: boolean;
}) {
  const pct = value == null ? null : Math.round(value * 100);
  const step = (delta: number) => onChange(Math.min(100, Math.max(0, (pct ?? 0) + delta)) / 100);
  const btn: React.CSSProperties = {
    width: 28,
    height: 28,
    border: "none",
    borderRadius: "50%",
    background: "var(--pal-btn-alt)",
    color: "var(--pal-text)",
    fontSize: 15,
    fontWeight: 700,
    cursor: "pointer",
  };
  return (
    <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
      <div style={{ flex: 1, fontSize: 13 }}>{label}</div>
      <button type="button" aria-label={`${label} down`} style={btn} onClick={() => step(-10)}>
        −
      </button>
      <span style={{ minWidth: 40, textAlign: "center", fontSize: 13, fontWeight: 700 }}>
        {pct == null ? "—" : `${pct}%`}
      </span>
      <button type="button" aria-label={`${label} up`} style={btn} onClick={() => step(10)}>
        +
      </button>
      {allowInherit && pct != null && (
        <button
          type="button"
          aria-label={`${label} use project default`}
          title="Use project default"
          style={{ ...btn, fontSize: 13 }}
          onClick={() => onChange(null)}
        >
          ↺
        </button>
      )}
    </div>
  );
}

/** Ganzzahl-Stepper (kein Prozent) — z.B. Echo-Wiederholungen. */
function IntStepperRow({
  label,
  value,
  min,
  max,
  onChange,
}: {
  label: string;
  value: number;
  min: number;
  max: number;
  onChange: (v: number) => void;
}) {
  const btn: React.CSSProperties = {
    width: 28,
    height: 28,
    border: "none",
    borderRadius: "50%",
    background: "var(--pal-btn-alt)",
    color: "var(--pal-text)",
    fontSize: 15,
    fontWeight: 700,
    cursor: "pointer",
  };
  return (
    <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
      <div style={{ flex: 1, fontSize: 13 }}>{label}</div>
      <button type="button" aria-label={`${label} down`} style={btn} onClick={() => onChange(Math.max(min, value - 1))}>
        −
      </button>
      <span style={{ minWidth: 40, textAlign: "center", fontSize: 13, fontWeight: 700 }}>{value}</span>
      <button type="button" aria-label={`${label} up`} style={btn} onClick={() => onChange(Math.min(max, value + 1))}>
        +
      </button>
    </div>
  );
}

export interface LaneSettingsDockProps {
  lane: Lane;
  onOpenCcTarget: () => void;
  onOpenChain: () => void;
  onOpenKeytrack: () => void;
  onClose: () => void;
}

export function LaneSettingsDock({ lane, onOpenCcTarget, onOpenChain, onOpenKeytrack, onClose }: LaneSettingsDockProps) {
  const send = useSend();
  const openKeyboard = useTouchKeyboard();
  const [lockedPref, setLockedPref] = useLocalPref<"0" | "1">(`lane.locked.${lane.id}`, "0");
  const locked = lockedPref === "1";
  const [confirmDelete, setConfirmDelete] = useState(false);

  const playMode = lane.playMode || "sequential";
  const quantize = lane.triggerQuantize || "nextBar";
  const channel = lane.channel || 1;
  const collapsed = !!lane.collapsed;
  const midiInputs = useStoreValue((s) => s.midiInputs ?? NO_INPUTS);
  const midiIn = lane.midiInPort || "";
  // Ein gespeicherter Port, der gerade nicht angesteckt ist, bleibt wählbar
  // (sonst würde das Menü ihn stillschweigend als „Any" anzeigen).
  const inputOptions: SelectOption<string>[] = [
    { value: "", label: "Any input" },
    ...(midiIn && !midiInputs.includes(midiIn) ? [{ value: midiIn, label: `${midiIn} (offline)` }] : []),
    ...midiInputs.map((p) => ({ value: p, label: p })),
  ];

  return (
    <DockShell
      title={lane.name}
      sub={lane.role.toUpperCase()}
      onClose={onClose}
      onRename={() =>
        openKeyboard(lane.name, 24, (v) => {
          if (v) send({ t: "lane.rename", laneId: lane.id, name: v });
        })
      }
    >
      <Field label="Color">
        <ColorSwatchRow value={lane.color} onChange={(c) => send({ t: "lane.setColor", laneId: lane.id, color: c })} />
      </Field>

      <Field label="Channel">
        <SelectMenu
          variant="alt"
          className="settings-dock-row"
          title="MIDI channel"
          buttonLabel={`Ch ${channel}`}
          value={channel}
          options={CHANNEL_OPTIONS}
          onChange={(v) => send({ t: "lane.setChannel", laneId: lane.id, channel: v })}
        />
      </Field>

      <Field label="MIDI input (live play-in)">
        <SelectMenu
          variant="alt"
          className="settings-dock-row"
          title="MIDI input for this lane"
          buttonLabel={midiIn || "Any input"}
          value={midiIn}
          options={inputOptions}
          onChange={(v) => send({ t: "lane.setMidiIn", laneId: lane.id, port: v || null })}
        />
      </Field>

      <Field label="Play mode / Trigger timing">
        <div className="settings-dock-grid">
          <SelectMenu
            variant="alt"
            title="Play mode"
            buttonLabel={PLAY_MODE_SHORT[playMode] ?? playMode}
            value={playMode}
            options={PLAY_MODE_OPTIONS}
            onChange={(v) => send({ t: "lane.setPlayMode", laneId: lane.id, mode: v })}
          />
          <SelectMenu
            variant="alt"
            title="Trigger timing"
            buttonLabel={QUANTIZE_SHORT[quantize] ?? quantize}
            value={quantize}
            options={QUANTIZE_OPTIONS}
            onChange={(v) => send({ t: "lane.setTriggerQuantize", laneId: lane.id, quantize: v })}
          />
        </div>
      </Field>

      {lane.role === "cc" && (
        <Button
          variant="alt"
          className="settings-dock-row"
          onClick={() => {
            onOpenCcTarget();
            onClose();
          }}
        >
          → CC target
        </Button>
      )}

      {lane.role === "cc" && (
        <Button
          variant={lane.keytrackSourceLaneId ? "active" : "alt"}
          className="settings-dock-row"
          title="A melody lane whose played notes drive this lane's LFO key-track live — no external MIDI keyboard needed."
          onClick={() => {
            onOpenKeytrack();
            onClose();
          }}
        >
          {lane.keytrackSourceLaneId ? "♫ Keytrack source — edit …" : "♫ Keytrack source …"}
        </Button>
      )}

      <Button
        variant={lane.chainSlot ? "active" : "alt"}
        className="settings-dock-row"
        title="When a slot in this lane is triggered, also fire another lane's slot — e.g. a melody that kicks off a CC effect."
        onClick={() => {
          onOpenChain();
          onClose();
        }}
      >
        {lane.chainSlot ? "⛓ Chain trigger — edit …" : "⛓ Chain trigger …"}
      </Button>

      <Field label="State">
        <div className="settings-dock-grid">
          <Toggle
            on={lane.enabled}
            onLabel="Enabled"
            offLabel="Disabled"
            onToggle={() => send({ t: "lane.setEnabled", laneId: lane.id, enabled: !lane.enabled })}
          />
          <Toggle
            on={lane.solo}
            onLabel="Solo on"
            offLabel="Solo off"
            onToggle={() => send({ t: "lane.setSolo", laneId: lane.id, solo: !lane.solo })}
          />
          <Toggle
            on={locked}
            onLabel="Locked"
            offLabel="Unlocked"
            onToggle={() => setLockedPref(locked ? "0" : "1")}
          />
          <Toggle
            on={collapsed}
            onLabel="Collapsed"
            offLabel="Expanded"
            onToggle={() => send({ t: "lane.setCollapsed", laneId: lane.id, collapsed: !collapsed })}
          />
        </div>
      </Field>

      <Field label="Groove">
        <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
          <GrooveRow
            label="Swing"
            value={lane.swing ?? null}
            onChange={(v) => send({ t: "lane.setSwing", laneId: lane.id, swing: v ?? undefined })}
            allowInherit
          />
          <GrooveRow
            label="Humanize timing"
            value={lane.humanizeTiming ?? 0}
            onChange={(v) =>
              send({ t: "lane.setHumanize", laneId: lane.id, timing: v || undefined, velocity: lane.humanizeVelocity })
            }
          />
          <GrooveRow
            label="Humanize velocity"
            value={lane.humanizeVelocity ?? 0}
            onChange={(v) =>
              send({ t: "lane.setHumanize", laneId: lane.id, timing: lane.humanizeTiming, velocity: v || undefined })
            }
          />
          <GrooveRow
            label="Pink-noise start"
            value={lane.pinkTiming ?? 0}
            onChange={(v) => send({ t: "lane.setPinkTiming", laneId: lane.id, amount: v || undefined })}
          />
        </div>
      </Field>

      <Field label="Echo">
        <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
          <div style={{ display: "flex", gap: 6 }}>
            <Button
              variant={lane.echo ? "active" : "alt"}
              className="settings-dock-row"
              style={{ flex: 1 }}
              onClick={() =>
                send({
                  t: "lane.setEcho",
                  laneId: lane.id,
                  echo: lane.echo ? null : { repeats: 3, rateDiv: 8, decay: 0.6 },
                })
              }
            >
              {lane.echo ? "On" : "Off"}
            </Button>
          </div>
          {lane.echo && (
            <>
              <IntStepperRow
                label="Repeats"
                value={lane.echo.repeats}
                min={1}
                max={8}
                onChange={(v) => send({ t: "lane.setEcho", laneId: lane.id, echo: { ...lane.echo!, repeats: v } })}
              />
              <GrooveRow
                label="Decay"
                value={lane.echo.decay}
                onChange={(v) => send({ t: "lane.setEcho", laneId: lane.id, echo: { ...lane.echo!, decay: v ?? 0 } })}
              />
            </>
          )}
        </div>
      </Field>

      {(lane.role === "melody" || lane.role === "chord" || lane.role === "arp") && (
        <Field label="Glide">
          <div style={{ display: "flex", flexDirection: "column", gap: 8 }}>
            <div style={{ fontSize: 11, color: "var(--pal-text-dim)", marginTop: -2 }}>
              Sends CC65/CC5 to the synth — it glides legato notes itself.
            </div>
            <div style={{ display: "flex", gap: 6 }}>
              <Button
                variant={lane.glide?.enabled ? "active" : "alt"}
                className="settings-dock-row"
                style={{ flex: 1 }}
                onClick={() =>
                  send({
                    t: "lane.setGlide",
                    laneId: lane.id,
                    glide: lane.glide?.enabled ? { enabled: false, timeCc: lane.glide.timeCc } : { enabled: true, timeCc: lane.glide?.timeCc ?? 40 },
                  })
                }
              >
                {lane.glide?.enabled ? "On" : "Off"}
              </Button>
            </div>
            {lane.glide?.enabled && (
              <IntStepperRow
                label="Time"
                value={lane.glide.timeCc}
                min={0}
                max={127}
                onChange={(v) => send({ t: "lane.setGlide", laneId: lane.id, glide: { enabled: true, timeCc: v } })}
              />
            )}
          </div>
        </Field>
      )}

      {confirmDelete ? (
        <div className="settings-dock-confirm">
          <span>Delete this lane?</span>
          <div className="settings-dock-actions">
            <Button
              variant="danger"
              onClick={() => {
                onClose();
                send({ t: "lane.delete", laneId: lane.id });
              }}
            >
              Delete
            </Button>
            <Button variant="alt" onClick={() => setConfirmDelete(false)}>
              Cancel
            </Button>
          </div>
        </div>
      ) : (
        <Button variant="danger" className="settings-dock-row" disabled={locked} onClick={() => setConfirmDelete(true)}>
          ✕ Delete
        </Button>
      )}
    </DockShell>
  );
}

export interface DeviceSettingsDockProps {
  device: Device;
  onOpenAddLane: () => void;
  onClose: () => void;
}

export function DeviceSettingsDock({ device, onOpenAddLane, onClose }: DeviceSettingsDockProps) {
  const send = useSend();
  const openKeyboard = useTouchKeyboard();
  const [collapsedPref, setCollapsedPref] = useLocalPref<"0" | "1">(`device.collapsed.${device.id}`, "0");
  const collapsed = collapsedPref === "1";
  const [confirmDelete, setConfirmDelete] = useState(false);
  const laneCount = device.lanes.length;

  return (
    <DockShell
      title={device.name}
      sub={`${laneCount} lane${laneCount === 1 ? "" : "s"}`}
      onClose={onClose}
      onRename={() =>
        openKeyboard(device.name, 24, (v) => {
          if (v) send({ t: "device.rename", deviceId: device.id, name: v });
        })
      }
    >
      {!device.midiOutPort && <div className="settings-dock-warn">no MIDI port</div>}

      <Field label="Color">
        <ColorSwatchRow value={device.color} onChange={(c) => send({ t: "device.setColor", deviceId: device.id, color: c })} />
      </Field>

      <Field label="State">
        <div className="settings-dock-grid">
          <Toggle
            on={!device.muted}
            onLabel="Sounding"
            offLabel="Muted"
            onToggle={() => send({ t: "device.setMuted", deviceId: device.id, muted: !device.muted })}
          />
          <Toggle
            on={!!device.sendClock}
            onLabel="Clock On"
            offLabel="Clock Off"
            onToggle={() => send({ t: "device.setSendClock", deviceId: device.id, sendClock: !device.sendClock })}
          />
          <Toggle
            on={collapsed}
            onLabel="Collapsed"
            offLabel="Expanded"
            onToggle={() => setCollapsedPref(collapsed ? "0" : "1")}
          />
        </div>
      </Field>

      {device.sendClock && (
        <Field label="Clock speed">
          <SelectMenu
            variant="alt"
            className="settings-dock-row"
            title="Clock speed"
            buttonLabel={CLOCK_RATE_OPTIONS.find((o) => o.value === (device.clockRate ?? 1))?.label ?? "1×"}
            value={device.clockRate ?? 1}
            options={CLOCK_RATE_OPTIONS}
            onChange={(v) => send({ t: "device.setClockRate", deviceId: device.id, clockRate: v })}
          />
        </Field>
      )}

      <Button
        variant="alt"
        className="settings-dock-row"
        onClick={() => {
          onOpenAddLane();
          onClose();
        }}
      >
        ＋ Add lane
      </Button>

      {confirmDelete ? (
        <div className="settings-dock-confirm">
          <span>Delete this device?</span>
          <div className="settings-dock-actions">
            <Button
              variant="danger"
              onClick={() => {
                onClose();
                send({ t: "device.delete", deviceId: device.id });
              }}
            >
              Delete
            </Button>
            <Button variant="alt" onClick={() => setConfirmDelete(false)}>
              Cancel
            </Button>
          </div>
        </div>
      ) : (
        <Button variant="danger" className="settings-dock-row" onClick={() => setConfirmDelete(true)}>
          ✕ Delete
        </Button>
      )}
    </DockShell>
  );
}
