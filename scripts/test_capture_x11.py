"""Tests for monitor selection and fail-closed X11 capture."""

import io
import json
import runpy
import struct
import sys
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

HELPER = Path(__file__).with_name("capture-x11.py")


class CaptureTest(unittest.TestCase):
    def setUp(self):
        self.helper = runpy.run_path(str(HELPER))
        self.primary = [0, 0, 800, 600]
        self.secondary = [800, 0, 800, 600]
        self.layout = [
            {"geometry": self.primary, "model": "Panel", "output": 31},
            {"geometry": self.secondary, "model": "Panel", "output": 32},
        ]

    def test_lossless_speed_setting_keeps_large_frame_compression_unchanged(self):
        for width, height, channels, options in [
            (1920, 1080, 4, (["compression"], ["3"])),
            (2560, 1440, 3, (["compression"], ["3"])),
            (2560, 1440, 4, ([], [])),
            (3840, 2160, 3, ([], [])),
        ]:
            with self.subTest(width=width, height=height, channels=channels):
                image = SimpleNamespace(
                    get_width=lambda: width, get_height=lambda: height,
                    get_n_channels=lambda: channels, save_to_bufferv=lambda *args: args,
                )
                self.assertEqual(self.helper["encode_capture"](image), ("png", *options))

    def call(self, arguments, layouts, requests=b"", frames=(b"png",)):
        main = self.helper["main"]
        image = SimpleNamespace(
            get_width=lambda: 800, get_height=lambda: 600, get_n_channels=lambda: 3,
            save_to_bufferv=lambda *_: (True, next(png)),
        )
        png = iter(frames)
        stdin = io.TextIOWrapper(io.BytesIO(requests))
        stdout = io.TextIOWrapper(io.BytesIO())
        stderr = io.StringIO()
        next_layout = iter(layouts).__next__
        with (
            patch.dict(
                main.__globals__,
                {
                    "initialize_display": lambda: (None, None),
                    "monitor_layout": lambda _: next_layout(),
                    "capture_root": lambda *_: None,
                    "capture_geometry": lambda *_: image,
                },
            ),
            patch.object(sys, "argv", [str(HELPER), *arguments]),
            patch.object(sys, "stdin", stdin),
            patch.object(sys, "stdout", stdout),
            patch.object(sys, "stderr", stderr),
        ):
            result = main()
        stdout.flush()
        return result, stdout.buffer.getvalue(), stderr.getvalue()

    def read_responses(self, output):
        responses = []
        buffer = io.BytesIO(output)
        while header := buffer.read(5):
            status, size = struct.unpack(">BI", header)
            payload = buffer.read(size)
            self.assertEqual(len(payload), size)
            responses.append((status, payload))
        return responses

    def test_probe_matches_geometry_without_capturing(self):
        code, output, error = self.call(["--probe", "800", "0", "800", "600"], [self.layout])
        self.assertEqual((code, error), (0, ""))
        self.assertEqual(json.loads(output), self.layout)

    def test_nonoverlapping_neighbors_are_selectable(self):
        self.helper["verify_geometry"](self.layout, self.secondary)

    def test_mirrored_or_overlapping_monitors_are_rejected(self):
        for geometry in (self.secondary, [799, 0, 800, 600]):
            with self.subTest(geometry=geometry), self.assertRaisesRegex(RuntimeError, "uniquely"):
                self.helper["verify_geometry"](
                    [*self.layout, {"geometry": geometry}], self.secondary
                )

    def test_grant_requires_same_layout_before_and_after_capture(self):
        arguments = [
            "--capture", "800", "0", "800", "600",
            "--expected-layout", json.dumps(self.layout),
        ]
        self.assertEqual(self.call(arguments, [self.layout, self.layout]), (0, b"png", ""))
        changed = [self.layout[0], {"geometry": self.secondary, "model": "Replacement"}]
        for layouts in ([changed], [self.layout, changed]):
            with self.subTest(layouts=layouts):
                code, output, error = self.call(arguments, layouts)
                self.assertEqual((code, output), (1, b""))
                self.assertIn("layout changed", error)

    def test_rejects_output_swap_with_identical_monitor_metadata_and_geometry(self):
        swapped = [{**self.layout[0], "output": 32}, {**self.layout[1], "output": 31}]
        arguments = [
            "--capture", "800", "0", "800", "600",
            "--expected-layout", json.dumps(self.layout),
        ]
        for layouts in ([swapped], [self.layout, swapped]):
            code, output, error = self.call(arguments, layouts)
            self.assertEqual((code, output), (1, b""))
            self.assertIn("layout changed", error)

    def test_capture_checks_root_window_bounds_before_reading_pixels(self):
        root = SimpleNamespace(get_width=lambda: 1599, get_height=lambda: 600)
        screen = SimpleNamespace(get_root_window=lambda: root)
        display = SimpleNamespace(get_default_screen=lambda: screen)
        with self.assertRaisesRegex(RuntimeError, "outside"):
            self.helper["capture_geometry"](None, display, self.secondary)

    def test_worker_captures_each_request_and_rejects_layout_changes(self):
        changed = [self.layout[0], {"geometry": self.secondary, "model": "Replacement"}]
        layouts = [
            self.layout,  # Startup
            self.layout, self.layout,  # Frame 1
            changed,  # Frame 2 changes before pixel capture
            self.layout, changed,  # Frame 3 changes after pixel capture
            self.layout, self.layout,  # Frame 4
        ]
        code, output, error = self.call(
            ["--serve", "800", "0", "800", "600"], layouts,
            requests=b"\x01" * 4, frames=(b"first", b"latest"),
        )
        self.assertEqual((code, error), (0, ""))
        ready, first, before, after, latest = self.read_responses(output)
        self.assertEqual((ready[0], json.loads(ready[1])), (0, self.layout))
        self.assertEqual(first, (0, b"first"))
        self.assertEqual((before[0], after[0]), (1, 1))
        self.assertIn(b"layout changed", before[1])
        self.assertIn(b"layout changed", after[1])
        self.assertEqual(latest, (0, b"latest"))

    def test_restarted_worker_checks_the_original_layout(self):
        changed = [self.layout[0], {"geometry": self.secondary, "model": "Replacement"}]
        code, output, error = self.call(
            ["--serve", "800", "0", "800", "600", "--expected-layout", json.dumps(self.layout)],
            [changed],
        )
        self.assertEqual((code, error), (1, ""))
        [(status, message)] = self.read_responses(output)
        self.assertEqual(status, 1)
        self.assertIn(b"layout changed", message)

    def test_worker_can_check_layout_without_reading_pixels(self):
        changed = [self.layout[0], {"geometry": self.secondary, "model": "Replacement"}]
        code, output, error = self.call(
            ["--serve", "800", "0", "800", "600"], [self.layout, self.layout, changed],
            requests=b"\x02\x02", frames=(),
        )
        self.assertEqual((code, error), (0, ""))
        _, unchanged, (status, message) = self.read_responses(output)
        self.assertEqual(unchanged, (0, b""))
        self.assertEqual(status, 1)
        self.assertIn(b"layout changed", message)


if __name__ == "__main__":
    unittest.main()
