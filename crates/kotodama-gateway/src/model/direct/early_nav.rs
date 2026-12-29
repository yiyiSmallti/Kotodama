//! One optional Mac navigation proposal per utterance. The session owns
//! stability, opt-in, freshness and receipts. No transcript supplies a point.
pub(super) mod command;
mod target;
#[cfg(test)]
mod tests;

use kotodama_proto::{Action, MacApp, MouseButton, VideoFrame};
use std::sync::Arc;

#[derive(Debug, Eq, Clone, PartialEq)]
pub(crate) enum Nav {
    Launch(MacApp),
    NextTab,
    PreviousTab,
    Label(String),
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Follow {
    Done,
    Cancel,
    Read(String),
    Continue(String),
}

/// Each caption replaces the entire previous hypothesis.
pub(crate) fn prefix(text: &str) -> Option<Nav> {
    command::parse(text, true).map(|(nav, _)| nav)
}

/// A correction can consume the turn, never replay the first action.
pub(crate) fn reconcile(text: &str, nav: &Nav) -> Follow {
    match command::parse(text, false) {
        Some((first, follow)) if &first == nav => follow,
        _ => Follow::Cancel,
    }
}

fn fixed(nav: &Nav) -> Option<Action> {
    let combo = match nav {
        Nav::Launch(app) => return Some(Action::LaunchApp { app: app.clone() }),
        Nav::NextTab => "super+shift+]",
        Nav::PreviousTab => "super+shift+[",
        Nav::Label(_) => return None,
    };
    Some(Action::Key {
        combo: combo.into(),
        repeat: 1,
    })
}

/// Blocking worker only. Only the supplied frame can provide a click point.
pub(crate) fn resolve(nav: &Nav, frame: &Arc<VideoFrame>) -> Option<Action> {
    let Nav::Label(name) = nav else {
        return fixed(nav);
    };
    if !cfg!(target_os = "macos")
        || command::label(name).is_none()
        || !frame.jpeg.starts_with(&[0xff, 0xd8])
        || !frame.jpeg.ends_with(&[0xff, 0xd9])
    {
        return None;
    }
    let lines = super::vision::labels(frame, &super::preview::SLOT)?;
    let at = target::point(name, frame, &lines)?;
    Some(Action::Click {
        at: Some(at),
        button: MouseButton::Left,
        count: 1,
        modifiers: Vec::new(),
    })
}

/// Shape check only. A click has no label on the wire. The caller must also
/// bind the exact resolved action to the original frame and utterance.
pub(crate) fn matches(nav: &Nav, action: &Action) -> bool {
    let Nav::Label(name) = nav else {
        return fixed(nav).as_ref() == Some(action);
    };
    command::label(name).is_some()
        && matches!(action, Action::Click {
            at: Some(p), button: MouseButton::Left, count: 1, modifiers
        } if modifiers.is_empty() && (0..8192).contains(&p.x) && (0..8192).contains(&p.y))
}
