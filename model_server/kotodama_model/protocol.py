"""Kotodama realtime model protocol: binary media packets.

Every binary WebSocket message is a 20-byte little-endian header plus payload
(see docs/realtime-model-protocol.md):

    offset size field
    0      2    magic   = b"KT"
    2      1    version = 1
    3      1    kind    1 video/jpeg, 2 audio_in, 3 audio_out, 4 crop/jpeg, 5 tagged_audio_out
    4      4    seq     u32
    8      8    ts_us   u64
    16     2    a       video/crop: width    audio: sample_rate / 10
    18     2    b       video/crop: height   audio: channels
    20     ..   payload JPEG or interleaved s16le (kind 5 prefixes PCM with a u64 audio epoch)

JSON control messages are plain dicts tagged with "type"; this module only
deals with the binary side.
"""

from __future__ import annotations

import struct
from dataclasses import dataclass
from enum import IntEnum

MAGIC = b"KT"
VERSION = 1
HEADER = struct.Struct("<2sBBIQHH")
HEADER_LEN = HEADER.size  # 20


class Kind(IntEnum):
    VIDEO = 1
    AUDIO_IN = 2
    AUDIO_OUT = 3
    CROP = 4
    TAGGED_AUDIO_OUT = 5


class ProtocolError(ValueError):
    pass


@dataclass
class Frame:
    """A JPEG image: a stream frame (VIDEO) or a full-resolution crop (CROP)."""

    seq: int
    ts_us: int
    width: int
    height: int
    jpeg: bytes

    def image(self):
        """Decodes to a PIL image (needs Pillow)."""
        import io

        from PIL import Image

        return Image.open(io.BytesIO(self.jpeg)).convert("RGB")


@dataclass
class Audio:
    """Interleaved signed 16-bit little-endian PCM."""

    seq: int
    ts_us: int
    sample_rate: int
    channels: int
    pcm: bytes

    @property
    def duration_s(self) -> float:
        frames = len(self.pcm) // 2 // max(self.channels, 1)
        return frames / max(self.sample_rate, 1)


@dataclass
class Packet:
    kind: Kind
    body: Frame | Audio
    audio_epoch: int | None = None


def _validated_audio(rate: int, channels: int, pcm: bytes) -> None:
    if (not 8_000 <= rate <= 192_000 or rate % 10 or channels not in (1, 2)
            or not pcm or len(pcm) % (2 * channels)):
        raise ProtocolError("invalid tagged audio format or incomplete frame")


def encode(kind: Kind, body: Frame | Audio, *, audio_epoch: int | None = None) -> bytes:
    if kind == Kind.TAGGED_AUDIO_OUT:
        if not isinstance(body, Audio) or type(audio_epoch) is not int or not 0 <= audio_epoch < 2**64:
            raise ProtocolError("tagged speech requires audio and a u64 audio epoch")
        _validated_audio(body.sample_rate, body.channels, body.pcm)
        a, b = body.sample_rate // 10, body.channels
        payload = struct.pack("<Q", audio_epoch) + body.pcm
    elif audio_epoch is not None:
        raise ProtocolError("only tagged audio can carry an audio epoch")
    elif isinstance(body, Frame):
        a, b, payload = body.width, body.height, body.jpeg
    else:
        if len(body.pcm) % 2:
            raise ProtocolError("audio payload must be whole s16 samples")
        a, b, payload = body.sample_rate // 10, body.channels, body.pcm
    return HEADER.pack(MAGIC, VERSION, int(kind), body.seq, body.ts_us, a, b) + payload


def decode(buf: bytes) -> Packet:
    if len(buf) < HEADER_LEN:
        raise ProtocolError(f"packet shorter than header ({len(buf)} bytes)")
    magic, version, kind, seq, ts_us, a, b = HEADER.unpack_from(buf)
    if magic != MAGIC:
        raise ProtocolError("bad magic")
    if version != VERSION:
        raise ProtocolError(f"unsupported version {version}")
    try:
        kind = Kind(kind)
    except ValueError:
        raise ProtocolError(f"unknown media kind {kind}") from None
    payload = bytes(buf[HEADER_LEN:])
    if kind in (Kind.VIDEO, Kind.CROP):
        return Packet(kind, Frame(seq, ts_us, a, b, payload))
    epoch = None
    if kind == Kind.TAGGED_AUDIO_OUT:
        if len(payload) < 8:
            raise ProtocolError("missing audio interrupt id")
        epoch, = struct.unpack_from("<Q", payload)
        payload = payload[8:]
        _validated_audio(a * 10, b, payload)
    if len(payload) % 2:
        raise ProtocolError(f"audio payload has odd length {len(payload)}")
    return Packet(kind, Audio(seq, ts_us, a * 10, b, payload), epoch)
