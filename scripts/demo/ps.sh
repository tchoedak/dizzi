#!/bin/sh
# Records /ps in a real `dizzi run` session and renders it as
# docs/assets/dizzi-ps.gif.
#
#   scripts/demo/ps.sh                          # ollama:qwen3:4b
#   DEMO_MODEL=claude-sonnet-5-5 scripts/demo/ps.sh
#
# Session A (not recorded) asks its model to start a static file server in
# the background and stays open. Session B (recorded) opens /ps, kills the
# server with k, then ends session A with k and y. Both run with a
# throwaway HOME. Needs what demo.sh needs; runs outside a sandbox, since
# /ps reads every process with ps and kills with kill.
set -eu
here=$(cd "$(dirname "$0")" && pwd -P)
root=$(cd "$here/../.." && pwd -P)
model=${DEMO_MODEL:-ollama:qwen3:4b}
tmp=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/dizzi-ps-demo.XXXX")" && pwd -P)
venv=${TMPDIR:-/tmp}/dizzi-demo-venv
dizzi=$root/target/debug/dizzi

command -v rsvg-convert >/dev/null || { echo "rsvg-convert is needed (brew install librsvg)" >&2; exit 1; }
"$venv/bin/python" -c "import pyte, PIL" 2>/dev/null || { { [ -x "$venv/bin/python" ] || python3 -m venv "$venv"; } && "$venv/bin/python" -m pip install -q pyte pillow; }
(cd "$root" && cargo build -q -p dizzi)

for d in site api; do
  mkdir -p "$tmp/home/$d" && (cd "$tmp/home/$d" && git init -q)
done
printf '<h1>hello</h1>\n' > "$tmp/home/site/index.html"

cfg() { # name dir steps-json
  "$venv/bin/python" - "$dizzi" "$model" "$tmp" "$1" "$2" "$3" <<'PY'
import json, sys
dizzi, model, tmp, name, d, steps = sys.argv[1:]
json.dump({"argv": [dizzi, "run", "--no-daemon", "--no-review", "--model", model],
           "cols": 100, "rows": 24, "out": f"{tmp}/{name}.json",
           "env": {"HOME": f"{tmp}/home", "PWD": f"{tmp}/home/{d}"},
           "steps": json.loads(steps)}, open(f"{tmp}/{name}-cfg.json", "w"))
PY
}

cfg a site '[["expect", "\u203a"], ["wait", 1.0],
  ["type", "Run exactly this with bash and nothing else: python3 -m http.server 8765 >/dev/null 2>&1 &"],
  ["key", "\r"], ["expect", "newline"], ["wait", 600]]'
(cd "$tmp/home/site" && "$venv/bin/python" "$here/record.py" "$tmp/a-cfg.json") &
a=$!
# On any exit: the recorder, and everything a session's /ps record lists.
cleanup() {
  kill $a 2>/dev/null || true
  pkill -f "$tmp/a-cfg.json" 2>/dev/null || true
  for f in "$tmp"/home/.dizzi/live/*.json; do
    [ -e "$f" ] || continue
    python3 -c 'import json,sys; r=json.load(open(sys.argv[1])); [print("-%d" % j["pgid"]) for j in r["jobs"]]; print(r["pid"])' "$f" |
      while read -r t; do kill -- "$t" 2>/dev/null || true; done
  done
}
trap cleanup EXIT

# Until session A's record lists the server.
i=0
until HOME=$tmp/home "$dizzi" ps 2>/dev/null | grep -q "8765"; do
  i=$((i + 1)); [ $i -lt 240 ] || { echo "session A never started the server" >&2; exit 1; }
  sleep 0.5
done

cfg b api '[["expect", "\u203a"], ["wait", 1.2], ["type", "/ps"], ["wait", 0.6], ["key", "\r"],
  ["expect", "live sessions"], ["wait", 2.5],
  ["key", "\u001b[B"], ["wait", 0.9], ["key", "\u001b[B"], ["wait", 2.2],
  ["key", "k"], ["expect", "killed pid"], ["wait", 2.5],
  ["wait", 1.0], ["key", "k"], ["expect", "End session"], ["wait", 2.0],
  ["key", "y"], ["expect", "ended session"], ["wait", 3.0]]'
(cd "$tmp/home/api" && "$venv/bin/python" "$here/record.py" "$tmp/b-cfg.json")

mkdir -p "$tmp/out"
"$venv/bin/python" "$here/render.py" "$tmp/b.json" "$tmp/out" "dizzi · ~/api"
cp "$tmp/out/dizzi-demo.gif" "$root/docs/assets/dizzi-ps.gif"
echo "wrote docs/assets/dizzi-ps.gif (frames in $tmp/out)"
