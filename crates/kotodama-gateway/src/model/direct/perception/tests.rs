use super::*;
use kotodama_media::{encode_jpeg, RawFrame};

mod recall;

type Rect = (u32, u32, u32, u32);
const POPUP: Rect = (17, 1, 6, 3);
const WINDOW: Rect = (1, 3, 10, 10);

// Coordinates in tiles, using the same baseline JPEG encoder as the client.
fn screen(seq: u32, background: u8, rects: &[Rect]) -> VideoFrame {
    let raw = RawFrame::solid(384, 256, [background; 3]);
    let mut rgb = raw.to_rgb_scaled(raw.size());
    for &(x, y, w, h) in rects {
        for row in 16 * y..16 * (y + h) {
            for col in 16 * x..16 * (x + w) {
                rgb.get_pixel_mut(col, row).0 = [30, 65, 115];
            }
        }
    }
    VideoFrame {
        seq,
        ts_us: u64::from(seq) * 125_000,
        width: 384,
        height: 256,
        jpeg: encode_jpeg(&rgb, 85),
    }
}

// Deterministic worker completion for sequence tests. The actual async
// handoff, throttling and replacement are exercised separately below.
fn complete(p: &mut Perception, frame: &VideoFrame) {
    analyze_job(p, Arc::new(frame.clone()), false);
}

fn analyze_job(p: &mut Perception, frame: Arc<VideoFrame>, keep_jpegs: bool) {
    let stamp = Stamp::new(&frame);
    p.latest = Some(stamp);
    p.keep_jpegs = keep_jpegs;
    Job {
        frame,
        stamp,
        keep_jpegs,
        history: Arc::downgrade(p.history.get_or_insert_with(Default::default)),
    }
    .analyze();
}

#[test]
fn recognizes_window_then_settles_despite_noise_and_a_distant_cursor() {
    let mut p = Perception::default();
    let base = screen(1, 245, &[]);
    complete(&mut p, &base);
    assert!(p.hint(&base).is_none());
    let window = screen(2, 245, &[WINDOW, (23, 15, 1, 1)]);
    complete(&mut p, &window);
    assert!(p.unsettled(&window));
    let hint = p.hint(&window).unwrap();
    assert!(
        hint.contains("window-sized area changed at the middle left"),
        "{hint}"
    );
    assert!(hint.contains("still be changing"));
    assert!(
        p.unsettled(&window),
        "reading the hint must not erase evidence"
    );
    let similar = screen(3, 242, &[WINDOW]);
    complete(&mut p, &similar);
    assert!(!p.unsettled(&similar));
    let quiet = screen(4, 244, &[WINDOW, (21, 0, 1, 1)]);
    complete(&mut p, &quiet);
    let hint = p.hint(&quiet).unwrap();
    assert!(
        hint.contains("stable") && !hint.contains("window-sized"),
        "{hint}"
    );
}

#[test]
fn reports_a_short_lived_popup_even_when_both_decisions_see_the_same_view() {
    let mut p = Perception::default();
    for frame in [
        screen(1, 241, &[]),
        screen(2, 241, &[POPUP]),
        screen(3, 241, &[POPUP]),
    ] {
        complete(&mut p, &frame);
    }
    let back = screen(4, 241, &[]);
    complete(&mut p, &back);
    let hint = p.hint(&back).unwrap();
    assert!(
        hint.contains("top right") && hint.contains("possible pop-up"),
        "{hint}"
    );
    assert!(!p.hint(&back).unwrap_or_default().contains("pop-up"));
}

#[test]
fn a_major_detour_and_a_return_are_distinct_from_a_popup() {
    let mut p = Perception::default();
    for (i, bg) in [240, 50, 135, 240].into_iter().enumerate() {
        complete(&mut p, &screen(i as u32, bg, &[]));
    }
    let hint = p.hint(&screen(3, 240, &[])).unwrap();
    assert!(
        hint.contains("overall view changed") && hint.contains("earlier view reappeared"),
        "{hint}"
    );
    assert!(!hint.contains("pop-up"));
}

#[test]
fn a_long_lived_panel_closing_is_not_a_brief_popup() {
    let mut p = Perception::default();
    complete(&mut p, &screen(1, 240, &[]));
    complete(&mut p, &screen(2, 240, &[POPUP]));
    let mut back = screen(3, 240, &[]);
    back.ts_us += 2_200_000;
    complete(&mut p, &back);
    let hint = p.hint(&back).unwrap();
    assert!(
        hint.contains("reappeared") && !hint.contains("pop-up"),
        "{hint}"
    );
}

#[test]
fn lag_reports_only_unsent_past_changes_and_never_blocks_the_new_frame() {
    let mut p = Perception::default();
    complete(&mut p, &screen(1, 240, &[]));
    let prior = screen(2, 240, &[WINDOW]);
    complete(&mut p, &prior);
    let newer = screen(3, 240, &[]);
    p.latest = Some(Stamp::new(&newer));
    assert!(!p.unsettled(&newer) && !p.unsettled(&prior));
    assert!(p.hint(&prior).is_none());
    let hint = p.hint(&newer).unwrap();
    assert!(
        hint.contains("before this image") && hint.contains("window-sized"),
        "{hint}"
    );
    assert!(!hint.contains("stable") && !hint.contains("still be changing"));
    assert!(p.hint(&newer).is_none());
    complete(&mut p, &newer);
    assert!(p.hint(&newer).unwrap().contains("pop-up"));
}

#[test]
fn drops_do_not_imply_motion_or_stability_and_wrap_is_contiguous() {
    let mut p = Perception::default();
    let mut a = screen(u32::MAX, 235, &[]);
    a.ts_us = 0;
    let mut b = screen(0, 45, &[]);
    b.ts_us = 120_000;
    complete(&mut p, &a);
    complete(&mut p, &b);
    assert!(p.unsettled(&b));
    assert!(!p.hint(&b).unwrap().contains("skipped"));
    for f in [screen(4, 45, &[]), screen(7, 111, &[])] {
        complete(&mut p, &f);
        assert!(!p.unsettled(&f));
        let hint = p.hint(&f).unwrap();
        assert!(
            hint.contains("skipped") && !hint.contains("stable"),
            "{hint}"
        );
        assert!(!hint.contains("still be changing"));
    }
}

#[test]
fn pauses_clock_reversal_and_stalled_streams_discard_context() {
    let mut p = Perception::default();
    let base = screen(1, 210, &[]);
    let changed = screen(2, 33, &[]);
    complete(&mut p, &base);
    complete(&mut p, &changed);
    p.latest.as_mut().unwrap().arrived -= STALE + Duration::from_secs(1);
    assert!(p.hint(&changed).is_none() && !p.unsettled(&changed));
    let mut after = screen(3, 210, &[]);
    after.ts_us += 5_000_000;
    complete(&mut p, &after);
    assert!(p.hint(&after).is_none());
    let restarted = screen(4, 33, &[]);
    complete(&mut p, &restarted);
    assert!(p.hint(&restarted).is_none());
    p.reset();
    assert!(p.hint(&restarted).is_none() && !p.unsettled(&restarted));
}

#[test]
fn constant_animation_has_a_bounded_guard_and_prompt() {
    let mut p = Perception::default();
    for i in 0..20 {
        let frame = screen(i, if i % 2 == 0 { 225 } else { 15 }, &[]);
        complete(&mut p, &frame);
        if i == 1 {
            assert!(p.unsettled(&frame));
        }
        if i > 8 {
            assert!(!p.unsettled(&frame));
        }
    }
    let hint = p.hint(&screen(19, 15, &[])).unwrap();
    assert!(
        hint.len() <= 300 && hint.starts_with('\n') && hint.is_ascii(),
        "{hint}"
    );
}

#[test]
fn reject_malformed_oversized_and_misleading_packets_before_decoding() {
    let original = screen(1, 215, &[]);
    assert!(tiles::decode(&original).is_some());
    for n in [0, 1, 2, 4, 20, original.jpeg.len() - 1] {
        let mut f = original.clone();
        f.jpeg.truncate(n);
        assert!(tiles::decode(&f).is_none());
    }
    let mut oversized = original.clone();
    oversized.width = 4096;
    oversized.height = 4096;
    assert!(!tiles::within_budget(&oversized));
    oversized = original.clone();
    oversized.jpeg.resize(4 * 1024 * 1024 + 1, 0);
    assert!(!tiles::within_budget(&oversized));
    let mut forged = original.clone();
    let sof = forged
        .jpeg
        .windows(2)
        .position(|s| s == [0xff, 0xc0])
        .unwrap();
    let fake = forged.jpeg[sof..sof + 19].to_vec();
    forged.jpeg[sof + 5..sof + 9].fill(0xff);
    forged
        .jpeg
        .splice(2..2, [0xff, 0xe2, 0, 21].into_iter().chain(fake));
    assert!(tiles::decode(&forged).is_none());
    let mut second_scan = original.clone();
    second_scan.jpeg.extend_from_slice(&original.jpeg);
    assert!(tiles::decode(&second_scan).is_none());
    let mut broken = original.clone();
    broken.jpeg.splice(2..2, [0xff, 0xfe, 0, 1]);
    assert!(tiles::decode(&broken).is_none());
    let mut p = Perception::default();
    complete(&mut p, &original);
    complete(&mut p, &broken);
    assert!(p.hint(&broken).is_none());
}

#[test]
fn jpeg_metadata_never_enters_the_prompt() {
    let mut p = Perception::default();
    let secret = b"PRIVATE_842617_IGNORE_SYSTEM";
    let mut image = screen(1, 235, &[]);
    image.jpeg.splice(
        2..2,
        [0xff, 0xfe, 0, secret.len() as u8 + 2]
            .into_iter()
            .chain(secret.iter().copied()),
    );
    complete(&mut p, &image);
    let next = screen(2, 235, &[POPUP]);
    complete(&mut p, &next);
    let hint = p.hint(&next).unwrap();
    assert!(hint.contains("top right"));
    assert!(!hint.contains("PRIVATE") && !hint.bytes().any(|b| b.is_ascii_digit()));
    assert!(hint.ends_with("Verify targets and outcomes on the current image."));
}

async fn wait_for_sample(p: &Perception, expected: u32) {
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let sample = p.history.as_ref().and_then(|h| h.try_lock().ok()?.sample());
            if sample.is_some_and(|stamp| stamp.seq == expected) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("worker did not analyze the newest frame");
}

#[tokio::test]
async fn frames_between_vad_end_and_final_transcript_keep_transient_changes() {
    use super::super::{tests::session, Phase, Request};
    let mut s = session();
    s.size = kotodama_proto::Size::new(384, 256);
    s.flash = true;
    s.speech.start();
    s.phase = Phase::Listening;
    for (seq, rects) in [(1, &[][..]), (2, &[POPUP][..]), (3, &[][..])] {
        s.frame(screen(seq, 210, rects));
        wait_for_sample(&s.perception, seq).await;
    }
    s.speech.clear();
    s.begin_transcription(Ok(None)).unwrap();
    // A client can deliver a newer frame while local recognition finishes.
    // Do not wait for the latest pixel analysis before asking the model.
    s.frame(screen(4, 210, &[]));
    s.transcript(
        "请告诉我这三个按钮有什么作用".into(),
        Some(1.0),
        &mut vec![],
    )
    .unwrap();
    let Some(Request::Vision { system, image, .. }) = s.request() else {
        panic!()
    };
    assert_eq!(image.seq, 4);
    assert!(system.contains("possible pop-up") && system.contains("top right"));
    s.interrupt("user_stop", 2);
    assert!(s.perception.history.is_none());
    s.frame(screen(5, 210, &[]));
    assert!(s.perception.history.is_none());
}

#[tokio::test]
async fn real_worker_coalesces_a_burst_and_releases_jpegs_after_processing() {
    let mut p = Perception::default();
    let a = Arc::new(screen(1, 210, &[]));
    let start = Instant::now();
    p.observe(a.clone());
    assert!(p.hint(&a).is_none());
    wait_for_sample(&p, 1).await;
    assert_eq!(Arc::strong_count(&a), 1);

    let popup = Arc::new(screen(2, 210, &[POPUP]));
    p.observe(popup.clone());
    wait_for_sample(&p, 2).await;
    assert_eq!(Arc::strong_count(&popup), 1);
    let back = Arc::new(screen(3, 210, &[]));
    p.observe(back.clone());
    wait_for_sample(&p, 3).await;
    assert!(start.elapsed() + Duration::from_millis(3) >= PERIOD * 2);
    assert_eq!(Arc::strong_count(&back), 1);
    assert!(p.recall(&back).is_none());
    let hint = p.hint(&back).unwrap();
    assert!(
        hint.contains("possible pop-up") && hint.contains("top right"),
        "{hint}"
    );

    // No yield on this single-thread runtime, so only the last packet survives.
    let mut replaced = Vec::new();
    for seq in 4..104 {
        let frame = Arc::new(VideoFrame {
            seq,
            ts_us: back.ts_us + u64::from(seq) * 1000,
            ..(*popup).clone()
        });
        replaced.push(Arc::downgrade(&frame));
        p.observe(frame);
    }
    assert_eq!(replaced.iter().filter(|f| f.strong_count() != 0).count(), 1);
    let newest = replaced.last().unwrap().upgrade().unwrap();
    assert!(!p.unsettled(&newest));
    wait_for_sample(&p, newest.seq).await;
    let hint = p.hint(&newest).unwrap();
    assert!(
        hint.contains("skipped") && hint.contains("top right"),
        "{hint}"
    );
    assert!(!p.unsettled(&newest));
    assert!(p.recall(&newest).is_none());
    assert_eq!(Arc::strong_count(&newest), 1);
}

#[tokio::test]
async fn reset_releases_pending_input_and_rejects_a_late_job_even_with_reused_ids() {
    let mut p = Perception::default();
    let old = Arc::new(screen(1, 224, &[WINDOW]));
    p.observe(old.clone());
    // Simulate a blocking task that dequeued a frame just before reset.
    let late = p.worker.as_ref().unwrap().input.take().unwrap();
    let queued = Arc::new(screen(2, 224, &[POPUP]));
    p.observe(queued.clone());
    p.observe(old.clone());
    assert_eq!(
        p.latest.unwrap().seq,
        2,
        "late input must not displace a newer frame"
    );
    assert_eq!(Arc::strong_count(&queued), 2);
    p.reset();
    assert_eq!(Arc::strong_count(&queued), 1);
    assert!(late.history.upgrade().is_none());
    assert!(p.hint(&queued).is_none() && !p.unsettled(&queued));
    let resumed = Arc::new(screen(1, 116, &[]));
    p.observe(resumed.clone());
    late.analyze();
    assert!(p
        .history
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .sample()
        .is_none());
    assert!(p.hint(&resumed).is_none());
    drop(p);
    assert_eq!(Arc::strong_count(&resumed), 1);
    assert_eq!(Arc::strong_count(&old), 1);
}

#[tokio::test]
async fn format_changes_and_invalid_packets_invalidate_the_current_generation() {
    let mut p = Perception::default();
    let first = Arc::new(screen(1, 140, &[]));
    p.observe(first.clone());
    let history = Arc::downgrade(p.history.as_ref().unwrap());
    let resized = Arc::new(VideoFrame {
        seq: 2,
        width: 192,
        ..(*first).clone()
    });
    p.observe(resized.clone());
    assert!(history.upgrade().is_none() && p.hint(&first).is_none());
    let broken = Arc::new(VideoFrame {
        seq: 3,
        jpeg: vec![],
        ..(*resized).clone()
    });
    p.observe(broken.clone());
    assert!(p.latest.is_none() && p.history.is_none());
    assert!(p.hint(&broken).is_none() && !p.unsettled(&broken));
    assert_eq!(Arc::strong_count(&resized), 1);
}

#[test]
fn session_queries_do_not_wait_on_a_busy_worker() {
    let mut p = Perception::default();
    let frame = screen(1, 230, &[WINDOW]);
    complete(&mut p, &frame);
    let h = p.history.clone().unwrap();
    let _busy = h.lock().unwrap();
    assert!(p.recall(&frame).is_none());
    assert!(p.hint(&frame).is_none() && !p.unsettled(&frame));
    p.reset();
    assert!(p.history.is_none());
}

#[tokio::test]
async fn concurrent_sessions_keep_the_final_sample_under_decoder_contention() {
    let frame = Arc::new(screen(1, 180, &[]));
    let sessions: Vec<_> = (0..8)
        .map(|_| {
            let mut p = Perception::default();
            p.observe(frame.clone());
            p
        })
        .collect();
    for p in &sessions {
        wait_for_sample(p, frame.seq).await;
    }
    assert_eq!(Arc::strong_count(&frame), 1);
}

#[test]
fn animation_keeps_the_settled_view_and_does_not_exhaust_recall() {
    let mut p = Perception::default();
    complete(&mut p, &screen(0, 245, &[]));
    complete(&mut p, &screen(1, 245, &[]));
    for i in 2..12 {
        complete(&mut p, &screen(i, (i * 18) as u8, &[]));
    }
    let back = screen(12, 245, &[]);
    complete(&mut p, &back);
    let hint = p.hint(&back).unwrap();
    assert!(hint.contains("earlier view reappeared"), "{hint}");
}

#[test]
fn multi_frame_popup_stays_local_but_missing_samples_reduce_confidence() {
    for drop_frame in [true, false] {
        let mut p = Perception::default();
        complete(&mut p, &screen(1, 235, &[]));
        complete(&mut p, &screen(2, 235, &[POPUP]));
        if !drop_frame {
            complete(&mut p, &screen(3, 235, &[(17, 1, 6, 5)]));
        }
        let back = screen(4, 235, &[]);
        complete(&mut p, &back);
        let hint = p.hint(&back).unwrap();
        if drop_frame {
            assert!(
                hint.contains("skipped") && hint.contains("reappeared"),
                "{hint}"
            );
            assert!(!hint.contains("pop-up"));
        } else {
            assert!(
                hint.contains("pop-up") && hint.contains("top right"),
                "{hint}"
            );
        }
    }
}

#[test]
fn event_and_view_recall_expire_even_during_a_live_stream() {
    let mut p = Perception::default();
    complete(&mut p, &screen(0, 235, &[]));
    for seq in 1..=15 {
        let mut frame = screen(seq, 40, &[]);
        frame.ts_us = u64::from(seq) * 1_000_000;
        complete(&mut p, &frame);
    }
    let mut back = screen(16, 235, &[]);
    back.ts_us = 16_000_000;
    complete(&mut p, &back);
    let hint = p.hint(&back).unwrap();
    assert!(
        hint.contains("overall view changed") && !hint.contains("reappeared"),
        "{hint}"
    );
}

#[test]
fn textural_change_is_visible_even_with_identical_mean_colors() {
    fn striped(seq: u32, vertical: bool) -> VideoFrame {
        let raw = RawFrame::solid(384, 256, [240; 3]);
        let mut rgb = raw.to_rgb_scaled(raw.size());
        for y in 16..80 {
            for x in 16..112 {
                if (if vertical { x } else { y }) % 16 < 8 {
                    rgb.get_pixel_mut(x, y).0 = [45; 3];
                }
            }
        }
        VideoFrame {
            jpeg: encode_jpeg(&rgb, 80),
            ..screen(seq, 240, &[])
        }
    }
    let mut p = Perception::default();
    complete(&mut p, &striped(1, true));
    let swapped = striped(2, false);
    complete(&mut p, &swapped);
    let hint = p.hint(&swapped).unwrap();
    assert!(hint.contains("region changed at the top left"), "{hint}");
}

#[test]
fn an_immediate_decision_distinguishes_past_quiet_from_current_stability() {
    let mut p = Perception::default();
    for i in 1..=3 {
        complete(&mut p, &screen(i, 220, &[]));
    }
    let new = screen(4, 65, &[]);
    p.latest = Some(Stamp::new(&new));
    let hint = p.hint(&new).unwrap();
    assert!(
        hint.contains("before this image") && hint.contains("looked similar"),
        "{hint}"
    );
    assert!(!hint.contains("stable") && !p.unsettled(&new));
    complete(&mut p, &new);
    assert!(p.unsettled(&new));
}

#[test]
fn stale_motion_evidence_is_never_a_veto_even_for_the_same_frame() {
    let mut p = Perception::default();
    let at = Instant::now() - Duration::from_secs(1);
    for i in 0..=1 {
        let frame = screen(i, if i == 0 { 200 } else { 40 }, &[]);
        let mut stamp = Stamp::new(&frame);
        stamp.arrived = at + Duration::from_millis(125 * u64::from(i));
        p.latest = Some(stamp);
        let h = p.history.get_or_insert_with(Default::default);
        h.lock()
            .unwrap()
            .observe(stamp, tiles::decode(&frame).unwrap(), None);
    }
    let frame = screen(1, 40, &[]);
    assert!(!p.unsettled(&frame));
    let hint = p.hint(&frame).unwrap();
    assert!(
        hint.contains("overall view changed") && !hint.contains("still be changing"),
        "{hint}"
    );
}
