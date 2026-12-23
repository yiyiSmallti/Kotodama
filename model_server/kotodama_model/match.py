"""Finds a remembered piece of the screen again: a button that a skill clicked before, wherever its window is now.

Clicking the wrong look-alike is the worst that can happen, so everything here answers None when it is not sure. Every
picture was a JPEG once, each compressed on its own, so equal pictures are never equal in their bytes. What counts is
the mean over a few pixels: compression hardly moves it, while another digit or another colour does. How much noise is
allowed depends on the contrast around the spot, because JPEG noise stays close to edges.
"""

from __future__ import annotations

from dataclasses import dataclass

import numpy as np
from PIL import Image

Box = tuple[int, int, int, int]

# A picture is "the same" when no spot differs by more than BASE + SLOPE * (the contrast around it). Measured with
# rendered buttons at JPEG quality 70 to 85: see tests/test_match.py.
LUMA_BASE, LUMA_SLOPE = 5.0, 0.04
COLOUR_BASE, COLOUR_SLOPE, COLOUR_MOST = 4.0, 0.11, 15.0
# The first pixels of a cut-out carry the noise of an edge that may lie just outside it.
RIM, RIM_CONTRAST = 8, 60.0
# Another place that misses "the same" by less than this factor still counts as a look-alike.
RIVAL = 1.25
# `cut` asks for more, because the picture will be compressed differently when it is looked for.
CLEARLY_OTHER = 1.6

FLAT = 16.0  # an anchor with less contrast than this is a plain area: it is everywhere
MAX_CANDIDATES = 400
SIZES = ((96, 48), (160, 96), (256, 144), (384, 216))
CELL = 8
NEVER_NOISE = 30.0  # a whole cell that differs by this much is another picture under any allowance


@dataclass
class Found:
    """The top left corner of the anchor in the image."""

    x: int
    y: int


def same(a: Image.Image, b: Image.Image) -> bool:
    """True when both have one size and show the same picture, up to JPEG noise."""
    if a.size != b.size:
        return False
    first, second = _pixels(a), _pixels(b)
    return _score(first, second, np.maximum(_contrast(first), _contrast(second))) <= 1


def find(anchor: Image.Image, image: Image.Image, near: tuple[int, int] | None = None) -> Found | None:
    """Where the anchor is in the image, or None if it is not there or could be in more than one place.

    `near` is where its top left corner was before. It only decides between several places, and only when one of them
    is exactly there.
    """
    return _Search(image).find(_pixels(anchor), near)


def cut(image: Image.Image, x: int, y: int) -> tuple[Image.Image, tuple[int, int]] | None:
    """The smallest patch around a point that is unmistakable in the image, and where the point is in the patch."""
    if not (0 <= x < image.width and 0 <= y < image.height):
        return None
    search = _Search(image)
    tried = None
    for width, height in SIZES:
        width, height = min(width, image.width), min(height, image.height)
        if (width, height) == tried:
            break
        tried = (width, height)
        left = min(max(x - width // 2, 0), image.width - width)
        top = min(max(y - height // 2, 0), image.height - height)
        if search.unmistakable(left, top, width, height):
            patch = image.convert("RGB").crop((left, top, left + width, top + height))
            return patch, (x - left, y - top)
    return None


def difference(a: Image.Image, b: Image.Image) -> Box | None:
    """The box around the largest connected change, in steps of 8 px, or None when nothing changed."""
    if a.size != b.size:
        return (0, 0, b.width, b.height)
    first, second = _pixels(a), _pixels(b)
    excess = _excess(first, second, np.maximum(_contrast(first), _contrast(second)))
    changed = {(int(row), int(column)) for row, column in np.argwhere(_blocks(excess, np.max) > 1)}
    largest: list[tuple[int, int]] = []
    while changed:
        group = [changed.pop()]
        for row, column in group:  # grows while it is walked
            for near_row in range(row - 2, row + 3):  # one empty cell between letters or lines does not part them
                for near_column in range(column - 2, column + 3):
                    if (near_row, near_column) in changed:
                        changed.remove((near_row, near_column))
                        group.append((near_row, near_column))
        if len(group) > len(largest):
            largest = group
    if not largest:
        return None
    rows, columns = zip(*largest)
    return (
        min(columns) * CELL,
        min(rows) * CELL,
        min((max(columns) + 1) * CELL, a.width),
        min((max(rows) + 1) * CELL, a.height),
    )


class _Search:
    """One image that several anchors are looked for in."""

    def __init__(self, image: Image.Image) -> None:
        self.pixels = _pixels(image)
        self.contrast = _contrast(self.pixels)
        self.height, self.width = self.pixels.shape[:2]
        self._shape = (_fast_length(self.height), _fast_length(self.width))
        self._spectrum = None
        self._energy = None

    def find(self, anchor: np.ndarray, near: tuple[int, int] | None) -> Found | None:
        if self._hopeless(anchor):
            return None
        places, all_seen = self._places(anchor, RIVAL, stop_at=2 if near is None else None)
        exact = [(x, y) for score, x, y in places if score <= 1]
        if all_seen and len(places) == 1 and exact:
            return Found(*exact[0])
        if near is not None:
            there = [(x, y) for x, y in exact if abs(x - near[0]) <= 2 and abs(y - near[1]) <= 2]
            if len(there) == 1:
                return Found(*there[0])
        return None

    def unmistakable(self, left: int, top: int, width: int, height: int) -> bool:
        anchor = self.pixels[top : top + height, left : left + width]
        if self._hopeless(anchor):
            return False
        places, all_seen = self._places(anchor, CLEARLY_OTHER, stop_at=2)
        return all_seen and [(x, y) for _, x, y in places] == [(left, top)]

    def _hopeless(self, anchor: np.ndarray) -> bool:
        height, width = anchor.shape[:2]
        if height > self.height or width > self.width or height < CELL or width < CELL:
            return True
        return float(np.ptp(anchor, axis=(0, 1)).max()) < FLAT

    def _places(
        self, anchor: np.ndarray, limit: float, stop_at: int | None
    ) -> tuple[list[tuple[float, int, int]], bool]:
        """Every place whose score is within the limit, and whether all candidates were looked at."""
        height, width = anchor.shape[:2]
        distance = self._distance(anchor)
        # Generous: this only proposes places. It is the squared twin of the allowance in `_excess`.
        worst = 25 + 0.12 * float(anchor.var(axis=(0, 1)).sum())
        rows, columns = np.nonzero(distance <= worst)
        order = np.argsort(distance[rows, columns])
        coarse = _coarse(anchor)
        taken = np.zeros(distance.shape, dtype=bool)
        places: list[tuple[float, int, int]] = []
        looked_at = 0
        for y, x in zip(rows[order].tolist(), columns[order].tolist()):
            if taken[y, x]:
                continue
            if looked_at == MAX_CANDIDATES:
                return places, False
            looked_at += 1
            taken[max(y - 3, 0) : y + 4, max(x - 3, 0) : x + 4] = True
            here = np.s_[y : y + height, x : x + width]
            if np.abs(coarse - _coarse(self.pixels[here])).max() > NEVER_NOISE:
                continue
            score = _score(anchor, self.pixels[here], self.contrast[here])
            if score <= limit:
                places.append((score, x, y))
                if len(places) == stop_at:
                    return places, False
        return places, True

    def _distance(self, anchor: np.ndarray) -> np.ndarray:
        """The mean squared difference to the anchor at every place, by FFT.

        A correlation normalised by the contrast would be blind to colour and brightness, and would divide by zero on
        plain areas. This is not and does not.
        """
        height, width = anchor.shape[:2]
        if self._spectrum is None:
            self._spectrum = np.fft.rfft2(self.pixels, self._shape, axes=(0, 1))
            self._energy = np.zeros((self.height + 1, self.width + 1))
            np.cumsum(np.square(self.pixels).sum(axis=2), axis=0, dtype=np.float64, out=self._energy[1:, 1:])
            np.cumsum(self._energy, axis=1, out=self._energy)
        shifted = np.conj(np.fft.rfft2(anchor, self._shape, axes=(0, 1)))
        rows, columns = self.height - height + 1, self.width - width + 1
        product = np.fft.irfft2((self._spectrum * shifted).sum(axis=2), self._shape)[:rows, :columns]
        energy = self._energy
        below = energy[height:] - energy[:-height]
        around = below[:, width:] - below[:, :-width]
        return (around - 2 * product + float(np.square(anchor).sum())) / (height * width)


def _pixels(image: Image.Image) -> np.ndarray:
    """Brightness and two colour channels, around zero to keep the sums of the FFT small."""
    return np.asarray(image.convert("RGB").convert("YCbCr"), dtype=np.float32) - 128


def _score(a: np.ndarray, b: np.ndarray, contrast: np.ndarray) -> float:
    """How far the worst spot is from "the same": up to 1 is only noise."""
    return float(_excess(a, b, contrast).max(initial=0))


def _excess(a: np.ndarray, b: np.ndarray, contrast: np.ndarray) -> np.ndarray:
    """For every spot, its difference divided by the noise that is allowed there."""
    contrast = contrast.copy()
    for rim in (np.s_[:RIM], np.s_[-RIM:], np.s_[:, :RIM], np.s_[:, -RIM:]):
        contrast[rim] = np.maximum(contrast[rim], RIM_CONTRAST)
    delta = a - b
    # Brightness has the detail of letters. Colour is stored at half the size, so it is only sure over a wider area.
    luma = np.abs(_mean3(delta[..., 0])) / (LUMA_BASE + LUMA_SLOPE * contrast[..., 0])
    allowed = np.minimum(COLOUR_BASE + COLOUR_SLOPE * contrast[..., 1], COLOUR_MOST)
    colour = np.abs(_mean8(delta[..., 1:])).max(axis=2) / allowed
    return np.maximum(luma, colour)


def _coarse(pixels: np.ndarray) -> np.ndarray:
    """The mean brightness of whole cells: a cheap first look at a candidate."""
    height, width = pixels.shape[0] // CELL, pixels.shape[1] // CELL
    return pixels[: height * CELL, : width * CELL, 0].reshape(height, CELL, width, CELL).mean(axis=(1, 3))


def _mean3(values: np.ndarray) -> np.ndarray:
    """Zero on the outermost pixels: a mean over fewer pixels there would be mostly noise."""
    rows = values[:-2] + values[1:-1] + values[2:]
    return np.pad((rows[:, :-2] + rows[:, 1:-1] + rows[:, 2:]) / 9, 1)


def _mean8(values: np.ndarray) -> np.ndarray:
    padded = np.pad(values, ((4, 3), (4, 3), (0, 0)), mode="edge")
    for step in (1, 2, 4):
        padded = padded[:-step] + padded[step:]
        padded = padded[:, :-step] + padded[:, step:]
    return padded / 64


def _contrast(pixels: np.ndarray) -> np.ndarray:
    """The range of brightness, and of colour, within the JPEG blocks that can reach a spot."""
    spans = []
    for channel, reach in ((0, 1), (1, 2), (2, 2)):
        high = _spread(_blocks(pixels[..., channel], np.max), reach)
        low = -_spread(-_blocks(pixels[..., channel], np.min), reach)
        spans.append(high - low)
    cells = np.stack([spans[0], np.maximum(spans[1], spans[2])], axis=2)
    height, width = pixels.shape[:2]
    return cells.repeat(CELL, axis=0).repeat(CELL, axis=1)[:height, :width]


def _blocks(values: np.ndarray, reduce) -> np.ndarray:
    """One value for each cell of 8 px; cells at the right and bottom may be cut off."""
    height, width = values.shape
    padded = np.pad(values, ((0, -height % CELL), (0, -width % CELL)), mode="edge")
    return reduce(padded.reshape(padded.shape[0] // CELL, CELL, -1, CELL), axis=(1, 3))


def _spread(cells: np.ndarray, reach: int) -> np.ndarray:
    """The maximum over the neighbouring cells."""
    for _ in range(reach):
        padded = np.pad(cells, 1, mode="edge")
        rows = np.maximum(np.maximum(padded[:-2], padded[1:-1]), padded[2:])
        cells = np.maximum(np.maximum(rows[:, :-2], rows[:, 1:-1]), rows[:, 2:])
    return cells


def _fast_length(length: int) -> int:
    """The next length that only has the factors 2, 3 and 5, which the FFT is fast for."""
    while True:
        rest = length
        for factor in (2, 3, 5):
            while rest % factor == 0:
                rest //= factor
        if rest == 1:
            return length
        length += 1
