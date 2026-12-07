"""The benchmark results table: one CSV per benchmark, one row per task,
plus a run-level index CSV.

Each row carries what a comparison or a chart needs and nothing more:
reward, model, harness, attempt, tokens, wall time, model requests and
tool calls. No transcripts, no answers, no task contents - a task is its
public id. Values come from Harbor's per-trial `result.json` and dizzi's
transcript under the trial's `agent/sessions/`; a quota-killed trial
(input and no output tokens) is `real=0` and carries only what it has.

Writes `benchmarks/data/tasks.csv` and `benchmarks/data/runs.csv`. The
tables are committed; the result directories they summarize are not.

    python3 benchmarks/build_data_tables.py [RESULT_DIR ...]
"""

import csv
import datetime
import glob
import json
import os
import sys

HERE = os.path.dirname(__file__)
OUT = os.path.join(HERE, "data")

TASK_HEADER = [
    "benchmark", "run_dir", "task_id", "agent", "agent_version",
    "model", "provider", "harness", "effort", "attempt",
    "reward", "real", "exception",
    "input_tokens", "cache_read_tokens", "output_tokens",
    "model_requests", "tool_calls", "bash_calls",
    "cost_usd", "wall_secs",
]
RUN_HEADER = ["benchmark", "run_dir", "started_at", "tasks", "real", "passed",
              "input_tokens", "output_tokens", "wall_secs"]


def wall(tr):
    try:
        a = datetime.datetime.fromisoformat(tr["started_at"].replace("Z", "+00:00"))
        b = datetime.datetime.fromisoformat(tr["finished_at"].replace("Z", "+00:00"))
        return round((b - a).total_seconds(), 1)
    except (KeyError, ValueError, AttributeError):
        return ""


def effort_of(tr):
    try:
        return tr["config"]["agent"]["kwargs"].get("reasoning_effort") or ""
    except (KeyError, TypeError):
        return ""


def transcript_stats(trial_dir):
    """Model requests and tool calls from dizzi's transcript."""
    reqs = tools = bash = 0
    for p in glob.glob(os.path.join(trial_dir, "agent", "sessions", "*.jsonl")):
        for line in open(p, encoding="utf-8", errors="replace"):
            try:
                e = json.loads(line)
            except ValueError:
                continue
            if e.get("type") != "assistant":
                continue
            reqs += 1
            for b in (e.get("message") or {}).get("content", []) or []:
                if isinstance(b, dict) and b.get("type") == "tool_use":
                    tools += 1
                    if b.get("name") == "bash":
                        bash += 1
    return reqs, tools, bash


def rows_from(date_dir, benchmark, attempt):
    """(run-level totals, per-task rows) for one result directory."""
    run = {"benchmark": benchmark, "run_dir": os.path.basename(date_dir),
           "started_at": "", "tasks": 0, "real": 0, "passed": 0,
           "input_tokens": 0, "output_tokens": 0, "wall_secs": 0.0}
    task_rows = []
    for p in sorted(glob.glob(os.path.join(date_dir, "task-*", "result.json"))):
        try:
            data = json.load(open(p))
        except (OSError, ValueError):
            continue
        for tr in data.get("trials") or [data]:
            if not isinstance(tr, dict):
                continue
            ar = tr.get("agent_result") or {}
            i, c, o = (ar.get("n_input_tokens") or 0,
                       ar.get("n_cache_tokens") or 0,
                       ar.get("n_output_tokens") or 0)
            real = bool(i and o)
            r = ((tr.get("verifier_result") or {}).get("rewards") or {}).get("reward")
            info = tr.get("agent_info") or {}
            mi = info.get("model_info") or {}
            tid = os.path.basename(os.path.dirname(p)).split("__")[0]
            reqs, tools, bash = transcript_stats(os.path.dirname(p))
            w = wall(tr)
            task_rows.append({
                "benchmark": benchmark,
                "run_dir": run["run_dir"],
                "task_id": tid,
                "agent": info.get("name") or "dizzi",
                "agent_version": info.get("version") or "",
                "model": mi.get("name") or "",
                "provider": mi.get("provider") or "",
                "harness": "dizzi",
                "effort": effort_of(tr),
                "attempt": attempt,
                "reward": "" if r is None else r,
                "real": int(real),
                "exception": ((tr.get("exception_info") or {}).get("exception_type") or ""),
                "input_tokens": i + c,
                "cache_read_tokens": c,
                "output_tokens": o,
                "model_requests": reqs,
                "tool_calls": tools,
                "bash_calls": bash,
                "cost_usd": ar.get("cost_usd") if ar.get("cost_usd") is not None else "",
                "wall_secs": w,
            })
            if real:
                run["tasks"] += 1
                run["real"] += 1
                run["passed"] += int(r == 1.0)
                run["input_tokens"] += i + c
                run["output_tokens"] += o
                run["wall_secs"] += w
            elif not run["started_at"]:
                run["started_at"] = tr.get("started_at") or ""
    return run, task_rows


def prefer(prev, row):
    """The rule `summarize_qna_run.py` keeps the score by: a real-work
    grade beats a quota-killed one, and among real grades the later
    batch's grade stands (rows arrive in the CLI's date order)."""
    if prev is None:
        return row
    if prev["real"] and row["real"]:
        return row
    return row if (not prev["real"] and row["real"]) else prev


def write(rows, header, path, key):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", newline="") as f:
        w = csv.DictWriter(f, fieldnames=header)
        w.writeheader()
        for r in sorted(rows, key=key):
            w.writerow(r)


def main(dirs):
    task_rows, run_rows, seen = [], [], {}
    for date_dir, benchmark, attempt in dirs:
        run, rows = rows_from(date_dir, benchmark, attempt)
        # A task graded in a later batch replaces an earlier quota-killed
        # one: the same rule the README's score uses.
        for r in rows:
            seen[(r["task_id"], r["benchmark"])] = prefer(
                seen.get((r["task_id"], r["benchmark"])), r)
        run_rows.append(run)
    write(seen.values(), TASK_HEADER, os.path.join(OUT, "tasks.csv"),
          key=lambda r: (r["benchmark"], r["run_dir"], r["task_id"], r["attempt"]))
    write(run_rows, RUN_HEADER, os.path.join(OUT, "runs.csv"),
          key=lambda r: (r["benchmark"], r["run_dir"]))
    n = len(seen)
    real = sum(1 for r in seen.values() if r["real"])
    passed = sum(1 for r in seen.values() if r["reward"] == 1.0)
    print(f"tasks.csv: {n} rows ({real} with real work, {passed} passed)")
    print(f"runs.csv: {len(run_rows)} runs")


if __name__ == "__main__":
    if len(sys.argv) > 1:
        dirs = [(d, os.environ.get("BENCHMARK", "swe-atlas-qna"),
                 int(os.environ.get("ATTEMPT", "1"))) for d in sys.argv[1:]]
    else:
        dirs = [
            ("benchmarks/results/2026-12-05__09-55-28", "swe-atlas-qna", 1),
            ("benchmarks/results/2026-12-05__22-09-41", "swe-atlas-qna", 1),
            ("benchmarks/results/2026-12-06__09-09-57", "swe-atlas-qna", 1),
            ("benchmarks/results/2026-12-06__09-29-51", "swe-atlas-qna", 1),
        ]
    main(dirs)
