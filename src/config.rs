//! Config file: %APPDATA%\fastrecord\config.toml (created with defaults on first run).

use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Seconds of history kept in RAM.
    pub buffer_seconds: u32,
    /// Folder clips are written to.
    pub save_dir: PathBuf,
    /// Filename prefix, e.g. "clip" -> clip_2026-12-09_21-04-11.mp4
    pub file_prefix: String,
    /// Start the replay buffer as soon as the app starts.
    pub start_enabled: bool,
    /// Play a sound when a clip is saved.
    pub save_sound: bool,
    /// Show a Windows notification when a clip saves (or fails to).
    pub notify: bool,
    pub video: VideoSettings,
    pub audio: AudioSettings,
    pub hotkeys: Vec<HotkeyBinding>,
    pub api: ApiSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoSettings {
    /// What to record.
    /// * `auto`: the monitor, but when a game is in the foreground switch to that game's window
    ///   (and stay on it through alt-tabs until the game closes).
    /// * `monitor`: always the monitor.
    /// * `window`: always the window matching `window` (falls back to the monitor while it's not open).
    pub capture: CaptureMode,
    /// For `capture = "window"`: exe name ("cs2.exe") or part of the window title.
    pub window: String,
    /// Extra exe names to always treat as games (for `auto`).
    pub games: Vec<String>,
    /// Exe names to never treat as games (for `auto`).
    pub ignore: Vec<String>,
    /// `auto` (hardware, fall back to software), `hardware`, or `software`.
    pub encoder: EncoderChoice,
    /// 0 = primary monitor, 1.. = other monitors in enumeration order.
    pub monitor: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Seconds between keyframes. Smaller = more precise clip start, slightly bigger files.
    pub keyframe_interval_s: u32,
    pub capture_cursor: bool,
    /// Optional downscale, e.g. 1920 (keeps aspect). 0 = native resolution.
    pub max_width: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    Auto,
    Monitor,
    Window,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EncoderChoice {
    Auto,
    Hardware,
    Software,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioSettings {
    /// Capture what you hear (default output device, WASAPI loopback).
    pub system_audio: bool,
    pub bitrate_kbps: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotkeyBinding {
    /// e.g. "Alt+F9", "Ctrl+Shift+S", "F13"
    pub keys: String,
    pub action: Action,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    /// Save the last `seconds` (None = whole buffer).
    Save { seconds: Option<u32> },
    /// Toggle the replay buffer on/off.
    Toggle,
    Start,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApiSettings {
    pub enabled: bool,
    /// "0.0.0.0" = reachable from other devices on the LAN, "127.0.0.1" = this PC only.
    pub bind: String,
    pub port: u16,
    /// Required on every request (header `Authorization: Bearer <token>` or `?token=<token>`).
    /// Empty = no auth (only sensible with bind = 127.0.0.1). Generated on first run.
    pub token: String,
}

impl Default for Config {
    fn default() -> Self {
        let save_dir = dirs::video_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("fastrecord");
        Self {
            buffer_seconds: 120,
            save_dir,
            file_prefix: "clip".into(),
            start_enabled: true,
            save_sound: true,
            notify: true,
            video: VideoSettings::default(),
            audio: AudioSettings::default(),
            hotkeys: vec![
                // Avoid Alt+F1..F12: NVIDIA App / GeForce overlay claims most of those.
                HotkeyBinding { keys: "Ctrl+Alt+S".into(), action: Action::Save { seconds: None } },
                HotkeyBinding { keys: "Ctrl+Alt+R".into(), action: Action::Toggle },
            ],
            api: ApiSettings::default(),
        }
    }
}

impl Default for VideoSettings {
    fn default() -> Self {
        Self {
            capture: CaptureMode::Auto,
            window: String::new(),
            games: Vec::new(),
            ignore: Vec::new(),
            encoder: EncoderChoice::Auto,
            monitor: 0,
            fps: 60, bitrate_kbps: 40_000, keyframe_interval_s: 1, capture_cursor: false, max_width: 0 }
    }
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self { system_audio: true, bitrate_kbps: 192 }
    }
}

impl Default for ApiSettings {
    fn default() -> Self {
        Self { enabled: true, bind: "0.0.0.0".into(), port: 7878, token: String::new() }
    }
}

/// A different data folder, for running a second copy (FASTRECORD_DIR).
pub fn custom_dir() -> Option<PathBuf> {
    std::env::var_os("FASTRECORD_DIR").filter(|d| !d.is_empty()).map(PathBuf::from)
}

pub fn config_dir() -> PathBuf {
    if let Some(d) = custom_dir() {
        return d;
    }
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("fastrecord")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn random_token() -> String {
    use rand::Rng;
    const CHARS: &[u8] = b"abcdefghijkmnpqrstuvwxyz23456789";
    let mut rng = rand::thread_rng();
    (0..16).map(|_| CHARS[rng.gen_range(0..CHARS.len())] as char).collect()
}

impl Config {
    /// Load the config, creating it with defaults (and a fresh API token) if missing.
    pub fn load_or_create() -> anyhow::Result<Self> {
        let path = config_path();
        if path.exists() {
            let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
            let mut cfg: Config = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
            if cfg.api.enabled && cfg.api.token.is_empty() && cfg.api.bind != "127.0.0.1" {
                cfg.api.token = random_token();
                cfg.save()?;
            }
            Ok(cfg)
        } else {
            let mut cfg = Config::default();
            cfg.api.token = random_token();
            cfg.save()?;
            Ok(cfg)
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        std::fs::create_dir_all(config_dir())?;
        std::fs::write(config_path(), toml::to_string_pretty(self)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_config_without_notify_loads() {
        let c: Config = toml::from_str("save_sound = false
buffer_seconds = 30
").unwrap();
        assert!(c.notify);
        assert!(!c.save_sound);
        assert_eq!(c.buffer_seconds, 30);
    }
}
