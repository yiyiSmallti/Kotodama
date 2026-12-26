//! Local readback aid for requests to report a visible number. Attach only a
//! length and repetition pattern. No OCR text or digits enter the prompt.
use super::Request;
use kotodama_ocr::Line;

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
        let height = image.height.into();
        if let Ok(lines) = kotodama_ocr::recognize_digits(&image.jpeg, image.width.into(), height) {
            if let Some(hint) = number_shape(&lines, height) {
                super::dialogue::add_hint(system, &hint);
            }
        }
    }
    request
}

#[cfg(test)]
mod tests {
    use super::*;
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
