#!/usr/bin/env bash
# Claude Code SessionStart hook: inject relevant memories as session context.
# Requires jq and rem on PATH. Best-effort: a failed recall must never break
# session start.
#
# --dry keeps automatic injection from self-reinforcing (no Hebbian bump, no
# activation update): only deliberate recalls through the MCP tools count as
# usage, otherwise every-session injection would entrench the same few nodes.
set -uo pipefail

# Don't inject memories into (or log usage from) the claude -p extractor
# that session-end.sh spawns — it sets this guard. See session-end.sh.
[ -n "${REM_HOOK_ACTIVE:-}" ] && exit 0

# Hooks may run from a minimal environment (e.g. app-launched sessions).
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"

input=$(cat)
project=$(jq -r '.cwd // empty' <<<"$input" 2>/dev/null)
name=$(basename "${project:-$PWD}")

out=$(rem recall "project $name: decisions, constraints, preferences" --k 5 --dry 2>/dev/null) || exit 0
[ -n "$out" ] || exit 0

printf 'Relevant memories from rem (use memory_recall / memory_why for more, memory_record to add):\n%s\n' "$out"
