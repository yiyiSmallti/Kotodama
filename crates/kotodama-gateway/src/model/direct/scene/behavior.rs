//! Drive the direct session at the boundaries where a frame can overtake a
//! reply or a local match. No provider, speech helper or desktop is needed.
use super::super::{
    tests::{frame, session},
    Request,
};
use super::*;
use kotodama_media::{encode_jpeg, RawFrame};
use tokio::time::advance;

const POINT: &str = "请圈出预览按钮";
const EXPLAIN: &str = "请告诉我这三个按钮分别有什么作用，请用语音回答我。";
const ANSWER: &str = r#"{"text":"预览在左上角。","annotations":[{"kind":"highlight","points":[{"x":16,"y":16},{"x":39,"y":39}],"ttl_ms":1000}]}"#;
const EXPLANATION: &str = r#"{"text":"这些按钮可以调整预览大小。"}"#;

fn observing(question: &str, image: VideoFrame) -> Session {
    let mut s = session();
    s.size = Size::new(image.width.into(), image.height.into());
    s.dialogue.instructions.clear();
    s.flash = true;
    s.teaching = true;
    s.voice_replies = true;
    s.interrupt = 7;
    let mut out = vec![];
    s.transcript(question.into(), Some(0.98), &mut out).unwrap();
    assert!(matches!(
        out.as_slice(),
        [ModelOutput::UserTranscript { is_final: true, .. }]
    ));
    let seq = image.seq;
    s.frame(image);
    assert!(matches!(s.request(), Some(Request::Vision { image, .. }) if image.seq == seq));
    s
}

// A unique high-contrast tile lets the real worker relocate without OCR.
fn tile(seq: u32, x: u32, y: u32) -> VideoFrame {
    let raw = RawFrame::solid(192, 128, [240; 3]);
    let mut rgb = raw.to_rgb_scaled(raw.size());
    for row in y..y + 24 {
        for col in x..x + 24 {
            rgb.get_pixel_mut(col, row).0 = [24; 3];
        }
    }
    VideoFrame {
        width: 192,
        height: 128,
        jpeg: encode_jpeg(&rgb, 90),
        ..frame(seq)
    }
}

fn complete(s: &mut Session, answer: &str) -> Vec<ModelOutput> {
    let mut out = vec![];
    assert!(s.complete(answer.into(), &mut out).unwrap().is_none());
    assert_eq!((s.steps, s.next_id), (0, 0));
    out
}

fn deferred(s: &mut Session) {
    assert!(complete(s, ANSWER).is_empty());
    assert!(s.narration.is_none());
    assert!(matches!(s.phase, Phase::Thinking(_)));
    assert_eq!(s.scene.deadline(), Some(Instant::now()));
}

fn shown(s: &mut Session, out: &[ModelOutput], expected: &str) -> Annotation {
    let [ModelOutput::Annotation {
        annotation,
        after_interrupt: 7,
    }, ModelOutput::Text {
        text,
        is_final: true,
    }, ModelOutput::TurnDone {
        after_interrupt: Some(7),
    }] = out
    else {
        panic!("unexpected guidance: {out:?}")
    };
    assert_eq!(text, expected);
    assert_eq!(s.narration.take().as_deref(), Some(expected));
    assert_eq!(
        annotation.id,
        format!("{TRACKED_MARK_PREFIX}{}", s.revision)
    );
    assert!(matches!(s.phase, Phase::Idle));
    assert_eq!((s.steps, s.next_id), (0, 0));
    annotation.clone()
}

// Deliver a worker result directly for races and failures. In particular a
// failed match must behave identically with and without the macOS OCR fallback.
fn checked(s: &Session, mark: Option<Annotation>) -> Located {
    Located {
        revision: s.revision,
        from: s
            .scene
            .source
            .as_ref()
            .or_else(|| s.scene.follow.as_ref().map(|f| &f.original))
            .unwrap()
            .clone(),
        checked: s.latest.as_ref().unwrap().0.clone(),
        prepared: None,
        observation: tracking::Observation {
            marks: vec![mark],
            changed: false,
        },
    }
}

async fn examine(s: &mut Session) -> Located {
    if let Some(at) = s.scene.next.filter(|at| *at > Instant::now()) {
        advance(at - Instant::now()).await;
    }
    let mut jobs = JoinSet::new();
    s.watch_scene(&mut jobs);
    s.watch_scene(&mut jobs);
    assert_eq!(jobs.len(), 1);
    jobs.join_next().await.unwrap().unwrap()
}

fn lost(s: &mut Session, out: &[ModelOutput]) {
    assert!(matches!(out, [
        ModelOutput::Text { text, is_final: true },
        ModelOutput::TurnDone { after_interrupt: Some(7) }
    ] if text.contains("请再指定一次")));
    assert!(s.narration.is_none());
    assert!(s.request().is_none());
    assert!(matches!(s.phase, Phase::Idle));
    assert_eq!((s.steps, s.next_id), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn input_field_as_landmark_still_tracks_but_field_contents_remain_private() {
    let mut s = observing(POINT, tile(1, 16, 16));
    let caption = "预览按钮位于会议记录输入框下方。";
    let out = complete(&mut s, &ANSWER.replace("预览在左上角。", caption));
    shown(&mut s, &out, caption);
    assert!(s.scene.follow.is_some());
    // The same description with a secret or actual field value must
    // neither authorize a spoken answer nor create a tracking lease.
    for sensitive in ["输入框里的内容。", "验证码输入框下方。"] {
        let mut s = observing(POINT, tile(1, 16, 16));
        complete(&mut s, &ANSWER.replace("预览在左上角。", sensitive));
        assert!(s.narration.is_none());
        assert!(s.scene.follow.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn queued_motion_replaces_both_location_and_voice_before_first_emission() {
    let mut s = observing(POINT, tile(1, 16, 16));
    s.video.put(tile(2, 144, 80));
    deferred(&mut s);

    let result = examine(&mut s).await;
    let mut out = vec![];
    s.located(result, &mut out).unwrap();
    let mark = shown(&mut s, &out, "画面已变化，目标现在位于屏幕右下方。");
    assert_eq!(mark.points, [Point::new(144, 80), Point::new(167, 103)]);
    let mut jobs = JoinSet::new();
    s.watch_scene(&mut jobs);
    assert!(jobs.is_empty());
    assert!(!s.scene.take_voice_cut());
}

#[tokio::test(start_paused = true)]
async fn failed_match_reobserves_once_then_asks_instead_of_replaying_the_hint() {
    let mut s = observing(POINT, frame(1));
    let mut out = vec![];
    for seq in [2, 3] {
        s.frame(frame(seq));
        deferred(&mut s);
        s.located(checked(&s, None), &mut out).unwrap();
        if seq == 2 {
            assert!(out.is_empty() && s.narration.is_none());
            assert!(matches!(s.phase, Phase::NeedFrame(_)));
            assert!(matches!(s.request(), Some(Request::Vision { image, .. }) if image.seq == 2));
        }
    }
    lost(&mut s, &out);
}

#[tokio::test(start_paused = true)]
async fn expired_source_waits_for_new_evidence_even_when_pixels_match() {
    let mut s = observing(POINT, frame(1));
    advance(FRAME_TIMEOUT + Duration::from_millis(1)).await;
    assert!(complete(&mut s, ANSWER).is_empty());
    assert!(matches!(s.phase, Phase::NeedFrame(_)));
    assert!(s.request().is_none());
    s.frame(VideoFrame {
        jpeg: frame(1).jpeg,
        ..frame(2)
    });
    assert!(matches!(s.request(), Some(Request::Vision { image, .. }) if image.seq == 2));
    let out = complete(&mut s, ANSWER);
    shown(&mut s, &out, "预览在左上角。");
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_spoken_prefix_stays_cancelled_when_the_old_pixels_return() {
    let mut s = observing(EXPLAIN, frame(1));
    assert!(s.stream_explanation());
    s.scene.guard_speech();
    let mut jobs = JoinSet::new();
    s.frame(VideoFrame {
        jpeg: frame(1).jpeg,
        ..frame(2)
    });
    s.watch_scene(&mut jobs);
    assert!(s.scene.is_current(s.latest.as_ref().map(|(f, _)| f)));
    assert!(!s.scene.take_voice_cut());

    s.frame(frame(3));
    s.watch_scene(&mut jobs);
    assert!(s.scene.take_voice_cut());
    assert!(!s.scene.take_voice_cut());
    s.frame(VideoFrame {
        jpeg: frame(1).jpeg,
        ..frame(4)
    });
    assert!(!s.scene.is_current(s.latest.as_ref().map(|(f, _)| f)));
    let out = complete(&mut s, EXPLANATION);
    assert!(matches!(out.as_slice(), [
        ModelOutput::Text { text, is_final:true },
        ModelOutput::TurnDone { after_interrupt:Some(7) }
    ] if text.contains("已停止上一个画面")));
    assert!(s.narration.is_none() && matches!(s.phase, Phase::Idle));
    assert!(!s.scene.take_voice_cut());
    assert!(jobs.is_empty());
}

#[tokio::test(start_paused = true)]
async fn unmarked_narration_only_cuts_on_change_during_retention() {
    for expired in [false, true] {
        let mut s = observing(EXPLAIN, frame(1));
        let out = complete(&mut s, EXPLANATION);
        assert!(matches!(
            out.as_slice(),
            [
                ModelOutput::Text { is_final: true, .. },
                ModelOutput::TurnDone { .. }
            ]
        ));
        assert!(s.narration.take().is_some());
        assert_eq!(s.scene.deadline(), Some(Instant::now() + RETAIN));
        if expired {
            advance(RETAIN).await;
        }
        s.frame(frame(2));
        let mut jobs = JoinSet::new();
        s.watch_scene(&mut jobs);
        assert_eq!(s.scene.take_voice_cut(), !expired);
        assert!(!s.scene.take_voice_cut());
        assert!(s.scene.deadline().is_none() && jobs.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn idle_follow_replaces_one_mark_without_extending_its_lifetime_or_bypassing_rate_limit() {
    let mut s = observing(POINT, tile(1, 16, 16));
    let out = complete(&mut s, ANSWER);
    let original = shown(&mut s, &out, "预览在左上角。");
    let retire = Instant::now() + Duration::from_secs(1);
    let mut jobs = JoinSet::new();
    advance(Duration::from_millis(200)).await;
    s.frame(tile(2, 144, 80));
    s.phase = Phase::Listening;
    s.watch_scene(&mut jobs);
    assert!(jobs.is_empty());
    s.phase = Phase::Idle;
    s.watch_scene(&mut jobs);
    assert!(!s.scene.take_voice_cut());
    let mut updates = vec![];
    s.located(jobs.join_next().await.unwrap().unwrap(), &mut updates)
        .unwrap();
    assert!(matches!(updates.as_slice(), [
        ModelOutput::Annotation { annotation, after_interrupt: 7 }
    ] if annotation.id == original.id && annotation.ttl_ms == 800
        && annotation.points == [Point::new(144, 80), Point::new(167, 103)]));
    assert!(s.scene.take_voice_cut());
    assert!(!s.scene.take_voice_cut());

    // Unchanged pixels disarm the wakeup, but cannot reset the throttle.
    let due = Instant::now() + INTERVAL;
    s.frame(tile(3, 16, 16));
    s.watch_scene(&mut jobs);
    assert_eq!(s.scene.deadline(), Some(due));
    advance(INTERVAL / 2).await;
    s.frame(tile(4, 144, 80));
    s.watch_scene(&mut jobs);
    assert_eq!(s.scene.deadline(), Some(retire));
    s.frame(tile(5, 16, 16));
    s.watch_scene(&mut jobs);
    assert!(jobs.is_empty());
    assert_eq!(s.scene.deadline(), Some(due));
    advance(due - Instant::now()).await;
    s.watch_scene(&mut jobs);
    updates.clear();
    s.located(jobs.join_next().await.unwrap().unwrap(), &mut updates)
        .unwrap();
    assert!(matches!(updates.as_slice(), [
        ModelOutput::Annotation { annotation, after_interrupt: 7 }
    ] if annotation.id == original.id && annotation.points == original.points
        && Duration::from_millis(annotation.ttl_ms.into()) == retire - Instant::now()));
    assert!(!s.scene.take_voice_cut());
    advance(retire - Instant::now()).await;
    s.frame(tile(6, 144, 80));
    updates.clear();
    s.expire_scene(&mut updates).unwrap();
    assert!(
        matches!(&updates[..], [ModelOutput::Annotation { annotation: a, .. }]
        if a.kind == Kind::Clear && a.id == original.id)
    );
    s.watch_scene(&mut jobs);
    assert!(jobs.is_empty() && s.scene.deadline().is_none());
    assert_eq!((s.steps, s.next_id), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn stationary_follow_keeps_speaking_but_loss_clears_only_its_own_mark() {
    let mut s = observing(POINT, frame(1));
    let out = complete(&mut s, ANSWER);
    let mark = shown(&mut s, &out, "预览在左上角。");
    let mut updates = vec![];
    s.frame(frame(2));
    s.located(checked(&s, Some(mark.clone())), &mut updates)
        .unwrap();
    assert!(updates.is_empty());
    assert!(!s.scene.take_voice_cut());
    advance(INTERVAL).await;
    s.frame(frame(3));
    s.located(checked(&s, None), &mut updates).unwrap();
    assert!(matches!(updates.as_slice(), [
        ModelOutput::Annotation { annotation, after_interrupt: 7 }
    ] if annotation.kind == Kind::Clear && annotation.id == mark.id));
    assert!(s.scene.take_voice_cut());
    assert!(!s.scene.take_voice_cut());
    assert!(s.scene.deadline().is_none() && s.request().is_none());
    assert_eq!((s.steps, s.next_id), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn superseded_results_are_inert_and_only_three_local_rechecks_precede_reobservation() {
    let mut s = observing(POINT, tile(1, 16, 16));
    s.frame(tile(2, 144, 80));
    deferred(&mut s);
    let mut out = vec![];
    let mut obsolete = checked(&s, None);
    obsolete.revision -= 1;
    s.located(obsolete, &mut out).unwrap();
    assert!(out.is_empty() && matches!(s.phase, Phase::Thinking(_)));

    // Each match was plausible, but a new image arrived while it ran.
    for seq in 3..=6 {
        let result = examine(&mut s).await;
        assert!(result.observation.marks[0].is_some());
        s.video.put(if seq % 2 == 0 {
            tile(seq, 144, 80)
        } else {
            tile(seq, 16, 16)
        });
        s.located(result, &mut out).unwrap();
        assert!(out.is_empty() && s.narration.is_none());
        if seq < 6 {
            assert!(matches!(s.phase, Phase::Thinking(_)));
        }
    }
    assert!(matches!(s.phase, Phase::NeedFrame(_)));
    assert!(matches!(s.request(), Some(Request::Vision { image, .. }) if image.seq == 6));
    assert_eq!((s.steps, s.next_id), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn unchanged_but_expired_source_no_longer_authorizes_spoken_prefixes() {
    let mut s = observing(EXPLAIN, frame(1));
    let mut out = vec![];
    assert!(s.fresh_explanation());
    s.scene.guard_speech();
    let limit = Instant::now() + FRAME_TIMEOUT;
    assert_eq!(s.scene_deadline(), Some(limit));
    advance(FRAME_TIMEOUT).await;
    assert!(!s.fresh_explanation());
    s.expire_scene(&mut out).unwrap();
    assert!(s.scene.take_voice_cut());
    assert!(out.is_empty());
    assert!(s.scene_deadline().is_none());
}

#[tokio::test(start_paused = true)]
async fn an_unspoken_explanation_is_reobserved_and_a_lost_frame_cannot_hang_tracking() {
    let mut s = observing(EXPLAIN, frame(1));
    s.frame(frame(2));
    assert!(complete(&mut s, EXPLANATION).is_empty());
    assert!(matches!(s.phase, Phase::NeedFrame(_)));
    assert!(s.scene.retried);
    for lost in [true, false] {
        let mut s = observing(POINT, frame(1));
        s.frame(frame(2));
        deferred(&mut s);
        if lost {
            s.latest = None;
        } else {
            advance(Duration::from_secs(4)).await;
        }
        s.expire_scene(&mut vec![]).unwrap();
        assert!(matches!(s.phase, Phase::NeedFrame(_)));
        assert!(s.scene.examining.is_none());
        assert!(s.scene_deadline().is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn a_permanent_mark_has_a_bounded_lease_and_only_its_own_id_is_cleared() {
    let mut s = observing(POINT, frame(1));
    let out = complete(&mut s, &ANSWER.replace("1000", "0"));
    let mark = shown(&mut s, &out, "预览在左上角。");
    advance(RETAIN).await;
    s.frame(VideoFrame {
        jpeg: frame(1).jpeg,
        ..frame(2)
    });
    let mut clears = vec![];
    s.expire_scene(&mut clears).unwrap();
    s.expire_scene(&mut clears).unwrap();
    assert!(
        matches!(&clears[..], [ModelOutput::Annotation{annotation:a,..}] if a.id==mark.id && a.kind==Kind::Clear)
    );
}

const PAIR: &str = r##"{"text":"预览在左上角，保存按钮位于右下角。","annotations":[
    {"kind":"highlight","points":[{"x":16,"y":16},{"x":39,"y":39}],"ttl_ms":1100,"color":"#126CF3"},
    {"kind":"circle","points":[{"x":144,"y":80},{"x":167,"y":103}],"ttl_ms":2300,"color":"#FF0077"}
]}"##;
const BOTH: &str = "请圈出预览和保存按钮";

// Two visually distinct controls and a small animated indicator. Alignment
// stays fixed so the tests can check the exact point order and remaining TTL.
fn board(seq: u32, dark: &[(u32, u32)], blue: (u32, u32), cover: bool, panel: bool) -> VideoFrame {
    let raw = RawFrame::solid(256, 160, [240; 3]);
    let mut rgb = raw.to_rgb_scaled(raw.size());
    let mut fill = |x, y, w, h, ink| {
        for row in y..y + h {
            for col in x..x + w {
                rgb.get_pixel_mut(col, row).0 = ink;
            }
        }
    };
    for &(x, y) in dark {
        fill(x, y, 24, 24, [24; 3]);
    }
    fill(blue.0, blue.1, 24, 24, [20, 128, 220]);
    if cover {
        fill(dark[0].0 + 3, dark[0].1 + 3, 15, 15, [240; 3]);
    }
    if panel {
        fill(192, 8, 56, 104, [85; 3]);
    }
    fill(8 * (seq % 24), 144, 6, 6, [50; 3]);
    VideoFrame {
        width: 256,
        height: 160,
        jpeg: encode_jpeg(&rgb, 90),
        ..frame(seq)
    }
}

fn original(seq: u32) -> VideoFrame {
    board(seq, &[(16, 16)], (144, 80), false, false)
}

fn relocated(seq: u32) -> VideoFrame {
    board(seq, &[(152, 32)], (32, 96), false, false)
}

fn annotations(out: &[ModelOutput]) -> Vec<&Annotation> {
    out.iter()
        .map(|o| match o {
            ModelOutput::Annotation {
                annotation,
                after_interrupt: 7,
            } => annotation,
            _ => panic!("tracking emitted a non-overlay event"),
        })
        .collect()
}

fn pair() -> (Session, [Annotation; 2]) {
    let mut s = observing(BOTH, original(1));
    let out = complete(&mut s, PAIR);
    assert_eq!(out.len(), 4);
    let marks = annotations(&out[..2]);
    assert_ne!(marks[0].id, marks[1].id);
    for a in &marks {
        let id = a.id.strip_prefix(TRACKED_MARK_PREFIX).unwrap();
        assert_ne!(id.parse::<u64>().unwrap(), 0);
        assert!(!id.starts_with('0'));
    }
    assert!(s.narration.take().is_some());
    assert!(matches!(s.phase, Phase::Idle));
    (s, [marks[0].clone(), marks[1].clone()])
}

#[tokio::test(start_paused = true)]
async fn two_targets_move_independently_without_rearming_or_requesting_vision() {
    let (mut s, [a, b]) = pair();
    let source = s.latest.as_ref().unwrap().0.clone();
    let mut out = vec![];
    advance(Duration::from_millis(200)).await;
    s.frame(relocated(2));
    let result = examine(&mut s).await;
    s.located(result, &mut out).unwrap();
    let updates = annotations(&out);
    assert_eq!(updates.len(), 2);
    assert_eq!(
        updates[0].points,
        [Point::new(152, 32), Point::new(175, 55)]
    );
    assert_eq!(updates[1].points, [Point::new(32, 96), Point::new(55, 119)]);
    for (m, initial) in updates.iter().zip([&a, &b]) {
        assert_eq!(m.id, initial.id);
        assert_eq!(m.kind, initial.kind);
        assert_eq!(m.color, initial.color);
        assert_eq!(m.ttl_ms, initial.ttl_ms - 200);
    }
    assert!(s.scene.take_voice_cut());
    assert!(!s.scene.take_voice_cut());
    assert_eq!(*source, original(1));
    let reference = s.scene.prepared.clone().unwrap();
    advance(INTERVAL).await;
    s.frame(board(3, &[(152, 32)], (72, 64), false, false));
    let result = examine(&mut s).await;
    assert!(Arc::ptr_eq(&reference, result.prepared.as_ref().unwrap()));
    out.clear();
    s.located(result, &mut out).unwrap();
    let updates = annotations(&out);
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].id, b.id);
    assert_eq!(updates[0].points[0], Point::new(72, 64));
    assert!(!s.scene.take_voice_cut());
    assert!(s.request().is_none());
    assert_eq!((s.steps, s.next_id), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn repeated_background_motion_needs_a_verified_latest_frame_before_first_emission() {
    let mut s = observing(BOTH, original(1));
    s.frame(relocated(2));
    assert!(complete(&mut s, PAIR).is_empty());
    let mut out = vec![];
    // Outrun the old three-retry limit. Stable anchors are useful across
    // frames, but not a licence to display a result for a superseded one.
    for seq in 3..=9 {
        let result = examine(&mut s).await;
        assert_eq!(result.checked.seq, seq - 1);
        s.video.put(relocated(seq));
        s.located(result, &mut out).unwrap();
        assert!(out.is_empty() && s.narration.is_none());
        assert!(matches!(s.phase, Phase::Thinking(_)));
        assert!(s.request().is_none());
    }
    let result = examine(&mut s).await;
    assert_eq!(result.checked.seq, 9);
    s.located(result, &mut out).unwrap();
    let marks = annotations(&out[..2]);
    assert_eq!(marks[0].points[0], Point::new(152, 32));
    assert_eq!(marks[1].points[0], Point::new(32, 96));
    assert!(matches!(&out[2..],[ModelOutput::Text{text,is_final:true},
        ModelOutput::TurnDone{after_interrupt:Some(7)}] if text == "画面已变化，已重新标出这些目标。"));
    assert_eq!(
        s.narration.take().as_deref(),
        Some("画面已变化，已重新标出这些目标。")
    );
    assert!(matches!(s.phase, Phase::Idle));
    assert!(!s.scene.retried);
}

#[tokio::test(start_paused = true)]
async fn ambiguous_or_occluded_sibling_is_cleared_once_and_never_reacquired() {
    for covered in [false, true] {
        let (mut s, [a, b]) = pair();
        let dark: &[(u32, u32)] = if covered {
            &[(152, 32)]
        } else {
            &[(152, 32), (64, 32)]
        };
        s.frame(board(2, dark, (32, 96), covered, false));
        let mut out = vec![];
        let result = examine(&mut s).await;
        s.located(result, &mut out).unwrap();
        let marks = annotations(&out);
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[0].id, a.id);
        assert_eq!(marks[0].kind, Kind::Clear);
        assert_eq!(marks[1].id, b.id);
        assert_eq!(marks[1].points[0], Point::new(32, 96));
        assert!(s.scene.take_voice_cut());
        advance(INTERVAL).await;
        s.frame(original(3));
        let result = examine(&mut s).await;
        out.clear();
        s.located(result, &mut out).unwrap();
        let marks = annotations(&out);
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].id, b.id);
        assert_eq!(marks[0].points, b.points);
        assert!(!s.scene.take_voice_cut());
        assert!(s.request().is_none() && !s.scene.retried);
    }
}

#[tokio::test(start_paused = true)]
async fn expiry_during_a_search_does_not_shift_slots_or_revive_a_target() {
    let (mut s, [a, b]) = pair();
    let mut out = vec![];
    advance(Duration::from_millis(1000)).await;
    s.frame(relocated(2));
    let result = examine(&mut s).await;
    advance(Duration::from_millis(150)).await;
    s.expire_scene(&mut out).unwrap();
    s.located(result, &mut out).unwrap();
    let updates = annotations(&out);
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0].id, a.id);
    assert_eq!(updates[0].kind, Kind::Clear);
    assert_eq!(updates[1].id, b.id);
    assert_eq!(updates[1].points[0], Point::new(32, 96));
    assert_eq!(updates[1].ttl_ms, 1150);
    out.clear();
    advance(Duration::from_millis(1150)).await;
    s.expire_scene(&mut out).unwrap();
    assert!(matches!(&annotations(&out)[..],[m] if m.kind == Kind::Clear && m.id == b.id));
    assert!(s.scene.prepared.is_none() && s.scene.deadline().is_none());
    assert!(s.request().is_none());
}

#[tokio::test(start_paused = true)]
async fn stationary_targets_do_not_authorize_stale_narration_after_a_panel_change() {
    let (mut s, _) = pair();
    let mut out = vec![];
    for seq in 2..6 {
        advance(INTERVAL).await;
        s.frame(board(seq, &[(16, 16)], (144, 80), false, seq >= 4));
        let result = examine(&mut s).await;
        s.located(result, &mut out).unwrap();
        assert!(out.is_empty() && s.request().is_none());
        assert_eq!(s.scene.take_voice_cut(), seq == 4);
        assert!(!s.scene.take_voice_cut());
        assert_eq!(s.scene.follow.as_ref().unwrap().targets.len(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn timeout_or_reset_retires_the_whole_group_and_disarms_the_late_worker() {
    for timeout in [false, true] {
        let (mut s, [a, b]) = pair();
        let mut out = vec![];
        s.frame(relocated(2));
        let result = examine(&mut s).await;
        if timeout {
            advance(VERIFY_TIMEOUT).await;
            s.expire_scene(&mut out).unwrap();
            assert!(s.scene.take_voice_cut());
        } else {
            s.scene.reset(s.interrupt, &mut out);
        }
        let marks = annotations(&out);
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[0].id, a.id);
        assert_eq!(marks[1].id, b.id);
        assert!(marks.iter().all(|m| m.kind == Kind::Clear));
        out.clear();
        s.located(result, &mut out).unwrap();
        let mut jobs = JoinSet::new();
        s.watch_scene(&mut jobs);
        assert!(jobs.is_empty() && out.is_empty());
        assert!(s.scene.deadline().is_none() && s.request().is_none());
        assert!(s.scene.prepared.is_none() && s.scene.observing.is_none());
    }
}

#[test]
fn the_second_same_named_label_is_not_a_persistent_identity() {
    let line = |x, confidence| kotodama_ocr::Line {
        text: "保存".into(),
        x,
        y: 20,
        w: 36,
        h: 18,
        confidence,
    };
    assert!(worker::label("圈出保存", &[line(20, 0.95)]).is_some());
    for confidence in [0.45, 0.95] {
        let labels = [line(20, confidence), line(140, 0.95)];
        assert!(worker::label("圈出第二个保存", &labels).is_none());
        assert!(worker::label("圈出保存", &labels).is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn a_partially_hidden_target_cannot_jump_to_a_new_unobstructed_copy() {
    let (mut s, [a, b]) = pair();
    s.frame(relocated(2));
    let mut out = vec![];
    let result = examine(&mut s).await;
    s.located(result, &mut out).unwrap();
    advance(INTERVAL).await;
    // The previously verified target is now partly obscured. A new copy
    // elsewhere is the only unobstructed match, not proof of a move.
    s.frame(board(3, &[(152, 32), (88, 72)], (32, 96), true, false));
    let result = examine(&mut s).await;
    out.clear();
    s.located(result, &mut out).unwrap();
    let updates = annotations(&out);
    assert!(
        matches!(&updates[..],[m] if m.id==a.id && m.kind==Kind::Clear),
        "{updates:?}"
    );
    assert_eq!(s.scene.follow.as_ref().unwrap().targets[0].last.id, b.id);
    assert!(s.request().is_none());
}

#[test]
fn frames_arriving_while_a_worker_is_busy_replace_the_pending_image() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    rt.block_on(async {
        tokio::time::pause();
        let (mut s, [a, b]) = pair();
        // Hold the only blocking slot until the frame burst has arrived.
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (tx, rx) = std::sync::mpsc::channel();
        let gate = tokio::task::spawn_blocking(move || {
            started_tx.send(()).unwrap();
            rx.recv().unwrap();
        });
        started_rx.await.unwrap();
        let mut jobs = JoinSet::new();
        for seq in 2..=12 {
            if seq < 12 {
                s.frame(original(seq));
            } else {
                s.frame(relocated(seq));
            }
            s.watch_scene(&mut jobs);
            assert_eq!(jobs.len(), 1);
        }
        tx.send(()).unwrap();
        gate.await.unwrap();
        let result = jobs.join_next().await.unwrap().unwrap();
        assert_eq!(result.checked.seq, 12);
        let mut out = vec![];
        s.located(result, &mut out).unwrap();
        let updates = annotations(&out);
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].id, a.id);
        assert_eq!(updates[1].id, b.id);
        s.watch_scene(&mut jobs);
        assert!(jobs.is_empty() && s.request().is_none());
    });
}

#[tokio::test(start_paused = true)]
async fn a_late_duplicate_invalidates_the_unpublished_group_without_replaying_any_caption() {
    let mut s = observing(BOTH, original(1));
    s.frame(relocated(2));
    assert!(complete(&mut s, PAIR).is_empty());
    let mut out = vec![];
    let result = examine(&mut s).await;
    s.video
        .put(board(3, &[(152, 32), (88, 72)], (32, 96), false, false));
    s.located(result, &mut out).unwrap();
    assert!(out.is_empty() && s.narration.is_none());
    let result = examine(&mut s).await;
    s.located(result, &mut out).unwrap();
    assert!(out.is_empty() && s.narration.is_none() && s.scene.follow.is_none());
    assert!(matches!(s.request(), Some(Request::Vision{image,..}) if image.seq == 3));
    s.frame(board(4, &[(152, 32), (88, 72)], (32, 96), false, false));
    assert!(complete(&mut s, PAIR).is_empty());
    let result = examine(&mut s).await;
    s.located(result, &mut out).unwrap();
    lost(&mut s, &out);
}

#[tokio::test(start_paused = true)]
async fn private_mixed_and_over_budget_replies_never_arm_idle_tracking() {
    for mode in 0..5 {
        let mut s = observing(BOTH, original(1));
        let mut reply = Reply::parse(PAIR, s.size, true).unwrap();
        match mode {
            0 => reply.annotations[0].text = "验证码".into(),
            1 => reply.annotations[1].id = "api_key".into(),
            2 => reply.annotations[0] = Annotation::default(),
            3 => reply.annotations = vec![reply.annotations[0].clone(); tracking::MAX_TARGETS + 1],
            _ => {
                for m in &mut reply.annotations {
                    m.id = "replacement".into()
                }
            }
        }
        let mut out = vec![];
        s.present(1, reply, &mut out).unwrap();
        assert!(s.scene.follow.is_none() && s.scene.source.is_none());
        assert!(out.iter().all(
            |item| !matches!(item,ModelOutput::Annotation{annotation:a,..}
            if a.id.starts_with(TRACKED_MARK_PREFIX))
        ));
        s.frame(relocated(2));
        let mut jobs = JoinSet::new();
        s.watch_scene(&mut jobs);
        assert!(jobs.is_empty() && s.scene.prepared.is_none() && s.request().is_none());
        assert_eq!((s.steps, s.next_id), (0, 0));
    }
}

#[tokio::test(start_paused = true)]
async fn a_newer_frame_cannot_restore_identity_after_evidence_of_a_duplicate() {
    let (mut s, [a, b]) = pair();
    let mut out = vec![];
    s.frame(board(2, &[(16, 16), (152, 32)], (144, 80), false, false));
    let result = examine(&mut s).await;
    // Only the new copy survived, so even the next full scan would find it
    // unique. Losing the ambiguity evidence here would silently switch IDs.
    s.video.put(relocated(3));
    s.located(result, &mut out).unwrap();
    assert!(matches!(&annotations(&out)[..],[m] if m.id==a.id && m.kind==Kind::Clear));
    assert!(s.scene.take_voice_cut());
    out.clear();
    let result = examine(&mut s).await;
    s.located(result, &mut out).unwrap();
    assert!(matches!(&annotations(&out)[..],[m] if m.id==b.id && m.points[0]==Point::new(32,96)));
    assert!(s.request().is_none());
}

// A long caption and two short ones rotate through the same three slots.
// Generate the bounds from the layout, independently of the tracker.
#[tokio::test(start_paused = true)]
async fn a_wide_caption_follows_both_short_siblings_through_a_full_rotation() {
    let render = |seq: u32, rotation: u32| {
        let pitch = 256;
        let raw = RawFrame::solid(3 * pitch, pitch, [245; 3]);
        let mut rgb = raw.to_rgb_scaled(raw.size());
        let mut marks = Vec::new();
        for (slot, (letters, ink)) in [(5, [26; 3]), (3, [20, 130, 218]), (3, [175, 30, 70])]
            .into_iter()
            .enumerate()
        {
            let x = (slot as u32 + rotation) % 3 * pitch + pitch / 2;
            let y = pitch / 2 + (rotation % 2) * 37;
            let half = (letters * 32 + 24) / 2;
            let height = 48;
            for i in 0..letters {
                let mid = x + i * 32 - (letters / 2) * 32;
                for row in y - 10..y + 10 {
                    for col in mid - 8..mid + 8 {
                        rgb.get_pixel_mut(col, row).0 = if mid == x { ink } else { [115; 3] };
                    }
                }
            }
            marks.push(Annotation {
                kind: Kind::Circle,
                points: vec![
                    Point::new((x - half) as i32, (y - height / 2) as i32),
                    Point::new((x + half - 1) as i32, (y + height / 2 - 1) as i32),
                ],
                ttl_ms: 5000,
                ..Default::default()
            });
        }
        (
            VideoFrame {
                width: raw.width as u16,
                height: raw.height as u16,
                jpeg: encode_jpeg(&rgb, 88),
                ..frame(seq)
            },
            marks,
        )
    };
    let (image, initial) = render(1, 0);
    let mut s = observing(BOTH, image);
    let payload = serde_json::json!({"text":"已标出。", "annotations": initial});
    let first = complete(&mut s, &payload.to_string());
    let shown = annotations(&first[..initial.len()]);
    for (i, rotation) in [1, 2, 0].into_iter().enumerate() {
        advance(Duration::from_millis(300)).await;
        let (image, expected) = render(i as u32 + 2, rotation);
        s.frame(image);
        let result = examine(&mut s).await;
        let mut out = vec![];
        s.located(result, &mut out).unwrap();
        let updates = annotations(&out);
        assert_eq!(updates.len(), shown.len());
        for ((mark, old), target) in updates.iter().zip(&shown).zip(expected) {
            assert_eq!(mark.id, old.id);
            assert_eq!(mark.kind, Kind::Circle);
            assert_eq!(mark.points, target.points);
            assert_eq!(mark.ttl_ms, old.ttl_ms - 300 * (i as u32 + 1));
        }
        assert!(s.request().is_none());
    }
}
