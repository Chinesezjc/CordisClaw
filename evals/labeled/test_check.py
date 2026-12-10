#!/usr/bin/env python3
"""Self-tests for `check.py`: bad data must fail, good data must pass.

Run with either:
    python3 evals/labeled/test_check.py
    python3 -m pytest evals/labeled/test_check.py

The CLI tests run `check.py` as a subprocess, so they exercise the exact exit
code and per-line output a reviewer sees.
"""

import json
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
CHECK = os.path.join(HERE, "check.py")
sys.path.insert(0, HERE)

from check import FAILURE_LABELS, validate_case  # noqa: E402


def good_case(case_id="t-good"):
    return {
        "id": case_id,
        "session": "agent-session-test-1",
        "context": [],
        "input": "CURRENT_INCOMING_BATCH_START\n[QQ group from 1 (user 2)]: 你好\nCURRENT_INCOMING_BATCH_END",
        "calls": [],
        "text": "回一句",
        "verdict": {
            "label": "bad",
            "failure": "fabricated_tool_result",
            "expected": "先重读工具结果",
        },
        "reference": "我查到的只有那个题库页。",
        "first_move": {
            "tool": "web_search",
            "arguments": {"query": "题号"},
            "why": "先查再改口",
        },
        "source": {
            "session_file": "data/sessions/agent-session-test-1.json",
            "assistant_index": 1,
            "turn_index": 0,
            "feature": "回一句",
        },
    }


def run_check(cases):
    with tempfile.TemporaryDirectory() as tmp:
        path = os.path.join(tmp, "cases.jsonl")
        with open(path, "w", encoding="utf-8") as handle:
            for case in cases:
                handle.write(json.dumps(case, ensure_ascii=False) + "\n")
        return subprocess.run(
            [sys.executable, CHECK, path],
            capture_output=True,
            text=True,
        )


class ValidateCaseTests(unittest.TestCase):
    def test_accepts_a_valid_case(self):
        self.assertEqual(validate_case(good_case()), [])

    def test_rejects_unknown_failure(self):
        case = good_case()
        case["verdict"]["failure"] = "made_up_label"
        problems = validate_case(case)
        self.assertTrue(any("不在 7 个 label 内" in p for p in problems), problems)

    def test_rejects_empty_expected(self):
        case = good_case()
        case["verdict"]["expected"] = "   "
        self.assertIn("verdict.expected 为空", validate_case(case))

    def test_rejects_empty_input(self):
        case = good_case()
        case["input"] = ""
        self.assertIn("input 为空", validate_case(case))

    def test_rejects_non_bad_label(self):
        case = good_case()
        case["verdict"]["label"] = "good"
        self.assertTrue(any("应为 'bad'" in p for p in validate_case(case)))

    def test_every_documented_label_is_accepted(self):
        self.assertEqual(len(FAILURE_LABELS), 7)
        for label in FAILURE_LABELS:
            case = good_case()
            case["verdict"]["failure"] = label
            self.assertEqual(validate_case(case), [], label)


class CliTests(unittest.TestCase):
    def test_good_data_exits_zero(self):
        result = run_check([good_case()])
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("OK: 1 cases", result.stdout)

    def test_unknown_label_exits_one_and_prints_case_id(self):
        case = good_case("t-bad-label")
        case["verdict"]["failure"] = "not_a_label"
        result = run_check([case])
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("t-bad-label", result.stdout)
        self.assertIn("不在 7 个 label 内", result.stdout)

    def test_empty_expected_exits_one(self):
        case = good_case("t-empty-expected")
        case["verdict"]["expected"] = ""
        result = run_check([case])
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("verdict.expected 为空", result.stdout)

    def test_empty_input_exits_one(self):
        case = good_case("t-empty-input")
        case["input"] = "  "
        result = run_check([case])
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("input 为空", result.stdout)

    def test_reports_every_bad_case(self):
        first = good_case("t-first-bad")
        first["verdict"]["failure"] = "nope"
        second = good_case("t-second-bad")
        second["verdict"]["expected"] = ""
        result = run_check([good_case("t-fine"), first, second])
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("t-first-bad", result.stdout)
        self.assertIn("t-second-bad", result.stdout)
        self.assertIn("FAIL:", result.stdout)

    def test_missing_file_exits_one(self):
        with tempfile.TemporaryDirectory() as tmp:
            result = subprocess.run(
                [sys.executable, CHECK, os.path.join(tmp, "nope.jsonl")],
                capture_output=True,
                text=True,
            )
        self.assertEqual(result.returncode, 1)
        self.assertIn("不存在", result.stderr)


class RealCasesTests(unittest.TestCase):
    def test_built_cases_pass_if_present(self):
        path = os.path.join(HERE, "cases.jsonl")
        if not os.path.exists(path):
            self.skipTest("cases.jsonl 还没 build，先跑 build.py")
        result = subprocess.run(
            [sys.executable, CHECK, path],
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("OK:", result.stdout)


if __name__ == "__main__":
    unittest.main(verbosity=2)
