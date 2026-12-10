"""Bounds, integrity, exact-label and optional real-model CLI regression tests."""

import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest

from PIL import Image

import ocr_candidate_boxes as bench


SCRIPT = bench.ROOT / "scripts" / "benchmark-ax-box-ppocr.py"
PP = runpy.run_path(str(SCRIPT))
SHEET = runpy.run_path(str(bench.ROOT / "scripts" / "benchmark-ax-box-ocr.py"))


class CandidateBoxes(unittest.TestCase):
    def test_invalid_boxes(self):
        for descriptions in [[], ["a=1,2,-1,3"], ["a=1,2,3,4"] * 2, ["0,1,2,3"] * 33]:
            with self.subTest(descriptions=descriptions), self.assertRaises(ValueError):
                PP["parse_regions"](descriptions)
        for box in [
            (0, 0, 0, 1),
            (-1, 0, 1, 1),
            (10, 0, 8200, 2),
            (0, 0, 4000, 1),
            (0, 0, 2048, 1024),
        ]:
            with self.subTest(box=box), self.assertRaises(ValueError):
                PP["check_box"]((8192, 1024), box)
        self.assertEqual(PP["parse_regions"](["5,4,10,9"]), [("1", (5, 4, 15, 13))])

    def test_png_validation_precedes_model_loading(self):
        with tempfile.TemporaryDirectory() as temporary:
            folder = Path(temporary)
            path = folder / "input.png"
            for fmt, size, regions in [
                ("JPEG", (10, 10), ["0,0,1,1"]),
                ("PNG", (8193, 1), ["0,0,1,1"]),
                ("PNG", (1024, 1024), [f"r{i}=0,0,1024,1024" for i in range(5)]),
                ("PNG", (10, 10), ["0,0,11,7"]),
            ]:
                Image.new("RGB", size).save(path, format=fmt)
                with (
                    self.subTest(fmt=fmt, size=size),
                    self.assertRaises((ValueError, Image.UnidentifiedImageError)),
                ):
                    PP["local_result"](
                        path, regions, "needle", folder / "missing-model"
                    )
            Image.new("RGBA", (10, 10), (10, 20, 30, 0)).save(path)
            self.assertEqual(
                PP["load_local_png"](path, [("x", (0, 0, 10, 10))]).getpixel((0, 0)),
                (255, 255, 255),
            )

    def test_palette_transparency_and_animated_png(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / "input.png"
            tile = Image.new("P", (2, 1))
            tile.putpalette([255, 0, 0, 0, 255, 0] + [0] * 762)
            tile.putdata([0, 1])
            tile.save(path, transparency=0)
            image = PP["load_local_png"](path, [("both", (0, 0, 2, 1))])
            self.assertEqual(image.getpixel((0, 0)), (255, 255, 255))
            self.assertEqual(image.getpixel((1, 0)), (0, 255, 0))

            color_key = bench.ROOT / "fixtures/ocr/grayscale16-key.png"
            with self.assertRaisesRegex(ValueError, "8-bit PNG"):
                PP["load_local_png"](color_key, [("both", (0, 0, 2, 1))])

            first = Image.new("RGB", (4, 4), "red")
            second = Image.new("RGB", (4, 4), "blue")
            first.save(path, save_all=True, append_images=[second])
            with self.assertRaisesRegex(ValueError, "single-frame"):
                PP["local_result"](
                    path, ["0,0,1,1"], "label", Path(temporary) / "missing"
                )

    def test_exact_words_and_ambiguity(self):
        values = {0: "Save As", 1: "Saved", 2: "Save"}
        regions = [("a", (0, 0, 1, 1)), ("b", (1, 0, 2, 1)), ("c", (2, 0, 3, 1))]
        matches, whole = PP["recognize"](
            None, regions, "Save", lambda _, box: values[box[0]]
        )
        self.assertEqual(matches, ["a", "c"])
        self.assertEqual(whole, ["c"])
        self.assertEqual(bench.outcome(matches, "a"), "ambiguous")
        self.assertEqual(bench.outcome(["c"], None), "candidate_on_refusal")

    def test_sheet_words_stay_in_one_control(self):
        head = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n"
        rows = [
            f"5\t1\t1\t1\t1\t{i}\t{x}\t0\t5\t5\t98\t{word}\n"
            for i, (x, word) in enumerate([(0, "Open"), (12, "File")], 1)
        ]
        regions = [("a", 0, 0, 10, 10), ("b", 12, 0, 22, 10)]
        self.assertEqual(
            SHEET["matched_controls"](head + "".join(rows), regions, "Open File"), []
        )
        self.assertEqual(
            SHEET["matched_controls"](head + "".join(rows), regions, "Open"), ["a"]
        )

    def test_model_digest_is_enforced(self):
        with tempfile.TemporaryDirectory() as temporary:
            folder = Path(temporary)
            entry = json.loads(PP["MANIFEST"].read_text())["files"][0]
            (folder / entry["name"]).write_bytes(b"modified")
            with self.assertRaisesRegex(ValueError, "pinned official model"):
                PP["verified_blob"](folder, entry)

    @unittest.skipUnless(
        os.environ.get("PP_OCR_TEST_WEIGHTS"), "requires the pinned PP-OCRv6 tiny files"
    )
    def test_public_screenshot_cli(self):
        args = [
            sys.executable,
            str(SCRIPT),
            "--weights",
            os.environ["PP_OCR_TEST_WEIGHTS"],
            "--image",
            str(bench.FIXTURES / "fedora-kde.png"),
            "--region",
            "seven=30,843,48,30",
            "--region",
            "eight=84,843,48,30",
        ]
        for extra, expected in [
            (["--label", "7"], {"status": "one", "matching_region_ids": ["seven"]}),
            (
                ["--label", "Never available"],
                {"status": "no_match", "matching_region_ids": []},
            ),
            (
                ["--label", "7", "--region", "overlap=30,843,48,30"],
                {"status": "multiple", "matching_region_ids": ["seven", "overlap"]},
            ),
        ]:
            with self.subTest(extra=extra):
                out = subprocess.run(
                    args + extra, capture_output=True, text=True, check=True, timeout=30
                )
                self.assertEqual(json.loads(out.stdout), expected)


if __name__ == "__main__":
    unittest.main()
