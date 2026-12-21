import io
from itertools import permutations
import unittest
from unittest.mock import patch

from PIL import Image

import perception_worker as worker


class LayaEvidenceTests(unittest.TestCase):
    candidates = [{"id": 1, "name": "Save"}, {"id": 2, "name": "Save As"}]

    def test_requires_a_single_literal_label_and_refuses_negation(self):
        for task in ("Use Save As", "Autosave it", "Do not use Save", "Don't use Save", "Choose Export"):
            with self.subTest(task=task):
                self.assertIsNone(worker.corroborating_candidate(task, self.candidates))
        self.assertEqual(worker.corroborating_candidate("Use SAVE.", self.candidates), 1)

    def test_correspondence_keeps_symbols_and_survives_reordering(self):
        for labels in [("C", "C++", "C#"), ("-10", "10", "+10"),
                       ("España", "保存", "الحفظ"), ("a+b", "a-b", "a_b")]:
            nodes = [dict(id=i, name=name) for i, name in enumerate(labels, 1)]
            for order in permutations(nodes):
                for target in nodes:
                    with self.subTest(label=target["name"], candidates=order):
                        task = f'Use “{target["name"]}”'
                        self.assertEqual(worker.corroborating_candidate(task, order), target["id"])

    def test_conflicting_evidence_does_not_invoke_a_model(self):
        request = dict(task="Choose Save", candidates=self.candidates, visible_label="Save As")
        with patch.object(worker, "load_laya") as load:
            self.assertIsNone(worker.preview(request, None)["suggestion"])
            self.assertIsNone(worker.preview(dict(request, task="Anything but Save"), None)["suggestion"])
            load.assert_not_called()

    def test_verification_retains_all_state_and_swaps_abstention(self):
        scope = {"name": "Export"}
        with patch.object(worker, "strict_choice", side_effect=[1, 1]) as choice:
            result = worker.rank(None, None, "Use Save", self.candidates, scope, 1)
        self.assertEqual(result, {"status": "corroborated", "suggestion": 1})
        self.assertEqual(choice.call_args_list[0].args[3], self.candidates)
        self.assertEqual(choice.call_args_list[1].args[3], self.candidates[::-1])
        self.assertEqual(choice.call_args_list[1].kwargs, {"absent_first": True})
        with patch.object(worker, "strict_choice", side_effect=[1, None]):
            result = worker.rank(None, None, "Use Save", self.candidates, scope, 1)
        self.assertEqual(result, {"status": "order_dependent", "suggestion": None})


class RegionEvidenceTests(unittest.TestCase):
    @staticmethod
    def crop(width):
        data = io.BytesIO()
        Image.new("RGB", (width, 24), "white").save(data, format="PNG")
        return data.getvalue()

    def test_one_load_preserves_each_crops_order_bounds_and_occurrences(self):
        labels = {30: "Send", 48: "Sender", 73: "Send Send"}
        for widths in permutations(labels):
            crops = [self.crop(width) for width in widths]
            for mode in ("line", "words"):
                request = dict(direct=True, crop_sizes=list(map(len, crops)), label="Send", match_mode=mode)
                with patch.object(worker, "load_ocr", return_value=lambda im, box: labels[im.width]) as load:
                    results = worker.scan_crops(io.BytesIO(b"".join(crops)), request, None)
                    load.assert_called_once()
                for width, result in zip(widths, results, strict=True):
                    count = labels[width].split().count("Send") if mode == "words" else int(labels[width] == "Send")
                    expected = [((0, 0, width, 24), count)] if count else []
                    self.assertEqual(result, {"status": "ok", "matches": expected})

    def test_invalid_batches_are_rejected_before_loading_weights(self):
        with patch.object(worker, "load_ocr") as load:
            for sizes in ([], [-1], [0], [1] * 9, [32 * 1024 * 1024, 1]):
                with self.assertRaises(ValueError):
                    worker.scan_crops(io.BytesIO(), dict(direct=True, crop_sizes=sizes), None)
            load.assert_not_called()

    def test_incomplete_crop_cannot_shift_results(self):
        with patch.object(worker, "load_ocr"), self.assertRaises(ValueError):
            worker.scan_crops(io.BytesIO(b"a"), dict(direct=True, crop_sizes=[2]), None)


if __name__ == "__main__":
    unittest.main()
