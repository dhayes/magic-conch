"""Regression tests for grading the full Ollama completion envelope."""
import importlib.util
import unittest
from pathlib import Path
from unittest.mock import patch

module = importlib.util.spec_from_file_location("vision", Path(__file__).with_name("benchmark-vision.py"))
vision = importlib.util.module_from_spec(module)
module.loader.exec_module(vision)


class CompletionTests(unittest.TestCase):
    def test_token_limited_reply_is_only_creditable_with_normal_completion(self):
        image = vision.Image.new("RGB", (2, 2))
        api = vision.Ollama(1, 1, None, False)
        for reason, matched, status in [("stop", True, "answered"), ("length", False, "incomplete")]:
            envelope = {"done_reason": reason, "message": {"content": '{"status":"answered","answer":"Save"}'}}
            with self.subTest(reason=reason), patch.object(api, "request", return_value=envelope), patch.object(api, "resident", return_value={}):
                result = vision.run_request(api, "stub", image, "Label?", ("Save",), {})
                self.assertEqual((result["done_reason"], result["matched"], result["answer_status"]), (reason, matched, status))
                primer = vision.run_request(api, "stub", image, "", None, {}, primer=True)
                self.assertIsNone(primer["matched"])


if __name__ == "__main__":
    unittest.main()
