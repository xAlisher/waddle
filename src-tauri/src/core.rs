//! Shared application core: DJ state, the autopilot "director" loop, and the
//! operations exposed to both the UI (Tauri commands) and the AI (MCP tools).

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Result};
use parking_lot::Mutex;
use serde::Serialize;
use tauri::{AppHandle, Emitter};

use crate::agent::{self, ClaudeInfo};
use crate::analysis::Analysis;
use crate::automix::{self, ResolvedPlan, TransitionPlan};
use crate::decode;
use crate::engine::{Cmd, DeckItem, EngineHandle, EngineStatus, TrackBuf};
use crate::library::Library;

pub const MCP_PORT: u16 = 7337;

#[derive(Serialize, Clone, Debug)]
pub struct LogEntry {
    pub ts: u64,
    pub kind: String,
    pub text: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct ArmedInfo {
    pub id: u64,
    pub from: i64,
    pub to: i64,
    pub from_deck: usize,
    pub to_deck: usize,
    pub source: String,
    pub notes: String,
    pub resolved: ResolvedPlan,
    #[serde(skip)]
    pub rev: u64,
}

/// How a mix fits harmonically: the KEY SHIFT for the incoming track and whether the
/// outgoing vocal can ride over the new drop.
pub struct Harmony {
    pub key_shift: i32,
    pub vocal_carry: bool,
}

impl Core {
    /// Keys as heard (each deck's own KEY SHIFT), the smallest shift that makes them fit,
    /// and whether both decks have their vocals / music ready for a vocal carry.
    /// The song's map (verses / choruses / hooks over its energy sections).
    pub fn song_map(&self, id: i64) -> Option<crate::songmap::SongMap> {
        let a = self.lib.analysis(id)?;
        let title = self.lib.track(id).map(|t| t.title).unwrap_or_default();
        let lyrics = crate::lyrics::get(id);
        let vocal = self.vocal_levels(id);
        Some(crate::songmap::build(&a, &title, lyrics.as_deref(), vocal.as_deref()))
    }

    fn vocal_levels_file(&self, id: i64) -> Option<PathBuf> {
        let t = self.lib.track(id)?;
        Some(crate::stems::stem_dir(id, &t.path).ok()?.join("vocal-bars.json"))
    }

    /// Vocal loudness per bar (from the separated vocals; kept on disk), None until separated.
    pub fn vocal_levels(&self, id: i64) -> Option<Vec<f32>> {
        let bars = self.lib.analysis(id)?.bars;
        if let Some(v) = self.dj.lock().vocal_bars.get(&id).filter(|v| v.len() == bars) {
            return Some(v.clone());
        }
        let v: Vec<f32> = serde_json::from_slice(&std::fs::read(self.vocal_levels_file(id)?).ok()?).ok()?;
        if v.len() != bars {
            return None; // the beat grid changed since
        }
        self.dj.lock().vocal_bars.insert(id, v.clone());
        Some(v)
    }

    fn save_vocal_levels(&self, id: i64, v: Vec<f32>) {
        if let Some(f) = self.vocal_levels_file(id) {
            let _ = std::fs::write(f, serde_json::to_vec(&v).unwrap_or_default());
        }
        self.dj.lock().vocal_bars.insert(id, v);
    }

    /// Background: prepare the whole library one song at a time (newest imports first) —
    /// vocals / music, vocal levels, then lyrics — so every song gets a full song map.
    /// Songs on the decks and in the set are prepared first by the prefetchers.
    fn library_prepare_tick(self: &Arc<Self>) {
        {
            let s = self.settings.lock();
            if !s.mixing.auto_stems || !s.mixing.prepare_library {
                return;
            }
        }
        if crate::stems::busy() || crate::lyrics::busy() {
            return;
        }
        {
            let mut dj = self.dj.lock();
            if dj.prepare_at.is_some_and(|t| t.elapsed() < Duration::from_secs(10)) {
                return;
            }
            dj.prepare_at = Some(Instant::now());
        }
        let me = self.clone();
        std::thread::spawn(move || me.prepare_next());
    }

    fn prepare_next(&self) {
        let mut all = self.lib.all();
        all.sort_by_key(|t| -t.id);
        let lyrics_on = crate::lyrics::set_up();
        for t in all {
            if t.status != "ok" || t.path.starts_with(crate::stems::SCHEME) || self.dj.lock().prepared.contains(&t.id) {
                continue;
            }
            if crate::stems::last_error(t.id).is_some() {
                continue;
            }
            if !crate::stems::is_separated(t.id) {
                self.log("system", format!("Preparing {} (vocals / music, lyrics) for the song map", self.track_name(t.id)));
                let _ = crate::stems::ensure_separated(t.id);
                return;
            }
            if self.vocal_levels(t.id).is_none() {
                if let (Ok((v, _)), Some(a)) = (crate::stems::parts(t.id), self.lib.analysis(t.id)) {
                    self.save_vocal_levels(t.id, vocal_bar_levels(&v, &a));
                }
            }
            if lyrics_on {
                match crate::lyrics::state(t.id).0 {
                    "none" => {
                        crate::lyrics::ensure_bg(t.id);
                        return;
                    }
                    "working" => return,
                    _ => {}
                }
            }
            self.dj.lock().prepared.insert(t.id);
        }
    }

    fn harmony(&self, st: &EngineStatus, m: usize, o: usize, fa: &crate::analysis::Analysis, ta: &crate::analysis::Analysis, rate: f64, plan: &TransitionPlan) -> Harmony {
        let out_key = automix::shift_camelot(&fa.camelot, st.decks[m].semis.round() as i32);
        let key_shift = match plan.key_shift {
            Some(s) => s.clamp(-6, 6),
            None => automix::fitting_shift(&out_key, &ta.camelot).unwrap_or(0),
        };
        let fits = automix::key_distance(&out_key, &automix::shift_camelot(&ta.camelot, key_shift)) <= 1;
        let full = |i: usize| {
            let d = &st.decks[i];
            d.stems && self.dj.lock().stem_sent[i].map(|s| Some(s.0) == d.track_id && s.1 == u64::MAX).unwrap_or(false)
        };
        // pitch drift from the tempo change (none through the stretcher: shift or key lock)
        let drift = |i: usize, r: f64, shifted: bool| if shifted || st.decks[i].keylock { 0.0 } else { 12.0 * r.max(0.01).log2() };
        let d = drift(o, rate, key_shift != 0) - drift(m, st.decks[m].rate, st.decks[m].semis.abs() > 0.01);
        Harmony { key_shift, vocal_carry: plan.vocal_carry != Some(false) && fits && d.abs() < 0.6 && full(m) && full(o) }
    }

    /// A clean loop of the outgoing track's hook in the 16 bars before `swap_bar` (seconds):
    /// one whole sung line, nothing cut. None without lyrics or a clean line — then the vocal
    /// just carries on and echoes out instead of looping fragments.
    fn vocal_hook(&self, track: i64, a: &crate::analysis::Analysis, swap_bar: f64) -> Option<[f64; 2]> {
        let bar = 240.0 / a.bpm.max(1.0);
        let lyrics = crate::lyrics::get(track)?;
        let words: Vec<[f64; 2]> = lyrics.words.iter().map(|w| [(w.s - a.first_beat) / bar, (w.e - a.first_beat) / bar]).collect();
        let map = self.song_map(track)?;
        let [s, e] = crate::songmap::hook_loop_in(&map, &words, swap_bar - 16.0, swap_bar)?;
        Some([a.first_beat + s * bar, a.first_beat + e * bar])
    }
}

/// Vocal loudness per bar (RMS) of a separated vocal track.
fn vocal_bar_levels(v: &TrackBuf, a: &crate::analysis::Analysis) -> Vec<f32> {
    let sr = v.sr as f64;
    let bar = 240.0 / a.bpm.max(1.0);
    let frames = v.samples.len() / 2;
    (0..a.bars)
        .map(|k| {
            let s = (((a.first_beat + k as f64 * bar) * sr) as usize).min(frames);
            let e = (((a.first_beat + (k + 1) as f64 * bar) * sr) as usize).min(frames);
            if e <= s {
                return 0.0;
            }
            let sum: f64 = v.samples[2 * s..2 * e].iter().map(|x| (*x as f64) * (*x as f64)).sum();
            (sum / (2 * (e - s)) as f64).sqrt() as f32
        })
        .collect()
}

/// A place a lyric is sung (see `lyric_hits`).
#[derive(Serialize, Clone, Debug)]
pub struct LyricHit {
    pub occurrence: usize,
    pub start_sec: f64,
    pub end_sec: f64,
    pub words: String,
    pub line: String,
    /// The loop that holds it: bars from the first downbeat (0-based, end exclusive).
    pub start_bar: f64,
    pub end_bar: f64,
}

/// An entry in a deck's own queue: a whole track, or a bar range of one.
#[derive(Serialize, Clone, Debug)]
pub struct DeckQueueItem {
    pub uid: u64,
    pub track_id: i64,
    /// Bars from the first downbeat (0-based); None = whole track.
    pub start_bar: Option<f64>,
    pub end_bar: Option<f64>,
    /// e.g. "Drop 2"
    pub label: Option<String>,
    pub fade_bars: f64,
}

pub struct Glide {
    deck: usize,
    from_rate: f64,
    to_rate: f64,
    start: Instant,
    dur: Duration,
}

impl DjState {
    /// A song started playing: into the history, with the time it began.
    pub fn played(&mut self, id: i64) {
        self.history.push(id);
        self.unrecorded.push(id);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        self.history_at.push(now);
    }
}

#[derive(Default)]
pub struct DjState {
    pub autopilot: bool,
    pub brief: Option<String>,
    pub queue: VecDeque<i64>,
    pub history: Vec<i64>,
    /// when each history entry started (unix seconds), for timestamped tracklists
    pub history_at: Vec<f64>,
    /// plays not yet counted in the library (the UI-state thread writes them)
    pub unrecorded: Vec<i64>,
    pub plans: HashMap<(i64, i64), (TransitionPlan, u64)>,
    pub plan_rev: u64,
    pub armed: Option<ArmedInfo>,
    pub log: Vec<LogEntry>,
    pub agent_running: bool,
    pub agent_pid: Option<u32>,
    pub last_refill: Option<Instant>,
    pub next_trans_id: u64,
    pub start_requested: bool,
    pub set_bpm: Option<f64>,
    pub rearm: bool,
    pub pending_load: Option<(usize, i64, Instant)>,
    pub glide: Option<Glide>,
    /// A tempo someone chose (set_tempo): the set holds it instead of letting each track
    /// return to its own tempo after its mix.
    pub tempo_hold: bool,
    pub agent_failures: u32,
    /// Per-deck queues (deck 1, deck 2): each deck plays its own list, crossfading on the deck.
    pub deck_queues: [Vec<DeckQueueItem>; 2],
    /// What each deck is playing from its queue right now.
    pub deck_now: [Option<DeckQueueItem>; 2],
    pub next_item_uid: u64,
    /// Queue item being decoded / handed to the engine, per deck.
    pub deck_feed: [Option<(u64, Instant)>; 2],
    /// Per deck: the track whose stems were handed to the engine, and which update (MAX = all of it).
    pub stem_sent: [Option<(i64, u64)>; 2],
    /// Vocal loudness per bar of separated tracks (for hook loops).
    pub vocal_bars: HashMap<i64, Vec<f32>>,
    /// Library preparation: last check, and songs that are fully prepared.
    pub prepare_at: Option<Instant>,
    pub prepared: std::collections::HashSet<i64>,
    /// Per deck: stems handed to the queued next item (debounce).
    pub next_stem_launch: [Option<(u64, Instant)>; 2],
    /// Per deck: separation started for this track (debounce).
    pub stem_launch: [Option<(i64, Instant)>; 2],
    /// The listener asked for a vocals/music change on this track (prepare even if auto is off).
    pub stem_want: [Option<i64>; 2],
    /// Last queued-song prefetch started (debounce).
    pub stem_prefetch: Option<(i64, Instant)>,
    /// Working alongside a human DJ (see copilot.rs).
    pub copilot: crate::copilot::Copilot,
}

pub struct Core {
    pub app: AppHandle,
    pub lib: Arc<Library>,
    pub engine: EngineHandle,
    pub dj: Mutex<DjState>,
    pub data_dir: PathBuf,
    pub claude: Mutex<Option<ClaudeInfo>>,
    pub lib_counts: Mutex<(usize, usize)>,
    pub settings: Mutex<crate::settings::Settings>,
    pub controller: Mutex<crate::midi::ControllerStatus>,
    pub ctl: Mutex<Option<crate::midi::ControllerHandle>>,
    /// Per-track cue + hot cues (seconds), cached from the library.
    pub cues: Mutex<HashMap<i64, crate::library::TrackCues>>,
    /// Decks currently previewing from the cue point (CUE held while paused).
    pub cue_preview: Mutex<[bool; 2]>,
    /// Audio config in use before we auto-switched to a controller's sound card.
    pub audio_before_controller: Mutex<Option<crate::engine::AudioConfig>>,
    /// Controller sound card we switched to (so unplugging knows to restore).
    pub auto_audio_device: Mutex<Option<String>>,
    /// User pressed Undo for this controller; don't switch again until it's replugged.
    pub auto_audio_declined: Mutex<Option<String>>,
    /// AI cursor gestures waiting for the UI to act them out: (last id, waiters).
    pub gestures: Mutex<(u64, HashMap<u64, crossbeam_channel::Sender<()>>)>,
    /// Last heartbeat from the AI cursor's animation loop (only runs while the window renders).
    pub cursor_alive: Mutex<Option<Instant>>,
    /// Mix recording in progress.
    pub recording: Mutex<Option<crate::recorder::Recording>>,
    /// The on-air timeline while a recording will become a video.
    pub video: Mutex<Option<crate::viz::Capture>>,
    /// A video being rendered: (job, output file).
    pub video_job: Mutex<Option<(Arc<crate::viz::Job>, PathBuf)>>,
    /// The sampler's 16 slots (saved to sampler.json).
    pub sampler: Mutex<Vec<Option<crate::sampler::Slot>>>,
    /// Going live on Logos radio (optional, set up on request).
    pub radio: Arc<crate::radio::Radio>,
    /// Going live on Twitch, YouTube, Icecast… (optional, set up on request).
    pub stream: Arc<crate::stream::Stream>,
}

#[derive(Serialize, Clone)]
pub struct AudioSwitched {
    pub device: String,
    pub reason: String,
    pub undoable: bool,
}

#[derive(Serialize, Clone)]
pub struct UiState {
    pub engine: EngineStatus,
    pub autopilot: bool,
    pub brief: Option<String>,
    pub queue: Vec<i64>,
    pub history: Vec<i64>,
    pub history_at: Vec<f64>,
    pub armed: Option<ArmedInfo>,
    pub agent_running: bool,
    pub agent_available: bool,
    pub set_bpm: Option<f64>,
    pub library_total: usize,
    pub library_pending: usize,
    pub mcp_url: String,
    pub deck_queues: [Vec<DeckQueueItem>; 2],
    pub deck_now: [Option<DeckQueueItem>; 2],
    pub deck_stems: [DeckStems; 2],
    /// Recording the mix: (file, seconds so far).
    pub recording: Option<(String, f64)>,
    /// The recording will be rendered as a video when it stops.
    pub recording_video: bool,
    /// A video being rendered: progress 0..1.
    pub video_render: Option<f64>,
    pub radio: crate::radio::Status,
    pub stream: crate::stream::Status,
    /// The DJ is mixing this track in by hand; the autopilot follows.
    pub following: Option<String>,
}

/// What the VOCALS / MUSIC toggles of a deck can do right now.
#[derive(Serialize, Clone, Default)]
pub struct DeckStems {
    /// "na" (nothing / a stem track / not analyzed), "idle", "queued", "working", "ready", "error"
    pub state: String,
    /// 0..1 while working (estimated).
    pub progress: f32,
    /// Seconds left (estimated) while working.
    pub eta: f64,
    pub error: Option<String>,
}

/// First downbeat → last full bar, in seconds.
pub fn whole_track_region(a: &Analysis) -> (f64, f64) {
    let bar = 240.0 / a.bpm;
    let end = (a.first_beat + a.bars as f64 * bar).min(a.duration);
    (a.first_beat.max(0.0), end)
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn mcp_url() -> String {
    format!("http://127.0.0.1:{MCP_PORT}/mcp")
}

impl Core {
    pub fn log(&self, kind: &str, text: impl Into<String>) {
        let e = LogEntry { ts: now_ms(), kind: kind.into(), text: text.into() };
        {
            let mut dj = self.dj.lock();
            dj.log.push(e.clone());
            if dj.log.len() > 500 {
                dj.log.drain(..100);
            }
        }
        let _ = self.app.emit("dj://log", e);
    }

    pub fn track_name(&self, id: i64) -> String {
        self.lib.track(id).map(|t| if t.artist.is_empty() { t.title } else { format!("{} – {}", t.artist, t.title) }).unwrap_or_else(|| format!("#{id}"))
    }

    pub fn refresh_counts(&self) {
        *self.lib_counts.lock() = self.lib.counts();
    }

    pub fn ui_state(&self) -> UiState {
        let engine = self.engine.status();
        let dj = self.dj.lock();
        let following = dj.copilot.follow.as_ref().and_then(|f| f.track);
        let (total, pending) = *self.lib_counts.lock();
        let deck_stems = [0, 1].map(|i| self.deck_stems_state(&engine.decks[i]));
        UiState {
            engine,
            autopilot: dj.autopilot,
            brief: dj.brief.clone(),
            queue: dj.queue.iter().copied().collect(),
            history: dj.history.clone(),
            history_at: dj.history_at.clone(),
            armed: dj.armed.clone(),
            agent_running: dj.agent_running,
            agent_available: self.claude.lock().is_some(),
            set_bpm: dj.set_bpm,
            library_total: total,
            library_pending: pending,
            mcp_url: mcp_url(),
            deck_queues: dj.deck_queues.clone(),
            deck_now: dj.deck_now.clone(),
            deck_stems,
            recording: self.recording.lock().as_ref().map(|r| (r.path.display().to_string(), r.started.elapsed().as_secs_f64())),
            recording_video: self.video.lock().is_some(),
            video_render: self.video_job.lock().as_ref().map(|(j, _)| j.progress()),
            radio: self.radio.status(),
            stream: self.stream.status(),
            following: following.map(|id| self.track_name(id)),
        }
    }

    pub fn deck_stems_state(&self, ds: &crate::engine::DeckStatus) -> DeckStems {
        let mut out = DeckStems { state: "na".into(), ..Default::default() };
        let Some(id) = ds.track_id else { return out };
        let Some(t) = self.lib.track(id) else { return out };
        if t.status != "ok" || t.path.starts_with(crate::stems::SCHEME) {
            return out;
        }
        if ds.stems {
            out.state = "ready".into();
            return out;
        }
        match crate::stems::job(id) {
            Some((None, _)) => out.state = "queued".into(),
            Some((Some(t0), p)) => {
                let el = t0.elapsed().as_secs_f64();
                out.state = "working".into();
                out.progress = p.max(0.02);
                // first piece: ~2-3 s on the GPU; after that extrapolate
                out.eta = if p > 0.0 { (el / p as f64 * (1.0 - p as f64)).max(1.0) } else { (12.0 - el).max(2.0) };
            }
            None => {
                if let Some(e) = crate::stems::last_error(id) {
                    out.state = "error".into();
                    out.error = Some(e);
                } else if crate::stems::is_separated(id) {
                    out.state = "working".into(); // separated; loading onto the deck
                    out.progress = 0.99;
                    out.eta = 1.0;
                } else {
                    out.state = "idle".into();
                }
            }
        }
        out
    }

    /// Prepare + attach stems for what's on the decks: separate (from the playhead outward) if
    /// needed, hand each newly separated piece to the deck, then the whole song.
    fn deck_stems_tick(self: &Arc<Self>, st: &EngineStatus) {
        const FULL: u64 = u64::MAX;
        let auto = self.settings.lock().mixing.auto_stems;
        for i in 0..2 {
            let ds = &st.decks[i];
            let mut dj = self.dj.lock();
            let Some(tid) = ds.track_id else {
                dj.stem_sent[i] = None;
                continue;
            };
            let sent = dj.stem_sent[i].filter(|s| s.0 == tid).map(|s| s.1);
            if sent == Some(FULL) {
                if !ds.stems {
                    dj.stem_sent[i] = None; // reloaded: attach again
                }
                continue;
            }
            let asked = dj.stem_want[i] == Some(tid) || ds.stem_mix != [1.0, 1.0];
            if !(auto || asked || sent.is_some()) {
                continue;
            }
            let Some(track) = self.lib.track(tid) else { continue };
            if track.status != "ok" || track.path.starts_with(crate::stems::SCHEME) {
                continue;
            }
            if crate::stems::is_separated(tid) {
                // done: attach the whole thing (from memory when it was just separated)
                dj.stem_sent[i] = Some((tid, FULL));
                drop(dj);
                let me = self.clone();
                std::thread::spawn(move || match crate::stems::parts(tid) {
                    Ok((v, m)) => {
                        if me.vocal_levels(tid).is_none() {
                            if let Some(a) = me.lib.analysis(tid) {
                                me.save_vocal_levels(tid, vocal_bar_levels(&v, &a));
                            }
                        }
                        me.engine.send(Cmd::SetStems { deck: i, track_id: tid, vocals: v, music: m, valid: vec![] });
                        if me.dj.lock().stem_want[i] == Some(tid) {
                            me.log("system", format!("Vocals / music ready for {} on deck {}", track.title, i + 1));
                        }
                    }
                    Err(e) => {
                        me.dj.lock().stem_sent[i] = None;
                        me.log("error", format!("Couldn't load the stems of {}: {e}", track.title));
                    }
                });
                continue;
            }
            if let Some(p) = crate::stems::partial(tid) {
                if sent.map_or(true, |g| p.gen > g) {
                    dj.stem_sent[i] = Some((tid, p.gen));
                    self.engine.send(Cmd::SetStems { deck: i, track_id: tid, vocals: p.vocals, music: p.music, valid: p.valid });
                }
                continue;
            }
            if crate::stems::job(tid).is_some() || crate::stems::last_error(tid).is_some() {
                continue; // waiting its turn, or it failed (shown on the deck)
            }
            if dj.stem_launch[i].is_some_and(|(t, at)| t == tid && at.elapsed() < Duration::from_secs(3)) {
                continue;
            }
            dj.stem_launch[i] = Some((tid, Instant::now()));
            drop(dj);
            let me = self.clone();
            let first = ds.pos;
            std::thread::spawn(move || {
                if let Err(e) = crate::stems::separate_with(tid, first, &mut |_| {}) {
                    me.log("error", format!("Couldn't separate {}: {e}", track.title));
                }
            });
        }
    }

    /// A queued next item fed to the engine before it was separated: give it its stems now.
    fn next_stems_tick(self: &Arc<Self>, st: &EngineStatus) {
        for i in 0..2 {
            let ds = &st.decks[i];
            let Some(uid) = ds.next_item else { continue };
            if ds.next_stems {
                continue;
            }
            let mut dj = self.dj.lock();
            let Some(tid) = dj.deck_queues[i].iter().find(|x| x.uid == uid).map(|x| x.track_id) else { continue };
            if !crate::stems::is_separated(tid) || dj.next_stem_launch[i].is_some_and(|(u, at)| u == uid && at.elapsed() < Duration::from_secs(5)) {
                continue;
            }
            dj.next_stem_launch[i] = Some((uid, Instant::now()));
            drop(dj);
            let me = self.clone();
            std::thread::spawn(move || {
                if let Ok((v, m)) = crate::stems::parts(tid) {
                    me.engine.send(Cmd::SetNextStems { deck: i, uid, vocals: v, music: m });
                }
            });
        }
    }

    /// When nothing else is being separated, prepare what's coming next: deck queues first,
    /// then the AI set's queue.
    fn stems_prefetch(self: &Arc<Self>) {
        if crate::stems::busy() || !self.settings.lock().mixing.auto_stems {
            return;
        }
        let candidates: Vec<i64> = {
            let mut dj = self.dj.lock();
            if dj.stem_prefetch.is_some_and(|(_, t)| t.elapsed() < Duration::from_secs(2)) {
                return;
            }
            let mut c: Vec<i64> = dj.deck_queues.iter().flat_map(|q| q.iter().take(3).map(|x| x.track_id)).collect();
            c.extend(dj.queue.iter().take(3));
            c.retain(|id| crate::stems::last_error(*id).is_none());
            let pick = c.into_iter().find(|id| {
                self.lib.track(*id).is_some_and(|t| t.status == "ok" && !t.path.starts_with(crate::stems::SCHEME)) && !crate::stems::is_separated(*id)
            });
            if let Some(id) = pick {
                dj.stem_prefetch = Some((id, Instant::now()));
            }
            pick.into_iter().collect()
        };
        for id in candidates {
            std::thread::spawn(move || {
                let _ = crate::stems::ensure_separated(id);
            });
        }
    }

    /// The VOCALS / MUSIC toggles: hear the vocals, the music (everything else), or both.
    pub fn set_deck_stems(&self, deck: usize, vocals: bool, music: bool, by_ai: bool) -> Result<String> {
        let deck = deck.min(1);
        let ds = self.engine.status().decks[deck].clone();
        let what = match (vocals, music) {
            (true, true) => "full song",
            (false, true) => "vocals off (instrumental)",
            (true, false) => "vocals only (a cappella)",
            (false, false) => "both muted",
        };
        let Some(tid) = ds.track_id else {
            // empty deck: the setting waits for the next song
            self.engine.send(Cmd::SetStemMix { deck, vocals: vocals as u8 as f32, music: music as u8 as f32 });
            return Ok(format!("Deck {}: {what} — songs you load here will play this way", deck + 1));
        };
        let t = self.lib.track(tid).ok_or_else(|| anyhow!("unknown track"))?;
        if t.path.starts_with(crate::stems::SCHEME) {
            bail!("{} is already a stem — load the original song to switch vocals/music", t.title);
        }
        if t.status != "ok" {
            bail!("{} is still being analyzed", t.title);
        }
        if let Some(e) = crate::stems::last_error(tid) {
            if !ds.stems {
                bail!("Couldn't separate {}: {e}", t.title);
            }
        }
        self.engine.send(Cmd::SetStemMix { deck, vocals: vocals as u8 as f32, music: music as u8 as f32 });
        self.dj.lock().stem_want[deck] = Some(tid);
        if by_ai {
            self.log("dj", format!("Deck {}: {what}", deck + 1));
        }
        Ok(if ds.stems || (vocals && music) {
            format!("Deck {}: {what}", deck + 1)
        } else {
            format!("Deck {}: {what} — separating {} first (a few seconds); it switches by itself when ready. The deck keeps this setting for the next songs", deck + 1, t.title)
        })
    }

    // ------------------------------------------------------------ operations

    pub fn add_paths(self: &Arc<Self>, paths: &[PathBuf]) -> Result<usize> {
        let n = self.lib.add_paths(paths)?;
        self.refresh_counts();
        self.start_analysis();
        let _ = self.app.emit("library://changed", ());
        Ok(n)
    }

    pub fn start_analysis(self: &Arc<Self>) {
        let me = self.clone();
        self.lib.ensure_workers(Arc::new(move || {
            me.refresh_counts();
            let _ = me.app.emit("library://changed", ());
        }));
    }

    pub fn load_to_deck(&self, deck: usize, id: i64, pos_sec: f64) -> Result<()> {
        let track = self.lib.track(id).ok_or_else(|| anyhow!("no track {id}"))?;
        let a = self.lib.analysis(id).ok_or_else(|| anyhow!("track {id} is not analyzed yet"))?;
        let d = decode::load(&track.path)?;
        let buf = TrackBuf { track_id: id, samples: Arc::new(d.samples), sr: d.sample_rate, bpm: a.bpm, first_beat: a.first_beat };
        self.engine.send(Cmd::Load { deck, buf: Arc::new(buf), pos_sec });
        // whole-track region, so REPEAT loops it from the first downbeat to the last full bar
        let (start_sec, end_sec) = whole_track_region(&a);
        self.engine.send(Cmd::SetRegion { deck, uid: 0, start_sec, end_sec, segment: false, fade_beats: 16.0 });
        Ok(())
    }

    // ------------------------------------------------------------ Audius

    pub fn audius_search(&self, query: &str, limit: usize) -> Result<Vec<crate::audius::AudiusTrack>> {
        // "trending" / "trending: house": what's hot on Audius this week
        let q = query.trim();
        let rest = q.get(..8).filter(|p| p.eq_ignore_ascii_case("trending")).map(|_| &q[8..]);
        let mut res = match rest.filter(|r| r.is_empty() || r.starts_with(':')) {
            Some(rest) => crate::audius::trending(Some(&audius_genre(rest.trim_start_matches(':').trim())), limit)?,
            None => crate::audius::search(query, limit)?,
        };
        for t in &mut res {
            t.track_id = self.lib.audius_track_id(&t.id);
        }
        Ok(res)
    }

    /// Create stem tracks (vocals / instrumental) of analyzed tracks, optionally retimed to
    /// `target_bpm` (full/half/double-time per `feel`) and transposed to sit in key with
    /// `match_key_of`. Returns (source, stem id, note) right away; they render in the background.
    pub fn make_stems(
        self: &Arc<Self>,
        ids: &[i64],
        part: crate::stems::Part,
        target_bpm: Option<f64>,
        feel: &str,
        semitones: Option<i32>,
        match_key_of: Option<i64>,
        by_ai: bool,
    ) -> Result<Vec<(i64, i64, String)>> {
        use crate::stems::{self, Recipe};
        let key_target = match match_key_of {
            Some(k) => Some(self.analysis_of(k)?.camelot),
            None => None,
        };
        let mut out = vec![];
        for &src in ids {
            let t = self.lib.track(src).ok_or_else(|| anyhow!("track {src} not found"))?;
            if t.path.starts_with(stems::SCHEME) {
                bail!("{} is already a stem — use its source track", t.title);
            }
            let a = self.analysis_of(src)?;
            let bpm = target_bpm.map(|b| stems::choose_bpm(a.bpm, b, feel)).filter(|b| (b / a.bpm - 1.0).abs() > 0.002);
            let semi = semitones.unwrap_or_else(|| key_target.as_deref().map(|k| stems::match_semitones(&a.camelot, k)).unwrap_or(0)).clamp(-6, 6);
            let r = Recipe { src, part, bpm, semi };
            let pname = if part == stems::Part::Vocals { "Vocals" } else { "Instrumental" };
            let mut tag = vec![pname.to_string()];
            let mut note = vec![format!("{} of {}", pname.to_lowercase(), t.title)];
            if let Some(b) = bpm {
                tag.push(format!("{b:.0}"));
                note.push(format!("{:.0}→{b:.0} BPM ({:+.0}%)", a.bpm, (b / a.bpm - 1.0) * 100.0));
            }
            if semi != 0 {
                tag.push(format!("{semi:+} st"));
                note.push(format!("{semi:+} semitone{}", if semi.abs() == 1 { "" } else { "s" }));
            }
            let title = format!("{} ({})", t.title, tag.join(" · "));
            let note = note.join(", ");
            let dur = a.duration / bpm.map(|b| b / a.bpm).unwrap_or(1.0);
            let id = self.lib.add_stem(&r.path(), &title, &t.artist, pname, &format!("Stem: {note}"), dur)?;
            self.log(if by_ai { "dj" } else { "user" }, format!("Stem: {note}"));
            out.push((src, id, note));
        }
        if out.iter().any(|(src, ..)| !stems::is_separated(*src)) {
            self.log("system", "Separating takes about a minute per song the first time; you can keep mixing meanwhile.");
        }
        self.refresh_counts();
        self.start_analysis();
        let _ = self.app.emit("library://changed", ());
        Ok(out)
    }

    /// Add an Audius track to the library and wait until it's streamed and analyzed.
    pub fn audius_add(self: &Arc<Self>, t: crate::audius::AudiusTrack) -> Result<i64> {
        let id = self.lib.add_audius(&t)?;
        let ready = |me: &Self| me.lib.track(id).map(|x| x.status);
        if ready(self).as_deref() != Some("ok") {
            if ready(self).as_deref() == Some("error") {
                let _ = self.lib.retry(id);
            }
            self.refresh_counts();
            let _ = self.app.emit("library://changed", ());
            self.start_analysis();
            self.log("system", format!("Streaming {} – {} from Audius…", t.artist, t.title));
            let t0 = Instant::now();
            loop {
                match ready(self).as_deref() {
                    Some("ok") => break,
                    Some("error") => return Err(anyhow!("couldn't stream or analyze {} from Audius", t.title)),
                    _ if t0.elapsed() > Duration::from_secs(90) => return Err(anyhow!("Audius is taking too long — try again")),
                    _ => std::thread::sleep(Duration::from_millis(150)),
                }
            }
            let _ = self.app.emit("library://changed", ());
        }
        Ok(id)
    }

    // ------------------------------------------------------------ deck queues

    /// Add a whole track (no bars) or a bar range to a deck's own queue.
    /// `at`: insert position (None = end).
    pub fn deck_queue_add(
        &self,
        deck: usize,
        track_id: i64,
        start_bar: Option<f64>,
        end_bar: Option<f64>,
        label: Option<String>,
        fade_bars: Option<f64>,
        at: Option<usize>,
        by_ai: bool,
    ) -> Result<String> {
        let deck = deck.min(1);
        let t = self.lib.track(track_id).ok_or_else(|| anyhow!("unknown track id {track_id}"))?;
        if t.status != "ok" {
            return Err(anyhow!("{} is still being analyzed", t.title));
        }
        let a = self.analysis_of(track_id)?;
        let bars = a.bars as f64;
        let (start_bar, end_bar) = match (start_bar, end_bar) {
            (None, None) => (None, None),
            (s, e) => {
                let s = s.unwrap_or(0.0).floor().clamp(0.0, bars - 1.0);
                let e = e.unwrap_or(bars).ceil().clamp(s + 1.0, bars);
                if s <= 0.0 && e >= bars {
                    (None, None)
                } else {
                    (Some(s), Some(e))
                }
            }
        };
        let seg_bars = end_bar.unwrap_or(bars) - start_bar.unwrap_or(0.0);
        // fades never take more than half of a short segment
        let fade_bars = fade_bars.unwrap_or(4.0).clamp(0.25, 16.0).min((seg_bars / 2.0).max(0.25));
        let item = {
            let mut dj = self.dj.lock();
            dj.next_item_uid += 1;
            let item = DeckQueueItem { uid: dj.next_item_uid, track_id, start_bar, end_bar, label, fade_bars };
            let q = &mut dj.deck_queues[deck];
            let at = at.unwrap_or(q.len()).min(q.len());
            q.insert(at, item.clone());
            item
        };
        self.leave_autopilot_for_deck_queues();
        let msg = format!("Deck {} queue: {}", deck + 1, self.describe_item(&item));
        self.log(if by_ai { "dj" } else { "user" }, msg.clone());
        Ok(msg)
    }

    pub fn deck_queue_remove(&self, deck: usize, uid: u64) -> Result<()> {
        let mut dj = self.dj.lock();
        let q = &mut dj.deck_queues[deck.min(1)];
        let before = q.len();
        q.retain(|x| x.uid != uid);
        if q.len() == before {
            return Err(anyhow!("no queue item {uid} on deck {}", deck.min(1) + 1));
        }
        Ok(())
    }

    pub fn deck_queue_move(&self, deck: usize, uid: u64, to: usize) -> Result<()> {
        let mut dj = self.dj.lock();
        let q = &mut dj.deck_queues[deck.min(1)];
        let from = q.iter().position(|x| x.uid == uid).ok_or_else(|| anyhow!("no queue item {uid}"))?;
        let it = q.remove(from);
        let to = to.min(q.len());
        q.insert(to, it);
        Ok(())
    }

    pub fn deck_queue_clear(&self, deck: usize) {
        self.dj.lock().deck_queues[deck.min(1)].clear();
    }

    pub fn set_repeat(&self, deck: usize, on: bool) {
        self.engine.send(Cmd::SetRepeat { deck: deck.min(1), on });
    }

    /// Deck queues and the autopilot both drive the decks: the user's queue wins.
    fn leave_autopilot_for_deck_queues(&self) {
        let was = {
            let mut dj = self.dj.lock();
            let was = dj.autopilot || dj.armed.is_some();
            dj.autopilot = false;
            dj.start_requested = false;
            dj.armed = None;
            was
        };
        if was {
            if self.engine.status().transition.map(|t| t.state == "armed").unwrap_or(false) {
                self.engine.send(Cmd::CancelTransition);
            }
            self.log("system", "Autopilot paused — each deck now plays its own queue");
        }
    }

    pub fn describe_item(&self, it: &DeckQueueItem) -> String {
        let name = self.track_name(it.track_id);
        match (it.start_bar, it.end_bar) {
            (Some(s), Some(e)) => {
                let lbl = it.label.as_deref().map(|l| format!("{l}, ")).unwrap_or_default();
                format!("{name} ({lbl}bars {}–{})", s as i64 + 1, e as i64)
            }
            _ => name,
        }
    }

    fn deck_item(&self, it: &DeckQueueItem) -> Result<DeckItem> {
        let track = self.lib.track(it.track_id).ok_or_else(|| anyhow!("track {} was removed", it.track_id))?;
        let a = self.analysis_of(it.track_id)?;
        let d = decode::load(&track.path)?;
        let buf = Arc::new(TrackBuf { track_id: it.track_id, samples: Arc::new(d.samples), sr: d.sample_rate, bpm: a.bpm, first_beat: a.first_beat });
        let bar = 240.0 / a.bpm;
        let (start_sec, end_sec, segment) = match (it.start_bar, it.end_bar) {
            (Some(s), Some(e)) => (a.first_beat + s * bar, a.first_beat + e * bar, true),
            _ => {
                let (s, e) = whole_track_region(&a);
                (s, e, false)
            }
        };
        // layering needs beat-matching: allow a bit more stretch than a normal mix
        let sync_range = (self.settings.lock().mixing.sync_range_pct / 100.0).max(0.12);
        // already separated → it comes in split the way the deck is set (vocals / music)
        let stems = if crate::stems::is_separated(it.track_id) { crate::stems::parts(it.track_id).ok() } else { None };
        Ok(DeckItem { uid: it.uid, buf, start_sec, end_sec, segment, fade_beats: it.fade_bars * 4.0, sync_range, stems })
    }

    /// Keep each deck's engine "next" slot filled with the head of its queue.
    fn deck_queue_tick(self: &Arc<Self>, st: &EngineStatus) {
        for i in 0..2 {
            let ds = &st.decks[i];
            let mut started = None;
            let (head, feeding) = {
                let mut dj = self.dj.lock();
                // the engine moved on to a queued item
                if ds.item != 0 && dj.deck_now[i].as_ref().map(|x| x.uid) != Some(ds.item) {
                    if let Some(p) = dj.deck_queues[i].iter().position(|x| x.uid == ds.item) {
                        let it = dj.deck_queues[i].remove(p);
                        dj.played(it.track_id);
                        dj.deck_now[i] = Some(it.clone());
                        started = Some(it);
                    }
                } else if ds.item == 0 && dj.deck_now[i].is_some() {
                    dj.deck_now[i] = None; // replaced by a plain load
                }
                (dj.deck_queues[i].first().cloned(), dj.deck_feed[i])
            };
            if let Some(it) = started {
                self.log("dj", format!("Deck {}: {}", i + 1, self.describe_item(&it)));
            }
            let Some(h) = head else {
                if ds.next_item.is_some() {
                    self.engine.send(Cmd::SetNext { deck: i, item: None });
                }
                self.dj.lock().deck_feed[i] = None;
                continue;
            };
            // A paused deck holding something that isn't from its queue (a leftover from an
            // autopilot set or a manual load) gives way to the queue: the head gets cued.
            let stale = ds.track_id.is_some() && ds.item == 0 && !ds.playing && !ds.starting;
            if ds.next_item == Some(h.uid) && !stale {
                continue;
            }
            if matches!(feeding, Some((uid, t)) if uid == h.uid && t.elapsed() < Duration::from_secs(15)) {
                continue;
            }
            self.dj.lock().deck_feed[i] = Some((h.uid, Instant::now()));
            let empty = ds.track_id.is_none() || stale;
            if stale && ds.next_item.is_some() {
                self.engine.send(Cmd::SetNext { deck: i, item: None });
            }
            let me = self.clone();
            std::thread::spawn(move || match me.deck_item(&h) {
                Ok(item) => {
                    if empty {
                        // an empty deck takes the first item straight away, cued: press PLAY
                        let (uid, start, end, seg, fade) = (item.uid, item.start_sec, item.end_sec, item.segment, item.fade_beats);
                        me.engine.send(Cmd::Load { deck: i, buf: item.buf, pos_sec: start });
                        me.engine.send(Cmd::SetRegion { deck: i, uid, start_sec: start, end_sec: end, segment: seg, fade_beats: fade });
                    } else {
                        me.engine.send(Cmd::SetNext { deck: i, item: Some(Box::new(item)) });
                    }
                }
                Err(e) => {
                    me.dj.lock().deck_queues[i].retain(|x| x.uid != h.uid);
                    me.log("error", format!("Deck {} queue: skipped {} — {e}", i + 1, me.track_name(h.track_id)));
                }
            });
        }
    }

    /// Go to the next track in a deck's queue: if the deck is playing it blends in on the beat
    /// right away (≤ 2 bars); otherwise it replaces what's loaded, cued for ▶.
    pub fn deck_skip(&self, deck: usize) -> Result<String> {
        let deck = deck.min(1);
        let head = self.dj.lock().deck_queues[deck].first().cloned().ok_or_else(|| anyhow!("Deck {}'s queue is empty", deck + 1))?;
        let name = self.describe_item(&head);
        if !self.engine.status().decks[deck].playing {
            self.deck_eject(deck);
            return Ok(format!("{name} is on deck {} — press Play", deck + 1));
        }
        let t0 = Instant::now();
        while self.engine.status().decks[deck].next_item != Some(head.uid) {
            if t0.elapsed() > Duration::from_secs(10) {
                bail!("{name} is still loading — try again in a moment");
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        self.engine.send(Cmd::SkipNext { deck, fade_beats: 8.0 });
        Ok(format!("Blending into {name} on deck {}", deck + 1))
    }

    /// Put a track (or segment) on a deck now: front of its queue, then skip to it.
    pub fn deck_play_now(
        &self,
        deck: usize,
        track_id: i64,
        start_bar: Option<f64>,
        end_bar: Option<f64>,
        label: Option<String>,
        fade_bars: Option<f64>,
        by_ai: bool,
    ) -> Result<String> {
        self.deck_queue_add(deck, track_id, start_bar, end_bar, label, fade_bars, Some(0), by_ai)?;
        self.deck_skip(deck)
    }

    /// Fades on every repeat of a deck's loop, in beats (0 = hard cut). Stays with the deck.
    pub fn set_loop_fade(&self, deck: usize, fade_in: f32, fade_out: f32, by_ai: bool) -> String {
        let deck = deck.min(1);
        self.engine.send(Cmd::SetLoopFade { deck, fade_in, fade_out });
        let b = |x: f32| if x <= 0.0 { "off".to_string() } else { format!("{} beat{}", x, if x == 1.0 { "" } else { "s" }) };
        let msg = format!("Deck {}: loop fade in {}, fade out {}", deck + 1, b(fade_in), b(fade_out));
        if by_ai {
            self.log("dj", msg.clone());
        }
        msg
    }

    /// Mix from the other deck (playing) into `to`: a transition of `style` over `bars`, starting
    /// on the playing deck's next bar. If `to` isn't playing it comes in from where it's cued,
    /// beat-matched; if it's already playing (a lyric loop over the other deck) it keeps going,
    /// lets go of its loop and gets its music back as the mix starts. The other deck stops at
    /// the end.
    pub fn mix_to(&self, to: usize, style: automix::Style, bars: Option<f64>, by_ai: bool) -> Result<String> {
        self.mix_to_at(to, style, bars, false, None, by_ai)
    }

    /// `mix_to`, optionally waiting for the playing deck's next phrase (8 bars) to start —
    /// the "1" a DJ waits for — when there's room for the whole mix before the song ends.
    /// `at_bar`: start exactly there instead (a mix point the DJ placed).
    pub fn mix_to_at(&self, to: usize, style: automix::Style, bars: Option<f64>, on_phrase: bool, at_bar: Option<f64>, by_ai: bool) -> Result<String> {
        let to = to.min(1);
        let from = 1 - to;
        let st = self.engine.status();
        let (fd, td) = (&st.decks[from], &st.decks[to]);
        let ft = fd.track_id.filter(|_| fd.playing).ok_or_else(|| anyhow!("Deck {} isn't playing — nothing to mix from", from + 1))?;
        let tt = td.track_id.ok_or_else(|| anyhow!("Deck {} is empty — load the song to mix into", to + 1))?;
        if st.transition.as_ref().is_some_and(|t| t.state == "running") {
            bail!("a mix is already running");
        }
        let (from_t, to_t) = (self.lib.track(ft).ok_or_else(|| anyhow!("track gone"))?, self.lib.track(tt).ok_or_else(|| anyhow!("track gone"))?);
        let (fa, ta) = (self.analysis_of(ft)?, self.analysis_of(tt)?);
        let mut plan = automix::auto_plan(&from_t, &to_t, style);
        plan.length_bars = bars;
        plan.source = "user".into();
        if let Some(at) = at_bar {
            let (len, swap) = automix::from_point(style, at, fa.bars as f64).ok_or_else(|| anyhow!("that point is too close to the end of the song"))?;
            plan.length_bars = Some(len);
            plan.bass_swap_bar = swap;
            plan.vocal_out = true;
        }
        let keep_in = td.playing;
        // it comes in from where it's cued (or carries on): resolve the bass swap from there,
        // on a drop if one comes during the mix
        plan.mix_in_bar = Some(((td.pos - ta.first_beat) * ta.bpm / 240.0).max(0.0));
        let mut r = automix::resolve(&plan, &fa, &ta, fd.bpm.max(1.0));
        if keep_in {
            r.incoming_rate = td.rate; // already beat-matched
            r.tempo_synced = true;
            if r.style != style {
                r.style = style; // it's in time already: the chosen style works
            }
        }
        let id = {
            let mut dj = self.dj.lock();
            dj.next_trans_id += 1;
            dj.armed = None;
            dj.next_trans_id
        };
        self.leave_autopilot_for_deck_queues();
        let mut c = automix::compile(id, &plan, &r, &ta, from, to);
        // start on the playing deck's next bar (at least a quarter beat away), or its next phrase
        let next_bar = ((fd.beat + 0.25) / 4.0).ceil() * 4.0;
        let next_phrase = ((fd.beat + 2.0) / 32.0).ceil() * 32.0;
        c.trigger_beat = if let Some(at) = at_bar { at * 4.0 } else if on_phrase && next_phrase / 4.0 + r.length_bars <= fa.bars as f64 { next_phrase } else { next_bar };
        let wait = (c.trigger_beat - fd.beat).max(0.0) * 60.0 / fd.bpm.max(1.0);
        let trigger_bar = c.trigger_beat / 4.0 + 1.0;
        c.keep_in = keep_in;
        if keep_in {
            c.lanes.retain(|l| !(l.deck == to && l.param == crate::engine::Param::Volume)); // it's audible already
            c.stem_lanes.retain(|l| l.0 != to); // and sings / plays as it is (a lyric loop)
        } else {
            c.to_start_sec = td.pos; // from where it's cued
        }
        self.engine.send(Cmd::CancelTransition);
        self.engine.send(Cmd::Arm(Box::new(c)));
        let when = if wait >= 2.5 { format!("in {wait:.0} s (bar {trigger_bar})") } else { "on the next bar".into() };
        let msg = format!(
            "Mixing deck {} → deck {} ({}, {} bars) {when}: {} → {}{}",
            from + 1,
            to + 1,
            r.style.name().replace('_', " "),
            r.length_bars,
            self.track_name(ft),
            self.track_name(tt),
            r.warnings.first().map(|w| format!(" — {w}")).or_else(|| r.drop_at_bar.map(|d| format!(" — bass swaps on its drop, bar {d} of the mix"))).unwrap_or_default()
        );
        self.log(if by_ai { "dj" } else { "user" }, msg.clone());
        Ok(msg)
    }

    /// Leave a loop / part (e.g. a lyric loop) and keep playing the whole song from here on;
    /// the deck's queue carries on after it.
    pub fn exit_loop(&self, deck: usize, by_ai: bool) -> Result<String> {
        let deck = deck.min(1);
        let ds = self.engine.status().decks[deck].clone();
        let tid = ds.track_id.ok_or_else(|| anyhow!("Deck {} is empty", deck + 1))?;
        let a = self.analysis_of(tid)?;
        let (start_sec, end_sec) = whole_track_region(&a);
        self.engine.send(Cmd::SetRepeat { deck, on: false });
        self.engine.send(Cmd::SetRegion { deck, uid: 0, start_sec, end_sec, segment: false, fade_beats: 16.0 });
        let msg = format!("Deck {}: left the loop — {} plays on", deck + 1, self.track_name(tid));
        self.log(if by_ai { "dj" } else { "user" }, msg.clone());
        Ok(msg)
    }

    /// The deck's performance controls, as on a DJ deck / rekordbox:
    /// auto_loop (value = beats; same size again = off), loop_in, loop_out, reloop (exit / back
    /// into the last loop), loop_halve, loop_double, loop_move (value = beats, 0 = one loop
    /// length; negative = back), beat_jump (value = beats, ±), reverse / censor / slip / key_lock
    /// (value 1 = on, 0 = off, none = toggle), tempo (value = % change, 0 = reset),
    /// tempo_range (value = ±% of the tempo slider: 6, 10, 16 or 100 = wide).
    pub fn deck_perf(&self, deck: usize, action: &str, value: Option<f64>, by_ai: bool) -> Result<String> {
        let deck = deck.min(1);
        let ds = self.engine.status().decks[deck].clone();
        let q = self.settings.lock().mixing.quantize;
        let name = |on: bool| if on { "on" } else { "off" };
        let flag = |cur: bool| value.map(|v| v != 0.0).unwrap_or(!cur);
        let need = || ds.track_id.ok_or_else(|| anyhow!("Deck {} is empty", deck + 1));
        let d = deck + 1;
        let msg = match action {
            "auto_loop" => {
                need()?;
                let beats = value.unwrap_or(4.0).clamp(1.0 / 32.0, 512.0);
                self.engine.send(Cmd::AutoLoop { deck, beats, quantize: q });
                format!("Deck {d}: {} beat loop", fmt_beats(beats))
            }
            "loop_in" => {
                need()?;
                self.engine.send(Cmd::LoopIn { deck, quantize: q });
                format!("Deck {d}: loop in")
            }
            "loop_out" => {
                need()?;
                self.engine.send(Cmd::LoopOut { deck, quantize: q });
                format!("Deck {d}: loop out — looping")
            }
            "reloop" | "exit" => {
                if ds.mloop.is_none() {
                    if ds.repeat {
                        return self.exit_loop(deck, by_ai);
                    }
                    bail!("deck {d} has no loop");
                }
                self.engine.send(Cmd::Reloop { deck });
                format!("Deck {d}: {}", if ds.mloop_on { "loop off" } else { "reloop" })
            }
            "loop_halve" | "loop_double" => {
                if ds.mloop.is_none() {
                    bail!("deck {d} has no loop");
                }
                self.engine.send(Cmd::LoopResize { deck, factor: if action == "loop_halve" { 0.5 } else { 2.0 } });
                format!("Deck {d}: loop {}", if action == "loop_halve" { "halved" } else { "doubled" })
            }
            "loop_move" => {
                if ds.mloop.is_none() {
                    bail!("deck {d} has no loop");
                }
                let beats = value.unwrap_or(0.0);
                self.engine.send(Cmd::LoopMove { deck, beats });
                format!("Deck {d}: loop moved {}", if beats == 0.0 { "one loop forward".into() } else { format!("{} beats", fmt_beats(beats)) })
            }
            "beat_jump" => {
                need()?;
                let beats = value.unwrap_or(16.0);
                self.engine.send(Cmd::BeatJump { deck, beats });
                format!("Deck {d}: jumped {} beats", fmt_beats(beats))
            }
            "reverse" => {
                let on = flag(ds.reverse);
                self.engine.send(Cmd::SetReverse { deck, on });
                format!("Deck {d}: reverse {}", name(on))
            }
            "censor" => {
                let on = flag(ds.censor);
                self.engine.send(Cmd::Censor { deck, on });
                format!("Deck {d}: censor {}", name(on))
            }
            "slip" => {
                let on = flag(ds.slip);
                self.engine.send(Cmd::SetSlip { deck, on });
                format!("Deck {d}: slip {}", name(on))
            }
            "key_lock" | "master_tempo" => {
                let on = flag(ds.keylock);
                self.engine.send(Cmd::SetKeyLock { deck, on });
                format!("Deck {d}: key lock {}", name(on))
            }
            "tempo" => {
                need()?;
                let pct = value.unwrap_or(0.0).clamp(-100.0, 100.0);
                self.set_manual_rate(deck, (1.0 + pct / 100.0).max(0.05));
                if pct == 0.0 { format!("Deck {d}: tempo reset") } else { format!("Deck {d}: tempo {pct:+.1}%") }
            }
            "key_up" | "key_down" | "key_reset" | "key_shift" => {
                need()?;
                let semis = match action {
                    "key_up" => ds.semis.round() + 1.0,
                    "key_down" => ds.semis.round() - 1.0,
                    "key_reset" => 0.0,
                    _ => value.unwrap_or(0.0).round() as f32,
                }
                .clamp(-6.0, 6.0) as f32;
                self.engine.send(Cmd::SetKeyShift { deck, semis });
                let key = ds.track_id.and_then(|id| self.lib.analysis(id)).map(|a| format!(" ({})", automix::shift_camelot(&a.camelot, semis as i32))).unwrap_or_default();
                if semis == 0.0 { format!("Deck {d}: key shift off{key}") } else { format!("Deck {d}: key {semis:+}{key}") }
            }
            "tempo_range" => {
                let pct = value.unwrap_or(10.0).clamp(1.0, 100.0);
                self.settings.lock().mixing.tempo_slider_pct = pct;
                let _ = self.save_settings();
                if pct >= 100.0 { "Tempo range: wide".to_string() } else { format!("Tempo range: ±{pct}%") }
            }
            _ => bail!("unknown deck control {action}"),
        };
        if by_ai {
            self.log("dj", msg.clone());
        }
        Ok(msg)
    }

    // ------------------------------------------------------------ sampler

    fn sampler_file(&self) -> PathBuf {
        self.data_dir.join("sampler.json")
    }

    /// Load the saved bank (or the built-ins) into the engine, in the background.
    pub fn sampler_init(self: &Arc<Self>) {
        let bank: Vec<Option<crate::sampler::Slot>> = std::fs::read_to_string(self.sampler_file())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(crate::sampler::default_bank);
        let mut bank = bank;
        bank.resize(crate::sampler::SLOTS, None);
        *self.sampler.lock() = bank.clone();
        let me = self.clone();
        std::thread::spawn(move || {
            for (k, s) in bank.into_iter().enumerate() {
                if let Some(s) = s {
                    if let Err(e) = me.sampler_load(k, &s) {
                        me.log("error", format!("Sampler slot {}: {e}", k + 1));
                    }
                }
            }
        });
    }

    fn sampler_save(&self) {
        if let Ok(s) = serde_json::to_string_pretty(&*self.sampler.lock()) {
            let _ = std::fs::write(self.sampler_file(), s);
            let _ = self.app.emit("dj://sampler", ());
        }
    }

    /// Make a slot's sound and hand it to the engine.
    fn sampler_load(&self, slot: usize, s: &crate::sampler::Slot) -> Result<()> {
        use crate::sampler::Source;
        let sr = self.engine.status().sample_rate.max(8000);
        let buf = match &s.source {
            Source::Builtin { name } => crate::sampler::synth(name, sr).ok_or_else(|| anyhow!("unknown sound {name}"))?,
            Source::File { path } => {
                let d = decode::load(path)?;
                // at most 30 s: it's a sampler
                let mut v = d.samples;
                v.truncate(d.sample_rate as usize * 2 * 30);
                Arc::new(TrackBuf { track_id: 0, samples: Arc::new(v), sr: d.sample_rate, bpm: 0.0, first_beat: 0.0 })
            }
            Source::Slice { track_id, start_sec, beats } => {
                let t = self.lib.track(*track_id).ok_or_else(|| anyhow!("that song is gone from the library"))?;
                let a = self.analysis_of(*track_id)?;
                let d = decode::load(&t.path)?;
                let sr = d.sample_rate as f64;
                let s0 = ((start_sec * sr) as usize).min(d.frames());
                let s1 = ((start_sec + beats * 60.0 / a.bpm) * sr).round() as usize;
                let s1 = s1.min(d.frames());
                let v = d.samples[s0 * 2..s1 * 2].to_vec();
                Arc::new(TrackBuf { track_id: 0, samples: Arc::new(v), sr: d.sample_rate, bpm: a.bpm, first_beat: 0.0 })
            }
        };
        self.engine.send(Cmd::SamplerSet { slot, buf: Some(buf), gain: s.gain, looped: s.looped, sync: s.sync });
        Ok(())
    }

    /// Press a sampler pad (stop = stop it).
    pub fn sampler_play(&self, slot: usize, stop: bool) {
        if slot < crate::sampler::SLOTS {
            self.engine.send(if stop { Cmd::SamplerStop { slot } } else { Cmd::SamplerPlay { slot } });
        }
    }

    /// Put a built-in sound or an audio file in a slot (or empty it).
    pub fn sampler_assign(&self, slot: usize, builtin: Option<String>, file: Option<String>, clear: bool) -> Result<String> {
        use crate::sampler::{Slot, Source};
        if slot >= crate::sampler::SLOTS {
            bail!("slots are 1–16");
        }
        if clear {
            self.sampler.lock()[slot] = None;
            self.engine.send(Cmd::SamplerSet { slot, buf: None, gain: 1.0, looped: false, sync: true });
            self.sampler_save();
            return Ok(format!("Slot {} emptied", slot + 1));
        }
        let s = if let Some(n) = builtin {
            Slot { name: n.clone(), source: Source::Builtin { name: n }, gain: 0.8, looped: false, sync: true }
        } else if let Some(p) = file {
            let name = std::path::Path::new(&p).file_stem().map(|x| x.to_string_lossy().to_string()).unwrap_or_else(|| "Sample".into());
            Slot { name, source: Source::File { path: p }, gain: 0.8, looped: false, sync: false }
        } else {
            bail!("nothing to put in the slot");
        };
        self.sampler_load(slot, &s)?;
        let msg = format!("Slot {}: {}", slot + 1, s.name);
        self.sampler.lock()[slot] = Some(s);
        self.sampler_save();
        Ok(msg)
    }

    /// Grab `beats` beats of the song on a deck, from the beat it's on, into a slot as a loop.
    pub fn sampler_grab(&self, slot: usize, deck: usize, beats: f64, by_ai: bool) -> Result<String> {
        use crate::sampler::{Slot, Source};
        if slot >= crate::sampler::SLOTS {
            bail!("slots are 1–16");
        }
        let ds = self.engine.status().decks[deck.min(1)].clone();
        let tid = ds.track_id.ok_or_else(|| anyhow!("Deck {} is empty", deck.min(1) + 1))?;
        let a = self.analysis_of(tid)?;
        let beat = 60.0 / a.bpm;
        let start = a.first_beat + ((ds.pos - a.first_beat) / beat + 1e-6).floor() * beat;
        let beats = beats.clamp(0.25, 64.0);
        let name = format!("{} · {} beat{}", self.lib.track(tid).map(|t| t.title).unwrap_or_default(), fmt_beats(beats), if beats == 1.0 { "" } else { "s" });
        let s = Slot { name: name.clone(), source: Source::Slice { track_id: tid, start_sec: start.max(0.0), beats }, gain: 0.9, looped: true, sync: true };
        self.sampler_load(slot, &s)?;
        self.sampler.lock()[slot] = Some(s);
        self.sampler_save();
        let msg = format!("Sampler slot {}: {}", slot + 1, name);
        if by_ai {
            self.log("dj", msg.clone());
        }
        Ok(msg)
    }

    pub fn sampler_edit(&self, slot: usize, gain: Option<f32>, looped: Option<bool>, sync: Option<bool>, name: Option<String>) -> Result<()> {
        let mut bank = self.sampler.lock();
        let s = bank.get_mut(slot).and_then(|s| s.as_mut()).ok_or_else(|| anyhow!("slot {} is empty", slot + 1))?;
        if let Some(g) = gain {
            s.gain = g.clamp(0.0, 1.5);
        }
        if let Some(l) = looped {
            s.looped = l;
        }
        if let Some(x) = sync {
            s.sync = x;
        }
        if let Some(n) = name.filter(|n| !n.trim().is_empty()) {
            s.name = n.trim().to_string();
        }
        // same sound: the engine keeps its buffer and takes the new settings
        let st = s.clone();
        drop(bank);
        self.engine.send(Cmd::SamplerParams { slot, gain: st.gain, looped: st.looped, sync: st.sync });
        self.sampler_save();
        Ok(())
    }

    /// Record the mix for a visualizer video: the WAV goes to a temp file and the decks are
    /// sampled to know which track is on air; stop_video renders the MP4.
    pub fn start_video(&self, by_ai: bool) -> Result<String> {
        if self.video_job.lock().is_some() {
            bail!("a video is still being rendered");
        }
        if self.recording.lock().is_some() {
            bail!("already recording");
        }
        let dir = std::env::temp_dir().join("waddle-video");
        let wav = dir.join(recording_path("wav")?.file_name().unwrap_or_default());
        self.start_recording_to(&wav, None)?;
        self.log(if by_ai { "dj" } else { "user" }, "Recording a video of the mix");
        *self.video.lock() = Some(crate::viz::Capture::start(self.engine.clone()));
        Ok("Recording a video of the mix — it's rendered when you stop".into())
    }

    /// Stop the recording and render its video (blocks until done); returns the MP4.
    pub fn stop_video(&self, by_ai: bool) -> Result<String> {
        let cap = self.video.lock().take().ok_or_else(|| anyhow!("not recording a video"))?;
        let samples = cap.finish();
        let wav = PathBuf::from(self.stop_recording_with(None)?);
        let out = wav.with_extension("mp4");
        let out = recording_path("mp4").map(|p| p.with_file_name(out.file_name().unwrap_or_default())).unwrap_or(out);
        let cues: Vec<(f64, String, String)> = crate::viz::cues(&samples)
            .into_iter()
            .filter_map(|(t, id)| self.lib.track(id).map(|tr| (t, tr.title, tr.artist)))
            .collect();
        let job = Arc::new(crate::viz::Job::default());
        *self.video_job.lock() = Some((job.clone(), out.clone()));
        let res = crate::viz::render(&wav, &out, &samples, &cues, &job);
        *self.video_job.lock() = None;
        let who = if by_ai { "dj" } else { "user" };
        match res {
            Ok(()) => {
                let _ = std::fs::remove_file(&wav);
                self.log(who, format!("Saved a video of the mix to {}", out.display()));
                Ok(out.display().to_string())
            }
            Err(e) => {
                // keep the audio: move it next to the other recordings
                let keep = out.with_extension("wav");
                let kept = std::fs::rename(&wav, &keep).or_else(|_| std::fs::copy(&wav, &keep).map(|_| ()));
                let note = if kept.is_ok() { format!(" (the audio is saved as {})", keep.display()) } else { String::new() };
                let msg = format!("The video couldn't be made: {e}{note}");
                self.log(who, msg.clone());
                Err(anyhow!(msg))
            }
        }
    }

    /// Stop rendering a video (the audio is kept).
    pub fn cancel_video(&self) {
        if let Some((j, _)) = self.video_job.lock().as_ref() {
            j.cancel();
        }
    }

    /// Start recording the master output to ~/Music/Waddle/Recordings/….wav.
    pub fn start_recording(&self, by_ai: bool) -> Result<String> {
        if let Some(r) = self.recording.lock().as_ref() {
            return Ok(format!("Already recording to {}", r.path.display()));
        }
        if self.video_job.lock().is_some() {
            bail!("a video is still being rendered");
        }
        self.start_recording_to(&recording_path("wav")?, Some(by_ai))
    }

    /// log: None = quietly (a video's temp audio), else Some(by_ai).
    fn start_recording_to(&self, path: &std::path::Path, log: Option<bool>) -> Result<String> {
        let mut rec = self.recording.lock();
        if rec.is_some() {
            bail!("already recording");
        }
        let path = path.to_path_buf();
        let sr = self.engine.status().sample_rate.max(8000);
        let (r, tap) = crate::recorder::Recording::start(&path, sr)?;
        self.engine.send(Cmd::Record(Some(Box::new(tap))));
        let msg = format!("Recording the mix to {}", path.display());
        *rec = Some(r);
        if let Some(by_ai) = log {
            self.log(if by_ai { "dj" } else { "user" }, msg.clone());
        }
        Ok(msg)
    }

    /// Stop recording; returns the file.
    pub fn stop_recording(&self, by_ai: bool) -> Result<String> {
        if self.video.lock().is_some() {
            return self.stop_video(by_ai);
        }
        self.stop_recording_with(Some(by_ai))
    }

    fn stop_recording_with(&self, log: Option<bool>) -> Result<String> {
        let r = self.recording.lock().take().ok_or_else(|| anyhow!("not recording"))?;
        self.engine.send(Cmd::Record(None));
        let dropped = self.engine.status().rec_dropped;
        let path = r.path.clone();
        let frames = r.finish()?;
        let sr = self.engine.status().sample_rate.max(1) as f64;
        let secs = frames as f64 / sr;
        let mut msg = format!("Saved the mix ({}:{:02}) to {}", (secs / 60.0) as u64, secs as u64 % 60, path.display());
        if dropped > 0 {
            msg.push_str(&format!(" — {:.1} s were lost (the disk fell behind)", dropped as f64 / sr));
        }
        if let Some(by_ai) = log {
            self.log(if by_ai { "dj" } else { "user" }, msg.clone());
        }
        Ok(path.display().to_string())
    }

    /// Edit the beat grid of the song on a deck (rekordbox's grid edit). op:
    /// shift (value = ms, ±), downbeat_here (the playhead is beat 1 of a bar), beat_here (the
    /// nearest grid line moves to the playhead), bpm (value), bpm_nudge (value = ±BPM),
    /// double, half, reset (back to the analyzed grid). BPM changes keep the grid where the
    /// playhead is. Saved to the library; the deck uses it straight away.
    pub fn grid_edit(&self, deck: usize, op: &str, value: Option<f64>, by_ai: bool) -> Result<(String, Analysis)> {
        let deck = deck.min(1);
        let ds = self.engine.status().decks[deck].clone();
        let tid = ds.track_id.ok_or_else(|| anyhow!("Deck {} is empty", deck + 1))?;
        let a = self.analysis_of(tid)?;
        let (bpm, fb, pos) = (a.bpm, a.first_beat, ds.pos);
        let beat = 60.0 / bpm;
        let anchored = |nb: f64| pos - (pos - fb) * bpm / nb; // same beat under the playhead
        let (nb, nf) = match op {
            "shift" => (bpm, fb + value.unwrap_or(0.0) / 1000.0),
            "downbeat_here" => (bpm, pos),
            "beat_here" => {
                let k = ((pos - fb) / beat).round();
                (bpm, fb + pos - (fb + k * beat))
            }
            "bpm" => {
                let nb = value.ok_or_else(|| anyhow!("bpm needs a value"))?;
                (nb, anchored(nb))
            }
            "bpm_nudge" => {
                let nb = bpm + value.unwrap_or(0.0);
                (nb, anchored(nb))
            }
            "double" => (bpm * 2.0, fb),
            "half" => (bpm / 2.0, fb),
            "reset" => match a.grid_orig {
                Some([b, f]) => (b, f),
                None => (bpm, fb),
            },
            _ => bail!("unknown grid edit {op}"),
        };
        if !(40.0..=300.0).contains(&nb) {
            bail!("{nb:.2} BPM is out of range (40–300)");
        }
        // the earliest downbeat in the song
        let nf = if op == "reset" { nf } else { nf.rem_euclid(240.0 / nb) };
        let na = self.lib.set_grid(tid, nb, nf)?;
        for (d, s) in self.engine.status().decks.iter().enumerate() {
            if s.track_id == Some(tid) {
                self.engine.send(Cmd::SetGrid { deck: d, track_id: tid, bpm: na.bpm, first_beat: na.first_beat });
            }
        }
        let _ = self.app.emit("library://changed", ());
        let msg = format!(
            "{}: grid {} — {:.2} BPM, first downbeat at {:.3} s",
            self.track_name(tid),
            match op {
                "shift" => "shifted",
                "downbeat_here" => "downbeat set",
                "beat_here" => "moved to the playhead",
                "double" => "doubled",
                "half" => "halved",
                "reset" => "reset",
                _ => "tempo set",
            },
            na.bpm,
            na.first_beat
        );
        if by_ai {
            self.log("dj", msg.clone());
        }
        Ok((msg, na))
    }

    /// Beat FX on a deck. Anything left out keeps its current value; changing the effect
    /// type starts from that effect's usual length. `on` None = toggle. `for_beats` = switch
    /// off by itself after that many beats. With quantize on, it starts on the next beat.
    #[allow(clippy::too_many_arguments)]
    pub fn deck_fx(
        &self,
        deck: usize,
        kind: Option<crate::fx::FxKind>,
        beats: Option<f32>,
        level: Option<f32>,
        on: Option<bool>,
        for_beats: Option<f64>,
        by_ai: bool,
    ) -> Result<String> {
        let deck = deck.min(1);
        let ds = self.engine.status().decks[deck].clone();
        let cur = ds.fx;
        let kind = kind.unwrap_or(cur.kind);
        let beats = beats.unwrap_or(if kind != cur.kind { kind.default_beats() } else { cur.beats }).clamp(1.0 / 32.0, 64.0);
        let level = level.unwrap_or(cur.level).clamp(0.0, 1.0);
        let on = on.unwrap_or(!cur.on);
        let beat_sec = if ds.bpm > 0.0 { 60.0 / ds.bpm } else { 0.5 };
        let off_after_sec = for_beats.filter(|_| on).map(|b| b.max(0.0) * beat_sec);
        let q = self.settings.lock().mixing.quantize;
        let starting = on && !cur.on;
        // quantized: switch on with the next beat (a roll waits for its own grid anyway)
        let at_beat = (q && starting && ds.playing && ds.track_id.is_some()).then(|| (ds.beat + 0.02).ceil());
        self.engine.send(Cmd::SetFx { deck, kind, beats, level, on, off_after_sec, at_beat });
        let b = fmt_beats(beats as f64);
        let msg = if on {
            format!(
                "Deck {}: {} {} beat{} at {}%{}",
                deck + 1,
                kind.name(),
                b,
                if beats == 1.0 { "" } else { "s" },
                (level * 100.0).round(),
                for_beats.map(|f| format!(" for {f} beats")).unwrap_or_default()
            )
        } else {
            format!("Deck {}: {} off", deck + 1, kind.name())
        };
        if by_ai {
            self.log("dj", msg.clone());
        }
        Ok(msg)
    }

    /// Move a deck's loop / part edges (dragged on the waveform): snapped to the beat grid,
    /// at least one beat long. Returns the new (start, end) in seconds.
    pub fn set_loop_region(&self, deck: usize, start_sec: f64, end_sec: f64) -> Result<(f64, f64)> {
        let deck = deck.min(1);
        let ds = self.engine.status().decks[deck].clone();
        let tid = ds.track_id.ok_or_else(|| anyhow!("Deck {} is empty", deck + 1))?;
        if let Some(cur) = ds.mloop.filter(|_| ds.mloop_on || !(ds.region.is_some() && (ds.segment || ds.repeat))) {
            // a manual loop: same snapping, any length from 1/32 beat when quantize is off
            let a = self.analysis_of(tid)?;
            let beat = 60.0 / a.bpm;
            let q = self.settings.lock().mixing.quantize;
            let snap = |t: f64| if q { a.first_beat + ((t - a.first_beat) / beat).round() * beat } else { t };
            let min = if q { beat } else { beat / 32.0 };
            let mut s = snap(start_sec.min(end_sec)).max(0.0);
            let mut e = snap(start_sec.max(end_sec)).min(a.duration);
            if e - s < min * 0.99 {
                if (end_sec - cur[1]).abs() > 1e-6 {
                    e = s + min;
                } else {
                    s = e - min;
                }
            }
            self.engine.send(Cmd::SetManualLoop { deck, start_sec: s, end_sec: e });
            return Ok((s, e));
        }
        if ds.region.is_none() {
            bail!("nothing to resize on deck {}", deck + 1);
        }
        let a = self.analysis_of(tid)?;
        let beat = 60.0 / a.bpm;
        let snap = |t: f64| a.first_beat + ((t - a.first_beat) / beat).round() * beat;
        let (lo, hi) = (a.first_beat.max(0.0), a.duration);
        let mut s = snap(start_sec.min(end_sec)).clamp(lo, hi - beat);
        let mut e = snap(start_sec.max(end_sec)).clamp(lo + beat, hi);
        if e - s < beat * 0.99 {
            if (end_sec - ds.region.unwrap()[1]).abs() > 1e-6 {
                e = s + beat;
            } else {
                s = e - beat;
            }
        }
        let fade = (e - s) / beat;
        self.engine.send(Cmd::SetRegion { deck, uid: ds.item, start_sec: s, end_sec: e, segment: ds.segment, fade_beats: fade.min(16.0) });
        // keep the deck's "now playing" part in step (the badge shows its bars)
        let bar = beat * 4.0;
        if let Some(it) = self.dj.lock().deck_now[deck].as_mut().filter(|it| it.uid == ds.item && ds.item != 0) {
            it.start_bar = Some((s - a.first_beat) / bar);
            it.end_bar = Some((e - a.first_beat) / bar);
        }
        Ok((s, e))
    }

    // ------------------------------------------------------------ lyrics

    /// Every place a phrase is sung in a song, with the bars a loop of it would take.
    /// Transcribes the song first if needed (a few seconds; waits).
    pub fn lyric_hits(&self, track_id: i64, phrase: &str, bars: Option<f64>) -> Result<Vec<LyricHit>> {
        let l = crate::lyrics::ensure(track_id)?;
        let a = self.analysis_of(track_id)?;
        Ok(crate::lyrics::find(&l, phrase)
            .into_iter()
            .map(|h| {
                let (sb, eb) = crate::lyrics::loop_bars(h.start, h.end, a.first_beat, a.bpm, a.bars as f64, bars);
                LyricHit { occurrence: h.occurrence, start_sec: h.start, end_sec: h.end, words: h.words, line: h.line, start_bar: sb, end_bar: eb }
            })
            .collect())
    }

    /// Loop a sung phrase (or a time span, e.g. a lyric line) on a deck: whole bars, repeating,
    /// beat-matched and entering on the other deck's next bar. `vocals_only` turns the deck's
    /// music off (Some(false) = full song, None = leave the deck's setting).
    #[allow(clippy::too_many_arguments)]
    pub fn lyric_loop(
        &self,
        deck: usize,
        track_id: i64,
        phrase: Option<&str>,
        span: Option<(f64, f64)>,
        occurrence: Option<usize>,
        bars: Option<f64>,
        vocals_only: Option<bool>,
        by_ai: bool,
    ) -> Result<String> {
        let deck = deck.min(1);
        let name = self.track_name(track_id);
        let a = self.analysis_of(track_id)?;
        let (s, e, label) = match (phrase.filter(|p| !p.trim().is_empty()), span) {
            (Some(p), _) => {
                let l = crate::lyrics::ensure(track_id)?;
                let hits = crate::lyrics::find(&l, p);
                if hits.is_empty() {
                    let some: Vec<&str> = l.lines.iter().take(12).map(|x| x.text.as_str()).collect();
                    bail!("“{p}” isn't sung in {name} (as heard). Some of its lines: {}", some.join(" / "));
                }
                let k = occurrence.unwrap_or(1).clamp(1, hits.len());
                let h = &hits[k - 1];
                (h.start, h.end, format!("“{}”", h.words.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')))
            }
            (None, Some((s, e))) => (s, e.max(s + 0.1), "Lyric loop".to_string()),
            (None, None) => bail!("say which lyric to loop"),
        };
        let (sb, eb) = crate::lyrics::loop_bars(s, e, a.first_beat, a.bpm, a.bars as f64, bars);
        let was_playing = self.engine.status().decks[deck].playing;
        // the loop goes to the front of the deck's queue and takes over now
        self.deck_queue_add(deck, track_id, Some(sb), Some(eb), Some(label.clone()), Some(1.0), Some(0), by_ai)?;
        let uid = self.dj.lock().deck_queues[deck].first().map(|x| x.uid).unwrap_or(0);
        if let Some(v) = vocals_only {
            self.engine.send(Cmd::SetStemMix { deck, vocals: 1.0, music: if v { 0.0 } else { 1.0 } });
        }
        self.engine.send(Cmd::SetRepeat { deck, on: false }); // so the current song lets go
        self.deck_skip(deck)?;
        let t0 = Instant::now();
        while self.engine.status().decks[deck].item != uid {
            if t0.elapsed() > Duration::from_secs(10) {
                bail!("{name} is still loading — try again in a moment");
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        self.engine.send(Cmd::SetRepeat { deck, on: true });
        if !was_playing {
            self.deck_play(deck); // on the other deck's next bar, beat-matched
        }
        let n = eb - sb;
        let other = self.engine.status().decks[1 - deck].playing;
        let msg = format!(
            "Deck {}: looping {label} from {name} — {} bar{} (bars {}–{}){}{}",
            deck + 1,
            n,
            if n == 1.0 { "" } else { "s" },
            sb as i64 + 1,
            eb as i64,
            if vocals_only == Some(true) { ", vocals only" } else { "" },
            if other { format!(", in time with deck {}", 2 - deck) } else { String::new() },
        );
        self.log(if by_ai { "dj" } else { "user" }, msg.clone());
        Ok(msg)
    }

    /// When nothing else is busy, find the lyrics of what's on the decks and next in their
    /// queues (only once the lyrics finder is set up: its first use downloads the model).
    fn lyrics_prefetch(self: &Arc<Self>) {
        if !crate::lyrics::set_up() || crate::lyrics::busy() || crate::stems::busy() || !self.settings.lock().mixing.auto_stems {
            return;
        }
        let st = self.engine.status();
        let mut c: Vec<i64> = st.decks.iter().filter_map(|d| d.track_id).collect();
        {
            let dj = self.dj.lock();
            c.extend(dj.deck_queues.iter().flat_map(|q| q.iter().take(2).map(|x| x.track_id)));
            c.extend(dj.queue.iter().take(3)); // the set's next songs: their song maps get lyrics
        }
        if let Some(id) = c.into_iter().find(|id| {
            crate::stems::is_separated(*id)
                && crate::lyrics::state(*id).0 == "none"
                && self.lib.track(*id).is_some_and(|t| !t.path.starts_with(crate::stems::SCHEME))
        }) {
            crate::lyrics::ensure_bg(id);
        }
    }

    /// Take the track off a deck. If the deck has a queue, its next item gets cued right away.
    pub fn deck_eject(&self, deck: usize) {
        let deck = deck.min(1);
        self.engine.send(Cmd::Unload(deck));
        let mut dj = self.dj.lock();
        dj.deck_now[deck] = None;
        dj.deck_feed[deck] = None;
    }

    pub fn analysis_of(&self, id: i64) -> Result<Analysis> {
        self.lib.analysis(id).ok_or_else(|| anyhow!("track {id} not found or not analyzed yet"))
    }

    /// Tempo the set is running at (what incoming tracks get synced to).
    /// The tempo the set will be at when `from` hands over: today's tempo carried through the
    /// queued mixes before it. A pair too far apart to beat-match (echo out, brake) leaves the
    /// next track at its own tempo, which then leads (e.g. 124 house → brake → 172 DnB).
    pub fn expected_master_bpm(&self, from: i64) -> f64 {
        let st = self.engine.status();
        let md = &st.decks[st.master];
        let (queue, hold, set_bpm) = {
            let dj = self.dj.lock();
            (dj.queue.iter().copied().collect::<Vec<i64>>(), dj.tempo_hold, dj.set_bpm)
        };
        if md.playing && md.track_id == Some(from) {
            return self.master_bpm(from);
        }
        let native = self.lib.analysis(from).map(|a| a.bpm).unwrap_or(0.0);
        if !hold {
            // each track eases back to its own tempo after its mix
            return native;
        }
        // a held tempo carries through the queue until a mix too far to beat-match resets it
        let (mut bpm, rest) = match md.track_id.filter(|_| md.playing) {
            Some(_) => (self.master_bpm(from), &queue[..]),
            None => match queue.first() {
                Some(&first) => (set_bpm.or_else(|| self.lib.analysis(first).map(|a| a.bpm)).unwrap_or(0.0), &queue[1..]),
                None => return native,
            },
        };
        for &next in rest {
            if let Some(ta) = self.lib.analysis(next) {
                if !automix::sync_rate(bpm, ta.bpm).1 {
                    bpm = ta.bpm;
                }
            }
            if next == from {
                return bpm;
            }
        }
        native
    }

    pub fn master_bpm(&self, fallback_track: i64) -> f64 {
        let st = self.engine.status();
        let md = &st.decks[st.master];
        if md.playing && md.bpm > 0.0 {
            // mid-glide: the tempo it is heading for
            if let Some(g) = self.dj.lock().glide.as_ref().filter(|g| g.deck == st.master && md.rate > 0.0) {
                return md.bpm / md.rate * g.to_rate;
            }
            return md.bpm;
        }
        if let Some(b) = self.dj.lock().set_bpm {
            return b;
        }
        self.lib.analysis(fallback_track).map(|a| a.bpm).unwrap_or(0.0)
    }

    pub fn queue_tracks(&self, ids: Vec<i64>, replace: bool) -> Result<Vec<i64>> {
        for id in &ids {
            let t = self.lib.track(*id).ok_or_else(|| anyhow!("unknown track id {id}"))?;
            if t.status != "ok" {
                return Err(anyhow!("track {id} ({}) is not analyzed yet (status {})", t.title, t.status));
            }
        }
        // the playing track (or the opener the app is starting) isn't queued again
        let st = self.engine.status();
        let md = &st.decks[st.master];
        let playing = md.track_id.filter(|_| md.playing);
        let mut dj = self.dj.lock();
        let starting = if dj.start_requested { dj.queue.front().copied() } else { None };
        let ids: Vec<i64> = ids.into_iter().filter(|id| Some(*id) != playing && Some(*id) != starting).collect();
        if replace {
            dj.queue.retain(|x| Some(*x) == starting);
        }
        dj.queue.extend(ids);
        Ok(dj.queue.iter().copied().collect())
    }

    pub fn plan_transition(&self, mut plan: TransitionPlan) -> Result<ResolvedPlan> {
        for l in &plan.automation {
            if !automix::valid_lane_param(&l.param) {
                return Err(anyhow!("invalid automation param '{}'; use out|in . volume|eq_low|eq_mid|eq_high|filter|echo", l.param));
            }
        }
        let from = self.analysis_of(plan.from_track_id)?;
        let to = self.analysis_of(plan.to_track_id)?;
        let master = self.expected_master_bpm(plan.from_track_id);
        let master = if master > 0.0 { master } else { from.bpm };
        let resolved = automix::resolve(&plan, &from, &to, master);
        if plan.source.is_empty() {
            plan.source = "ai".into();
        }
        let mut dj = self.dj.lock();
        dj.plan_rev += 1;
        let rev = dj.plan_rev;
        dj.plans.insert((plan.from_track_id, plan.to_track_id), (plan, rev));
        Ok(resolved)
    }

    /// The whole set in one go: queue `ids` in order and plan every transition (from the
    /// playing / opening / last queued track on) — the style per pair from tempo, genre and
    /// energy, the mix points from each song's phrases. `overrides` (keyed by to_track_id)
    /// change single transitions; anything left out is planned here. Starts the set when
    /// nothing is playing and `start` is set. Returns one line per transition.
    pub fn build_set(&self, ids: Vec<i64>, replace: bool, overrides: &[serde_json::Value], start: bool) -> Result<Vec<String>> {
        let mut notes = Vec::new();
        let ids: Vec<i64> = ids
            .into_iter()
            .filter(|id| match self.lib.track(*id) {
                Some(t) if t.status == "ok" => true,
                Some(t) => {
                    notes.push(format!("skipped #{id} {}: not analyzed yet", t.title));
                    false
                }
                None => {
                    notes.push(format!("skipped #{id}: no such track"));
                    false
                }
            })
            .collect();
        if ids.is_empty() {
            bail!("no playable tracks given");
        }
        // what the first new track mixes out of
        let st = self.engine.status();
        let md = &st.decks[st.master];
        let playing = md.track_id.filter(|_| md.playing);
        let prev = {
            let dj = self.dj.lock();
            let starting = if dj.start_requested { dj.queue.front().copied() } else { None };
            if replace {
                playing.or(starting)
            } else {
                dj.queue.back().copied().or(playing).or(starting)
            }
        };
        let queue = self.queue_tracks(ids.clone(), replace)?;
        let order: Vec<i64> = prev.into_iter().chain(ids.iter().copied().filter(|id| Some(*id) != prev)).collect();
        for w in order.windows(2) {
            let (from, to) = (w[0], w[1]);
            let (Some(ft), Some(tt), Ok(fa), Ok(ta)) = (self.lib.track(from), self.lib.track(to), self.analysis_of(from), self.analysis_of(to)) else { continue };
            let master = self.expected_master_bpm(from);
            let master = if master > 0.0 { master } else { fa.bpm };
            let style = automix::auto_style(&ft, &tt, &fa, &ta, master);
            let mut plan = automix::auto_plan(&ft, &tt, style);
            plan.source = "ai".into();
            plan.notes = "set plan".into();
            if let Some(o) = overrides.iter().find(|o| o["to_track_id"].as_i64() == Some(to)) {
                let mut v = serde_json::to_value(&plan)?;
                if let (Some(base), Some(over)) = (v.as_object_mut(), o.as_object()) {
                    for (k, x) in over {
                        if !x.is_null() {
                            base.insert(k.clone(), x.clone());
                        }
                    }
                }
                v["from_track_id"] = serde_json::json!(from);
                v["source"] = serde_json::json!("ai");
                match serde_json::from_value::<TransitionPlan>(v) {
                    Ok(p) => plan = p,
                    Err(e) => notes.push(format!("override for #{to} ignored: {e}")),
                }
            }
            match self.plan_transition(plan) {
                Ok(r) => notes.push(format!(
                    "#{from} → #{to} {}: {} over {} bars from bar {}{}{}",
                    self.track_name(to),
                    r.style.name(),
                    r.length_bars,
                    r.mix_out_bar,
                    if r.tempo_synced { String::new() } else { format!(" (tempo {:.0}→{:.0}, not beat-matched)", master, ta.bpm) },
                    r.warnings.first().map(|w| format!(" — {w}")).unwrap_or_default()
                )),
                Err(e) => notes.push(format!("#{from} → #{to}: {e}")),
            }
        }
        if start && !st.decks.iter().any(|d| d.playing) && !queue.is_empty() {
            self.request_start();
            notes.push("starting the set".into());
        }
        Ok(notes)
    }

    /// A set was asked for and nothing is playing: start a fitting opener right away (the AI
    /// builds the set from it). Returns the track, or None when the request isn't a set.
    pub fn quick_start(&self, brief: &str) -> Option<i64> {
        let b = brief.to_lowercase();
        let st = self.engine.status();
        if st.decks.iter().any(|d| d.playing) {
            return None;
        }
        // exact instructions (decks, loops, lyrics, stems, named orders) are carried out by the AI
        let exact = ["deck", "loop", "lyric", "vocal", "stem", "acapella", "instrumental", " then ", "after that", "playlist", "track "].iter().any(|w| b.contains(w));
        let vibe = ["set", "mix", "vibe", "party", "energy", "warm", "peak", "dj", "music", "play some", "something"].iter().any(|w| b.contains(w)) || brief_has_genre(&b);
        if exact || !vibe {
            return None;
        }
        let id = automix::pick_opener(&self.lib.all(), brief)?;
        {
            let mut dj = self.dj.lock();
            dj.queue.clear();
            dj.queue.push_back(id);
            dj.plans.clear();
            dj.brief = Some(brief.to_string());
            dj.start_requested = true;
            dj.autopilot = true;
        }
        self.log("dj", format!("Starting with {} while the AI plans the set", self.track_name(id)));
        Some(id)
    }

    pub fn request_start(&self) {
        let mut dj = self.dj.lock();
        dj.start_requested = true;
        dj.autopilot = true;
    }

    pub fn stop(&self) {
        {
            let mut dj = self.dj.lock();
            dj.autopilot = false;
            dj.start_requested = false;
            dj.armed = None;
        }
        self.engine.send(Cmd::CancelTransition);
        self.engine.send(Cmd::Pause(0));
        self.engine.send(Cmd::Pause(1));
    }

    pub fn skip(&self) -> Result<String> {
        let st = self.engine.status();
        match &st.transition {
            Some(t) if t.state == "armed" => {
                self.engine.send(Cmd::TriggerSoon { length_beats: Some(t.length_beats.min(16.0)) });
                Ok("transition will fire on the next bar".into())
            }
            Some(_) => Err(anyhow!("a transition is already running")),
            None => Err(anyhow!("nothing armed yet — queue a next track first")),
        }
    }

    pub fn set_tempo(&self, bpm: f64, bars: f64) -> Result<()> {
        let st = self.engine.status();
        let m = st.master;
        let id = st.decks[m].track_id.ok_or_else(|| anyhow!("nothing playing"))?;
        let a = self.analysis_of(id)?;
        let (to_rate, ok) = automix::sync_rate(bpm, a.bpm);
        if !ok {
            return Err(anyhow!("{bpm} BPM is more than 8% away from the playing track ({:.1})", a.bpm));
        }
        let secs = bars.max(1.0) * 240.0 / bpm;
        let mut dj = self.dj.lock();
        dj.glide = Some(Glide { deck: m, from_rate: st.decks[m].rate, to_rate, start: Instant::now(), dur: Duration::from_secs_f64(secs) });
        dj.set_bpm = Some(bpm);
        dj.tempo_hold = true;
        dj.rearm = true;
        Ok(())
    }

    // ------------------------------------------------------------ hands-on deck actions
    // Shared by the on-screen decks and hardware controllers.

    fn cues_for(&self, id: i64) -> crate::library::TrackCues {
        if let Some(c) = self.cues.lock().get(&id) {
            return c.clone();
        }
        let c = self.lib.cues(id);
        self.cues.lock().insert(id, c.clone());
        c
    }

    fn save_cues(&self, id: i64, c: crate::library::TrackCues) {
        let _ = self.lib.set_cues(id, &c);
        self.cues.lock().insert(id, c);
    }

    /// Snap a position to the nearest beat when quantize is on.
    fn snap(&self, id: i64, pos: f64) -> f64 {
        if !self.settings.lock().mixing.quantize {
            return pos;
        }
        match self.lib.analysis(id) {
            Some(a) => {
                let beat = 60.0 / a.bpm;
                (a.first_beat + ((pos - a.first_beat) / beat).round() * beat).max(0.0)
            }
            None => pos,
        }
    }

    pub fn deck_play_toggle(&self, deck: usize) {
        let d = self.engine.status().decks[deck].clone();
        if d.track_id.is_none() {
            return;
        }
        self.cue_preview.lock()[deck] = false;
        if d.playing || d.starting {
            self.engine.send(Cmd::Pause(deck));
        } else {
            self.deck_play(deck);
        }
    }

    /// PLAY "at the right time": with the other deck playing, the engine starts this one on
    /// its next bar, beat-matched; otherwise immediately.
    pub fn deck_play(&self, deck: usize) {
        self.deck_play_at(deck, 1.0);
    }

    /// Like PLAY, but entering on the other deck's next `phrase_bars`-bar boundary.
    pub fn deck_play_at(&self, deck: usize, phrase_bars: f64) {
        let range = (self.settings.lock().mixing.sync_range_pct / 100.0).max(0.12);
        self.engine.send(Cmd::PlaySynced { deck: deck.min(1), sync_range: range, phrase_bars });
    }

    // ------------------------------------------------------------ AI cursor

    /// Show an AI action on screen (the AI cursor) and wait until it has been acted out,
    /// so the change lands exactly when the cursor "drops" it.
    pub fn ai_gesture(&self, mut action: serde_json::Value) {
        if !self.settings.lock().ai.cursor {
            return;
        }
        // window hidden / on another space: nobody would see it, don't wait for it
        if !self.cursor_alive.lock().map(|t| t.elapsed() < Duration::from_millis(1500)).unwrap_or(false) {
            return;
        }
        let (tx, rx) = crossbeam_channel::bounded(1);
        let id = {
            let mut g = self.gestures.lock();
            g.0 += 1;
            let id = g.0;
            g.1.insert(id, tx);
            id
        };
        action["id"] = serde_json::json!(id);
        if self.app.emit("ai://action", action).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(8));
        }
        self.gestures.lock().1.remove(&id);
    }

    pub fn ai_gesture_done(&self, id: u64) {
        if let Some(tx) = self.gestures.lock().1.remove(&id) {
            let _ = tx.send(());
        }
    }

    /// rekordbox-style CUE: playing → back to cue and stop; paused off the cue → set cue here;
    /// paused on the cue → preview while held.
    pub fn deck_cue(&self, deck: usize, down: bool) {
        let d = self.engine.status().decks[deck].clone();
        let Some(id) = d.track_id else { return };
        let mut cues = self.cues_for(id);
        let cue_pos = cues.cue.unwrap_or_else(|| self.lib.analysis(id).map(|a| a.first_beat).unwrap_or(0.0));
        if down {
            if d.playing && !self.cue_preview.lock()[deck] {
                self.engine.send(Cmd::Pause(deck));
                self.engine.send(Cmd::Seek { deck, sec: cue_pos });
            } else if (d.pos - cue_pos).abs() < 0.05 {
                self.cue_preview.lock()[deck] = true;
                self.engine.send(Cmd::Play(deck));
            } else {
                let p = self.snap(id, d.pos);
                cues.cue = Some(p);
                self.save_cues(id, cues);
                self.engine.send(Cmd::Seek { deck, sec: p });
            }
        } else if std::mem::take(&mut self.cue_preview.lock()[deck]) {
            self.engine.send(Cmd::Pause(deck));
            self.engine.send(Cmd::Seek { deck, sec: cue_pos });
        }
    }

    pub fn hot_cue(&self, deck: usize, idx: usize, clear: bool) {
        let d = self.engine.status().decks[deck].clone();
        let Some(id) = d.track_id else { return };
        if idx >= 8 {
            return;
        }
        let mut cues = self.cues_for(id);
        if clear {
            cues.hot[idx] = None;
            cues.names[idx] = None;
            cues.colors[idx] = None;
            self.save_cues(id, cues);
        } else if let Some(p) = cues.hot[idx] {
            self.engine.send(Cmd::Seek { deck, sec: p });
        } else {
            cues.hot[idx] = Some(self.snap(id, d.pos));
            self.save_cues(id, cues);
        }
    }

    /// Name / colour a hot cue (empty name / None colour = clear).
    pub fn hot_cue_meta(&self, track_id: i64, idx: usize, name: Option<String>, color: Option<String>) -> Result<crate::library::TrackCues> {
        if idx >= 8 {
            bail!("hot cues are A–H");
        }
        let mut cues = self.cues_for(track_id);
        if let Some(n) = name {
            cues.names[idx] = Some(n.trim().to_string()).filter(|n| !n.is_empty());
        }
        if let Some(c) = color {
            cues.colors[idx] = Some(c).filter(|c| !c.is_empty());
        }
        self.save_cues(track_id, cues.clone());
        Ok(cues)
    }

    /// Memory cues on the song on a deck. op: add (at the playhead, on the beat when quantize is
    /// on), delete / rename / jump (index into the list), prev / next (jump to the one before /
    /// after the playhead).
    pub fn memory_cue(&self, deck: usize, op: &str, index: Option<usize>, name: Option<String>) -> Result<crate::library::TrackCues> {
        let deck = deck.min(1);
        let d = self.engine.status().decks[deck].clone();
        let id = d.track_id.ok_or_else(|| anyhow!("Deck {} is empty", deck + 1))?;
        let mut cues = self.cues_for(id);
        let idx = || index.filter(|&i| i < cues.memory.len()).ok_or_else(|| anyhow!("no such memory cue"));
        match op {
            "add" => {
                let t = self.snap(id, d.pos);
                if !cues.memory.iter().any(|m| (m.t - t).abs() < 0.05) {
                    cues.memory.push(crate::library::MemoryCue { t, name: name.unwrap_or_default(), color: None });
                    cues.memory.sort_by(|a, b| a.t.total_cmp(&b.t));
                }
            }
            "delete" => {
                let i = idx()?;
                cues.memory.remove(i);
            }
            "rename" => {
                let i = idx()?;
                cues.memory[i].name = name.unwrap_or_default().trim().to_string();
            }
            "jump" => {
                let i = idx()?;
                self.engine.send(Cmd::Seek { deck, sec: cues.memory[i].t });
                return Ok(cues);
            }
            "prev" | "next" => {
                let t = if op == "next" {
                    cues.memory.iter().map(|m| m.t).find(|&t| t > d.pos + 0.05)
                } else {
                    cues.memory.iter().map(|m| m.t).rev().find(|&t| t < d.pos - 0.3)
                };
                if let Some(t) = t {
                    self.engine.send(Cmd::Seek { deck, sec: t });
                }
                return Ok(cues);
            }
            _ => bail!("unknown memory cue op {op}"),
        }
        self.save_cues(id, cues.clone());
        Ok(cues)
    }

    pub fn hot_cues_set(&self, deck: usize) -> [bool; 8] {
        let id = self.engine.status().decks[deck].track_id;
        let mut out = [false; 8];
        if let Some(id) = id {
            if let Some(c) = self.cues.lock().get(&id) {
                for i in 0..8 {
                    out[i] = c.hot[i].is_some();
                }
            }
        }
        out
    }

    pub fn track_cues(&self, id: i64) -> crate::library::TrackCues {
        self.cues_for(id)
    }

    pub fn toggle_pfl(&self, deck: usize) {
        let on = !self.engine.status().decks[deck].cue;
        self.engine.send(Cmd::SetCue { deck, on });
    }

    pub fn set_cue_mix(&self, v: f32) {
        self.engine.send(Cmd::SetCueMix(v));
        self.settings.lock().mixing.cue_mix = v;
    }

    /// Tempo slider moved by a human. During autopilot the master tempo follows it.
    pub fn set_manual_rate(&self, deck: usize, rate: f64) {
        self.engine.send(Cmd::SetRate { deck, rate });
        let st = self.engine.status();
        if st.master == deck {
            if let Some(a) = st.decks[deck].track_id.and_then(|id| self.lib.analysis(id)) {
                let mut dj = self.dj.lock();
                dj.set_bpm = Some(a.bpm * rate);
                dj.glide = None;
            }
        }
    }

    // ------------------------------------------------------------ play next

    /// Put a track at the front of the queue and arm a transition into it right away.
    /// `soon`: mix at the next 8-bar phrase instead of the playing track's outro.
    /// The default plan is armed immediately; if Claude is available it refines the plan
    /// in the background (the engine re-arms if the new plan arrives before the mix fires).
    pub fn play_next(self: &Arc<Self>, id: i64, soon: bool) -> Result<String> {
        let track = self.lib.track(id).ok_or_else(|| anyhow!("unknown track {id}"))?;
        if track.status != "ok" {
            return Err(anyhow!("{} is still being analyzed", track.title));
        }
        let st = self.engine.status();
        let md = st.decks[st.master].clone();
        let name = self.track_name(id);

        // nothing playing: just start with it
        if !md.playing || md.track_id.is_none() {
            {
                let mut dj = self.dj.lock();
                dj.queue.retain(|x| *x != id);
                dj.queue.push_front(id);
            }
            self.request_start();
            return Ok(format!("Starting with {name}"));
        }
        let cur = md.track_id.unwrap();
        if cur == id {
            return Err(anyhow!("{name} is already playing"));
        }
        if st.transition.as_ref().map(|t| t.state == "running").unwrap_or(false) {
            // a mix is in progress: this becomes the one after it
            let mut dj = self.dj.lock();
            dj.queue.retain(|x| *x != id);
            let pos = dj.queue.len().min(1);
            dj.queue.insert(pos, id);
            drop(dj);
            self.log("user", format!("Play next: {name}"));
            return Ok(format!("{name} is up after the current mix"));
        }

        let from = self.analysis_of(cur)?;
        let to = self.analysis_of(id)?;
        let master = if md.bpm > 0.0 { md.bpm } else { from.bpm };
        let (_, synced) = automix::sync_rate(master, to.bpm);
        let style = if synced { self.settings.lock().mixing.default_style } else { automix::Style::EchoOut };
        let mix_out_bar = if soon {
            let bar = (md.beat / 4.0).floor().max(0.0);
            Some(((bar + 2.0) / 8.0).ceil() * 8.0)
        } else {
            None
        };
        let plan = TransitionPlan {
            from_track_id: cur,
            to_track_id: id,
            style,
            length_bars: if soon && synced { Some(8.0) } else { None },
            mix_out_bar,
            mix_in_bar: None,
            bass_swap_bar: None,
            automation: vec![],
            notes: if synced { "requested by you".into() } else { format!("requested by you — {:.0}→{:.0} BPM is too far to beat-match, so it echoes out", master, to.bpm) },
            source: "user".into(), fx: None, vocal_carry: None, key_shift: None, vocal_out: false,
        };
        {
            let mut dj = self.dj.lock();
            dj.queue.retain(|x| *x != id);
            dj.queue.push_front(id);
        }
        let resolved = self.plan_transition(plan)?;
        self.log("user", format!("Play next: {name}"));
        let when = format!("bar {}", resolved.mix_out_bar + 1.0);
        let how = resolved.style.name().replace('_', " ");
        let msg = if resolved.tempo_synced {
            format!("{name} mixes in at {when} ({how}, synced to {:.1} BPM)", master)
        } else {
            format!("{name} comes in at {when} with an {how} ({:.0} → {:.0} BPM)", master, to.bpm)
        };
        self.log("dj", msg.clone());

        // let the AI refine the transition if it's free
        let agent_free = self.claude.lock().is_some() && !self.dj.lock().agent_running;
        if agent_free {
            agent::spawn_refine(self.clone(), cur, id, resolved.mix_out_bar, soon);
        }
        Ok(msg)
    }

    // ------------------------------------------------------------ controller audio routing

    /// Controller connected: route master → 1/2 and headphones → 3/4 on its sound card.
    pub fn controller_connected(&self, midi_port: &str) {
        let (auto_audio, preset) = {
            let s = self.settings.lock();
            (s.controller.auto_audio, s.controller.preset.clone())
        };
        if !auto_audio {
            return;
        }
        // the DDJ-200 has no sound card: don't go looking for one (or grab another DDJ's)
        if !crate::midi::has_sound_card(midi_port, &preset) {
            self.log("system", format!("{midi_port} has no sound card: audio stays on the current output"));
            return;
        }
        if self.auto_audio_declined.lock().as_deref() == Some(midi_port) {
            return;
        }
        let key = midi_port
            .split(|c: char| c.is_whitespace() || c == ':')
            .find(|w| w.to_lowercase().contains("ddj"))
            .unwrap_or(midi_port)
            .to_lowercase();
        let prime_go = crate::midi::preset_for_port(midi_port) == crate::midi::PRESET_PRIME_GO;
        let devices = crate::engine::list_devices();
        let Some(dev) = devices
            .iter()
            .filter(|d| d.max_channels >= 2)
            .find(|d| if prime_go { crate::midi::is_prime_go_device(&d.name) } else { d.name.to_lowercase().contains(&key) })
            .or_else(|| if prime_go { None } else { devices.iter().find(|d| d.name.to_lowercase().contains("ddj")) })
        else {
            self.log("system", format!("{midi_port}: no matching sound card found — audio stays on the current output"));
            return;
        };
        let current = self.settings.lock().audio.clone();
        let cue = if dev.max_channels >= 4 { Some([2, 3]) } else { None };
        // compare with what's actually playing: the saved device may have failed to open at launch
        let live = self.engine.status();
        if live.output == dev.name && live.cue_out == cue && live.audio_error.is_none() {
            *self.auto_audio_device.lock() = Some(dev.name.clone());
            return;
        }
        // if settings already point at the controller (saved from a previous session), the
        // "previous" output to restore on unplug is the system default
        let current = if current.device.as_deref() == Some(dev.name.as_str()) { Default::default() } else { current };
        let new_cfg = crate::engine::AudioConfig { device: Some(dev.name.clone()), sample_rate: None, buffer_size: current.buffer_size, master_out: Some([0, 1]), cue_out: cue };
        match self.engine.reconfigure(new_cfg.clone()) {
            Ok(_) => {
                *self.audio_before_controller.lock() = Some(current);
                *self.auto_audio_device.lock() = Some(dev.name.clone());
                self.settings.lock().audio = new_cfg;
                let _ = self.save_settings();
                let what = if cue.is_some() { "master on 1–2, headphones on 3–4" } else { "master on 1–2" };
                self.log("system", format!("Audio switched to {} ({what})", dev.name));
                let _ = self.app.emit("audio://switched", AudioSwitched { device: dev.name.clone(), reason: what.into(), undoable: true });
            }
            Err(e) => self.log("error", format!("Couldn't switch audio to {}: {e}", dev.name)),
        }
    }

    /// Controller unplugged: if we were using its sound card, go back to the previous output.
    pub fn controller_disconnected(&self, midi_port: &str) {
        if self.auto_audio_declined.lock().as_deref() == Some(midi_port) {
            *self.auto_audio_declined.lock() = None; // replugging will offer the switch again
        }
        let using = self.settings.lock().audio.device.clone();
        let auto = self.auto_audio_device.lock().take();
        if auto.is_none() || using != auto {
            return;
        }
        self.restore_audio("Controller unplugged");
    }

    /// Undo the automatic switch (and don't redo it until the controller is replugged).
    pub fn undo_audio_switch(&self) -> Result<()> {
        if let Some(port) = self.controller.lock().connected.clone() {
            *self.auto_audio_declined.lock() = Some(port);
        }
        *self.auto_audio_device.lock() = None;
        self.restore_audio("Undo");
        Ok(())
    }

    fn restore_audio(&self, why: &str) {
        let prev = self.audio_before_controller.lock().take().unwrap_or_default();
        let info = self.engine.reconfigure(prev.clone()).or_else(|_| self.engine.reconfigure(Default::default()));
        let cfg = if info.is_ok() { prev } else { Default::default() };
        self.settings.lock().audio = cfg;
        let _ = self.save_settings();
        let name = self.engine.status().output;
        self.log("system", format!("{why}: audio back on {name}"));
        let _ = self.app.emit("audio://switched", AudioSwitched { device: name, reason: why.into(), undoable: false });
    }

    pub fn save_settings(&self) -> Result<()> {
        let s = self.settings.lock().clone();
        s.apply_globals();
        s.save(&self.data_dir)
    }

    // ------------------------------------------------------------ director

    pub fn spawn_director(self: &Arc<Self>) {
        let me = self.clone();
        std::thread::Builder::new()
            .name("director".into())
            .spawn(move || loop {
                me.tick();
                std::thread::sleep(Duration::from_millis(50));
            })
            .unwrap();
    }

    fn tick(self: &Arc<Self>) {
        let st = self.engine.status();
        self.deck_queue_tick(&st);
        self.deck_stems_tick(&st);
        self.stems_prefetch();
        self.next_stems_tick(&st);
        self.lyrics_prefetch();
        self.library_prepare_tick();
        self.lib.ensure_structure();

        // tempo glide
        {
            let mut dj = self.dj.lock();
            // a mix starting freezes the tempo where it is (both decks must stay matched)
            if dj.glide.is_some() && st.transition.as_ref().map(|t| t.state == "running").unwrap_or(false) {
                dj.glide = None;
            }
            if let Some(g) = &dj.glide {
                let f = (g.start.elapsed().as_secs_f64() / g.dur.as_secs_f64()).min(1.0);
                self.engine.send(Cmd::SetRate { deck: g.deck, rate: g.from_rate + (g.to_rate - g.from_rate) * f });
                if f >= 1.0 {
                    dj.glide = None;
                }
            }
        }

        // completed transition
        let done = {
            let mut dj = self.dj.lock();
            match &dj.armed {
                Some(a) if st.last_done_transition >= a.id => {
                    let a = dj.armed.take().unwrap();
                    // normally the front; but a "play next" may have jumped in while this mix ran
                    if let Some(i) = dj.queue.iter().position(|x| *x == a.to) {
                        dj.queue.remove(i);
                    }
                    dj.played(a.to);
                    Some(a.to)
                }
                _ => None,
            }
        };
        if let Some(to) = done {
            self.dj.lock().copilot.min_out_bar = None;
            self.log("dj", format!("Now playing {}", self.track_name(to)));
            // like a DJ riding the pitch fader: the new track eases back to its own tempo over
            // 16 bars, so the set's tempo follows the music instead of staying at the opener's
            let m = st.master;
            let d = &st.decks[m];
            let mut dj = self.dj.lock();
            if !dj.tempo_hold && d.track_id == Some(to) && (d.rate - 1.0).abs() > 0.002 {
                if let Some(native) = self.lib.analysis(to).map(|a| a.bpm) {
                    let secs = 16.0 * 240.0 / native.max(1.0);
                    dj.glide = Some(Glide { deck: m, from_rate: d.rate, to_rate: 1.0, start: Instant::now(), dur: Duration::from_secs_f64(secs) });
                    dj.set_bpm = Some(native);
                    drop(dj);
                    self.log("dj", format!("Tempo easing back to {native:.1} BPM"));
                }
            }
        }

        // start of a set
        let start = {
            let dj = self.dj.lock();
            dj.start_requested
        };
        if start {
            if st.decks.iter().any(|d| d.playing) {
                self.dj.lock().start_requested = false;
            } else {
                let first = self.dj.lock().queue.front().copied();
                if let Some(first) = first {
                    let deck = st.master;
                    match self.load_to_deck(deck, first, 0.0) {
                        Ok(()) => {
                            self.engine.send(Cmd::SetMaster(deck));
                            self.engine.send(Cmd::Play(deck));
                            let bpm = self.lib.analysis(first).map(|a| a.bpm);
                            {
                                let mut dj = self.dj.lock();
                                dj.queue.pop_front();
                                dj.played(first);
                                dj.start_requested = false;
                                dj.autopilot = true;
                                dj.set_bpm = bpm;
                                dj.tempo_hold = false;
                            }
                            self.log("dj", format!("Set started with {}", self.track_name(first)));
                        }
                        Err(e) => {
                            self.dj.lock().queue.pop_front();
                            self.log("error", format!("Couldn't load {}: {e}", self.track_name(first)));
                        }
                    }
                    return;
                } else {
                    // nothing queued yet: let the AI (or fallback) fill it
                    self.maybe_refill(&st, true);
                    return;
                }
            }
        }

        if !self.dj.lock().autopilot {
            return;
        }
        // the DJ is mixing by hand: follow them, don't load or arm anything
        if self.copilot_tick(&st) {
            return;
        }
        let m = st.master;
        let o = 1 - m;
        let md = &st.decks[m];

        if !md.playing && st.transition.is_none() {
            let mut dj = self.dj.lock();
            if md.ended && dj.armed.is_none() {
                dj.autopilot = false;
                drop(dj);
                self.log("dj", "Set finished — queue more tracks or describe a new set.");
            }
            return;
        }

        // the vocals / music got ready after a mix was armed: arm it again with the vocal carry
        let carry_now = {
            let armed = self.dj.lock().armed.clone();
            match armed {
                Some(a) if !a.resolved.vocal_carry && a.resolved.tempo_synced && matches!(a.resolved.style, automix::Style::Blend | automix::Style::BassSwap) => {
                    let allowed = self.dj.lock().plans.get(&(a.from, a.to)).map(|p| p.0.vocal_carry != Some(false)).unwrap_or(true);
                    let plan = self.dj.lock().plans.get(&(a.from, a.to)).map(|p| p.0.clone());
                    allowed
                        && match (self.analysis_of(a.from), self.analysis_of(a.to), plan) {
                            (Ok(fa), Ok(ta), Some(p)) => self.harmony(&st, a.from_deck, a.to_deck, &fa, &ta, a.resolved.incoming_rate, &p).vocal_carry,
                            (Ok(fa), Ok(ta), None) => {
                                let p = automix::auto_plan(&self.lib.track(a.from).unwrap_or_default(), &self.lib.track(a.to).unwrap_or_default(), a.resolved.style);
                                self.harmony(&st, a.from_deck, a.to_deck, &fa, &ta, a.resolved.incoming_rate, &p).vocal_carry
                            }
                            _ => false,
                        }
                }
                _ => false,
            }
        };
        // invalidate an armed (not yet fired) transition when the queue/plan changed
        {
            let mut dj = self.dj.lock();
            if let Some(a) = &dj.armed {
                let engine_armed = st.transition.as_ref().map(|t| t.id == a.id && t.state == "armed").unwrap_or(false);
                if engine_armed {
                    let plan_changed = dj.plans.get(&(a.from, a.to)).map(|p| p.1 != a.rev).unwrap_or(false);
                    if dj.queue.front() != Some(&a.to) || plan_changed || dj.rearm || carry_now {
                        self.engine.send(Cmd::CancelTransition);
                        dj.armed = None;
                        dj.rearm = false;
                    }
                }
            }
        }

        // load + arm the next track
        let (armed_none, next) = {
            let dj = self.dj.lock();
            (dj.armed.is_none(), dj.queue.front().copied())
        };
        if armed_none && st.transition.is_none() {
            if let (Some(next), Some(cur)) = (next, md.track_id) {
                if st.decks[o].track_id != Some(next) || st.decks[o].playing {
                    let recently = {
                        let dj = self.dj.lock();
                        matches!(dj.pending_load, Some((d, id, t)) if d == o && id == next && t.elapsed() < Duration::from_secs(2))
                    };
                    if !recently {
                        self.dj.lock().pending_load = Some((o, next, Instant::now()));
                        if let Err(e) = self.load_to_deck(o, next, 0.0) {
                            let mut dj = self.dj.lock();
                            dj.queue.retain(|x| *x != next);
                            drop(dj);
                            self.log("error", format!("Skipping {}: {e}", self.track_name(next)));
                        }
                    }
                } else {
                    self.arm(cur, next, m, o);
                }
            }
        }

        self.maybe_refill(&st, false);
    }

    /// Key shift, vocal carry and the hook loop for a beat-matched blend — what makes a mix
    /// sound like one song turning into the next rather than two songs at once.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn harmonize(&self, st: &EngineStatus, plan: &TransitionPlan, resolved: &mut automix::ResolvedPlan, cur: i64, fa: &crate::analysis::Analysis, ta: &crate::analysis::Analysis, m: usize, o: usize) {
        if !(resolved.tempo_synced && matches!(resolved.style, automix::Style::Blend | automix::Style::BassSwap | automix::Style::FilterSweep)) {
            return;
        }
        let h = self.harmony(st, m, o, fa, ta, resolved.incoming_rate, plan);
        resolved.key_shift = h.key_shift;
        resolved.vocal_carry = h.vocal_carry && plan.automation.is_empty();
        if resolved.vocal_carry {
            // hook loop: the outgoing vocal phrase repeats over the new drop for 8 bars
            let swap = plan.bass_swap_bar.or(resolved.bass_swap_bar).unwrap_or(resolved.length_bars);
            if let Some(hook) = self.vocal_hook(cur, fa, resolved.mix_out_bar + swap) {
                if resolved.mix_in_bar + swap + 8.0 <= ta.bars as f64 {
                    resolved.hook_loop_sec = Some(hook);
                    resolved.length_bars = swap + 8.0;
                }
            }
        }
    }

    fn arm(&self, cur: i64, next: i64, m: usize, o: usize) {
        let (Some(from_t), Some(to_t)) = (self.lib.track(cur), self.lib.track(next)) else { return };
        let (Ok(fa), Ok(ta)) = (self.analysis_of(cur), self.analysis_of(next)) else { return };
        let (plan, rev) = {
            let dj = self.dj.lock();
            dj.plans.get(&(cur, next)).cloned().unwrap_or_else(|| {
                let style = self.settings.lock().mixing.default_style;
                (automix::auto_plan(&from_t, &to_t, style), 0)
            })
        };
        let master = self.master_bpm(cur);
        let mut resolved = automix::resolve(&plan, &fa, &ta, master);
        // the DJ moved things (jumped ahead, called a mix off): not before this bar
        if let Some(min) = self.dj.lock().copilot.min_out_bar {
            let last = (fa.bars as f64 - resolved.length_bars).max(resolved.mix_out_bar);
            if resolved.mix_out_bar < min {
                resolved.mix_out_bar = min.min(last);
            }
        }
        let st = self.engine.status();
        self.harmonize(&st, &plan, &mut resolved, cur, &fa, &ta, m, o);
        let id = {
            let mut dj = self.dj.lock();
            dj.next_trans_id += 1;
            dj.next_trans_id
        };
        let compiled = automix::compile(id, &plan, &resolved, &ta, m, o);
        self.engine.send(Cmd::Arm(Box::new(compiled)));
        let info = ArmedInfo {
            id,
            from: cur,
            to: next,
            from_deck: m,
            to_deck: o,
            source: plan.source.clone(),
            notes: plan.notes.clone(),
            resolved: resolved.clone(),
            rev,
        };
        self.dj.lock().armed = Some(info);
        self.log(
            "dj",
            format!(
                "Next up: {} — {} over {} bars at bar {} ({})",
                self.track_name(next),
                resolved.style.name().replace('_', " "),
                resolved.length_bars,
                resolved.mix_out_bar + 1.0,
                if plan.source == "auto" { "auto plan" } else { "AI plan" }
            ),
        );
        for w in &resolved.warnings {
            self.log("system", format!("Plan adjusted: {w}"));
        }
    }

    fn maybe_refill(self: &Arc<Self>, st: &EngineStatus, starting: bool) {
        let (qlen, agent_running, last, brief, failures) = {
            let dj = self.dj.lock();
            (dj.queue.len(), dj.agent_running, dj.last_refill, dj.brief.clone(), dj.agent_failures)
        };
        if qlen >= 2 {
            return;
        }
        let md = &st.decks[st.master];
        let remaining = if md.rate > 0.0 { (md.duration - md.pos) / md.rate } else { 0.0 };
        let has_claude = self.claude.lock().is_some();

        let since = last.map(|t| t.elapsed()).unwrap_or(Duration::from_secs(9999));
        let auto_extend = self.settings.lock().ai.auto_extend;
        if has_claude && auto_extend && failures < 3 && !agent_running && since > Duration::from_secs(60) && (brief.is_some() || starting) {
            self.dj.lock().last_refill = Some(Instant::now());
            if !starting {
                agent::spawn_continuation(self.clone());
            }
            return;
        }
        // Safety net: never let the music stop. Fallback when there's no AI, or it's too slow.
        let urgent = qlen == 0 && md.playing && remaining < 75.0;
        let no_ai = (!has_claude || failures >= 3) && qlen == 0 && md.playing;
        if (urgent || no_ai) && since > Duration::from_secs(5) {
            self.dj.lock().last_refill = Some(Instant::now());
            if let Some(cur) = md.track_id.and_then(|id| self.lib.track(id)) {
                let exclude = self.dj.lock().history.clone();
                let all = self.lib.all();
                if let Some(next) = automix::pick_next(&cur, &all, brief.as_deref().unwrap_or(""), &exclude) {
                    self.dj.lock().queue.push_back(next);
                    self.log("system", format!("Autopilot picked {} (fallback, matches tempo + key)", self.track_name(next)));
                }
            }
        }
    }
}

fn fmt_beats(b: f64) -> String {
    let a = b.abs();
    let frac = [(0.75, "¾"), (0.5, "½"), (0.25, "¼"), (0.125, "⅛"), (1.0 / 16.0, "1/16"), (1.0 / 32.0, "1/32")];
    let body = frac.iter().find(|(v, _)| (a - v).abs() < 1e-9).map(|(_, s)| s.to_string()).unwrap_or_else(|| format!("{a}"));
    if b < 0.0 { format!("-{body}") } else { body }
}

fn brief_has_genre(b: &str) -> bool {
    ["house", "edm", "techno", "trance", "dnb", "drum", "jungle", "dubstep", "trap", "hip hop", "disco", "garage", "festival", "big room", "progressive", "electro", "pop", "afro", "reggaeton"].iter().any(|w| b.contains(w))
}

/// ~/Music/Waddle/Recordings/Waddle mix <date time>.<ext> (folder created).
fn recording_path(ext: &str) -> Result<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| anyhow!("no home folder"))?;
    let stamp = std::process::Command::new("date")
        .arg("+%Y-%m-%d %H.%M.%S")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)));
    let dir = home.join("Music").join("Waddle").join("Recordings");
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("Waddle mix {stamp}.{ext}")))
}

/// A typed genre as Audius names it ("dnb" → "Drum & Bass", "deep house" → "Deep House").
fn audius_genre(g: &str) -> String {
    let l = g.to_lowercase();
    match l.as_str() {
        "dnb" | "d&b" | "d & b" | "drum and bass" | "drum n bass" | "drum & bass" => "Drum & Bass".into(),
        "hip hop" | "hip-hop" | "rap" => "Hip-Hop/Rap".into(),
        "r&b" | "rnb" | "soul" => "R&B/Soul".into(),
        "edm" => "Electronic".into(),
        _ => l
            .split(' ')
            .filter(|w| !w.is_empty())
            .map(|w| {
                let mut c = w.chars();
                c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

#[cfg(test)]
mod audius_genre_tests {
    #[test]
    fn names() {
        assert_eq!(super::audius_genre("dnb"), "Drum & Bass");
        assert_eq!(super::audius_genre("deep house"), "Deep House");
        assert_eq!(super::audius_genre("House"), "House");
        assert_eq!(super::audius_genre(""), "");
    }
}
