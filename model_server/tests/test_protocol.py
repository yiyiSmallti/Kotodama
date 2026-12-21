import pytest

from kotodama_model import Audio, Frame, Kind, ProtocolError, decode, encode
from kotodama_model.protocol import HEADER_LEN


def test_header_is_20_bytes():
    assert HEADER_LEN == 20


def test_video_roundtrip_matches_wire_layout():
    f = Frame(7, 123_456, 1280, 720, b"\xff\xd8jpeg")
    buf = encode(Kind.VIDEO, f)
    assert buf[:4] == b"KT\x01\x01"
    assert int.from_bytes(buf[4:8], "little") == 7
    assert int.from_bytes(buf[8:16], "little") == 123_456
    assert int.from_bytes(buf[16:18], "little") == 1280
    assert int.from_bytes(buf[18:20], "little") == 720
    p = decode(buf)
    assert p.kind == Kind.VIDEO and p.body == f


def test_audio_roundtrip():
    a = Audio(3, 9, 16_000, 1, b"\x01\x00" * 320)
    p = decode(encode(Kind.AUDIO_IN, a))
    assert p.kind == Kind.AUDIO_IN and p.body == a
    assert p.body.duration_s == pytest.approx(0.02)


def test_crop_kind():
    f = Frame(0, 1, 960, 960, b"x")
    assert decode(encode(Kind.CROP, f)).kind == Kind.CROP


@pytest.mark.parametrize(
    "buf",
    [
        b"KT\x01",
        b"XX" + bytes(18),
        b"KT\x02\x01" + bytes(16),
        b"KT\x01\x09" + bytes(16),
        b"KT\x01\x02" + bytes(16) + b"\x00",
    ],
)
def test_rejects_bad_packets(buf):
    with pytest.raises(ProtocolError):
        decode(buf)
