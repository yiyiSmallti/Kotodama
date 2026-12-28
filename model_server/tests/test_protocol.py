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


def test_tagged_audio_wire_layout_and_incomplete_frames():
    a = Audio(15, 230, 24_000, 2, bytes([1, 0, 254, 255]))
    epoch = 0x0807060504030201
    wire = encode(Kind.TAGGED_AUDIO_OUT, a, audio_epoch=epoch)
    assert wire[:4] == b"KT\x01\x05"
    assert wire[20:] == bytes(range(1, 9)) + a.pcm
    p = decode(wire)
    assert p.kind == Kind.TAGGED_AUDIO_OUT and p.body == a and p.audio_epoch == epoch
    for n in range(len(wire)):
        with pytest.raises(ProtocolError):
            decode(wire[:n])
    for invalid in [None, -1, 2**64]:
        with pytest.raises(ProtocolError):
            encode(Kind.TAGGED_AUDIO_OUT, a, audio_epoch=invalid)
    with pytest.raises(ProtocolError):
        encode(Kind.AUDIO_OUT, a, audio_epoch=epoch)
    assert decode(encode(Kind.AUDIO_OUT, a)).audio_epoch is None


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
