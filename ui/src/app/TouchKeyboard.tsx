//! On-Screen Touch-Keyboard (kein OS-Keyboard, siehe ARCHITECTURE.md §7) —
//! React-Port von ui/keyboard.ts. Global als Provider gemountet; jede
//! Komponente ruft `useTouchKeyboard().open(current, maxLen, onDone)` auf,
//! ohne das Keyboard selbst durchreichen zu müssen.

import { createContext, useContext, useEffect, useRef, useState, type ReactNode } from "react";
import { Button } from "./widgets/Button";

const ROWS = ["1234567890", "qwertzuiop", "asdfghjkl", "yxcvbnm"];
/** Symbole, die reine Buchstaben/Ziffern nicht abdecken, aber für Tokens
 *  (GitHub PATs: „ghp_…“, „github_pat_…") und Repo-/Nutzernamen (Bindestriche)
 *  gebraucht werden. ⇧ neben dran togglet Groß-/Kleinschreibung der Buchstaben. */
const SYMBOLS = ["-", "_", ".", "@", "/", ":"];

type OpenFn = (current: string, maxLen: number, done: (v: string | null) => void) => void;

const Ctx = createContext<OpenFn | null>(null);

export function useTouchKeyboard(): OpenFn {
  const ctx = useContext(Ctx);
  if (!ctx) throw new Error("useTouchKeyboard() used outside <TouchKeyboardProvider>");
  return ctx;
}

interface Session {
  value: string;
  maxLen: number;
  /** true = der vorhandene Text ist "markiert": der nächste Tastendruck
   *  ersetzt ihn komplett (wie Select-All beim Fokussieren eines Feldes).
   *  ⌫ oder ein Tipp auf den Text hebt die Markierung auf → normales Weiter-
   *  tippen am bestehenden String. */
  primed: boolean;
  done: (v: string | null) => void;
}

export function TouchKeyboardProvider({ children }: { children: ReactNode }) {
  const [session, setSession] = useState<Session | null>(null);
  // Toggle statt Einmal-Shift — bei Tokens/Repo-Namen folgen oft mehrere
  // Großbuchstaben hintereinander (z.B. "ghp_", Präfixe), ein Einmal-Shift
  // würde nach jedem Zeichen wieder zurückfallen.
  const [caps, setCaps] = useState(false);
  // Eingeklappt: nur eine schmale Leiste mit Text + OK/Abbrechen, der Rest des
  // Bildschirms bleibt sichtbar und bedienbar. Die Eingabe läuft weiter.
  const [collapsed, setCollapsed] = useState(false);

  const open: OpenFn = (current, maxLen, done) => {
    setSession({ value: current, maxLen, primed: current.length > 0, done });
    setCaps(false);
    setCollapsed(false);
  };

  const close = (result: string | null) => {
    session?.done(result);
    setSession(null);
  };

  // Hardware-Tastatur (z.B. USB am Pi): solange die Bildschirmtastatur offen ist,
  // tippt sie mit. Beim Öffnen den Fokus von Buttons nehmen, damit Leertaste/Enter
  // nicht nebenbei einen Knopf auslösen. Strg/Cmd-Kombinationen und Funktionstasten
  // (Alt+F4, F5 …) bleiben unberührt — nur einzelne Zeichen, ⌫, Enter und Esc werden
  // abgefangen. Normale Eingabefelder behalten ihre Tastatur.
  const live = useRef({ session, close, caps });
  live.current = { session, close, caps };
  const [hwSeen, setHwSeen] = useState(false);
  const isOpen = session !== null;
  useEffect(() => {
    if (!isOpen) return;
    (document.activeElement as HTMLElement | null)?.blur?.();
    const mac = /Mac/i.test(navigator.platform);
    const onKey = (e: KeyboardEvent) => {
      if (e.isComposing) return;
      const t = e.target as HTMLElement | null;
      if (t && (t.tagName === "INPUT" || t.tagName === "TEXTAREA" || t.isContentEditable)) return;
      const altGr = e.getModifierState("AltGraph");
      // AltGr (Linux/Windows) bzw. Option (Mac) erzeugt Zeichen wie @ — sonst sind Strg/Alt/Cmd Shortcuts.
      if (!altGr && (e.ctrlKey || e.metaKey || (e.altKey && !mac))) return;
      const { session: s, close: closeNow } = live.current;
      if (!s) return;
      if (e.key === "Enter") {
        e.preventDefault();
        setHwSeen(true);
        closeNow(s.value.trim());
      } else if (e.key === "Escape") {
        e.preventDefault();
        setHwSeen(true);
        closeNow(null);
      } else if (e.key === "Backspace") {
        e.preventDefault();
        setHwSeen(true);
        setSession((cur) => (cur ? { ...cur, value: cur.value.slice(0, -1), primed: false } : cur));
      } else if (e.key.length === 1) {
        e.preventDefault();
        setHwSeen(true);
        const ch = e.key; // schon mit Shift/Layout der echten Tastatur — nicht mit ⇧ der Bildschirmtastatur mischen
        setSession((cur) => {
          if (!cur) return cur;
          if (cur.primed) return { ...cur, value: ch.slice(0, cur.maxLen), primed: false };
          return cur.value.length < cur.maxLen ? { ...cur, value: cur.value + ch } : cur;
        });
      }
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [isOpen]);

  const type = (ch: string) => {
    const out = caps ? ch.toUpperCase() : ch;
    setSession((s) => {
      if (!s) return s;
      // Markiert → der erste Tastendruck fängt einen frischen String an.
      if (s.primed) return { ...s, value: out.slice(0, s.maxLen), primed: false };
      return s.value.length < s.maxLen ? { ...s, value: s.value + out } : s;
    });
  };

  const backspace = () => {
    // ⌫ editiert den bestehenden Text weiter, statt ihn (markiert) zu ersetzen.
    setSession((s) => (s ? { ...s, value: s.value.slice(0, -1), primed: false } : s));
  };

  // Tipp auf die Anzeige: Text wieder "markieren" (nächster Tastendruck ersetzt)
  // bzw. Markierung lösen, wenn er schon markiert war.
  const toggleSelect = () => {
    setSession((s) => (s && s.value.length > 0 ? { ...s, primed: !s.primed } : s));
  };

  return (
    <Ctx.Provider value={open}>
      {children}
      {session && collapsed && (
        <div
          style={{
            position: "fixed",
            left: "50%",
            bottom: 8,
            transform: "translateX(-50%)",
            width: "min(720px, calc(100vw - 16px))",
            boxSizing: "border-box",
            display: "flex",
            alignItems: "center",
            gap: 8,
            padding: 8,
            borderRadius: 14,
            background: "rgba(17, 17, 17, 0.97)",
            border: "1.5px solid rgba(255, 255, 255, 0.3)",
            zIndex: 100,
          }}
        >
          <Button style={{ width: 52, height: 46, fontSize: 20 }} onClick={() => setCollapsed(false)}>
            ▲
          </Button>
          <div
            onClick={() => setCollapsed(false)}
            style={{
              flex: 1,
              minWidth: 0,
              fontSize: 22,
              fontWeight: 700,
              overflow: "hidden",
              textOverflow: "ellipsis",
              whiteSpace: "nowrap",
              cursor: "pointer",
            }}
          >
            {session.value || " "}
          </div>
          <Button variant="danger" style={{ height: 46, padding: "0 16px", fontSize: 16 }} onClick={() => close(null)}>
            Cancel
          </Button>
          <Button variant="active" style={{ height: 46, padding: "0 20px", fontSize: 16 }} onClick={() => close(session.value.trim())}>
            OK
          </Button>
        </div>
      )}
      {session && !collapsed && (
        <div
          style={{
            position: "fixed",
            inset: 0,
            background: "rgba(0, 0, 0, 0.85)",
            display: "flex",
            flexDirection: "column",
            justifyContent: "flex-end",
            // Über den angedockten Menüs (block-dock / settings-dock, z-index 30)
            // — von dort aus wird umbenannt, und das Menü darf die Tastatur
            // nicht verdecken.
            zIndex: 100,
          }}
        >
          <div style={{ textAlign: "center", padding: "0 16px 12px", position: "relative" }}>
            <Button
              style={{ position: "absolute", right: 16, top: 0, width: 64, height: 44, fontSize: 20 }}
              onClick={() => setCollapsed(true)}
              aria-label="Collapse keyboard"
            >
              ▼
            </Button>
            <span
              onClick={toggleSelect}
              style={{
                display: "inline-block",
                fontSize: 34,
                fontWeight: 700,
                cursor: "pointer",
                padding: "2px 12px",
                borderRadius: 8,
                background: session.primed ? "var(--pal-btn-active)" : "transparent",
                color: session.primed ? "var(--pal-white)" : "inherit",
              }}
            >
              {session.value || " "}
            </span>
            {hwSeen && (
              <div style={{ fontSize: 12, color: "var(--pal-text-dim)", marginTop: 4 }}>
                Keyboard: type · Enter = OK · Esc = Cancel · Backspace
              </div>
            )}
          </div>
          <div
            style={{
              background: "rgba(17, 17, 17, 0.97)",
              borderRadius: "18px 18px 0 0",
              padding: 10,
              // Auf dem 1280er-Querformat-Panel zentriert und begrenzt, damit
              // die Funktionsreihe (⌫/Space/Cancel/OK) mit den Buchstaben-
              // reihen fluchtet statt über die volle Breite zu laufen.
              width: "100%",
              maxWidth: 1180,
              margin: "0 auto",
              boxSizing: "border-box",
              // 6 Reihen (inkl. Symbol-Reihe) + Anzeige passen bei 1280×720
              // ohne Scrollen rein; auf sehr flachen Viewports scrollt die
              // Tastatur intern, damit OK/Cancel erreichbar bleiben statt
              // unter den Bildschirmrand zu rutschen.
              maxHeight: "90vh",
              overflowY: "auto",
            }}
          >
            {ROWS.map((row, i) => (
              <div key={row} className="kb-row">
                {i === ROWS.length - 1 && (
                  <Button
                    variant={caps ? "active" : undefined}
                    className="kb-key"
                    // Feste Breite (~1,5 Tasten) — NICHT flex-grow, sonst
                    // frisst ⇧ die ganze Restbreite dieser Reihe und sie
                    // fluchtet nicht mehr mit den übrigen.
                    style={{ flex: "none", width: "min(150px, 14vw)" }}
                    onClick={() => setCaps((c) => !c)}
                  >
                    ⇧
                  </Button>
                )}
                {row.split("").map((ch) => (
                  <Button key={ch} className="kb-key" onClick={() => type(ch)}>
                    {caps ? ch.toUpperCase() : ch}
                  </Button>
                ))}
              </div>
            ))}
            <div className="kb-row">
              {SYMBOLS.map((ch) => (
                <Button key={ch} className="kb-key" onClick={() => type(ch)}>
                  {ch}
                </Button>
              ))}
            </div>
            <div className="kb-row">
              <Button className="kb-key" style={{ flex: "2 1 0" }} onClick={backspace}>
                ⌫
              </Button>
              <Button className="kb-key" style={{ flex: "5 1 0" }} onClick={() => type(" ")}>
                Space
              </Button>
              <Button variant="danger" className="kb-key" style={{ flex: "2.2 1 0" }} onClick={() => close(null)}>
                Cancel
              </Button>
              <Button variant="active" className="kb-key" style={{ flex: "2.2 1 0" }} onClick={() => close(session.value.trim())}>
                OK
              </Button>
            </div>
          </div>
        </div>
      )}
    </Ctx.Provider>
  );
}
