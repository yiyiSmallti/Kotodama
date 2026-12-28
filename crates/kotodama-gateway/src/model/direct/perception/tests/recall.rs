use super::*;

fn analyze(p: &mut Perception, frame: Arc<VideoFrame>) {
    analyze_job(p, frame, true);
}

fn complete(p: &mut Perception, frame: &VideoFrame) {
    analyze(p, Arc::new(frame.clone()));
}

fn timed(seq: u32, interval_us: u64, rects: &[Rect]) -> Arc<VideoFrame> {
    Arc::new(VideoFrame {
        ts_us: u64::from(seq) * interval_us,
        ..screen(seq, 235, rects)
    })
}

#[tokio::test]
async fn real_worker_recalls_half_a_second_at_ten_fps() {
    let mut p = Perception::default();
    let frames: Vec<_> = (0..=10)
        .map(|seq| {
            let rects = if (3..8).contains(&seq) {
                &[POPUP][..]
            } else {
                &[]
            };
            timed(seq, 100_000, rects)
        })
        .collect();
    let start = Instant::now();
    for frame in &frames {
        tokio::time::sleep_until(start + PERIOD * frame.seq).await;
        p.observe_with_recall(frame.clone());
    }
    let current = frames.last().unwrap();
    wait_for_sample(&p, current.seq).await;
    let recalled = p.recall(current).unwrap();
    assert!(frames[3..8].iter().any(|f| Arc::ptr_eq(f, &recalled)));
    assert!(p.hint(current).is_some());
    assert!(Arc::ptr_eq(&p.recall(current).unwrap(), &recalled));
}

#[test]
fn last_settled_panel_beats_its_closing_animation_and_newer_ordinary_views() {
    let mut p = Perception::default();
    let panel = timed(4, 100_000, &[POPUP]);
    for f in [
        timed(0, 100_000, &[]),
        timed(1, 100_000, &[]),
        timed(2, 100_000, &[POPUP]),
        timed(3, 100_000, &[POPUP]),
        panel.clone(),
        timed(5, 100_000, &[(17, 1, 6, 5)]),
    ] {
        analyze(&mut p, f);
    }
    let back = timed(6, 100_000, &[]);
    analyze(&mut p, back.clone());
    assert!(Arc::ptr_eq(&p.recall(&back).unwrap(), &panel));
    assert!(p.hint(&back).unwrap().contains("possible pop-up"));
    assert!(!p.hint(&back).unwrap_or_default().contains("pop-up"));
    for seq in 7..=22 {
        let current = screen(seq, 20 + (seq / 2) as u8 * 14, &[]);
        complete(&mut p, &current);
        assert!(Arc::ptr_eq(&p.recall(&current).unwrap(), &panel));
    }

    let second = screen(23, 174, &[(1, 1, 3, 2)]);
    complete(&mut p, &second);
    let current = screen(24, 174, &[]);
    complete(&mut p, &current);
    assert_eq!(*p.recall(&current).unwrap(), second);
}

#[test]
fn a_single_actual_sample_survives_low_rates_gaps_and_sequence_wrap() {
    for (step, interval) in [(1, 500_000), (1, 1_000_000), (2, 100_000)] {
        let mut p = Perception::default();
        let mut frames = Vec::new();
        for (i, rects) in [&[][..], &[POPUP][..], &[][..]].into_iter().enumerate() {
            let mut frame = screen(u32::MAX.wrapping_add(i as u32 * step), 220, rects);
            frame.ts_us = i as u64 * interval;
            complete(&mut p, &frame);
            frames.push(frame);
        }
        let hint = p.hint(&frames[2]).unwrap();
        assert_eq!(hint.contains("possible pop-up"), step == 1);
        assert_eq!(hint.contains("skipped"), step == 2);
        assert_eq!(*p.recall(&frames[2]).unwrap(), frames[1]);
    }
}

#[test]
fn a_pending_frame_requires_a_known_image_and_never_consumes_events() {
    let mut p = Perception::default();
    for f in [
        timed(0, 100_000, &[]),
        timed(1, 100_000, &[]),
        timed(2, 100_000, &[POPUP]),
        timed(3, 100_000, &[POPUP]),
    ] {
        analyze(&mut p, f);
    }
    let back = timed(4, 100_000, &[]);
    p.latest = Some(Stamp::new(&back));
    assert!(p.recall(&screen(4, 180, &[])).is_none());
    let unknown = timed(4, 100_000, &[WINDOW]);
    assert!(p.recall(&unknown).is_none());
    assert_eq!(p.recall(&back).unwrap().seq, 3);
    analyze(&mut p, back.clone());
    assert!(p.hint(&back).unwrap().contains("possible pop-up"));
    let next = timed(5, 100_000, &[]);
    p.latest = Some(Stamp::new(&next));
    assert!(p.recall(&back).is_none());
    assert_eq!(p.recall(&next).unwrap().seq, 3);
    let resized = VideoFrame {
        width: 192,
        ..(*next).clone()
    };
    assert!(p.recall(&resized).is_none());
    p.latest.as_mut().unwrap().arrived -= STALE + PERIOD;
    assert!(p.recall(&next).is_none());
}

#[test]
fn ordinary_recall_requires_a_meaningful_change_and_prefers_newest_settled_view() {
    let mut p = Perception::default();
    for seq in 0..8 {
        let frame = screen(seq, 20 + seq as u8 * 20, &[]);
        complete(&mut p, &frame);
        assert!(p.recall(&frame).is_none(), "rapid transition {seq}");
    }
    for seq in 8..12 {
        let frame = screen(seq, 160, &[(seq, 0, 1, 1)]);
        complete(&mut p, &frame);
        assert!(p.recall(&frame).is_none(), "cursor only");
    }
    let first = screen(12, 60, &[]);
    complete(&mut p, &first);
    assert_eq!(p.recall(&first).unwrap().seq, 11);
    let settled = screen(13, 60, &[]);
    complete(&mut p, &settled);
    let current = screen(14, 160, &[]);
    complete(&mut p, &current);
    assert_eq!(*p.recall(&current).unwrap(), settled);
    let similar = screen(15, 161, &[(1, 1, 1, 1)]);
    complete(&mut p, &similar);
    assert_eq!(*p.recall(&similar).unwrap(), settled);
}

#[test]
fn low_rate_fallback_does_not_treat_a_dropped_burst_as_stable() {
    for seq in [2, 5] {
        let mut p = Perception::default();
        let base = timed(1, 500_000, &[]);
        let changed = timed(seq, 500_000, &[WINDOW]);
        analyze(&mut p, base.clone());
        analyze(&mut p, changed.clone());
        assert_eq!(p.recall(&changed), (seq == 2).then_some(base));
    }
}

#[tokio::test]
async fn turning_recall_off_invalidates_stored_pending_and_in_flight_images() {
    let mut p = Perception::default();
    let popup = timed(2, 100_000, &[POPUP]);
    let back = timed(3, 100_000, &[]);
    for frame in [timed(1, 100_000, &[]), popup.clone(), back.clone()] {
        let seq = frame.seq;
        p.observe_with_recall(frame);
        wait_for_sample(&p, seq).await;
    }
    assert!(Arc::ptr_eq(&p.recall(&back).unwrap(), &popup));
    let owner = p.history.clone().unwrap();
    let busy = owner.lock().unwrap();
    assert!(p.recall(&back).is_none());
    drop(busy);
    drop(owner);
    p.observe_with_recall(timed(4, 100_000, &[WINDOW]));
    let late = p.worker.as_ref().unwrap().input.take().unwrap();
    let queued = timed(5, 100_000, &[WINDOW]);
    p.observe_with_recall(queued.clone());
    let off = timed(6, 100_000, &[]);
    p.observe(off.clone());
    assert!(late.history.upgrade().is_none());
    for frame in [&popup, &back, &queued] {
        assert_eq!(Arc::strong_count(frame), 1);
    }
    late.analyze();
    wait_for_sample(&p, off.seq).await;
    assert_eq!(Arc::strong_count(&off), 1);
    assert!(p.recall(&off).is_none());
    assert!(p.hint(&off).is_none());

    let resumed = timed(7, 100_000, &[]);
    p.observe_with_recall(resumed.clone());
    wait_for_sample(&p, resumed.seq).await;
    assert!(p.recall(&resumed).is_none() && p.hint(&resumed).is_none());
    p.reset();
    assert_eq!(Arc::strong_count(&resumed), 1);
}

#[tokio::test]
async fn halted_capture_releases_jpegs_without_another_frame() {
    let mut p = Perception::default();
    let image = timed(1, 100_000, &[]);
    p.observe_with_recall(image.clone());
    wait_for_sample(&p, image.seq).await;
    assert_eq!(Arc::strong_count(&image), 2);
    tokio::time::pause();
    for _ in 0..4 {
        tokio::time::advance(STALE + PERIOD).await;
        tokio::task::yield_now().await;
    }
    assert_eq!(Arc::strong_count(&image), 1);
    assert!(p.recall(&image).is_none());
}

#[tokio::test(start_paused = true)]
async fn expiration_uses_capture_and_arrival_clocks_even_on_a_quiet_stream() {
    for stalled in [true, false] {
        let mut p = Perception::default();
        let interval = if stalled { 0 } else { 1_000_000 };
        analyze(&mut p, timed(0, interval, &[]));
        let panel = timed(1, interval, &[POPUP]);
        analyze(&mut p, panel.clone());
        for seq in 2..=14 {
            if stalled {
                tokio::time::advance(Duration::from_secs(1)).await;
            }
            let now = timed(seq, interval, &[]);
            analyze(&mut p, now.clone());
            if seq <= 13 {
                assert!(Arc::ptr_eq(&p.recall(&now).unwrap(), &panel));
            } else {
                assert!(p.recall(&now).is_none());
                assert_eq!(Arc::strong_count(&panel), 1);
            }
        }
    }
}

#[test]
fn both_count_and_allocated_capacity_bound_the_history() {
    for (capacity, expected) in [(0, 6), (3 * 1024 * 1024, 2)] {
        let mut p = Perception::default();
        let mut refs = Vec::new();
        for seq in 0..=20 {
            let mut frame = screen(seq, 20 + 20 * (seq / 2) as u8, &[]);
            if capacity > 0 {
                frame.jpeg.reserve_exact(capacity - frame.jpeg.len());
            }
            let frame = Arc::new(frame);
            refs.push(Arc::downgrade(&frame));
            analyze(&mut p, frame);
        }
        let alive = || refs.iter().filter(|weak| weak.strong_count() > 0).count();
        assert_eq!(alive(), expected + 1, "plus the current sample");
        let current = refs.last().unwrap().upgrade().unwrap();
        assert_eq!(p.recall(&current).unwrap().seq, 19);
        drop(current);
        p.reset();
        assert_eq!(alive(), 0);
    }
}

#[test]
fn invalid_data_clock_reversal_and_a_new_generation_cannot_reuse_old_images() {
    for variant in 0..3 {
        let mut p = Perception::default();
        let panel = timed(1, 100_000, &[POPUP]);
        let back = timed(2, 100_000, &[]);
        for frame in [timed(0, 100_000, &[]), panel.clone(), back.clone()] {
            analyze(&mut p, frame);
        }
        assert!(p.recall(&back).is_some());
        let mut next = (*back).clone();
        match variant {
            0 => next.jpeg.truncate(5),
            1 => next.ts_us = 0,
            _ => p.reset(),
        }
        complete(&mut p, &next);
        assert!(p.recall(&next).is_none());
        assert_eq!(Arc::strong_count(&panel), 1);
    }
}

#[test]
fn a_reappearing_popup_does_not_turn_its_background_into_a_popup() {
    let mut p = Perception::default();
    for frame in [
        timed(1, 100_000, &[]),
        timed(2, 100_000, &[POPUP]),
        timed(3, 100_000, &[]),
    ] {
        analyze(&mut p, frame);
    }
    for seq in [4, 8] {
        let current = timed(seq, 100_000, &[POPUP]);
        analyze(&mut p, current.clone());
        assert!(p.recall(&current).is_none());
    }
}

#[test]
fn opted_in_history_never_adds_image_metadata_to_text() {
    let mut p = Perception::default();
    let mut popup = screen(2, 235, &[POPUP]);
    let marker = b"STALE_SCREEN_LABEL";
    popup.jpeg.splice(
        2..2,
        [0xff, 0xfe, 0, marker.len() as u8 + 2]
            .into_iter()
            .chain(marker.iter().copied()),
    );
    let back = screen(3, 235, &[]);
    for frame in [&screen(1, 235, &[]), &popup, &back] {
        complete(&mut p, frame);
    }
    assert_eq!(*p.recall(&back).unwrap(), popup);
    let hint = p.hint(&back).unwrap();
    assert!(hint.contains("possible pop-up") && !hint.contains("STALE_SCREEN_LABEL"));
    let mut default = Perception::default();
    for frame in [&screen(1, 235, &[]), &popup, &back] {
        super::complete(&mut default, frame);
    }
    assert_eq!(default.hint(&back).unwrap(), hint);
    assert!(default.recall(&back).is_none());
}

#[test]
fn pending_return_after_an_unrelated_view_does_not_promote_an_animation_frame() {
    let mut p = Perception::default();
    for frame in [
        screen(0, 235, &[]),
        screen(1, 235, &[]),
        screen(2, 60, &[]),
        screen(3, 235, &[POPUP]),
    ] {
        complete(&mut p, &frame);
    }
    let back = screen(4, 235, &[]);
    p.latest = Some(Stamp::new(&back));
    assert!(p.recall(&back).is_none());
    complete(&mut p, &back);
    assert!(p.recall(&back).is_none());
}
