//! The `[gateway]` section of `kotodama.toml`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use kotodama_proto::config_file;
use serde::{Deserialize, Serialize};

use crate::{BackendConfig, MockConfig, SafetyPolicy, SessionConfig};

/// Everything the `kotodama-gateway` binary can be configured with.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GatewaySettings {
    /// Address desktop clients connect to.
    pub listen: String,
    /// `mock`, `local`, `direct`, or a realtime model's WebSocket address.
    pub model: String,
    pub api_base: String,
    pub api_model: String,
    /// Direct voice input. A named language requests local Mac recognition only.
    pub speech_language: String,
    pub teaching: bool,
    pub model_speed: kotodama_proto::ModelSpeed,
    pub budget_minutes: u32,
    pub budget_tokens: u64,
    pub budget_checkpoints: bool,
    /// Record sessions under this directory (relative to the config file).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<PathBuf>,
    pub barge_in: bool,
    pub vad_end_ms: u32,
    pub echo_guard_db: f32,
    pub echo_tail_ms: u64,
    pub mock_step_ms: u64,
    /// Allow every action (no confirmations, no blocks). Sandboxes only.
    pub unsafe_allow_all: bool,
    /// A separate safety policy file (relative to the config file)...
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_file: Option<PathBuf>,
    /// ...or the policy inline, as `[gateway.policy]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy: Option<SafetyPolicy>,
}

impl Default for GatewaySettings {
    fn default() -> Self {
        let s = SessionConfig::new(BackendConfig::Mock(MockConfig::default()));
        Self {
            listen: "127.0.0.1:7878".into(),
            model: "mock".into(),
            api_base: "http://127.0.0.1:11434/v1".into(),
            api_model: "qwen3-vl:8b".into(),
            speech_language: "auto".into(),
            teaching: false,
            model_speed: Default::default(),
            budget_minutes: 0,
            budget_tokens: 0,
            budget_checkpoints: false,
            record: None,
            barge_in: s.barge_in,
            vad_end_ms: s.vad.end_ms,
            echo_guard_db: s.echo_guard_db,
            echo_tail_ms: s.echo_tail_ms,
            mock_step_ms: MockConfig::default().step_delay.as_millis() as u64,
            unsafe_allow_all: false,
            policy_file: None,
            policy: None,
        }
    }
}

#[derive(Default, Deserialize)]
struct File {
    #[serde(default)]
    gateway: Option<GatewaySettings>,
}

impl GatewaySettings {
    /// Parses the `[gateway]` section of a `kotodama.toml` text (other sections are ignored).
    pub fn from_toml(text: &str) -> anyhow::Result<Self> {
        let f: File = toml::from_str(text)?;
        Ok(f.gateway.unwrap_or_default())
    }

    /// Loads the config file (see [`config_file::find`]); defaults when there is none.
    pub fn load(explicit: Option<&Path>) -> anyhow::Result<(Self, Option<PathBuf>)> {
        let Some(path) = config_file::find(explicit).map_err(anyhow::Error::msg)? else {
            return Ok((Self::default(), None));
        };
        let text = std::fs::read_to_string(&path)
            .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
        let mut s =
            Self::from_toml(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        s.record = s.record.map(|p| config_file::resolve(Some(&path), &p));
        s.policy_file = s.policy_file.map(|p| config_file::resolve(Some(&path), &p));
        Ok((s, Some(path)))
    }

    /// `[gateway]` as TOML, for `--print-config`.
    pub fn to_toml(&self) -> String {
        #[derive(Serialize)]
        struct Out<'a> {
            gateway: &'a GatewaySettings,
        }
        toml::to_string(&Out { gateway: self }).unwrap_or_default()
    }

    pub fn backend(&self) -> anyhow::Result<BackendConfig> {
        if self.model == "mock" {
            Ok(BackendConfig::Mock(MockConfig {
                step_delay: Duration::from_millis(self.mock_step_ms),
            }))
        } else if self.model == "local" {
            Ok(BackendConfig::Local)
        } else if self.model == "direct" {
            let direct = crate::model::direct::Config {
                base: self.api_base.clone(),
                model: self.api_model.clone(),
                speech_language: self.speech_language.clone(),
            };
            direct.validate()?;
            Ok(BackendConfig::Direct(direct))
        } else if self.model.starts_with("ws://") || self.model.starts_with("wss://") {
            Ok(BackendConfig::Ws {
                url: self.model.clone(),
            })
        } else {
            anyhow::bail!("model must be `mock`, `local`, `direct` or a ws:// / wss:// URL")
        }
    }

    pub fn safety_policy(&self) -> anyhow::Result<SafetyPolicy> {
        match (self.unsafe_allow_all, &self.policy_file, &self.policy) {
            (true, None, None) => Ok(SafetyPolicy::permissive()),
            (true, _, _) => anyhow::bail!("unsafe_allow_all cannot be combined with a policy"),
            (false, Some(_), Some(_)) => {
                anyhow::bail!("give either policy_file or [gateway.policy], not both")
            }
            (false, Some(p), None) => SafetyPolicy::from_toml_file(p)
                .map_err(|e| anyhow::anyhow!("policy {}: {e}", p.display())),
            (false, None, Some(p)) => Ok(p.clone()),
            (false, None, None) => Ok(SafetyPolicy::default()),
        }
    }

    pub fn session_config(&self) -> anyhow::Result<SessionConfig> {
        let mut cfg = SessionConfig::new(self.backend()?);
        cfg.policy = self.safety_policy()?;
        anyhow::ensure!(
            self.budget_minutes <= 1440,
            "budget_minutes must be in 0..=1440"
        );
        cfg.semantic_safety = !self.unsafe_allow_all;
        cfg.budget_seconds = u64::from(self.budget_minutes) * 60;
        anyhow::ensure!(
            self.budget_tokens <= 1_000_000_000,
            "budget_tokens must be in 0..=1000000000"
        );
        cfg.budget_tokens = self.budget_tokens;
        cfg.budget_checkpoints = self.budget_checkpoints;
        cfg.model_speed = self.model_speed;
        cfg.teaching = self.teaching;
        cfg.barge_in = self.barge_in;
        cfg.vad.end_ms = self.vad_end_ms;
        cfg.record_dir = self.record.clone();
        cfg.echo_guard_db = self.echo_guard_db;
        cfg.echo_tail_ms = self.echo_tail_ms;
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_policy_and_defaults() {
        let s = GatewaySettings::from_toml(
            "[client]\nfps = 3\n[gateway]\nmodel = \"ws://gpu:9000\"\n[gateway.policy]\nmax_text_len = 10\n",
        )
        .unwrap();
        assert!(matches!(s.backend().unwrap(), BackendConfig::Ws { .. }));
        let p = s.safety_policy().unwrap();
        assert_eq!(p.max_text_len, 10);
        assert_eq!(p.blocked_keys, SafetyPolicy::default().blocked_keys);
        assert_eq!(s.listen, GatewaySettings::default().listen);
    }

    #[test]
    fn bad_values_are_errors() {
        assert!(GatewaySettings::from_toml("[gateway]\nlisen = \"x\"\n").is_err());
        let s = GatewaySettings {
            model: "http://x".into(),
            ..Default::default()
        };
        assert!(s.backend().is_err());
        let s = GatewaySettings {
            unsafe_allow_all: true,
            policy: Some(SafetyPolicy::default()),
            ..Default::default()
        };
        assert!(s.safety_policy().is_err());
    }

    #[test]
    fn printed_config_parses_back() {
        let s = GatewaySettings {
            record: Some("sessions".into()),
            policy: Some(SafetyPolicy::default()),
            ..Default::default()
        };
        assert_eq!(GatewaySettings::from_toml(&s.to_toml()).unwrap(), s);
    }

    #[test]
    fn shipped_example_parses() {
        let text = include_str!("../../../config/kotodama.example.toml");
        let s = GatewaySettings::from_toml(text).unwrap();
        s.session_config().unwrap();
    }

    #[test]
    fn collaboration_preferences_reach_the_session() {
        let mut settings = GatewaySettings::from_toml(
            "[gateway]\nmodel='direct'\nmodel_speed='fast'\nbudget_minutes=30\nteaching=true",
        )
        .unwrap();
        let session = settings.session_config().unwrap();
        assert!(matches!(session.backend, BackendConfig::Direct(_)));
        assert!(session.teaching && session.semantic_safety);
        assert!(!session.budget_checkpoints);
        settings.budget_checkpoints = true;
        assert!(settings.session_config().unwrap().budget_checkpoints);
        assert_eq!(session.budget_seconds, 1800);
        assert_eq!(session.model_speed, kotodama_proto::ModelSpeed::Fast);
        settings.budget_tokens = 10000;
        assert_eq!(settings.session_config().unwrap().budget_tokens, 10000);
        settings.budget_tokens = 1_000_000_001;
        assert!(settings.session_config().is_err());
        settings.budget_tokens = 0;
        settings.budget_minutes = 1441;
        assert!(settings.session_config().is_err());
    }
}
