# Benchmarks

dizzi is measured on the three benchmarks of the [Artificial Analysis Coding Agent Index v2.1](https://artificialanalysis.ai/methodology/coding-agents-benchmarking), whose score is their equal-weight average:

| Benchmark | What it asks | Tasks | Graded by | Can we run it |
| --- | --- | --- | --- | --- |
| [Terminal-Bench 4.1](https://www.tbench.ai) | Hard, hours-long jobs in a terminal (build, debug, science, CAD) | 66 | Test suites, pass/fail | Yes: Harbor, `terminal-bench/terminal-bench@4.1.0` |
| [SWE-Atlas Codebase QnA](https://huggingface.co/datasets/ScaleAI/SWE-Atlas-QnA) | Deep questions about real repositories, answered without changing them | 124 | LLM judge against a rubric; every item must pass | Yes: Harbor, `scale-ai/swe-atlas-qna` |
| FrontierCode-AA 2.0 | Changes to real open-source repositories a maintainer would merge | 132 | Rubric and integrity checks | No: the tasks are private; only Artificial Analysis runs it |

No scores are published here yet. A score goes in this table only from a full run, with its model, effort, attempts and cost.

## Setup

1. Docker, and Harbor: `uv tool install harbor`.
2. Nothing to build: the adapter downloads the static Linux `dizzi` from the latest [GitHub release](https://github.com/tchoedak/dizzi/releases) (`--ak version=0.0.1` pins one), checks its sha256, and uploads it to each container. To test changes not yet released, build one with `benchmarks/build-linux.sh amd64` (the task images are amd64; `arm64` builds too) and pass `--ak binary_dir=target/linux`.
3. `ANTHROPIC_API_KEY` in the environment (or `OPENAI_API_KEY` for `openai/` models).

## Run

```sh
benchmarks/run.sh tb  -l 1                                   # one Terminal-Bench 4.1 task
benchmarks/run.sh qna -i scale-ai/task-6905333b74f22949d97ba9cc
MODEL=anthropic/claude-sonnet-5-5 EFFORT=medium benchmarks/run.sh qna -k 3   # the full set, 3 attempts
```

Defaults are `anthropic/claude-opus-5-5` at `high` effort, 1 attempt, 4 at a time. Anything after the benchmark name goes to `harbor run` (`-i` a task, `-l` a count, `-k` attempts, `-n` concurrency, `--agent-timeout-multiplier`). Results land in `benchmarks/results/` (ignored by git); `harbor view benchmarks/results` browses them.

## How dizzi runs in Harbor

`benchmarks/harbor/dizzi_harbor` is a Harbor installed agent (`--agent-import-path dizzi_harbor:DizziAgent`):

- **Install** uploads the release binary for the container's `uname -m`, downloaded once per job on the host and checked against the release's sha256, so a container needs no curl, package manager or internet; or a local build with `--ak binary_dir`. (Installing curl inside containers failed on SWE-Atlas images whose Debian package index is out of date.) Releases are built by dist (`.github/workflows/release.yml`) on a `v*` tag; the adapter takes `dizzi` from the release's static musl archive, or the bare `dizzi-linux-<arch>` binary of releases before dist (0.0.1, 0.0.2). `build-linux.sh` makes the same static musl binary locally.
- **Run** is one `dizzi run -p "<instruction>" --no-daemon --no-sandbox --no-review --model <provider:model> --effort <effort>`. The container is the sandbox (dizzi's own is macOS Seatbelt), and there is no dizzid in it. Harbor's `provider/model` becomes dizzi's `provider:model`.
- **Logs**: dizzi's output is `agent/dizzi.txt` and its transcript `agent/sessions/`. Harbor gets the token counts from the transcript and the cost from dizzi's own estimate (none when part of the session is unpriced).
- **Keys** come from the host. An OpenAI key is written to the container's dizzi home with mode 600, outside the logs, and never to the results.

## Grading, and how close it is to Artificial Analysis

- **Terminal-Bench 4.1**: the same 66 tasks and verifiers Artificial Analysis uses, with each task's own time limits. It reports pass@1 over 3 attempts (`-k 3`) and also runs a reward-hacking judge, which this setup does not.
- **SWE-Atlas QnA**: Harbor's dataset is Scale's, graded the way Scale publishes it, by Claude Opus 4.5. `run.sh` reaches it through Anthropic's OpenAI-compatible endpoint with your Anthropic key. Artificial Analysis rewords 127 of the 1,306 rubric items and judges with GPT-6 Luna (xhigh) taking 5 votes per item ([its version of the dataset](https://huggingface.co/datasets/ArtificialAnalysis/SWE-Atlas-QnA-AA)), so a score from here is SWE-Atlas QnA, not SWE-Atlas-QnA-AA. To grade with another judge, set `QNA_JUDGE_API_KEY`, `QNA_JUDGE_BASE_URL` and `QNA_JUDGE_MODEL`. The QnA images set `ENTRYPOINT ["/bin/bash"]`, which breaks Harbor's keep-alive command; `harbor/compose/no-entrypoint.yaml` clears it.
- **FrontierCode-AA 2.0** can only be run by Artificial Analysis. A request goes through [their contact page](https://artificialanalysis.ai/contact), best sent with the other two runs in hand.

## Known limits

- dizzi stops a turn after 200 model requests (`MAX_STEPS`). Long Terminal-Bench tasks may reach it; FrontierCode-AA allows 500 turns.
- With Anthropic models, dizzi offers its web tools by default, so the agent can search the web. Artificial Analysis gives agents internet access but scores an attempt that looked up the upstream solution as 0.
- Task images are amd64. On Apple silicon they run under emulation, which is slow for long Terminal-Bench tasks: a full run belongs on an x86 host or one of Harbor's cloud environments (`--env`).

## SWE-Atlas QnA, full run (2026-12-02)

Claude Opus 5.5 at max effort, all 124 tasks, graded by Scale's published judge (Claude Opus 4.5), built from the code released as 0.0.2: `EFFORT=max benchmarks/run.sh qna --override-cpus 8`. The run took 11h 43m with 4 tasks at a time.

| | dizzi | Claude Code ([Artificial Analysis](https://artificialanalysis.ai/agents/coding-agents)) |
| --- | --- | --- |
| Score | **66.9%** (83 of 124) | 65.9% |
| Input tokens / task, cached included | **6.06M** | 14.84M |
| Output tokens / task | **96k** | 215k |
| Agent cost / task, list prices | $4.19 (median $3.85, max $13.53) | |

Claude Code's figures average 3 attempts per task, graded by Artificial Analysis's judge (see above).

| Category | Passed | | Language | Passed |
| --- | --- | --- | --- | --- |
| Architecture | 30 / 44 | | TypeScript | 24 / 31 |
| Root cause | 26 / 37 | | Python | 23 / 29 |
| Onboarding | 18 / 28 | | Go | 23 / 38 |
| Security | 6 / 11 | | C | 13 / 26 |
| API | 3 / 4 | | | |

- **Refusals**: Opus 5.5 declined parts of 10 tasks as cyber-related. dizzi resent each on Claude Opus 4.8 with Anthropic's fallback credit (63 times in all); none was left unanswered.
- **Timeouts**: 2 tasks (paperless-ngx and kitty) hit the 3-hour limit with no output, a stall the run's logs could not explain. Both were rerun once on 2026-12-03, finishing in about 30 minutes each: paperless-ngx passed and kitty failed. The score and averages use the reruns for those two.
- **CPUs**: some QnA tasks ask for more CPUs than Docker Desktop has; `--override-cpus 8` caps them.

## Smoke runs (2026-12-02)

These check that the setup works; they are not scores. Claude Sonnet 5.5, medium effort, on this machine. Cost is the agent's; the QnA judge's calls are extra:

| Task | Result | Tokens in / out | Cost |
| --- | --- | --- | --- |
| Terminal-Bench 4.1 `html-js-filter` | 0: the filter missed an `iframe srcdoc` payload; the 12 clean files were kept intact | 26.4k / 2.5k | $0.05 |
| QnA, scapy (Python) | 1: 5 of 5 rubric items | 79.0k / 4.0k | $0.09 |
| QnA, wp-calypso (TypeScript) | 1: 9 of 9 rubric items | 94.2k / 2.8k | $0.09 |

Harbor's `oracle` agent scored 1 on `html-js-filter`, so that task's environment and verifier work here.

## SWE-Atlas QnA, full run (2026-12-05/06)

GLM-5.3-Flash through Ollama Cloud at max effort, all 124 tasks, graded by Scale's published judge (Claude Opus 4.5), one attempt per task. The Linux dizzi came from a local build (`benchmarks/build-linux.sh`) of the Ollama work; the adapter points a container's dizzi home at the host's Ollama daemon, `MODEL=ollama/glm-5.3-flash:cloud`. Six tasks were graded twice across the batches; where two grades differ, the later batch's grade stands, as the Opus run's documented reruns do.

| | dizzi + GLM-5.3-Flash | dizzi + Opus 5.5 (above) |
| --- | --- | --- |
| Score | **58.9%** (73 of 124) | 66.9% (83 of 124) |
| Input tokens / task, cache reads counted in | 10.40M (median 7.20M, max 38.46M) | 6.06M |
| Output tokens / task | 55.0k | 96k |
| Cost / task | on the Ollama Cloud session quota, not per task | $4.19 |

Cache reads are why the input figure is large: every request re-reads the repository context that is already cached (about half of the 10.40M mean), and Ollama bills cache reads at a tenth of the input price. Token totals come from `benchmarks/summarize_qna_run.py` over the kept trials, which prints these numbers and is the table's source; the Ollama side was paid with the human's cloud session quota rather than measured per task, so no dollars per task on it.

The run needed four batches: Ollama Cloud's session quota ran out partway through two stretches (43 tasks' worth of work the first time), and Harbor kept the graded transcripts of everything that ran. A rerun batch graded the tasks a quota kill had left without a grade. Two non-quota artifacts: one trial was OOM-killed in the container and rerun with `--override-memory-mb 12288` (it failed on merit the second time), and one task failed on `UnknownApiError` in the first batch only.

The score and token totals also land in committed CSVs, `benchmarks/data/tasks.csv` (one row per task: reward, tokens, requests, tool calls, wall time - the chartable dimensions, no transcripts) and `benchmarks/data/runs.csv` (one row per batch). Rebuild them with `benchmarks/build_data_tables.py` after any run.

Against Artificial Analysis's published pairs on their version of the benchmark (3 attempts, their reworded rubric items and GPT-6 Luna judge - near, not identical, to this setup):

| Pair | SWE-Atlas QnA | Input tokens/task | Output tokens/task |
| --- | --- | --- | --- |
| dizzi + GLM-5.3-Flash | **58.9%** | 10.40M | 55.0k |
| Claude Code + GLM-5.3-Flash | 55.6% | 8.33M | 61k |
| Codex + GLM-5.3-Flash | 46.5% | 6.22M | 26k |
| Grok Build + GLM-5.3-Flash | 56.5% | 5.50M | 50k |
| Kimi Code CLI + GLM-5.3-Flash | 55.9% | 7.60M | 59k |
| Codex + GPT-6.1 Sol | 59.9% | 3.17M | 36k |
| Claude Code + Claude Opus 5.5 | 65.9% | 14.84M | 215k |
| dizzi + Claude Opus 5.5 | **66.9%** | 6.06M | 96k |

![GLM-5.3-Flash on SWE-Atlas QnA: dizzi against published pairs](assets/qna-compare-glm.svg)

![Claude Opus 5.5 on SWE-Atlas QnA: dizzi against published pairs](assets/qna-compare-opus.svg)

Read across them: dizzi's GLM run sits ~3 points and ~2.5M input tokens above the best published pair for the same model; the Opus comparison is the interesting one - dizzi scores higher than AA's Opus pair at under half the input tokens per task, on a different judge and attempt count, so the honest claim is the direction, not the margin. The charts are `benchmarks/chart_qna_compare.py`'s output; AA's page is the source of the published numbers in them.
