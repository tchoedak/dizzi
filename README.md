# Dizzi

A coding agent for the terminal, built like a mind rather than a context window: it predicts before it acts, won't call a change done without evidence, remembers by place, and keeps its promises across sessions.

It runs Claude, OpenAI and local models, and switches between them mid-conversation. The binaries are `dizzi` (the agent) and `dizzid` (its daemon).

> **Status: early.** The agent works; the mechanisms are hypotheses still being measured. Start with [docs/inspiration.md](docs/inspiration.md).

## See it work

![dizzi fixing a failing test in a terminal](docs/assets/dizzi-demo.gif)

A real session (2026-12-02) on a local model, `ollama:qwen3:4b`: dizzi reads the failing test and the code, fixes `stats.py`, runs the tests, and the turn ends `verified`, since a passing check came after the last edit. While it works, one live box shows each step; when it is done, the box becomes one line and the answer prints below it. The model's working time is sped up. Recorded with [scripts/demo/demo.sh](scripts/demo/demo.sh) inside another sandbox, where dizzi's own cannot nest, so it ran with `--no-sandbox`.

<details>
<summary>Switching models mid-session (text)</summary>

One real session (2026-12-02): a local model reads the code, Claude edits and runs it, and an OpenAI-API model answers from what the other two did. Each turn ends with its tokens and cost (startup lines trimmed).

```text
[-_-]ᶻ  dizzi 0.0.1 · ollama:qwen3:4b · effort not sent · sandbox on

› Read m.py and tell me the function names, in one line.
[thinking]
[tool: read_file]
  · read_file m.py
The function names in m.py are: add
[turn: in 6.0k (cache read 5.9k, written 0) out 1.2k · ~$0.00 | session ~$0.00]

› /model claude-sonnet-5-5
dizzi: now claude-sonnet-5-5 · effort high; the earlier turns go with it, without the other provider's reasoning

› /effort low
dizzi: now claude-sonnet-5-5 · effort low

› Add a function mul(a, b) to m.py, run python3 -c 'import m; print(m.mul(6,7))' and report the output in one line.
[tool: bash]
  · bash echo 'def mul(a,b): return a*b' >> m.py && python3 -c 'import m; print(m.mul(6,7))'
I added `mul(a, b)` to m.py. Running `m.mul(6,7)` printed 42.
[turn: in 309 (cache read 10.0k, written 10.1k) out 175 · ~$0.03 | session ~$0.03]

› /model openai:qwen3:4b
dizzi: now openai:qwen3:4b · effort low; the earlier turns go with it, without the other provider's reasoning

› What did the last command you ran print? One line.
[thinking]
42
[turn: in 502 (cache read 5.8k, written 0) out 154 · price unknown | session ~$0.03+?]
```

</details>

## Benchmarks

**SWE-Atlas Codebase QnA: dizzi matches Claude Code's score on the same model with 41% of its tokens.**

| Claude Opus 5.5, max effort | Score | Input tokens / task | Output tokens / task |
| --- | --- | --- | --- |
| **dizzi** | **66.9%** (83 of 124) | **6.06M** | **96k** |
| Claude Code ([Artificial Analysis](https://artificialanalysis.ai/agents/coding-agents)) | 65.9% | 14.84M | 215k |

All 124 tasks, run on 2026-12-02 through [Harbor](benchmarks/README.md) with the code released as 0.0.2 and graded by Scale's published judge; the 2 tasks that timed out were rerun once. dizzi's cost was $4.19 a task at list prices. Input counts cached tokens on both sides. Claude Code's figures are Artificial Analysis's averages over 3 attempts per task, graded by their own judge.

dizzi is set up to run all three benchmarks of the [Artificial Analysis Coding Agent Index v2.1](https://artificialanalysis.ai/methodology/coding-agents-benchmarking):

| Benchmark | Measures | dizzi |
| --- | --- | --- |
| Terminal-Bench 4.1 | Hard, hours-long terminal tasks, 66, graded by tests | Runs through Harbor; full run pending |
| SWE-Atlas Codebase QnA | Deep questions about real repositories, 124, graded by rubric | **66.9%**, Opus 5.5 max, above |
| FrontierCode-AA 2.0 | Mergeable changes to open-source repositories, 132 | Private tasks: run only by Artificial Analysis |

How to run them, and how close each is to Artificial Analysis's grading: [benchmarks/](benchmarks/README.md).

## Quick start

```sh
cargo install --git https://github.com/tchoedak/dizzi --locked dizzi-cli
export ANTHROPIC_API_KEY=...        # billed per token
cd your-repo && dizzi run           # a REPL; `dizzi run -p "..."` for one prompt
```

- **Models**: `--model claude-sonnet-5-5`, `--model openai:<model>` (key in `~/.dizzi/openai-key`), `--model ollama:qwen3:4b`, or any Chat Completions host in `~/.dizzi/providers.toml`. In the REPL, `/model` and `/effort` switch mid-session.
- **Tools**: read, write, edit, and `bash` in a macOS Seatbelt sandbox that writes only to the workspace and temporary directories.
- **Sessions** are transcripts in `~/.dizzi/sessions/`; `dizzi run --resume` picks up the last one in the repo.

Design and limits: [docs/agent-loop.md](docs/agent-loop.md).

## What makes it different

Most harnesses are one large context window plus a memory file read at the start. Dizzi moves that work into small systems around the model, the way a brain surrounds a tiny conscious workspace with ones that predict, filter, gate and consolidate:

- **Predict, then observe.** The agent writes `predict:` before consequential commands and is told when it was wrong. A turn that edited code cannot end until a check passes after the last edit, or it says the change is unverified.
- **A second opinion.** When a turn that changed code ends green, another model reviews the change in the background and wakes the session only if it finds a likely bug.
- **Memory with a place.** Notes attach to files, globs and commands, surface when the agent touches that place, and are re-checked first when they carry a verifier. Idle-time "sleep" turns past sessions into new memories.
- **Intentions.** `later: ...` is held by the harness and comes back in the next session, on a date, or when the agent reaches a place.
- **Lean context.** A fresh workspace header on every request, tool output gated before it enters the conversation, and a nap into a fresh conversation from a checkpoint when the context gets long.

Every mechanism sits behind an ablation flag and stays only if it measurably helps (`dizzi bench`, `dizzi eval`).

The same mechanisms run inside Claude Code and Codex through their hooks: [docs/hooks.md](docs/hooks.md).

## Docs

- [Inspiration](docs/inspiration.md): the ideas, numbered, with the science behind each and the metric that decides it.
- [Decisions](docs/decisions.md): language, process shape, storage, providers, phasing.
- Designs: [agent loop](docs/agent-loop.md), [feedback loop](docs/feedback-loop.md), [prediction loop](docs/prediction-loop.md), [memory](docs/memory.md), [review](docs/review.md), [intentions](docs/intentions.md), [bench](docs/bench.md).
- Architecture: [system](.vizeng/system.model.md) and [internals](.vizeng/internals.model.md) (editable with vizeng).

## Roadmap

Built: the feedback loop, the prediction loop and evidence gate, place-indexed memory with sleep, second-model review, intentions, and dizzi's own multi-provider agent. Next: habit compilation and learned caution. See [decisions D3](docs/decisions.md#d3-phasing-host-inside-existing-harnesses-first---proposed).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

[Apache-2.0](LICENSE)
