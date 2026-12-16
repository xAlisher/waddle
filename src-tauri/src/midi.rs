//! MIDI controllers: auto-detect + connect, built-in Pioneer DDJ-FLX4 / DDJ-400,
//! DDJ-200 and Denon DJ Prime Go presets (message maps from Mixxx's open-source
//! mappings), MIDI Learn for anything else, LED feedback and the FLX4 keepalive.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, Receiver, Sender};
use midir::{MidiInput, MidiInputConnection, MidiOutput, MidiOutputConnection};
use serde::{Deserialize, Serialize};
use tauri::Emitter;

use crate::core::Core;
use crate::engine::{Cmd, Param};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Play,
    Cue,
    CueStart,
    Sync,
    Pfl,
    JogTouch,
    JogScratch,
    JogBend,
    JogSearch,
    Tempo,
    Volume,
    EqHigh,
    EqMid,
    EqLow,
    Filter,
    Crossfader,
    HeadphoneMix,
    BrowseTurn,
    BrowsePress,
    Load,
    HotCue,
    HotCueClear,
    /// Pad modes (the controller's own HOT CUE / BEAT LOOP / BEAT JUMP / SAMPLER / PAD FX buttons
    /// switch which notes the pads send).
    BeatLoopPad,
    BeatJumpPad,
    SamplerPad,
    SamplerPadStop,
    PadFx1,
    PadFx2,
    /// A SHIFT button that the controller reports as its own note (DDJ-200). Held SHIFT turns
    /// the jog wheel's outer ring into a library browser.
    Shift,
    /// A headphone MASTER button (DDJ-200): toggles the headphones between cue and master.
    HeadphoneMaster,
    /// Tempo fader that reports the other way round to the Pioneer ones: a higher value is
    /// faster (Denon Prime Go, as Mixxx's mapping reads it).
    TempoRev,
    /// Jog wheel that reports its absolute position as a 14-bit value (Denon Prime Go):
    /// turned into relative ticks, scratch while the top is touched, nudge otherwise.
    JogWheelAbs,
}

/// BEAT LOOP pads: loop sizes in beats.
pub const PAD_LOOPS: [f64; 8] = [0.25, 0.5, 1.0, 2.0, 4.0, 8.0, 16.0, 32.0];
/// BEAT JUMP pads: top row ◀1 ▶1 ◀4 ▶4, bottom ◀8 ▶8 ◀16 ▶16.
pub const PAD_JUMPS: [f64; 8] = [-1.0, 1.0, -4.0, 4.0, -8.0, 8.0, -16.0, 16.0];
/// PAD FX pads (held = on): (effect, beats).
pub const PAD_FX1: [(crate::fx::FxKind, f32); 8] = {
    use crate::fx::FxKind::*;
    [(Echo, 0.5), (Echo, 0.75), (PingPong, 0.5), (Spiral, 0.25), (Reverb, 4.0), (Flanger, 16.0), (Phaser, 16.0), (Trans, 0.25)]
};
pub const PAD_FX2: [(crate::fx::FxKind, f32); 8] = {
    use crate::fx::FxKind::*;
    [(Roll, 1.0), (Roll, 0.5), (Roll, 0.25), (Roll, 0.125), (Trans, 0.125), (Trans, 0.0625), (Delay, 0.75), (Reverb, 16.0)]
};

impl Action {
    pub fn is_button(self) -> bool {
        matches!(
            self,
            Action::Play
                | Action::Cue
                | Action::CueStart
                | Action::Sync
                | Action::Pfl
                | Action::JogTouch
                | Action::BrowsePress
                | Action::Load
                | Action::HotCue
                | Action::HotCueClear
                | Action::BeatLoopPad
                | Action::BeatJumpPad
                | Action::SamplerPad
                | Action::SamplerPadStop
                | Action::PadFx1
                | Action::PadFx2
                | Action::Shift
                | Action::HeadphoneMaster
        )
    }
    pub fn is_global(self) -> bool {
        matches!(self, Action::Crossfader | Action::HeadphoneMix | Action::HeadphoneMaster | Action::BrowseTurn | Action::BrowsePress)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Binding {
    pub status: u8,
    pub data1: u8,
    pub action: Action,
    #[serde(default)]
    pub deck: usize,
    /// For 14-bit controls: data1 of the LSB message (same status).
    #[serde(default)]
    pub lsb: Option<u8>,
    /// Hot cue pad index (0..8).
    #[serde(default)]
    pub index: u8,
}

fn b(status: u8, data1: u8, action: Action, deck: usize) -> Binding {
    Binding { status, data1, action, deck, lsb: None, index: 0 }
}
fn b14(status: u8, data1: u8, lsb: u8, action: Action, deck: usize) -> Binding {
    Binding { status, data1, action, deck, lsb: Some(lsb), index: 0 }
}

/// Pioneer DDJ-FLX4 (and DDJ-400, same messages for these controls).
pub fn preset_flx4() -> Vec<Binding> {
    let mut v = Vec::new();
    for d in 0..2usize {
        let n = 0x90 + d as u8;
        let c = 0xB0 + d as u8;
        v.push(b(n, 0x0B, Action::Play, d));
        v.push(b(n, 0x0C, Action::Cue, d));
        v.push(b(n, 0x48, Action::CueStart, d));
        v.push(b(n, 0x58, Action::Sync, d));
        v.push(b(n, 0x54, Action::Pfl, d));
        v.push(b(n, 0x36, Action::JogTouch, d));
        v.push(b(c, 0x22, Action::JogScratch, d));
        v.push(b(c, 0x23, Action::JogBend, d));
        v.push(b(c, 0x21, Action::JogBend, d));
        v.push(b(c, 0x29, Action::JogSearch, d));
        v.push(b14(c, 0x00, 0x20, Action::Tempo, d));
        v.push(b14(c, 0x13, 0x33, Action::Volume, d));
        v.push(b14(c, 0x07, 0x27, Action::EqHigh, d));
        v.push(b14(c, 0x0B, 0x2B, Action::EqMid, d));
        v.push(b14(c, 0x0F, 0x2F, Action::EqLow, d));
        v.push(b14(0xB6, 0x17 + d as u8, 0x37 + d as u8, Action::Filter, d));
        v.push(b(0x96, 0x46 + d as u8, Action::Load, d));
        let (pad, shift) = (0x97 + 2 * d as u8, 0x98 + 2 * d as u8);
        for i in 0..8u8 {
            let p = |status: u8, base: u8, action: Action| Binding { status, data1: base + i, action, deck: d, lsb: None, index: i };
            v.push(p(pad, 0x00, Action::HotCue));
            v.push(p(shift, 0x00, Action::HotCueClear));
            v.push(p(pad, 0x60, Action::BeatLoopPad));
            v.push(p(pad, 0x20, Action::BeatJumpPad));
            v.push(p(pad, 0x30, Action::SamplerPad));
            v.push(p(shift, 0x30, Action::SamplerPadStop));
            v.push(p(pad, 0x10, Action::PadFx1));
            v.push(p(pad, 0x50, Action::PadFx2));
        }
    }
    v.push(b14(0xB6, 0x1F, 0x3F, Action::Crossfader, 0));
    v.push(b14(0xB6, 0x0C, 0x2C, Action::HeadphoneMix, 0));
    v.push(b(0xB6, 0x40, Action::BrowseTurn, 0));
    v.push(b(0x96, 0x41, Action::BrowsePress, 0));
    v
}

/// Pioneer DDJ-200 (USB or Bluetooth MIDI). From Mixxx's "Pioneer DDJ-200" mapping
/// (res/controllers/Pioneer DDJ-200.midi.xml + Pioneer-DDJ-200-scripts.js). The DDJ-200 has
/// no browse knob, load buttons, pad-mode buttons or headphone mix knob: SHIFT + headphone CUE
/// loads, SHIFT + jog ring browses (handled in `dispatch`), the pads are hot cues, and MASTER
/// flips the headphones between cue and master. It needs no keepalive.
pub fn preset_ddj200() -> Vec<Binding> {
    let mut v = Vec::new();
    for d in 0..2usize {
        let n = 0x90 + d as u8;
        let c = 0xB0 + d as u8;
        v.push(b(n, 0x3F, Action::Shift, d));
        v.push(b(n, 0x0B, Action::Play, d));
        v.push(b(n, 0x0C, Action::Cue, d));
        v.push(b(n, 0x48, Action::CueStart, d)); // SHIFT + CUE
        v.push(b(n, 0x58, Action::Sync, d));
        v.push(b(n, 0x54, Action::Pfl, d));
        v.push(b(n, 0x68, Action::Load, d)); // SHIFT + headphone CUE
        v.push(b(n, 0x36, Action::JogTouch, d));
        v.push(b(c, 0x22, Action::JogScratch, d)); // top, touched
        v.push(b(c, 0x21, Action::JogBend, d)); // outer ring (SHIFT held: browse)
        v.push(b(c, 0x29, Action::JogSearch, d)); // SHIFT + top
        v.push(b14(c, 0x00, 0x20, Action::Tempo, d));
        v.push(b14(c, 0x13, 0x33, Action::Volume, d));
        // Mixxx reads only the MSB of the EQ and CFX knobs; the LSB is bound in case the
        // hardware sends one (without it the knob still works at 7-bit resolution).
        v.push(b14(c, 0x07, 0x27, Action::EqHigh, d));
        v.push(b14(c, 0x0B, 0x2B, Action::EqMid, d));
        v.push(b14(c, 0x0F, 0x2F, Action::EqLow, d));
        v.push(b14(0xB6, 0x17 + d as u8, 0x37 + d as u8, Action::Filter, d)); // CFX knob
        let (pad, shift) = (0x97 + 2 * d as u8, 0x98 + 2 * d as u8);
        for i in 0..8u8 {
            v.push(Binding { status: pad, data1: i, action: Action::HotCue, deck: d, lsb: None, index: i });
            v.push(Binding { status: shift, data1: i, action: Action::HotCueClear, deck: d, lsb: None, index: i });
        }
    }
    v.push(b14(0xB6, 0x1F, 0x3F, Action::Crossfader, 0));
    v.push(b(0x96, 0x63, Action::HeadphoneMaster, 0));
    v
}

/// Denon DJ Prime Go in Computer Mode (USB). From the community Mixxx mapping in the
/// unmerged pull request https://github.com/mixxxdj/mixxx/pull/12047 by ultra-vi-olet
/// (res/controllers/Denon-Prime-GO.midi.xml + Denon-Prime-GO.scripts.js), not reviewed by
/// Mixxx. Deck controls are on MIDI channels 3 / 4, the mixer on 1 / 2, the browser on 16.
/// Its pads send the same notes in every pad mode, so here they are always hot cues
/// (SHIFT + pad clears, handled in `dispatch`).
pub fn preset_prime_go() -> Vec<Binding> {
    let mut v = Vec::new();
    for d in 0..2usize {
        let (n, c) = (0x92 + d as u8, 0xB2 + d as u8); // deck
        let (mn, mc) = (0x90 + d as u8, 0xB0 + d as u8); // mixer
        v.push(b(n, 0x0A, Action::Play, d));
        v.push(b(n, 0x09, Action::Cue, d));
        v.push(b(n, 0x08, Action::Sync, d));
        v.push(b(n, 0x21, Action::JogTouch, d));
        v.push(b14(c, 0x37, 0x4D, Action::JogWheelAbs, d));
        v.push(b14(c, 0x1F, 0x4B, Action::TempoRev, d));
        for i in 0..8u8 {
            v.push(Binding { status: n, data1: 0x0F + i, action: Action::HotCue, deck: d, lsb: None, index: i });
        }
        v.push(b(mn, 0x0D, Action::Pfl, d));
        v.push(b(mc, 0x0E, Action::Volume, d));
        v.push(b(mc, 0x04, Action::EqHigh, d));
        v.push(b(mc, 0x06, Action::EqMid, d));
        v.push(b(mc, 0x08, Action::EqLow, d));
        v.push(b(mc, 0x0B, Action::Filter, d)); // SWEEP FX knob
        v.push(b(0x9F, 0x01 + d as u8, Action::Load, d));
    }
    v.push(b(0x9F, 0x08, Action::Shift, 0));
    v.push(b(0xBF, 0x0E, Action::Crossfader, 0));
    v.push(b(0xBF, 0x0C, Action::HeadphoneMix, 0)); // CUE MIX knob
    v.push(b(0xBF, 0x05, Action::BrowseTurn, 0));
    v.push(b(0x9F, 0x06, Action::BrowsePress, 0));
    v
}

/// Built-in presets: the value stored in settings ("auto" picks one from the port name).
pub const PRESET_FLX4: &str = "ddj-flx4";
pub const PRESET_DDJ200: &str = "ddj-200";
pub const PRESET_PRIME_GO: &str = "prime-go";
pub const PRESET_NONE: &str = "none";

/// Does the normalised port name (lowercase, no spaces / dashes / underscores) name `model`,
/// not followed by another digit ("ddj200" must not match a "ddj2000")?
fn names_model(norm: &str, model: &str) -> bool {
    norm.match_indices(model).any(|(i, _)| !norm[i + model.len()..].starts_with(|c: char| c.is_ascii_digit()))
}

pub fn normalise(port: &str) -> String {
    port.to_lowercase().chars().filter(|c| !matches!(c, ' ' | '-' | '_')).collect()
}

/// The preset a port name calls for: FLX4 / DDJ-400 → "ddj-flx4", DDJ-200 → "ddj-200",
/// Prime Go (also "Prime Go+") → "prime-go", anything else → "none" (learned mappings only).
pub fn preset_for_port(port: &str) -> &'static str {
    let n = normalise(port);
    if n.contains("flx4") || names_model(&n, "ddj400") {
        PRESET_FLX4
    } else if names_model(&n, "ddj200") {
        PRESET_DDJ200
    } else if n.contains("primego") {
        PRESET_PRIME_GO
    } else {
        PRESET_NONE
    }
}

/// The preset in force: the user's choice, or for "auto" (and anything unknown) the one the
/// port name calls for.
pub fn effective_preset(setting: &str, port: Option<&str>) -> &'static str {
    match setting {
        PRESET_FLX4 => PRESET_FLX4,
        PRESET_DDJ200 => PRESET_DDJ200,
        PRESET_PRIME_GO => PRESET_PRIME_GO,
        PRESET_NONE => PRESET_NONE,
        _ => port.map(preset_for_port).unwrap_or(PRESET_NONE),
    }
}

pub fn preset_bindings(preset: &str) -> Vec<Binding> {
    match preset {
        PRESET_FLX4 => preset_flx4(),
        PRESET_DDJ200 => preset_ddj200(),
        PRESET_PRIME_GO => preset_prime_go(),
        _ => vec![],
    }
}

/// Only the FLX4 / DDJ-400 needs the keepalive SysEx (Mixxx sends none to the DDJ-200).
pub fn needs_keepalive(preset: &str) -> bool {
    preset == PRESET_FLX4
}

/// Should "audio follows the controller" look for this controller's sound card? The DDJ-200
/// has none, so its audio stays on the current output.
pub fn has_sound_card(port: &str, preset_setting: &str) -> bool {
    preset_for_port(port) != PRESET_DDJ200 && effective_preset(preset_setting, Some(port)) != PRESET_DDJ200
}

/// Is this audio device the Prime Go's own sound card? (Name not yet confirmed on hardware.)
pub fn is_prime_go_device(name: &str) -> bool {
    normalise(name).contains("primego")
}

const FLX4_KEEPALIVE: [u8; 12] = [0xF0, 0x00, 0x40, 0x05, 0x00, 0x00, 0x04, 0x05, 0x00, 0x50, 0x02, 0xF7];

#[derive(Serialize, Clone, Debug, Default)]
pub struct LearnTarget {
    pub action: Option<Action>,
    pub deck: usize,
    pub index: u8,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct ControllerStatus {
    pub inputs: Vec<String>,
    pub connected: Option<String>,
    pub preset: String,
    pub learning: Option<LearnTarget>,
    pub monitor: VecDeque<String>,
    pub error: Option<String>,
}

pub enum CtlCmd {
    Reconnect,
    Learn(LearnTarget),
    CancelLearn,
}

#[derive(Clone)]
pub struct ControllerHandle {
    tx: Sender<CtlCmd>,
}

impl ControllerHandle {
    pub fn send(&self, c: CtlCmd) {
        let _ = self.tx.send(c);
    }
}

struct Conn {
    _input: MidiInputConnection<()>,
    output: Option<MidiOutputConnection>,
    port: String,
    /// Prime Go pad colours sent by SysEx: (channel, note) → RGB.
    rgb: HashMap<(u8, u8), [u8; 3]>,
    /// Effective preset (see `effective_preset`): picks the keepalive and the LED layout.
    preset: &'static str,
    leds: HashMap<(u8, u8), u8>,
}

fn list_inputs() -> Vec<String> {
    let Ok(mi) = MidiInput::new("Waddle scan") else { return vec![] };
    mi.ports().iter().filter_map(|p| mi.port_name(p).ok()).collect()
}

fn connect(port_name: &str, preset: &'static str, raw_tx: Sender<Vec<u8>>) -> Result<Conn, String> {
    let mi = MidiInput::new("Waddle").map_err(|e| e.to_string())?;
    let port = mi.ports().into_iter().find(|p| mi.port_name(p).ok().as_deref() == Some(port_name)).ok_or("port vanished")?;
    let input = mi
        .connect(
            &port,
            "waddle-in",
            move |_, msg, _| {
                let _ = raw_tx.try_send(msg.to_vec());
            },
            (),
        )
        .map_err(|e| e.to_string())?;
    // output port usually has the same (or very similar) name
    let output = MidiOutput::new("Waddle").ok().and_then(|mo| {
        let ports = mo.ports();
        let p = ports
            .iter()
            .find(|p| mo.port_name(p).ok().as_deref() == Some(port_name))
            .or_else(|| {
                let key = port_name.split_whitespace().next().unwrap_or(port_name).to_lowercase();
                ports.iter().find(|p| mo.port_name(p).map(|n| n.to_lowercase().contains(&key)).unwrap_or(false))
            })?
            .clone();
        mo.connect(&p, "waddle-out").ok()
    });
    Ok(Conn { _input: input, output, port: port_name.to_string(), rgb: HashMap::new(), preset, leds: HashMap::new() })
}

fn looks_supported(name: &str) -> bool {
    let n = name.to_lowercase();
    n.contains("ddj") || n.contains("pioneer") || n.contains("prime")
}

pub fn start(core: Arc<Core>) -> ControllerHandle {
    let (tx, rx) = bounded::<CtlCmd>(32);
    let handle = ControllerHandle { tx };
    std::thread::Builder::new().name("midi".into()).spawn(move || run(core, rx)).unwrap();
    handle
}

struct State {
    msb: HashMap<(u8, u8), u8>,
    jog_touch: [bool; 2],
    /// SHIFT held, for controllers that report it (DDJ-200).
    shift: [bool; 2],
    /// Jog ticks not yet turned into a browse step (SHIFT + jog ring).
    browse_acc: i32,
    /// Last absolute jog position (Prime Go), to turn positions into ticks.
    jog_abs: [Option<u16>; 2],
    learn: Option<LearnTarget>,
}

/// SHIFT + jog ring browses one row per `JOG_BROWSE_TICKS` ticks (Mixxx's DDJ-200 script
/// moves one row per 10).
const JOG_BROWSE_TICKS: i32 = 10;

/// Add jog ticks to the browse accumulator; returns the whole rows to move (signed).
fn browse_steps(acc: &mut i32, ticks: i32) -> i32 {
    *acc += ticks;
    let steps = *acc / JOG_BROWSE_TICKS;
    *acc -= steps * JOG_BROWSE_TICKS;
    steps
}

/// The Prime Go jog wheel reports an absolute 14-bit position. Returns the signed distance
/// from the last position, the short way round (None for the first reading, as in the
/// Mixxx mapping).
fn abs_jog_delta(prev: &mut Option<u16>, pos: u16) -> Option<i32> {
    const WRAP: i32 = 1 << 14;
    let last = prev.replace(pos)?;
    let mut d = (pos as i32 - last as i32).rem_euclid(WRAP);
    if d * 2 > WRAP {
        d -= WRAP;
    }
    Some(d)
}

/// Prime Go jog ticks → DDJ-sized ticks: Mixxx counts 1000 per turn on the Prime Go and 128
/// on the DDJ-200. Needs the hand test; the jog sensitivity setting scales on top.
const PRIME_GO_JOG_SCALE: f64 = 128.0 / 1000.0;

fn run(core: Arc<Core>, rx: Receiver<CtlCmd>) {
    let (raw_tx, raw_rx) = bounded::<Vec<u8>>(4096);
    let mut conn: Option<Conn> = None;
    let mut last_scan = Instant::now() - Duration::from_secs(60);
    let mut last_keepalive = Instant::now();
    let mut st = State { msb: HashMap::new(), jog_touch: [false; 2], shift: [false; 2], browse_acc: 0, jog_abs: [None; 2], learn: None };

    loop {
        // commands from the UI
        while let Ok(c) = rx.try_recv() {
            match c {
                CtlCmd::Reconnect => {
                    if let Some(c) = conn.take() {
                        leds_off(c);
                    }
                    last_scan = Instant::now() - Duration::from_secs(60);
                }
                CtlCmd::Learn(t) => st.learn = Some(t),
                CtlCmd::CancelLearn => st.learn = None,
            }
            core.controller.lock().learning = st.learn.clone();
        }

        // (re)scan ports every 2s: hot-plug + disconnect detection
        if last_scan.elapsed() > Duration::from_secs(2) {
            last_scan = Instant::now();
            let inputs = list_inputs();
            let cfg = core.settings.lock().controller.clone();
            if let Some(c) = &conn {
                if !inputs.contains(&c.port) || !cfg.enabled {
                    let name = c.port.clone();
                    if let Some(c) = conn.take() {
                        leds_off(c);
                    }
                    core.log("system", format!("Controller disconnected: {name}"));
                    core.controller.lock().connected = None;
                    core.controller_disconnected(&name);
                }
            }
            if let Some(c) = conn.as_mut() {
                // the preset can change in Preferences while connected
                let p = effective_preset(&cfg.preset, Some(&c.port));
                if p != c.preset {
                    clear_leds(c);
                    c.preset = p;
                }
            }
            if conn.is_none() && cfg.enabled {
                let target = match &cfg.port {
                    Some(p) => inputs.iter().find(|n| *n == p).cloned(),
                    None => inputs.iter().find(|n| looks_supported(n)).cloned(),
                };
                if let Some(name) = target {
                    let preset = effective_preset(&cfg.preset, Some(&name));
                    match connect(&name, preset, raw_tx.clone()) {
                        Ok(mut c) => {
                            core.log("system", format!("Controller connected: {name} (preset: {preset}){}", if c.output.is_none() { " (no LED output)" } else { "" }));
                            st.shift = [false; 2];
                            st.jog_abs = [None; 2];
                            if needs_keepalive(c.preset) {
                                if let Some(o) = c.output.as_mut() {
                                    let _ = o.send(&FLX4_KEEPALIVE);
                                }
                            }
                            {
                                let mut cs = core.controller.lock();
                                cs.error = None;
                                cs.connected = Some(name.clone());
                            }
                            conn = Some(c);
                            core.controller_connected(&name);
                        }
                        Err(e) => core.controller.lock().error = Some(format!("{name}: {e}")),
                    }
                }
            }
            let mut cs = core.controller.lock();
            cs.inputs = inputs;
            cs.connected = conn.as_ref().map(|c| c.port.clone());
            cs.preset = conn.as_ref().map(|c| c.preset).unwrap_or(effective_preset(&cfg.preset, None)).to_string();
        }

        // incoming MIDI
        let deadline = Instant::now() + Duration::from_millis(30);
        while let Ok(msg) = raw_rx.recv_deadline(deadline) {
            handle_msg(&core, &mut st, &msg, conn.as_ref().map(|c| c.port.as_str()));
        }

        // feedback
        if let Some(c) = conn.as_mut() {
            if needs_keepalive(c.preset) && last_keepalive.elapsed() > Duration::from_millis(200) {
                last_keepalive = Instant::now();
                if let Some(o) = c.output.as_mut() {
                    let _ = o.send(&FLX4_KEEPALIVE);
                }
            }
            update_leds(&core, c);
        }
    }
}

fn fmt_msg(msg: &[u8]) -> String {
    msg.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ")
}

/// Find the binding for an incoming (status, data1): learned mappings first, then the preset.
/// Returns the binding and whether the message was the LSB half of a 14-bit control.
fn find_binding<'a>(all: impl IntoIterator<Item = &'a Binding>, status: u8, data1: u8) -> Option<(&'a Binding, bool)> {
    for bnd in all {
        if bnd.status == status && bnd.data1 == data1 {
            return Some((bnd, false));
        }
        if bnd.lsb == Some(data1) && bnd.status == status {
            return Some((bnd, true));
        }
    }
    None
}

fn handle_msg(core: &Arc<Core>, st: &mut State, msg: &[u8], port: Option<&str>) {
    if msg.len() < 3 || msg[0] >= 0xF0 {
        return;
    }
    let (mut status, data1, value) = (msg[0], msg[1], msg[2]);
    // note-off → note-on with velocity 0
    let mut value = value;
    if status & 0xF0 == 0x80 {
        status = 0x90 | (status & 0x0F);
        value = 0;
    }
    {
        let mut cs = core.controller.lock();
        cs.monitor.push_back(fmt_msg(msg));
        while cs.monitor.len() > 12 {
            cs.monitor.pop_front();
        }
    }

    // MIDI Learn: bind the first press / move
    if let Some(t) = st.learn.clone() {
        let is_note = status & 0xF0 == 0x90;
        if let Some(action) = t.action {
            if !is_note || value > 0 {
                let binding = Binding { status, data1, action, deck: t.deck, lsb: None, index: t.index };
                {
                    let mut s = core.settings.lock();
                    s.controller.learned.retain(|x| !(x.status == status && x.data1 == data1) && !(x.action == action && x.deck == t.deck && x.index == t.index));
                    s.controller.learned.push(binding);
                    let _ = s.save(&core.data_dir);
                }
                st.learn = None;
                core.controller.lock().learning = None;
                let _ = core.app.emit("midi://learned", ());
                return;
            }
        }
    }

    let (learned, preset) = {
        let s = core.settings.lock();
        (s.controller.learned.clone(), s.controller.preset.clone())
    };
    let preset_bindings = preset_bindings(effective_preset(&preset, port));
    let Some((bnd, is_lsb)) = find_binding(learned.iter().chain(preset_bindings.iter()), status, data1) else { return };
    // an absolute jog position is only whole once its LSB arrives
    if bnd.action == Action::JogWheelAbs && !is_lsb {
        st.msb.insert((status, data1), value);
        return;
    }
    let v14 = if is_lsb {
        let msb = *st.msb.get(&(status, bnd.data1)).unwrap_or(&0) as u16;
        (msb << 7) | value as u16
    } else if bnd.lsb.is_some() {
        st.msb.insert((status, data1), value);
        (value as u16) << 7
    } else {
        (value as u16) << 7 | value as u16
    };
    dispatch(core, st, bnd, value, v14);
}

fn centered(v14: u16, deadzone: u16) -> f32 {
    let c = 8192i32;
    let d = v14 as i32 - c;
    if d.unsigned_abs() < deadzone as u32 {
        0.0
    } else {
        (d as f32 / 8191.0).clamp(-1.0, 1.0)
    }
}

fn dispatch(core: &Arc<Core>, st: &mut State, bnd: &Binding, value: u8, v14: u16) {
    let d = bnd.deck.min(1);
    let pressed = value > 0;
    let rel_center = value as f64 - 64.0; // jog wheels: centered on 0x40
    let rel_twos = if value < 64 { value as i32 } else { value as i32 - 128 }; // browse encoders
    let sens = core.settings.lock().controller.jog_sensitivity.clamp(0.1, 5.0);
    let param = |p: Param, v: f32| core.engine.send(Cmd::SetParam { deck: d, param: p, value: v });
    // the DJ's hands are on the controller: the AI works around them (see copilot.rs)
    let what = format!("{:?}", bnd.action).to_lowercase();
    if bnd.action == Action::Shift {
        st.shift[d] = pressed;
        if !st.shift.iter().any(|s| *s) {
            st.browse_acc = 0;
        }
        return;
    }
    // DDJ-200: SHIFT + jog ring browses the library (either SHIFT; Mixxx uses the left one)
    if bnd.action == Action::JogBend && st.shift.iter().any(|s| *s) {
        let steps = browse_steps(&mut st.browse_acc, value as i32 - 64);
        if steps != 0 {
            let _ = core.app.emit("midi://browse", steps);
        }
        return;
    }
    // Prime Go: its pads send the same notes with SHIFT held, so SHIFT + pad clears here
    if bnd.action == Action::HotCue && st.shift.iter().any(|s| *s) {
        let clear = Binding { action: Action::HotCueClear, ..bnd.clone() };
        return dispatch(core, st, &clear, value, v14);
    }
    match bnd.action {
        Action::BrowseTurn | Action::BrowsePress | Action::HeadphoneMix | Action::HeadphoneMaster | Action::Pfl => {}
        Action::Crossfader => core.human(None, "crossfader"),
        Action::HotCue | Action::CueStart | Action::JogSearch | Action::BeatJumpPad if pressed || bnd.action == Action::JogSearch => {
            core.human_seek(d, &what)
        }
        _ if bnd.action.is_global() => core.human(None, &what),
        _ => core.human(Some(d), &what),
    }
    match bnd.action {
        Action::Play if pressed => core.deck_play_toggle(d),
        Action::Cue => core.deck_cue(d, pressed),
        Action::CueStart if pressed => core.engine.send(Cmd::Seek { deck: d, sec: 0.0 }),
        Action::Sync if pressed => core.engine.send(Cmd::Sync { deck: d }),
        Action::Pfl if pressed => core.toggle_pfl(d),
        Action::JogTouch => st.jog_touch[d] = pressed,
        Action::JogScratch => {
            if st.jog_touch[d] {
                core.engine.send(Cmd::SeekBy { deck: d, sec: rel_center * 0.0075 * sens });
            } else {
                core.engine.send(Cmd::Bend { deck: d, amount: rel_center * 0.004 * sens });
            }
        }
        Action::JogWheelAbs => {
            let Some(ticks) = abs_jog_delta(&mut st.jog_abs[d], v14) else { return };
            let ticks = ticks as f64 * PRIME_GO_JOG_SCALE;
            if st.jog_touch[d] {
                core.engine.send(Cmd::SeekBy { deck: d, sec: ticks * 0.0075 * sens });
            } else {
                core.engine.send(Cmd::Bend { deck: d, amount: ticks * 0.004 * sens });
            }
        }
        Action::JogBend => core.engine.send(Cmd::Bend { deck: d, amount: rel_center * 0.004 * sens }),
        Action::JogSearch => core.engine.send(Cmd::SeekBy { deck: d, sec: rel_center * 0.15 * sens }),
        Action::Tempo => {
            let range = core.settings.lock().mixing.tempo_slider_pct / 100.0;
            // FLX4 slider is inverted (Mixxx: rate = 1 - v/0x2000); small centre detent
            let r = -(centered(v14, 120) as f64);
            core.set_manual_rate(d, 1.0 + r * range);
        }
        Action::TempoRev => {
            let range = core.settings.lock().mixing.tempo_slider_pct / 100.0;
            core.set_manual_rate(d, 1.0 + centered(v14, 120) as f64 * range);
        }
        Action::Volume => param(Param::Volume, v14 as f32 / 16383.0),
        Action::EqHigh => param(Param::EqHigh, 1.0 + centered(v14, 200)),
        Action::EqMid => param(Param::EqMid, 1.0 + centered(v14, 200)),
        Action::EqLow => param(Param::EqLow, 1.0 + centered(v14, 200)),
        Action::Filter => param(Param::Filter, centered(v14, 300)),
        Action::Crossfader => core.engine.send(Cmd::SetCrossfader(v14 as f32 / 8191.5 - 1.0)),
        Action::HeadphoneMix => core.set_cue_mix(v14 as f32 / 16383.0),
        // like Mixxx: master in the headphones ↔ cue only
        Action::HeadphoneMaster if pressed => {
            let master = core.settings.lock().mixing.cue_mix > 0.5;
            core.set_cue_mix(if master { 0.0 } else { 1.0 });
        }
        Action::BrowseTurn => {
            let _ = core.app.emit("midi://browse", rel_twos);
        }
        Action::BrowsePress if pressed => {
            let _ = core.app.emit("midi://browse_press", ());
        }
        Action::Load if pressed => {
            let _ = core.app.emit("midi://load", d);
        }
        Action::HotCue if pressed => core.hot_cue(d, bnd.index as usize, false),
        Action::HotCueClear if pressed => core.hot_cue(d, bnd.index as usize, true),
        Action::BeatLoopPad if pressed => {
            let _ = core.deck_perf(d, "auto_loop", Some(PAD_LOOPS[bnd.index as usize % 8]), false);
        }
        Action::BeatJumpPad if pressed => {
            let ds = core.engine.status().decks[d].clone();
            let act = if ds.mloop_on { "loop_move" } else { "beat_jump" };
            let _ = core.deck_perf(d, act, Some(PAD_JUMPS[bnd.index as usize % 8]), false);
        }
        // left deck's pads = slots 1–8, right deck's = 9–16 (as on rekordbox)
        Action::SamplerPad if pressed => core.sampler_play(d * 8 + bnd.index as usize % 8, false),
        Action::SamplerPadStop if pressed => core.sampler_play(d * 8 + bnd.index as usize % 8, true),
        Action::PadFx1 | Action::PadFx2 => {
            let (kind, beats) = if bnd.action == Action::PadFx1 { PAD_FX1 } else { PAD_FX2 }[bnd.index as usize % 8];
            // held = on; let go = off (echo / reverb tails ring out)
            let _ = core.deck_fx(d, Some(kind), Some(beats), None, Some(pressed), None, false);
        }
        _ => {}
    }
}

fn set_led(c: &mut Conn, status: u8, data1: u8, value: u8) {
    if c.leds.get(&(status, data1)) == Some(&value) {
        return;
    }
    if let Some(o) = c.output.as_mut() {
        if o.send(&[status, data1, value]).is_ok() {
            c.leds.insert((status, data1), value);
        }
    }
}

fn update_leds(core: &Arc<Core>, c: &mut Conn) {
    if c.output.is_none() {
        return;
    }
    match c.preset {
        PRESET_FLX4 => update_leds_flx4(core, c),
        PRESET_DDJ200 => update_leds_ddj200(core, c),
        PRESET_PRIME_GO => update_leds_prime_go(core, c),
        _ => {}
    }
}

/// Prime Go pad colour by SysEx (format from the Mixxx mapping):
/// F0 00 02 0B 7F 0C 03 00 05 <channel> <note> <r> <g> <b> F7, channel 2 = left deck, 3 = right.
fn set_rgb(c: &mut Conn, channel: u8, note: u8, rgb: [u8; 3]) {
    if c.rgb.get(&(channel, note)) == Some(&rgb) {
        return;
    }
    if let Some(o) = c.output.as_mut() {
        let msg = [0xF0, 0x00, 0x02, 0x0B, 0x7F, 0x0C, 0x03, 0x00, 0x05, channel, note, rgb[0], rgb[1], rgb[2], 0xF7];
        if o.send(&msg).is_ok() {
            c.rgb.insert((channel, note), rgb);
        }
    }
}

const PRIME_GO_PAD_OFF: [u8; 3] = [0x07, 0x07, 0x07]; // dim, as in the Mixxx mapping
const PRIME_GO_PAD_CUE: [u8; 3] = [0x00, 0x10, 0x7F];

/// Prime Go LEDs: PLAY, CUE, SYNC, headphone CUE (dim = 0x01 when off, as Mixxx does) and the
/// 8 hot cue pads (RGB by SysEx).
fn update_leds_prime_go(core: &Arc<Core>, c: &mut Conn) {
    let st = core.engine.status();
    let lit = |b: bool| if b { 0x7F } else { 0x01 };
    for d in 0..2usize {
        let ds = &st.decks[d];
        let n = 0x92 + d as u8;
        let loaded = ds.track_id.is_some();
        let other = &st.decks[1 - d];
        let synced = ds.playing && other.playing && (ds.bpm - other.bpm).abs() < 0.05;
        set_led(c, n, 0x0A, lit(ds.playing));
        set_led(c, n, 0x09, lit(loaded && !ds.playing));
        set_led(c, n, 0x08, lit(synced));
        set_led(c, 0x90 + d as u8, 0x0D, lit(ds.cue));
        let hot = core.hot_cues_set(d);
        for i in 0..8u8 {
            set_rgb(c, 0x02 + d as u8, 0x0F + i, if hot[i as usize] { PRIME_GO_PAD_CUE } else { PRIME_GO_PAD_OFF });
        }
    }
}

/// DDJ-200 LEDs (as Mixxx drives them): PLAY, CUE, BEAT SYNC, headphone CUE, the 8 hot cue
/// pads and MASTER. No VU meter, no shift-layer or pad-mode LEDs.
fn update_leds_ddj200(core: &Arc<Core>, c: &mut Conn) {
    let st = core.engine.status();
    let lit = |b: bool| if b { 0x7F } else { 0 };
    for d in 0..2usize {
        let ds = &st.decks[d];
        let n = 0x90 + d as u8;
        let loaded = ds.track_id.is_some();
        let other = &st.decks[1 - d];
        let synced = ds.playing && other.playing && (ds.bpm - other.bpm).abs() < 0.05;
        set_led(c, n, 0x0B, lit(ds.playing));
        set_led(c, n, 0x0C, lit(loaded && !ds.playing));
        set_led(c, n, 0x58, lit(synced));
        set_led(c, n, 0x54, lit(ds.cue));
        let hot = core.hot_cues_set(d);
        for i in 0..8u8 {
            set_led(c, 0x97 + 2 * d as u8, i, lit(hot[i as usize]));
        }
    }
    let master = core.settings.lock().mixing.cue_mix > 0.5;
    set_led(c, 0x96, 0x63, lit(master));
}

fn update_leds_flx4(core: &Arc<Core>, c: &mut Conn) {
    let st = core.engine.status();
    for d in 0..2usize {
        let ds = &st.decks[d];
        let n = 0x90 + d as u8;
        let loaded = ds.track_id.is_some();
        let other = &st.decks[1 - d];
        let synced = ds.playing && other.playing && (ds.bpm - other.bpm).abs() < 0.05;
        set_led(c, n, 0x0B, if ds.playing { 0x7F } else { 0 });
        set_led(c, n, 0x0C, if loaded && !ds.playing { 0x7F } else { 0 });
        set_led(c, n, 0x58, if synced { 0x7F } else { 0 });
        set_led(c, n, 0x54, if ds.cue { 0x7F } else { 0 });
        set_led(c, 0x9F, d as u8, if loaded { 0x7F } else { 0 });
        let hot = core.hot_cues_set(d);
        let (pad, shift) = (0x97 + 2 * d as u8, 0x98 + 2 * d as u8);
        let lit = |b: bool| if b { 0x7F } else { 0 };
        let loop_beats = match (ds.mloop, ds.mloop_on) {
            (Some([a, b]), true) if ds.bpm > 0.0 => Some((b - a) * ds.bpm / ds.rate.max(0.01) / 60.0),
            _ => None,
        };
        for i in 0..8u8 {
            let k = i as usize;
            set_led(c, pad, i, lit(hot[k]));
            set_led(c, shift, i, lit(hot[k]));
            set_led(c, pad, 0x60 + i, lit(loop_beats.is_some_and(|l| (l - PAD_LOOPS[k]).abs() < 0.01)));
            set_led(c, pad, 0x20 + i, lit(loaded));
            let sl = st.sampler[d * 8 + k];
            set_led(c, pad, 0x30 + i, lit(sl >= 1));
            set_led(c, shift, 0x30 + i, lit(sl >= 2));
            let fx_on = |p: [(crate::fx::FxKind, f32); 8]| ds.fx.on && ds.fx.kind == p[k].0 && (ds.fx.beats - p[k].1).abs() < 1e-4;
            set_led(c, pad, 0x10 + i, lit(fx_on(PAD_FX1)));
            set_led(c, pad, 0x50 + i, lit(fx_on(PAD_FX2)));
        }
        // VU meter (sent every tick; cheap)
        if let Some(o) = c.output.as_mut() {
            let _ = o.send(&[0xB0 + d as u8, 0x02, (ds.level.min(1.0) * 127.0) as u8]);
        }
    }
}

/// Turn off every LED we lit (and the FLX4 VU meters).
fn clear_leds(c: &mut Conn) {
    let keys: Vec<(u8, u8)> = c.leds.drain().map(|(k, _)| k).collect();
    if let Some(o) = c.output.as_mut() {
        for (s, d) in keys {
            let _ = o.send(&[s, d, 0]);
        }
        if c.preset == PRESET_FLX4 {
            let _ = o.send(&[0xB0, 0x02, 0]);
            let _ = o.send(&[0xB1, 0x02, 0]);
        }
        if c.preset == PRESET_PRIME_GO {
            let _ = o.send(&[0x90, 0x75, 0x01]); // Mixxx's "dim all LEDs" on shutdown
        }
    }
    c.rgb.clear();
}

fn leds_off(mut c: Conn) {
    clear_leds(&mut c);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(preset: &str, status: u8, data1: u8) -> Option<(Binding, bool)> {
        let bindings = preset_bindings(preset);
        find_binding(bindings.iter(), status, data1).map(|(b, lsb)| (b.clone(), lsb))
    }

    #[test]
    fn port_name_picks_preset() {
        // macOS / Windows / Linux (ALSA) style port names
        assert_eq!(preset_for_port("DDJ-FLX4"), PRESET_FLX4);
        assert_eq!(preset_for_port("DDJ-FLX4:DDJ-FLX4 MIDI 1 24:0"), PRESET_FLX4);
        assert_eq!(preset_for_port("PIONEER DDJ-400"), PRESET_FLX4);
        assert_eq!(preset_for_port("DDJ 400"), PRESET_FLX4);
        assert_eq!(preset_for_port("DDJ-200"), PRESET_DDJ200);
        assert_eq!(preset_for_port("DDJ-200:DDJ-200 MIDI 1 20:0"), PRESET_DDJ200);
        assert_eq!(preset_for_port("ddj_200 Bluetooth"), PRESET_DDJ200);
        // other Pioneer controllers still auto-connect, but get learned mappings only
        assert_eq!(preset_for_port("DDJ-SB3"), PRESET_NONE);
        assert_eq!(preset_for_port("DDJ-2000"), PRESET_NONE);
        assert_eq!(preset_for_port("DDJ-4000"), PRESET_NONE);
        assert_eq!(preset_for_port("Launchpad Mini"), PRESET_NONE);
        assert!(looks_supported("DDJ-200"));
    }

    #[test]
    fn manual_choice_wins_over_port_name() {
        assert_eq!(effective_preset("auto", Some("DDJ-200")), PRESET_DDJ200);
        assert_eq!(effective_preset("auto", Some("DDJ-FLX4")), PRESET_FLX4);
        assert_eq!(effective_preset("auto", None), PRESET_NONE);
        assert_eq!(effective_preset(PRESET_FLX4, Some("DDJ-200")), PRESET_FLX4);
        assert_eq!(effective_preset(PRESET_DDJ200, Some("My BLE MIDI")), PRESET_DDJ200);
        assert_eq!(effective_preset(PRESET_NONE, Some("DDJ-200")), PRESET_NONE);
    }

    #[test]
    fn no_flx4_keepalive_or_sound_card_for_ddj200() {
        assert!(needs_keepalive(PRESET_FLX4));
        assert!(!needs_keepalive(PRESET_DDJ200));
        assert!(!needs_keepalive(PRESET_NONE));
        assert!(!needs_keepalive(effective_preset("auto", Some("DDJ-200"))));
        assert!(!has_sound_card("DDJ-200", "auto"));
        assert!(!has_sound_card("DDJ-200", PRESET_FLX4));
        assert!(!has_sound_card("Some BLE port", PRESET_DDJ200));
        assert!(has_sound_card("DDJ-FLX4", "auto"));
        assert!(has_sound_card("DDJ-SB3", "auto"));
    }

    #[test]
    fn ddj200_buttons() {
        let (b, _) = lookup(PRESET_DDJ200, 0x90, 0x0B).unwrap();
        assert_eq!((b.action, b.deck), (Action::Play, 0));
        let (b, _) = lookup(PRESET_DDJ200, 0x91, 0x0C).unwrap();
        assert_eq!((b.action, b.deck), (Action::Cue, 1));
        let (b, _) = lookup(PRESET_DDJ200, 0x91, 0x3F).unwrap();
        assert_eq!((b.action, b.deck), (Action::Shift, 1));
        let (b, _) = lookup(PRESET_DDJ200, 0x96, 0x63).unwrap();
        assert_eq!(b.action, Action::HeadphoneMaster);
        // pads: deck 2 hot cue 4
        let (b, _) = lookup(PRESET_DDJ200, 0x99, 0x03).unwrap();
        assert_eq!((b.action, b.deck, b.index), (Action::HotCue, 1, 3));
    }

    #[test]
    fn ddj200_shifted_controls() {
        // SHIFT + pad 3 on deck 1 clears hot cue 3
        let (b, _) = lookup(PRESET_DDJ200, 0x98, 0x02).unwrap();
        assert_eq!((b.action, b.deck, b.index), (Action::HotCueClear, 0, 2));
        // SHIFT + headphone CUE 2 loads deck 2
        let (b, _) = lookup(PRESET_DDJ200, 0x91, 0x68).unwrap();
        assert_eq!((b.action, b.deck), (Action::Load, 1));
        // SHIFT + CUE jumps to the start
        let (b, _) = lookup(PRESET_DDJ200, 0x90, 0x48).unwrap();
        assert_eq!(b.action, Action::CueStart);
        // SHIFT + jog top searches
        let (b, _) = lookup(PRESET_DDJ200, 0xB0, 0x29).unwrap();
        assert_eq!(b.action, Action::JogSearch);
    }

    #[test]
    fn ddj200_14bit_controls() {
        // channel fader 2: MSB 0x13, LSB 0x33
        let (b, lsb) = lookup(PRESET_DDJ200, 0xB1, 0x13).unwrap();
        assert_eq!((b.action, b.deck, lsb), (Action::Volume, 1, false));
        let (b, lsb) = lookup(PRESET_DDJ200, 0xB1, 0x33).unwrap();
        assert_eq!((b.action, b.deck, lsb), (Action::Volume, 1, true));
        // tempo deck 1: MSB 0x00, LSB 0x20
        let (b, lsb) = lookup(PRESET_DDJ200, 0xB0, 0x20).unwrap();
        assert_eq!((b.action, b.deck, lsb, b.data1), (Action::Tempo, 0, true, 0x00));
        // crossfader: MSB 0x1F, LSB 0x3F on 0xB6
        let (b, lsb) = lookup(PRESET_DDJ200, 0xB6, 0x3F).unwrap();
        assert_eq!((b.action, lsb), (Action::Crossfader, true));
        // CFX (filter) knob deck 2
        let (b, _) = lookup(PRESET_DDJ200, 0xB6, 0x18).unwrap();
        assert_eq!((b.action, b.deck), (Action::Filter, 1));
    }

    #[test]
    fn ddj200_has_no_flx4_only_controls() {
        // no browse knob, load buttons or pad modes on the DDJ-200
        assert!(lookup(PRESET_DDJ200, 0xB6, 0x40).is_none());
        assert!(lookup(PRESET_DDJ200, 0x96, 0x46).is_none());
        assert!(lookup(PRESET_DDJ200, 0x97, 0x60).is_none());
        assert!(preset_ddj200().iter().all(|b| !matches!(b.action, Action::BrowseTurn | Action::BeatLoopPad | Action::SamplerPad | Action::PadFx1)));
        // and the FLX4 preset is unchanged by it: no SHIFT note, browse knob still there
        assert!(lookup(PRESET_FLX4, 0x90, 0x3F).is_none());
        assert_eq!(lookup(PRESET_FLX4, 0xB6, 0x40).unwrap().0.action, Action::BrowseTurn);
        assert!(preset_bindings(PRESET_NONE).is_empty());
    }

    #[test]
    fn learned_mapping_overrides_preset() {
        let learned = vec![b(0x90, 0x0B, Action::Sync, 0)];
        let preset = preset_ddj200();
        let (b, _) = find_binding(learned.iter().chain(preset.iter()), 0x90, 0x0B).unwrap();
        assert_eq!(b.action, Action::Sync);
    }

    #[test]
    fn shift_jog_browse_steps() {
        let mut acc = 0;
        assert_eq!(browse_steps(&mut acc, 4), 0);
        assert_eq!(browse_steps(&mut acc, 7), 1); // 11 ticks: one row down, 1 left over
        assert_eq!(acc, 1);
        assert_eq!(browse_steps(&mut acc, -12), -1); // -11: one row up
        assert_eq!(acc, -1);
        assert_eq!(browse_steps(&mut acc, 31), 3);
    }

    #[test]
    fn no_duplicate_messages_in_presets() {
        for v in [preset_ddj200(), preset_prime_go(), preset_flx4()] {
            let mut seen = std::collections::HashSet::new();
            for b in &v {
                assert!(seen.insert((b.status, b.data1)), "duplicate {:02X} {:02X}", b.status, b.data1);
                if let Some(l) = b.lsb {
                    assert!(seen.insert((b.status, l)), "duplicate lsb {:02X} {:02X}", b.status, l);
                }
            }
        }
    }

    #[test]
    fn prime_go_port_names() {
        assert_eq!(preset_for_port("PRIME GO"), PRESET_PRIME_GO);
        assert_eq!(preset_for_port("Denon DJ PRIME GO MIDI"), PRESET_PRIME_GO);
        assert_eq!(preset_for_port("PRIME GO+"), PRESET_PRIME_GO);
        assert_eq!(preset_for_port("PRIME GO:PRIME GO MIDI 1 28:0"), PRESET_PRIME_GO);
        // other Prime units connect, but with learned mappings only
        assert_eq!(preset_for_port("PRIME 4"), PRESET_NONE);
        assert!(looks_supported("PRIME GO"));
        assert!(looks_supported("PRIME 4"));
        assert_eq!(effective_preset("auto", Some("PRIME GO")), PRESET_PRIME_GO);
        assert_eq!(effective_preset(PRESET_PRIME_GO, Some("USB MIDI Device")), PRESET_PRIME_GO);
    }

    #[test]
    fn prime_go_has_a_sound_card_and_no_keepalive() {
        assert!(has_sound_card("PRIME GO", "auto"));
        assert!(!needs_keepalive(PRESET_PRIME_GO));
        assert!(is_prime_go_device("PRIME GO"));
        assert!(is_prime_go_device("Denon DJ Prime Go"));
        assert!(!is_prime_go_device("DDJ-FLX4"));
        assert!(!is_prime_go_device("MacBook Pro Speakers"));
    }

    #[test]
    fn prime_go_lookups() {
        // deck controls on channels 3 / 4, mixer on 1 / 2, browser on 16
        let (b, _) = lookup(PRESET_PRIME_GO, 0x92, 0x0A).unwrap();
        assert_eq!((b.action, b.deck), (Action::Play, 0));
        let (b, _) = lookup(PRESET_PRIME_GO, 0x93, 0x09).unwrap();
        assert_eq!((b.action, b.deck), (Action::Cue, 1));
        let (b, _) = lookup(PRESET_PRIME_GO, 0x93, 0x12).unwrap();
        assert_eq!((b.action, b.deck, b.index), (Action::HotCue, 1, 3));
        let (b, _) = lookup(PRESET_PRIME_GO, 0x91, 0x0D).unwrap();
        assert_eq!((b.action, b.deck), (Action::Pfl, 1));
        let (b, _) = lookup(PRESET_PRIME_GO, 0x9F, 0x02).unwrap();
        assert_eq!((b.action, b.deck), (Action::Load, 1));
        assert_eq!(lookup(PRESET_PRIME_GO, 0x9F, 0x08).unwrap().0.action, Action::Shift);
        assert_eq!(lookup(PRESET_PRIME_GO, 0xBF, 0x05).unwrap().0.action, Action::BrowseTurn);
        assert_eq!(lookup(PRESET_PRIME_GO, 0xBF, 0x0E).unwrap().0.action, Action::Crossfader);
        // 14-bit tempo with a non-standard LSB number (0x4B)
        let (b, lsb) = lookup(PRESET_PRIME_GO, 0xB3, 0x4B).unwrap();
        assert_eq!((b.action, b.deck, lsb, b.data1), (Action::TempoRev, 1, true, 0x1F));
        // absolute jog: MSB 0x37, LSB 0x4D
        let (b, lsb) = lookup(PRESET_PRIME_GO, 0xB2, 0x4D).unwrap();
        assert_eq!((b.action, b.deck, lsb), (Action::JogWheelAbs, 0, true));
    }

    #[test]
    fn absolute_jog_turns_into_ticks() {
        let mut prev = None;
        assert_eq!(abs_jog_delta(&mut prev, 1000), None); // first reading is swallowed
        assert_eq!(abs_jog_delta(&mut prev, 1010), Some(10));
        assert_eq!(abs_jog_delta(&mut prev, 1004), Some(-6));
        // wrapping past 16383 → 0 is a short forward turn, not a jump back
        let mut prev = Some(16380);
        assert_eq!(abs_jog_delta(&mut prev, 3), Some(7));
        assert_eq!(abs_jog_delta(&mut prev, 16382), Some(-5));
    }
}
