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

use super::{
    dialogue,
    navigation::{Receipt, Stamp},
    ActionResult, Outcome, Request, Service, Session,
};

#[cfg(test)]
#[path = "checks_tests.rs"]
mod tests;

const HINT: &str = r#"
For ordinary reversible items matching the user's selection, return ONLY {"check":[1,3]} using current empty_boxes [id,x,y]. Use this form even for one match. Include every matching ID from empty_boxes on this page exactly once, in top-to-bottom order. IDs are local to this image, not item numbers. Honor exclusions without repeating them in text. Never select headers, agreements, permissions, submissions or consequential actions. Never undo prior choices. If uncertain or no matching boxes remain, use the normal single-step format for navigation, review, clarification or a verified answer. Do not end a turn with a promise to keep selecting."#;
const PAGE_HINT: &str = r#"
This page has exactly one verified next-page control. If all matching items on THIS page fit the selection and the user's multi-page request needs more pages, return ONLY {"check":[1,3],"next_page":true} with ALL matching IDs. This replaces the normal check format and includes exactly one page turn AFTER their verified selection. Do not give coordinates. Omit next_page on doubt, no match, partial selection, a requested hold or any change other than paging."#;
// The detector bounds the actual offer. Limit wire parsing too, before
// allocating a provider-supplied vector, even on invalid responses.
const MAX_CHOICE_BYTES: usize = 4096;
const STEP_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_LIFETIME: Duration = Duration::from_secs(90);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    check: Vec<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PagedChoice {
    check: Vec<usize>,
    next_page: bool,
    // Some chat models append the empty envelope of a normal reply.
    // Only an empty placeholder is compatible with a selection.
    #[serde(default)]
    text: Option<String>,
}

impl PagedChoice {
    fn parse(body: &str) -> Option<Self> {
        let choice = serde_json::from_str::<Self>(body).ok()?;
        choice
            .text
            .as_deref()
            .is_none_or(|t| t.trim().is_empty())
            .then_some(choice)
    }
}

struct Page {
    source: Arc<VideoFrame>,
    guard: super::paging::Guard,
    scan: Option<super::vision::Labels>,
}

pub(super) struct Pending {
    page: Option<Box<Page>>,
    screen: CheckboxList,
    last: usize,
    rest: std::vec::IntoIter<usize>,
    total: usize,
    before: Stamp,
    ack: Option<Box<Receipt>>,
    deadline: Instant,
    expires: Instant,
    pub ready: Option<Instant>,
}

pub(super) struct Pick {
    pub source: Arc<VideoFrame>,
    pub expires: Instant,
    pub point: Point,
    pub number: usize,
    pub advance: bool,
    pub total: usize,
    pub pending: Option<Box<Pending>>,
}

pub(super) enum Decision {
    Text(String),
    Located(Box<super::Reply>),
    Navigate(Box<super::sequence::Verified>),
    Unverified,
    // Single-step fallback from an actual list offer. Its row locations
    // can veto an ambiguous proposal, never grant permission to click.
    Fallback(String, Vec<[u32; 3]>),
    Check(Pick),
}

impl Pending {
    pub fn has_more_checks(&self) -> bool {
        self.rest.len() > 0
    }

    pub fn accept_receipt(&mut self, result: &ActionResult) {
        let ack = Receipt::new(self.before, result, self.expires);
        if self.ack.is_some() || ack.is_none() {
            self.expires = Instant::now();
            self.ack = None;
            self.ready = None;
            return;
        }
        self.ack = ack.map(Box::new);
        self.ready = Some(self.expires);
    }

    fn observe(&mut self, frame: &VideoFrame, arrived: Instant) {
        if let Some(ack) = &mut self.ack {
            ack.observe(self.before, frame, arrived, self.expires);
            self.ready = Some(ack.ready);
        }
    }

    fn verified(mut self, source: &VideoFrame) -> Option<Self> {
        if Instant::now() >= self.expires || !self.ack.take()?.accepts(self.before, source) {
            return None;
        }
        self.screen = self.screen.after_check(self.last, &source.jpeg)?;
        self.ready = None;
        (Instant::now() < self.expires).then_some(self)
    }

    fn next(self, source: Arc<VideoFrame>) -> Option<Pick> {
        let mut this = self.verified(&source)?;
        let expires = this.expires;
        // Advancing requires the same receipt and visual verification as
        // one more checkbox, plus a fresh check of the control and page.
        let Some(index) = this.rest.next() else {
            let page = this.page?;
            if !page.guard.verify(&page.source, &source, page.scan) {
                return None;
            }
            return Some(Pick {
                source,
                expires,
                point: page.guard.point(),
                number: this.total,
                total: this.total,
                advance: true,
                pending: None,
            });
        };
        let index = index - 1;
        let [x, y] = this.screen.centers().nth(index)?;
        this.last = index;
        this.before = Stamp::of(&source);
        // The proposal retains the old deadline until commit. Only verified
        // progress earns time for the next receipt, never a new packet alone.
        this.expires = this.deadline.min(Instant::now() + STEP_TIMEOUT);
        Some(Pick {
            source,
            point: Point::new(x as i32, y as i32),
            number: this.total - this.rest.len(),
            total: this.total,
            expires,
            advance: false,
            pending: Some(Box::new(this)),
        })
    }
}

#[cfg(test)]
fn select(choice: Choice, screen: CheckboxList, source: Arc<VideoFrame>) -> Outcome<Pick> {
    select_page(choice, screen, source, None)
}

fn selected(body: &str, page: Option<Box<Page>>) -> Option<(Choice, Option<Box<Page>>)> {
    if body.len() > MAX_CHOICE_BYTES {
        return None;
    }
    if let Ok(choice) = serde_json::from_str::<Choice>(body) {
        return Some((choice, None));
    }
    let guard = page?;
    let choice = PagedChoice::parse(body)?;
    Some((
        Choice {
            check: choice.check,
        },
        choice.next_page.then_some(guard),
    ))
}

fn select_page(
    choice: Choice,
    screen: CheckboxList,
    source: Arc<VideoFrame>,
    page: Option<Box<Page>>,
) -> Outcome<Pick> {
    let ids = choice.check;
    let count = ids.len();
    if count == 0
        || count > screen.centers().len()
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
    let before = Stamp::of(&source);
    let lifetime = (STEP_TIMEOUT * count as u32).min(MAX_LIFETIME);
    Ok(Pick {
        source,
        point: Point::new(x as i32, y as i32),
        number: 1,
        total: count,
        expires: now + STEP_TIMEOUT,
        advance: false,
        // Verify the last row too, before asking for a fresh decision.
        pending: Some(Box::new(Pending {
            page,
            screen,
            last: first,
            rest,
            total: count,
            before,
            ack: None,
            deadline: now + lifetime,
            expires: now + STEP_TIMEOUT,
            ready: None,
        })),
    })
}

pub(super) struct Work {
    focus: Option<String>,
    route: super::sequence::Route,
    pending: Option<Pending>,
    offer: bool,
    paging: bool,
}

impl Session {
    pub(super) fn list_task(&self) -> bool {
        self.dialogue.checks_progressed() && self.readable_list()
    }

    fn readable_list(&self) -> bool {
        self.strict_frame
            && self.flash
            && !self.teaching
            && self.stale == 0
            && self.speed != ModelSpeed::Thorough
            && self.dialogue.can_read_check_labels()
    }

    // Called by the existing event loop while either plan is waiting. A
    // changed frame moves the quiet deadline, without blocking control input.
    pub(super) fn prepare_page(&mut self) {
        if !matches!(self.phase, super::Phase::NeedFrame(_)) {
            return;
        }
        let Some((frame, arrived)) = &self.latest else {
            return;
        };
        if arrived.elapsed() >= super::FRAME_TIMEOUT
            || !self
                .min_seq
                .is_some_and(|min| super::at_least(frame.seq, min))
        {
            return;
        }
        self.route.observe(frame, *arrived);
        if self.pending_checks.is_none() || !self.readable_list() {
            return;
        }
        let Some(pending) = &mut self.pending_checks else {
            return;
        };
        pending.observe(frame, *arrived);
        if pending.has_more_checks()
            || pending.ready.is_none_or(|at| at >= pending.expires)
            || !pending.ack.as_ref().is_some_and(|ack| ack.valid())
        {
            return;
        }
        if let Some(page) = &mut pending.page {
            if page.scan.is_none() {
                page.scan = super::vision::Labels::start(frame, &super::preview::SLOT);
            }
        }
    }

    pub(super) fn selection_work(&mut self) -> Work {
        let pending = self.pending_checks.take();
        let offer =
            !self.correcting_reply && self.list_task() && !std::mem::take(&mut self.skip_checks);
        // A spoken or typed request that asks only for a mark is already
        // fully specified. A unique local label can finish that turn even
        // while the previous, interrupted API request is still returning.
        let focus = (self.flash
            && self.dialogue.platform.eq_ignore_ascii_case("macos")
            && self.steps == 0
            && !self.correcting_reply
            && (self.teaching || self.dialogue.guidance)
            && self.dialogue.can_resume()
            && self.dialogue.instructions.trim().is_empty()
            && self.speed != kotodama_proto::ModelSpeed::Thorough)
            .then(|| super::steering::target(self.dialogue.latest_request()))
            .flatten();
        let paging = offer
            && pending.is_none()
            && self.dialogue.instructions.trim().is_empty()
            && self.dialogue.platform.eq_ignore_ascii_case("macos")
            && self.dialogue.standalone_request()
            && super::paging::allows(self.dialogue.latest_request());
        let route = if matches!(self.phase, super::Phase::Thinking(_)) {
            self.route.for_worker()
        } else {
            Default::default()
        };
        Work {
            pending,
            offer,
            focus,
            paging,
            route,
        }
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
        if !matches!(self.route, super::sequence::Route::Off) {
            return self.route.decide(request, service, live, usage);
        }
        if let (Some(name), Request::Vision { image, .. }) = (&self.focus, &request) {
            if let Some(reply) = super::steering::locate(name, image) {
                return Ok(Decision::Located(Box::new(reply)));
            }
        }
        if let Some(pending) = self.pending {
            let Request::Vision { image, .. } = &request else {
                return Ok(Decision::Unverified);
            };
            if !self.offer {
                return Ok(Decision::Unverified);
            }
            if pending.has_more_checks() || pending.page.is_some() {
                return Ok(pending
                    .next(image.clone())
                    .map_or(Decision::Unverified, Decision::Check));
            }
            if pending.verified(image).is_none() {
                return Ok(Decision::Unverified);
            }
        }
        if self.offer {
            if let Request::Vision {
                image,
                system,
                user,
                ..
            } = &mut request
            {
                if let Some(screen) =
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
                    let page = (self.paging && screen.has_margin_detail())
                        .then(|| super::paging::inspect(image))
                        .flatten()
                        .map(|guard| {
                            Box::new(Page {
                                source: image.clone(),
                                guard,
                                scan: None,
                            })
                        });
                    if page.is_some() {
                        fields["next_page_available"] = true.into();
                    }
                    *user = fields.to_string();
                    dialogue::add_hint(system, HINT);
                    if page.is_some() {
                        dialogue::add_hint(system, PAGE_HINT);
                    }
                    let source = image.clone();
                    let text = service(request, live, usage)?;
                    // Only intercept a fully validated choice. Reply rejects
                    // any "check" field, so passing the original text intact
                    // preserves Session::complete's one-shot recheck policy.
                    let pick = dialogue::json_body(&text)
                        .ok()
                        .and_then(|body| selected(body, page))
                        .and_then(|(choice, page)| select_page(choice, screen, source, page).ok());
                    return Ok(pick.map_or(Decision::Fallback(text, ids), Decision::Check));
                }
            }
        }
        service(request, live, usage).map(Decision::Text)
    }
}
