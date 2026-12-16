//! User preferences (Preferences window), persisted as JSON in the app data dir.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::automix::Style;
use crate::engine::AudioConfig;
use crate::midi::Binding;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct MixingSettings {
    /// Max tempo change (±%) the engine applies to beat-match an incoming track.
    pub sync_range_pct: f64,
    /// Range (±%) of a hardware/onscreen tempo slider.
    pub tempo_slider_pct: f64,
    /// Style used when the AI hasn't planned a transition.
    pub default_style: Style,
    /// Snap cue / hot cue points to the beat grid.
    pub quantize: bool,
    pub limiter: bool,
    /// Headphone mix: 0 = cue only, 1 = master only.
    pub cue_mix: f32,
    /// Separate vocals / music in the background for songs loaded on a deck, so the
    /// VOCALS / MUSIC toggles work instantly.
    pub auto_stems: bool,
    /// Prepare every song in the library in the background (vocals / music, then lyrics),
    /// newest imports first, so any song has a full song map when the AI DJ reaches it.
    pub prepare_library: bool,
}

impl Default for MixingSettings {
    fn default() -> Self {
        MixingSettings { sync_range_pct: 8.0, tempo_slider_pct: 8.0, default_style: Style::BassSwap, quantize: true, limiter: true, cue_mix: 0.5, auto_stems: true, prepare_library: true }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct ControllerSettings {
    pub enabled: bool,
    /// MIDI input port name; None = auto-detect a supported controller.
    pub port: Option<String>,
    /// "auto" (pick from the port name), "ddj-flx4" (also DDJ-400), "ddj-200", "prime-go" or "none"
    /// (learned mappings only).
    pub preset: String,
    /// Settings files written before "auto" existed have no value here (0): their "ddj-flx4"
    /// was the old default, not a choice, and is migrated to "auto" on load.
    #[serde(default)]
    pub preset_rev: u8,
    pub learned: Vec<Binding>,
    pub jog_sensitivity: f64,
    /// Route audio to the controller's sound card when it connects (like rekordbox).
    pub auto_audio: bool,
}

impl ControllerSettings {
    fn migrate(&mut self) {
        if self.preset_rev < 1 {
            if self.preset == "ddj-flx4" {
                self.preset = "auto".into();
            }
            self.preset_rev = 1;
        }
    }
}

impl Default for ControllerSettings {
    fn default() -> Self {
        ControllerSettings { enabled: true, port: None, preset: "auto".into(), preset_rev: 1, learned: vec![], jog_sensitivity: 1.0, auto_audio: true }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct LibrarySettings {
    /// Tempo range used by BPM detection (picks the right octave).
    pub bpm_min: f64,
    pub bpm_max: f64,
}

impl Default for LibrarySettings {
    fn default() -> Self {
        LibrarySettings { bpm_min: 78.0, bpm_max: 185.0 }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct AiSettings {
    /// Call the AI again automatically when the queue runs low.
    pub auto_extend: bool,
    /// Optional `--model` for Claude Code (e.g. "sonnet", "opus"). None = Claude Code's default.
    pub model: Option<String>,
    /// Act out every AI action on screen with the AI cursor (and wait for it).
    pub cursor: bool,
}

impl Default for AiSettings {
    fn default() -> Self {
        AiSettings { auto_extend: true, model: None, cursor: true }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Settings {
    pub audio: AudioConfig,
    pub mixing: MixingSettings,
    pub controller: ControllerSettings,
    pub library: LibrarySettings,
    pub ai: AiSettings,
}

pub fn path(data_dir: &Path) -> PathBuf {
    data_dir.join("settings.json")
}

impl Settings {
    pub fn load(data_dir: &Path) -> Settings {
        let mut s: Settings = std::fs::read_to_string(path(data_dir)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        s.controller.migrate();
        s
    }

    pub fn save(&self, data_dir: &Path) -> anyhow::Result<()> {
        let tmp = data_dir.join("settings.json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(tmp, path(data_dir))?;
        Ok(())
    }

    /// Push the values that live outside this struct (statics used by analysis/automix).
    pub fn apply_globals(&self) {
        crate::automix::set_sync_range(self.mixing.sync_range_pct);
        crate::analysis::set_bpm_range(self.library.bpm_min, self.library.bpm_max);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_json(json: &str) -> Settings {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("waddle-settings-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(path(&dir), json).unwrap();
        let s = Settings::load(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        s
    }

    #[test]
    fn fresh_settings_auto_detect_the_preset() {
        let s = Settings::default();
        assert_eq!((s.controller.preset.as_str(), s.controller.preset_rev), ("auto", 1));
    }

    #[test]
    fn old_default_flx4_becomes_auto() {
        let s = load_json(r#"{"controller": {"preset": "ddj-flx4", "learned": []}}"#);
        assert_eq!((s.controller.preset.as_str(), s.controller.preset_rev), ("auto", 1));
        let s = load_json(r#"{"controller": {"preset": "none"}}"#);
        assert_eq!(s.controller.preset, "none");
    }

    #[test]
    fn manual_choice_survives_a_reload() {
        let s = load_json(r#"{"controller": {"preset": "ddj-flx4", "preset_rev": 1}}"#);
        assert_eq!(s.controller.preset, "ddj-flx4");
        let s = load_json(r#"{"controller": {"preset": "ddj-200", "preset_rev": 1}}"#);
        assert_eq!(s.controller.preset, "ddj-200");
    }
}
