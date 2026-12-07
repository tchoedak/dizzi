# Dizzi

A coding agent for the terminal, built like a mind rather than a context window: it predicts before it acts, won't call a change done without evidence, remembers by place, and keeps its promises across sessions.

One binary, `dizzi`: the agent, and its daemon dizzid (`dizzi daemon`).

> **Status: early.** The agent works; the mechanisms are hypotheses still being measured. Start with [docs/inspiration.md](docs/inspiration.md).

![dizzi fixing a failing test in a terminal](docs/assets/dizzi-demo.gif)

## Features

| | Feature | What it does |
| --- | --- | --- |
| ✅ | **Any model** | Claude, OpenAI, Ollama, or any Chat Completions host |
| ✅ | **Switch mid-session** | `/model` and `/effort` change model and effort without losing the conversation |
| ✅ | **Predict, then observe** | Writes `predict:` before consequential commands and is told when it was wrong |
| ✅ | **Evidence gate** | A turn that edited code ends verified only if a check passed after the last edit |
| ✅ | **Second opinion** | Another model reviews each finished change in the background and speaks up only on a likely bug |
| ✅ | **Memory with a place** | Notes attach to files, globs and commands and surface when the agent touches them |
| ✅ | **Sleep** | Idle time turns past sessions into new memories |
| ✅ | **Intentions** | `later: ...` comes back next session, on a date, or when the agent reaches a place |
| ✅ | **Lean context** | Tool output is gated before it enters the conversation; long sessions nap into a fresh one |
| ✅ | **Sandboxed shell** | `bash` runs in macOS Seatbelt, writing only to the workspace and temp directories |
| ✅ | **Cost per turn** | Every turn ends with its tokens and cost |
| ✅ | **Refusal recovery** | A declined request is resent to Anthropic's fallback model instead of ending the task |
| ✅ | **Sessions** | `/new` starts a fresh one and `/resume` lists and takes up an old one in place; `dizzi run --resume` picks up the last one in the repo |
| ✅ | **Claude Code and Codex hooks** | The same mechanisms run inside other harnesses ([docs/hooks.md](docs/hooks.md)) |
| ✅ | **Ablation flags** | Every mechanism can be switched off and measured (`dizzi bench`, `dizzi eval`) |
| 🔜 | **Habits and learned caution** | Compiling repeated work into habits; slowing down where past turns went wrong |

## Benchmarks

**SWE-Atlas Codebase QnA: dizzi matches Claude Code's score on the same model with 41% of its tokens.**

![Claude Opus 5.5 on SWE-Atlas QnA: dizzi against published pairs](docs/assets/qna-compare-opus.svg)

dizzi also ran the same benchmark on GLM-5.3-Flash through Ollama Cloud, scoring above the best published pair for that model:

![GLM-5.3-Flash on SWE-Atlas QnA: dizzi against published pairs](docs/assets/qna-compare-glm.svg)

All 124 tasks, run on 2026-12-02 (Opus 5.5) and 2026-12-05/06 (GLM-5.3-Flash) through [Harbor](benchmarks/README.md) with code from this repo, graded by Scale's published judge. Opus 5.5's cost was $4.19 a task at list prices; GLM-5.3-Flash ran on the Ollama Cloud session quota. Input counts cached tokens on both sides. Claude Code's figures are Artificial Analysis's averages over 3 attempts per task, graded by their own judge; dizzi's are 1 attempt. Full tables and per-task data: [benchmarks/](benchmarks/README.md).

dizzi is set up to run all three benchmarks of the [Artificial Analysis Coding Agent Index v2.1](https://artificialanalysis.ai/methodology/coding-agents-benchmarking):

| Benchmark | Measures | dizzi |
| --- | --- | --- |
| Terminal-Bench 4.1 | Hard, hours-long terminal tasks, 66, graded by tests | Runs through Harbor; full run pending |
| SWE-Atlas Codebase QnA | Deep questions about real repositories, 124, graded by rubric | 66.9% Opus 5.5, 58.9% GLM-5.3-Flash, above |
| FrontierCode-AA 2.0 | Mergeable changes to open-source repositories, 132 | Private tasks: run only by Artificial Analysis |

How to run them, and how close each is to Artificial Analysis's grading: [benchmarks/](benchmarks/README.md).

## Install

macOS (Apple silicon, Intel) and Linux (x86_64, arm64, any distro). Windows: use WSL for now.

**Install script** - puts `dizzi` in `~/.local/bin`:

```sh
curl -LsSf https://github.com/tchoedak/dizzi/releases/latest/download/dizzi-installer.sh | sh
```

**Homebrew:**

```sh
brew install tchoedak/tap/dizzi
```

**npm** (Node 14.18 or later) - downloads the binary for your machine:

```sh
npm install -g dizzi     # or try it once: npx dizzi run
```

**From source** (Rust 1.80 or later):

```sh
cargo install --git https://github.com/tchoedak/dizzi --locked dizzi
```

Or download an archive for your platform from [the latest release](https://github.com/tchoedak/dizzi/releases/latest) and put `dizzi` on your `PATH`. The Linux binaries are static, so they run on Alpine and other musl distros too.

## Quick start

```sh
cd your-repo && dizzi run           # a REPL; `dizzi run -p "..."` for one prompt
```

The first run, with no model set up, walks you through one: pick Anthropic, OpenAI, Ollama or any OpenAI-compatible host, paste a key, and pick a model. Each key is checked by listing the provider's models (no tokens spent) before it is saved under `~/.dizzi/`. `/providers` in a session, or `dizzi providers`, brings the guide back to add, fix or remove one. `ANTHROPIC_API_KEY` still works and wins over a saved key.

dizzi starts its daemon, dizzid, the first time it needs it; `dizzi status` says what runs.

Other models: `--model openai:<model>`, `--model ollama:qwen3:4b`, or any host in `~/.dizzi/providers.toml`. Design and limits: [docs/agent-loop.md](docs/agent-loop.md).

## Docs

- [Inspiration](docs/inspiration.md): the ideas, numbered, with the science behind each and the metric that decides it.
- [Decisions](docs/decisions.md): language, process shape, storage, providers, phasing.
- Designs: [agent loop](docs/agent-loop.md), [feedback loop](docs/feedback-loop.md), [prediction loop](docs/prediction-loop.md), [memory](docs/memory.md), [review](docs/review.md), [intentions](docs/intentions.md), [bench](docs/bench.md).
- Architecture: [system](.vizeng/system.model.md) and [internals](.vizeng/internals.model.md) (editable with vizeng).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

[Apache-2.0](LICENSE)
