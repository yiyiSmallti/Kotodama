//! Hints and visual guidance. An annotation never dispatches an input event.

use crate::{Point, Size};
use serde::{Deserialize, Serialize};

/// Reserved for the replaceable on-device dictation hint, never a model action.
pub const SPEECH_PREVIEW_ID: &str = "kotodama-speech-preview";

/// Reserved for direct tracking. Append a positive `u64` revision in decimal
/// without leading zeros. Reuse this ID for moves and the final clear.
pub const TRACKED_MARK_PREFIX: &str = "kt-track:";

/// An empty cancellation with this reason discards queued narration only.
/// It is never an acknowledgment of a user stop or an executor cancellation.
pub const STALE_NARRATION: &str = "screen_changed_audio";

/// Contrast ratio of two sRGB colours, used by the gateway and renderer.
pub fn caption_contrast(text: [u8; 3], background: [u8; 3]) -> f64 {
    fn luminance(rgb: [u8; 3]) -> f64 {
        let [r, g, b] = rgb.map(|v| {
            let x = f64::from(v) / 255.0;
            if x <= 0.04045 {
                x / 12.92
            } else {
                ((x + 0.055) / 1.055).powf(2.4)
            }
        });
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }
    let (a, b) = (luminance(text), luminance(background));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionSpeed {
    Deliberate,
    #[default]
    Balanced,
    Fast,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSpeed {
    Fast,
    #[default]
    Balanced,
    Thorough,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationKind {
    Point,
    Circle,
    Arrow,
    Highlight,
    Draw,
    Note,
    #[default]
    Clear,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Annotation {
    pub kind: AnnotationKind,
    /// Set to replace a previous mark. Clear without an id clears all.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// Stream pixels. For circle and highlight, opposite corners.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub points: Vec<Point>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub color: String,
    /// Zero stays until cleared, replaced or evicted.
    #[serde(default)]
    pub ttl_ms: u32,
}

impl Annotation {
    /// Validate before storing or mapping to native coordinates.
    pub fn validate(&self, size: Size) -> Result<(), String> {
        use AnnotationKind::*;
        let range = match self.kind {
            Clear => 0..=0,
            Point | Note => 1..=1,
            Circle | Highlight | Arrow => 2..=2,
            Draw => 2..=128,
        };
        if !range.contains(&self.points.len())
            || self.points.iter().any(|p| {
                p.x < 0 || p.y < 0 || p.x as u32 >= size.width || p.y as u32 >= size.height
            })
        {
            return Err("invalid annotation points".into());
        }
        if self.id.len() > 64
            || self.id.chars().any(char::is_control)
            || self.text.chars().count() > 256
            || self.text.chars().any(|c| c.is_control() && c != '\n')
            || (self.kind == Note && self.text.trim().is_empty())
            || self.ttl_ms > 3_600_000
        {
            return Err("invalid annotation id, text or duration".into());
        }
        if !self.color.is_empty()
            && !(self.color.len() == 7
                && self.color.starts_with('#')
                && self.color.bytes().skip(1).all(|c| c.is_ascii_hexdigit()))
        {
            return Err("expected #RRGGBB".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_bounded_stream_shapes_are_valid() {
        let size = Size::new(32, 24);
        for (kind, n) in [
            ("point", 1),
            ("circle", 2),
            ("arrow", 2),
            ("highlight", 2),
            ("draw", 128),
            ("note", 1),
            ("clear", 0),
        ] {
            let mut mark: Annotation = serde_json::from_value(serde_json::json!({
                "kind":kind, "points":vec![Point::new(31,23); n], "text":"保存", "color":"#34bBcC"
            }))
            .unwrap();
            assert!(mark.validate(size).is_ok());
            mark.points.push(Point::new(31, 23));
            assert!(mark.validate(size).is_err());
        }
        let mut mark = Annotation {
            kind: AnnotationKind::Point,
            points: vec![Point::new(32, 0)],
            ..Default::default()
        };
        assert!(mark.validate(size).is_err());
        mark.points[0].x = 1;
        mark.color = "#EEEEEG".into();
        assert!(mark.validate(size).is_err());
        mark.color.clear();
        mark.text = "文".repeat(257);
        assert!(mark.validate(size).is_err());
    }
}

/// Closed vocabulary for the optional read-only inspect_focus capability.
/// No application identifiers, labels, values or accessibility objects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FocusRole {
    TextField,
    TextArea,
    SearchField,
    ComboBox,
    Button,
    Link,
    WebArea,
    List,
    Table,
    CheckBox,
    #[default]
    Unknown,
}
