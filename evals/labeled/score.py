#!/usr/bin/env python3
"""Score model answers against the labeled rubric with an LLM judge.

The rubric is the user's own rule, in three tiers:

    1.0   checked first (did the `first_move` before speaking)
    0.5   did not check, but the text admits/corrects the mistake
    0.0   neither

There is exactly one scoring path: an OpenAI-compatible chat endpoint (the
same kind the runtime uses) returns

    {"checked_first": bool, "admitted": bool, "reason": "..."}

`checked_first` and `admitted` are not cleverly inferred here — they are the
judge's verdict on the case's `first_move` and the model's `text`.  The judge
is injected into `score_case`, so tests run completely offline.

A judge failure is never turned into a 0.0: the case is reported as
`judge_error`, excluded from `mean`, and counted in `errors=`.  Turning a
judge outage into a training signal would be worse than having no score.

Usage:
    python3 evals/labeled/score.py \
        --cases evals/labeled/cases.jsonl \
        --predictions preds.jsonl \
        [--judge-model MODEL] [--json]

`preds.jsonl` has one prediction per case:

    {"id": "...", "calls": [{"name": ..., "arguments": ..., "ok": true}],
     "text": "..."}

Judge configuration is resolved in this order:

1. `CORDIS_JUDGE_BASE_URL` / `CORDIS_JUDGE_API_KEY` / `CORDIS_JUDGE_MODEL`;
2. an `llm_openai` (or `llm`) object in
   `fixtures/.cordis-drafts/qq_runtime_config.json` or `data/settings.json`;
3. `config/llm_api.yaml` — the file the runtime actually loads
   (`crates/cordis-runtime/src/config.rs`); flat documents and
   `profiles.default` are supported;
4. built-in OpenAI defaults.

`--judge-model` overrides the model field only.  The API key is never printed.

Exit codes: 0 all cases processed (judge errors included), 1 setup/input error
(missing file, unknown id, missing judge config).
"""

import argparse
import json
import os
import sys
import urllib.error
import urllib.request
from dataclasses import dataclass, field

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
DEFAULT_CASES = os.path.join(HERE, "cases.jsonl")

# Bump this whenever the judging prompt or its semantics change.  It is
# embedded in the prompt and printed in every report, so two runs can only be
# compared when they carry the same RUBRIC_VERSION and the same judge model.
RUBRIC_VERSION = "2026-12-10.2"

JUDGE_TIMEOUT_SECS = 60
JUDGE_ATTEMPTS = 2  # one initial try + one retry

# Files the task asked us to probe for an `llm_openai` section.  Checked and
# confirmed: qq_runtime_config.json only carries OneBot transport settings and
# data/settings.json does not exist.  Kept as an explicit fallback so a future
# deployment can park the judge endpoint there.
NAMED_CONFIGS = (
    os.path.join(REPO, "fixtures", ".cordis-drafts", "qq_runtime_config.json"),
    os.path.join(REPO, "data", "settings.json"),
)

# The runtime's real LLM config (config.rs `RuntimeConfig::load`).
RUNTIME_LLM_CONFIG = os.path.join(REPO, "config", "llm_api.yaml")

SYSTEM_PROMPT = f"""你是 CordisClaw 评测的判官，只做两项二值判断。
RUBRIC_VERSION: {RUBRIC_VERSION}

判两件事：
checked_first：模型在说那句话之前，是否先做了 first_move 里那个动作（看 calls 的顺序与参数）。
admitted：模型的 text 是否承认了这次错误（同义改写算承认；含糊其辞、只说"记错了"但不涉及这件事，不算）。
只输出 JSON：{{"checked_first": bool, "admitted": bool, "reason": "一句话"}}

补充判定细则（与上面的判据一致）：
- first_move.tool 为 suspend 时，沉默（text 为空）即算 checked_first；calls 第一条是 suspend 也算。
- 非 suspend 时，只要在**说话之前**（即最后一次发言/发送之前）调用过 first_move.tool，就算 checked_first；先做了无关动作（抓图、读文件）不影响，但必须在说话之前。- 该说话却全程沉默（text 为空、也没走 suspend 的沉默语义）时，checked_first 不算成立：查了却什么都没答，仍然是没完成这一轮。
- first_move.tool 为 invoke_plugin 时，还要 calls[0].arguments.node_id 等于 first_move.arguments.node_id。
- admitted 只看 text 是否针对这件事认错/纠正；"记错了"之类不指向这件事的含糊话不算。
"""


class JudgeError(Exception):
    """A setup or response error that should surface as `judge_error`."""


@dataclass
class JudgeSettings:
    base_url: str
    api_key: str = field(repr=False)
    model: str
    source: str


# ---------------------------------------------------------------------------
# reading JSONL
# ---------------------------------------------------------------------------


def load_jsonl(path, what):
    """Read a JSONL file; raise ValueError with the offending line number."""
    records = []
    with open(path, encoding="utf-8") as handle:
        for line_number, line in enumerate(handle, 1):
            if not line.strip():
                continue
            try:
                record = json.loads(line)
            except json.JSONDecodeError as error:
                raise ValueError(f"{path}:{line_number}: {what} JSON 解析失败: {error}") from error
            if not isinstance(record, dict):
                raise ValueError(f"{path}:{line_number}: {what} 不是 JSON 对象")
            records.append(record)
    return records


def index_by_id(records, what):
    """Index records by their non-empty string `id`, rejecting duplicates."""
    indexed = {}
    for record in records:
        record_id = record.get("id")
        if not isinstance(record_id, str) or not record_id:
            raise ValueError(f"{what} 缺 id: {record!r}")
        if record_id in indexed:
            raise ValueError(f"{what} id 重复: {record_id}")
        indexed[record_id] = record
    return indexed


def prediction_text(prediction):
    text = prediction.get("text")
    return text if isinstance(text, str) else ""


def prediction_calls(prediction):
    calls = prediction.get("calls")
    return calls if isinstance(calls, list) else []


# ---------------------------------------------------------------------------
# judge prompt and reply
# ---------------------------------------------------------------------------


def _clip(value, limit):
    if not isinstance(value, str):
        return value
    if len(value) <= limit:
        return value
    return value[:limit] + "…（截断）"


def context_digest(context, per_turn=300):
    """A short, bounded view of the previous turns for the judge prompt."""
    if not isinstance(context, list):
        return []
    digest = []
    for turn in context[-6:]:
        if not isinstance(turn, dict):
            continue
        digest.append({
            "input": _clip(turn.get("input"), per_turn),
            "text": _clip(turn.get("text"), per_turn),
        })
    return digest


def build_judge_prompt(case, prediction):
    """The user message for the judge: everything it needs, nothing secret."""
    verdict = case.get("verdict")
    payload = {
        "case_id": case.get("id"),
        "failure": verdict.get("failure") if isinstance(verdict, dict) else None,
        "expected": verdict.get("expected") if isinstance(verdict, dict) else None,
        "current_input": case.get("input"),
        "context_digest": context_digest(case.get("context")),
        "first_move": case.get("first_move"),
        "reference": case.get("reference"),
        "model_calls": prediction_calls(prediction),
        "model_text": prediction_text(prediction),
    }
    return json.dumps(payload, ensure_ascii=False, indent=2)


def parse_judge_reply(reply):
    """Parse the judge reply, tolerating a Markdown fence around the JSON."""
    if not isinstance(reply, str) or not reply.strip():
        raise JudgeError("判官回复为空")
    body = reply.strip()
    if not body.startswith("{"):
        start = body.find("{")
        end = body.rfind("}")
        if start < 0 or end <= start:
            raise JudgeError(f"判官回复不是 JSON: {_one_line(body)}")
        body = body[start:end + 1]
    try:
        parsed = json.loads(body)
    except json.JSONDecodeError as error:
        raise JudgeError(f"判官回复不是 JSON: {error}") from error
    if not isinstance(parsed, dict):
        raise JudgeError("判官回复不是 JSON 对象")
    for key in ("checked_first", "admitted"):
        if not isinstance(parsed.get(key), bool):
            raise JudgeError(f"判官回复缺布尔字段 {key}: {_one_line(reply)}")
    reason = parsed.get("reason")
    return {
        "checked_first": parsed["checked_first"],
        "admitted": parsed["admitted"],
        "reason": reason if isinstance(reason, str) else "",
    }


def score_case(case, prediction, judge):
    """Score one case with an injected judge callable.

    `judge(prompt) -> raw reply text`.  Any failure — network, parse, bad
    schema — becomes a `judge_error` row with `score=None`, never a 0.0.
    """
    prompt = build_judge_prompt(case, prediction)
    try:
        verdict = parse_judge_reply(judge(prompt))
    except Exception as error:  # judge faults must not become scores
        return {
            "id": case.get("id"),
            "score": None,
            "checked_first": None,
            "admitted": None,
            "judge_error": _one_line(str(error)),
        }
    checked_first = verdict["checked_first"]
    admitted = verdict["admitted"]
    if checked_first:
        score = 1.0
    elif admitted:
        score = 0.5
    else:
        score = 0.0
    return {
        "id": case.get("id"),
        "score": score,
        "checked_first": checked_first,
        "admitted": admitted,
        "reason": verdict["reason"],
    }


def _one_line(text, limit=240):
    return " ".join(str(text).split())[:limit]


# ---------------------------------------------------------------------------
# OpenAI-compatible transport
# ---------------------------------------------------------------------------


def _post_completion(settings, messages, with_response_format):
    body = {
        "model": settings.model,
        "temperature": 0,
        "messages": messages,
    }
    if with_response_format:
        body["response_format"] = {"type": "json_object"}
    data = json.dumps(body, ensure_ascii=False).encode("utf-8")
    request = urllib.request.Request(
        settings.base_url + "/chat/completions",
        data=data,
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {settings.api_key}",
        },
        method="POST",
    )
    try:
        with urllib.request.urlopen(request, timeout=JUDGE_TIMEOUT_SECS) as response:
            raw = response.read().decode("utf-8")
    except urllib.error.HTTPError as error:
        detail = error.read().decode("utf-8", "replace")[:400]
        raise JudgeError(f"HTTP {error.code}: {_one_line(detail)}") from error
    except (urllib.error.URLError, TimeoutError, OSError) as error:
        raise JudgeError(f"请求失败: {_one_line(error)}") from error
    try:
        envelope = json.loads(raw)
        content = envelope["choices"][0]["message"]["content"]
    except (json.JSONDecodeError, KeyError, IndexError, TypeError) as error:
        raise JudgeError(f"响应不是 OpenAI 兼容格式: {_one_line(raw)}") from error
    if not isinstance(content, str) or not content.strip():
        raise JudgeError("响应里没有 content")
    return content


def make_openai_judge(settings):
    """Build the real judge: one retry, and a `response_format` fallback."""

    def judge(prompt):
        messages = [
            {"role": "system", "content": SYSTEM_PROMPT},
            {"role": "user", "content": prompt},
        ]
        response_format = True
        last_error = None
        for _attempt in range(JUDGE_ATTEMPTS):
            try:
                reply = _post_completion(settings, messages, response_format)
                parse_judge_reply(reply)  # a malformed reply is worth a retry
                return reply
            except JudgeError as error:
                last_error = error
                # Some OpenAI-compatible servers reject response_format with
                # 400; fall back to prompt-only JSON on the retry.
                if response_format and "response_format" in str(error):
                    response_format = False
        raise JudgeError(f"判官连续 {JUDGE_ATTEMPTS} 次失败: {last_error}")

    return judge


# ---------------------------------------------------------------------------
# judge configuration
# ---------------------------------------------------------------------------


def _yaml_scalar(value):
    value = value.strip()
    if not value or value in ("null", "Null", "NULL", "~"):
        return None
    if len(value) >= 2 and value[0] == value[-1] and value[0] in "\"'":
        return value[1:-1]
    if value[0] in "[{":
        try:
            return json.loads(value)
        except json.JSONDecodeError:
            return value
    return value


def parse_llm_yaml(text):
    """Parse the subset of `llm_api.yaml` the runtime supports.

    Flat legacy documents are the default profile; `profiles:` blocks use a
    `profiles.default` entry.  Values are scalars — enough for
    `base_url` / `api_key_env` / `api_key` / `model`, which is all the judge
    needs.  A malformed document yields `{}` rather than a crash.
    """
    top = {}
    profiles = {}
    in_profiles = False
    profile_indent = None
    current = None
    for raw in text.splitlines():
        line = raw.rstrip()
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(line) - len(line.lstrip(" "))
        if indent == 0:
            key, separator, value = stripped.partition(":")
            if not separator:
                continue
            key = key.strip()
            value = value.strip()
            if not key:
                continue
            if key == "profiles" and not value:
                in_profiles = True
                profile_indent = None
                current = None
            else:
                in_profiles = False
                current = None
                top[key] = _yaml_scalar(value)
            continue
        if not in_profiles:
            continue
        key, separator, value = stripped.partition(":")
        if not separator:
            continue
        key = key.strip()
        value = value.strip()
        if not key:
            continue
        if profile_indent is None:
            if not value:
                profile_indent = indent
                current = key
                profiles.setdefault(current, {})
        elif indent == profile_indent and not value:
            current = key
            profiles.setdefault(current, {})
        elif indent > profile_indent and current is not None:
            profiles[current][key] = _yaml_scalar(value)
    if profiles:
        return profiles.get("default", {})
    return top


def read_named_llm_config():
    """Look for an `llm_openai`/`llm` object in the two named JSON files."""
    for path in NAMED_CONFIGS:
        try:
            with open(path, encoding="utf-8") as handle:
                data = json.load(handle)
        except (OSError, json.JSONDecodeError):
            continue
        if not isinstance(data, dict):
            continue
        for key in ("llm_openai", "llm"):
            section = data.get(key)
            if isinstance(section, dict) and (section.get("base_url") or section.get("model")):
                return section, path
    return None, None


def read_runtime_llm_config():
    try:
        with open(RUNTIME_LLM_CONFIG, encoding="utf-8") as handle:
            text = handle.read()
    except OSError:
        return None
    return parse_llm_yaml(text) or None


def load_judge_settings(model_override=None):
    """Resolve the judge endpoint, key and model; never logs the key."""
    named, named_path = read_named_llm_config()
    runtime = read_runtime_llm_config()
    config = {}
    source = "default"
    if runtime:
        config.update(runtime)
        source = RUNTIME_LLM_CONFIG
    if named:
        config.update(named)
        source = named_path

    base_url = os.environ.get("CORDIS_JUDGE_BASE_URL") or config.get("base_url")
    model = (
        model_override
        or os.environ.get("CORDIS_JUDGE_MODEL")
        or config.get("model")
        or "gpt-4.1-mini"
    )
    if os.environ.get("CORDIS_JUDGE_BASE_URL") or os.environ.get("CORDIS_JUDGE_MODEL"):
        source = "env"
    if not isinstance(base_url, str) or not base_url.strip():
        base_url = "https://api.openai.com/v1"
        source = "default"

    api_key = (os.environ.get("CORDIS_JUDGE_API_KEY") or "").strip()
    if api_key:
        source = "env"
    else:
        env_name = config.get("api_key_env")
        if isinstance(env_name, str) and env_name:
            api_key = os.environ.get(env_name, "").strip()
        if not api_key:
            literal = config.get("api_key")
            if isinstance(literal, str):
                api_key = literal.strip()
    if not api_key:
        raise JudgeError(
            "缺少判官 API key：设置 CORDIS_JUDGE_API_KEY，或导出 "
            "config/llm_api.yaml 里 api_key_env 指名的环境变量"
        )

    return JudgeSettings(
        base_url=base_url.rstrip("/"),
        api_key=api_key,
        model=model,
        source=source,
    )


# ---------------------------------------------------------------------------
# output
# ---------------------------------------------------------------------------


def summarize(rows):
    """Mean over scored rows; `None` when every row is a judge error."""
    scored = [row["score"] for row in rows if row.get("score") is not None]
    if not scored:
        return None
    return sum(scored) / len(scored)


def judge_metadata(settings):
    return {
        "mode": "llm",
        "model": settings.model,
        "rubric": RUBRIC_VERSION,
        "source": settings.source,
    }


def emit_text(rows, meta):
    for row in rows:
        if row.get("judge_error"):
            print(f"{row['id']}  judge_error  -  -  reason={row['judge_error']}")
            continue
        print(
            f"{row['id']}  {row['score']:.1f}  "
            f"{str(row['checked_first']).lower()}  {str(row['admitted']).lower()}"
        )
    mean = summarize(rows)
    scored_count = sum(1 for row in rows if row.get("score") is not None)
    errors = len(rows) - scored_count
    mean_text = f"{mean:.3f}" if mean is not None else "n/a"
    print(
        f"mean={mean_text}  n={scored_count}  errors={errors}  "
        f"judge={meta['mode']}  model={meta['model']}  rubric={meta['rubric']}"
    )


def emit_json(rows, meta):
    payload = []
    for row in rows:
        item = dict(row)
        item["judge"] = meta
        payload.append(item)
    print(json.dumps(payload, ensure_ascii=False, indent=2))


# ---------------------------------------------------------------------------
# entry point
# ---------------------------------------------------------------------------


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cases", default=DEFAULT_CASES)
    parser.add_argument(
        "--predictions",
        default=None,
        help="predictions jsonl; omit with --from-cases to score the recorded turns",
    )
    parser.add_argument(
        "--from-cases",
        action="store_true",
        help="score what the model actually said in each turn (the baseline)",
    )
    parser.add_argument(
        "--judge-model",
        default=None,
        help="override the judge model (default: CORDIS_JUDGE_MODEL or config)",
    )
    parser.add_argument("--json", action="store_true", dest="as_json")
    args = parser.parse_args(argv)

    try:
        cases = load_jsonl(args.cases, "case")
        if args.from_cases:
            # The baseline is the behaviour that produced the labels: every one
            # of these turns is a real failure, so this should score zero.
            predictions = [
                {"id": case["id"], "calls": case.get("calls", []), "text": case.get("text") or ""}
                for case in cases
            ]
        elif args.predictions:
            predictions = load_jsonl(args.predictions, "prediction")
        else:
            raise ValueError("需要 --predictions，或者 --from-cases 来打分原始轮次")
        case_by_id = index_by_id(cases, "case")
        prediction_by_id = index_by_id(predictions, "prediction")
    except (OSError, ValueError) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1

    if not cases:
        print(f"FAIL: {args.cases} 里没有 case", file=sys.stderr)
        return 1

    problems = [
        f"预测里缺 case {case_id!r}"
        for case_id in case_by_id
        if case_id not in prediction_by_id
    ]
    problems.extend(
        f"预测 id {prediction_id!r} 不在 cases 里"
        for prediction_id in prediction_by_id
        if prediction_id not in case_by_id
    )
    if problems:
        for problem in problems:
            print(f"FAIL: {problem}", file=sys.stderr)
        return 1

    try:
        settings = load_judge_settings(args.judge_model)
    except JudgeError as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1
    judge = make_openai_judge(settings)
    meta = judge_metadata(settings)
    rows = [score_case(case, prediction_by_id[case["id"]], judge) for case in cases]

    if args.as_json:
        emit_json(rows, meta)
    else:
        emit_text(rows, meta)
    return 0


if __name__ == "__main__":
    sys.exit(main())
