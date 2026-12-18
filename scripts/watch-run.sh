#!/bin/sh
# Follow the newest rustfall run log, one line per event that matters:
# the foreman's plan, each System 1 step and batch of lines (with gate
# verdicts and ms), chess moves with their timings, planner turns, and
# anything that timed out (with what the screen showed).
# Usage: scripts/watch-run.sh [run.jsonl]
set -eu
dir="$HOME/Library/Logs/rustfall/runs"
f="${1:-$dir/$(ls -t "$dir" | head -1)}"
echo "following $f"
tail -n +1 -F "$f" | jq --unbuffered -r '
  def ms: if .ms then " (\(.ms) ms)" else "" end;
  if .type == "s1" then
    if .what == "plan" then "\(.t)s PLAN\(ms): \(.steps)"
    elif .what == "step" then "\(.t)s STEP \(.index) \(if .ok then "ok" else "FAILED" end) by \(.by)\(ms): \(.step) \(.note // "")"
    elif .what == "lines" then "\(.t)s   lines\(ms) ok=\(.ok): \(.lines)"
    elif .what == "my_move" then "\(.t)s   MOVE \(.n): \(.move)\(ms) sync=\(.sync_ms) engine=\(.engine_ms) switch=\(.switch_ms) play=\(.play_ms)"
    elif .what == "their_move" then "\(.t)s   their move: \(.moves) (waited \(.ms) ms)"
    elif .what == "wait_timeout" then "\(.t)s   WAIT TIMEOUT after \(.waited_s)s, screen: \(.seen)"
    else "\(.t)s   \(.what)\(ms) \(del(.t, .type, .what, .ms) | tostring)" end
  elif .type == "turn_done" then "\(.t)s planner turn \(.turn): \(.text | gsub("\n"; " / "))"
  elif .type == "run_done" then "\(.t)s planner run \(.status): \(.summary)"
  elif .type == "task_start" then "\(.t)s TASK START"
  else empty end'
