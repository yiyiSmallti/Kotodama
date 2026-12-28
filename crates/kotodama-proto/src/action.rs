//! Desktop actions a realtime model can emit.
//!
//! Coordinates are always in the pixel space of the *stream frames* the model
//! sees (top-left origin). The client maps them back to physical screen pixels
//! with [`crate::geometry::StreamGeometry`].

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

/// The only applications a direct, named macOS navigation request may open.
/// Display names are never used to resolve a bundle on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MacApp {
    TextEdit,
    Calculator,
    Freeform,
    Preview,
    Notes,
    Safari,
    Finder,
}

impl MacApp {
    pub fn name(self) -> &'static str {
        match self {
            Self::TextEdit => "TextEdit",
            Self::Calculator => "Calculator",
            Self::Freeform => "Freeform",
            Self::Preview => "Preview",
            Self::Notes => "Notes",
            Self::Safari => "Safari",
            Self::Finder => "Finder",
        }
    }
}

// Limit strict field validation to this variant. Other actions remain
// forward-compatible with their existing optional fields.
fn launch_app<'de, D: serde::Deserializer<'de>>(de: D) -> Result<MacApp, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Launch {
        app: MacApp,
    }
    Ok(Launch::deserialize(de)?.app)
}

/// A point in stream-frame pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

impl Point {
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

fn one() -> u32 {
    1
}

/// One desktop action. Serialized as `{"type": "<snake_case>", ...fields}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    /// Click `count` times (1 = single, 2 = double, 3 = triple). Without `at`,
    /// clicks at the current cursor position. `modifiers` are held during the click
    /// (`"shift"`, `"ctrl"`, `"alt"`, `"super"`).
    Click {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<Point>,
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "one")]
        count: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<String>,
    },
    MouseMove {
        to: Point,
    },
    MouseDown {
        #[serde(default)]
        button: MouseButton,
    },
    MouseUp {
        #[serde(default)]
        button: MouseButton,
    },
    Drag {
        from: Point,
        to: Point,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        modifiers: Vec<String>,
    },
    Scroll {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<Point>,
        direction: ScrollDirection,
        /// Wheel clicks.
        amount: u32,
    },
    /// Type literal text at the keyboard focus.
    TypeText {
        text: String,
    },
    /// Press a key or `+`-joined combination, e.g. `"Return"`, `"ctrl+s"`.
    Key {
        combo: String,
        #[serde(default = "one")]
        repeat: u32,
    },
    HoldKey {
        combo: String,
        duration_ms: u64,
    },
    /// Open or activate a built-in macOS app, without documents or arguments.
    #[serde(deserialize_with = "launch_app")]
    LaunchApp {
        app: MacApp,
    },
    Wait {
        duration_ms: u64,
    },
}

impl Action {
    /// Short name used in logs, metrics and the training dataset.
    pub fn kind(&self) -> &'static str {
        match self {
            Action::Click { .. } => "click",
            Action::MouseMove { .. } => "mouse_move",
            Action::MouseDown { .. } => "mouse_down",
            Action::MouseUp { .. } => "mouse_up",
            Action::Drag { .. } => "drag",
            Action::Scroll { .. } => "scroll",
            Action::TypeText { .. } => "type_text",
            Action::Key { .. } => "key",
            Action::HoldKey { .. } => "hold_key",
            Action::LaunchApp { .. } => "launch_app",
            Action::Wait { .. } => "wait",
        }
    }

    /// All points the action touches, for bounds checks and coordinate mapping.
    pub fn points(&self) -> Vec<Point> {
        match self {
            Action::Click { at, .. } | Action::Scroll { at, .. } => at.iter().copied().collect(),
            Action::MouseMove { to } => vec![*to],
            Action::Drag { from, to, .. } => vec![*from, *to],
            _ => Vec::new(),
        }
    }

    /// Returns a copy with every point transformed by `f`.
    pub fn map_points(&self, f: impl Fn(Point) -> Point) -> Action {
        let mut a = self.clone();
        match &mut a {
            Action::Click { at, .. } | Action::Scroll { at, .. } => {
                if let Some(p) = at {
                    *p = f(*p);
                }
            }
            Action::MouseMove { to } => *to = f(*to),
            Action::Drag { from, to, .. } => {
                *from = f(*from);
                *to = f(*to);
            }
            _ => {}
        }
        a
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn click_defaults() {
        let a: Action = serde_json::from_str(r#"{"type":"click","at":{"x":3,"y":4}}"#).unwrap();
        assert_eq!(
            a,
            Action::Click {
                at: Some(Point::new(3, 4)),
                button: MouseButton::Left,
                count: 1,
                modifiers: vec![]
            }
        );
        assert_eq!(a.kind(), "click");
    }

    #[test]
    fn roundtrip_all_kinds() {
        let actions = vec![
            Action::MouseMove {
                to: Point::new(1, 2),
            },
            Action::Drag {
                from: Point::new(1, 2),
                to: Point::new(3, 4),
                modifiers: vec!["shift".into()],
            },
            Action::Scroll {
                at: None,
                direction: ScrollDirection::Down,
                amount: 3,
            },
            Action::TypeText { text: "hi".into() },
            Action::Key {
                combo: "ctrl+s".into(),
                repeat: 1,
            },
            Action::HoldKey {
                combo: "shift".into(),
                duration_ms: 200,
            },
            Action::Wait { duration_ms: 10 },
            Action::MouseDown {
                button: MouseButton::Right,
            },
            Action::MouseUp {
                button: MouseButton::Right,
            },
        ];
        for a in actions {
            let s = serde_json::to_string(&a).unwrap();
            let b: Action = serde_json::from_str(&s).unwrap();
            assert_eq!(a, b, "{s}");
        }
    }

    #[test]
    fn launch_app_roundtrips_only_named_apps_without_coordinates() {
        for (app, wire, name) in [
            (MacApp::TextEdit, "text_edit", "TextEdit"),
            (MacApp::Calculator, "calculator", "Calculator"),
            (MacApp::Freeform, "freeform", "Freeform"),
            (MacApp::Preview, "preview", "Preview"),
            (MacApp::Notes, "notes", "Notes"),
            (MacApp::Safari, "safari", "Safari"),
            (MacApp::Finder, "finder", "Finder"),
        ] {
            let action = Action::LaunchApp { app };
            let json = serde_json::json!({"type":"launch_app", "app":wire});
            assert_eq!(app.name(), name);
            assert_eq!(action.kind(), "launch_app");
            assert!(action.points().is_empty());
            assert_eq!(action.map_points(|_| unreachable!()), action);
            assert_eq!(serde_json::to_value(&action).unwrap(), json);
            assert_eq!(serde_json::from_value::<Action>(json).unwrap(), action);
        }
    }

    #[test]
    fn launch_app_rejects_unlisted_apps_and_extra_fields() {
        for value in [
            "terminal",
            "/System/Applications/TextEdit.app",
            "../Notes.app",
            "safari --args",
            "https://example.org",
        ] {
            let json = serde_json::json!({"type":"launch_app", "app":value});
            assert!(serde_json::from_value::<Action>(json).is_err());
        }
        for field in ["args", "path", "file", "url", "command", "at"] {
            let json = serde_json::json!({"type":"launch_app", "app":"safari", (field):"extra"});
            assert!(serde_json::from_value::<Action>(json).is_err(), "{field}");
        }
        assert!(serde_json::from_str::<Action>(
            r#"{"type":"launch_app","app":"notes","app":"finder"}"#
        )
        .is_err());
        assert!(
            serde_json::from_str::<Action>(r#"{"type":"wait","duration_ms":1,"extra":0}"#).is_ok()
        );
    }

    #[test]
    fn map_points_scales_drag() {
        let a = Action::Drag {
            from: Point::new(1, 2),
            to: Point::new(3, 4),
            modifiers: vec![],
        };
        let b = a.map_points(|p| Point::new(p.x * 2, p.y * 2));
        assert_eq!(b.points(), vec![Point::new(2, 4), Point::new(6, 8)]);
    }
}
