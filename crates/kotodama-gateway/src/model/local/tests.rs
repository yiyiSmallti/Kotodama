use super::*;
use crate::model::{link_pair, ModelLink};
use kotodama_media::{encode_jpeg, RawFrame};
use kotodama_proto::ActionResult;
use tokio::time::timeout;

const SIZE: Size = Size::new(320, 96);
const LIMIT: Duration = Duration::from_secs(5);

// The changed square can cover either target or an unrelated part of the screen.
fn frame(seq: u32, changed_x: Option<u32>) -> VideoFrame {
    let mut image = RawFrame::solid(SIZE.width, SIZE.height, [245; 3]).to_rgb_scaled(SIZE);
    if let Some(left) = changed_x {
        for y in 16..32 {
            for x in left..left + 16 {
                image.get_pixel_mut(x, y).0 = [0; 3];
            }
        }
    }
    VideoFrame {
        seq,
        ts_us: u64::from(seq),
        width: SIZE.width as u16,
        height: SIZE.height as u16,
        jpeg: encode_jpeg(&image, 95),
    }
}

fn label(x: u32) -> Line {
    Line {
        text: "保存".into(),
        x,
        y: 16,
        w: 32,
        h: 16,
        confidence: 0.98,
    }
}

fn setup() -> (Session, Review) {
    let review = Review::default();
    let mut session = Session::new(SIZE, review.selected.clone());
    session.frame(frame(1, None));
    (session, review)
}

fn user(text: &str) -> ModelInput {
    ModelInput::UserText {
        text: text.into(),
        ts_us: 1,
    }
}

fn interrupt(id: u64, reason: &str) -> ModelInput {
    ModelInput::Interrupt {
        interrupt_id: id,
        reason: reason.into(),
        ts_us: 1,
    }
}

fn result(id: &str, status: ActionStatus) -> ModelInput {
    ModelInput::ActionResult(ActionResult {
        action_id: id.into(),
        status,
        error: None,
        ts_us: 2,
        after_frame_seq: None,
    })
}

// Keep the original image alive while tests change the latest frame or preferences.
fn begin(s: &mut Session, text: &str) -> (Arc<VideoFrame>, Query) {
    s.control(user(text));
    let (query, _) = s.waiting.take().expect("expected an OCR request");
    (s.current.as_ref().unwrap().0.clone(), query)
}

fn recognize(s: &mut Session, text: &str, lines: &[Line]) {
    let (source, query) = begin(s, text);
    s.found(source, query, lines);
}

fn assert_no_action(s: &Session) {
    assert!(s.outstanding.is_none());
    assert!(s.selected.lock().unwrap().is_none());
    assert!(!s
        .out
        .iter()
        .any(|o| matches!(o, ModelOutput::Action { .. })));
}

fn assert_done(s: &Session) {
    assert_eq!(
        s.out.last(),
        Some(&ModelOutput::TurnDone {
            after_interrupt: Some(s.generation)
        })
    );
}

fn proposal(s: &Session, seq: u32, expected: Action) -> String {
    let id = s.outstanding.clone().expect("missing proposal");
    let actions: Vec<_> = s
        .out
        .iter()
        .filter(|o| matches!(o, ModelOutput::Action { .. }))
        .collect();
    assert_eq!(
        actions,
        [&ModelOutput::Action {
            action_id: id.clone(),
            action: expected,
            frame_seq: Some(seq),
            crop: None,
            after_interrupt: Some(s.generation),
        }]
    );
    assert!(!s
        .out
        .iter()
        .any(|o| matches!(o, ModelOutput::TurnDone { .. })));
    id
}

fn click(x: i32, y: i32) -> Action {
    Action::Click {
        at: Some(Point::new(x, y)),
        button: Default::default(),
        count: 1,
        modifiers: Vec::new(),
    }
}

#[test]
fn only_the_outstanding_proposal_can_finish_the_turn() {
    let (mut s, mut review) = setup();
    s.control(interrupt(7, "new_user_text"));
    review.observe(&frame(1, None));
    recognize(
        &mut s,
        "点击“保存”",
        &[
            Line {
                text: "保存副本".into(),
                ..label(16)
            },
            label(96),
        ],
    );
    let id = proposal(&s, 1, click(112, 24));
    assert!(review.still_visible(&id));

    s.out.clear();
    s.control(result("unrelated", ActionStatus::Done));
    assert!(s.out.is_empty());
    s.control(user("把鼠标移到保存"));
    assert!(s.waiting.is_none());
    assert_eq!(s.outstanding.as_ref(), Some(&id));
    assert!(review.still_visible(&id));
    s.control(result(&id, ActionStatus::Stale));
    assert!(s
        .out
        .iter()
        .any(|o| matches!(o, ModelOutput::Text { text, .. } if text == CHANGED)));
    assert_done(&s);
    assert_no_action(&s);
    assert!(!review.still_visible(&id));
    s.out.clear();
    s.control(result(&id, ActionStatus::Done));
    assert!(s.out.is_empty());
}

#[test]
fn numbered_choices_recheck_all_boxes_and_use_the_new_center_once() {
    let (mut s, _) = setup();
    recognize(&mut s, "点击保存按钮", &[label(16), label(96)]);
    assert_no_action(&s);
    assert_done(&s);
    let notes: Vec<_> = s
        .out
        .iter()
        .filter_map(|o| match o {
            ModelOutput::Annotation { annotation: a, .. } if a.kind == AnnotationKind::Note => {
                Some((a.text.as_str(), a.points.as_slice()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        notes,
        [
            ("1", &[Point::new(32, 24)][..]),
            ("2", &[Point::new(112, 24)][..])
        ]
    );

    s.out.clear();
    s.frame(frame(2, None));
    let adjusted = Line {
        x: 99,
        y: 19,
        w: 36,
        h: 20,
        ..label(96)
    };
    recognize(&mut s, "第二个", &[label(16), adjusted]);
    let id = proposal(&s, 2, click(117, 29));
    assert!(s.choices.is_none());
    s.out.clear();
    s.control(result(&id, ActionStatus::Done));
    assert_done(&s);
    s.control(user("第二个"));
    assert!(s.waiting.is_none());
    assert_no_action(&s);
}

#[test]
fn missing_reordered_or_drifting_candidates_invalidate_the_choice() {
    for changed in [
        vec![label(16)],
        vec![label(16), label(96), label(160)],
        vec![label(96), label(16)],
        vec![label(20), label(96)], // even the unselected target must still match
        vec![label(16), Line { w: 37, ..label(96) }],
    ] {
        let (mut s, _) = setup();
        recognize(&mut s, "把鼠标移到保存", &[label(16), label(96)]);
        s.out.clear();
        recognize(&mut s, "选 2", &changed);
        assert_no_action(&s);
        assert_done(&s);
        assert!(s.choices.is_none());
        assert!(s
            .out
            .iter()
            .any(|o| matches!(o, ModelOutput::Text { text, .. } if text == CHANGED)));
    }
}

#[test]
fn expired_cleared_interrupted_and_out_of_range_choices_do_not_start_ocr() {
    for case in ["expired", "/reset", "interrupt", "out of range"] {
        let (mut s, _) = setup();
        recognize(&mut s, "点击保存", &[label(16), label(96)]);
        assert!(s.choices.is_some());
        s.out.clear();
        match case {
            "expired" => s.choices.as_mut().unwrap().expires = Instant::now(),
            "interrupt" => s.control(interrupt(1, "stop")),
            "/reset" => s.control(user("/reset")),
            _ => {}
        }
        s.control(user(if case == "out of range" {
            "选 3"
        } else {
            "选 2"
        }));
        assert!(s.waiting.is_none(), "{case}");
        assert!(s.choices.is_none(), "{case}");
        assert_no_action(&s);
        assert_done(&s);
    }
}

#[test]
fn no_match_and_too_many_matches_never_pick_a_default() {
    let lines: Vec<_> = (0..=MAX_CHOICES).map(|i| label(i as u32 * 32)).collect();
    for n in [0, MAX_CHOICES, MAX_CHOICES + 1] {
        let (mut s, _) = setup();
        recognize(&mut s, "点击保存", &lines[..n]);
        assert_no_action(&s);
        assert_done(&s);
        assert_eq!(s.choices.is_some(), n == MAX_CHOICES);
    }
}

#[test]
fn enabling_teaching_during_recognition_converts_both_actions_to_marks() {
    for text in ["点击保存", "把鼠标移到保存"] {
        let (mut s, _) = setup();
        let (source, query) = begin(&mut s, text);
        s.control(ModelInput::Preferences {
            teaching: true,
            model_speed: Default::default(),
        });
        s.found(source, query, &[label(16)]);
        assert!(s.out.iter().any(|o| matches!(o, ModelOutput::Annotation { annotation: a, .. }
            if a.kind == AnnotationKind::Circle && a.points == [Point::new(12, 12), Point::new(52, 36)])));
        assert_done(&s);
        assert_no_action(&s);
        s.control(ModelInput::Preferences {
            teaching: false,
            model_speed: Default::default(),
        });
        assert!(s.waiting.is_none());
        assert_no_action(&s);
    }
}

#[test]
fn words_in_the_image_can_only_match_the_requested_mark() {
    for (text, kind) in [
        ("找一下“保存”", AnnotationKind::Circle),
        ("指出保存", AnnotationKind::Point),
        ("用箭头指向保存", AnnotationKind::Arrow),
        ("高亮保存", AnnotationKind::Highlight),
    ] {
        let (mut s, _) = setup();
        recognize(
            &mut s,
            text,
            &[Line {
                text: "点击“保存”".into(),
                ..label(16)
            }],
        );
        assert_no_action(&s);
        assert_done(&s);
        let mark = s
            .out
            .iter()
            .find_map(|o| match o {
                ModelOutput::Annotation { annotation, .. } if annotation.kind == kind => {
                    Some(annotation)
                }
                _ => None,
            })
            .expect("missing requested mark");
        mark.validate(SIZE).unwrap();
    }
}

#[test]
fn a_changed_target_during_ocr_invalidates_the_whole_result() {
    for lines in [vec![label(96)], vec![label(16), label(96)]] {
        let (mut s, _) = setup();
        let (source, query) = begin(&mut s, "点击保存");
        s.frame(frame(2, Some(96)));
        s.found(source, query, &lines);
        assert_no_action(&s);
        assert!(s.choices.is_none());
        assert!(s
            .out
            .iter()
            .any(|o| matches!(o, ModelOutput::Text { text, .. } if text == CHANGED)));
        assert_done(&s);
    }
}

#[test]
fn approval_requires_the_right_id_fresh_frame_and_unchanged_target() {
    let (mut s, mut review) = setup();
    let (source, query) = begin(&mut s, "点击保存");
    let elsewhere = frame(2, Some(192));
    assert_ne!(source.jpeg, elsewhere.jpeg);
    s.frame(elsewhere.clone());
    s.found(source, query, &[label(16)]);
    let id = proposal(&s, 1, click(32, 24));
    assert!(!review.still_visible(&id));
    review.observe(&elsewhere);
    assert!(review.still_visible(&id));
    assert!(!review.still_visible("another-proposal"));

    review.current.as_mut().unwrap().1 = Instant::now() - FRESH - Duration::from_secs(1);
    assert!(!review.still_visible(&id));
    review.observe(&frame(3, Some(16)));
    assert!(!review.still_visible(&id));
    let mut wrong_size = frame(4, None);
    wrong_size.width -= 1;
    review.observe(&wrong_size);
    assert!(!review.still_visible(&id));
    let mut truncated = frame(5, None);
    truncated.jpeg.truncate(8);
    review.observe(&truncated);
    assert!(!review.still_visible(&id));

    review.observe(&elsewhere);
    assert!(review.still_visible(&id));
    review.forget();
    review.observe(&elsewhere);
    assert!(!review.still_visible(&id));
}

#[test]
fn interruption_revokes_pending_work_and_old_results_cannot_approve_new_work() {
    let (mut s, mut review) = setup();
    s.control(user("点击保存"));
    assert!(s.waiting.is_some());
    let submitted = s.version;
    s.control(interrupt(1, "budget"));
    // A late worker must already be invalid before a new request changes the version.
    assert_ne!(s.version, submitted);
    assert_eq!(s.generation, 1);
    assert!(s.current.is_none());
    assert!(s.waiting.is_none());
    s.control(ModelInput::ResumeBudget);
    assert!(s.waiting.is_none());
    assert_no_action(&s);
    assert_done(&s);

    s.out.clear();
    let fresh = frame(2, None);
    review.observe(&fresh);
    s.frame(fresh);
    recognize(&mut s, "点击保存", &[label(16)]);
    let old = proposal(&s, 2, click(32, 24));
    assert!(review.still_visible(&old));
    s.out.clear();
    s.control(interrupt(2, "stop"));
    assert!(!review.still_visible(&old));
    assert_no_action(&s);

    recognize(&mut s, "把鼠标移到保存", &[label(96)]);
    let new = proposal(
        &s,
        2,
        Action::MouseMove {
            to: Point::new(112, 24),
        },
    );
    assert_ne!(old, new);
    s.out.clear();
    s.control(result(&old, ActionStatus::Done));
    assert!(s.out.is_empty());
    assert!(!review.still_visible(&old));
    assert!(review.still_visible(&new));
    s.control(result(&new, ActionStatus::Cancelled));
    assert_no_action(&s);
    assert_done(&s);
    assert!(!review.still_visible(&new));
    s.out.clear();
    s.control(result(&new, ActionStatus::Done));
    assert!(s.out.is_empty());
    assert!(s.waiting.is_none());
}

fn send(link: &ModelLink, input: ModelInput) {
    link.input.try_send(ModelIn::Control(input)).unwrap();
}

async fn next(link: &mut ModelLink) -> ModelOutput {
    let event = timeout(LIMIT, link.events.recv())
        .await
        .expect("local backend stalled");
    match event {
        Some(ModelEvent::Output(output)) => output,
        other => panic!("unexpected event: {other:?}"),
    }
}

async fn terminal(link: &mut ModelLink) -> ModelOutput {
    loop {
        let out = next(link).await;
        if matches!(
            out,
            ModelOutput::Action { .. } | ModelOutput::TurnDone { .. }
        ) {
            return out;
        }
    }
}

async fn close(mut link: ModelLink, task: tokio::task::JoinHandle<()>) {
    send(&link, ModelInput::SessionEnd);
    timeout(LIMIT, task).await.unwrap().unwrap();
    assert_eq!(link.events.try_recv().unwrap(), ModelEvent::Closed(None));
}

#[tokio::test]
async fn expired_request_is_dropped_and_the_next_request_waits_for_a_fresh_frame() {
    let (mut s, _) = setup();
    s.current.as_mut().unwrap().1 = Instant::now() - FRESH - Duration::from_secs(1);
    s.control(user("点击保存"));
    s.waiting.as_mut().unwrap().1 = Instant::now();
    let (mut link, end) = link_pair(16);
    let task = tokio::spawn(run(s, end, |_, _, _| Ok(vec![label(16)])));
    assert_eq!(
        terminal(&mut link).await,
        ModelOutput::TurnDone {
            after_interrupt: Some(0)
        }
    );

    send(&link, user("把鼠标移到保存"));
    assert!(
        matches!(next(&mut link).await, ModelOutput::Annotation { annotation, .. }
        if annotation.kind == AnnotationKind::Clear)
    );
    link.video.put(frame(42, None));
    assert!(matches!(terminal(&mut link).await, ModelOutput::Action {
        frame_seq: Some(42), action: Action::MouseMove { to }, ..
    } if to == Point::new(32, 24)));
    close(link, task).await;
}

#[tokio::test]
async fn cancelled_in_flight_click_cannot_leak_into_the_next_turn() {
    // Engine is a function pointer. Only the first call in this test takes
    // the gate, so the next recognition can finish without a timed sleep.
    type Gate = tokio::sync::oneshot::Sender<std::sync::mpsc::Sender<()>>;
    static FIRST: Mutex<Option<Gate>> = Mutex::new(None);
    fn delayed(_: &[u8], _: u32, _: u32) -> Result<Vec<Line>, &'static str> {
        let gate = FIRST.lock().unwrap().take();
        if let Some(started) = gate {
            let (release, wait) = std::sync::mpsc::channel();
            started.send(release).unwrap();
            wait.recv_timeout(LIMIT).unwrap();
        }
        Ok(vec![label(16)])
    }

    let (started, entered) = tokio::sync::oneshot::channel();
    *FIRST.lock().unwrap() = Some(started);
    let (s, review) = setup();
    let (mut link, end) = link_pair(16);
    let task = tokio::spawn(run(s, end, delayed));
    send(&link, user("点击保存"));
    let release = timeout(LIMIT, entered).await.unwrap().unwrap();
    send(&link, interrupt(9, "stop"));
    send(&link, user("圈出保存"));
    // Wait for the new turn to actually be accepted while the click is blocked.
    loop {
        match next(&mut link).await {
            ModelOutput::Annotation {
                annotation,
                after_interrupt: 9,
            } if annotation.kind == AnnotationKind::Clear => break,
            ModelOutput::Text { .. }
            | ModelOutput::Annotation {
                after_interrupt: 0, ..
            } => {}
            other => panic!("unexpected output before cancellation: {other:?}"),
        }
    }
    release.send(()).unwrap();
    loop {
        match next(&mut link).await {
            ModelOutput::Text { text, .. } if text == WORKING => continue,
            ModelOutput::Annotation {
                annotation,
                after_interrupt: 9,
            } if annotation.kind == AnnotationKind::Circle => break,
            other => panic!("unexpected output after cancellation: {other:?}"),
        }
    }
    assert_eq!(
        terminal(&mut link).await,
        ModelOutput::TurnDone {
            after_interrupt: Some(9)
        }
    );
    assert!(review.selected.lock().unwrap().is_none());
    close(link, task).await;
}
