import unittest
from unittest.mock import patch

import perception_worker as worker


class LayaEvidenceTests(unittest.TestCase):
    candidates = [{"id": 1, "name": "Save"}, {"id": 2, "name": "Save As"}]

    def test_requires_a_single_literal_label_and_refuses_negation(self):
        for task in ("Use Save As", "Autosave it", "Do not use Save", "Don't use Save", "Choose Export"):
            with self.subTest(task=task):
                self.assertIsNone(worker.corroborating_candidate(task, self.candidates))
        self.assertEqual(worker.corroborating_candidate("Use SAVE.", self.candidates), 1)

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


if __name__ == "__main__":
    unittest.main()
