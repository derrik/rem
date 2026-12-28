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
| 4 | MCP server (`memory_recall` / `memory_why` / `memory_record`), SessionStart injection | ✅ |
| 5 | `rem consolidate` (LLM-driven sleep replay) | ✅ |

## Install

```sh
cargo install --path .   # builds in release mode, installs to ~/.cargo/bin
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

# Sleep replay: an LLM reviews provisional and recent nodes, then rem
# validates and applies its proposals — promote/discard provisionals,
# merge repeated episodes into generalizations, flag contradictions —
# and compacts. Preview with --dry; default consolidator is `claude -p`.
rem consolidate --dry
rem consolidate
```

The consolidation LLM only *proposes*; every action is validated against the
graph before it becomes events, so hallucinated ids or overreaching merges
are rejected and reported, never applied. The prompt is
`prompts/consolidate.md`. `--llm CMD` swaps the model (any shell command
reading the prompt on stdin and writing action JSONL to stdout — a local
model, or `cat file` with `--force` to apply hand-written actions).

Each run covers a bounded batch and says whether anything is still waiting
for a first review. Once the LLM has seen everything, further runs skip it
until something new arrives; `--force` runs it anyway.

Store lives in `~/.rem` (override with `REM_DIR`). The `index/` subdirectory
is a disposable `sem` sidecar — delete it anytime; it regenerates from node
content. Set `REM_NO_SEM=1` to skip `sem` and use keyword entry only.

## Claude Code integration

Register the MCP server so Claude can recall, trace, and record memories
mid-session:

```sh
claude mcp add --scope user rem -- rem serve
```

This exposes three verb-shaped tools (no raw graph primitives):
`memory_recall(query, context?, k?)`, `memory_why(topic)`, and
`memory_record(type, content, relates_to?, project?)`. Multiple concurrent
sessions are safe: every server is just another appender to the event log
and re-reads the tail before serving.

Wire the hooks in `~/.claude/settings.json` so memory works without agent
diligence — extraction on session end, injection on session start (requires
`jq`, `claude`, and `rem` on PATH):

```json
{
  "hooks": {
    "SessionStart": [
      { "hooks": [{ "type": "command", "command": "/path/to/rem/hooks/session-start.sh" }] }
    ],
    "SessionEnd": [
      { "hooks": [{ "type": "command", "command": "/path/to/rem/hooks/session-end.sh" }] }
    ]
  }
}
```

SessionStart injection runs `rem recall --dry` deliberately: automatic
injection must not self-reinforce, so only recalls the agent chooses to make
count as usage.

Extracted nodes are born `provisional` and retrieve at damped weight until
promoted (`rem promote`, or `rem consolidate`). The extraction
prompt is `prompts/extract.md` — a versioned artifact; iterate on it like
code, because extraction quality bounds the whole system.

## Usage log

Every memory operation (`add`/`record`, `recall`, `why`, `ingest`,
`consolidate`) appends one tab-separated line to `~/.rem/usage.log`:

```
2026-07-03T18:02:11Z	recall	results=3 query=how do we test schema changes
```

It answers "is this actually getting used?" with `tail` and `grep`; delete
the file anytime. `recall-dry` entries are automatic SessionStart injections;
plain `recall` entries are deliberate lookups — the second kind is the one
that means the memory is earning its keep.

### Division of labor vs. CLAUDE.md

CLAUDE.md is the boot sector: universal invariants plus a pointer describing
rem and when to query it. rem holds everything episodic, historical,
cross-project, or conditional. Rule of thumb: nothing with a timestamp goes
in CLAUDE.md.

## License

MIT
