#!/bin/sh
# Records a real `dizzi run` session in a pseudo-terminal and renders it as
# docs/assets/dizzi-demo.gif, dizzi-turn.png (mid-turn) and dizzi-done.png.
#
#   scripts/demo/demo.sh                       # ollama:qwen3:4b
#   DEMO_MODEL=claude-sonnet-5-5 scripts/demo/demo.sh
#   DEMO_FLAGS=--no-sandbox scripts/demo/demo.sh   # inside a sandbox, where Seatbelt cannot nest
#
# The task: a two-line Python repo whose mean() divides by len - 1, and a
# failing test. dizzi runs with a throwaway HOME, so paths show as ~/ and
# the human's own instructions and keys stay out of it (ANTHROPIC_API_KEY
# still passes through). Needs python3 and rsvg-convert (librsvg); pyte and
# Pillow are installed into a venv under $TMPDIR.
set -eu
here=$(cd "$(dirname "$0")" && pwd -P)
root=$(cd "$here/../.." && pwd -P)
model=${DEMO_MODEL:-ollama:qwen3:4b}
flags=${DEMO_FLAGS:-}
tmp=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/dizzi-demo.XXXX")" && pwd -P)
venv=${TMPDIR:-/tmp}/dizzi-demo-venv

command -v rsvg-convert >/dev/null || { echo "rsvg-convert is needed (brew install librsvg)" >&2; exit 1; }
[ -x "$venv/bin/python" ] || { python3 -m venv "$venv" && "$venv/bin/pip" install -q pyte pillow; }
(cd "$root" && cargo build -q -p dizzi-cli)

mkdir -p "$tmp/home/stats-demo"
cd "$tmp/home/stats-demo"
git init -q
printf 'def mean(xs):\n    """The average of xs."""\n    return sum(xs) / (len(xs) - 1)\n' > stats.py
printf 'import unittest\n\nfrom stats import mean\n\n\nclass TestMean(unittest.TestCase):\n    def test_mean(self):\n        self.assertEqual(mean([2, 4, 6]), 4)\n\n\nif __name__ == "__main__":\n    unittest.main()\n' > test_stats.py
git add -A && git -c user.name=demo -c user.email=demo@example.com commit -qm "Add mean"

"$venv/bin/python" - "$root/target/debug/dizzi" "$model" "$flags" "$tmp" <<'PY'
import json, sys
dizzi, model, flags, tmp = sys.argv[1:]
argv = [dizzi, "run", "--no-daemon", "--no-review", "--model", model] + flags.split()
json.dump({"argv": argv, "cols": 100, "rows": 32, "out": f"{tmp}/session.json",
           "env": {"HOME": f"{tmp}/home"},
           "steps": [["expect", "\u203a"], ["wait", 1.2],
                     ["type", "Fix the failing test, run python3 -m unittest, and give the fix as `code`."],
                     ["wait", 0.6], ["key", "\r"],
                     ["expect", "steps? \u00b7 "], ["expect", "\u203a"], ["wait", 3.0]]},
          open(f"{tmp}/cfg.json", "w"))
PY
"$venv/bin/python" "$here/record.py" "$tmp/cfg.json"
"$venv/bin/python" "$here/render.py" "$tmp/session.json" "$root/docs/assets" "dizzi · ~/stats-demo"
echo "the session's transcript: $tmp/home/.dizzi/sessions/"
