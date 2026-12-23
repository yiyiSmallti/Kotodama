"""Finding a remembered button again, and never a look-alike. Every picture goes through its own JPEG."""

from __future__ import annotations

import io
import time

import numpy as np
import pytest
from PIL import Image, ImageDraw, ImageFont

from kotodama_model.match import Found, cut, difference, find, same

SIZE = (1280, 720)
GREY = (225, 228, 235)


def jpeg(image: Image.Image, quality: int = 75) -> Image.Image:
    data = io.BytesIO()
    image.save(data, "JPEG", quality=quality)
    return Image.open(io.BytesIO(data.getvalue()))


def desktop() -> Image.Image:
    """A wallpaper that is different everywhere, so that a moved window has another background."""
    down, across = np.mgrid[: SIZE[1], : SIZE[0]]
    waves = 150 + 40 * np.sin(across / 50 + down / 70)
    return Image.fromarray(np.stack([60 + across / 12, 90 + down / 8, waves], axis=2).astype("uint8"))


def button(draw, x, y, text="", fill=GREY, ink=(40, 40, 40), size=14, width=104, height=44):
    draw.rounded_rectangle((x, y, x + width, y + height), 6, fill=fill, outline=(150, 150, 160))
    draw.text((x + width // 2, y + height // 2), text, fill=ink, font=ImageFont.load_default(size), anchor="mm")


def board(left: int, top: int, labels: list[str], fills=None, size=14) -> tuple[Image.Image, list[tuple[int, int]]]:
    """A window with a grid of buttons, and their middles."""
    image = desktop()
    draw = ImageDraw.Draw(image)
    draw.rectangle((left, top, left + 720, top + 60 + (len(labels) + 5) // 6 * 56), fill=(250, 250, 250))
    draw.rectangle((left, top, left + 720, top + 30), fill=(50, 50, 60))
    middles = []
    for index, label in enumerate(labels):
        x, y = left + 16 + index % 6 * 116, top + 44 + index // 6 * 56
        button(draw, x, y, label, fill=fills[index] if fills else GREY, size=size)
        middles.append((x + 52, y + 22))
    return image, middles


def icons(places: list[tuple[int, int]]) -> Image.Image:
    image = Image.new("RGB", SIZE, (245, 245, 245))
    draw = ImageDraw.Draw(image)
    for x, y in places:
        draw.rectangle((x + 8, y + 8, x + 40, y + 40), fill=(40, 110, 220))
        draw.ellipse((x + 16, y + 16, x + 32, y + 32), fill=(255, 220, 40))
    return image


ICON = (0, 0, 48, 48)


def test_same_up_to_jpeg_noise():
    image, _ = board(100, 80, [f"S{n}" for n in range(1, 25)])
    assert same(jpeg(image, 70), jpeg(image, 85))
    assert same(image, jpeg(image, 70))
    assert not same(image, image.crop((0, 0, 1280, 719)))


@pytest.mark.parametrize("other", [("S18", GREY), ("S17", (235, 215, 215)), ("", GREY)])
def test_a_digit_a_tint_or_a_missing_label_is_not_the_same(other):
    pictures = []
    for text, fill in (("S17", GREY), other):
        image = Image.new("RGB", (120, 60), (250, 250, 250))
        button(ImageDraw.Draw(image), 8, 8, text, fill)
        pictures.append(jpeg(image, 70))
    assert not same(*pictures)


@pytest.mark.parametrize("size", [11, 14, 18])
def test_every_button_of_a_grid_is_found_in_a_moved_window(size):
    labels = [f"S{n:02}" for n in range(1, 25)]
    before, middles = board(100, 80, labels, size=size)
    after, moved = board(333, 197, labels, size=size)
    before, after = jpeg(before, 80), jpeg(after, 72)
    for number in (6, 7, 9, 16, 17):  # S07, S08, S10, S17, S18
        anchor, offset = cut(before, *middles[number])
        found = find(anchor, after)
        assert found, labels[number]
        assert abs(found.x + offset[0] - moved[number][0]) <= 1
        assert abs(found.y + offset[1] - moved[number][1]) <= 1


def test_a_look_alike_is_not_taken_when_the_button_is_gone():
    labels = [f"S{n}" for n in range(10, 28)]
    before, middles = board(100, 80, labels)
    anchor, _ = cut(jpeg(before), *middles[7])
    without = ["S18" if label == "S17" else label for label in labels]
    after = jpeg(board(140, 95, without)[0])
    assert find(anchor, after) is None
    assert find(anchor, after, near=(0, 0)) is None


def test_buttons_that_differ_only_by_colour():
    red, green = (205, 60, 60), (60, 145, 60)  # about the same brightness
    before, middles = board(100, 80, ["Go"] * 6, [green, green, red, green, green, green])
    after, moved = board(180, 233, ["Go"] * 6, [green, green, green, green, red, green])
    anchor, offset = cut(jpeg(before), *middles[2])
    found = find(anchor, jpeg(after))
    assert found and (found.x + offset[0], found.y + offset[1]) == pytest.approx(moved[4], abs=1)
    assert find(anchor, jpeg(board(180, 233, ["Go"] * 6, [green] * 6)[0])) is None


def test_a_repeated_icon_needs_near_and_near_must_be_exact():
    places = [(101, 100), (301, 100), (500, 333)]
    image = jpeg(icons(places))
    anchor = jpeg(icons([(0, 0)])).crop(ICON)
    assert find(anchor, image) is None
    found = find(anchor, image, near=(302, 99))
    assert found and (found.x, found.y) == pytest.approx((301, 100), abs=1)
    assert find(anchor, image, near=(306, 100)) is None
    # Alone, it does not matter where it was.
    found = find(anchor, jpeg(icons([(500, 333)])), near=(301, 100))
    assert found and (found.x, found.y) == pytest.approx((500, 333), abs=1)


def test_cut_takes_as_much_as_it_needs():
    row = [(200, 300), (400, 300), (600, 300)]
    image = icons(row)
    ImageDraw.Draw(image).text((484, 316), "Mail", fill=(20, 20, 20), font=ImageFont.load_default(16))
    image = jpeg(image)
    anchor, offset = cut(image, 424, 324)
    assert anchor.width > 96  # the text beside the icon is what makes it special
    found = find(anchor, image)
    assert (found.x + offset[0], found.y + offset[1]) == (424, 324)
    many = icons([(x, y) for x in range(0, 1280, 64) for y in range(0, 704, 64)])
    assert cut(many, 664, 344) is None


def test_cut_in_a_corner_and_outside():
    image, _ = board(0, 0, ["One", "Two", "Three"])
    ImageDraw.Draw(image).text((2, 2), "File", fill="white", font=ImageFont.load_default(16))
    anchor, offset = cut(image, 3, 5)
    assert offset == (3, 5) and find(anchor, jpeg(image)) == Found(0, 0)
    assert cut(image, 1280, 5) is None and cut(image, -1, 5) is None


@pytest.mark.filterwarnings("error")
def test_plain_areas_are_never_found():
    plain = Image.new("RGB", SIZE, (240, 240, 240))
    window, middles = board(100, 80, ["Save", "Open"])
    anchor, _ = cut(window, *middles[0])
    assert find(anchor, plain) is None
    assert find(plain.crop((0, 0, 96, 48)), plain) is None
    assert find(plain.crop((0, 0, 96, 48)), window, near=(110, 300)) is None
    assert cut(plain, 600, 300) is None
    # A long line looks the same all along.
    ImageDraw.Draw(plain).line((0, 300, 1280, 300), fill=(0, 0, 0), width=2)
    assert cut(plain, 600, 300) is None
    assert find(window, plain.crop((0, 0, 200, 100))) is None


def test_a_covered_button_is_not_found():
    before, middles = board(100, 80, ["Save", "Open", "Close"])
    anchor, offset = cut(jpeg(before), *middles[1])
    x, y = middles[1]
    corner = before.copy()
    ImageDraw.Draw(corner).rectangle((x + 20, y + 5, x + 300, y + 200), fill=(255, 255, 255), outline=(90, 90, 90))
    assert find(anchor, jpeg(corner)) is None
    assert find(anchor, jpeg(corner), near=(x - offset[0], y - offset[1])) is None


def test_difference_is_the_largest_connected_change():
    before, _ = board(100, 80, ["Save", "Open", "Close"])
    assert difference(jpeg(before, 70), jpeg(before, 85)) is None
    after = before.copy()
    draw = ImageDraw.Draw(after)
    draw.ellipse((1200, 20, 1212, 32), fill=(255, 0, 0))
    draw.rectangle((500, 400, 800, 520), fill=(255, 255, 255))
    draw.text((520, 420), "Saved. Do you want to open it?", fill=(0, 0, 0), font=ImageFont.load_default(16))
    x1, y1, x2, y2 = difference(jpeg(before), jpeg(after))
    assert (x1, y1, x2, y2) == pytest.approx((500, 400, 800, 520), abs=16)
    assert x1 <= 500 and y1 <= 400 and x2 >= 800 and y2 >= 520


def test_difference_sees_a_word_and_a_lamp():
    before = Image.new("RGB", (301, 203), (245, 245, 245))
    word, lamp = before.copy(), before.copy()
    ImageDraw.Draw(word).text((230, 180), "Done now", fill=(90, 90, 90), font=ImageFont.load_default(13))
    ImageDraw.Draw(lamp).ellipse((50, 50, 58, 58), fill=(60, 200, 80))
    x1, y1, x2, y2 = difference(jpeg(before), jpeg(word))
    assert 216 <= x1 <= 232 and x2 >= 280 and 168 <= y1 <= 184 and y2 <= 203
    x1, y1, x2, y2 = difference(jpeg(before), jpeg(lamp))
    assert 40 <= x1 <= 50 and 58 < x2 <= 72 and 40 <= y1 <= 50 and 58 < y2 <= 72


def test_a_search_is_fast_enough():
    labels = [f"S{n:02}" for n in range(1, 37)]
    before, middles = board(100, 80, labels)
    anchor, _ = cut(before, *middles[16])
    image = jpeg(board(333, 197, labels)[0])
    took = []
    for _ in range(3):
        start = time.process_time()  # other programs on the machine do not count
        assert find(anchor, image)
        took.append(time.process_time() - start)
    assert min(took) < 0.3
