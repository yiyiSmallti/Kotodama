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

/// A bounded, literal change to the previously observed foreground document.
/// No file path, window identifier or keystrokes can be supplied.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentOp {
    AppendLine,
    PrependLine,
    Replace,
}

/// Early speech uses fixed system bundles. Only a completed command may
/// request a local lookup. A name is never a path, shell command or URL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MacApp {
    TextEdit,
    Calculator,
    Freeform,
    Preview,
    Notes,
    Safari,
    Finder,
    Installed(#[serde(deserialize_with = "installed_name")] String),
    DefaultBrowser,
}

fn installed_name<'de, D: serde::Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    let name = String::deserialize(de)?;
    if !MacApp::valid_name(&name) {
        return Err(serde::de::Error::custom(
            "expected a single application name",
        ));
    }
    Ok(name)
}

impl MacApp {
    pub fn valid_name(s: &str) -> bool {
        s.len() <= 192
            && s.trim() == s
            && !s.starts_with(['.', '-'])
            && !s.contains("..")
            && !s
                .split_whitespace()
                .any(|part| part.starts_with('-') && part != "-")
            && s.chars().any(char::is_alphanumeric)
            && s.chars()
                .all(|c| c.is_alphanumeric() || " .-+_&'’()（）!".contains(c))
    }

    pub fn name(&self) -> &str {
        match self {
            Self::TextEdit => "TextEdit",
            Self::Calculator => "Calculator",
            Self::Freeform => "Freeform",
            Self::Preview => "Preview",
            Self::Notes => "Notes",
            Self::Safari => "Safari",
            Self::Finder => "Finder",
            Self::Installed(name) => name,
            Self::DefaultBrowser => "默认浏览器",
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
    /// Requires the negotiated, locally bound document capability.
    EditDocument {
        operation: DocumentOp,
        anchor: String,
        text: String,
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
    /// Open or activate a macOS app, without documents or arguments.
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
            Action::EditDocument { .. } => "edit_document",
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

/// Canonical key names accepted in combos. Single characters are also accepted.
pub const NAMED_KEYS: &[&str] = &[
    "ctrl",
    "alt",
    "shift",
    "super",
    "return",
    "tab",
    "space",
    "backspace",
    "delete",
    "escape",
    "home",
    "end",
    "pageup",
    "pagedown",
    "up",
    "down",
    "left",
    "right",
    "capslock",
    "insert",
    "printscreen",
    "f1",
    "f2",
    "f3",
    "f4",
    "f5",
    "f6",
    "f7",
    "f8",
    "f9",
    "f10",
    "f11",
    "f12",
];

/// Parses `"ctrl+Shift+T"` into canonical names `["ctrl", "shift", "t"]`.
pub fn parse_combo(combo: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    // "ctrl++" means ctrl and plus
    let parts: Vec<&str> = if let Some(head) = combo.strip_suffix("++") {
        let mut v: Vec<&str> = head.split('+').collect();
        v.push("+");
        v
    } else if combo == "+" {
        vec!["+"]
    } else {
        combo.split('+').collect()
    };
    for raw in parts {
        let p = raw.trim();
        if p.is_empty() {
            return Err(format!("empty key in combo {combo:?}"));
        }
        let lower = p.to_ascii_lowercase();
        let name = match lower.as_str() {
            "control" | "ctl" | "ctrl_l" | "control_l" => "ctrl",
            "cmd" | "command" | "meta" | "win" | "windows" | "super_l" => "super",
            "option" | "opt" | "alt_l" => "alt",
            "shift_l" => "shift",
            "enter" | "kp_enter" => "return",
            "esc" => "escape",
            "del" => "delete",
            "back_space" | "bksp" => "backspace",
            "page_up" | "prior" => "pageup",
            "page_down" | "next" => "pagedown",
            "arrowup" => "up",
            "arrowdown" => "down",
            "arrowleft" => "left",
            "arrowright" => "right",
            "print" | "prtsc" => "printscreen",
            "plus" => "+",
            "minus" => "-",
            other => other,
        };
        if NAMED_KEYS.contains(&name) || name.chars().count() == 1 {
            // Single characters keep their case-insensitive form; shift is explicit.
            out.push(name.to_string());
        } else {
            return Err(format!("unknown key {p:?} in combo {combo:?}"));
        }
    }
    Ok(out)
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
            let action = Action::LaunchApp { app: app.clone() };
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
    fn installed_apps_use_a_name_only_and_cannot_smuggle_arguments() {
        for name in [
            "QQ",
            "音乐",
            "Visual Studio Code",
            "Zed - Preview",
            "7-Zip",
            "xx/../yy",
            "/Applications/X.app",
            "https://example.test",
            "-a",
            "App --args",
            "A\nB",
            "X;open",
            "..",
            "",
        ] {
            let obj = serde_json::json!({"type":"launch_app","app":{"installed":name}});
            let decoded = serde_json::from_value::<Action>(obj);
            assert_eq!(
                decoded.is_ok(),
                matches!(
                    name,
                    "QQ" | "音乐" | "Visual Studio Code" | "Zed - Preview" | "7-Zip"
                ),
                "{name}"
            );
        }
        for app in [
            serde_json::json!({"installed":"Mail","url":"a"}),
            serde_json::json!({"installed":{"name":"Mail","args":[]}}),
        ] {
            assert!(serde_json::from_value::<Action>(
                serde_json::json!({"type":"launch_app","app":app})
            )
            .is_err());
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
