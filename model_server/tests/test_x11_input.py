import pytest

from x11_input import PASTE_AT, type_text


@pytest.mark.parametrize("text", ["x" * PASTE_AT, "字", "one\ntwo", '$(echo bad) "' * 30])
def test_clipboard_payload_is_data(text):
    calls = []
    assert type_text(calls.append, text) == "clipboard"
    [argv] = calls
    assert argv[:2] == ["bash", "-c"] and argv[-1] == text
    assert text not in argv[2] and "cmp -s" in argv[2]
    assert "ctrl+shift+v" in argv[2] and "ctrl+v" in argv[2]


def test_short_and_uncertain_inputs():
    calls = []
    assert type_text(calls.append, "-" * (PASTE_AT - 1)) == "keyboard"
    assert calls.pop()[-2:] == ["--", "-" * (PASTE_AT - 1)]

    def timeout(args):
        calls.append(args)
        raise TimeoutError()

    with pytest.raises(TimeoutError):
        type_text(timeout, "x" * 600)
    assert len(calls) == 1
    for text in ["", "\0"]:
        with pytest.raises(ValueError):
            type_text(calls.append, text)
