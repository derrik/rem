use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::io;
use std::path::Path;
use std::process::Command;

use crate::decay;
use crate::event::Event;
use crate::graph::Graph;
use crate::metrics;
use crate::store::Store;
use crate::types::{new_edge, EdgeId, EdgeType, NodeId};

const SPREAD_THRESHOLD: f64 = 0.02;
const MAX_VISITED: usize = 512;
/// MMR-style: each already-selected neighbor multiplies a candidate's score
/// by this, so one hub can't monopolize a recall.
const DIVERSITY_PENALTY: f64 = 0.75;
/// Hebbian co-occurrence is recorded among the top results only, keeping
/// edge growth O(few) per recall rather than O(k^2).
const HEBBIAN_TOP: usize = 4;
const CO_OCCURRED_INITIAL_WEIGHT: f64 = 0.3;

pub struct RecallResult {
    pub id: NodeId,
    pub score: f64,
    /// Why-trail from the entry node; None means this was itself an entry.
    pub trail: Option<String>,
}

pub fn recall(
    store: &mut Store,
    query: &str,
    k: usize,
    dry: bool,
    now: i64,
) -> io::Result<Vec<RecallResult>> {
    store.refresh()?;
    let op = if dry { "recall-dry" } else { "recall" };
    let entries = entry_nodes(&store.graph, &store.dir, query);
    if entries.is_empty() {
        metrics::log(&store.dir, op, &format!("results=0 query={query}"));
        return Ok(Vec::new());
    }
    let (activation, parents) = spread(&store.graph, &entries);
    // Spread activation is structural; the node's own decayed activation
    // (per-type half-life, status damp) multiplies in at ranking time.
    let mut scored: Vec<(NodeId, f64)> = activation
        .iter()
        .filter_map(|(id, act)| {
            let node = store.graph.nodes.get(id)?;
            let score = act * decay::effective_activation(node, now);
            (score > 0.0).then(|| (id.clone(), score))
        })
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let selected = select_diverse(&store.graph, scored, k);
    let results = selected
        .iter()
        .map(|(id, score)| RecallResult {
            id: id.clone(),
            score: *score,
            trail: trail_for(&store.graph, &parents, id),
        })
        .collect();
    metrics::log(
        &store.dir,
        op,
        &format!("results={} query={query}", selected.len()),
    );
    if !dry {
        for event in retrieval_events(&store.graph, &selected, now) {
            store.append(&event)?;
        }
    }
    Ok(results)
}

/// Retrieval is a write in this system: activated nodes get their spacing-
/// effect update, and top co-retrieved pairs get a Hebbian bump ("bump the
/// edge between them; create co_occurred if absent").
fn retrieval_events(graph: &Graph, selected: &[(NodeId, f64)], now: i64) -> Vec<Event> {
    let mut events: Vec<Event> = selected
        .iter()
        .map(|(id, _)| Event::NodeActivated {
            ts: now,
            id: id.clone(),
        })
        .collect();
    let top: Vec<&NodeId> = selected
        .iter()
        .take(HEBBIAN_TOP)
        .map(|(id, _)| id)
        .collect();
    for i in 0..top.len() {
        for j in (i + 1)..top.len() {
            match edge_between(graph, top[i], top[j]) {
                Some(edge_id) => events.push(Event::EdgeStrengthened { ts: now, edge_id }),
                None => events.push(Event::EdgeCreated {
                    ts: now,
                    edge: new_edge(
                        top[i],
                        EdgeType::CoOccurred,
                        top[j],
                        CO_OCCURRED_INITIAL_WEIGHT,
                        now,
                    ),
                }),
            }
        }
    }
    events
}

fn edge_between(graph: &Graph, a: &str, b: &str) -> Option<EdgeId> {
    graph
        .edges_of(a)
        .find(|e| e.from == b || e.to == b)
        .map(|e| e.id.clone())
}

struct Cand {
    act: f64,
    id: NodeId,
    parent: Option<(NodeId, EdgeId)>,
}

impl PartialEq for Cand {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Cand {}
impl PartialOrd for Cand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Cand {
    fn cmp(&self, other: &Self) -> Ordering {
        self.act
            .total_cmp(&other.act)
            .then_with(|| other.id.cmp(&self.id))
    }
}

/// Best-first spreading activation: the first (highest) activation to reach a
/// node wins, and its incoming edge becomes the node's why-trail parent.
fn spread(
    graph: &Graph,
    entries: &[(NodeId, f64)],
) -> (HashMap<NodeId, f64>, HashMap<NodeId, (NodeId, EdgeId)>) {
    let mut heap: BinaryHeap<Cand> = entries
        .iter()
        .filter(|(id, _)| graph.nodes.contains_key(id))
        .map(|(id, act)| Cand {
            act: *act,
            id: id.clone(),
            parent: None,
        })
        .collect();
    let mut finalized: HashMap<NodeId, f64> = HashMap::new();
    let mut parents: HashMap<NodeId, (NodeId, EdgeId)> = HashMap::new();
    while let Some(Cand { act, id, parent }) = heap.pop() {
        if finalized.contains_key(&id) {
            continue;
        }
        if let Some(p) = parent {
            parents.insert(id.clone(), p);
        }
        finalized.insert(id.clone(), act);
        if finalized.len() >= MAX_VISITED {
            break;
        }
        // Fan-out damping: hubs spread activation more thinly per edge.
        let damp = (4.0 / graph.degree(&id).max(1) as f64).min(1.0).sqrt();
        for edge in graph.edges_of(&id) {
            let neighbor = if edge.from == id {
                &edge.to
            } else {
                &edge.from
            };
            if finalized.contains_key(neighbor) {
                continue;
            }
            let weight_factor = (2.0 * edge.weight / (1.0 + edge.weight)).min(1.0);
            let next = act * edge.kind.propagation_factor() * weight_factor * damp;
            if next >= SPREAD_THRESHOLD {
                heap.push(Cand {
                    act: next,
                    id: neighbor.clone(),
                    parent: Some((id.clone(), edge.id.clone())),
                });
            }
        }
    }
    (finalized, parents)
}

fn select_diverse(
    graph: &Graph,
    mut candidates: Vec<(NodeId, f64)>,
    k: usize,
) -> Vec<(NodeId, f64)> {
    let mut selected: Vec<(NodeId, f64)> = Vec::new();
    while selected.len() < k && !candidates.is_empty() {
        let best = candidates
            .iter()
            .enumerate()
            .map(|(i, (id, score))| {
                let shared = selected
                    .iter()
                    .filter(|(sid, _)| edge_between(graph, id, sid).is_some())
                    .count() as i32;
                (i, score * DIVERSITY_PENALTY.powi(shared))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
            .unwrap();
        selected.push(candidates.remove(best));
    }
    selected
}

fn trail_for(
    graph: &Graph,
    parents: &HashMap<NodeId, (NodeId, EdgeId)>,
    id: &str,
) -> Option<String> {
    let mut hops: Vec<String> = Vec::new();
    let mut cur = id.to_string();
    while let Some((parent, edge_id)) = parents.get(&cur) {
        let arrow = match graph.edges.get(edge_id) {
            Some(e) if e.from == *parent => format!("—{}→", e.kind.as_str()),
            Some(e) => format!("←{}—", e.kind.as_str()),
            None => "—?—".to_string(),
        };
        hops.push(format!("{arrow} {cur}"));
        cur = parent.clone();
        if hops.len() > 16 {
            break;
        }
    }
    if hops.is_empty() {
        return None;
    }
    hops.reverse();
    Some(format!("{cur} {}", hops.join(" ")))
}

pub fn entry_nodes(graph: &Graph, dir: &Path, query: &str) -> Vec<(NodeId, f64)> {
    if let Some(hits) = sem_entries(graph, dir, query) {
        if !hits.is_empty() {
            return hits;
        }
    }
    fallback_entries(graph, query)
}

/// Entry via `sem` over the disposable index/ sidecar. Best-effort: any
/// failure (sem not installed, index build fails) falls back to keyword
/// scoring. REM_NO_SEM=1 disables it for hermetic tests.
fn sem_entries(graph: &Graph, dir: &Path, query: &str) -> Option<Vec<(NodeId, f64)>> {
    if std::env::var_os("REM_NO_SEM").is_some() {
        return None;
    }
    let index_dir = dir.join("index");
    let changed = sync_index(graph, &index_dir).ok()?;
    if changed || !index_dir.join(".sem").exists() {
        let built = Command::new("sem")
            .arg("index")
            .current_dir(&index_dir)
            .output()
            .ok()?;
        if !built.status.success() {
            return None;
        }
    }
    let out = Command::new("sem")
        .args(["--paths-only", query])
        .current_dir(&index_dir)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut hits = Vec::new();
    let mut rank = 1.0;
    for line in stdout.lines().take(3) {
        let Some(stem) = Path::new(line.trim()).file_stem() else {
            continue;
        };
        let id = stem.to_string_lossy().into_owned();
        if graph.nodes.contains_key(&id) {
            hits.push((id, rank));
            rank *= 0.8;
        }
    }
    Some(hits)
}

/// Mirror node contents into index/nodes/*.md for sem. Disposable by design:
/// delete index/ anytime and this regenerates it from the English.
fn sync_index(graph: &Graph, index_dir: &Path) -> io::Result<bool> {
    let nodes_dir = index_dir.join("nodes");
    std::fs::create_dir_all(&nodes_dir)?;
    let mut changed = false;
    let mut want: HashSet<String> = HashSet::new();
    for node in graph.nodes.values() {
        let name = format!("{}.md", node.id);
        let body = format!(
            "# {}\n\ntype: {}\nstatus: {}\n\n{}\n",
            node.id,
            node.kind.as_str(),
            node.status.as_str(),
            node.content
        );
        let path = nodes_dir.join(&name);
        if std::fs::read_to_string(&path).map_or(true, |cur| cur != body) {
            std::fs::write(&path, body)?;
            changed = true;
        }
        want.insert(name);
    }
    for entry in std::fs::read_dir(&nodes_dir)? {
        let path = entry?.path();
        let name = path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        if name.ends_with(".md") && !want.contains(&name) {
            let _ = std::fs::remove_file(&path);
            changed = true;
        }
    }
    Ok(changed)
}

fn fallback_entries(graph: &Graph, query: &str) -> Vec<(NodeId, f64)> {
    let query_tokens = tokens(query);
    if query_tokens.is_empty() {
        return Vec::new();
    }
    let query_lower = query.to_lowercase();
    let mut scored: Vec<(NodeId, f64)> = graph
        .nodes
        .values()
        .filter_map(|node| {
            let node_tokens = tokens(&format!("{} {}", node.id, node.content));
            let overlap = query_tokens.intersection(&node_tokens).count();
            let mut score = overlap as f64 / query_tokens.len() as f64;
            if overlap > 0 && node.content.to_lowercase().contains(&query_lower) {
                score += 0.25;
            }
            (score > 0.0).then(|| (node.id.clone(), score.min(1.0)))
        })
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scored.truncate(3);
    scored
}

fn tokens(s: &str) -> HashSet<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() >= 2)
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Node, NodeType, Provenance, Status};

    fn node(id: &str, content: &str) -> Node {
        Node {
            id: id.into(),
            kind: NodeType::Decision,
            content: content.into(),
            strength: 0.6,
            stability: 7.0,
            last_activated: 0,
            created_at: 0,
            reviewed_at: None,
            provenance: Provenance::default(),
            status: Status::Active,
        }
    }

    fn chain_graph() -> Graph {
        let mut g = Graph::default();
        g.insert_node(node("a", "entry point"));
        g.insert_node(node("b", "middle"));
        g.insert_node(node("c", "leaf"));
        g.insert_edge(new_edge("a", EdgeType::MotivatedBy, "b", 1.0, 0));
        g.insert_edge(new_edge("b", EdgeType::AppliesTo, "c", 1.0, 0));
        g
    }

    #[test]
    fn spread_follows_edges_and_records_trails() {
        let g = chain_graph();
        let (activation, parents) = spread(&g, &[("a".to_string(), 1.0)]);
        assert!(activation["a"] > activation["b"]);
        assert!(activation["b"] > activation["c"]);
        let trail = trail_for(&g, &parents, "c").unwrap();
        assert_eq!(trail, "a —motivated_by→ b —applies_to→ c");
    }

    #[test]
    fn fallback_entries_score_keyword_overlap() {
        let mut g = Graph::default();
        g.insert_node(node("jsonl-log", "Use an append-only JSONL event log"));
        g.insert_node(node("other", "Completely unrelated content"));
        let hits = fallback_entries(&g, "jsonl event log");
        assert_eq!(hits[0].0, "jsonl-log");
        assert!(hits.iter().all(|(id, _)| id != "other"));
    }

    #[test]
    fn hebbian_events_strengthen_existing_or_create_co_occurred() {
        let g = chain_graph();
        let selected = vec![("a".to_string(), 1.0), ("c".to_string(), 0.5)];
        let events = retrieval_events(&g, &selected, 10);
        // Two activations plus one new co_occurred edge (a and c share none).
        assert_eq!(events.len(), 3);
        assert!(matches!(
            &events[2],
            Event::EdgeCreated { edge, .. } if edge.kind == EdgeType::CoOccurred
        ));

        let selected = vec![("a".to_string(), 1.0), ("b".to_string(), 0.5)];
        let events = retrieval_events(&g, &selected, 10);
        assert!(matches!(&events[2], Event::EdgeStrengthened { .. }));
    }
}
