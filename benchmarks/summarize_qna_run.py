"""The SWE-Atlas QnA full-run table's numbers, from the result directories.

Merges every batch, counts each task once, prefers a grade from a trial
that did real work over one from a trial killed by the quota wall, and
sums what the agent transcripts in the kept trials said. Run from the
repository root:

    python3 benchmarks/summarize_qna_run.py [RESULT_DIR ...]

With no arguments it reads the four directories of the 2026-12-05/06 run
recorded in README.md.
"""

import glob
import json
import os
import statistics
import sys

RESULTS = os.path.join(os.path.dirname(__file__), "results")


def grades(root):
    """Task id -> its kept grade and token totals. Later calls win ties."""
    out = {}
    for p in sorted(glob.glob(os.path.join(root, "task-*", "result.json"))):
        tid = os.path.basename(os.path.dirname(p)).split("__")[0]
        try:
            data = json.load(open(p))
            trials = data.get("trials") or [data]
        except (OSError, ValueError):
            continue
        for tr in trials:
            if not isinstance(tr, dict):
                continue
            r = (tr.get("verifier_result") or {}).get("rewards", {}).get("reward")
            if r is None:
                continue
            ar = tr.get("agent_result") or {}
            # Real work means the trial both read the repository and
            # generated an answer; a graded trial with input but no output
            # is a partial (say, killed mid-turn), never completed work.
            real = bool(ar.get("n_input_tokens")) and bool(ar.get("n_output_tokens"))
            rec = {
                "reward": r,
                "real": real,
                "in": (ar.get("n_input_tokens") or 0) + (ar.get("n_cache_tokens") or 0),
                "out": ar.get("n_output_tokens") or 0,
            }
            cur = out.get(tid)
            if cur is None or (not cur["real"] and real):
                out[tid] = rec
    return out


def summarize(dirs):
    kept = {}
    for d in dirs:
        for tid, rec in grades(d).items():
            cur = kept.get(tid)
            # A grade from a trial that did real work replaces one from a
            # trial the quota wall killed; among grades from real work the
            # latest batch's grade stands, like the Opus run's documented
            # reruns. A rerun's grades replace, not stack: each batch graded
            # the same task once, and six tasks were graded twice.
            if cur is None or (not cur["real"] and rec["real"]) or (cur["real"] and rec["real"]):
                kept[tid] = rec
    real = [v for v in kept.values() if v["real"]]
    n = len(real)
    passed = sum(1 for v in real if v["reward"] == 1.0)
    ins = [v["in"] / 1e6 for v in real]
    outs = [v["out"] / 1e3 for v in real]
    print(f"tasks with real work: {n}, passed: {passed} ({passed / n * 100:.1f}% of {n})")
    print(f"input tokens/task (cache reads counted in): "
          f"mean {statistics.mean(ins):.2f}M, median {statistics.median(ins):.2f}M, max {max(ins):.2f}M")
    print(f"output tokens/task: mean {statistics.mean(outs):.1f}k, median {statistics.median(outs):.1f}k")
    if len(kept) != n:
        print(f"{len(kept) - n} tasks hold only quota-killed grades (not counted)")


if __name__ == "__main__":
    dirs = sys.argv[1:] or [
        "2026-12-05__09-55-28",
        "2026-12-05__22-09-41",
        "2026-12-06__09-09-57",
        "2026-12-06__09-29-51",
    ]
    summarize([os.path.join(RESULTS, d) for d in dirs])
