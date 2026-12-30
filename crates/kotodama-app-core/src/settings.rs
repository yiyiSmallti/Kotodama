//! Edit the file the user read, keeping even unrelated whitespace intact.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use kotodama_client::ClientSettings;
pub use kotodama_client::{Mouse, Overlay, Screen};
use kotodama_gateway::model::direct::Config as DirectConfig;
use kotodama_gateway::GatewaySettings;
use kotodama_proto::config_file;
use serde::Deserialize;
use tempfile::NamedTempFile;
use toml_edit::ImDocument;
pub use toml_edit::Value;
use url::{Host, Url};

pub const MAX_BUDGET_MINUTES: u32 = 1440;
pub const MAX_BUDGET_TOKENS: u64 = 1_000_000_000;

/// Always give the children an explicit path. Starting the app from another
/// working directory must not silently select a different safety policy.
pub fn config_path() -> io::Result<PathBuf> {
    config_file::user_config_dir()
        .map(|dir| dir.join(config_file::FILE_NAME))
        .ok_or_else(|| io::Error::other("no user config directory"))
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("file changed since it was read, reload before saving")]
    Conflict,
    #[error("invalid {section} at line {line}, column {column}")]
    Invalid {
        section: &'static str,
        line: usize,
        column: usize,
    },
    #[error("{0}")]
    Settings(&'static str),
}

// Both TOML parsers include the source line in their errors. It can contain credentials.
fn invalid(section: &'static str, text: &str, span: Option<std::ops::Range<usize>>) -> Error {
    let at = span.map_or(0, |s| s.start);
    let before = text.get(..at).unwrap_or(text);
    Error::Invalid {
        section,
        line: before.bytes().filter(|&b| b == b'\n').count() + 1,
        column: before.rsplit('\n').next().unwrap().chars().count() + 1,
    }
}

fn read(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

// canonicalize alone won't follow a link to a file yet to be created.
fn target(path: &Path) -> io::Result<PathBuf> {
    let mut path = path.to_owned();
    for _ in 0..40 {
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_symlink() => path = path.with_file_name(fs::read_link(&path)?),
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(path),
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("too many symbolic links"))
}

struct File {
    path: PathBuf,
    original: Option<Vec<u8>>,
}

impl File {
    fn load(path: &Path) -> Result<Self, Error> {
        Ok(Self {
            path: path.to_owned(),
            original: read(path)?,
        })
    }

    fn text(&self) -> Result<&str, Error> {
        let bytes = self.original.as_deref().unwrap_or_default();
        std::str::from_utf8(bytes).map_err(|e| {
            let valid = std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap();
            invalid("UTF-8", valid, Some(valid.len()..valid.len()))
        })
    }

    fn check(&self) -> Result<(), Error> {
        if read(&self.path)? != self.original {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    fn save(&mut self, text: String) -> Result<(), Error> {
        let path = target(&self.path)?;
        let dir = path.parent().ok_or(Error::Settings("missing file name"))?;
        fs::create_dir_all(dir)?;
        let mut tmp = NamedTempFile::new_in(dir)?;
        tmp.write_all(text.as_bytes())?;
        match fs::metadata(&path) {
            Ok(meta) => tmp.as_file().set_permissions(meta.permissions())?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        tmp.as_file().sync_all()?;
        self.check()?;
        if self.original.is_some() {
            tmp.persist(path).map_err(|e| e.error)?;
        } else {
            tmp.persist_noclobber(path)
                .map_err(|e| match e.error.kind() {
                    io::ErrorKind::AlreadyExists => Error::Conflict,
                    _ => Error::Io(e.error),
                })?;
        }
        self.original = Some(text.into_bytes());
        Ok(())
    }
}

// Use toml_edit's source spans rather than reprinting the document: that
// would normalize CRLF, a missing final newline and interleaved dotted keys.
fn set(text: &mut String, key: &str, value: &Value) -> Result<(), Error> {
    let bad = Error::Settings("expected a settings key");
    if key
        .split('.')
        .any(|k| k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    {
        return Err(bad);
    }
    let doc = ImDocument::parse(text.as_str()).map_err(|e| invalid("TOML", text, e.span()))?;
    let mut parent = doc.as_item();
    let mut rest = key;
    while let Some((name, suffix)) = rest.split_once('.') {
        let Some(next) = parent.get(name) else { break };
        if next.span().is_some() {
            parent = next;
            rest = suffix;
        } else {
            break;
        }
    }
    if let Some(old) = key.split('.').try_fold(doc.as_item(), |p, k| p.get(k)) {
        let range = old.as_value().and_then(Value::span).ok_or(bad)?;
        text.replace_range(range, &value.to_string());
        return Ok(());
    }
    let end = parent.span().ok_or(bad)?.end;
    if let Some(table) = parent.as_inline_table() {
        let comma = if table.is_empty() { "" } else { ", " };
        text.insert_str(end - 1, &format!("{comma}{rest} = {value}"));
    } else if parent.is_table() {
        let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let pos = if end == 0 {
            0
        } else {
            text[end..].find('\n').map_or(text.len(), |i| end + i + 1)
        };
        let prefix = if pos > 0 && !text[..pos].ends_with('\n') {
            nl
        } else {
            ""
        };
        text.insert_str(pos, &format!("{prefix}{rest} = {value}{nl}"));
    } else {
        return Err(Error::Settings("expected a table"));
    }
    Ok(())
}

// A missing monitor follows the primary display. Zero is a real device
// index, not a sentinel. As in set(), leave unrelated TOML byte-for-byte.
fn remove_monitor(text: &mut String) -> Result<(), Error> {
    let doc = ImDocument::parse(text.as_str()).map_err(|e| invalid("TOML", text, e.span()))?;
    let bad = || Error::Settings("cannot locate client.monitor");
    let client = doc.get("client").ok_or_else(bad)?;
    let mut end = client
        .get("monitor")
        .and_then(|v| v.span())
        .ok_or_else(bad)?
        .end;
    let mut start = if let Some(table) = client.as_inline_table() {
        let key = table
            .key("monitor")
            .and_then(|k| k.span())
            .ok_or_else(bad)?;
        // Inline tables have commas between entries. Remove just one.
        if text[end..].trim_start().starts_with(',') {
            end += text[end..].find(',').unwrap() + 1;
            key.start
        } else {
            let before = text[..key.start].trim_end();
            before.strip_suffix(',').map_or(key.start, str::len)
        }
    } else {
        // Covers both [client] and a top-level dotted client.monitor.
        text[..end].rfind('\n').map_or(0, |i| i + 1)
    };
    if client.is_table() {
        let rest = text[end..].trim_start_matches([' ', '\t']);
        if rest.starts_with('#') {
            // Retain a trailing comment on its own line.
            start += text[start..].len() - text[start..].trim_start_matches([' ', '\t']).len();
            end = text.len() - rest.len();
        } else if let Some(rest) = rest
            .strip_prefix("\r\n")
            .or_else(|| rest.strip_prefix('\n'))
        {
            end = text.len() - rest.len();
        }
    }
    text.replace_range(start..end, "");
    Ok(())
}

pub struct Settings {
    file: File,
    client: ClientSettings,
    gateway: GatewaySettings,
    remote: bool,
}

fn parse(text: &str, path: &Path) -> Result<(ClientSettings, GatewaySettings, bool), Error> {
    let error = |section, e: Option<&toml::de::Error>| {
        invalid(section, text, e.and_then(toml::de::Error::span))
    };
    let client =
        ClientSettings::from_toml(text).map_err(|e| error("client settings", e.downcast_ref()))?;
    let gateway = GatewaySettings::from_toml(text)
        .map_err(|e| error("gateway settings", e.downcast_ref()))?;
    let mut resolved = gateway.clone();
    resolved.policy_file = gateway
        .policy_file
        .as_ref()
        .map(|p| config_file::resolve(Some(path), p));
    resolved
        .safety_policy()
        .map_err(|_| Error::Settings("invalid gateway safety policy or policy_file"))?;
    if gateway.budget_minutes > MAX_BUDGET_MINUTES {
        return Err(Error::Settings("会话时长预算应在 0 到 1440 分钟之间"));
    }
    if gateway.budget_tokens > MAX_BUDGET_TOKENS {
        return Err(Error::Settings("会话 Token 预算应在 0 到 10 亿之间"));
    }
    if !DirectConfig::valid_speech_language(&gateway.speech_language) {
        return Err(Error::Settings(
            "请在直连听写设置中选择支持的语言或关闭听写",
        ));
    }
    if gateway.model == "direct" && !valid_api_model(&gateway.api_model) {
        return Err(Error::Settings(
            "请填写直连模型名称，去掉首尾空格和换行，最多 512 字节",
        ));
    }
    let remote = remote_model_with_base(&gateway.model, &gateway.api_base)?;
    Ok((client, gateway, remote))
}

/// The wizard's local preset and field validators use the gateway's defaults.
pub fn direct_defaults() -> (&'static str, &'static str) {
    static DEFAULTS: LazyLock<(String, String)> = LazyLock::new(|| {
        let gateway = GatewaySettings::default();
        (gateway.api_base, gateway.api_model)
    });
    (&DEFAULTS.0, &DEFAULTS.1)
}

/// For a bare model setting, "direct" uses the gateway's default local service.
/// Use `remote_model_with_base` for a draft, or `Settings::remote_model` for a file.
pub fn remote_model(model: &str) -> Result<bool, Error> {
    remote_model_with_base(model, direct_defaults().0)
}

/// Check one field at a time so an incomplete address doesn't mask a bad name.
pub fn valid_api_model(name: &str) -> bool {
    DirectConfig {
        base: direct_defaults().0.into(),
        model: name.into(),
        speech_language: "auto".into(),
    }
    .validate()
    .is_ok()
}

/// Validate the actual destination, without printing a potentially private URL.
pub fn remote_model_with_base(model: &str, api_base: &str) -> Result<bool, Error> {
    if matches!(model, "mock" | "local") {
        return Ok(false);
    }
    let (address, reason) = if model == "direct" {
        let reason = "直连地址需使用 HTTPS 或本机 HTTP，请勿包含凭据、查询参数或片段";
        DirectConfig {
            base: api_base.into(),
            model: direct_defaults().1.into(),
            speech_language: "auto".into(),
        }
        .validate()
        .map_err(|_| Error::Settings(reason))?;
        (api_base, reason)
    } else {
        let reason = "请填写完整的 ws:// 或 wss:// 模型地址";
        let rest = model
            .strip_prefix("ws://")
            .or_else(|| model.strip_prefix("wss://"))
            .ok_or(Error::Settings(reason))?;
        if rest.starts_with('/')
            || rest.contains(['#', '\\'])
            || rest.contains(char::is_whitespace)
            || rest.contains(char::is_control)
        {
            return Err(Error::Settings(reason));
        }
        (model, reason)
    };
    let bad = || Error::Settings(reason);
    let url = Url::parse(address).map_err(|_| bad())?;
    Ok(match url.host().ok_or_else(bad)? {
        Host::Domain(name) => !matches!(name, "localhost" | "localhost."),
        Host::Ipv4(ip) => !ip.is_loopback(),
        Host::Ipv6(ip) => !ip.is_loopback(),
    })
}

impl Settings {
    pub fn load(path: &Path) -> Result<Self, Error> {
        let file = File::load(path)?;
        let (client, gateway, remote) = parse(file.text()?, path)?;
        Ok(Self {
            file,
            client,
            gateway,
            remote,
        })
    }

    pub fn client(&self) -> &ClientSettings {
        &self.client
    }

    /// Check `unsafe_allow_all` here even though the app never offers to turn it on.
    pub fn gateway(&self) -> &GatewaySettings {
        &self.gateway
    }

    pub fn remote_model(&self) -> bool {
        self.remote
    }

    /// Address for the start prompt. Display only its origin, never the raw URL.
    pub fn model_endpoint(&self) -> &str {
        if self.gateway.model == "direct" {
            &self.gateway.api_base
        } else {
            &self.gateway.model
        }
    }

    /// Keys are dotted paths such as `client.look.glide`. Explicit defaults stay in the file.
    pub fn save(&mut self, edits: &[(&str, Value)]) -> Result<(), Error> {
        self.save_edits(edits, false)
    }

    /// Remove a fixed display index in the same atomic write as other edits.
    pub fn save_following_primary(&mut self, edits: &[(&str, Value)]) -> Result<(), Error> {
        self.save_edits(edits, true)
    }

    fn save_edits(&mut self, edits: &[(&str, Value)], follow_primary: bool) -> Result<(), Error> {
        let mut text = self.file.text()?.to_owned();
        if follow_primary && self.client.monitor.is_some() {
            remove_monitor(&mut text)?;
        }
        for (key, value) in edits {
            if !key.starts_with("client.") && !key.starts_with("gateway.") {
                return Err(Error::Settings("expected a client or gateway setting"));
            }
            set(&mut text, key, value)?;
        }
        let (client, gateway, remote) = parse(&text, &self.file.path)?;
        self.file.save(text)?;
        (self.client, self.gateway, self.remote) = (client, gateway, remote);
        Ok(())
    }

    /// Both helpers must read the reviewed settings, including the model and
    /// its endpoint. Keep relative policy and data paths relative to this file.
    pub(crate) fn pinned_copy(&self) -> Result<tempfile::TempPath, Error> {
        self.file.check()?;
        let dir = self
            .file
            .path
            .parent()
            .ok_or(Error::Settings("missing config directory"))?;
        let mut tmp = NamedTempFile::new_in(dir)?;
        tmp.write_all(self.file.text()?.as_bytes())?;
        Ok(tmp.into_temp_path())
    }

    pub(crate) fn for_session(path: &Path) -> Result<Self, Error> {
        let mut settings = Self::load(path)?;
        if settings.file.original.is_none() {
            settings.save(&[])?;
        }
        Ok(settings)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Preferences {
    pub hotkey: String,
    /// Global voice shortcut, independent of typing and off until configured.
    pub voice_hotkey: String,
    /// Window-local voice/typing toggle. An empty binding disables it.
    pub mic_hotkey: String,
    pub launch_at_login: bool,
    pub show_input: bool,
    /// Screenshots and remote desktops show the app's windows, too.
    pub show_in_capture: bool,
    pub window_size: Option<[u32; 2]>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            hotkey: if cfg!(target_os = "macos") {
                "Ctrl+Option+K"
            } else {
                "Ctrl+Alt+K"
            }
            .into(),
            voice_hotkey: String::new(),
            mic_hotkey: "mod+d".into(),
            launch_at_login: false,
            show_input: true,
            show_in_capture: false,
            window_size: None,
        }
    }
}

pub struct AppSettings {
    file: File,
    preferences: Preferences,
    error: Option<Error>,
}

fn preferences(text: &str) -> Result<Preferences, Error> {
    toml::from_str(text).map_err(|e| invalid("app.toml", text, e.span()))
}

impl AppSettings {
    /// Given the shared config path, load the adjacent app.toml.
    pub fn load(config: &Path) -> Result<Self, Error> {
        let file = File::load(&config.with_file_name("app.toml"))?;
        let (preferences, error) = match file.text().and_then(preferences) {
            Ok(p) => (p, None),
            Err(e) => (Preferences::default(), Some(e)),
        };
        Ok(Self {
            file,
            preferences,
            error,
        })
    }

    /// Check before writing a related file. Save checks again just before replacing.
    pub fn check(&self) -> Result<(), Error> {
        self.file.check()
    }

    pub fn preferences(&self) -> &Preferences {
        &self.preferences
    }

    pub fn error(&self) -> Option<&Error> {
        self.error.as_ref()
    }

    pub fn save(&mut self, edits: &[(&str, Value)]) -> Result<(), Error> {
        if self.error.is_some() {
            return Err(Error::Settings("repair app.toml and reload before saving"));
        }
        let mut text = self.file.text()?.to_owned();
        for (key, value) in edits {
            if !matches!(
                *key,
                "hotkey"
                    | "voice_hotkey"
                    | "mic_hotkey"
                    | "launch_at_login"
                    | "show_input"
                    | "show_in_capture"
                    | "window_size"
            ) {
                return Err(Error::Settings("unknown app preference"));
            }
            set(&mut text, key, value)?;
        }
        let preferences = preferences(&text)?;
        self.file.save(text)?;
        self.preferences = preferences;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kotodama_proto::{ActionSpeed, ModelSpeed};

    #[test]
    fn local_ocr_is_opt_in_and_never_uses_a_direct_address() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        let mut settings = Settings::load(&path).unwrap();
        assert_eq!(settings.gateway().model, "mock");
        assert!(!path.exists());
        assert!(!remote_model("local").unwrap());
        for base in ["", "https://example.test/v1", "http://remote.test"] {
            assert!(!remote_model_with_base("local", base).unwrap());
        }
        settings.save(&[("gateway.model", "local".into())]).unwrap();
        let local = Settings::load(&path).unwrap();
        assert!(!local.remote_model());
        assert_eq!(local.model_endpoint(), "local");
        assert!(matches!(
            local.gateway().backend().unwrap(),
            kotodama_gateway::BackendConfig::Local
        ));
        assert!(!fs::read_to_string(&path).unwrap().contains("api_"));
    }

    #[test]
    fn direct_disclosure_uses_the_configured_destination() {
        assert!(!remote_model("direct").unwrap());
        assert!(remote_model("wss://example.test/socket").unwrap());
        assert!(valid_api_model(&"a".repeat(512)));
        assert!(!valid_api_model(&"a".repeat(513)));
        assert!(!valid_api_model(" leading"));
        for (base, remote) in [
            ("http://127.0.0.1:11434/v1", false),
            ("http://127.1.2.3:8000", false),
            ("http://[::1]/v1", false),
            ("https://LOCALHOST/v1", false),
            ("https://localhost.example.test/v1", true),
            ("https://[2001:db8::1]:8443/v1", true),
        ] {
            assert_eq!(
                remote_model_with_base("direct", base).unwrap(),
                remote,
                "{base}"
            );
        }
        for base in [
            "",
            "http://example.test/v1",
            "http://localhost.example.test/v1",
            "http://192.168.1.10/v1",
            "https:///missing",
            "https://example.test:bad/v1",
            "https://example.test:0/v1",
            "https://%65xample.test/v1",
            "https://example.test/private key",
            "https://example.test/v1?key=private",
            "https://private@example.test/v1",
            "https://example.test/v1#private",
            "wss://example.test",
        ] {
            let error = remote_model_with_base("direct", base).unwrap_err();
            assert!(!error.to_string().contains("private"));
        }
    }

    #[test]
    fn collaboration_round_trip_and_atomic_validation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        fs::write(
            &path,
            "# keep\r\n[client]\r\nfps = 3.0\r\n[gateway]\r\nmodel = 'mock' # keep",
        )
        .unwrap();
        let mut settings = Settings::load(&path).unwrap();
        let instructions = "请用中文。\n保留 \"引号\" 和 \\ 路径。\n";
        let endpoint = "https://example.test:8443/private/v1";
        settings
            .save(&[
                ("gateway.model", "direct".into()),
                ("gateway.api_base", endpoint.into()),
                ("gateway.api_model", "vision:8b".into()),
                ("gateway.speech_language", "zh-CN".into()),
                ("gateway.teaching", true.into()),
                ("gateway.model_speed", "thorough".into()),
                ("gateway.budget_minutes", 1440.into()),
                ("gateway.budget_tokens", 1_000_000_000.into()),
                ("client.action_speed", "deliberate".into()),
                ("client.instructions", instructions.into()),
            ])
            .unwrap();
        let mut saved = Settings::load(&path).unwrap();
        assert_eq!(saved.model_endpoint(), endpoint);
        assert!(saved.remote_model() && saved.gateway().teaching);
        assert_eq!(saved.gateway().api_model, "vision:8b");
        assert_eq!(saved.gateway().speech_language, "zh-CN");
        assert_eq!(saved.gateway().budget_minutes, 1440);
        assert_eq!(saved.gateway().budget_tokens, MAX_BUDGET_TOKENS);
        assert_eq!(saved.gateway().model_speed, ModelSpeed::Thorough);
        assert_eq!(saved.client().action_speed, ActionSpeed::Deliberate);
        assert_eq!(saved.client().instructions.as_deref(), Some(instructions));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# keep\r\n[client]\r\nfps = 3.0\r\n"));
        assert!(text.contains(" # keep"));
        for (key, invalid_value) in [
            ("gateway.api_base", "http://private.example.test".into()),
            ("gateway.api_model", "   ".into()),
            ("gateway.speech_language", "unsupported".into()),
            ("gateway.api_model", "private\nname".into()),
            ("gateway.budget_minutes", 1441.into()),
            ("gateway.budget_minutes", (-1).into()),
            ("gateway.budget_tokens", 1_000_000_001.into()),
            ("gateway.budget_tokens", (-1).into()),
            ("gateway.model_speed", "private".into()),
            ("client.action_speed", "private".into()),
            ("gateway.api_key", "private".into()),
        ] {
            let error = saved
                .save(&[("gateway.teaching", false.into()), (key, invalid_value)])
                .unwrap_err();
            assert!(!error.to_string().contains("private"));
            assert!(saved.gateway().teaching);
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
        saved
            .save(&[
                ("gateway.model", "mock".into()),
                ("gateway.budget_minutes", 0.into()),
                ("gateway.budget_tokens", 0.into()),
            ])
            .unwrap();
        assert!(!saved.remote_model());
        assert_eq!(saved.gateway().budget_minutes, 0);
        assert_eq!(saved.gateway().budget_tokens, 0);
        assert_eq!(saved.gateway().api_base, endpoint);
    }
}
