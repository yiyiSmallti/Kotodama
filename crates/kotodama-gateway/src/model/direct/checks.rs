//! One model decision can identify several empty checkboxes. Only a locally
//! observed change on a post-acknowledgement frame can advance the selection.
//! A candidate list cannot represent coordinates, navigation, keys or text.
use std::{
    sync::{Arc, Weak},
    time::Duration,
};

use kotodama_ocr::CheckboxList;
use kotodama_proto::{ModelSpeed, Point, VideoFrame};
use serde::Deserialize;
use tokio::time::Instant;

use super::{dialogue, Outcome, Request, Service, Session};

#[cfg(test)]
#[path = "checks_tests.rs"]
mod tests;

const HINT: &str = r#"
For ordinary reversible items matching the user's selection, return ONLY {"check":[1,3]} using current empty_boxes [id,x,y]. Use this form even for one match. Include all matches on this page, 1 to 5 different IDs in top-to-bottom order. IDs are local to this image, not item numbers. Honor exclusions without repeating them in text. Never select headers, agreements, permissions, submissions or consequential actions. Never undo prior choices. If uncertain or no matching boxes remain, use the normal single-step format for navigation, review, clarification or a verified answer. Do not end a turn with a promise to keep selecting."#;
const MAX: usize = 5;
const TTL: Duration = Duration::from_secs(6);
// Leave an opportunity for voice activity to cancel the next item, including
// when a driver reports success synchronously.
const BETWEEN: Duration = Duration::from_millis(340);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    check: Vec<usize>,
}

pub(super) struct Pending {
    screen: CheckboxList,
    last: usize,
    rest: std::vec::IntoIter<usize>,
    total: usize,
    expires: Instant,
    pub ready: Option<Instant>,
}

pub(super) struct Pick {
    pub source: Arc<VideoFrame>,
    pub expires: Instant,
    pub point: Point,
    pub number: usize,
    pub total: usize,
    pub pending: Option<Pending>,
}

pub(super) enum Decision {
    Text(String),
    // Single-step fallback from an actual list offer. Its row locations
    // can veto an ambiguous proposal, never grant permission to click.
    Fallback(String, Vec<[u32; 3]>),
    Check(Pick),
}

impl Pending {
    pub fn verified_receipt(&mut self) {
        self.ready = Some(Instant::now() + BETWEEN);
    }

    fn next(mut self, source: Arc<VideoFrame>) -> Option<Pick> {
        if Instant::now() >= self.expires {
            return None;
        }
        self.screen = self.screen.after_check(self.last, &source.jpeg)?;
        let index = self.rest.next()? - 1;
        let [x, y] = self.screen.centers().nth(index)?;
        self.last = index;
        Some(Pick {
            source,
            point: Point::new(x as i32, y as i32),
            number: self.total - self.rest.len(),
            total: self.total,
            expires: self.expires,
            pending: (self.rest.len() > 0).then_some(self),
        })
    }
}

fn select(choice: Choice, screen: CheckboxList, source: Arc<VideoFrame>) -> Outcome<Pick> {
    let ids = choice.check;
    let count = ids.len();
    if !(1..=MAX).contains(&count)
        || ids.windows(2).any(|p| p[0] >= p[1])
        || ids[0] == 0
        || ids[count - 1] > screen.centers().len()
    {
        return Err(dialogue::BAD_REPLY);
    }
    let mut rest = ids.into_iter();
    let first = rest.next().ok_or(dialogue::BAD_REPLY)? - 1;
    let [x, y] = screen.centers().nth(first).ok_or(dialogue::BAD_REPLY)?;
    let now = Instant::now();
    Ok(Pick {
        source,
        point: Point::new(x as i32, y as i32),
        number: 1,
        total: count,
        expires: now + TTL,
        pending: (count > 1).then_some(Pending {
            screen,
            last: first,
            rest,
            total: count,
            expires: now + TTL,
            ready: None,
        }),
    })
}

pub(super) struct Work {
    pending: Option<Pending>,
    offer: bool,
}

impl Session {
    pub(super) fn list_task(&self) -> bool {
        self.strict_frame
            && self.flash
            && !self.teaching
            && self.stale == 0
            && self.speed != ModelSpeed::Thorough
            && self.dialogue.can_group_checks()
    }

    pub(super) fn selection_work(&mut self) -> Work {
        let pending = self.pending_checks.take();
        let offer =
            !self.correcting_reply && self.list_task() && !std::mem::take(&mut self.skip_checks);
        Work { pending, offer }
    }
}

impl Work {
    // Run decoding and comparison on the existing blocking worker. Its
    // completion still has to match the current revision and interrupt.
    pub fn decide(
        self,
        mut request: Request,
        service: &Service,
        live: &Weak<()>,
        usage: &mut dyn super::Charges,
    ) -> Outcome<Decision> {
        if self.offer {
            if let Request::Vision {
                image,
                system,
                user,
                ..
            } = &mut request
            {
                if let Some(pending) = self.pending {
                    if let Some(pick) = pending.next(image.clone()) {
                        return Ok(Decision::Check(pick));
                    }
                    // Do not retry the same click from an unverified state.
                    dialogue::add_hint(system, "\nThe last checkbox transition could not be verified. Discard the previous selection. Reassess this image in single steps. Never click an already checked item. If still uncertain, stop and explain.");
                } else if let Some(screen) =
                    CheckboxList::detect(&image.jpeg, image.width.into(), image.height.into())
                {
                    let mut fields: serde_json::Value =
                        serde_json::from_str(user).map_err(|_| dialogue::BAD_REPLY)?;
                    let ids: Vec<_> = screen
                        .centers()
                        .enumerate()
                        .map(|(i, [x, y])| [i as u32 + 1, x, y])
                        .collect();
                    fields["empty_boxes"] = serde_json::json!(ids);
                    *user = fields.to_string();
                    dialogue::add_hint(system, HINT);
                    let source = image.clone();
                    let text = service(request, live, usage)?;
                    // Only intercept a fully validated choice. Reply rejects
                    // any "check" field, so passing the original text intact
                    // preserves Session::complete's one-shot recheck policy.
                    let pick = dialogue::json_body(&text)
                        .ok()
                        .and_then(|body| serde_json::from_str::<Choice>(body).ok())
                        .and_then(|choice| select(choice, screen, source).ok());
                    return Ok(pick.map_or_else(|| Decision::Fallback(text, ids), Decision::Check));
                }
            }
        }
        service(request, live, usage).map(Decision::Text)
    }
}
