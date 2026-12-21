import os
import runpy
import tempfile
import unittest
from pathlib import Path

from PIL import Image

BENCH = runpy.run_path(str(Path(__file__).with_name("benchmark-pixel-ppocr.py")))


PP = runpy.run_path(str(Path(__file__).with_name("benchmark-ax-box-ppocr.py")))


class PixelRegionRecognition(unittest.TestCase):
    def test_only_near_identical_regions_merge(self):
        a, b = (0, 0, 100, 20), (1, 0, 101, 20)
        second_control = (10, 0, 110, 20)
        self.assertEqual(
            BENCH["distinct_hits"]([(a, 1), (b, 2), (second_control, 1)]),
            [(a, 2), (second_control, 1)],
        )

    def test_all_boxes_are_read_and_repeated_words_are_ambiguous(self):
        boxes = [(0, 0, 20, 10), (20, 0, 40, 10), (40, 0, 60, 10)]
        text = dict(zip(boxes, ("Save Save", "Autosave", "save")))
        seen = []

        def predict(image, box):
            seen.append(box)
            return text[box]

        image = Image.new("RGB", (60, 10))
        count, words, lines = BENCH["pixel_predictions"](
            image, "Save", lambda image: boxes, predict
        )
        self.assertEqual(count, 3)
        self.assertEqual(seen, boxes)
        self.assertEqual(words, [(boxes[0], 2)])
        self.assertEqual(lines, [])
        self.assertEqual(BENCH["scored"](words, None, None)["outcome"], "ambiguous")

    def test_incomplete_scan_returns_no_partial_hints(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "fixture.png"
            Image.new("RGB", (500, 10)).save(path)
            for boxes in (None, [(0, 0, 25, 10), (0, 0, 500, 10)]):
                result = BENCH["locate_image"](
                    path,
                    "Save",
                    "line",
                    lambda image: boxes,
                    self.fail,
                    PP,
                    fallback=self.fail,
                )
                self.assertEqual(result["status"], "skipped_limit")
                self.assertEqual(result["matches"], [])

    def test_transparent_pixels_are_white_for_proposal_and_recognition(self):
        def propose(gray):
            self.assertEqual(gray.getextrema(), (255, 255))
            return [(0, 0, 20, 10)]

        def predict(image, box):
            self.assertEqual(image.getextrema(), ((255, 255),) * 3)
            return ""

        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "fixture.png"
            indexed = Image.new("P", (20, 10), 0)
            indexed.putpalette([0, 0, 0] * 256)
            indexed.info["transparency"] = 0
            for source in (indexed, Image.new("RGBA", (20, 10), (0, 0, 0, 0))):
                source.save(path)
                result = BENCH["locate_image"](
                    path, "hidden", "line", propose, predict, PP
                )
                self.assertEqual(result["status"], "no_match_observed")

    def test_one_or_ambiguous_primary_result_never_calls_fallback(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "fixture.png"
            Image.new("RGB", (40, 10)).save(path)
            boxes = [(0, 0, 20, 10), (20, 0, 40, 10)]
            for count, status in ((1, "one_hint"), (2, "ambiguous")):
                result = BENCH["locate_image"](
                    path,
                    "Save",
                    "line",
                    lambda image: boxes[:count],
                    lambda image, box: "Save",
                    PP,
                    fallback=self.fail,
                )
                self.assertEqual(result["status"], status)
                self.assertFalse(result["fallback_used"])
                self.assertEqual(result["source"], "ppocr_pixel_regions")

    def test_fallback_uses_original_snapshot_and_preserves_every_word_span(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "fixture.png"
            Image.new("RGBA", (80, 10), (7, 9, 1, 0)).save(path)

            def propose(gray):
                Image.new("RGB", (80, 10), "black").save(path)
                return []

            spans = [(4, 1, 29, 9), (50, 1, 75, 9)]

            def fallback(image):
                self.assertEqual(image.getextrema(), ((255, 255),) * 3)
                return [[("Save", box)] for box in spans]

            result = BENCH["locate_image"](
                path, "Save", None, propose, self.fail, PP, fallback
            )
            self.assertEqual(result["status"], "ambiguous")
            self.assertEqual(
                result["bounds_semantics"], "recognized_word_span_xyxy_exclusive"
            )
            self.assertEqual(result["match_mode"], "words")
            self.assertEqual(result["source"], "tesseract_full_frame")
            self.assertTrue(result["fallback_used"])
            self.assertEqual(
                result["matches"], [{"bounds": box, "occurrences": 1} for box in spans]
            )

    def test_recognizer_order_preserves_explicit_matching_policy(self):
        # The same line is read by PP alone, or by Tesseract after a PP miss.
        # A substring in a longer line must never become a whole-line hint.
        box = (0, 0, 80, 10)
        words = [[("Öffnen", (0, 0, 36, 10)), ("als…", (40, 0, 80, 10))]]
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "fixture.png"
            Image.new("RGB", (80, 10)).save(path)
            for mode in ("words", "line", None):
                for query in ("Öffnen", "Öffnen  als…", "Öffnen als"):
                    for primary_hit in (True, False):
                        with self.subTest(mode=mode, query=query, primary=primary_hit):
                            result = BENCH["locate_image"](
                                path, query, mode, lambda image: [box],
                                lambda image, bounds: "Öffnen als…" if primary_hit else "",
                                PP, lambda image: words,
                            )
                            hit = query == "Öffnen  als…" or (query == "Öffnen" and mode != "line")
                            self.assertEqual(result["status"], "one_hint" if hit else "no_match_observed")
                            if mode:
                                self.assertEqual(result["match_mode"], mode)
                            self.assertFalse(result["eligible_for_input"])

    @unittest.skipUnless(
        os.environ.get("PP_OCR_TEST_WEIGHTS"), "requires the fixed local PP-OCRv6 model"
    )
    def test_local_fixture_known_label_and_no_match(self):
        root = Path(__file__).resolve().parents[1]
        propose = runpy.run_path(str(root / "scripts" / "benchmark-region-ocr.py"))[
            "rectangles"
        ]
        predict, _ = PP["load_recognizer"](Path(os.environ["PP_OCR_TEST_WEIGHTS"]))
        image = root / "fixtures" / "screenshots" / "macos-hello.png"
        found = BENCH["locate_image"](image, "Click Me!", "line", propose, predict, PP)
        self.assertEqual(
            found["matches"], [{"bounds": (10, 58, 253, 75), "occurrences": 1}]
        )
        self.assertEqual(found["status"], "one_hint")
        self.assertFalse(found["eligible_for_input"])
        missing = BENCH["locate_image"](
            image, "Definitely absent label", "line", propose, predict, PP
        )
        self.assertEqual(missing["matches"], [])
        self.assertEqual(missing["status"], "no_match_observed")
