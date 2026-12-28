#!/usr/bin/env python3
"""Qualify Mac audio routes locally (Python 3.9+, standard library only).

From the repository root:
  python3 -B packaging/test_mac_audio_routes.py --self-test
  python3 -B packaging/test_mac_audio_routes.py
  python3 -B packaging/test_mac_audio_routes.py --watch 30
  python3 -B packaging/test_mac_audio_routes.py --check-input

The default is a read-only CoreAudio snapshot. Counts include virtual devices;
one device can have both input and output streams. Rates are nominal Hz, null
when there is no default. No device names are queried or IDs printed.

During --watch, manually connect/disconnect a Bluetooth headset or unplug and
reconnect a USB device. Look for change events and restored defaults. Each
250 ms batch lists CoreAudio notifications (notified) and snapshot differences
(changed), including rate changes and swaps between devices at the same rate.
Zero events is a valid idle run. This probes macOS, not the running client.

ONLY --check-input opens the default mic for three seconds (after any watch).
Speak during that interval. macOS may ask for microphone permission or switch
Bluetooth profiles. RMS is normalized to full scale. Zero frames give null RMS,
all-zero PCM gives 0.0, and both set null_capture. No files, playback,
volume adjustments, route selection, or network access. JSON lines on stdout.
Exit 1 on probe failure, missing requested input, no frames or all-zero capture.
--self-test uses synthetic data only and works off Mac.
"""

import argparse
import ctypes as c
import json
import math
import sys
import time
from collections import deque
from contextlib import ExitStack
from dataclasses import dataclass
from typing import Optional


U32, PTR = c.c_uint32, c.c_void_p
SYSTEM = 1  # kAudioObjectSystemObject
NOTICES = {b"dev#": "devices", b"dIn ": "default_input", b"dOut": "default_output"}


def fourcc(code):
    return int.from_bytes(code, "big")


class Address(c.Structure):
    _fields_ = [("selector", U32), ("scope", U32), ("element", U32)]

    def __init__(self, selector, scope=b"glob"):
        super().__init__(fourcc(selector), fourcc(scope), 0)


def framework(name):
    return c.CDLL(f"/System/Library/Frameworks/{name}.framework/{name}")


def bind(lib, name, *args, result=c.c_int32):
    fn = getattr(lib, name)
    fn.argtypes, fn.restype = args, result
    return fn


class ProbeError(Exception):
    pass


def check(status, operation):
    if status:
        raise ProbeError(f"{operation} failed (OSStatus {status})")


def emit(event, **fields):
    print(json.dumps(dict(event=event, **fields), allow_nan=False), flush=True)


class RunLoop:
    """Service HAL notifications and optional input callbacks on the main thread."""

    def __init__(self):
        cf = framework("CoreFoundation")
        self.loop = bind(cf, "CFRunLoopGetCurrent", result=PTR)()
        self.mode = PTR.in_dll(cf, "kCFRunLoopDefaultMode")
        self.run = bind(cf, "CFRunLoopRunInMode", PTR, c.c_double, c.c_ubyte)

    def wait(self, seconds):
        until = time.monotonic() + seconds
        self.run(self.mode, seconds, False)
        # An empty run loop can return immediately.
        time.sleep(max(0, until - time.monotonic()))


@dataclass(frozen=True, repr=False)
class Routes:
    # IDs stay in memory to detect same-count and same-rate replacements.
    devices: frozenset
    inputs: frozenset
    outputs: frozenset
    default_input: int
    default_output: int
    default_input_hz: Optional[float]
    default_output_hz: Optional[float]

    def public(self):
        return dict(devices=len(self.devices), inputs=len(self.inputs), outputs=len(self.outputs),
                    default_input_hz=self.default_input_hz, default_output_hz=self.default_output_hz)


class CoreAudio:
    def __init__(self, lib):
        self.lib = lib
        args = (U32, c.POINTER(Address), U32, PTR, c.POINTER(U32))
        self.get_size = bind(self.lib, "AudioObjectGetPropertyDataSize", *args)
        self.get_data = bind(self.lib, "AudioObjectGetPropertyData", *args, PTR)

    def size(self, device, address):
        size = U32()
        status = self.get_size(device, address, 0, None, size)
        # A driver may omit the stream property for an unsupported direction.
        if status == fourcc(b"who?") and address.selector == fourcc(b"stm#"):
            return 0
        check(status, "CoreAudio property size")
        return size.value

    def read(self, device, address, value):
        size = U32(c.sizeof(value))
        check(self.get_data(device, address, 0, None, size, c.byref(value)), "CoreAudio read")
        if size.value != c.sizeof(value):
            raise ProbeError("CoreAudio property size changed")
        return value

    def rate(self, device):
        if not device:
            return None
        hz = self.read(device, Address(b"nsrt"), c.c_double()).value
        if not math.isfinite(hz) or hz <= 0:
            raise ProbeError("Invalid nominal sample rate")
        return hz

    def snapshot(self):
        try:
            return self._snapshot()
        except ProbeError:
            # The list can change while reading individual devices, including
            # on the first or last observation of a watch.
            time.sleep(0.05)
            return self._snapshot()

    def _snapshot(self):
        address = Address(b"dev#")
        count = self.size(SYSTEM, address) // c.sizeof(U32)
        ids = frozenset(self.read(SYSTEM, address, (U32 * count)())) if count else frozenset()
        # kAudioDevicePropertyStreams is an array of AudioStreamIDs per scope.
        inputs = frozenset(d for d in ids if self.size(d, Address(b"stm#", b"inpt")))
        outputs = frozenset(d for d in ids if self.size(d, Address(b"stm#", b"outp")))
        mic = self.read(SYSTEM, Address(b"dIn "), U32()).value
        speaker = self.read(SYSTEM, Address(b"dOut"), U32()).value
        if (mic and mic not in ids) or (speaker and speaker not in ids):
            raise ProbeError("Default route changed during enumeration")
        return Routes(ids, inputs, outputs, mic, speaker, self.rate(mic), self.rate(speaker))

    def listen(self, stack, notices):
        callback = c.CFUNCTYPE(c.c_int32, U32, U32, c.POINTER(Address), PTR)
        signature = (U32, c.POINTER(Address), callback, PTR)
        add = bind(self.lib, "AudioObjectAddPropertyListener", *signature)
        remove = bind(self.lib, "AudioObjectRemovePropertyListener", *signature)
        labels = {fourcc(code): label for code, label in NOTICES.items()}

        @callback
        def changed(_device, count, addresses, _context):
            for i in range(count):
                label = labels.get(addresses[i].selector)
                if label:
                    notices.append(label)
            return 0

        def unregister(address):
            check(remove(SYSTEM, address, changed, None), "Remove CoreAudio listener")

        for code in NOTICES:
            address = Address(code)
            check(add(SYSTEM, address, changed, None), "CoreAudio listener")
            stack.callback(unregister, address)


def watch(hal, seconds, wait, report=emit, clock=time.monotonic):
    notices = deque()
    with ExitStack() as stack:
        if seconds:
            hal.listen(stack, notices)
        previous = hal.snapshot()
        report("snapshot", **previous.public())
        start = clock()
        events = 0
        while seconds:
            remaining = start + seconds - clock()
            if remaining <= 0:
                break
            wait(min(0.25, remaining))
            try:
                current = hal.snapshot()
            except ProbeError:
                # A device can disappear between enumeration and the rate read.
                if clock() >= start + seconds:
                    raise
                continue
            changed = [k for k in vars(current) if getattr(previous, k) != getattr(current, k)]
            if changed or notices:
                # A callback may arrive on a HAL thread while draining the batch.
                notified = {notices.popleft() for _ in range(len(notices))}
                report("change", elapsed_s=round(clock() - start, 3), changed=changed,
                       notified=sorted(notified), **current.public())
                events += 1
            previous = current
        if seconds:
            report("watch_end", events=events, **previous.public())
        return previous


class StreamDescription(c.Structure):
    _fields_ = [("rate", c.c_double), ("format", U32), ("flags", U32),
                ("bytes_per_packet", U32), ("frames_per_packet", U32),
                ("bytes_per_frame", U32), ("channels", U32), ("bits", U32), ("reserved", U32)]


class Buffer(c.Structure):
    # Only the prefix of AudioQueueBuffer is needed. AudioToolbox owns the memory.
    _fields_ = [("capacity", U32), ("data", PTR), ("size", U32)]


@dataclass
class Level:
    frames: int = 0
    squares: int = 0

    def add(self, samples):
        self.frames += len(samples)
        self.squares += sum(s * s for s in samples)

    def summary(self):
        rms = math.sqrt(self.squares / self.frames) / 32768 if self.frames else None
        return dict(frames=self.frames, rms=rms, null_capture=self.squares == 0)


def check_input(loop, audio, report=emit):
    """Input-only Audio Queue, 16 kHz mono signed packed PCM, no persisted samples."""
    buffer_ref = c.POINTER(Buffer)
    callback = c.CFUNCTYPE(None, PTR, PTR, buffer_ref, PTR, U32, PTR)
    create = bind(audio, "AudioQueueNewInput", c.POINTER(StreamDescription), callback,
                  PTR, PTR, PTR, U32, c.POINTER(PTR))
    allocate = bind(audio, "AudioQueueAllocateBuffer", PTR, U32, c.POINTER(buffer_ref))
    enqueue = bind(audio, "AudioQueueEnqueueBuffer", PTR, buffer_ref, U32, PTR)
    start = bind(audio, "AudioQueueStart", PTR, PTR)
    dispose = bind(audio, "AudioQueueDispose", PTR, c.c_ubyte)
    level = Level()
    error = None
    accepting = False

    @callback
    def receive(_context, queue, buffer, _timestamp, _count, _packets):
        nonlocal error
        if not accepting or error:
            return
        try:
            if not buffer:
                raise ProbeError("Missing input buffer")
            b = buffer.contents
            if b.size > b.capacity or b.size % 2 or not b.data:
                raise ProbeError("Invalid input buffer")
            level.add((c.c_int16 * (b.size // 2)).from_address(b.data))
            check(enqueue(queue, buffer, 0, None), "Requeue input buffer")
        except ProbeError as exc:
            error = exc

    fmt = StreamDescription(16000, fourcc(b"lpcm"), 4 | 8, 2, 1, 2, 1, 16, 0)
    queue = PTR()
    check(create(fmt, receive, None, loop.loop, loop.mode, 0, queue), "Open microphone")
    try:
        for _ in range(3):
            buffer = buffer_ref()
            check(allocate(queue, 3200, buffer), "Allocate 100 ms input buffer")
            check(enqueue(queue, buffer, 0, None), "Queue input buffer")
        check(start(queue, None), "Start microphone")
        accepting = True
        report("input_started", seconds=3)
        loop.wait(3)
        if error:
            raise error
    finally:
        # Immediate disposal stops capture and releases all queue-owned buffers.
        accepting = False
        check(dispose(queue, True), "Dispose input queue")
    return level.summary()


def arguments(argv):
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--watch", type=float, nargs="?", const=30, default=0, metavar="SECONDS",
                        help="observe manual route transitions (default 30 seconds)")
    parser.add_argument("--check-input", action="store_true",
                        help="open the default microphone for 3 seconds and measure normalized RMS")
    parser.add_argument("--self-test", action="store_true",
                        help="run simulated tests only, without loading any Apple frameworks")
    args = parser.parse_args(argv)
    if not math.isfinite(args.watch) or args.watch < 0:
        parser.error("--watch requires a finite, non-negative duration")
    if args.self_test and (args.check_input or args.watch):
        parser.error("use --self-test alone")
    return args


def main(argv=None):
    args = arguments(argv)
    if args.self_test:
        return self_test()
    if sys.platform != "darwin":
        emit("error", message="macOS required for CoreAudio. Use --self-test for simulation.")
        return 1
    try:
        loop = RunLoop() if args.watch or args.check_input else None
        last = watch(CoreAudio(framework("CoreAudio")), args.watch, loop.wait if loop else None)
        if args.check_input:
            if not last.default_input:
                raise ProbeError("No default input device")
            result = check_input(loop, framework("AudioToolbox"))
            emit("input", **result)
            if result["null_capture"]:
                raise ProbeError("No signal. Check microphone permission, input routing and mute.")
    except ProbeError as exc:
        emit("error", message=str(exc))
        return 1
    except (OSError, AttributeError):
        emit("error", message="Could not load required macOS framework or symbol")
        return 1
    return 0


def self_test():
    from contextlib import redirect_stderr
    from dataclasses import replace
    from io import StringIO
    from unittest import TestCase
    from unittest.mock import Mock

    test = TestCase()
    test.assertFalse(arguments([]).check_input)
    test.assertFalse(arguments(["--watch"]).check_input)
    test.assertTrue(arguments(["--check-input"]).check_input)
    with redirect_stderr(StringIO()):
        for args in (["--check"], ["--watch", "nan"], ["--watch", "-1"],
                     ["--self-test", "--check-input"]):
            with test.assertRaises(SystemExit):
                arguments(args)

    # Supply fake HAL properties without opening a framework.
    lib = Mock()
    lib.AudioObjectAddPropertyListener.return_value = 0
    lib.AudioObjectRemovePropertyListener.return_value = 0
    hal = CoreAudio(lib)
    ports = frozenset((921837, 921838))
    ready = Routes(ports, ports, ports, 921837, 921838, 48000, 48000)

    def size(_device, address, _length, _qualifier, out):
        out.value = 8 if address.selector == fourcc(b"dev#") else 4
        return 0

    def read(_device, address, _length, _qualifier, length, out):
        data = {fourcc(b"dev#"): (U32 * 2)(*ports), fourcc(b"dIn "): U32(921837),
                fourcc(b"dOut"): U32(921838), fourcc(b"nsrt"): c.c_double(48000)}
        prop = data[address.selector]
        test.assertEqual(length.value, c.sizeof(prop))
        c.memmove(out, c.byref(prop), length.value)
        return 0

    lib.AudioObjectGetPropertyDataSize.side_effect = size
    lib.AudioObjectGetPropertyData.side_effect = read
    test.assertEqual(hal.snapshot(), ready)
    swapped = replace(ready, default_input=921838)
    unplugged = Routes(frozenset(), frozenset(), frozenset(), 0, 0, None, None)
    hal.snapshot = Mock(side_effect=[ready, ready, ready, swapped, ProbeError("unplug"),
                                     unplugged, ready, replace(ready, default_output_hz=44100)])
    reports = []

    def report(event, **fields):
        reports.append(dict(event=event, **fields))

    now = 0

    def wait(seconds):
        nonlocal now
        now += seconds
        if now == 0.25:
            callback = lib.AudioObjectAddPropertyListener.call_args.args[2]
            callback(SYSTEM, 1, Address(b"dOut"), None)

    watch(hal, 0, None, report)
    lib.AudioObjectAddPropertyListener.assert_not_called()
    test.assertEqual(reports.pop(), dict(event="snapshot", devices=2, inputs=2, outputs=2,
                                         default_input_hz=48000, default_output_hz=48000))
    watch(hal, 1.5, wait, report, lambda: now)
    test.assertEqual(lib.AudioObjectRemovePropertyListener.call_count, 3)
    test.assertEqual(reports[1]["notified"], ["default_output"])
    test.assertEqual(reports[2]["changed"], ["default_input"])
    test.assertIsNone(reports[3]["default_input_hz"])
    test.assertEqual(reports[-2]["changed"], ["default_output_hz"])
    test.assertEqual(reports[-1]["default_output_hz"], 44100)
    test.assertEqual(reports[-1]["events"], 5)
    test.assertNotIn("92183", json.dumps(reports))

    # Pass synthetic PCM through the actual input callback without any device.
    audio, loop = Mock(), Mock()
    for name in ("NewInput", "AllocateBuffer", "EnqueueBuffer", "Start", "Dispose"):
        getattr(audio, "AudioQueue" + name).return_value = 0
    pcm = (c.c_int16 * 2)(-16384, 16384)
    buffer = Buffer(c.sizeof(pcm), c.addressof(pcm), c.sizeof(pcm))

    def deliver(_seconds):
        receive = audio.AudioQueueNewInput.call_args.args[1]
        receive(None, None, buffer, None, 0, None)

    loop.wait.side_effect = deliver
    test.assertEqual(check_input(loop, audio, report), dict(frames=2, rms=0.5, null_capture=False))
    pcm[0] = pcm[1] = 0
    test.assertEqual(check_input(loop, audio, report), dict(frames=2, rms=0.0, null_capture=True))
    loop.wait.side_effect = None
    test.assertEqual(check_input(loop, audio, report), dict(frames=0, rms=None, null_capture=True))
    audio.AudioQueueStart.return_value = -1
    with test.assertRaises(ProbeError):
        check_input(loop, audio, report)
    test.assertEqual(audio.AudioQueueDispose.call_count, 4)
    emit("self_test", passed=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
