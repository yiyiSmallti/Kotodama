"""Kotodama realtime model protocol: binary media packets.

Every binary WebSocket message is a 20-byte little-endian header plus payload
(see docs/realtime-model-protocol.md):

    offset size field
    0      2    magic   = b"KT"
    2      1    version = 1
    3      1    kind    1 video/jpeg, 2 audio_in, 3 audio_out, 4 crop/jpeg
    4      4    seq     u32
    8      8    ts_us   u64
    16     2    a       video/crop: width    audio: sample_rate / 10
    18     2    b       video/crop: height   audio: channels
    20     ..   payload JPEG bytes, or interleaved s16le samples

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


def encode(kind: Kind, body: Frame | Audio) -> bytes:
    if isinstance(body, Frame):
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
    if len(payload) % 2:
        raise ProtocolError(f"audio payload has odd length {len(payload)}")
    return Packet(kind, Audio(seq, ts_us, a * 10, b, payload))
