#!/usr/bin/env bash
# Claude Code SessionEnd hook: extract durable memories from the transcript
# into rem as provisional nodes. Requires jq, claude, and rem on PATH.
# Best-effort by design — a failed extraction must never break session exit.
#
# The hook itself does no work: it validates its input, detaches a worker, and
# returns immediately. Claude Code waits on the hook, so anything slow here
# (a retried API call after a heavy session) is charged to the user's exit and
# eventually killed at the harness's hook timeout. Detaching is what actually
# makes the "must never break session exit" promise above true.
set -uo pipefail

# Hooks may run from a minimal environment (e.g. app-launched sessions).
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"

dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
self="$dir/$(basename "${BASH_SOURCE[0]}")"
log="$HOME/.rem/hook.log"

# Seconds the extraction may run before the worker kills it. Well under the
# harness timeout, but the harness no longer bounds us — this does.
CAP=${REM_EXTRACT_CAP:-120}

# ---------------------------------------------------------------------------
# Detached worker. Re-entered via `session-end.sh --worker` after the hook has
# already returned, so nothing below is on the exit path.
# ---------------------------------------------------------------------------
if [ "${1:-}" = "--worker" ]; then
  transcript=$2
  session=$3
  project=$4
  started=$(date +%s)

  prompt=$(cat "$dir/../prompts/extract.md" 2>/dev/null)
  [ -n "$prompt" ] || { echo "$(date -u +%FT%TZ)	worker	no extract prompt" >>"$log"; exit 0; }

  out=$(mktemp -t rem-extract)
  trap 'rm -f "$out"' EXIT

  # Job control puts the background job in its own process group, so the
  # watchdog can kill the whole tail|claude tree, not just the subshell.
  set -m

  # The extraction rules go in --system-prompt, not the user turn: as a user
  # message alongside 200KB of transcript they lose to Claude Code's own agent
  # prompt, and haiku answers the transcript instead of extracting from it.
  # --tools "" removes every built-in tool, so it cannot turn agentic either.
  # Last ~200KB keeps the call cheap and recent-context-focused.
  (
    tail -c 200000 "$transcript" \
      | claude -p "Extract memories from the transcript above. Output only JSONL or NONE." \
          --system-prompt "$prompt" \
          --tools "" \
          --output-format text \
          --model haiku \
          --strict-mcp-config 2>/dev/null
  ) >"$out" &
  pid=$!

  ( sleep "$CAP"; kill -TERM -- -"$pid" 2>/dev/null ) &
  watchdog=$!

  wait "$pid"; rc=$?
  kill "$watchdog" 2>/dev/null

  # node does not always die on the watchdog's TERM (a failed telemetry flush
  # alone can hold it open for ~20s). We are detached, so we can afford to
  # wait out a graceful exit and then make sure nothing survived.
  if [ "$rc" -eq 143 ]; then
    sleep 10
    kill -KILL -- -"$pid" 2>/dev/null
  fi

  elapsed=$(( $(date +%s) - started ))
  if [ "$rc" -ne 0 ]; then
    echo "$(date -u +%FT%TZ)	worker	extract failed rc=$rc after ${elapsed}s (cap=${CAP}s)" >>"$log"
    exit 0
  fi

  # Keep only JSON object lines: the model still wraps output in ```json
  # fences often enough that rem would otherwise log them as parse errors.
  lines=$(grep '^[[:space:]]*{' "$out" | wc -l | tr -d ' ')
  if [ "$lines" -eq 0 ]; then
    echo "$(date -u +%FT%TZ)	worker	no memories in ${elapsed}s" >>"$log"
    exit 0
  fi

  grep '^[[:space:]]*{' "$out" \
    | rem ingest --session "$session" --project "$project" >>"$log" 2>&1
  echo "$(date -u +%FT%TZ)	worker	ingested $lines candidate(s) in ${elapsed}s" >>"$log"
  exit 0
fi

# ---------------------------------------------------------------------------
# Hook mode. Runs on the exit path — must stay fast and always exit 0.
# ---------------------------------------------------------------------------

# Recursion guard: the `claude -p` the worker spawns is itself a session, so it
# fires SessionStart/SessionEnd hooks of its own — without this, ending a
# session fork-bombs (each extractor spawns another extractor). The env var
# propagates to the nested claude and to the hooks it runs, which exit here.
[ -n "${REM_HOOK_ACTIVE:-}" ] && exit 0

input=$(cat)
transcript=$(jq -r '.transcript_path // empty' <<<"$input" 2>/dev/null)
session=$(jq -r '.session_id // empty' <<<"$input" 2>/dev/null)
project=$(jq -r '.cwd // empty' <<<"$input" 2>/dev/null)

[ -n "$transcript" ] && [ -f "$transcript" ] || exit 0

mkdir -p "$(dirname "$log")"

# Detach the worker so it outlives the terminal, not just the session.
#
# Double-forking reparents it to launchd and nohup ignores SIGHUP, but that
# alone leaves it in the terminal's process group with the terminal's
# controlling tty — so `kill -- -<pgid>` on the shell takes it down mid-run.
# setsid(2) puts it in its own session and process group with no tty, which
# survives a SIGKILL aimed at the terminal's whole group. macOS ships no
# setsid(1); perl is always present and exposes it via POSIX.
if command -v setsid >/dev/null 2>&1; then
  detach() { setsid "$@"; }
elif command -v perl >/dev/null 2>&1; then
  detach() { perl -e 'use POSIX qw(setsid); setsid(); exec @ARGV or die' -- "$@"; }
else
  detach() { "$@"; }   # last resort: nohup + double fork only
fi

(
  # An ignored SIGHUP survives exec, so this does nohup's job for the
  # fallback path without needing nohup to invoke a shell function.
  trap '' HUP
  export REM_HOOK_ACTIVE=1
  detach "$self" --worker "$transcript" "$session" "$project" >/dev/null 2>&1 &
) &

exit 0
