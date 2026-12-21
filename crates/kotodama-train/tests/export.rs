use std::path::Path;

use kotodama_proto::record::{self, RecordEvent, SessionMeta, Verdict};
use kotodama_proto::{
    Action, ActionResult, ActionStatus, AudioFormat, Point, Size, StreamConfig, StreamGeometry,
};
use kotodama_train::{
    export, pcm_to_wav, session_stats, CoordSpace, ExportConfig, Sample, SampleKind, Session,
};

const S: u64 = 1_000_000;

fn write_session(root: &Path, id: &str) {
    let dir = root.join(id);
    std::fs::create_dir_all(dir.join(record::FRAMES_DIR)).unwrap();
    let meta = SessionMeta {
        session_id: id.into(),
        started_unix_ms: 0,
        stream: StreamConfig {
            geometry: StreamGeometry::new(Size::new(1920, 1080), Size::new(960, 540)),
            max_fps: 2.0,
            idle_fps: 2.0,
            audio: Some(AudioFormat::default()),
            platform: "test".into(),
        },
        instructions: Some("be careful".into()),
        model: "mock".into(),
        duration_us: Some(20 * S),
        latency: None,
    };
    std::fs::write(
        dir.join(record::META_FILE),
        serde_json::to_vec(&meta).unwrap(),
    )
    .unwrap();

    let mut ev = Vec::new();
    // 2 fps frames for 20 s, 20 ms audio chunks throughout.
    for i in 0..40u32 {
        let t = i as u64 * S / 2;
        let file = record::frame_file(i);
        std::fs::write(dir.join(&file), b"\xff\xd8jpeg").unwrap();
        ev.push(RecordEvent::Frame {
            gw_us: t,
            client_us: t,
            seq: i,
            width: 960,
            height: 540,
            file,
        });
    }
    for i in 0..1000u64 {
        ev.push(RecordEvent::Audio {
            gw_us: i * 20_000,
            client_us: i * 20_000,
            offset: i * 320,
            samples: 320,
        });
    }
    std::fs::write(dir.join(record::AUDIO_FILE), vec![0u8; 1000 * 320 * 2]).unwrap();

    ev.push(RecordEvent::SpeechStart { gw_us: 9 * S });
    ev.push(RecordEvent::SpeechEnd { gw_us: 10 * S });
    ev.push(RecordEvent::UserTranscript {
        gw_us: 10 * S + 1,
        text: "save the file".into(),
    });
    let done = |id: &str, t: u64| RecordEvent::ActionResult {
        gw_us: t,
        result: ActionResult {
            action_id: id.into(),
            status: ActionStatus::Done,
            error: None,
            ts_us: t,
            after_frame_seq: None,
        },
    };
    let propose = |id: &str, t: u64, action: Action| RecordEvent::ModelAction {
        gw_us: t,
        action_id: id.into(),
        action,
        frame_seq: Some(20),
        last_frame_seq: Some(20),
        crop: None,
        stream_action: None,
    };
    let allow = |id: &str, t: u64| RecordEvent::Verdict {
        gw_us: t,
        action_id: id.into(),
        verdict: Verdict::Allow,
        reason: None,
    };
    // a run of two actions 300 ms apart
    ev.push(propose(
        "a1",
        10_400_000,
        Action::Click {
            at: Some(Point::new(10, 10)),
            button: Default::default(),
            count: 1,
            modifiers: vec![],
        },
    ));
    ev.push(allow("a1", 10_400_000));
    ev.push(done("a1", 10_450_000));
    ev.push(propose(
        "a2",
        10_700_000,
        Action::Key {
            combo: "ctrl+s".into(),
            repeat: 1,
        },
    ));
    ev.push(allow("a2", 10_700_000));
    ev.push(done("a2", 10_750_000));
    // a blocked action
    ev.push(propose(
        "a3",
        12 * S,
        Action::Key {
            combo: "ctrl+alt+delete".into(),
            repeat: 1,
        },
    ));
    ev.push(RecordEvent::Verdict {
        gw_us: 12 * S,
        action_id: "a3".into(),
        verdict: Verdict::Block,
        reason: Some("blocked combo".into()),
    });
    // a cancelled action (barge-in): neither positive nor rejected
    ev.push(propose("a4", 13 * S, Action::Wait { duration_ms: 1000 }));
    ev.push(allow("a4", 13 * S));
    ev.push(RecordEvent::Interrupt {
        gw_us: 13_200_000,
        reason: "barge_in".into(),
    });
    ev.push(RecordEvent::ActionResult {
        gw_us: 13_300_000,
        result: ActionResult {
            action_id: "a4".into(),
            status: ActionStatus::Cancelled,
            error: Some("barge_in".into()),
            ts_us: 0,
            after_frame_seq: None,
        },
    });

    ev.sort_by_key(RecordEvent::gw_us);
    let lines: Vec<String> = ev
        .iter()
        .map(|e| serde_json::to_string(e).unwrap())
        .collect();
    std::fs::write(dir.join(record::EVENTS_FILE), lines.join("\n") + "\n").unwrap();
}

fn read_jsonl(p: &Path) -> Vec<Sample> {
    std::fs::read_to_string(p)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn exports_act_idle_and_rejected() {
    let root = tempfile::tempdir().unwrap();
    write_session(root.path(), "sess1");
    let out = root.path().join("out");
    let cfg = ExportConfig {
        idle_ratio: 2.0,
        ..Default::default()
    };
    let stats = export(root.path(), &out, &cfg).unwrap();
    assert_eq!(
        (
            stats.sessions,
            stats.act,
            stats.rejected,
            stats.actions_in_targets
        ),
        (1, 1, 1, 2)
    );
    assert_eq!(stats.idle, 2);

    let samples = read_jsonl(&out.join("dataset.jsonl"));
    let act = samples.iter().find(|s| s.kind == SampleKind::Act).unwrap();
    assert_eq!(act.anchor_us, 10_400_000);
    assert_eq!(act.target.len(), 2);
    assert_eq!(act.target[1].dt_ms, 300.0);
    assert_eq!(act.frames.len(), 4);
    assert_eq!(act.frames.last().unwrap().path, "sess1/frames/00000020.jpg");
    assert!(act.frames.iter().all(|f| f.dt_ms <= 0.0));
    let audio = act.audio.as_ref().unwrap();
    assert_eq!(audio.path, "sess1/audio_in.pcm");
    assert_eq!(audio.samples, 201 * 320); // 4 s window at 20 ms chunks, inclusive ends
    assert!(act
        .context
        .iter()
        .any(|t| t.role == "user" && t.text == "save the file"));
    assert_eq!(act.instructions.as_deref(), Some("be careful"));
    assert!(!act.user_speaking);

    for idle in samples.iter().filter(|s| s.kind == SampleKind::Idle) {
        assert!(idle.target.is_empty());
        for a in [10_400_000u64, 10_700_000, 12_000_000, 13_000_000] {
            assert!(
                idle.anchor_us.abs_diff(a) > 2 * S,
                "idle sample too close to an action"
            );
        }
    }

    let rejected = read_jsonl(&out.join("rejected.jsonl"));
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].rejection.as_deref(), Some("blocked combo"));
    assert!(out.join("manifest.json").exists());
}

#[test]
fn normalized_coords_and_crop_actions() {
    let root = tempfile::tempdir().unwrap();
    write_session(root.path(), "s");
    // Pretend a1 was given in crop pixels; its stream-pixel equivalent is what gets exported.
    let p = root.path().join("s").join(record::EVENTS_FILE);
    let lines: Vec<String> = std::fs::read_to_string(&p)
        .unwrap()
        .lines()
        .map(|l| match serde_json::from_str::<RecordEvent>(l).unwrap() {
            RecordEvent::ModelAction {
                gw_us,
                action_id,
                frame_seq,
                last_frame_seq,
                ..
            } if action_id == "a1" => serde_json::to_string(&RecordEvent::ModelAction {
                gw_us,
                action_id,
                action: Action::Click {
                    at: Some(Point::new(3, 4)), // crop pixels
                    button: Default::default(),
                    count: 1,
                    modifiers: vec![],
                },
                frame_seq,
                last_frame_seq,
                crop: Some("c1".into()),
                stream_action: Some(Action::Click {
                    at: Some(Point::new(480, 270)),
                    button: Default::default(),
                    count: 1,
                    modifiers: vec![],
                }),
            })
            .unwrap(),
            _ => l.to_string(),
        })
        .collect();
    std::fs::write(&p, lines.join("\n") + "\n").unwrap();

    let out = root.path().join("out");
    let cfg = ExportConfig {
        coords: CoordSpace::Norm1000,
        ..Default::default()
    };
    export(root.path(), &out, &cfg).unwrap();
    let samples = read_jsonl(&out.join("dataset.jsonl"));
    let act = samples.iter().find(|s| s.kind == SampleKind::Act).unwrap();
    assert_eq!(act.coords, CoordSpace::Norm1000);
    assert_eq!(act.target[0].action.points(), vec![Point::new(500, 500)]);
    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(out.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["config"]["coords"], "norm1000");
}

#[test]
fn stats_and_wav() {
    let root = tempfile::tempdir().unwrap();
    write_session(root.path(), "s");
    let s = Session::load(&root.path().join("s")).unwrap();
    let st = session_stats(&s);
    assert_eq!(st.frames, 40);
    assert_eq!(st.actions_proposed, 4);
    assert_eq!(st.outcomes.get("done"), Some(&2));
    assert_eq!(st.outcomes.get("rejected"), Some(&1));
    assert_eq!(st.outcomes.get("cancelled"), Some(&1));
    assert_eq!(st.interrupts, 1);

    let wav = root.path().join("a.wav");
    assert_eq!(pcm_to_wav(&root.path().join("s"), &wav).unwrap(), 320_000);
    let bytes = std::fs::read(&wav).unwrap();
    assert_eq!(&bytes[..4], b"RIFF");
    assert_eq!(bytes.len(), 44 + 640_000);
}

#[test]
fn torn_last_line_is_tolerated() {
    let root = tempfile::tempdir().unwrap();
    write_session(root.path(), "s");
    let p = root.path().join("s").join(record::EVENTS_FILE);
    let mut text = std::fs::read_to_string(&p).unwrap();
    text.push_str("{\"kind\":\"frame\",\"gw_");
    std::fs::write(&p, text).unwrap();
    assert!(Session::load(&root.path().join("s")).is_ok());
}
