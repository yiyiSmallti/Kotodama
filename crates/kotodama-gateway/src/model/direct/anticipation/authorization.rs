//! A prediction never has its own input authority. Even after the final
//! transcript agrees, accept only the literal command and a single left
//! click corroborated by exactly one local text label on the same image.
use super::super::{context, Reply};
use super::{Candidate, Outcome, Session, VideoFrame};
use kotodama_ocr::Line;
use kotodama_proto::{Action, MouseButton, Point, Size};

fn point(answer: &str, size: Size) -> Option<Point> {
    let reply = Reply::parse(answer, size, false).ok()?;
    let intent = reply.intent.as_deref()?;
    if !reply.annotations.is_empty()
        || crate::safety::review_intent(intent)
        || crate::safety::review_goal(&reply.text.to_ascii_lowercase())
        || context::private(&reply.text)
        || context::private(intent)
    {
        return None;
    }
    match reply.action? {
        Action::Click {
            at: Some(p),
            button: MouseButton::Left,
            count: 1,
            modifiers,
        } if modifiers.is_empty() => Some(p),
        _ => None,
    }
}

fn corroborated(target: &str, point: Point, lines: &[Line]) -> bool {
    // No fuzzy or substring matching for authority. The coordinates remain
    // the model's; OCR is a veto, never the source of a proposed click.
    let mut labels = lines.iter().filter(|line| {
        line.text
            .chars()
            .filter(|c| !c.is_whitespace())
            .eq(target.chars())
    });
    let Some(label) = labels.next() else {
        return false;
    };
    if labels.next().is_some() || !label.confidence.is_finite() || label.confidence < 0.45 {
        return false;
    }
    let (Ok(x), Ok(y)) = (u32::try_from(point.x), u32::try_from(point.y)) else {
        return false;
    };
    label.w > 0
        && label.h > 0
        && (label.x.saturating_sub(4)..=label.x.saturating_add(label.w).saturating_add(4))
            .contains(&x)
        && (label.y.saturating_sub(4)..=label.y.saturating_add(label.h).saturating_add(4))
            .contains(&y)
}

pub(super) fn check(key: &Candidate, frame: &VideoFrame, text: String) -> Outcome<String> {
    const REJECT: &str = "Unverified speculative answer";
    let size = Size::new(frame.width.into(), frame.height.into());
    let Candidate::Click(name) = key else {
        // Check the original structure, before any read-only conversion.
        let reply = Reply::parse(&text, size, false).map_err(|_| REJECT)?;
        if reply.action.is_some() || reply.intent.as_deref().is_some_and(|i| !i.is_empty()) {
            return Err(REJECT);
        }
        return Ok(text);
    };
    let p = point(&text, size).ok_or(REJECT)?;
    let _slot = super::super::preview::SLOT
        .try_acquire()
        .map_err(|_| REJECT)?;
    let labels =
        kotodama_ocr::recognize(&frame.jpeg, size.width, size.height).map_err(|_| REJECT)?;
    corroborated(name, p, &labels).then_some(text).ok_or(REJECT)
}

impl Session {
    pub(in super::super) fn single_click(&self) -> bool {
        self.strict_frame
            && self.flash
            && !self.teaching
            && self.dialogue.standalone_request()
            && matches!(
                Candidate::parse(self.dialogue.latest_request()),
                Some(Candidate::Click(_))
            )
    }

    pub(in super::super) fn commit_draft_click(
        &mut self,
        seq: u32,
        text: &str,
        out: &mut Vec<kotodama_proto::ModelOutput>,
    ) -> Outcome<()> {
        let authorized = self.single_click()
            && matches!(self.phase, super::Phase::Thinking(_))
            && point(text, self.size).is_some();
        if !authorized {
            self.need_frame();
            return Ok(());
        }
        let reply = Reply::parse(text, self.size, false)?;
        // Reuse the revocable strict frame dispatch used for verified
        // checkboxes. The original sequence also protects against ABA.
        self.emit_reply(seq, reply, true, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_single_plain_left_click_requires_an_exact_unique_label() {
        let line = Line {
            text: "预 览".into(),
            x: 102,
            y: 114,
            w: 60,
            h: 18,
            confidence: 0.85,
        };
        let p = Point::new(138, 124);
        assert!(corroborated("预览", p, std::slice::from_ref(&line)));
        assert!(!corroborated(
            "预览",
            Point::new(102, 161),
            std::slice::from_ref(&line)
        ));
        assert!(!corroborated("预览", p, &[line.clone(), line]));
        assert!(!corroborated("预览", p, &[]));
        let size = Size::new(800, 600);
        let click = r#"{"intent":"navigate","action":{"type":"click","at":{"x":138,"y":124}}}"#;
        assert_eq!(point(click, size), Some(p));
        for extra in [
            r#""count":2,"#,
            r#""button":"right","#,
            r#""modifiers":["shift"],"#,
        ] {
            assert!(point(&click.replace("\"at\"", &format!("{extra}\"at\"")), size).is_none());
        }
        assert!(point(&click.replace("navigate", "payment"), size).is_none());
        assert!(point(
            r#"{"intent":"navigate","action":{"type":"key","key":"Enter"}}"#,
            size
        )
        .is_none());
    }
}
