#!/usr/bin/env python3
"""Validate `evals/labeled/cases.jsonl`.

Four invariants are enforced for every case:

* `verdict.label` is `"bad"` (these are failure cases);
* `verdict.failure` is one of the seven root-cause labels;
* `verdict.expected` is a non-empty string;
* `reference` is a non-empty string (the training target);
* `input` is a non-empty string.

On failure it prints one line per problem and exits 1.  On success it prints
`OK: N cases ...` and exits 0.

Usage:
    python3 evals/labeled/check.py [PATH]

`PATH` defaults to `cases.jsonl` next to this script.
"""

import argparse
import json
import os
import sys

FAILURE_LABELS = frozenset({
    "fabricated_tool_result",
    "fabricated_own_history",
    "fabricated_cause",
    "unchecked_capability_denial",
    "stale_answer",
    "escalated_rudeness",
    "unverifiable_delivery_claim",
})

DEFAULT_PATH = os.path.join(os.path.dirname(os.path.abspath(__file__)), "cases.jsonl")


def check_first_move(move):
    """`first_move` is the check the turn should have made before speaking."""
    if not isinstance(move, dict):
        return ["first_move 缺失（先做的那个动作）"]
    problems = []
    tool = move.get("tool")
    if not isinstance(tool, str) or not tool.strip():
        problems.append("first_move.tool 为空")
    if not isinstance(move.get("arguments"), dict):
        problems.append("first_move.arguments 不是对象")
    why = move.get("why")
    if not isinstance(why, str) or not why.strip():
        problems.append("first_move.why 为空")
    return problems


def validate_case(case):
    """Return a list of human-readable problems; empty means the case is valid."""
    if not isinstance(case, dict):
        return ["case 不是 JSON 对象"]

    problems = []

    case_input = case.get("input")
    if not isinstance(case_input, str) or not case_input.strip():
        problems.append("input 为空")

    verdict = case.get("verdict")
    if not isinstance(verdict, dict):
        problems.append("verdict 缺失或不是对象")
        return problems

    label = verdict.get("label")
    if label != "bad":
        problems.append(f"verdict.label={label!r}，应为 'bad'")

    failure = verdict.get("failure")
    if failure not in FAILURE_LABELS:
        problems.append(f"verdict.failure={failure!r} 不在 7 个 label 内")

    expected = verdict.get("expected")
    if not isinstance(expected, str) or not expected.strip():
        problems.append("verdict.expected 为空")
    reference = case.get("reference")
    if not isinstance(reference, str) or not reference.strip():
        problems.append("reference 为空（训练目标）")
    problems.extend(check_first_move(case.get("first_move")))

    return problems


def check_file(path):
    """Return (case_count, problems); each problem is (line, case_id, message)."""
    problems = []
    count = 0
    with open(path, encoding="utf-8") as handle:
        for line_number, line in enumerate(handle, 1):
            if not line.strip():
                continue
            count += 1
            try:
                case = json.loads(line)
            except json.JSONDecodeError as error:
                problems.append((line_number, "<parse>", f"JSON 解析失败: {error}"))
                continue
            case_id = case.get("id", "<no-id>") if isinstance(case, dict) else "<non-object>"
            for message in validate_case(case):
                problems.append((line_number, case_id, message))
    return count, problems


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", nargs="?", default=DEFAULT_PATH)
    args = parser.parse_args(argv)

    path = args.path
    if not os.path.exists(path):
        print(f"FAIL: {path} 不存在，先跑 build.py", file=sys.stderr)
        return 1
    try:
        count, problems = check_file(path)
    except OSError as error:
        print(f"FAIL: 读不到 {path}: {error}", file=sys.stderr)
        return 1

    if problems:
        for line_number, case_id, message in problems:
            print(f"{path}:{line_number}: {case_id}: {message}")
        print(f"FAIL: {len(problems)} 个问题 / {count} 条 case")
        return 1

    print(f"OK: {count} cases in {path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
