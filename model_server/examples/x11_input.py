"""Text input for disposable X11 benchmark desktops with xclip and xdotool.

Call with an argv runner on the target desktop. The clipboard is replaced.
The runner must raise on errors. A timeout can mean partial or delayed delivery,
so never retry with another input method after dispatch.
"""

PASTE_AT = 80

# Only the fixed program is interpreted. The input is a separate argv entry.
# Keep the clipboard readback inside the guest. It verifies staging, not delivery.
_PASTE = r"""
set -euo pipefail
window=$(xdotool getactivewindow)
class=$(xprop -id "$window" WM_CLASS)
case "${class,,}" in
    *terminal*|*xterm*|*tilix*|*konsole*|*alacritty*|*kitty*) chord=ctrl+shift+v ;;
    *) chord=ctrl+v ;;
esac
printf %s "$1" | xclip -selection clipboard -in >/dev/null 2>&1
xclip -selection clipboard -out | cmp -s - <(printf %s "$1")
[[ $(xdotool getactivewindow) == "$window" ]]
xdotool key --clearmodifiers "$chord"
"""


def type_text(run, text: str) -> str:
    """Send one prepared input. The caller handles a separate submit key."""
    if not text or "\0" in text:
        raise ValueError("expected nonempty text without NUL")
    if len(text) >= PASTE_AT or not (text.isascii() and text.isprintable()):
        run(["bash", "-c", _PASTE, "paste", text])
        return "clipboard"
    run(["xdotool", "type", "--clearmodifiers", "--delay", "2", "--", text])
    return "keyboard"
