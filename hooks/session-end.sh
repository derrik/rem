#!/usr/bin/env bash
# Claude Code SessionEnd hook: extract durable memories from the transcript
# into rem as provisional nodes. Requires jq, claude, and rem on PATH.
# Best-effort by design — a failed extraction must never break session exit.
set -uo pipefail

# Recursion guard: the `claude -p` spawned below is itself a session, so it
# fires SessionStart/SessionEnd hooks of its own — without this, ending a
# session fork-bombs (each extractor spawns another extractor until the
# hook timeout kills the tree). The env var propagates to the nested claude
# and to the hooks it runs, which exit here immediately.
[ -n "${REM_HOOK_ACTIVE:-}" ] && exit 0
export REM_HOOK_ACTIVE=1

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
# haiku: extraction is the design's "cheap model" job — the user's default
# model would take minutes on a big transcript. --strict-mcp-config: load
# no MCP servers (including rem's own) inside the extractor.
tail -c 200000 "$transcript" \
  | claude -p "$prompt" --output-format text --model haiku --strict-mcp-config 2>/dev/null \
  | rem ingest --session "$session" --project "$project" \
  || exit 0
