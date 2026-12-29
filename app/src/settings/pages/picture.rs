//! Presets edit the existing capture settings only after an explicit click.
//! Values from a hand-written config can fall between any two presets.
use super::*;

const DETAILS: [(&str, u32, u8); 3] = [("省流", 960, 58), ("均衡", 1280, 70), ("清晰", 1600, 88)];
const RATES: [(&str, f32, f32); 6] = [
    ("4 帧", 4., 1.),
    ("8 帧", 8., 1.),
    ("12 帧", 12., 2.),
    ("24 帧", 24., 2.),
    ("30 帧", 30., 2.),
    ("60 帧", 60., 2.),
];

pub(super) fn controls(d: Signal<Draft>) -> View {
    let mut details = trough();
    for (title, edge, quality) in DETAILS {
        details = details.child(
            choice(
                title,
                move || d.with(|s| (s.max_edge, s.jpeg_quality) == (edge, quality)),
                move || d.update(|s| (s.max_edge, s.jpeg_quality) = (edge, quality)),
            )
            .accessibility_label(format!("画面清晰度 · {title}")),
        );
    }
    let mut rates = trough();
    for (title, active, idle) in RATES {
        rates = rates.child(
            choice(
                title,
                move || d.with(|s| (s.fps, s.idle_fps) == (active, idle)),
                move || d.update(|s| (s.fps, s.idle_fps) = (active, idle)),
            )
            .flex_1()
            .min_w_0()
            .px(px(4.))
            .accessibility_label(format!("画面帧率上限 · {title}")),
        );
    }
    let detail = move || {
        d.with(|s| {
            let name = if DETAILS
                .iter()
                .any(|&(_, edge, quality)| (s.max_edge, s.jpeg_quality) == (edge, quality))
            {
                "长边上限"
            } else {
                "自定义长边上限"
            };
            format!("{name} {} 像素 · JPEG 质量 {}", s.max_edge, s.jpeg_quality)
        })
    };
    let rate = move || {
        d.with(|s| {
            let name = if RATES
                .iter()
                .any(|&(_, active, idle)| (s.fps, s.idle_fps) == (active, idle))
            {
                "动态"
            } else {
                "自定义动态"
            };
            format!("{name} {} 帧/秒 · 静止 {} 帧/秒", s.fps, s.idle_fps)
        })
    };
    group()
        .child(heading("画面传输"))
        .child(
            row()
                .child(
                    view()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(label("清晰度"))
                        .child(hint(detail)),
                )
                .child(details),
        )
        .child(rule())
        .child(
            view()
                .gap_2()
                .child(
                    row()
                        .child(label("帧率上限").flex_shrink_0())
                        .child(hint(rate).flex_1().min_w_0().text_right()),
                )
                .child(rates),
        )
        .child(hint(
            "高画质更容易看清小字。高帧率会增加带宽和处理开销。\n实际帧率取决于画质和设备性能。保存后下次会话生效。",
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_rate_round_trips_without_changing_custom_quality() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        std::fs::write(
            &path,
            "[client]\nfps=8\nidle_fps=1\nmax_edge=1152\njpeg_quality=65\n",
        )
        .unwrap();
        let mut files = Files::load(&path).unwrap();
        assert_eq!((files.draft().fps, files.draft().idle_fps), (8., 1.));
        for (_, fps, idle) in RATES {
            let mut draft = files.draft();
            (draft.fps, draft.idle_fps) = (fps, idle);
            files.save(&draft).unwrap();
            files = Files::load(&path).unwrap();
            let saved = files.draft();
            assert_eq!((saved.fps, saved.idle_fps), (fps, idle));
            assert_eq!((saved.max_edge, saved.jpeg_quality), (1152, 65));
        }
    }

    #[test]
    fn conflicting_reload_preserves_each_selected_pair_and_refreshes_the_other() {
        for (rate, detail) in [(true, false), (false, true), (true, true)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("kotodama.toml");
            std::fs::write(
                &path,
                "[client]\nfps=8.0\nidle_fps=1.0\nmax_edge=1280\njpeg_quality=63\n",
            )
            .unwrap();
            let mut files = Files::load(&path).unwrap();
            let old = files.draft();
            let mut draft = old.clone();
            if rate {
                (draft.fps, draft.idle_fps) = (RATES[0].1, RATES[0].2);
            }
            if detail {
                (draft.max_edge, draft.jpeg_quality) = (DETAILS[1].1, DETAILS[1].2);
            }
            let external = "[client]\nfps=12.0\nidle_fps=2.0\nmax_edge=1600\njpeg_quality=88\ncrop_max_edge=991 # unchanged\n";
            std::fs::write(&path, external).unwrap();
            assert!(matches!(files.save(&draft), Err(Error::Conflict)));
            let mut files = Files::load(&path).unwrap();
            let mut merged = files.draft();
            merged.merge(&old, draft);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), external);
            files.save(&merged).unwrap();
            let saved = Files::load(&path).unwrap().draft();
            assert_eq!(
                (saved.fps, saved.idle_fps),
                if rate { (4., 1.) } else { (12., 2.) }
            );
            assert_eq!(
                (saved.max_edge, saved.jpeg_quality),
                if detail { (1280, 70) } else { (1600, 88) }
            );
            assert!(
                std::fs::read_to_string(&path)
                    .unwrap()
                    .contains("crop_max_edge=991 # unchanged")
            );
        }
    }

    #[test]
    fn a_profile_only_changes_its_own_fields_and_retains_custom_toml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kotodama.toml");
        std::fs::write(&path, "[client]\nmax_edge=1001 # custom\njpeg_quality=74\nfps=9.5\nidle_fps=1.25\ncrop_max_edge=1024\n").unwrap();
        let mut files = Files::load(&path).unwrap();
        let saved = files.draft();
        assert_eq!((saved.max_edge, saved.jpeg_quality), (1001, 74));
        assert!(saved.shared_edits(&saved).unwrap().is_empty());
        let mut detail = saved.clone();
        (detail.max_edge, detail.jpeg_quality) = (DETAILS[2].1, DETAILS[2].2);
        files.save(&detail).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("max_edge=1600 # custom") && text.contains("fps=9.5"));
        assert!(text.contains("idle_fps=1.25") && text.contains("crop_max_edge=1024"));
        let mut rate = saved.clone();
        (rate.fps, rate.idle_fps) = (RATES[2].1, RATES[2].2);
        let mut merged = files.draft();
        merged.merge(&saved, rate);
        files.save(&merged).unwrap();
        let after = Files::load(&path).unwrap().draft();
        assert_eq!((after.max_edge, after.jpeg_quality), (1600, 88));
        assert_eq!((after.fps, after.idle_fps), (12., 2.));
    }
}
