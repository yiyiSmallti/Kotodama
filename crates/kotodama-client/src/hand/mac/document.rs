//! Local compare-and-edit for a focused, visible, file-backed native text area.
//! No AX text, filename, selection, or application identifiers go to the service.
//! The gateway sees only availability and a receipt for a proposed literal.
use super::{sys, Win};
use crate::{executor::FrameHint, input::ActionTiming, keep_off::KeepOff};
use anyhow::{ensure, Context, Result};
use kotodama_proto::DocumentOp;
use objc2_core_foundation::{CFBoolean, CFRetained, CFString, CFType};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    ptr::NonNull,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

#[repr(C)]
#[derive(Default, Clone, Copy, PartialEq, Debug)]
struct Range {
    location: isize,
    length: isize,
}
const CF_RANGE: u32 = 4;
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C-unwind" {
    fn AXValueCreate(kind: u32, data: *const Range) -> Option<NonNull<CFType>>;
    fn AXValueGetValue(value: &CFType, kind: u32, data: *mut Range) -> u8;
    fn AXValueGetTypeID() -> usize;
    fn CFGetTypeID(value: &CFType) -> usize;
    fn AXUIElementIsAttributeSettable(element: &CFType, name: &CFString, settable: *mut u8) -> i32;
}
fn range(el: &CFType, attr: &'static str) -> Option<Range> {
    let value = sys::get(el, attr)?;
    let mut r = Range::default();
    // SAFETY: only a CFRange AXValue may fill this two-CFIndex buffer.
    unsafe {
        (CFGetTypeID(&value) == AXValueGetTypeID()
            && AXValueGetValue(&value, CF_RANGE, &mut r) != 0)
            .then_some(r)
    }
}
fn string(el: &CFType, attr: &'static str) -> Option<String> {
    Some(sys::get(el, attr)?.downcast::<CFString>().ok()?.to_string())
}
fn editable(el: &CFType, attr: &'static str) -> bool {
    let mut yes = 0;
    unsafe {
        AXUIElementIsAttributeSettable(el, &CFString::from_static_str(attr), &mut yes) == 0
            && yes != 0
    }
}
fn digest(v: &str) -> u64 {
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

#[derive(PartialEq, Clone, Copy)]
struct Identity {
    win: Win,
    file: u64,
    contents: u64,
}
pub(crate) struct Stamp {
    identity: Identity,
    edited: bool,
    when: Instant,
}
struct Snapshot {
    element: CFRetained<CFType>,
    window: CFRetained<CFType>,
    id: Identity,
    name: String,
    text: String,
}
fn snapshot(excluded: &[u32]) -> Option<Snapshot> {
    if sys::secret() {
        return None;
    }
    let pid = sys::front()?;
    if pid <= 0 || excluded.contains(&(pid as u32)) {
        return None;
    }
    let bound = |el: &CFType| unsafe { sys::AXUIElementSetMessagingTimeout(el, 0.15) == 0 };
    let app = sys::program(pid)?;
    if !bound(&app) {
        return None;
    }
    let window = sys::get(&app, "AXFocusedWindow")?;
    let element = sys::get(&app, "AXFocusedUIElement")?;
    if !bound(&window) || !bound(&element) {
        return None;
    }
    let win = Win {
        pid,
        id: sys::number(&window)?,
    };
    let mut owner = 0;
    if unsafe { sys::AXUIElementGetPid(&element, &mut owner) } != 0
        || owner != pid
        || sys::number(&element) != Some(win.id)
        || string(&window, "AXSubrole")? != "AXStandardWindow"
        || string(&element, "AXRole")? != "AXTextArea"
        || string(&element, "AXSubrole").is_some_and(|s| s.contains("Secure"))
        || !editable(&element, "AXSelectedTextRange")
        || !editable(&element, "AXSelectedText")
    {
        return None;
    }
    let file = string(&window, "AXDocument")?;
    if !file.starts_with("file:///") || !super::shown().iter().any(|s| s.win == win && s.level == 0)
    {
        return None;
    }
    let visible = range(&element, "AXVisibleCharacterRange")?;
    if visible.location != 0 || !(1..=32_768).contains(&visible.length) {
        return None;
    }
    let count = sys::get(&element, "AXNumberOfCharacters")?
        .downcast::<objc2_core_foundation::CFNumber>()
        .ok()?
        .as_i64()?;
    if count < 1 || count > visible.length as i64 {
        return None;
    }
    let name =
        objc2_foundation::NSURL::URLWithString(&objc2_foundation::NSString::from_str(&file))?
            .lastPathComponent()?
            .to_string();
    let text = string(&element, "AXValue")?;
    if text.encode_utf16().count() != count as usize
        || text.contains(['\0', '\u{fffc}'])
        || sys::secret()
        || sys::front() != Some(pid)
    {
        return None;
    }
    Some(Snapshot {
        element,
        window,
        name,
        id: Identity {
            win,
            file: digest(&file),
            contents: digest(&text),
        },
        text,
    })
}

pub(crate) fn bind(
    hint: &FrameHint,
    excluded: &[u32],
    cancelled: &AtomicBool,
    requested: Option<&str>,
) -> bool {
    let snap = snapshot(excluded).filter(|s| requested.is_none_or(|n| n == s.name));
    let mut proof = hint.document.lock().unwrap();
    if cancelled.load(Ordering::Acquire) {
        return false;
    }
    *proof = snap.map(|s| Stamp {
        identity: s.id,
        edited: false,
        when: Instant::now(),
    });
    proof.is_some()
}

struct Change {
    selection: Range,
    inserted: String,
    expected: String,
}
// A screenshot cannot reliably identify the length of a run of spaces.
// Fold only repeated ASCII spaces, retaining a byte map to the real text.
// Never fold tabs, line breaks, punctuation, case, numbers or letters.
fn spaces(s: &str) -> (String, Vec<usize>) {
    let mut folded = String::with_capacity(s.len());
    let mut offsets = Vec::with_capacity(s.len() + 1);
    for (index, ch) in s.char_indices() {
        if ch == ' ' && folded.ends_with(' ') {
            continue;
        }
        folded.push(ch);
        offsets.extend(index..index + ch.len_utf8());
    }
    offsets.push(s.len());
    (folded, offsets)
}
fn locate<'a>(before: &'a str, anchor: &str) -> Option<(usize, &'a str)> {
    if !anchor.contains(' ') || !before.contains("  ") && !anchor.contains("  ") {
        let start = before.find(anchor)?;
        return (before.rfind(anchor) == Some(start))
            .then(|| (start, &before[start..start + anchor.len()]));
    }
    let (folded, offsets) = spaces(before);
    let key = spaces(anchor).0;
    let i = folded.find(&key)?;
    if folded.rfind(&key) != Some(i) {
        return None;
    }
    let actual = &before[offsets[i]..offsets[i + key.len()]];
    if actual != anchor && (anchor.starts_with(' ') || anchor.ends_with(' ')) {
        return None;
    }
    Some((offsets[i], actual))
}

// Select the minimum changed span so that styles and whitespace around the
// replacement never get rewritten. Inexact spacing is permitted only in
// unchanged context. The text removed must still match byte-for-byte.
fn replacement(
    start: usize,
    original: &str,
    anchor: &str,
    text: &str,
) -> Option<(usize, usize, String)> {
    let shared = |a: &str, b: &str| {
        a.chars()
            .zip(b.chars())
            .take_while(|(x, y)| x == y)
            .map(|(c, _)| c.len_utf8())
            .sum::<usize>()
    };
    let prefix = shared(anchor, text);
    let suffix = anchor[prefix..]
        .chars()
        .rev()
        .zip(text[prefix..].chars().rev())
        .take_while(|(x, y)| x == y)
        .map(|(c, _)| c.len_utf8())
        .sum::<usize>();
    let old = &anchor[prefix..anchor.len() - suffix];
    let new = &text[prefix..text.len() - suffix];
    if new.is_empty() && !old.is_empty() && anchor == original {
        return Some((start, original.len(), text.to_owned()));
    }
    if old == new || new.is_empty() {
        return None;
    }
    let at = if anchor == original {
        prefix
    } else {
        let (norm, offsets) = spaces(original);
        let left = spaces(&anchor[..prefix]).0;
        let right = spaces(&anchor[anchor.len() - suffix..]).0;
        if norm != format!("{left}{old}{right}")
            || old.contains(' ')
            || new.contains(' ')
            || old.is_empty()
        {
            return None;
        }
        offsets[left.len()]
    };
    if !original[at..].starts_with(old) {
        return None;
    }
    Some((start + at, old.len(), new.to_owned()))
}

fn prepare(before: &str, operation: DocumentOp, anchor: &str, text: &str) -> Option<Change> {
    if anchor.trim().is_empty()
        || anchor.len() > 4096
        || text.trim().is_empty()
        || text.chars().count() > 4000
        || [anchor, text]
            .iter()
            .any(|s| s.chars().any(|c| c.is_control() && c != '\n'))
    {
        return None;
    }
    let (start, original) = locate(before, anchor)?;
    let (at, len, inserted) = match operation {
        DocumentOp::Replace => replacement(start, original, anchor, text)?,
        DocumentOp::AppendLine => {
            let content = before.trim_end_matches('\n');
            if content.ends_with(text.trim_end_matches('\n')) {
                return None;
            }
            (content.len(), 0, format!("\n{}", text.trim_matches('\n')))
        }
        DocumentOp::PrependLine => {
            if before
                .trim_start_matches('\n')
                .starts_with(text.trim_start_matches('\n'))
            {
                return None;
            }
            (0, 0, format!("{}\n", text.trim_matches('\n')))
        }
    };
    let selection = Range {
        location: before[..at].encode_utf16().count() as isize,
        length: before[at..at + len].encode_utf16().count() as isize,
    };
    let mut expected = before.to_string();
    expected.replace_range(at..at + len, &inserted);
    (expected != before && expected.encode_utf16().count() <= 32_768).then_some(Change {
        selection,
        inserted,
        expected,
    })
}

fn take(hint: &FrameHint, edited: bool) -> Result<Stamp> {
    hint.document
        .lock()
        .unwrap()
        .take()
        .filter(|s| s.edited == edited && s.when.elapsed() < Duration::from_secs(120))
        .context("document binding missing or expired")
}
pub(crate) fn before_save(hint: &FrameHint) -> Result<Stamp> {
    let stamp = take(hint, true)?;
    stamp.check()?;
    Ok(stamp)
}
impl Stamp {
    fn current(&self) -> Result<Snapshot> {
        snapshot(&[])
            .filter(|s| self.identity == s.id)
            .context("foreground document or content changed")
    }
    pub(crate) fn check(&self) -> Result<()> {
        self.current().map(drop)
    }
    pub(crate) fn saved(self, timing: &ActionTiming) -> Result<()> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            timing.pause(Duration::from_millis(80));
            ensure!(!timing.cancelled(), "save verification cancelled");
            timing.check_user()?;
            let now = self.current()?;
            // Some AppKit editors publish AXEdited on the close button.
            if sys::get(&now.window, "AXEdited")
                .or_else(|| {
                    sys::get(&now.window, "AXCloseButton").and_then(|b| sys::get(&b, "AXEdited"))
                })
                .and_then(|v| v.downcast::<CFBoolean>().ok())
                .is_some_and(|v| !v.value())
            {
                return Ok(());
            }
        }
        anyhow::bail!("save requested but the editor did not confirm a clean document")
    }
}

pub(crate) fn edit(
    hint: &FrameHint,
    operation: DocumentOp,
    anchor: &str,
    text: &str,
    timing: &ActionTiming,
    keep: &KeepOff,
) -> Result<()> {
    let stamp = take(hint, false)?;
    let before = stamp.current()?;
    let change = prepare(&before.text, operation, anchor, text)
        .context("document anchor missing, ambiguous or edit already present")?;
    let guard = || -> Result<()> {
        keep.keyboard()?;
        timing.check_user()?;
        ensure!(
            !timing.cancelled() && !sys::secret() && sys::front() == Some(stamp.identity.win.pid),
            "document input interrupted"
        );
        Ok(())
    };
    guard()?;
    // SAFETY: AXValueCreate copies this live CFRange immediately. Set only
    // the selected span on the exact element, never a replacement AXValue.
    let value = unsafe {
        CFRetained::from_raw(
            AXValueCreate(CF_RANGE, &change.selection).context("invalid text range")?,
        )
    };
    let set = |name, value: &CFType| unsafe {
        sys::AXUIElementSetAttributeValue(&before.element, &CFString::from_static_str(name), value)
            == 0
    };
    ensure!(set("AXSelectedTextRange", &value), "selection refused");
    timing.sent_input();
    let selected = stamp.current()?;
    ensure!(
        selected.element == before.element
            && range(&before.element, "AXSelectedTextRange") == Some(change.selection),
        "selection changed"
    );
    guard()?;
    ensure!(
        set("AXSelectedText", &CFString::from_str(&change.inserted)),
        "editor refused text replacement"
    );
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(600) {
        guard()?;
        if let Some(after) = snapshot(&[]) {
            ensure!(
                after.element == before.element
                    && after.id.win == before.id.win
                    && after.id.file == before.id.file,
                "editor focus changed"
            );
            if after.text == change.expected {
                *hint.document.lock().unwrap() = Some(Stamp {
                    identity: after.id,
                    edited: true,
                    when: Instant::now(),
                });
                return Ok(());
            }
            ensure!(after.text == before.text, "editor changed unexpected text");
        }
        timing.pause(Duration::from_millis(15));
    }
    anyhow::bail!("document edit not verified; check text before continuing")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserve_layout_without_fuzzy_replacement() {
        use DocumentOp::Replace;
        let change = prepare(
            "💾列  初稿    完成\n",
            Replace,
            "列 初稿 完成",
            "列 终稿 完成",
        )
        .unwrap();
        assert_eq!(change.expected, "💾列  终稿    完成\n");
        assert_eq!(
            change.selection,
            Range {
                location: 5,
                length: 1
            }
        );
        assert_eq!(change.inserted, "终");
        for body in [
            "列 初稿 完成\n列  初稿  完成",
            "列  初稾  完成",
            "列  初稿\n完成",
            "列\t初稿 完成",
        ] {
            assert!(prepare(body, Replace, "列 初稿 完成", "列 终稿 完成").is_none());
        }
        assert!(prepare("a  b  c", Replace, "a b c", "other").is_none());
    }
    #[test]
    fn only_exact_unambiguous_spans_and_utf16_offsets() {
        use DocumentOp::*;
        let text = "🗂台账\nαβ\n\n";
        let cut = prepare(text, Replace, "αβ", "蓝色").unwrap();
        assert_eq!(
            cut.selection,
            Range {
                location: 5,
                length: 2
            }
        );
        assert_eq!(cut.expected, "🗂台账\n蓝色\n\n");
        assert_eq!(
            prepare(text, AppendLine, "台账", "末尾").unwrap().expected,
            "🗂台账\nαβ\n末尾\n\n"
        );
        assert_eq!(
            prepare(text, PrependLine, "αβ", "报告").unwrap().expected,
            format!("报告\n{text}")
        );
        for (before, needle, new) in [
            ("aaaa", "aa", "xx"),
            ("abc", "x", "y"),
            ("abc", "c", "c"),
            ("abc", "c", "a\tb"),
        ] {
            assert!(prepare(before, Replace, needle, new).is_none());
        }
        assert!(prepare(text, AppendLine, "台账", "αβ").is_none());
    }
}
