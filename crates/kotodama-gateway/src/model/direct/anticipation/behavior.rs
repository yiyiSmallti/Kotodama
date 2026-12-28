//! Drive the same speech, request and reply boundaries as the direct loop.
//! A joined worker's result can be delivered on either side of the final.
use super::super::{
    checks::Decision,
    tests::{frame, session},
};
use super::*;
use kotodama_proto::ModelInput;
use tokio::{task::JoinSet, time::advance};

const POINT: &str = "请圈出预览按钮";
const FINAL: &str = "请圈出预览按钮，并告诉我它在屏幕上的具体位置。";
const CLICK: &str = "请点击预览按钮";
const ANSWER: &str = r#"{"text":"预览在左上角。","annotations":[{"kind":"circle","points":[{"x":20,"y":30},{"x":90,"y":65}]}]}"#;

fn listening() -> Session {
    let mut s = session();
    s.dialogue.instructions.clear();
    s.flash = true;
    s.speech_prefetch = true;
    s.strict_frame = true;
    s.control(ModelInput::SpeechStart { ts_us: 1 }, &mut vec![])
        .unwrap();
    s.frame(frame(1));
    s
}

fn transcript(s: &mut Session, planner: &mut Planner, text: &str) {
    let prior = s.revision;
    let mut out = vec![];
    // Local dictation finishes without an uploaded recording.
    s.begin_transcription(Ok(None)).unwrap();
    s.speech.clear();
    s.transcript(text.to_owned(), Some(0.98), &mut out).unwrap();
    assert!(matches!(out.first(), Some(ModelOutput::UserTranscript {
        text: heard, is_final: true
    }) if heard == text));
    planner.revision(s, prior, &out);
}

async fn launch(
    s: &Session,
    planner: &mut Planner,
    caption: &str,
    service: Service,
) -> (u64, Outcome<Decision>) {
    planner.partial(s, caption);
    assert_eq!(planner.deadline(), Some(Instant::now() + SETTLE));
    advance(SETTLE).await;
    let mut jobs = JoinSet::new();
    planner.launch(s, &service, &mut jobs);
    let (ticket, cost, reply) = jobs.join_next().await.expect("one draft").unwrap();
    let Ticket::Draft(generation) = ticket else {
        panic!("partial was authorized")
    };
    assert_eq!(generation, s.revision);
    assert_eq!(cost, [17]);
    assert!(jobs.is_empty());
    (generation, reply)
}

async fn point_draft(s: &Session, planner: &mut Planner) -> (u64, Outcome<Decision>) {
    launch(
        s,
        planner,
        POINT,
        Arc::new(|request, live, usage| {
            let Request::Vision {
                system,
                user,
                image,
                ..
            } = request
            else {
                panic!("expected vision")
            };
            assert!(live.upgrade().is_some());
            assert!(system.contains("Teaching only"));
            let goal: serde_json::Value = serde_json::from_str(&user).unwrap();
            assert_eq!(goal["goal"], FINAL);
            assert!(goal["previous_turn_for_reference_only"].is_null());
            assert_eq!(image.seq, 1);
            assert!(!usage.wants_stream());
            usage.push(17);
            Ok(ANSWER.into())
        }),
    )
    .await
}

fn finish_point(s: &mut Session, reply: String) {
    let mut out = vec![];
    assert!(s.complete(reply, &mut out).unwrap().is_none());
    assert!(matches!(out.as_slice(), [
        ModelOutput::Annotation { annotation, .. },
        ModelOutput::Text { text, is_final: true },
        ModelOutput::TurnDone { .. }
    ] if annotation.kind == AnnotationKind::Circle && text == "预览在左上角。"));
    assert_eq!((s.steps, s.next_id), (0, 0));
    assert!(matches!(s.phase, Phase::Idle));
}

async fn no_launch(s: &Session, planner: &mut Planner, reason: &str) {
    advance(SETTLE).await;
    let mut jobs = JoinSet::new();
    let service: Service = Arc::new(|_, _, _| panic!("unexpected prefetch"));
    planner.launch(s, &service, &mut jobs);
    assert!(jobs.is_empty(), "{reason}");
    assert!(planner.deadline().is_none());
}

async fn no_job(s: &Session, caption: &str) {
    let mut planner = Planner::default();
    planner.partial(s, caption);
    no_launch(s, &mut planner, caption).await;
}

#[tokio::test(start_paused = true)]
async fn privacy_modal_and_output_constraints_cancel_an_armed_request() {
    for caption in [
        "请圈出验证码按钮",
        "请圈出密码按钮",
        "请点击确认按钮",
        "请点击同意按钮",
        "请点击提交按钮",
        "请点击删除按钮",
        "请点击预览按钮，等我确认",
        "请圈出预览按钮，只用文字回答",
        "请圈出静音按钮",
    ] {
        let s = listening();
        let mut planner = Planner::default();
        planner.partial(&s, POINT);
        assert!(planner.deadline().is_some());
        planner.partial(&s, caption);
        no_launch(&s, &mut planner, caption).await;
    }
}

#[tokio::test(start_paused = true)]
async fn only_opted_in_idle_flash_turns_can_spend_a_request() {
    let mut s = listening();
    s.speech_prefetch = false;
    no_job(&s, POINT).await;
    s.speech_prefetch = true;
    s.flash = false;
    no_job(&s, POINT).await;
    s.flash = true;
    s.dialogue.instructions = "Only use the staging desktop".into();
    no_job(&s, POINT).await;
    s.dialogue.instructions.clear();
    s.speed = ModelSpeed::Thorough;
    no_job(&s, POINT).await;
    s.speed = ModelSpeed::Balanced;
    s.teaching = true;
    no_job(&s, CLICK).await;

    let mut s = listening();
    s.typed("帮我打开日历", None, &mut vec![]).unwrap();
    s.control(ModelInput::SpeechStart { ts_us: 2 }, &mut vec![])
        .unwrap();
    assert!(s.continuing);
    no_job(&s, POINT).await;
    s.typed("暂停", None, &mut vec![]).unwrap();
    s.control(ModelInput::SpeechStart { ts_us: 3 }, &mut vec![])
        .unwrap();
    s.frame(frame(2));
    assert!(s.resumable && !s.continuing);
    no_job(&s, POINT).await;
    s.interrupt("user_stop", 1);
    s.control(ModelInput::SpeechStart { ts_us: 4 }, &mut vec![])
        .unwrap();
    s.frame(frame(3));
    assert!(!s.resumable && !s.continuing);
    no_job(&s, POINT).await;
}

#[tokio::test(start_paused = true)]
async fn stable_names_keep_their_deadline_but_old_frames_cannot_launch() {
    let s = listening();
    let mut p = Planner::default();
    p.partial(&s, "请圈出预览");
    let due = p.deadline().unwrap();
    advance(SETTLE / 2).await;
    p.partial(&s, POINT);
    assert_eq!(p.deadline(), Some(due));
    p.partial(&s, "请圈出设置按钮");
    assert!(p.deadline().unwrap() > due);
    advance(Duration::from_secs(3)).await;
    no_launch(&s, &mut p, "stale frame").await;
}

#[tokio::test(start_paused = true)]
async fn a_settled_caption_must_not_compete_with_other_work_or_outlive_listening() {
    let mut s = listening();
    let mut p = Planner::default();
    p.partial(&s, POINT);
    assert!(p.deadline().is_some());
    let mut jobs = JoinSet::new();
    jobs.spawn(std::future::pending::<DecisionJob>());
    advance(SETTLE).await;
    let service: Service = Arc::new(|_, _, _| panic!("concurrent prefetch"));
    p.launch(&s, &service, &mut jobs);
    assert_eq!(jobs.len(), 1);
    assert!(p.deadline().is_none());
    drop(jobs);

    let mut p = Planner::default();
    p.partial(&s, POINT);
    assert!(p.deadline().is_some());
    s.begin_transcription(Ok(None)).unwrap();
    no_launch(&s, &mut p, "speech already ended").await;
}

#[tokio::test(start_paused = true)]
async fn early_answer_is_silent_until_a_matching_spoken_final_then_consumed_once() {
    let mut s = listening();
    let mut p = Planner::default();
    let (id, reply) = point_draft(&s, &mut p).await;
    assert_eq!(p.returned(id, &reply), None);
    assert!(matches!(s.phase, Phase::Listening));
    assert!(s.request().is_none());
    assert!(!s.continuing && s.dialogue.latest_request().is_empty());
    assert_eq!((s.steps, s.next_id), (0, 0));
    p.partial(&s, "请圈出预览按钮，并告诉我");
    p.partial(&s, FINAL);
    assert!(p.deadline().is_none());

    transcript(&mut s, &mut p, FINAL);
    assert!(s.dialogue.guidance);
    s.frame(VideoFrame {
        jpeg: frame(1).jpeg,
        ..frame(2)
    });
    let request = s.request().unwrap();
    assert!(matches!(s.phase, Phase::Thinking(2)));
    let Use::Ready(_, answer) = p.adopt(&s, &request) else {
        panic!("missed identical pixels")
    };
    assert!(matches!(p.adopt(&s, &request), Use::Fresh));
    finish_point(&mut s, answer);
}

#[tokio::test(start_paused = true)]
async fn click_proposal_cannot_act_or_survive_a_retraction_even_if_the_words_return() {
    let mut s = listening();
    let mut p = Planner::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let (id, reply) = launch(
        &s,
        &mut p,
        CLICK,
        Arc::new(move |_, live, usage| {
            tx.try_send(live.clone()).unwrap();
            usage.push(17);
            Ok(r#"{"intent":"navigate","action":{"type":"click","at":{"x":50,"y":45}}}"#.into())
        }),
    )
    .await;
    let live = rx.try_recv().unwrap();
    assert!(live.upgrade().is_some());
    assert_eq!(p.returned(id, &reply), None);
    assert!(s.request().is_none());
    assert!(s.dialogue.latest_request().is_empty());
    assert_eq!((s.steps, s.next_id), (0, 0));
    p.partial(&s, "请点击预览按钮，等一下");
    assert!(live.upgrade().is_none());
    p.partial(&s, CLICK);
    assert!(p.deadline().is_none());
    transcript(&mut s, &mut p, CLICK);
    let request = s.request().unwrap();
    assert!(matches!(p.adopt(&s, &request), Use::Fresh));
}

#[tokio::test(start_paused = true)]
async fn typed_replacement_different_target_changed_image_preferences_and_expiry_miss() {
    for change in ["typed", "target", "image", "speed", "teaching", "expired"] {
        let mut s = listening();
        let mut p = Planner::default();
        let (id, reply) = point_draft(&s, &mut p).await;
        assert_eq!(p.returned(id, &reply), None);
        if change == "typed" {
            let mut out = vec![];
            s.typed(FINAL, None, &mut out).unwrap();
            assert!(out.is_empty());
            p.revision(&s, id, &out);
        } else {
            let text = if change == "target" {
                "请圈出设置按钮"
            } else {
                FINAL
            };
            transcript(&mut s, &mut p, text);
        }
        match change {
            "image" => s.frame(frame(2)),
            "speed" | "teaching" => s
                .control(
                    ModelInput::Preferences {
                        teaching: change == "teaching",
                        model_speed: if change == "speed" {
                            ModelSpeed::Fast
                        } else {
                            ModelSpeed::Balanced
                        },
                    },
                    &mut vec![],
                )
                .unwrap(),
            "expired" => {
                advance(LIFETIME + Duration::from_millis(1)).await;
                s.frame(VideoFrame {
                    jpeg: frame(1).jpeg,
                    ..frame(2)
                });
            }
            _ => {}
        }
        let request = s.request().unwrap();
        assert!(matches!(p.adopt(&s, &request), Use::Fresh), "{change}");
    }
}

#[tokio::test(start_paused = true)]
async fn pending_reply_belongs_only_to_the_admitted_revision_and_stop_revokes_it() {
    for stop in [false, true] {
        let mut s = listening();
        let mut p = Planner::default();
        let (id, reply) = point_draft(&s, &mut p).await;
        transcript(&mut s, &mut p, FINAL);
        let request = s.request().unwrap();
        assert!(matches!(p.adopt(&s, &request), Use::Pending));
        let admitted = s.revision;
        assert_ne!(id, admitted);
        assert_eq!(p.returned(admitted, &reply), None);
        if stop {
            s.interrupt("user_stop", 1);
            p.revision(&s, admitted, &[]);
            assert_eq!(p.returned(id, &reply), None);
            assert!(matches!(s.phase, Phase::Idle));
        } else {
            assert_eq!(p.returned(id, &reply), Some(admitted));
            assert_eq!(p.returned(id, &reply), None);
            let Ok(Decision::Text(answer)) = reply else {
                panic!("expected text")
            };
            finish_point(&mut s, answer);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn billed_failure_forbids_compatibility_retry_and_another_partial_but_allows_final() {
    let mut s = listening();
    let mut p = Planner::default();
    let (id, reply) = launch(
        &s,
        &mut p,
        POINT,
        Arc::new(|_, _, usage| {
            usage.push(17);
            usage.before_retry()?;
            panic!("provisional retry was allowed")
        }),
    )
    .await;
    assert!(reply.is_err());
    assert_eq!(p.returned(id, &reply), None);
    p.partial(&s, "请圈出设置按钮");
    assert!(p.deadline().is_none());
    transcript(&mut s, &mut p, FINAL);
    let request = s.request().unwrap();
    assert!(matches!(p.adopt(&s, &request), Use::Fresh));
}

#[tokio::test(start_paused = true)]
async fn admitted_read_only_question_keeps_one_request_on_slow_identical_frames() {
    let mut s = listening();
    let mut p = Planner::default();
    let (id, reply) = point_draft(&s, &mut p).await;
    transcript(&mut s, &mut p, FINAL);
    let request = s.request().unwrap();
    assert!(matches!(p.adopt(&s, &request), Use::Pending));
    for seq in 2..=4 {
        advance(Duration::from_secs(8)).await;
        s.frame(VideoFrame {
            jpeg: frame(1).jpeg,
            ..frame(seq)
        });
        p.revalidate(&mut s);
        assert_eq!(
            p.expires(&s),
            Some(Instant::now() + super::super::FRAME_TIMEOUT)
        );
        assert!(matches!(s.phase, Phase::Thinking(_)));
        assert!(s.request().is_none());
    }
    assert_eq!(p.returned(id, &reply), Some(s.revision));
    assert_eq!(p.returned(id, &reply), None);
}

#[tokio::test(start_paused = true)]
async fn even_an_adopted_click_expires_despite_new_identical_frames() {
    let mut s = listening();
    let mut p = Planner::default();
    let (id, reply) = launch(
        &s,
        &mut p,
        CLICK,
        Arc::new(|_, _, usage| {
            usage.push(17);
            Ok(r#"{"intent":"navigate","action":{"type":"click","at":{"x":50,"y":45}}}"#.into())
        }),
    )
    .await;
    transcript(&mut s, &mut p, CLICK);
    let request = s.request().unwrap();
    assert!(matches!(p.adopt(&s, &request), Use::Pending));
    advance(LIFETIME).await;
    s.frame(VideoFrame {
        jpeg: frame(1).jpeg,
        ..frame(2)
    });
    p.revalidate(&mut s);
    assert_eq!(p.returned(id, &reply), None);
    assert!(matches!(s.phase, Phase::NeedFrame(_)));
    assert_eq!(s.steps, 0);
}

#[tokio::test(start_paused = true)]
async fn even_an_adopted_question_is_revoked_on_stale_or_changed_frame() {
    for expires in [false, true] {
        let mut s = listening();
        let mut p = Planner::default();
        let (id, reply) = point_draft(&s, &mut p).await;
        transcript(&mut s, &mut p, FINAL);
        let request = s.request().unwrap();
        assert!(matches!(p.adopt(&s, &request), Use::Pending));
        p.revalidate(&mut s);
        assert!(matches!(s.phase, Phase::Thinking(_)));
        if expires {
            advance(super::super::FRAME_TIMEOUT).await;
        } else {
            s.frame(frame(2));
        }
        p.revalidate(&mut s);
        s.frame(VideoFrame {
            jpeg: frame(1).jpeg,
            ..frame(3)
        });
        assert!(p.expires(&s).is_none());
        assert_eq!(p.returned(id, &reply), None);
        assert!(matches!(s.phase, Phase::NeedFrame(_)));
        assert_eq!(s.steps, 0);
    }
}

#[tokio::test(start_paused = true)]
async fn prediction_needs_current_mode_and_explicit_unambiguous_permission() {
    let mut s = listening();
    let mut p = Planner::default();
    p.partial(&s, POINT);
    s.speed = ModelSpeed::Thorough;
    no_launch(&s, &mut p, "mode changed").await;
    s.speed = ModelSpeed::Balanced;
    s.strict_frame = false;
    no_job(&s, CLICK).await;
    s.strict_frame = true;
    for unsafe_text in [
        "请点击预览按钮？",
        "点击预览按钮?",
        "请点击付 款按钮",
        "请点击预览按钮 ，",
        "请点击清空按钮",
    ] {
        assert!(Candidate::parse(unsafe_text).is_none(), "{unsafe_text}");
    }
    p.partial(&s, "请点击预览按钮 ，");
    assert!(p.deadline().is_some());
    assert_eq!(
        Candidate::parse("请点击预览按钮 ，谢谢。"),
        Candidate::parse(CLICK)
    );
}

#[test]
fn one_requested_click_ends_on_its_receipt_even_when_the_same_label_is_still_visible() {
    use kotodama_proto::{ActionResult, ActionStatus};
    const RAW: &str = r#"{"intent":"navigate","action":{"type":"click","at":{"x":50,"y":45}}}"#;
    for early in [false, true] {
        let mut s = listening();
        transcript(&mut s, &mut Planner::default(), CLICK);
        let _ = s.request().unwrap();
        let mut out = vec![];
        if early {
            s.commit_draft_click(1, RAW, &mut out).unwrap();
        } else {
            s.complete(RAW.into(), &mut out).unwrap();
        }
        let Some(ModelOutput::Action { action_id, .. }) = out.pop() else {
            panic!()
        };
        assert!(action_id.starts_with(super::super::DIRECT_CHECK_PREFIX));
        out.clear();
        s.frame(frame(2));
        s.result(
            ActionResult {
                action_id,
                status: ActionStatus::Done,
                error: None,
                ts_us: 1,
                after_frame_seq: Some(2),
            },
            &mut out,
        )
        .unwrap();
        assert!(
            matches!(out.as_slice(),[ModelOutput::Text{text,is_final:true},ModelOutput::TurnDone{..}] if text=="已执行一次点击。")
        );
        assert!(matches!(s.phase, Phase::Idle));
        assert!(s.request().is_none());
        assert_eq!(s.next_id, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn only_a_matching_final_can_adopt_a_streamed_explanation() {
    const FIRST: &str = "请告诉我这三个按钮分别有什么作用";
    const ASK: &str = "请告诉我这三个按钮分别有什么作用 ，请用语音回答我。";
    assert_eq!(Candidate::parse(FIRST), Candidate::parse(ASK));
    assert!(matches!(Candidate::parse(ASK), Some(Candidate::Explain(_))));
    for phrase in [
        "点击按钮有什么作用",
        "如果我点开按钮有什么作用",
        "请告诉我菜单的密码有什么作用",
        "请告诉我这些按钮有什么作用，只用文字回答",
    ] {
        assert!(Candidate::parse(phrase).is_none(), "{phrase}");
    }
    let (send, mut recv) = tokio::sync::mpsc::channel(2);
    let mut s = listening();
    s.voice_replies = true;
    let mut p = Planner::new(send);
    let (generation, reply) = launch(
        &s,
        &mut p,
        &format!("{FIRST} ，"),
        Arc::new(|_, _, charges| {
            assert!(charges.wants_stream());
            charges.push(17);
            let response = r#"{"action":null,"text":"预览让你检查效果。","annotations":[]}"#;
            charges.delta(response);
            Ok(response.into())
        }),
    )
    .await;
    let prefix = recv.try_recv().unwrap();
    assert_eq!(prefix.revision, generation);
    assert!(!p.confirmed_sentence(prefix.revision, s.revision));
    transcript(&mut s, &mut p, ASK);
    let request = s.request().unwrap();
    assert!(s.stream_explanation());
    assert!(matches!(p.adopt(&s, &request), Use::Pending));
    assert!(p.confirmed_sentence(prefix.revision, s.revision));
    assert_eq!(p.returned(generation, &reply), Some(s.revision));
    assert!(!p.confirmed_sentence(prefix.revision, s.revision));
}
