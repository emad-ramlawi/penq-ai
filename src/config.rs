//! Settings stored in `~/.config/penq-ai/config.json`.
//!
//! Only `api_key` is required. It can also come from the `GEMINI_API_KEY`
//! environment variable, which wins over the file.

use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Gemini Live API models, fastest first (measured time to first audio:
/// 4-live / 3.1-flash / 3.8 ≈ 0.7–1 s, 2.5-native-audio ≈ 2–3.5 s).
/// With `model` empty ("Automatic"), the first one that works is used.
pub const LIVE_MODELS: &[&str] = &[
    "gemini-4-live",
    "gemini-3.1-flash-live-preview",
    "gemini-3.8-live",
    "gemini-2.5-flash-native-audio-preview-12-2025",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Gemini API key from https://aistudio.google.com/apikey
    pub api_key: String,
    /// Live API model id. Empty = Automatic (first working model in `LIVE_MODELS`).
    pub model: String,
    /// Prebuilt voice name. Empty = Gemini's default voice.
    pub voice: String,
    /// BCP-47 language code for the voice (e.g. "en-US", "ar-EG").
    /// Empty = let the model decide.
    pub language: String,
    /// Screen frames per second sent to Gemini (Live API accepts up to 1).
    pub screen_fps: f32,
    /// Longest side of screen frames sent to Gemini, in pixels.
    pub screen_max_side: u32,
    /// Let Gemini speak up on its own when something changes on screen.
    pub proactive_video: bool,
    /// Stop sending the microphone while Gemini is talking, so laptop
    /// speakers don't make it hear (and interrupt) itself.
    /// Set to false when using headphones so you can interrupt it.
    pub half_duplex: bool,
    /// Let Gemini use Google Search to look things up. Off by default: on
    /// free keys, search has its own quota and makes newer models refuse the call.
    pub google_search: bool,
    /// Extra text appended to the built-in instructions.
    pub extra_instructions: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            model: String::new(),
            voice: String::new(),
            language: String::new(),
            screen_fps: 1.0,
            screen_max_side: 1280,
            proactive_video: true,
            half_duplex: true,
            google_search: false,
            extra_instructions: String::new(),
        }
    }
}

pub fn config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("penq-ai")
}

fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

impl Config {
    pub fn load() -> Self {
        let mut cfg: Config = std::fs::read_to_string(config_path())
            .ok()
            .and_then(|s| match serde_json::from_str(&s) {
                Ok(c) => Some(c),
                Err(e) => {
                    log::warn!("config.json is invalid, using defaults: {e}");
                    None
                }
            })
            .unwrap_or_default();
        if let Ok(key) = std::env::var("GEMINI_API_KEY")
            && !key.trim().is_empty() {
                cfg.api_key = key;
            }
        cfg.api_key = cfg.api_key.trim().to_string();
        cfg.screen_fps = cfg.screen_fps.clamp(0.1, 1.0);
        cfg.screen_max_side = cfg.screen_max_side.clamp(320, 3840);
        cfg
    }

    pub fn save(&self) -> Result<()> {
        let dir = config_dir();
        std::fs::create_dir_all(&dir).context("creating config dir")?;
        let path = config_path();
        std::fs::write(&path, serde_json::to_string_pretty(self)?).context("writing config")?;
        // The file holds an API key: keep it private to the user.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}

/// Screen-share restore token, so the "share your screen" dialog only has to
/// be answered once.
pub fn load_restore_token() -> Option<String> {
    std::fs::read_to_string(config_dir().join("screencast_token"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn save_restore_token(token: &str) {
    let dir = config_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Err(e) = std::fs::write(dir.join("screencast_token"), token) {
        log::warn!("could not save screen-share token: {e}");
    }
}

pub fn clear_restore_token() {
    let _ = std::fs::remove_file(config_dir().join("screencast_token"));
}
