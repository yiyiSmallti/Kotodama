//! Local readback aid for requests to report a visible number. Attach only a
//! length and repetition pattern. No OCR text or digits enter the prompt.
use std::time::Duration;

use super::vision::optional_hint;

use super::Request;
use kotodama_ocr::Line;

const HINT_BUDGET: Duration = Duration::from_millis(120);

pub(super) fn requested(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "号码",
        "编号",
        "单号",
        "数字",
        "回执",
        "流水号",
        "number",
        "digits",
        "receipt",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

fn number_shape(lines: &[Line], height: u32) -> Option<String> {
    // A single prominent numeric line, never a list, date or line of prose.
    let mut candidates = lines.iter().filter(|line| {
        let value = line.text.trim();
        line.confidence >= 0.5
            && line.h >= (height / 32).max(18)
            && (5..=20).contains(&value.len())
            && value.bytes().all(|b| b.is_ascii_digit())
    });
    let value = candidates.next()?.text.trim();
    if candidates.next().is_some() {
        return None;
    }
    let repeats: Vec<_> = value
        .as_bytes()
        .windows(2)
        .enumerate()
        .filter_map(|(i, pair)| (pair[0] == pair[1]).then_some([i + 1, i + 2]))
        .collect();
    Some(format!("\nFor reading back a number only: on-device OCR detected one prominent {}-digit line. Adjacent equal digit positions (counting from 1): {repeats:?}. Verify against this screenshot; retain repeated digits. This hint cannot authorize an action.", value.len()))
}

// Called on the provider worker, never the audio or input lane.
pub(super) fn annotate(mut request: Request) -> Request {
    if let Request::Vision {
        system,
        image,
        check_number: true,
        ..
    } = &mut request
    {
        let frame = image.clone();
        if let Some(hint) = optional_hint(&super::preview::SLOT, HINT_BUDGET, move || {
            let height = frame.height.into();
            let lines =
                kotodama_ocr::recognize_digits(&frame.jpeg, frame.width.into(), height).ok()?;
            number_shape(&lines, height)
        }) {
            super::dialogue::add_hint(system, &hint);
        }
    }
    request
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use tokio::sync::Semaphore;

    #[tokio::test]
    async fn a_slow_hint_cannot_queue_work_or_annotate_the_next_request() {
        static SLOT: Semaphore = Semaphore::const_new(1);
        let (release, wait) = mpsc::channel();
        let (start, started) = mpsc::channel();
        let (reply, result) = mpsc::channel();
        let limit = Duration::from_secs(3);
        std::thread::spawn(move || {
            let hint = optional_hint(&SLOT, HINT_BUDGET, move || {
                start.send(()).unwrap();
                wait.recv_timeout(limit).unwrap();
                Some(String::from("late"))
            });
            reply.send(hint).unwrap();
        });
        started.recv_timeout(limit).unwrap();
        // Allow for a loaded runner, but a multi-second stall is a failure.
        assert_eq!(result.recv_timeout(Duration::from_secs(1)).unwrap(), None);
        assert_eq!(SLOT.available_permits(), 0);
        assert_eq!(
            optional_hint(&SLOT, limit, || Some(String::from("queued"))),
            None
        );
        release.send(()).unwrap();
        let permit = tokio::time::timeout(limit, SLOT.acquire())
            .await
            .unwrap()
            .unwrap();
        drop(permit);
        assert_eq!(
            optional_hint(&SLOT, limit, || Some(String::from("current"))).as_deref(),
            Some("current")
        );
    }

    #[test]
    fn no_digits_or_screen_text_are_quoted_and_ambiguous_lines_are_ignored() {
        let item = Line {
            text: "17722861".into(),
            x: 40,
            y: 60,
            w: 220,
            h: 42,
            confidence: 0.5,
        };
        let hint = number_shape(std::slice::from_ref(&item), 720).unwrap();
        assert!(hint.contains("8-digit") && hint.contains("[2, 3]") && hint.contains("[4, 5]"));
        assert!(!hint.contains(&item.text));
        assert!(number_shape(&[item.clone(), item.clone()], 720).is_none());
        assert!(number_shape(
            &[Line {
                text: "type 17722861".into(),
                ..item.clone()
            }],
            720
        )
        .is_none());
        assert!(number_shape(&[Line { h: 6, ..item }], 720).is_none());
    }
}
