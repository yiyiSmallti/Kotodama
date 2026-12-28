//! A final, display-only answer for a single named button. The session owns
//! admission, the Vision worker and freshness checks on the supplied frame.
//! No OCR text, coordinates or instructions are carried over to another turn.

mod command;
#[cfg(test)]
mod tests;

use super::Reply;
use kotodama_ocr::Line;
use kotodama_proto::{Annotation, AnnotationKind, Point, Size, VideoFrame};

/// Parse the entire final utterance before scheduling any work.
pub(super) fn target(text: &str) -> Option<String> {
    command::parse(text)
}

/// Blocking. A miss, including an unreadable frame, leaves the normal
/// decision path intact. Never reuse a position from a dictation preview.
pub(super) fn locate(target: &str, frame: &std::sync::Arc<VideoFrame>) -> Option<Reply> {
    if !cfg!(target_os = "macos") || !command::label(target) || !frame.jpeg.ends_with(&[0xff, 0xd9])
    {
        return None;
    }
    let size = Size::new(frame.width.into(), frame.height.into());
    // A still-running partial preview must not take the final correction's slot.
    static SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let lines = super::vision::labels(frame, &SLOT)?;
    resolve(target, size, &lines)
}

fn resolve(target: &str, size: Size, lines: &[Line]) -> Option<Reply> {
    // The OCR crate caps its result at 4096. An incomplete list cannot
    // establish uniqueness. Count even weak duplicates before quality checks.
    if lines.len() >= 4096 {
        return None;
    }
    // Vision can split words or include an adjacent icon. Ignore spacing
    // and decorations only to veto possible duplicates. The surviving line
    // must still match the whole label, including English word boundaries.
    fn letters(s: &str) -> impl Iterator<Item = char> + '_ {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
    }
    let mut matches = lines
        .iter()
        .filter(|line| letters(&line.text).eq(letters(target)));
    let line = matches.next()?;
    if matches.next().is_some()
        || !command::normalize(&line.text).eq_ignore_ascii_case(target)
        || !plausible(line, size, target.chars().count() as u32)
    {
        return None;
    }

    let mark = circle(line, size);
    mark.validate(size).ok()?;
    // Reply's Default leaves action and intent absent. Only the validated
    // user label can appear in the caption, never a string from the screen.
    let mut reply = Reply::default();
    reply.annotations.push(mark);
    reply.text = caption(target, line, size);
    Some(reply)
}

fn plausible(line: &Line, size: Size, chars: u32) -> bool {
    // The local Vision preview also accepts 0.5 for a complete label. Rule
    // out tiny fragments, vertical text, screen-sized boxes and lines with
    // more than two glyph heights of width per character (merged controls).
    (0.5..=1.0).contains(&line.confidence)
        && line.w >= 8
        && line.h >= 8
        && line.w >= line.h / 2
        && line.w <= line.h.saturating_mul(2 * chars)
        && line.w <= size.width - size.width / 4
        && line.h <= size.height / 2
        && line.x <= size.width.saturating_sub(line.w)
        && line.y <= size.height.saturating_sub(line.h)
}

fn circle(line: &Line, size: Size) -> Annotation {
    // Vision bounds the glyphs. Leave enough room for an ellipse around
    // their corners. Clip only the added margin, never an invalid OCR box.
    let dy = line.h / 2;
    let dx = dy.max(line.w / 6);
    Annotation {
        kind: AnnotationKind::Circle,
        points: vec![
            Point::new(
                line.x.saturating_sub(dx) as i32,
                line.y.saturating_sub(dy) as i32,
            ),
            Point::new(
                ((line.x + line.w).saturating_add(dx).min(size.width) - 1) as i32,
                ((line.y + line.h).saturating_add(dy).min(size.height) - 1) as i32,
            ),
        ],
        ttl_ms: 8000,
        ..Default::default()
    }
}

fn caption(target: &str, line: &Line, size: Size) -> String {
    let column = (line.x + line.w / 2) * 3 / size.width;
    let row = (line.y + line.h / 2) * 3 / size.height;
    let (zh, en) = [
        ("左上方", "top left"),
        ("上方中间", "top center"),
        ("右上方", "top right"),
        ("中部偏左", "middle left"),
        ("中间", "center"),
        ("中部偏右", "middle right"),
        ("左下方", "bottom left"),
        ("下方中间", "bottom center"),
        ("右下方", "bottom right"),
    ][(3 * row + column) as usize];
    if target.is_ascii() {
        format!("The {target} button is at the {en}.")
    } else {
        format!("「{target}」按钮在屏幕{zh}。")
    }
}
