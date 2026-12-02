#!/usr/bin/env bash
# Runs dizzi on a benchmark through Harbor.
#
#   benchmarks/run.sh tb  [harbor run flags...]   # Terminal-Bench 4.1
#   benchmarks/run.sh qna [harbor run flags...]   # SWE-Atlas Codebase QnA
#
# The model and effort come from MODEL (default anthropic/claude-opus-5-5)
# and EFFORT (default high), since a second -m would add a model rather
# than replace it. Defaults: 1 attempt, 4 at a time, results in
# benchmarks/results/ (ignored by git). Flags after the benchmark name go to
# `harbor run`, e.g. `-k 3 -i terminal-bench/cad-model -l 5`.
#
# Needs: Docker, Harbor (`uv tool install harbor`), and ANTHROPIC_API_KEY (or
# OPENAI_API_KEY for openai/ models). dizzi comes from the latest GitHub
# release, uploaded to each container; `--ak version=0.0.1` pins one, and
# `--ak binary_dir=target/linux` uses a local `benchmarks/build-linux.sh` build.
#
# The QnA verifier is an LLM judge reached through an OpenAI-compatible API.
# Unless QNA_JUDGE_API_KEY is set, it uses Scale's published judge, Claude
# Opus 4.5, through Anthropic's OpenAI-compatible endpoint with
# ANTHROPIC_API_KEY. Set QNA_JUDGE_API_KEY, QNA_JUDGE_BASE_URL and
# QNA_JUDGE_MODEL to grade with another judge.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
harbor="${HARBOR:-$(command -v harbor || echo "$HOME/.local/share/uv/tools/harbor/bin/harbor")}"
[ -x "$harbor" ] || { echo "Harbor not found: uv tool install harbor" >&2; exit 2; }

bench="${1:-}"; shift || true
case "$bench" in
  tb)
    dataset="terminal-bench/terminal-bench@4.1.0"
    extra=()
    ;;
  qna)
    dataset="scale-ai/swe-atlas-qna@latest"
    # The QnA images set ENTRYPOINT ["/bin/bash"]; see the file.
    extra=(--extra-docker-compose "$here/harbor/compose/no-entrypoint.yaml")
    if [ -n "${QNA_JUDGE_API_KEY:-}" ]; then
      : "${QNA_JUDGE_BASE_URL:?set QNA_JUDGE_BASE_URL with QNA_JUDGE_API_KEY}"
      : "${QNA_JUDGE_MODEL:?set QNA_JUDGE_MODEL with QNA_JUDGE_API_KEY}"
      judge_key="$QNA_JUDGE_API_KEY"
    else
      : "${ANTHROPIC_API_KEY:?the default QnA judge needs ANTHROPIC_API_KEY}"
      judge_key="$ANTHROPIC_API_KEY"
      QNA_JUDGE_BASE_URL="https://api.anthropic.com/v1/"
      QNA_JUDGE_MODEL="claude-opus-4-5-20251101"
    fi
    if [ -n "${OPENAI_API_KEY:-}" ] && [ "$judge_key" != "$OPENAI_API_KEY" ]; then
      # The task reads its judge from OPENAI_API_KEY, which an openai/
      # agent model also uses, so the two cannot differ.
      echo "OPENAI_API_KEY is set and differs from the QnA judge's key; unset it or use it as the judge" >&2
      exit 2
    fi
    export OPENAI_API_KEY="$judge_key" OPENAI_API_BASE="$QNA_JUDGE_BASE_URL" EVAL_MODEL="$QNA_JUDGE_MODEL"
    echo "QnA judge: $EVAL_MODEL at $OPENAI_API_BASE" >&2
    ;;
  *)
    echo "usage: benchmarks/run.sh tb|qna [harbor run flags...]" >&2
    exit 2
    ;;
esac

mkdir -p "$here/results"
export PYTHONPATH="$here/harbor${PYTHONPATH:+:$PYTHONPATH}"
exec "$harbor" run \
  -d "$dataset" \
  --agent-import-path dizzi_harbor:DizziAgent \
  -m "${MODEL:-anthropic/claude-opus-5-5}" --effort "${EFFORT:-high}" \
  -k 1 -n 4 \
  -o "$here/results" \
  ${extra[@]+"${extra[@]}"} \
  "$@"
