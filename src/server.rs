//! MCP server over stdio: newline-delimited JSON-RPC 2.0, hand-rolled to
//! honor the zero-dependency principle. Few tools, verb-shaped — no raw
//! graph primitives (see DESIGN.md "MCP interface").
//!
//! stdout carries only JSON-RPC; all diagnostics go to stderr. One server
//! runs per Claude Code session; concurrent instances are the normal case
//! and are safe because every write is an O_APPEND event under the shared
//! lock, and reads refresh from the log tail first.

use std::io::{self, BufRead, Write};

use serde_json::{json, Value};

use crate::decay;
use crate::event::Event;
use crate::ids::unique_id;
use crate::metrics;
use crate::recall::{self, entry_nodes};
use crate::store::{self, Store};
use crate::types::{new_edge, EdgeType, Node, NodeType, Provenance, Status};
use crate::why;

pub fn serve() -> io::Result<()> {
    let mut store = Store::open(Store::default_dir())?;
    eprintln!(
        "rem: mcp server ready ({} nodes, {} edges)",
        store.graph.nodes.len(),
        store.graph.edges.len()
    );
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(msg) => msg,
            Err(e) => {
                eprintln!("rem: mcp: skipping unparseable message: {e}");
                continue;
            }
        };
        // No method: a response to a request we never send. No id: a
        // notification (initialized, cancelled, ...). Neither gets a reply.
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            continue;
        };
        let Some(id) = msg.get("id").cloned() else {
            continue;
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let reply = match handle(&mut store, method, &params) {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, message)) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
            }
        };
        writeln!(stdout, "{reply}")?;
        stdout.flush()?;
    }
    Ok(())
}

type RpcError = (i64, String);

fn handle(store: &mut Store, method: &str, params: &Value) -> Result<Value, RpcError> {
    match method {
        "initialize" => {
            let version = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2025-06-18");
            Ok(json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "rem", "version": env!("CARGO_PKG_VERSION")},
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tool_definitions()})),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .ok_or((-32602, "missing tool name".to_string()))?;
            let args = params.get("arguments").cloned().unwrap_or(Value::Null);
            let outcome = match name {
                "memory_recall" => tool_recall(store, &args),
                "memory_why" => tool_why(store, &args),
                "memory_record" => tool_record(store, &args),
                _ => return Err((-32602, format!("unknown tool: {name}"))),
            };
            // Tool execution errors travel in the result per the MCP spec,
            // so the model can see and react to them.
            Ok(match outcome {
                Ok(text) => json!({"content": [{"type": "text", "text": text}], "isError": false}),
                Err(text) => json!({"content": [{"type": "text", "text": text}], "isError": true}),
            })
        }
        _ => Err((-32601, format!("method not found: {method}"))),
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "memory_recall",
            "description": "Search the memory graph of past decisions, constraints, preferences, and failures. Entry is semantic, then activation spreads along the graph's edges, so results include associated memories with why-trails showing how they connect. Use when starting work in an area or wondering whether something was already decided or tried.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "What to remember about, in plain English"},
                    "context": {"type": "string", "description": "Optional extra context, e.g. the project or task at hand"},
                    "k": {"type": "integer", "description": "Max results (default 8)"}
                },
                "required": ["query"]
            }
        },
        {
            "name": "memory_why",
            "description": "Trace why a decision exists: follows motivated_by and supersedes chains from the best-matching node, including what it replaced. Accepts a node id (from a memory_recall result) or a plain-English phrase.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "topic": {"type": "string", "description": "Node id or phrase identifying the decision"}
                },
                "required": ["topic"]
            }
        },
        {
            "name": "memory_record",
            "description": "Record a durable memory: a decision (with its why), a constraint, a user preference, a failure worth not repeating, or a recurring entity. Content must be 1-2 standalone English sentences that make sense without session context. Skip anything derivable from the code or only relevant right now.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "type": {"type": "string", "enum": ["decision", "constraint", "entity", "preference", "failure"]},
                    "content": {"type": "string", "description": "1-2 standalone sentences, including the why"},
                    "relates_to": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Existing node ids to link. A bare id creates an applies_to edge; 'motivated_by:some-id' / 'supersedes:some-id' / 'contradicts:some-id' create that edge type."
                    },
                    "project": {"type": "string", "description": "Project this memory belongs to, if any"}
                },
                "required": ["type", "content"]
            }
        }
    ])
}

fn str_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn tool_recall(store: &mut Store, args: &Value) -> Result<String, String> {
    let query = str_arg(args, "query").ok_or("memory_recall requires a non-empty 'query'")?;
    let k = args
        .get("k")
        .and_then(Value::as_u64)
        .unwrap_or(8)
        .clamp(1, 32) as usize;
    let full_query = match str_arg(args, "context") {
        Some(context) => format!("{query} {context}"),
        None => query.clone(),
    };
    let now = store::now();
    let results = recall::recall(store, &full_query, k, false, now)
        .map_err(|e| format!("recall failed: {e}"))?;
    if results.is_empty() {
        return Ok(format!("No memories matched '{query}'."));
    }
    let mut out = String::new();
    for result in &results {
        let node = &store.graph.nodes[&result.id];
        out.push_str(&format!(
            "{:.2} [{} {}] {}: {}\n",
            result.score,
            node.kind.as_str(),
            node.status.as_str(),
            result.id,
            node.content
        ));
        if let Some(trail) = &result.trail {
            out.push_str(&format!("     via {trail}\n"));
        }
    }
    out.push_str("\nUse memory_why(topic) to trace why a decision exists.");
    Ok(out)
}

fn tool_why(store: &mut Store, args: &Value) -> Result<String, String> {
    let topic = str_arg(args, "topic").ok_or("memory_why requires a non-empty 'topic'")?;
    store.refresh().map_err(|e| e.to_string())?;
    let id = if store.graph.nodes.contains_key(&topic) {
        topic
    } else {
        entry_nodes(&store.graph, &store.dir, &topic)
            .first()
            .map(|(id, _)| id.clone())
            .ok_or_else(|| format!("no node matches '{topic}'"))?
    };
    metrics::log(&store.dir, "why", &id);
    Ok(why::why_tree(&store.graph, &id))
}

fn tool_record(store: &mut Store, args: &Value) -> Result<String, String> {
    let type_name = str_arg(args, "type").ok_or("memory_record requires 'type'")?;
    let kind = NodeType::parse(&type_name).ok_or_else(|| {
        format!("unknown type '{type_name}' (decision|constraint|entity|preference|failure)")
    })?;
    let content = str_arg(args, "content").ok_or("memory_record requires non-empty 'content'")?;
    let relates_to: Vec<String> = args
        .get("relates_to")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    store.refresh().map_err(|e| e.to_string())?;
    let now = store::now();
    let id = unique_id(&store.graph, &content);
    let node = Node {
        id: id.clone(),
        kind,
        content,
        strength: 0.6,
        stability: decay::INITIAL_STABILITY_DAYS,
        last_activated: now,
        created_at: now,
        reviewed_at: None,
        provenance: Provenance {
            session: None,
            project: str_arg(args, "project"),
        },
        // Explicit records are born active; only automated extraction is
        // provisional (DESIGN.md "Data model").
        status: Status::Active,
    };
    store
        .append(&Event::NodeCreated { ts: now, node })
        .map_err(|e| e.to_string())?;

    let mut notes = Vec::new();
    for spec in &relates_to {
        let (edge_kind, target) = match spec.split_once(':') {
            Some((type_name, target)) => match EdgeType::parse(type_name) {
                Some(edge_kind) => (edge_kind, target),
                None => {
                    notes.push(format!("unknown edge type in '{spec}', skipped"));
                    continue;
                }
            },
            None => (EdgeType::AppliesTo, spec.as_str()),
        };
        if !store.graph.nodes.contains_key(target) {
            notes.push(format!("relates_to target '{target}' not found, skipped"));
            continue;
        }
        store
            .append(&Event::EdgeCreated {
                ts: now,
                edge: new_edge(&id, edge_kind, target, 1.0, now),
            })
            .map_err(|e| e.to_string())?;
        if edge_kind == EdgeType::Supersedes {
            store
                .append(&Event::NodeSuperseded {
                    ts: now,
                    id: target.to_string(),
                    by: id.clone(),
                })
                .map_err(|e| e.to_string())?;
        }
    }

    metrics::log(&store.dir, "record", &id);
    let mut out = format!("recorded {id}");
    for note in notes {
        out.push_str(&format!("\nnote: {note}"));
    }
    Ok(out)
}
