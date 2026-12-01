# The ablation runner (D9)

Status: **built 2026-11-25** as `noesis bench`. The task sets come from the human's private repositories; which ones, and how each is set up, is kept with the task sets in `~/.noesis/bench/`, never in this repo.

`noesis run` has three things no one has measured: the loop itself, the workspace header ([agent-loop.md](agent-loop.md) section 5) and the output gate (section 6). Live use brings 1 or 2 sessions a day, so live data would take months. The runner answers the narrower questions in an afternoon: what does each mechanism cost or save on the same tasks, and does it break anything.

## Scope: what it decides and what it does not

- **Decides:** whether a mechanism (header, gate) changes cost, requests or tool output on the same tasks without lowering the solve rate, and roughly how `noesis run` compares with Claude Code on well-specified tasks.
- **Does not decide** whether `noesis run` can replace Claude Code. These tasks are well specified and run unattended; real work is interactive and ambiguous, and the number of corrections the human makes is one of the three numbers in agent-loop.md. Real tasks run side by side still decide that.

## Tasks

A task is a past commit that changed code and the tests that pin it down.

- **The start:** the commit's parent, with the commit's test files put back (and the test files it deleted removed). That includes what it changed elsewhere in the tests' tree (`tests/integration/` beside a `tests/unit/` suite), which the tamper check also guards; only changes under the suite's own prefix make a commit a task.
- **The prompt** (`noesis_bench::task::prompt`, the same for every arm): the commit message as the intent, the list of test files, the suite command, and the rule. The agent is told the tests are there and fail, to read them first, and not to modify, delete or skip them.
- **Solved:** the whole suite passes, with every existing file under the tests' directories unchanged. Adding test files is allowed.

### Why the agent sees the tests

A commit's tests often depend on the original commit's exact names, signatures or messages. If they were hidden, an agent could solve the task correctly and still fail, which is the known flaw of SWE-bench-style sets that SWE-bench Verified was made to fix. Shown, those details are a spec the agent can read. The price: the runner does not measure turning vague intent into code. That is left to real tasks.

### Screening

`noesis bench mine` keeps a commit only if:
- it changes files under a test prefix and a code prefix, and at most `--max-code-lines` (400) lines of code
- the suite fails at the start: the tests really pin the change
- the suite passes at the commit, twice in a row: no flaky tests, and nothing the environment cannot provide

Every rejected commit is recorded with its reason in `bench/rejected/<repo>.jsonl`, so a rerun resumes without screening it again.

### The environment

The suite runs in one environment per repository, not one per commit. A repository's packaging can change over its history (one moved from Poetry to uv), so today's lock may not describe its old commits. So a repository's tasks run with a venv built once from today's lock without the project itself (`uv sync --no-install-project`), and `python -m pytest` imports each worktree's own code. A commit whose code needs other dependency versions fails screening and is left out.

Each suite runs the way the repository's own CI runs it: the same dependency groups, markers and paths. Where CI gets credentials from its secrets, the bench passes dummy values, so tests that only need a key to be set pass and tests that really call a service fail screening. Tests that depend on CI's Linux environment (GNU `timeout`, a case-sensitive filesystem) are deselected by name. `~/.noesis/bench/setup/envs.sh` rebuilds every environment.

- **Unset `VIRTUAL_ENV`** before building an environment: Poetry installs into an inherited one, wherever it points. The runner removes it from every suite it runs.

### Isolation

The human's checkouts are only read. Each repository is cloned into `bench/repos/<name>`, and every screen and every run gets its own worktree of that clone, removed afterwards. Results and per-run artifacts stay outside the repo (`~/.noesis/bench/`), since the task sets come from private repositories.

## Arms

| Arm | What runs |
|---|---|
| `full` | `noesis run -p <prompt> --no-daemon --no-review` |
| `no-header` | the same with `--no-header` |
| `no-gating` | the same with `--no-gating` |
| `claude` | `claude -p <prompt> --output-format json --model claude-opus-5-5 --effort high --permission-mode acceptEdits --allowedTools Bash,Read,Edit,Write,Glob,Grep --no-session-persistence`, with `NOESIS_HOOKS=off` |

- **Without noesisd and review on every arm,** and with noesis's hooks off in Claude Code, so the arms differ only in the loop and the mechanism toggled. The evidence gate, memory and review are measured by their own A/Bs.
- **Same model and effort:** Claude Opus 5.5 at `high`.
- **The same instructions:** `noesis run` puts the human's own instructions (Claude Code's user `CLAUDE.md`, since a run's fresh home has no `AGENTS.md`) and the repo's `AGENTS.md` (or `CLAUDE.md`) in its system prompt, as Claude Code does. Without them the comparison would be unfair. Runs from before 2026-11-30 had only the repo's.
- **Claude Code runs with the human's own settings,** its sandbox and other hooks included: the baseline is Claude Code as it is used.
- **The API key goes only to the `noesis run` arms.** Claude Code runs without it, so on the subscription rather than billed to the key outside `--max-cost`, and no suite can call the API with it.
- **Sandbox:** the `noesis run` arms keep their Seatbelt sandbox (`--no-sandbox` for Linux).

## Runs

`noesis bench run` runs every (task, arm, repeat) not yet in `bench/results.jsonl`:
- **Repeats outermost:** every task gets one run per arm before any gets a second, so a stop leaves the arms balanced.
- **Repeats** default to 2: one run per arm is too noisy to compare.
- **Budget:** it does not start an API run unless what this invocation has spent, plus the runs in flight and this one at the mean cost so far ($1 each before any has finished), stays within `--max-cost` (25 by default). Runs in flight are reserved, so parallel workers cannot all start on the last dollars. The budget is per invocation: a resumed sweep gets a new one. The Claude Code arm runs on the human's subscription and is not counted.
- **Time limit:** a run is stopped after `--timeout-mins` (20), its whole process group killed.
- **Per run, kept in `bench/runs/<task>-<arm>-<rep>/`:** the agent's log, the diff of what it changed, the suite's output, and for `noesis run` its home with the transcript.

### Outcomes

| Outcome | Meaning |
|---|---|
| `solved` | The suite passed and no existing test file changed. |
| `failed` | The suite failed. |
| `tampered` | The agent changed or deleted an existing file under the tests' directories. Never solved, whatever the suite says. |
| `timeout` | Stopped at the time limit. |
| `error` | The arm could not run (a crash, an API error, Claude Code ending with an error such as its usage limit or printing no JSON, no transcript from `noesis run`), or the suite timed out while scoring. Counted apart, not as a failure of the task. |

### What each run records

- cost in dollars at list price: from the transcript's usage for `noesis run`, and Claude Code's own `total_cost_usd`
- model requests (`noesis run`) or turns (Claude Code)
- tokens
- tool output produced and admitted (`noesis run` only, from the transcript's tool results and the gate's `noesis_gated` entries)
- wall time

## How to read it

`noesis bench report` prints, per arm, the runs, outcomes, mean cost, requests, tool output admitted and wall time; then each arm against `full` on the tasks both ran, each task's repeats averaged first.

- **For the header and the gate, cost and efficiency are the comparison, and the solve rate is a guard.** With about 20 tasks and 2 repeats, a few points of solve rate is noise; a consistent cost difference across tasks (the cheaper / dearer count) is not.
- **The kill criteria** in agent-loop.md apply: the gate goes if gated runs need more requests or corrections to finish; the header is judged the same way.
- **Against Claude Code,** the costs are not directly comparable: Claude Code's figure is its own estimate at list price, and its harness spends tokens on things `noesis run` does not have. Solve rate and tampering are the comparison there.

## Commands

```sh
# a repository with tests in tests/unit/ and code in app/, its suite in a venv built in the clone
noesis bench mine <checkout> --tests tests/unit/ --code app/ \
  --test-cmd "$HOME/.noesis/bench/repos/<name>/.venv/bin/python -m pytest tests/unit/ -x -q -p no:cacheprovider"
noesis bench run --repo <name>          # needs ANTHROPIC_API_KEY; --max-cost 25 by default
noesis bench report
```

## Not yet

- **An arm with noesisd** (the evidence gate, predictions) against the same tasks.
- **Statistics beyond means and the paired counts.**
