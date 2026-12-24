//! X11 only. Stage and compare bytes in the desktop process. The actual paste
//! is a normal driver chord, so cancellation and keyboard ownership still apply.
use std::io::Write;
use std::process::{Command, Stdio};

const STAGE: &str = r#"
set -euo pipefail
for tool in xclip xprop cmp; do command -v "$tool" >/dev/null || exit 2; done
active() { xprop -root _NET_ACTIVE_WINDOW | awk '{print $NF}'; }
id=$(active)
[[ "$id" =~ ^0x[0-9a-fA-F]+$ && "$id" != 0x0 ]] || exit 2
class=$(xprop -id "$id" WM_CLASS)
[[ "$class" == *"="* ]] || exit 2
# Preserve trailing newlines. Neither text nor the previous clipboard is
# passed in process arguments or returned to the model.
IFS= read -r -d '' content || true
printf %s "$content" | xclip -selection clipboard -in >/dev/null 2>&1
xclip -selection clipboard -out | cmp -s - <(printf %s "$content")
[[ $(active) == "$id" ]] || exit 1
case "${class,,}" in
  *terminal*|*xterm*|*tilix*|*konsole*|*alacritty*|*kitty*) printf terminal ;;
  *) printf standard ;;
esac
"#;

/// None means no staging was attempted. Never fall back to typing on an
/// ambiguous result, loss of focus or failure after changing the clipboard.
pub(crate) fn stage(text: &str) -> anyhow::Result<Option<Vec<String>>> {
    if text.chars().take(80).count() < 80
        || text.contains('\0')
        || std::env::var_os("KOTODAMA_NO_CLIPBOARD").is_some()
        || std::env::var_os("DISPLAY").is_none()
        || std::env::var_os("WAYLAND_DISPLAY").is_some()
    {
        return Ok(None);
    }
    let child = Command::new("timeout")
        .args(["3", "bash", "--noprofile", "--norc", "-c", STAGE])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match child {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let sent = child.stdin.take().unwrap().write_all(text.as_bytes());
    let output = child.wait_with_output()?;
    match output.status.code() {
        Some(2 | 127) => return Ok(None),
        Some(124) => anyhow::bail!("clipboard staging timed out"),
        Some(0) => sent?,
        _ => anyhow::bail!("clipboard staging or focus check failed"),
    }
    Ok(Some(match output.stdout.as_slice() {
        b"terminal" => vec!["ctrl".into(), "shift".into()],
        b"standard" => vec!["ctrl".into()],
        _ => anyhow::bail!("unknown paste destination"),
    }))
}
