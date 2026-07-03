#!/usr/bin/env bash
# Claude Code SessionEnd hook: extract durable memories from the transcript
# into rem as provisional nodes. Requires jq, claude, and rem on PATH.
# Best-effort by design — a failed extraction must never break session exit.
set -uo pipefail

# Hooks may run from a minimal environment (e.g. app-launched sessions).
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"

input=$(cat)
transcript=$(jq -r '.transcript_path // empty' <<<"$input" 2>/dev/null)
session=$(jq -r '.session_id // empty' <<<"$input" 2>/dev/null)
project=$(jq -r '.cwd // empty' <<<"$input" 2>/dev/null)

[ -n "$transcript" ] && [ -f "$transcript" ] || exit 0

dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
prompt=$(cat "$dir/../prompts/extract.md")

# Last ~200KB keeps the extraction call cheap and recent-context-focused.
tail -c 200000 "$transcript" \
  | claude -p "$prompt" --output-format text 2>/dev/null \
  | rem ingest --session "$session" --project "$project" \
  || exit 0
