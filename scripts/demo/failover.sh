#!/bin/sh
# Records a real `dizzi run` session that fails over (docs/failover.md) and
# renders it as failover-demo.gif, failover-turn.png (mid-turn) and
# failover-done.png in the given directory (default docs/assets), plus
# failover-demo.mp4 when ffmpeg is on PATH.
#
#   scripts/demo/failover.sh [outdir]          # falls back to ollama:qwen3:4b
#   DEMO_FALLBACK=claude-sonnet-5-5 scripts/demo/failover.sh
#   DEMO_FLAGS=--no-sandbox scripts/demo/failover.sh   # inside a sandbox, where Seatbelt cannot nest
#
# The session starts on `primary:model-a`, a local host whose usage is spent
# (spent_host.py). The human sets up a fallback with /failover, then asks for
# the README demo's task (a two-line Python repo whose mean() divides by
# len - 1, and a failing test); the first request runs out and the fallback
# does the work. dizzi runs with a throwaway HOME, as in demo.sh, so the
# human's keys, instructions and fallbacks stay out of it
# (ANTHROPIC_API_KEY still passes through).
set -eu
here=$(cd "$(dirname "$0")" && pwd -P)
root=$(cd "$here/../.." && pwd -P)
fallback=${DEMO_FALLBACK:-ollama:qwen3:4b}
flags=${DEMO_FLAGS:-}
out=${1:-$root/docs/assets}
tmp=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/dizzi-failover.XXXX")" && pwd -P)
venv=${TMPDIR:-/tmp}/dizzi-demo-venv

command -v rsvg-convert >/dev/null || { echo "rsvg-convert is needed (brew install librsvg)" >&2; exit 1; }
[ -x "$venv/bin/python" ] || { python3 -m venv "$venv" && "$venv/bin/pip" install -q pyte pillow; }
(cd "$root" && cargo build -q -p dizzi)

python3 "$here/spent_host.py" > "$tmp/port" &
host=$!
trap 'kill $host 2>/dev/null' EXIT
while [ ! -s "$tmp/port" ]; do sleep 0.1; done

mkdir -p "$tmp/home/.dizzi" "$tmp/home/stats-demo"
printf '[primary]\nbase_url = "http://127.0.0.1:%s/v1"\n' "$(cat "$tmp/port")" > "$tmp/home/.dizzi/providers.toml"
cd "$tmp/home/stats-demo"
git init -q
printf 'def mean(xs):\n    """The average of xs."""\n    return sum(xs) / (len(xs) - 1)\n' > stats.py
printf 'import unittest\n\nfrom stats import mean\n\n\nclass TestMean(unittest.TestCase):\n    def test_mean(self):\n        self.assertEqual(mean([2, 4, 6]), 4)\n\n\nif __name__ == "__main__":\n    unittest.main()\n' > test_stats.py
git add -A && git -c user.name=demo -c user.email=demo@example.com commit -qm "Add mean"

"$venv/bin/python" - "$root/target/debug/dizzi" "$fallback" "$flags" "$tmp" <<'PY'
import json, sys
dizzi, fallback, flags, tmp = sys.argv[1:]
argv = [dizzi, "run", "--no-daemon", "--no-review", "--no-mcp", "--model", "primary:model-a"] + flags.split()
# A command's answer arrives within the keypress's own read, before an
# `expect` would start looking, so commands are paced by time; the turn
# ends when the prompt's status row is back.
command = lambda text: [["type", text], ["wait", 0.5], ["key", "\r"], ["wait", 2.0]]
json.dump({"argv": argv, "cols": 100, "rows": 34, "out": f"{tmp}/session.json",
           "env": {"HOME": f"{tmp}/home"},
           "steps": [["expect", "\u203a"], ["wait", 1.2]]
                    + command("/failover")
                    + command(f"/failover add {fallback}")
                    + [["type", "Fix the failing test, run python3 -m unittest, and give the fix as `code`."],
                       ["wait", 0.6], ["key", "\r"], ["expect", "newline"], ["wait", 2.0]]
                    + command("/failover") + [["wait", 2.0]]},
          open(f"{tmp}/cfg.json", "w"))
PY
"$venv/bin/python" "$here/record.py" "$tmp/cfg.json"
mkdir -p "$tmp/frames" "$out"
"$venv/bin/python" "$here/render.py" "$tmp/session.json" "$tmp/frames" "dizzi · ~/stats-demo"
cp "$tmp/frames/dizzi-demo.gif" "$out/failover-demo.gif"
cp "$tmp/frames/dizzi-turn.png" "$out/failover-turn.png"
cp "$tmp/frames/dizzi-done.png" "$out/failover-done.png"
if command -v ffmpeg >/dev/null; then
    ffmpeg -loglevel error -y -i "$out/failover-demo.gif" -movflags faststart -pix_fmt yuv420p \
        -vf "scale=trunc(iw/2)*2:trunc(ih/2)*2" "$out/failover-demo.mp4"
fi
echo "rendered into $out; the session's transcript: $tmp/home/.dizzi/sessions/"
