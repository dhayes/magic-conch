"""Exercise the full-screen OCR scorer without running Tesseract."""

from pathlib import Path
import runpy
import unittest


benchmark = runpy.run_path(str(Path(__file__).with_name("benchmark-literal-ocr.py")))
TSV = """level\tpage_num\tblock_num\tpar_num\tline_num\tleft\ttop\twidth\theight\ttext
5\t1\t1\t1\t1\t10\t20\t16\t8\tOpen
5\t1\t1\t1\t1\t30\t20\t10\t8\tFile
5\t1\t1\t1\t2\t30\t32\t10\t8\tFile
5\t1\t2\t1\t1\t0\t50\t16\t8\tSave!
"""


class LiteralOCRScoring(unittest.TestCase):
    def test_phrase_is_case_sensitive_and_stays_on_one_line(self):
        matches = benchmark["matches"]
        self.assertEqual(list(matches(TSV, "Open File")), [(24, 23)])
        for query in ["open File", "File File", "Save", "Submit"]:
            with self.subTest(query=query):
                self.assertEqual(list(matches(TSV, query)), [])

    def test_duplicates_inclusive_bounds_and_refusal_targets(self):
        score = benchmark["score"]
        self.assertEqual(score(list(benchmark["matches"](TSV, "File")), None), "ambiguous")
        self.assertEqual(score([], None), "not_found")
        self.assertEqual(score([(24, 23)], (24, 20, 32, 23)), "correct")
        self.assertEqual(score([(33, 23)], (24, 20, 32, 23)), "wrong_location")
        self.assertEqual(score([(24, 23)], None), "candidate_on_refusal")


if __name__ == "__main__":
    unittest.main()
