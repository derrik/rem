//! Consolidation ("sleep replay"): the one place LLM processing runs, off
//! the critical path. The LLM only *proposes* actions; every action is
//! validated here against a simulated copy of the graph before it becomes
//! events, so a hallucinated id or an overreaching merge is rejected, not
//! applied. Ends by compacting the log into a snapshot (DESIGN.md duty 4).

use std::io::{self, Write};
use std::process::{Command, Stdio};

use serde::Deserialize;
use serde_json::json;

use crate::decay;
use crate::event::Event;
use crate::graph::Graph;
use crate::ids::unique_id;
use crate::metrics;
use crate::store::{self, Store};
use crate::types::{edge_id, new_edge, EdgeType, Node, NodeId, NodeType, Provenance, Status};

const MAX_SECTION_NODES: usize = 100;
const MAX_ACTIONS: usize = 100;
/// Established nodes below this effective activation aren't shown to the
/// LLM: they're already decaying out on their own.
const STRONG_THRESHOLD: f64 = 0.3;
/// Merged nodes are generalizations distilled from repetition — born
/// stronger and more stable than any single observation.
const MERGED_STRENGTH: f64 = 0.7;
const MERGED_STABILITY_DAYS: f64 = 14.0;

pub struct Options {
    pub window_days: i64,
    pub llm: String,
    pub dry: bool,
    /// Call the LLM even if it has already seen everything.
    pub force: bool,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Action {
    Promote {
        id: String,
    },
    Discard {
        id: String,
    },
    Merge {
        ids: Vec<String>,
        #[serde(rename = "type")]
        kind: String,
        content: String,
    },
    Contradict {
        id: String,
        with: String,
    },
}

pub fn consolidate(store: &mut Store, opts: &Options) -> io::Result<i32> {
    store.refresh()?;
    let now = store::now();
    let Some(material) = build_material(&store.graph, now, opts.window_days) else {
        println!("nothing to consolidate (no provisional or recent nodes)");
        if !opts.dry {
            compact_and_report(store, now)?;
        }
        return Ok(0);
    };
    if material.new == 0 && !opts.force {
        println!("nothing new to review since the last run (--force to run anyway)");
        if !opts.dry {
            compact_and_report(store, now)?;
        }
        return Ok(0);
    }

    let instructions = include_str!("../prompts/consolidate.md");
    let prompt = format!("{instructions}\n{}", material.text);
    let output = run_llm(&opts.llm, &prompt)?;
    let actions = parse_actions(&output);
    let (planned, rejected) = plan_actions(&store.graph, actions, now);

    let prefix = if opts.dry { "proposed: " } else { "" };
    for (description, _) in &planned {
        println!("{prefix}{description}");
    }
    for reason in &rejected {
        println!("rejected: {reason}");
    }
    if opts.dry {
        println!(
            "dry run: {} action(s) would apply, {} rejected",
            planned.len(),
            rejected.len()
        );
        report_waiting(material.waiting);
        return Ok(0);
    }

    let applied = planned.len();
    for (_, events) in planned {
        for event in &events {
            store.append(event)?;
        }
    }
    // Whatever the LLM saw but left provisional goes to the back of the
    // queue. Without this, nodes it keeps passing over fill every run's
    // quota and newer ones never get reviewed. Active nodes only need the
    // first mark, which says they are no longer new.
    for id in material.shown {
        let node = &store.graph.nodes[&id];
        let mark = match node.status {
            Status::Provisional => true,
            Status::Active => node.reviewed_at.is_none(),
            Status::Superseded => false,
        };
        if mark {
            store.append(&Event::NodeReviewed { ts: now, id })?;
        }
    }
    metrics::log(
        &store.dir,
        "consolidate",
        &format!("applied={applied} rejected={}", rejected.len()),
    );
    println!("applied {} action(s), rejected {}", applied, rejected.len());
    compact_and_report(store, now)?;
    report_waiting(material.waiting);
    if material.waiting == 0 {
        println!("all caught up: nothing is waiting for review");
    }
    Ok(0)
}

fn compact_and_report(store: &mut Store, now: i64) -> io::Result<()> {
    store.compact(now)?;
    println!(
        "compacted: {} nodes, {} edges",
        store.graph.nodes.len(),
        store.graph.edges.len()
    );
    Ok(())
}

fn report_waiting(waiting: usize) {
    if waiting > 0 {
        println!("{waiting} node(s) still waiting for a first review; run again");
    }
}

struct Material {
    text: String,
    /// Provisional and recent nodes included in `text`.
    shown: Vec<NodeId>,
    /// Provisional and recent nodes the LLM has never seen.
    new: usize,
    /// The part of `new` left out of `text` because a section was full.
    waiting: usize,
}

/// Material for the LLM: provisional nodes (its main job), recent nodes
/// (merge sources, contradiction candidates), established strong nodes
/// (merge targets, contradiction anchors). None if there's nothing new —
/// established nodes alone give the LLM nothing to act on.
fn build_material(graph: &Graph, now: i64, window_days: i64) -> Option<Material> {
    let cutoff = now - window_days * 86_400;
    let mut provisional: Vec<&Node> = Vec::new();
    let mut recent: Vec<&Node> = Vec::new();
    let mut strong: Vec<(&Node, f64)> = Vec::new();
    for node in graph.nodes.values() {
        match node.status {
            Status::Provisional => provisional.push(node),
            Status::Active if node.created_at >= cutoff => recent.push(node),
            Status::Active => {
                let activation = decay::effective_activation(node, now);
                if activation >= STRONG_THRESHOLD {
                    strong.push((node, activation));
                }
            }
            Status::Superseded => {}
        }
    }
    if provisional.is_empty() && recent.is_empty() {
        return None;
    }
    // A queue: never-reviewed nodes first (None sorts before Some), then the
    // least recently reviewed; oldest first within each.
    provisional.sort_by(|a, b| {
        a.reviewed_at
            .cmp(&b.reviewed_at)
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    // Never-reviewed first here too, then newest first.
    recent.sort_by(|a, b| {
        a.reviewed_at
            .is_some()
            .cmp(&b.reviewed_at.is_some())
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    let unseen = |nodes: &[&Node]| nodes.iter().filter(|n| n.reviewed_at.is_none()).count();
    let new = unseen(&provisional) + unseen(&recent);
    provisional.truncate(MAX_SECTION_NODES);
    recent.truncate(MAX_SECTION_NODES);
    let waiting = new - unseen(&provisional) - unseen(&recent);
    let shown = provisional
        .iter()
        .chain(&recent)
        .map(|n| n.id.clone())
        .collect();
    strong.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.id.cmp(&b.0.id)));

    let mut out = String::from("\n# Material\n");
    let sections: [(&str, Vec<&Node>); 3] = [
        (
            "## Provisional nodes (promote, merge, or discard)",
            provisional,
        ),
        ("## Recent nodes", recent),
        (
            "## Established nodes (contradiction anchors, merge targets)",
            strong
                .into_iter()
                .take(MAX_SECTION_NODES)
                .map(|(n, _)| n)
                .collect(),
        ),
    ];
    for (header, nodes) in sections {
        if nodes.is_empty() {
            continue;
        }
        out.push_str(&format!("\n{header}\n\n"));
        for node in nodes {
            let mut line = json!({
                "id": node.id,
                "type": node.kind.as_str(),
                "status": node.status.as_str(),
                "age_days": (now - node.created_at).max(0) / 86_400,
                "content": node.content,
            });
            if let Some(project) = &node.provenance.project {
                line["project"] = json!(project);
            }
            out.push_str(&line.to_string());
            out.push('\n');
        }
    }
    Some(Material {
        text: out,
        shown,
        new,
        waiting,
    })
}

/// Run the LLM command via `sh -c` with the full prompt on stdin. Default is
/// `claude -p`; tests pass `cat some-file` for canned actions. Stdin is fed
/// from a thread so a command that never reads it can't deadlock us.
fn run_llm(cmd: &str, prompt: &str) -> io::Result<String> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| io::Error::other(format!("failed to run llm command '{cmd}': {e}")))?;
    let mut stdin = child.stdin.take().expect("stdin piped");
    let prompt = prompt.to_string();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(prompt.as_bytes());
    });
    let out = child.wait_with_output()?;
    let _ = writer.join();
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "llm command '{cmd}' failed ({})",
            out.status
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Tolerant of prose, fences, and the literal NONE — the extractor contract
/// is one JSON object per line, but LLMs drift.
fn parse_actions(output: &str) -> Vec<Action> {
    let mut actions = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() || line == "NONE" || !line.starts_with('{') {
            continue;
        }
        match serde_json::from_str::<Action>(line) {
            Ok(action) => actions.push(action),
            Err(e) => eprintln!("rem: consolidate: skipping malformed action ({e}): {line}"),
        }
        if actions.len() >= MAX_ACTIONS {
            eprintln!("rem: consolidate: action cap ({MAX_ACTIONS}) reached, ignoring the rest");
            break;
        }
    }
    actions
}

/// Validate actions in order against a simulated graph, so each action sees
/// the effect of the ones before it (a merged source can't then be promoted,
/// a second promote of the same id is rejected, ...).
fn plan_actions(
    graph: &Graph,
    actions: Vec<Action>,
    now: i64,
) -> (Vec<(String, Vec<Event>)>, Vec<String>) {
    let mut sim = graph.clone();
    let mut planned = Vec::new();
    let mut rejected = Vec::new();
    for action in actions {
        match plan_one(&sim, action, now) {
            Ok((description, events)) => {
                for event in &events {
                    sim.apply(event);
                }
                planned.push((description, events));
            }
            Err(reason) => rejected.push(reason),
        }
    }
    (planned, rejected)
}

fn plan_one(graph: &Graph, action: Action, now: i64) -> Result<(String, Vec<Event>), String> {
    match action {
        Action::Promote { id } => {
            let node = graph
                .nodes
                .get(&id)
                .ok_or(format!("promote {id}: no such node"))?;
            if node.status != Status::Provisional {
                return Err(format!(
                    "promote {id}: {}, not provisional",
                    node.status.as_str()
                ));
            }
            Ok((
                format!("promote {id}"),
                vec![Event::NodePromoted { ts: now, id }],
            ))
        }
        Action::Discard { id } => {
            let node = graph
                .nodes
                .get(&id)
                .ok_or(format!("discard {id}: no such node"))?;
            if node.status != Status::Provisional {
                return Err(format!(
                    "discard {id}: only provisional nodes can be discarded ({})",
                    node.status.as_str()
                ));
            }
            Ok((
                format!("discard {id}"),
                vec![Event::NodeDiscarded { ts: now, id }],
            ))
        }
        Action::Merge { ids, kind, content } => {
            if ids.len() < 2 {
                return Err(format!(
                    "merge: needs at least 2 source ids, got {}",
                    ids.len()
                ));
            }
            let kind = NodeType::parse(&kind).ok_or(format!("merge: unknown type '{kind}'"))?;
            let content = content.trim().to_string();
            if content.is_empty() {
                return Err("merge: empty content".to_string());
            }
            let mut projects = Vec::new();
            // Merging restates old knowledge; it doesn't confirm it. Dating
            // the result today would let a generalization of stale nodes
            // outrank a newer node that contradicts them.
            let (mut created_at, mut last_activated) = (i64::MIN, i64::MIN);
            for id in &ids {
                let node = graph
                    .nodes
                    .get(id)
                    .ok_or(format!("merge: no such node '{id}'"))?;
                if node.status == Status::Superseded {
                    return Err(format!("merge: '{id}' is already superseded"));
                }
                projects.push(node.provenance.project.clone());
                created_at = created_at.max(node.created_at);
                last_activated = last_activated.max(node.last_activated);
            }
            let project = projects[0]
                .clone()
                .filter(|first| projects.iter().all(|p| p.as_ref() == Some(first)));
            let new_id = unique_id(graph, &content);
            let node = Node {
                id: new_id.clone(),
                kind,
                content,
                strength: MERGED_STRENGTH,
                stability: MERGED_STABILITY_DAYS,
                last_activated,
                created_at,
                // The LLM just wrote it, so it isn't new material.
                reviewed_at: Some(now),
                provenance: Provenance {
                    session: None,
                    project,
                },
                status: Status::Active,
            };
            let mut events = vec![Event::NodeCreated { ts: now, node }];
            for id in &ids {
                events.push(Event::EdgeCreated {
                    ts: now,
                    edge: new_edge(&new_id, EdgeType::Supersedes, id, 1.0, now),
                });
                events.push(Event::NodeSuperseded {
                    ts: now,
                    id: id.clone(),
                    by: new_id.clone(),
                });
            }
            Ok((format!("merge {} -> {new_id}", ids.join(" + ")), events))
        }
        Action::Contradict { id, with } => {
            if id == with {
                return Err(format!("contradict: '{id}' cannot contradict itself"));
            }
            for node_id in [&id, &with] {
                if !graph.nodes.contains_key(node_id) {
                    return Err(format!("contradict: no such node '{node_id}'"));
                }
            }
            if graph
                .edges
                .contains_key(&edge_id(&id, EdgeType::Contradicts, &with))
                || graph
                    .edges
                    .contains_key(&edge_id(&with, EdgeType::Contradicts, &id))
            {
                return Err(format!("contradict: {id} ⚡ {with} already marked"));
            }
            let events = vec![
                Event::EdgeCreated {
                    ts: now,
                    edge: new_edge(&id, EdgeType::Contradicts, &with, 1.0, now),
                },
                Event::NodeContradicted {
                    ts: now,
                    id: with.clone(),
                    by: id.clone(),
                },
            ];
            Ok((format!("contradiction flagged: {id} ⚡ {with}"), events))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, status: Status) -> Node {
        Node {
            id: id.into(),
            kind: NodeType::Preference,
            content: format!("content of {id}"),
            strength: 0.5,
            stability: 7.0,
            last_activated: 0,
            created_at: 0,
            reviewed_at: None,
            provenance: Provenance::default(),
            status,
        }
    }

    fn graph_with(nodes: &[(&str, Status)]) -> Graph {
        let mut g = Graph::default();
        for (id, status) in nodes {
            g.insert_node(node(id, *status));
        }
        g
    }

    #[test]
    fn promote_and_discard_require_provisional() {
        let g = graph_with(&[("prov", Status::Provisional), ("act", Status::Active)]);
        assert!(plan_one(&g, Action::Promote { id: "prov".into() }, 1).is_ok());
        assert!(plan_one(&g, Action::Promote { id: "act".into() }, 1).is_err());
        assert!(plan_one(&g, Action::Discard { id: "act".into() }, 1).is_err());
        assert!(plan_one(&g, Action::Promote { id: "ghost".into() }, 1).is_err());
    }

    #[test]
    fn merge_supersedes_sources_and_creates_generalization() {
        let g = graph_with(&[("a", Status::Active), ("b", Status::Provisional)]);
        let (desc, events) = plan_one(
            &g,
            Action::Merge {
                ids: vec!["a".into(), "b".into()],
                kind: "preference".into(),
                content: "Generalized preference distilled from repetition".into(),
            },
            1,
        )
        .unwrap();
        assert!(desc.starts_with("merge a + b -> "));
        // NodeCreated + (EdgeCreated + NodeSuperseded) per source.
        assert_eq!(events.len(), 5);
        let mut sim = g.clone();
        for e in &events {
            sim.apply(e);
        }
        assert_eq!(sim.nodes["a"].status, Status::Superseded);
        assert_eq!(sim.nodes["b"].status, Status::Superseded);
        let merged = sim
            .nodes
            .values()
            .find(|n| n.status == Status::Active)
            .unwrap();
        assert_eq!(merged.strength, MERGED_STRENGTH);
    }

    #[test]
    fn merge_keeps_the_dates_of_its_newest_source() {
        let mut g = Graph::default();
        for (id, created_at, last_activated) in [("a", 100, 500), ("b", 300, 200)] {
            g.insert_node(Node {
                created_at,
                last_activated,
                ..node(id, Status::Active)
            });
        }
        let merge = Action::Merge {
            ids: vec!["a".into(), "b".into()],
            kind: "preference".into(),
            content: "merged".into(),
        };
        let (_, events) = plan_one(&g, merge, 10_000).unwrap();
        let Event::NodeCreated { node: merged, .. } = &events[0] else {
            panic!("merge starts by creating its node");
        };
        assert_eq!((merged.created_at, merged.last_activated), (300, 500));
    }

    #[test]
    fn sequential_validation_sees_earlier_actions() {
        let g = graph_with(&[("a", Status::Active), ("b", Status::Active)]);
        let actions = vec![
            Action::Merge {
                ids: vec!["a".into(), "b".into()],
                kind: "preference".into(),
                content: "merged".into(),
            },
            // 'a' is superseded by the merge above; merging it again must fail.
            Action::Merge {
                ids: vec!["a".into(), "b".into()],
                kind: "preference".into(),
                content: "second merge".into(),
            },
        ];
        let (planned, rejected) = plan_actions(&g, actions, 1);
        assert_eq!(planned.len(), 1);
        assert_eq!(rejected.len(), 1);
        assert!(rejected[0].contains("already superseded"));
    }

    #[test]
    fn contradict_validates_and_rejects_duplicates() {
        let mut g = graph_with(&[("new", Status::Active), ("old", Status::Active)]);
        let (_, events) = plan_one(
            &g,
            Action::Contradict {
                id: "new".into(),
                with: "old".into(),
            },
            1,
        )
        .unwrap();
        for e in &events {
            g.apply(e);
        }
        assert!(plan_one(
            &g,
            Action::Contradict {
                id: "old".into(),
                with: "new".into()
            },
            2
        )
        .is_err());
        assert!(plan_one(
            &g,
            Action::Contradict {
                id: "new".into(),
                with: "new".into()
            },
            2
        )
        .is_err());
    }

    #[test]
    fn parse_actions_tolerates_drift() {
        let output = r#"
Here are my proposed actions:
{"action":"promote","id":"a"}
NONE
{"action":"bogus","id":"a"}
{"action":"discard","id":"b"}
not json at all
"#;
        let actions = parse_actions(output);
        assert_eq!(actions.len(), 2);
    }

    #[test]
    fn material_skips_when_nothing_new() {
        let g = graph_with(&[("old-strong", Status::Active)]);
        // created_at 0 is far older than any window; no provisional/recent.
        assert!(build_material(&g, 100 * 86_400, 30).is_none());
        let g = graph_with(&[("prov", Status::Provisional)]);
        let material = build_material(&g, 100 * 86_400, 30).unwrap().text;
        assert!(material.contains("Provisional nodes"));
        assert!(material.contains("prov"));
    }
}
