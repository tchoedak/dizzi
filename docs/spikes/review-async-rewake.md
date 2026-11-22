# Spike: waking a session from a background Stop hook

Date: 2026-11-22. Claude Code 2.1.330, interactive session in tmux, Haiku, hooks from a `--settings` file, noesis's own hooks off.

## Question

Can a review that takes minutes run after a turn ends, without keeping the human waiting, and still reach the model when it finds something?

## Setup

A `Stop` hook with `"asyncRewake": true` and `"timeout": 120`. The script saved its input, slept 8 seconds, then on its first run printed one line to stderr and exited 2. Later runs exited 0.

## What happened

1. The prompt was answered and the turn ended at once ("done"). The prompt box was free while the hook slept.
2. About 8 seconds later the session showed "Stop hook feedback" and the model answered the stderr line. There was no human input.
3. The hook ran again at the end of the woken turn, exited 0, and the session stayed idle.

Hook inputs:

| Run | `prompt_id` | `stop_hook_active` | `last_assistant_message` |
|---|---|---|---|
| 1 | the human turn's | `false` | the turn's answer |
| 2 | a new one | `true` | the answer to the wake |

In the transcript, the wake is a `user` entry whose content starts with `<task-notification>`, with `origin.kind = "task-notification"`.

## Conclusions

- The review runs in the background, and exit 2 with the findings on stderr delivers them. The human never waits.
- A woken turn gets a new `prompt_id` and `stop_hook_active: true`, so noesis has to link it to the review that woke it itself. Item 1's turn key cannot do that.
- `noesis_episodes::prompts` already skips entries starting with `<`, so a wake is never counted as a human prompt.

## Not verified

- What happens when the human sends a prompt while the hook is still running. Per the docs, the wake is delivered on the next turn.
- What happens when the hook times out. Per the docs, the output is discarded and nothing wakes.
- Codex. It has no `asyncRewake`.
