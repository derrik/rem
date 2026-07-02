# rem — agent memory graph

A local-first, brain-inspired memory system for Claude Code. Companion to
`sem` (semantic search over markdown): where `sem` finds things, `rem`
remembers *why*.

`rem` is a knowledge graph of decisions, constraints, and preferences with
memory dynamics — activation decay, Hebbian strengthening, spreading-activation
retrieval, and offline consolidation. Memory, not an archive: forgetting is a
feature. See [DESIGN.md](DESIGN.md) for the full design.

## Status

| Milestone | | |
|---|---|---|
| 1 | Core graph, JSONL event log, snapshot, CLI (`add`/`show`/`grep`/`recent`) | ✅ |
| 2 | SessionEnd extraction hook (`rem ingest` + `hooks/session-end.sh` + `prompts/extract.md`) | ✅ |
| 3 | Decay-on-read + spreading-activation retrieval (`rem recall`) | ✅ |
| 4 | MCP server (`memory_recall` / `memory_why` / `memory_record`), SessionStart injection | — |
| 5 | `rem consolidate` (LLM-driven sleep replay) | — |

## Install

```sh
cargo build --release
cp target/release/rem ~/.cargo/bin/   # or anywhere on PATH
```

## Quick tour

```sh
# Record memories. English prose is canonical; say why.
rem add constraint "prod has no staging DB; all migration tests run against a local copy" --id no-staging-db
rem add decision "migrations are tested with a nightly prod snapshot restore" \
    --edge motivated_by:no-staging-db

# Retrieve by meaning (sem front door, keyword fallback), then spread along edges.
rem recall "how do we test schema changes"

# Causal chains: why does this decision exist, what did it replace?
rem why migrations-are-tested-with-a-nightly-prod

# Audit what automated extraction wrote; promote what's right.
rem recent
rem promote <id>

# Debug the whole store with standard tools — it's just JSONL + JSON.
rem grep migration
less ~/.rem/events.jsonl

# Compact the event log into a snapshot (safe with concurrent writers).
rem compact
```

Store lives in `~/.rem` (override with `REM_DIR`). The `index/` subdirectory
is a disposable `sem` sidecar — delete it anytime; it regenerates from node
content. Set `REM_NO_SEM=1` to skip `sem` and use keyword entry only.

## Claude Code integration

Wire the extraction hook in `~/.claude/settings.json` so memories accumulate
automatically while context is hot (requires `jq`, `claude`, and `rem` on
PATH):

```json
{
  "hooks": {
    "SessionEnd": [
      { "hooks": [{ "type": "command", "command": "/path/to/rem/hooks/session-end.sh" }] }
    ]
  }
}
```

Extracted nodes are born `provisional` and retrieve at damped weight until
promoted (`rem promote`, or consolidation once it exists). The extraction
prompt is `prompts/extract.md` — a versioned artifact; iterate on it like
code, because extraction quality bounds the whole system.

### Division of labor vs. CLAUDE.md

CLAUDE.md is the boot sector: universal invariants plus a pointer describing
rem and when to query it. rem holds everything episodic, historical,
cross-project, or conditional. Rule of thumb: nothing with a timestamp goes
in CLAUDE.md.
