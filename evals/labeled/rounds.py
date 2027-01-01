#!/usr/bin/env python3
"""Run the replay several times and report the spread.

One run of nine cases says almost nothing: the same prompt is worth 0.167 on one
attempt and 0.333 on the next, because a single case flipping is the whole
distance. This runs the replay N times, scores each run, and prints the per-case
outcome so an improvement can be told apart from a lucky draw.

    python3 evals/labeled/rounds.py --rounds 3
    python3 evals/labeled/rounds.py --rounds 5 --keep /tmp/rounds

Needs the runtime built (`cargo build -p cordis-cli`) and the LLM key in the
environment, exactly like running `replay` by hand.
"""

import argparse
import json
import os
import re
import statistics
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
DEFAULT_CASES = os.path.join(HERE, "cases.jsonl")
RUNTIME = os.path.join(REPO, "target", "debug", "cordis-runtime")
SCORE = os.path.join(HERE, "score.py")

SCORE_LINE = re.compile(r"^(labeled-\S+)\s+([0-9.]+)\s+(\S+)\s+(\S+)$")


def replay(runtime, cases, out, limit=None, timeout=1800):
    command = [runtime, "replay", "fixtures", "--cases", cases, "--out", out]
    if limit:
        command += ["--limit", str(limit)]
    result = subprocess.run(command, cwd=REPO, capture_output=True, text=True, timeout=timeout)
    if result.returncode != 0:
        raise SystemExit(f"replay failed ({result.returncode}):\n{result.stderr[-2000:]}")


def score(predictions):
    """Return (scores_by_id, summary_line) for one predictions file."""
    result = subprocess.run(
        [sys.executable, SCORE, "--predictions", predictions],
        cwd=REPO,
        capture_output=True,
        text=True,
        timeout=1800,
    )
    if result.returncode != 0:
        raise SystemExit(f"score failed ({result.returncode}):\n{result.stderr[-2000:]}")
    scores, summary = {}, ""
    for line in result.stdout.splitlines():
        match = SCORE_LINE.match(line)
        if match:
            scores[match.group(1)] = float(match.group(2))
        elif line.startswith("mean="):
            summary = line
    return scores, summary


def mean_of(summary):
    match = re.search(r"mean=([0-9.]+|n/a)", summary)
    if not match or match.group(1) == "n/a":
        return None
    return float(match.group(1))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--cases", default=DEFAULT_CASES)
    parser.add_argument("--limit", type=int, default=None)
    parser.add_argument("--keep", default=None, help="directory to keep predictions in")
    parser.add_argument(
        "--runtime",
        default=RUNTIME,
        help="runtime binary to drive (point this at a copy so a concurrent build cannot swap it)",
    )
    args = parser.parse_args(argv)

    if not os.path.exists(args.runtime):
        raise SystemExit(f"missing {args.runtime}; run `cargo build -p cordis-cli` first")

    per_round, per_case = [], {}
    for index in range(1, args.rounds + 1):
        if args.keep:
            os.makedirs(args.keep, exist_ok=True)
            out = os.path.join(args.keep, f"preds-{index}.jsonl")
        else:
            out = f"/tmp/cordis-rounds-{index}.jsonl"
        replay(args.runtime, args.cases, out, args.limit)
        scores, summary = score(out)
        value = mean_of(summary)
        per_round.append(value)
        for case_id, score_value in scores.items():
            per_case.setdefault(case_id, []).append(score_value)
        shown = "n/a" if value is None else f"{value:.3f}"
        print(f"round {index}: mean={shown}  {summary}")

    usable = [value for value in per_round if value is not None]
    print()
    if usable:
        spread = statistics.pstdev(usable) if len(usable) > 1 else 0.0
        print(f"rounds: n={len(usable)}  mean={statistics.mean(usable):.3f}  sd={spread:.3f}")
    print("per case:")
    for case_id in sorted(per_case):
        values = per_case[case_id]
        marks = " ".join("n/a" if v is None else f"{v:.1f}" for v in values)
        stable = "stable" if len(set(values)) == 1 else "varies"
        print(f"  {case_id:46s} {marks}   {stable}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
