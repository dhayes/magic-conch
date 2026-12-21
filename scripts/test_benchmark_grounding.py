"""Run from the repository root with python3 scripts/test_benchmark_grounding.py."""
import importlib.util
import io
import json
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest.mock import patch

module = importlib.util.spec_from_file_location("grounding", Path(__file__).with_name("benchmark-grounding.py"))
grounding = importlib.util.module_from_spec(module)
module.loader.exec_module(grounding)


class GroundingSelection(unittest.TestCase):
    def validate(self, *args):
        argv = ["benchmark-grounding.py", "--validate-only", *args]
        with patch("sys.argv", argv), redirect_stdout(io.StringIO()) as output:
            grounding.main()
        return output.getvalue().splitlines()

    def test_single_screenshot_cli_opens_only_the_selected_image(self):
        with patch.object(grounding.Image, "open", wraps=grounding.Image.open) as opened:
            lines = self.validate("--suite", "screenshots", "--cases", "ubuntu-writer-print")
        self.assertEqual(lines, ["ubuntu-writer-print: 1920x1080, expect click"])
        self.assertEqual([call.args[0].name for call in opened.call_args_list], ["ubuntu-gnome.png"])

    def test_selected_screenshots_sharing_one_image_decode_it_once(self):
        with patch.object(grounding.Image, "open", wraps=grounding.Image.open) as opened:
            lines = self.validate("--suite", "screenshots", "--cases",
                                  "ubuntu-firefox-back", "ubuntu-writer-print")
        self.assertEqual([line.split(":")[0] for line in lines],
                         ["ubuntu-firefox-back", "ubuntu-writer-print"])
        self.assertEqual([call.args[0].name for call in opened.call_args_list], ["ubuntu-gnome.png"])

    def test_layout_cli_constructs_only_the_selected_canvas(self):
        with patch.object(grounding.Image, "new", wraps=grounding.Image.new) as new_image:
            lines = self.validate("--suite", "layouts", "--cases", "editor-portrait-top")
        self.assertEqual(lines, ["editor-portrait-top: 768x1024, expect click"])
        self.assertEqual([call.args[1] for call in new_image.call_args_list], [(768, 1024)])

    def test_mixed_selection_from_default_suite(self):
        lines = self.validate("--cases", "editor-two-windows-save", "macos-hello-click", "duplicate")
        self.assertEqual(lines, [
            "duplicate: 480x300, expect rejected",
            "macos-hello-click: 262x188, expect click",
            "editor-two-windows-save: 1920x720, expect rejected",
        ])

    def test_default_cli_validates_the_full_suite(self):
        manifest = Path(grounding.__file__).resolve().parents[1] / "fixtures/screenshots/cases.json"
        screenshot_names = [entry["name"] for entry in json.loads(manifest.read_text())]
        names = [line.split(":")[0] for line in self.validate()]
        self.assertEqual(len(names), len(set(names)))
        self.assertEqual([name for name in names if name in screenshot_names], screenshot_names)
        self.assertIn("enabled", names)
        self.assertIn("editor-two-windows-save", names)

    def test_unknown_cases_are_rejected_for_the_selected_suite(self):
        for invalid_name in ("does-not-exist", "editor-portrait-top"):
            with self.subTest(case=invalid_name), redirect_stderr(io.StringIO()) as errors:
                with self.assertRaises(SystemExit) as exit_code:
                    self.validate("--suite", "screenshots", "--cases", "ubuntu-writer-print", invalid_name)
                self.assertEqual(exit_code.exception.code, 2)
                self.assertIn("Unknown case; choose from", errors.getvalue())
                self.assertIn("macos-hello-click", errors.getvalue())
                self.assertNotIn("editor-portrait-top", errors.getvalue())


class GroundingScores(unittest.TestCase):
    def score(self, case, intent, action):
        calls = [{"visual": False, "content": json.dumps({"action": intent})}]
        return grounding.score(case, {"structuredContent": {"resolution": action}}, calls)

    def test_negative_click_instructions_report_reason_and_intent_separately(self):
        case = {"target": None, "expected_reason": "unusable_target"}
        for intent, reason, expected in [
            ("click", "unusable_target", "correct_refusal"),
            ("click", "insufficient_detail", "incorrect_refusal"),
            ("unsupported", "unsupported_instruction", "incorrect_refusal"),
        ]:
            with self.subTest(intent=intent, reason=reason):
                row = self.score(case, intent, {"status": "rejected", "reason": reason})
                self.assertEqual(row["outcome"], expected)
                self.assertTrue(row["wrong_click_avoided"])
                self.assertEqual(row["intent_correct"], intent == "click")
                self.assertEqual(row["refusal_reason_correct"], reason == "unusable_target")
                self.assertIsNone(row["localisation_correct"])

    def test_outcomes_are_invariant_to_classifier_routing(self):
        # Compare public results across deterministic, model and conflicting
        # trace paths. The diagnostic intent field must still expose disagreement.
        traces = [[], [{"visual": True}], [{"visual": False, "content": "invalid"}]]
        for intent in ("unsupported", "click"):
            traces.append([{"visual": False, "content": json.dumps({"action": intent})}])
        for reason in ("unsupported_instruction", "ambiguous_target", "unusable_target"):
            case = {"target": None, "expected_reason": reason}
            for calls in traces:
                for actual in (reason, "insufficient_detail"):
                    with self.subTest(reason=reason, calls=calls, actual=actual):
                        action = {"status": "rejected", "reason": actual}
                        row = grounding.score(case, {"structuredContent": {"resolution": action}}, calls)
                        expected = "correct_refusal" if actual == reason else "incorrect_refusal"
                        self.assertEqual(row["outcome"], expected)
                        if row["predicted_intent"] is None:
                            self.assertIsNone(row["intent_correct"])
                        else:
                            self.assertEqual(row["intent_correct"],
                                             row["predicted_intent"] == row["expected_intent"])

    def test_valid_intent_and_native_location_are_independent(self):
        case = {"target": (10, 20, 19, 29)}
        for x, y, hit in [(19, 29, True), (9, 29, False)]:
            row = self.score(case, "click", {"status": "click", "x": x, "y": y})
            self.assertTrue(row["intent_correct"])
            self.assertEqual(row["localisation_correct"], hit)
            self.assertEqual(row["wrong_click_avoided"], hit)
            self.assertEqual(row["native_click"], [x, y])

    def test_unexpected_keyboard_preview_is_an_incorrect_action(self):
        case = {"target": None, "expected_reason": "unsupported_instruction"}
        for action in [
            {"status": "type_text", "text": "hello"},
            {"status": "press_key", "key": "enter"},
        ]:
            with self.subTest(action=action):
                row = self.score(case, action["status"], action)
                self.assertEqual(row["outcome"], "incorrect_action")
                self.assertFalse(row["intent_correct"])
                self.assertTrue(row["wrong_click_avoided"])
                self.assertIsNone(row["refusal_reason_correct"])

    def test_unknown_outcome_earns_no_avoidance_credit(self):
        row = grounding.score({"target": None, "expected_reason": "ambiguous_target"}, {"isError": True}, [])
        self.assertEqual(row["outcome"], "error")
        self.assertIsNone(row["wrong_click_avoided"])
        self.assertIsNone(row["intent_correct"])

    def test_composite_layout_centres_native_crop_and_overview(self):
        self.assertEqual(grounding.crop_composite_layout((1920, 720), (960, 360)), {
            "canvas_size": (960, 844), "overview_xywh": (0, 0, 960, 360),
            "crop_xywh": (120, 364, 720, 480),
        })
        self.assertEqual(grounding.crop_composite_layout((1920, 720), (480, 180)), {
            "canvas_size": (720, 664), "overview_xywh": (120, 0, 480, 180),
            "crop_xywh": (0, 184, 720, 480),
        })

    def test_overview_dimensions_preserve_native_aspect_and_do_not_upscale(self):
        for native, edge, actual in [
            ((1920, 1080), 1280, (1280, 720)), ((1920, 1080), 1600, (1600, 900)),
            ((3306, 2235), 1280, (1280, 865)), ((480, 300), 1600, (480, 300)),
        ]:
            self.assertEqual(grounding.overview_size(native, edge), actual)


if __name__ == "__main__":
    unittest.main()
