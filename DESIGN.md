# rem — agent memory graph

A local-first, brain-inspired memory system for Claude Code. Rust CLI + MCP server. Companion to `sem` (semantic search over markdown). Where `sem` finds things, `rem` remembers *why*.

## Core concept

LLMs know everything general; RAG covers what's missing (recent, personal, internal). Flat memory files (CLAUDE.md) fail at cross-project knowledge, causal chains ("why"), time/supersession, and selective retrieval. `rem` is a knowledge graph of decisions, constraints, and preferences with brain-inspired dynamics: activation decay, Hebbian strengthening, and offline consolidation. Memory, not an archive — forgetting is a feature.

## Design principles

- Zero/minimal dependencies. `std` HashMaps + serde. No petgraph, no database.
- English is canonical. Node content is 1–2 sentences of prose. Embeddings are a disposable derived index (delegate to `sem`), regenerable from the English. Never stored as truth.
- Human-debuggable: the whole store must be readable with `less` and `grep`.
- Single compactor, many appenders. CLI commands, hooks, and MCP server instances all append events directly (hooks are shell commands and cannot call MCP tools; Claude Code spawns one stdio MCP server per session, so multiple servers is the normal case). Only `rem consolidate` compacts, under a lock file.
- Extraction quality is the primary risk, not graph mechanics. The system's value is bounded by what the SessionEnd extractor writes; a garbage graph is worse than no graph because Hebbian strengthening entrenches it. Extracted nodes are auditable and provisional (see Memory dynamics); the extraction prompt is a versioned artifact in the repo, iterated on like code.

## Data model

**Node types (fixed ontology, v1):** `Decision`, `Constraint`, `Entity` (project/tool/file/person), `Preference`, `Failure`.

**Node fields:** stable meaningful ID, type, content (English prose), strength, stability (FSRS-style, see decay), `last_activated`, `created_at`, provenance (session/project), status (`provisional` | `active` | `superseded`). Nodes written by automated extraction are born `provisional` with damped retrieval weight; consolidation promotes, merges, or discards them. Explicit `memory_record` / `rem add` writes are born `active`.

**Edge types:** `motivated_by`, `supersedes`, `applies_to`, `contradicts`, `co_occurred` (Hebbian). Edges carry weight and timestamps.

**In-memory structure:**

```rust
struct Graph {
    nodes: HashMap<NodeId, Node>,
    edges: HashMap<EdgeId, Edge>,
    adjacency: HashMap<NodeId, Vec<EdgeId>>,
}
```

Edges are ID-addressed (rather than owned by adjacency lists) because the event log needs to reference them: `edge_strengthened` events must name a stable `EdgeId`.

## Persistence

Append-only JSONL event log + periodic snapshot. Events: `node_created`, `edge_created`, `edge_strengthened`, `node_superseded`, `node_contradicted`, etc. Startup = load latest snapshot, replay log tail. Consolidation compacts the log into a new snapshot.

Layout:

```
~/.rem/
  events.jsonl      # canonical episodic log
  snapshot.json     # canonical consolidated state
  lock              # advisory lock: shared for appenders, exclusive for compaction
  index/            # disposable vector sidecar (sem), rebuilt from node content
```

One-way dependency: `index/` can be deleted anytime and regenerated. Nothing outside `index/` contains vectors.

**Concurrency model:** all writers append single-line JSON events to `events.jsonl` opened with `O_APPEND`, one `write()` syscall per event — the syscall boundary is the invariant (a buffered writer that flushes one event across two writes can interleave with another process mid-line); keeping events well under 4KB is a secondary guard. Writers hold a *shared* advisory lock on `lock` while appending, so they never block each other. Each MCP server tracks its byte offset into `events.jsonl` and re-reads the tail before serving `memory_recall`, so cross-session writes are visible without a daemon.

Compaction rotates, never truncates: an appender could write between a compactor's read and a truncate, and those events must survive. `rem consolidate` takes the lock *exclusive* (quiescing appenders for the duration, which also closes the writer-holds-an-fd-across-rename race), renames `events.jsonl` to a timestamped rotated file, writes the folded state to `snapshot.json.tmp`, atomically renames over `snapshot.json`, then deletes the rotated file and releases. The snapshot records which rotated files it folded in, so a crash at any point recovers on next load: snapshot + any un-folded rotated logs + current log. After compaction both the snapshot and the log are new files. Readers keep the files they read open and compare them with the ones now in place; if either differs, they reload rather than misreading a stale offset. Keeping them open matters: some file systems give a deleted file's inode number to the next new file, but never while the old one is still open. A compactor always reloads under the lock, because what its graph lacks is lost once the old files are gone.

## Memory dynamics

**Decay (read path, no background jobs):** effective activation computed at query time — no timers, no scheduled decay pass. Two refinements over naive exponential decay:

- *Per-type half-lives.* A `Constraint` stays true whether or not it is retrieved; uniform decay would silently drop constraints exactly when they matter (when you haven't tripped over them recently). Baseline decay multipliers per node type: `Constraint` ≈ no decay (fades only via supersession), `Preference` and `Decision` slow, `Entity` medium, `Failure` fastest.
- *FSRS-style stability.* `strength` + `last_activated` alone cannot express the spacing effect. Borrow the stability parameter from FSRS (open reference implementation exists — adopt the model, don't reinvent): stability grows with the *interval* between retrievals, not just their count. A preference reconfirmed monthly over a year becomes far more durable than one asserted five times in a day.

Low-activation nodes drop out of default results but are never deleted — still reachable via explicit traversal or `rem grep`.

**Hebbian strengthening:** when nodes co-retrieve in a session, bump the edge between them (create `co_occurred` if absent). No success gate in v1 — Claude Code provides no clean success signal at SessionEnd, so co-retrieval alone is the proxy; revisit if it proves too noisy. To prevent rich-get-richer monopoly (retrieval drives weights drive retrieval): weight increments saturate (Δw ∝ 1/(1+w) or logistic cap), and fan-out damping at high-degree nodes limits hub dominance during traversal. Hubs still emerge organically — high connectivity = core principle — they just can't crowd out everything else.

**Supersession, not deletion:** reversed decisions get a `supersedes` edge. Retrieval prefers current truth; history stays traversable ("why did we abandon X?").

**Contradiction as signal, detected at consolidation:** the write path appends dumbly — no semantic comparison at write time (cosine similarity can't distinguish "contradicts" from "elaborates"; only the LLM can, and LLM extraction runs exclusively in consolidation). During consolidation, new nodes conflicting with strong existing nodes get a `contradicts` edge and are surfaced for review — never silently overwritten, never ignored. Recency vs. strength arbitrates at retrieval time until resolved.

## Retrieval: spreading activation

1. Query → `sem` over node contents finds 2–3 entry nodes.
2. Activation propagates along edges proportional to weight (BinaryHeap + visited set; tunable threshold, fan-out damping, per-edge-type propagation factors).
3. Return top-k activated nodes with why-trails (the motivation/supersession chains that connect them).

Relatedness lives in edges (usage-derived), not cosine similarity. Embeddings are only the front door.

Results are not pure top-k by activation: apply a light diversity penalty (MMR-style) so hub nodes don't monopolize every recall. Provisional nodes retrieve at damped weight.

## Consolidation ("sleep replay")

Offline pass, manual for v1 (`rem consolidate`), cron later. LLM-driven (local model or `claude -p`), and the only place semantic/LLM processing runs — off the critical path. Duties:

1. Replay recent episodic events; merge repeated episodes into generalized semantic nodes (three rejected heavy-dep suggestions → one strong `Preference`), letting source episodes decay. A merged node keeps the dates of its newest source: merging restates old knowledge, it doesn't confirm it, so a generalization of stale nodes must not outrank a newer node that contradicts them.
2. Promote, merge, or discard `provisional` nodes from automated extraction (the hippocampus→neocortex transfer, made literal). Each run reviews a bounded batch, taken as a queue: never-reviewed nodes first, then the least recently reviewed. Nodes the LLM leaves alone are marked with a `node_reviewed` event, so they can't crowd newer ones out of every batch. Recent active nodes are marked too, and when neither group holds anything the LLM hasn't seen, the run skips the LLM.
3. Detect contradictions between new and strong existing nodes; add `contradicts` edges and surface them.
4. Compact the log into a snapshot — rotate, fold, atomic rename, under the exclusive lock (see Concurrency model).

## MCP interface (few tools, verb-shaped — no raw graph primitives)

- `memory_recall(query, context?)` — entry via sem + spreading activation; returns top-k with why-trails.
- `memory_why(topic)` — traverse `motivated_by`/`supersedes` chains for a decision.
- `memory_record(type, content, relates_to?)` — explicit structured write. Schema enforced server-side.

## Claude Code integration

**Hooks (harness-enforced, not agent diligence):**

- `SessionStart` — query graph with project context, inject top relevant nodes.
- `SessionEnd` — extraction prompt over the transcript (cheap local model or headless `claude -p`) writes provisional nodes to the event log while context is hot. Not `Stop`: that fires after every assistant turn, and per-turn extraction is expensive and redundant — `SessionEnd` + `PreCompact` cover the moments context is about to be lost.
- `PreCompact` — flush-to-long-term-memory before context compression.

**Division of labor vs. built-in memory:**

- CLAUDE.md = boot sector: universal invariants + a pointer describing rem and when to query it. Rule of thumb: nothing with a timestamp goes in CLAUDE.md.
- rem = everything episodic, historical, cross-project, conditional.
- Claude Code auto-memory stays enabled: it and rem are complementary layers, not competitors. Auto-memory is small and always loaded (per-project working notes the harness manages); rem is large and lazily queried (durable cross-project knowledge with causal structure). One writer per layer holds because the layers hold different things.
- Precedence, stated in CLAUDE.md: project CLAUDE.md > graph > user defaults; on contradiction, say so rather than silently picking.

## Scope

Docs/agent-memory side only — decisions, preferences, constraints, steering moments. Not a code knowledge graph (no tree-sitter/call-graph indexing).

## v1 milestones

Ordered to front-load data accumulation: the graph only earns its complexity with months of accumulated nodes, and milestones 3–5 all improve with more data — so the extraction hook comes second, before retrieval exists.

1. Core graph + JSONL event log + snapshot load/replay. CLI: `rem add`, `rem show`, `rem grep`, `rem recent` (audit recently extracted/provisional nodes).
2. SessionEnd extraction hook writing provisional nodes to the event log (searchable only via `rem grep` at this stage — that's fine; the corpus grows while retrieval is built). The extraction prompt lives in the repo and is iterated like code.
3. Decay-on-read + spreading activation retrieval. CLI: `rem recall <query>` (sem integration for entry nodes).
4. MCP server exposing the three tools; SessionStart injection hook.
5. `rem consolidate` (manual, LLM-driven; includes provisional promotion and contradiction detection).

Deferred: cron consolidation, community detection / centrality analysis for hub discovery (can convert to petgraph as a dev-dep of the consolidation module if ever needed), multi-user anything.

## Expected scale

Tens of thousands of nodes, low hundreds of thousands of edges, single-digit MB. Everything fits in memory forever; the JSONL log format is the stable interface, not the storage engine.
