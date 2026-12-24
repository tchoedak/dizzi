# Dizzi

A coding agent for the terminal, built like a mind rather than a context window: it predicts before it acts, won't call a change done without evidence, remembers by place, and keeps its promises across sessions. The ideas behind it: [docs/inspiration.md](docs/inspiration.md).

One binary, `dizzi`: the agent, and its daemon dizzid (`dizzi daemon`).

![dizzi fixing a failing test in a terminal](docs/assets/dizzi-demo.gif)

## Features

| | Feature | What it does |
| --- | --- | --- |
| ✅ | **Any model** | Claude, OpenAI (API key or ChatGPT plan), Ollama, or any Chat Completions host |
| ✅ | **Switch mid-session** | `/model` and `/effort` change model and effort without losing the conversation |
| ✅ | **Failover** | When usage runs out, the session goes on with the fallbacks you set with `/failover`, never onto a bill or into the reviewer's family you did not allow ([docs/failover.md](docs/failover.md)) |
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
| ✅ | **Live sessions and processes** | `/ps` (or `dizzi ps`) lists every running dizzi session and the servers and scripts its commands left running, with ports; `k` kills one, or ends a whole session |
| ✅ | **Claude Code and Codex hooks** | The same mechanisms run inside other harnesses ([docs/hooks.md](docs/hooks.md)) |
| ✅ | **Ablation flags** | Every mechanism can be switched off and measured (`dizzi bench`, `dizzi eval`) |
| 🔜 | **Habits and learned caution** | Compiling repeated work into habits; slowing down where past turns went wrong |

### What is still running, and who started it

`/ps` shows every live dizzi session with the processes its commands started, the ports they listen on, and the command that started them. `k` on a process stops its whole process group; `k` on another session asks once, then stops everything it started and ends it.

![/ps listing two dizzi sessions, killing a background server, then ending the other session](docs/assets/dizzi-ps.gif)

## Benchmarks

**SWE-Atlas Codebase QnA: dizzi matches Claude Code's score on the same model with 41% of its tokens.**

![Claude Opus 5.5 on SWE-Atlas QnA: dizzi against published pairs](docs/assets/qna-compare-opus.svg)

dizzi also ran the same benchmark on GLM-5.3-Flash through Ollama Cloud, scoring above the best published pair for that model:

![GLM-5.3-Flash on SWE-Atlas QnA: dizzi against published pairs](docs/assets/qna-compare-glm.svg)

All charts cover all 124 tasks of [Scale's SWE-Atlas Codebase QnA](benchmarks/README.md), graded by Scale's published judge - dizzi outscored the published Claude Code pairs for both models. Full tables and per-task data: [benchmarks/](benchmarks/README.md).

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

**Upgrading:** `brew update && brew upgrade dizzi` (Homebrew checks the tap for new versions only about once a day on its own), `npm install -g dizzi@latest`, or rerun the install script. The next dizzi command or hook replaces a running daemon from an older release.

## Quick start

```sh
cd your-repo && dizzi run           # a REPL; `dizzi run -p "..."` for one prompt
```

The first run, with no model set up, walks you through one: pick Anthropic, OpenAI, your ChatGPT plan, Ollama or any OpenAI-compatible host, paste a key (or sign in with ChatGPT), and pick a model. Each key is checked by listing the provider's models (no tokens spent) before it is saved under `~/.dizzi/`. `/providers` in a session, or `dizzi providers`, brings the guide back to add, fix or remove one. `ANTHROPIC_API_KEY` still works and wins over a saved key.

dizzi starts its daemon, dizzid, the first time it needs it; `dizzi status` says what runs.

### Providers

| Provider | `--model` | Pays with |
| --- | --- | --- |
| Anthropic | `<model>` or `anthropic:<model>` | API key, billed per token |
| OpenAI | `openai:<model>` | API key, billed per token |
| ChatGPT plan | `chatgpt:<model>` | Your ChatGPT subscription: sign in with ChatGPT from `dizzi providers` |
| Ollama | `ollama:<model>` | Free, on this machine. Cloud models (`:cloud`, `-cloud` tags) are billed per token by ollama.com, so they show "price unknown" until priced in `~/.dizzi/providers.toml` |
| Any Chat Completions host | `<name>:<model>` | That host's key, from `~/.dizzi/providers.toml` |

**Claude subscriptions (Pro, Max, Team, Enterprise) are not supported in `dizzi run`.** Anthropic's terms do not allow third-party tools to use Claude.ai sign-in: subscription OAuth is "intended exclusively for ... ordinary use of Claude Code and other native Anthropic applications", and developers "may not collect, store, or intermediate Claude.ai credentials or session tokens" ([Claude Code legal and compliance](https://code.claude.com/docs/en/legal-and-compliance)). To use dizzi with a Claude subscription, run Claude Code with dizzi's hooks ([docs/hooks.md](docs/hooks.md)): memory, predictions, the evidence gate, review and intentions all work there. Why, and how the ChatGPT plan works: [docs/subscriptions.md](docs/subscriptions.md).

Design and limits: [docs/agent-loop.md](docs/agent-loop.md).

## Docs

- [Inspiration](docs/inspiration.md): the ideas, numbered, with the science behind each and the metric that decides it.
- [Decisions](docs/decisions.md): language, process shape, storage, providers, phasing.
- Designs: [agent loop](docs/agent-loop.md), [feedback loop](docs/feedback-loop.md), [prediction loop](docs/prediction-loop.md), [memory](docs/memory.md), [review](docs/review.md), [intentions](docs/intentions.md), [bench](docs/bench.md).
- Architecture: [system](.vizeng/system.model.md) and [internals](.vizeng/internals.model.md) (editable with vizeng).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

[Apache-2.0](LICENSE)
