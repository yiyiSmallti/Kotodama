//! Input methods, as somebody needs them to write Chinese: they make words of the letters that
//! come from the keyboard. Ours come from there, too, and are to stay what they are.

use std::time::Duration;

use anyhow::{Context, Result};
use zbus::connection::Builder;
use zbus::{block_on, Connection, OwnedVariant, Variant};

/// The windows in which they show what there is to choose from.
pub const CLASSES: [&str; 2] = ["fcitx", "ibus-ui-gtk3"];

/// Those that we know. All versions of one share a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Fcitx,
    Ibus,
}

impl Kind {
    /// `name`: how it calls itself on the X server.
    pub fn of(name: &[u8]) -> Option<Self> {
        match name {
            b"@server=fcitx" => Some(Self::Fcitx),
            b"@server=ibus" => Some(Self::Ibus),
            _ => None,
        }
    }
}

/// The engine of IBus that leaves everything as it is. The others of this kind do so, too.
const PLAIN: &str = "xkb:us::eng";
const KEYBOARD: &str = "xkb:";

/// Nobody wants to wait for one that hangs.
const PATIENCE: Duration = Duration::from_secs(1);

/// An Fcitx, and how it wants to be spoken to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fcitx {
    name: String,
    path: &'static str,
    interface: &'static str,
    state: &'static str,
    /// Turns the input method of the window that has the keyboard off, and on.
    turn: [&'static str; 2],
}

/// What [`Fcitx::state`] says of one that is on.
const ON: i32 = 2;

/// What is off for now.
#[derive(Debug, PartialEq, Eq)]
enum Off {
    Fcitx(Fcitx),
    /// IBus always has an engine. This one was it.
    Ibus(String),
}

/// The lines to those that run. A desktop may come with one of them, and the user may prefer
/// another.
#[derive(Default)]
pub struct Methods {
    session: Option<Connection>,
    ibus: Option<Connection>,
    off: Vec<Off>,
}

impl Methods {
    /// Turns off what is on in the window that has the keyboard. `display`: the number of the X
    /// server.
    pub fn turn_off(&mut self, all: &[Kind], display: &str) {
        if self.are_off() {
            return;
        }
        for kind in all {
            let r = match kind {
                Kind::Fcitx => block_on(self.turn_off_fcitx(display)),
                Kind::Ibus => block_on(self.turn_off_ibus()),
            };
            match r {
                Ok(off) => self.off.extend(off),
                Err(e) => self.lost("turning the input method off", &e),
            }
        }
    }

    /// Whether they know which window has the keyboard. GTK programs tell Fcitx only when a key
    /// comes. Until then it speaks of the window that had it before.
    pub fn see(&mut self, all: &[Kind]) -> bool {
        !all.contains(&Kind::Fcitx) || self.are_off() || !self.focus(&[Kind::Fcitx]).is_empty()
    }

    /// The window that has the keyboard, as they see it, in words of their own.
    pub fn focus(&mut self, all: &[Kind]) -> String {
        let mut out = String::new();
        for kind in all {
            let r = match kind {
                Kind::Fcitx => block_on(async {
                    let bus = session(&mut self.session).await?;
                    let f = Fcitx::new();
                    match runs(bus, &f.name).await? {
                        true => f.focus(bus).await,
                        false => Ok(String::new()),
                    }
                }),
                Kind::Ibus => block_on(async {
                    let bus = ibus(&mut self.ibus).await?;
                    Ok(format!("{:?}", property(bus, "CurrentInputContext").await?))
                }),
            };
            match r {
                Ok(focus) => out += &focus,
                Err(e) => tracing::debug!("which window has the keyboard: {e:#}"),
            }
        }
        out
    }

    pub fn are_off(&self) -> bool {
        !self.off.is_empty()
    }

    pub fn turn_on(&mut self) {
        for off in std::mem::take(&mut self.off) {
            let r = match off {
                Off::Fcitx(f) => block_on(async {
                    let bus = session(&mut self.session).await?;
                    f.turn(bus, true).await
                }),
                Off::Ibus(engine) => block_on(async {
                    let bus = ibus(&mut self.ibus).await?;
                    set_engine(bus, &engine).await
                }),
            };
            if let Err(e) = r {
                self.lost("turning the input method on again", &e);
            }
        }
    }

    /// It may have been started anew. Next time we look for it again.
    fn lost(&mut self, what: &str, e: &anyhow::Error) {
        tracing::warn!("{what}: {e:#}");
        (self.session, self.ibus) = (None, None);
    }

    async fn turn_off_fcitx(&mut self, display: &str) -> Result<Option<Off>> {
        let bus = session(&mut self.session).await?;
        for f in [Fcitx::new(), Fcitx::old(display)] {
            // To ask a program that does not run would start it.
            if !runs(bus, &f.name).await? {
                continue;
            }
            let mut was_on = false;
            // The window may have told it only now that it has the keyboard. Where each has a
            // state of its own, that brings another one.
            for _ in 0..3 {
                if f.state(bus).await? != ON {
                    break;
                }
                was_on = true;
                f.turn(bus, false).await?;
            }
            return Ok(was_on.then_some(Off::Fcitx(f)));
        }
        Ok(None)
    }

    async fn turn_off_ibus(&mut self) -> Result<Option<Off>> {
        let bus = ibus(&mut self.ibus).await?;
        let now = engine(bus).await?;
        if now.starts_with(KEYBOARD) {
            return Ok(None);
        }
        set_engine(bus, PLAIN).await?;
        Ok(Some(Off::Ibus(now)))
    }
}

async fn session(bus: &mut Option<Connection>) -> Result<&Connection> {
    connect(bus, Builder::session()).await
}

async fn ibus(bus: &mut Option<Connection>) -> Result<&Connection> {
    connect(bus, Builder::ibus()).await
}

async fn connect<'a>(bus: &'a mut Option<Connection>, how: Builder<'_>) -> Result<&'a Connection> {
    if bus.as_ref().is_none_or(|b| b.is_closed()) {
        let new = how.method_timeout(PATIENCE).build().await;
        *bus = Some(new.context("connecting to it")?);
    }
    bus.as_ref().context("no connection")
}

async fn runs(bus: &Connection, name: &str) -> Result<bool> {
    const BUS: &str = "org.freedesktop.DBus";
    let path = "/org/freedesktop/DBus";
    let r = bus.call_method(Some(BUS), path, Some(BUS), "NameHasOwner", &name);
    Ok(r.await?.body().deserialize()?)
}

impl Fcitx {
    fn new() -> Self {
        Self {
            name: "org.fcitx.Fcitx5".into(),
            path: "/controller",
            interface: "org.fcitx.Fcitx.Controller1",
            state: "State",
            turn: ["Deactivate", "Activate"],
        }
    }

    /// Version 4 is still around, as some input methods were never made for another.
    fn old(display: &str) -> Self {
        Self {
            name: format!("org.fcitx.Fcitx-{display}"),
            path: "/inputmethod",
            interface: "org.fcitx.Fcitx.InputMethod",
            state: "GetCurrentState",
            turn: ["InactivateIM", "ActivateIM"],
        }
    }

    async fn call(&self, bus: &Connection, what: &str) -> Result<zbus::Message> {
        let (name, path) = (Some(self.name.as_str()), self.path);
        let r = bus.call_method(name, path, Some(self.interface), what, &());
        r.await.with_context(|| format!("{what} of {}", self.name))
    }

    async fn state(&self, bus: &Connection) -> Result<i32> {
        Ok(self.call(bus, self.state).await?.body().deserialize()?)
    }

    /// What it knows of each window is on a line.
    async fn focus(&self, bus: &Connection) -> Result<String> {
        let all: String = self.call(bus, "DebugInfo").await?.body().deserialize()?;
        Ok(all.lines().filter(|l| l.contains("focus:1")).collect())
    }

    async fn turn(&self, bus: &Connection, on: bool) -> Result<()> {
        self.call(bus, self.turn[usize::from(on)]).await.map(|_| ())
    }
}

const NAME: &str = "org.freedesktop.IBus";
const PATH: &str = "/org/freedesktop/IBus";

async fn property(bus: &Connection, name: &str) -> Result<OwnedVariant> {
    let (get, which) = (Some("org.freedesktop.DBus.Properties"), (NAME, name));
    let r = bus.call_method(Some(NAME), PATH, get, "Get", &which);
    Ok(r.await?.body().deserialize()?)
}

async fn engine(bus: &Connection) -> Result<String> {
    let all = property(bus, "GlobalEngine").await?;
    name_of(&all).context("IBus does not say which engine it has")
}

async fn set_engine(bus: &Connection, name: &str) -> Result<()> {
    let r = bus.call_method(Some(NAME), PATH, Some(NAME), "SetGlobalEngine", &name);
    r.await
        .map(|_| ())
        .with_context(|| format!("engine {name}"))
}

/// Everything about an engine is in one structure. First comes what it is, then something that is
/// always empty, then its name.
fn name_of(mut all: &Variant<'_>) -> Option<String> {
    while let Variant::Variant(inner) = all {
        all = inner;
    }
    let Variant::Structure(all) = all else {
        return None;
    };
    match all.fields().get(2)? {
        Variant::Str(name) => Some(name.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engines_have_names() {
        let none: std::collections::HashMap<&str, Variant<'_>> = Default::default();
        let one = (
            "IBusEngineDesc",
            none,
            "libpinyin",
            "Intelligent Pinyin",
            99u32,
        );
        let one = Variant::from(zbus::Structure::from(one));
        assert_eq!(name_of(&one).as_deref(), Some("libpinyin"));
        let wrapped = Variant::Variant(Box::new(one));
        assert_eq!(name_of(&wrapped).as_deref(), Some("libpinyin"));
        assert_eq!(name_of(&Variant::from("libpinyin")), None);
    }

    #[test]
    fn others_are_left_alone() {
        assert_eq!(Kind::of(b"@server=xim"), None);
        assert_eq!(Kind::of(b"@server=ibus"), Some(Kind::Ibus));
        let mut m = Methods::default();
        m.turn_off(&[], "0");
        assert!(!m.are_off() && m.see(&[]));
        m.turn_on();
    }
}
