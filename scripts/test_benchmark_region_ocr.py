"""Geometry and limit regressions for image-derived text candidates."""

import io
import os
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import Mock, patch

from PIL import Image, ImageDraw


MODULE = runpy.run_path(str(Path(__file__).with_name("benchmark-region-ocr.py")))


class PixelRegionTests(unittest.TestCase):
    def test_padding_variation_merges_without_collapsing_distinct_occurrences(self):
        left = (10, 10, 50, 40)
        ink_only = (10, 18, 50, 32)
        below = (10, 40, 50, 60)
        right = (55, 10, 95, 40)
        self.assertEqual(
            MODULE["union_spans"]([left], [ink_only, below, right]),
            [left, below, right],
        )

    def test_case_punctuation_and_line_are_exact(self):
        lines = [
            [("Apply", (0, 0, 15, 5)), ("now!", (18, 2, 30, 7))],
            [("Apply", (0, 12, 14, 17))],
        ]
        find = MODULE["find_spans"]
        self.assertEqual(list(find(lines, "Apply now!")), [(0, 0, 30, 7)])
        for query in ["apply", "Apply now", "now! Apply"]:
            self.assertEqual(list(find(lines, query)), [])

    def test_many_flat_controls_skip_region_scan_instead_of_truncating_silently(self):
        image = Image.new("L", (32 * 18, 18 * 17), 255)
        draw = ImageDraw.Draw(image)
        for row in range(17):
            for col in range(18):
                x, y = col * 32 + 2, row * 18 + 2
                draw.rectangle((x, y, x + 24, y + 13), fill=25)
                draw.rectangle((x + 8, y + 5, x + 10, y + 8), fill=255)
        self.assertEqual(MODULE["region_spans"](image, "x"), ([], None))

    def test_transparent_text_is_hidden_from_both_ocr_passes(self):
        # Both forms store a black word. Only its bounding background is opaque.
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "transparent.png"
            gray = Image.new("L", (80, 30), 255)
            ImageDraw.Draw(gray).text((3, 3), "Save", fill=0)
            alpha = gray.point(lambda v: 255 if v == 255 else 0)
            rgba = gray.convert("RGB")
            rgba.putalpha(alpha)
            indexed = gray.point(lambda v: 1 if v == 255 else 0).convert("P")
            indexed.putpalette([0, 0, 0, 255, 255, 255] + [0] * (256 * 3 - 6))
            for source, options in [(rgba, {}), (indexed, {"transparency": 0})]:
                with self.subTest(mode=source.mode):
                    source.save(path, **options)
                    visible, full_bytes = MODULE["normalized_visible_png"](path)
                    with Image.open(io.BytesIO(full_bytes)) as full:
                        self.assertEqual(
                            full.convert("RGB").tobytes(), visible.tobytes()
                        )
                    self.assertEqual(visible.getextrema(), ((255, 255),) * 3)

    @unittest.skipUnless(hasattr(os, "mkfifo"), "requires a POSIX FIFO")
    def test_png_reader_fails_immediately_on_an_unopened_fifo(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "not-a-screenshot.png"
            os.mkfifo(path)
            with self.assertRaisesRegex(ValueError, "regular file"):
                MODULE["normalized_visible_png"](path)

    def test_unsupported_16_bit_color_key_is_rejected_before_ocr(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "grayscale16.png"
            source = Image.new("I;16", (20, 20), 30_000)
            source.save(path, transparency=30_000)
            with self.assertRaisesRegex(ValueError, "8-bit PNG"):
                MODULE["normalized_visible_png"](path)

    def test_one_file_mode_uses_exclusive_bounds_and_withholds_control_state(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "example.png"
            Image.new("RGB", (40, 30), "white").save(path)
            function = MODULE["locate_file"]
            with patch.dict(
                function.__globals__,
                {
                    "read_words": lambda data: [[("Save", (5, 5, 15, 10))]],
                    "region_spans": lambda image, query: ([(5.1, 5.2, 14.9, 9.9)], 1),
                },
            ):
                result = function(path, "Save")
            self.assertEqual(
                result,
                {
                    "coverage": "observed_text_only",
                    "region_scan": "processed",
                    "proposals": 1,
                    "matches": [{"bounds_xyxy_exclusive": [5, 5, 15, 10]}],
                },
            )


class ConditionalBenchmarkTests(unittest.TestCase):
    def test_orders_run_only_the_required_ocr_stages(self):
        observe = runpy.run_path(
            str(Path(__file__).with_name("benchmark-ocr-fallback.py"))
        )["observe"]
        near = (1, 1, 8, 8)
        far = (12, 12, 19, 19)
        cases = [
            # policy, full-frame words, region hits, returned boxes, stage calls
            ("combined", [[("X", near)]], [near, far], [near, far], (1, 1)),
            ("full_first", [[("X", near)]], [near, far], [near], (1, 0)),
            ("full_first", [], [near, far], [near, far], (1, 1)),
            ("regions_first", [[("X", near)]], [far], [far], (0, 1)),
            ("regions_first", [[("X", near)]], [], [near], (1, 1)),
        ]
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "fixture.png"
            Image.new("RGB", (20, 20)).save(path)
            for policy, full, regions, expected, stage_calls in cases:
                with self.subTest(policy=policy, expected=expected):
                    full_scan = Mock(return_value=full)
                    region_scan = Mock(return_value=(regions, 1))
                    with patch.dict(
                        observe.__globals__["REGION"],
                        read_words=full_scan,
                        region_spans=region_scan,
                    ):
                        boxes, calls, both = observe(path, "X", policy)
                    self.assertEqual(boxes, expected)
                    self.assertEqual(
                        (full_scan.call_count, region_scan.call_count), stage_calls
                    )
                    self.assertEqual(calls, sum(stage_calls))
                    self.assertEqual(both, all(stage_calls))


if __name__ == "__main__":
    unittest.main()
