import { useEffect, useMemo, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { getVersion } from "@tauri-apps/api/app";
import { setTempoRange } from "./DeckPerf";
import { ACCENTS, useAppearance } from "../lib/appearance";
import { useLayout, ZOOMS } from "../lib/layout";
import { useWelcome } from "./Welcome";
import { Icon, pressable, type IconName } from "./ui";
import { api, ControllerStatus, DeviceInfo, importFolderDialog, importMusic, MidiAction, nSongs, Settings, stemPart, toast, useStore } from "../lib/api";

type Tab = "audio" | "controller" | "mixing" | "library" | "ai" | "look" | "about";

const BUFFER_SIZES = [64, 128, 256, 512, 1024, 2048];
const STYLES = ["bass_swap", "blend", "filter_sweep", "echo_out", "cut"];

const LEARNABLE: [MidiAction, string, boolean][] = [
  // action, label, per-deck
  ["play", "Play / Pause", true],
  ["cue", "Cue", true],
  ["sync", "Sync", true],
  ["pfl", "Headphone cue", true],
  ["volume", "Channel fader", true],
  ["eq_high", "EQ High", true],
  ["eq_mid", "EQ Mid", true],
  ["eq_low", "EQ Low", true],
  ["filter", "Filter", true],
  ["tempo", "Tempo slider", true],
  ["jog_touch", "Jog touch", true],
  ["jog_scratch", "Jog (scratch / bend)", true],
  ["load", "Load to deck", true],
  ["crossfader", "Crossfader", false],
  ["headphone_mix", "Headphone mix", false],
  ["browse_turn", "Browse encoder", false],
];

function pairLabel(p: [number, number] | null) {
  return p ? `${p[0] + 1}–${p[1] + 1}` : "Off";
}

/** How big the library is, and whether anything failed to analyze. */
function LibraryStats() {
  const tracks = useStore((s) => s.tracks);
  const st = useMemo(() => {
    const songs = tracks.filter((t) => !stemPart(t));
    const secs = songs.reduce((a, t) => a + (t.duration || 0), 0);
    return {
      n: songs.length,
      h: Math.floor(secs / 3600),
      m: Math.round((secs % 3600) / 60),
      failed: songs.filter((t) => t.status === "error").length,
      waiting: songs.filter((t) => t.status !== "ok" && t.status !== "error").length,
    };
  }, [tracks]);
  if (!st.n) return null;
  return (
    <Row label="In the library">
      <span className="dim">
        {nSongs(st.n)} · {st.h ? `${st.h} h ${st.m} min` : `${st.m} min`}
        {st.waiting ? ` · ${st.waiting} analyzing` : ""}
      </span>
      {st.failed > 0 && (
        <button
          className="btn small"
          onClick={() => {
            useStore.getState().setShowPrefs(false);
            useLayout.setState({ lib: true });
            useStore.setState({ view: "collection", search: "is:failed" });
          }}
        >
          {st.failed} failed — show
        </button>
      )}
    </Row>
  );
}

const PRESET_NAMES: Record<string, string> = {
  "ddj-flx4": "Pioneer DDJ-FLX4 / DDJ-400",
  "ddj-200": "Pioneer DDJ-200",
  "prime-go": "Denon DJ Prime Go (Computer Mode)",
  none: "None (MIDI Learn only)",
};

function Row({ label, hint, children }: { label: string; hint?: string; children: React.ReactNode }) {
  return (
    <div className="pref-row">
      <div className="pref-label">
        {label}
        {hint && <div className="pref-hint">{hint}</div>}
      </div>
      <div className="pref-control">{children}</div>
    </div>
  );
}

function Toggle({ on, onChange }: { on: boolean; onChange: (v: boolean) => void }) {
  return (
    <button className={`toggle ${on ? "on" : ""}`} onClick={() => onChange(!on)}>
      <span />
    </button>
  );
}

export function Preferences() {
  const show = useStore((s) => s.showPrefs);
  const setShow = useStore((s) => s.setShowPrefs);
  const engine = useStore((s) => s.ui?.engine);
  const [tab, setTab] = useState<Tab>("audio");
  const [draft, setDraft] = useState<Settings | null>(null);
  const [devices, setDevices] = useState<DeviceInfo[]>([]);
  const [ctl, setCtl] = useState<ControllerStatus | null>(null);
  const [claude, setClaude] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [folders, setFolders] = useState<string[]>([]);
  const loadFolders = () => api.getFolders().then((f) => setFolders(Array.isArray(f) ? f : [])).catch(() => {});
  useEffect(() => {
    if (show && tab === "library") loadFolders();
  }, [show, tab]);

  useEffect(() => {
    if (!show) return;
    api.getSettings().then(setDraft);
    api.listAudioDevices().then(setDevices);
    api.connectionInfo().then((i) => setClaude(i.claude_path));
  }, [show]);

  // pick up bindings saved by MIDI Learn so Apply doesn't overwrite them
  useEffect(() => {
    const p = listen("midi://learned", () =>
      api.getSettings().then((s) => setDraft((d) => (d ? { ...d, controller: { ...d.controller, learned: s.controller.learned } } : d))),
    );
    return () => void p.then((u) => u());
  }, []);

  useEffect(() => {
    if (!show || tab !== "controller") return;
    const tick = () => api.controllerStatus().then(setCtl);
    tick();
    const i = setInterval(tick, 300);
    return () => clearInterval(i);
  }, [show, tab]);

  if (!show || !draft) return null;

  const set = (fn: (d: Settings) => void) => {
    const next: Settings = JSON.parse(JSON.stringify(draft));
    fn(next);
    setDraft(next);
  };

  const devName = draft.audio.device ?? devices.find((d) => d.is_default)?.name ?? "";
  const dev = devices.find((d) => d.name === devName);
  const channels = dev?.max_channels ?? engine?.channels ?? 2;
  const pairs: [number, number][] = [];
  for (let c = 0; c + 1 < channels; c += 2) pairs.push([c, c + 1]);
  const ddj = devices.find((d) => /ddj|pioneer|prime ?go/i.test(d.name) && d.max_channels >= 4);

  const apply = async (close: boolean) => {
    setBusy(true);
    try {
      const info = await api.saveSettings(draft);
      setTempoRange(draft.mixing.tempo_slider_pct);
      if (info) toast(`Audio: ${info.device} · ${info.sample_rate} Hz${info.latency_ms ? ` · ${info.latency_ms.toFixed(1)} ms` : ""}`);
      else toast("Preferences saved");
      if (close) setShow(false);
    } catch (e) {
      toast(`Couldn't apply: ${e}`);
    } finally {
      setBusy(false);
    }
  };

  const latency = draft.audio.buffer_size ? (draft.audio.buffer_size / (draft.audio.sample_rate ?? engine?.sample_rate ?? 48000)) * 1000 : null;

  return (
    <div className="modal-bg" onClick={() => setShow(false)}>
      <div className="modal prefs" onClick={(e) => e.stopPropagation()}>
        <div className="prefs-side">
          <div className="modal-title">Preferences</div>
          {(
            [
              ["audio", "Audio", "speaker"],
              ["controller", "Controller", "sliders"],
              ["mixing", "Mixing", "waves"],
              ["library", "Library", "folder"],
              ["ai", "AI DJ", "sparkles"],
              ["look", "Appearance", "palette"],
              ["about", "About", "info"],
            ] as [Tab, string, IconName][]
          ).map(([t, l, ic]) => (
            <div key={t} className={`side-item ${tab === t ? "on" : ""}`} onClick={() => setTab(t)} {...pressable(() => setTab(t), "tab")} aria-selected={tab === t}>
              <Icon name={ic} size={14} />
              {l}
            </div>
          ))}
        </div>
        <div className="prefs-main">
          {tab === "audio" && (
            <>
              <h3>Audio output</h3>
              {engine?.audio_error && <div className="pref-error">Last error: {engine.audio_error}</div>}
              {ddj && (draft.audio.device !== ddj.name || !draft.audio.cue_out) && (
                <div className="pref-callout">
                  <b>{ddj.name}</b> detected.
                  <button
                    className="btn small primary"
                    onClick={() =>
                      set((d) => {
                        d.audio.device = ddj.name;
                        d.audio.master_out = [0, 1];
                        d.audio.cue_out = [2, 3];
                      })
                    }
                  >
                    Use controller sound card (Master 1–2, Headphones 3–4)
                  </button>
                </div>
              )}
              <Row label="Output device">
                <select
                  value={draft.audio.device ?? ""}
                  onChange={(e) =>
                    set((d) => {
                      d.audio.device = e.target.value || null;
                      d.audio.sample_rate = null;
                      d.audio.buffer_size = null;
                      d.audio.master_out = null;
                      d.audio.cue_out = null;
                    })
                  }
                >
                  <option value="">System default{devices.find((d) => d.is_default) ? ` (${devices.find((d) => d.is_default)!.name})` : ""}</option>
                  {devices.map((d) => (
                    <option key={d.name} value={d.name}>
                      {d.name} — {d.max_channels} ch
                    </option>
                  ))}
                </select>
              </Row>
              <Row label="Sample rate">
                <select value={draft.audio.sample_rate ?? ""} onChange={(e) => set((d) => void (d.audio.sample_rate = e.target.value ? Number(e.target.value) : null))}>
                  <option value="">Device default</option>
                  {(dev?.sample_rates ?? [44100, 48000]).map((r) => (
                    <option key={r} value={r}>
                      {(r / 1000).toFixed(1)} kHz
                    </option>
                  ))}
                </select>
              </Row>
              <Row label="Buffer size">
                <select value={draft.audio.buffer_size ?? ""} onChange={(e) => set((d) => void (d.audio.buffer_size = e.target.value ? Number(e.target.value) : null))}>
                  <option value="">Device default</option>
                  {BUFFER_SIZES.filter((b) => (dev?.buffer_min ?? 0) <= b && b <= (dev?.buffer_max ?? 1e9)).map((b) => (
                    <option key={b} value={b}>
                      {b} samples
                    </option>
                  ))}
                </select>
                {latency != null && <span className="pref-hint inline">≈ {latency.toFixed(1)} ms</span>}
              </Row>
              <h3>Output routing</h3>
              <Row label="Master out">
                <select
                  value={pairLabel(draft.audio.master_out ?? [0, 1])}
                  onChange={(e) => set((d) => void (d.audio.master_out = pairs.find((p) => pairLabel(p) === e.target.value) ?? [0, 1]))}
                >
                  {pairs.map((p) => (
                    <option key={pairLabel(p)}>{pairLabel(p)}</option>
                  ))}
                </select>
              </Row>
              <Row label="Headphones out" hint={channels < 4 ? "Needs a 4-channel interface" : undefined}>
                <select
                  value={pairLabel(draft.audio.cue_out)}
                  disabled={channels < 4}
                  onChange={(e) => set((d) => void (d.audio.cue_out = pairs.find((p) => pairLabel(p) === e.target.value) ?? null))}
                >
                  <option>Off</option>
                  {pairs
                    .filter((p) => pairLabel(p) !== pairLabel(draft.audio.master_out ?? [0, 1]))
                    .map((p) => (
                      <option key={pairLabel(p)}>{pairLabel(p)}</option>
                    ))}
                </select>
              </Row>
              <Row label="Master limiter">
                <Toggle on={draft.mixing.limiter} onChange={(v) => set((d) => void (d.mixing.limiter = v))} />
              </Row>
              <div className="pref-status">
                Now: {engine?.output} · {engine?.sample_rate} Hz · {engine?.channels} ch · master {pairLabel(engine?.master_out ?? [0, 1])} · headphones{" "}
                {pairLabel(engine?.cue_out ?? null)}
              </div>
            </>
          )}

          {tab === "controller" && (
            <>
              <h3>MIDI controller</h3>
              <Row label="Enable controllers">
                <Toggle on={draft.controller.enabled} onChange={(v) => set((d) => void (d.controller.enabled = v))} />
              </Row>
              <Row label="Device">
                <select value={draft.controller.port ?? ""} onChange={(e) => set((d) => void (d.controller.port = e.target.value || null))}>
                  <option value="">Auto-detect</option>
                  {(ctl?.inputs ?? []).map((n) => (
                    <option key={n}>{n}</option>
                  ))}
                </select>
                <button className="btn small" onClick={() => api.controllerReconnect()}>
                  Reconnect
                </button>
              </Row>
              <Row label="Use controller's sound card" hint="Master 1–2, headphones 3–4">
                <Toggle on={draft.controller.auto_audio} onChange={(v) => set((d) => void (d.controller.auto_audio = v))} />
              </Row>
              <Row label="Mapping preset" hint={draft.controller.preset === "auto" && ctl?.connected ? `In use: ${PRESET_NAMES[ctl.preset] ?? ctl.preset}` : undefined}>
                <select value={draft.controller.preset} onChange={(e) => set((d) => void (d.controller.preset = e.target.value))}>
                  <option value="auto">Auto (from the device name)</option>
                  <option value="ddj-flx4">{PRESET_NAMES["ddj-flx4"]}</option>
                  <option value="ddj-200">{PRESET_NAMES["ddj-200"]}</option>
                  <option value="prime-go">{PRESET_NAMES["prime-go"]}</option>
                  <option value="none">{PRESET_NAMES.none}</option>
                </select>
              </Row>
              <Row label="Jog sensitivity">
                <input
                  type="range"
                  min={0.2}
                  max={3}
                  step={0.1}
                  value={draft.controller.jog_sensitivity}
                  onChange={(e) => set((d) => void (d.controller.jog_sensitivity = Number(e.target.value)))}
                />
                <span className="pref-hint inline">{draft.controller.jog_sensitivity.toFixed(1)}×</span>
              </Row>
              <div className="pref-status">
                {ctl?.connected ? (
                  <span className="ok">
                    <span className="status-dot on" />
                    Connected: {ctl.connected}
                  </span>
                ) : (
                  <span className="dim">
                    <span className="status-dot" />
                    No controller connected{ctl?.inputs.length ? ` (${ctl.inputs.length} MIDI input${ctl.inputs.length > 1 ? "s" : ""} found)` : " — plug one in via USB"}</span>
                )}
                {ctl?.error && <div className="pref-error">{ctl.error}</div>}
              </div>
              <div className="midi-monitor">
                <div className="pref-hint">MIDI monitor</div>
                <div className="mono">{ctl?.monitor.length ? ctl.monitor.slice(-6).join("   ") : "move a control…"}</div>
              </div>

              <h3>MIDI Learn {ctl?.learning && <span className="learning">— move or press a control now… <button className="btn small" onClick={() => api.midiCancelLearn()}>Cancel</button></span>}</h3>
              <div className="learn-grid">
                {LEARNABLE.map(([action, label, perDeck]) => (
                  <div key={action} className="learn-row">
                    <span>{label}</span>
                    {(perDeck ? [0, 1] : [0]).map((deck) => {
                      const bound = draft.controller.learned.find((b) => b.action === action && b.deck === deck);
                      const active = ctl?.learning?.action === action && ctl.learning.deck === deck;
                      return (
                        <button
                          key={deck}
                          className={`btn small ${active ? "primary" : ""}`}
                          onClick={() => api.midiLearn(action, deck)}
                        >
                          {perDeck ? `Deck ${deck + 1}` : "Learn"}
                          {bound ? ` · ${bound.status.toString(16).toUpperCase()} ${bound.data1.toString(16).toUpperCase().padStart(2, "0")}` : ""}
                        </button>
                      );
                    })}
                  </div>
                ))}
              </div>
              {draft.controller.learned.length > 0 && (
                <button
                  className="btn small danger"
                  onClick={() => api.midiClearLearned(null).then(() => set((d) => void (d.controller.learned = [])))}
                >
                  Clear {draft.controller.learned.length} custom mapping{draft.controller.learned.length > 1 ? "s" : ""}
                </button>
              )}
            </>
          )}

          {tab === "mixing" && (
            <>
              <h3>Mixing</h3>
              <Row label="Sync range">
                <select value={draft.mixing.sync_range_pct} onChange={(e) => set((d) => void (d.mixing.sync_range_pct = Number(e.target.value)))}>
                  {[4, 6, 8, 10, 16].map((r) => (
                    <option key={r} value={r}>
                      ±{r}%
                    </option>
                  ))}
                </select>
              </Row>
              <Row label="Tempo slider range">
                <select value={draft.mixing.tempo_slider_pct} onChange={(e) => set((d) => void (d.mixing.tempo_slider_pct = Number(e.target.value)))}>
                  {[6, 8, 10, 16, 100].map((r) => (
                    <option key={r} value={r}>
                      {r >= 100 ? "Wide (±100%)" : `±${r}%`}
                    </option>
                  ))}
                </select>
              </Row>
              <Row label="Default transition">
                <select value={draft.mixing.default_style} onChange={(e) => set((d) => void (d.mixing.default_style = e.target.value))}>
                  {STYLES.map((s) => (
                    <option key={s} value={s}>
                      {s.replace("_", " ")}
                    </option>
                  ))}
                </select>
              </Row>
              <Row label="Quantize">
                <Toggle on={draft.mixing.quantize} onChange={(v) => set((d) => void (d.mixing.quantize = v))} />
              </Row>
              <Row
                label="Prepare vocals / music"
                hint="For songs on the decks"
              >
                <Toggle on={draft.mixing.auto_stems} onChange={(v) => set((d) => void (d.mixing.auto_stems = v))} />
              </Row>
              <Row
                label="Prepare the whole library"
                hint="Every song, in the background"
              >
                <Toggle on={draft.mixing.prepare_library} onChange={(v) => set((d) => void (d.mixing.prepare_library = v))} />
              </Row>
            </>
          )}

          {tab === "library" && (
            <>
              <h3>Music folders</h3>
              {folders.map((f) => (
                <Row key={f} label={f.split("/").filter(Boolean).pop() ?? f} hint={f.replace(/^\/Users\/[^/]+/, "~")}>
                  <button className="btn small" title="Pick up new and changed songs" onClick={() => importMusic([f])}>
                    Rescan
                  </button>
                </Row>
              ))}
              <Row label={folders.length ? "Another folder" : "No folders yet"}>
                <button className="btn small" onClick={() => importFolderDialog().then(loadFolders)}>
                  Add a folder…
                </button>
                {folders.length > 1 && (
                  <button className="btn small" onClick={() => importMusic(folders)}>
                    Rescan all
                  </button>
                )}
              </Row>
              <LibraryStats />
              <h3>Analysis</h3>
              <Row label="BPM range" hint="DnB crates: 140–190">
                <input type="number" value={draft.library.bpm_min} onChange={(e) => set((d) => void (d.library.bpm_min = Number(e.target.value)))} />
                <span className="dim">to</span>
                <input type="number" value={draft.library.bpm_max} onChange={(e) => set((d) => void (d.library.bpm_max = Number(e.target.value)))} />
              </Row>
              <Row label="Re-analyze">
                <button
                  className="btn small"
                  onClick={async () => {
                    await api.saveSettings(draft);
                    const n = await api.reanalyzeAll();
                    toast(`Re-analyzing ${n} tracks`);
                  }}
                >
                  Re-analyze library
                </button>
              </Row>
            </>
          )}

          {tab === "ai" && (
            <>
              <h3>AI DJ</h3>
              <Row label="Claude Code">{claude ? <span className="ok">
                    <span className="status-dot on" />
                    {claude}
                  </span> : <span className="pref-error">Not found</span>}</Row>
              <Row label="Keep the set going">
                <Toggle on={draft.ai.auto_extend} onChange={(v) => set((d) => void (d.ai.auto_extend = v))} />
              </Row>
              <Row label="AI cursor">
                <Toggle on={draft.ai.cursor} onChange={(v) => set((d) => void (d.ai.cursor = v))} />
              </Row>
              <Row label="Model" hint="Empty = default">
                <input type="text" placeholder="default" value={draft.ai.model ?? ""} onChange={(e) => set((d) => void (d.ai.model = e.target.value || null))} />
              </Row>
            </>
          )}

          {tab === "look" && <Appearance />}
          {tab === "about" && <About />}

          <div className="prefs-footer">
            <button className="btn" onClick={() => setShow(false)}>
              Cancel
            </button>
            <button className="btn" disabled={busy} onClick={() => apply(false)}>
              Apply
            </button>
            <button className="btn primary" disabled={busy} onClick={() => apply(true)}>
              OK
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}

function About() {
  const [version, setVersion] = useState<string | null>(null);
  useEffect(() => {
    getVersion()
      .then(setVersion)
      .catch(() => setVersion(null));
  }, []);
  return (
    <div className="about">
      <img className="about-logo" src="/penguin.svg" alt="" />
      <div className="about-name">Waddle</div>
      <div className="about-version">{version ? `Version ${version}` : "\u00a0"}</div>
      <div className="about-tag">Your AI DJ copilot</div>
      <div className="about-meta">
        <div>
          <span>Made by</span>
          <b>hackyguru</b>
        </div>
        <div>
          <span>Source</span>
          <b className="select">github.com/hackyguru/waddle</b>
        </div>
        <div>
          <span>License</span>
          <b>AGPL-3.0, no warranty</b>
        </div>
      </div>
      <button className="btn" onClick={() => (useStore.getState().setShowPrefs(false), useWelcome.setState({ open: true }))}>
        Welcome tour
      </button>
    </div>
  );
}

/** Accent colour and layout choices: they apply straight away, no Apply needed. */
function Appearance() {
  const accent = useAppearance((s) => s.accent);
  const waves = useLayout((s) => s.waves);
  const compact = useLayout((s) => s.compact);
  const zoom = useLayout((s) => s.zoom);
  return (
    <>
      <h3>Look</h3>
      <Row label="Accent">
        <div className="accent-swatches">
          {Object.entries(ACCENTS).map(([name, [c]]) => (
            <button
              key={name}
              className={`accent-swatch ${accent === name ? "on" : ""}`}
              style={{ background: c }}
              title={name}
              onClick={() => useAppearance.setState({ accent: name })}
            />
          ))}
          <label className={`accent-swatch custom ${accent.startsWith("#") ? "on" : ""}`} title="Your own colour" style={accent.startsWith("#") ? { background: accent } : undefined}>
            <input
              type="color"
              value={accent.startsWith("#") ? accent : ACCENTS[accent]?.[0] ?? "#8b7cff"}
              onChange={(e) => useAppearance.setState({ accent: e.target.value })}
            />
          </label>
        </div>
      </Row>
      <Row label="Interface size" hint="⌘+ ⌘− anywhere">
        <select value={zoom} onChange={(e) => useLayout.setState({ zoom: Number(e.target.value) })}>
          {ZOOMS.map((z) => (
            <option key={z} value={z}>
              {Math.round(z * 100)}%
            </option>
          ))}
        </select>
      </Row>
      <Row label="Big waveforms">
        <Toggle on={waves} onChange={(v) => useLayout.setState({ waves: v })} />
      </Row>
      <Row label="Compact library">
        <Toggle on={compact} onChange={(v) => useLayout.setState({ compact: v })} />
      </Row>
    </>
  );
}
