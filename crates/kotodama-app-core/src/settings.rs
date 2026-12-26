//! Edit the file the user read, keeping even unrelated whitespace intact.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use kotodama_client::ClientSettings;
pub use kotodama_client::{Mouse, Overlay, Screen};
use kotodama_gateway::GatewaySettings;
use kotodama_proto::config_file;
use serde::Deserialize;
use tempfile::NamedTempFile;
use toml_edit::ImDocument;
pub use toml_edit::Value;
use url::{Host, Url};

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
    let remote = remote_model(&gateway.model)?;
    Ok((client, gateway, remote))
}

/// The editor and the start prompt must agree about where the stream goes.
pub fn remote_model(model: &str) -> Result<bool, Error> {
    if model == "mock" {
        return Ok(false);
    }
    let bad = || Error::Settings("gateway.model must be mock or a ws:// or wss:// URL");
    let rest = model
        .strip_prefix("ws://")
        .or_else(|| model.strip_prefix("wss://"))
        .ok_or_else(bad)?;
    if rest.starts_with('/') || rest.contains(['#', '\\']) || rest.contains(char::is_whitespace) {
        return Err(bad());
    }
    match Url::parse(model).map_err(|_| bad())?.host() {
        Some(Host::Domain(name)) => Ok(name.trim_end_matches('.') != "localhost"),
        Some(Host::Ipv4(ip)) => Ok(!ip.is_loopback()),
        Some(Host::Ipv6(ip)) => Ok(!ip.is_loopback()),
        None => Err(bad()),
    }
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

    /// Keys are dotted paths such as `client.look.glide`. Explicit defaults stay in the file.
    pub fn save(&mut self, edits: &[(&str, Value)]) -> Result<(), Error> {
        let mut text = self.file.text()?.to_owned();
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
                "hotkey" | "launch_at_login" | "show_input" | "show_in_capture" | "window_size"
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
