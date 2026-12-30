//! The `[client]` section of `kotodama.toml`.

use std::path::{Path, PathBuf};

use kotodama_proto::config_file;
use serde::{Deserialize, Serialize};

use crate::client::ClientConfig;
use crate::takeover::TakeoverConfig;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(clap::ValueEnum)]
pub enum Screen {
    /// Moving test pattern (no display needed).
    #[default]
    Synthetic,
    /// The real display (needs a build with the `native` feature).
    Native,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(clap::ValueEnum)]
pub enum Mouse {
    /// The model has a pointer of its own, and you go on using yours.
    #[default]
    Virtual,
    /// The model moves your pointer; you stop it by moving the mouse yourself.
    Real,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(clap::ValueEnum)]
pub enum Overlay {
    /// On the real display, if the desktop is up to it.
    #[default]
    Auto,
    On,
    Off,
}

/// How the overlay looks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Look {
    /// How strong the light round the screen is: 1 as designed, 0 not at all.
    pub border: f32,
    /// The pointer glides to its target, for you to follow, instead of jumping there.
    pub glide: bool,
    /// As little motion as possible. Also on if the system is set that way.
    pub reduce_motion: bool,
}

impl Default for Look {
    fn default() -> Self {
        Self {
            border: 1.0,
            glide: true,
            reduce_motion: false,
        }
    }
}

/// Everything the `kotodama` binary can be configured with.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClientSettings {
    pub gateway: String,
    pub screen: Screen,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor: Option<usize>,
    /// Actually click and press keys (otherwise actions are only logged).
    pub live: bool,
    pub mouse: Mouse,
    pub action_speed: kotodama_proto::ActionSpeed,
    pub overlay: Overlay,
    pub mic: bool,
    /// Play the model's voice, if this build can.
    pub speaker: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_file: Option<PathBuf>,
    pub max_edge: u32,
    pub fps: f32,
    pub idle_fps: f32,
    pub jpeg_quality: u8,
    pub stale_threshold: f32,
    pub crop_max_edge: u32,
    pub crop_jpeg_quality: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// Esc (and grabbing the mouse, if the model uses yours) stops the model at once.
    pub kill_switch: bool,
    pub look: Look,
    pub takeover: TakeoverConfig,
}

impl Default for ClientSettings {
    fn default() -> Self {
        let c = ClientConfig::default();
        Self {
            gateway: c.gateway_url,
            screen: Screen::Synthetic,
            monitor: None,
            live: false,
            mouse: Mouse::Virtual,
            action_speed: Default::default(),
            overlay: Overlay::Auto,
            mic: false,
            speaker: true,
            audio_file: None,
            max_edge: c.max_edge,
            fps: c.max_fps,
            idle_fps: c.idle_fps,
            jpeg_quality: c.jpeg_quality,
            stale_threshold: c.stale_change_fraction,
            crop_max_edge: c.crop_max_edge,
            crop_jpeg_quality: c.crop_jpeg_quality,
            instructions: None,
            kill_switch: true,
            look: Look::default(),
            takeover: c.takeover,
        }
    }
}

#[derive(Default, Deserialize)]
struct File {
    #[serde(default)]
    client: Option<ClientSettings>,
}

impl ClientSettings {
    /// Parses the `[client]` section of a `kotodama.toml` text (other sections are ignored).
    pub fn from_toml(text: &str) -> anyhow::Result<Self> {
        let f: File = toml::from_str(text)?;
        let mut client = f.client.unwrap_or_default();
        // Older settings windows saved only fields that changed. A 4 or 8 fps
        // preset could therefore omit its 1 fps idle rate. Keep explicit
        // overrides (including 2) and the original TOML error spans above.
        if matches!(client.fps, 4.0 | 8.0) && client.idle_fps == 2.0 {
            let table: toml::Table = toml::from_str(text)?;
            if table
                .get("client")
                .and_then(|c| c.get("idle_fps"))
                .is_none()
            {
                client.idle_fps = 1.0;
            }
        }
        Ok(client)
    }

    /// Loads the config file (see [`config_file::find`]); defaults when there is none.
    /// Returns the file used, if any. Relative paths resolve against the file's directory.
    pub fn load(explicit: Option<&Path>) -> anyhow::Result<(Self, Option<PathBuf>)> {
        let Some(path) = config_file::find(explicit).map_err(anyhow::Error::msg)? else {
            return Ok((Self::default(), None));
        };
        let text = std::fs::read_to_string(&path)
            .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
        let mut s =
            Self::from_toml(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        s.audio_file = s.audio_file.map(|p| config_file::resolve(Some(&path), &p));
        Ok((s, Some(path)))
    }

    /// `[client]` as TOML, for `--print-config`.
    pub fn to_toml(&self) -> String {
        #[derive(Serialize)]
        struct Out<'a> {
            client: &'a ClientSettings,
        }
        toml::to_string(&Out { client: self }).unwrap_or_default()
    }

    pub fn client_config(&self) -> ClientConfig {
        ClientConfig {
            inspect_focus: cfg!(all(feature = "native", target_os = "macos"))
                && self.live
                && self.screen == Screen::Native,
            gateway_url: self.gateway.clone(),
            action_speed: self.action_speed,
            max_edge: self.max_edge,
            max_pixels: (self.max_edge as u64) * (self.max_edge as u64) * 10 / 16,
            max_fps: self.fps,
            idle_fps: self.idle_fps,
            jpeg_quality: self.jpeg_quality,
            stale_change_fraction: self.stale_threshold,
            crop_max_edge: self.crop_max_edge,
            crop_jpeg_quality: self.crop_jpeg_quality,
            kill_switch: self.kill_switch,
            takeover: self.takeover.clone(),
            instructions: self.instructions.clone(),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_observation_requires_native_live_input_and_screen() {
        for live in [false, true] {
            for screen in [Screen::Synthetic, Screen::Native] {
                let cfg = ClientSettings {
                    live,
                    screen,
                    ..Default::default()
                }
                .client_config();
                assert_eq!(
                    cfg.inspect_focus,
                    cfg!(all(target_os = "macos", feature = "native"))
                        && live
                        && screen == Screen::Native
                );
            }
        }
    }

    #[test]
    fn missing_fields_keep_defaults_and_other_sections_are_ignored() {
        let s = ClientSettings::from_toml(
            "[gateway]\nlisten = \"0.0.0.0:1\"\n[client]\nscreen = \"native\"\nfps = 15\n[client.takeover]\nhold_ms = 900\n",
        )
        .unwrap();
        assert_eq!(s.screen, Screen::Native);
        assert_eq!(s.fps, 15.0);
        assert_eq!(s.takeover.hold_ms, 900);
        assert_eq!(s.takeover.grace_ms, TakeoverConfig::default().grace_ms);
        assert_eq!(s.gateway, ClientSettings::default().gateway);
        assert_eq!(
            ClientSettings::from_toml("").unwrap(),
            ClientSettings::default()
        );
    }

    #[test]
    fn typos_are_errors() {
        assert!(ClientSettings::from_toml("[client]\nfsp = 3\n").is_err());
    }

    #[test]
    fn printed_config_parses_back() {
        let s = ClientSettings {
            instructions: Some("be careful".into()),
            ..Default::default()
        };
        assert_eq!(ClientSettings::from_toml(&s.to_toml()).unwrap(), s);
    }

    #[test]
    fn legacy_frame_presets_keep_implicit_idle_rate_and_respect_overrides() {
        for (text, rates) in [
            ("[client]\nfps = 4", (4., 1.)),
            ("client.fps = 8.0 # idle_fps is omitted", (8., 1.)),
            ("[client]\nfps = 8\nidle_fps = 2", (8., 2.)),
            ("client = { fps = 4, idle_fps = 0.5 }", (4., 0.5)),
            ("[client]\nfps = 60\nidle_fps = 1", (60., 1.)),
        ] {
            let s = ClientSettings::from_toml(text).unwrap();
            assert_eq!((s.fps, s.idle_fps), rates);
            assert_eq!(ClientSettings::from_toml(&s.to_toml()).unwrap(), s);
        }
    }

    #[test]
    fn shipped_example_and_missing_settings_use_the_same_frame_rates() {
        let text = include_str!("../../../config/kotodama.example.toml");
        for config in [text, "", "[client]\nmax_edge = 960"] {
            let s = ClientSettings::from_toml(config).unwrap();
            let c = s.client_config();
            assert_eq!((c.max_fps, c.idle_fps), (24., 2.));
        }
    }
}
