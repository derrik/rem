use std::collections::HashSet;
use std::fmt::Write;

use crate::graph::Graph;
use crate::types::EdgeType;

/// Render the causal chain for a node: motivated_by edges downward, plus
/// supersession in both directions ("why did we abandon X?"). Shared by
/// `rem why` and the MCP `memory_why` tool.
pub fn why_tree(graph: &Graph, id: &str) -> String {
    let mut out = String::new();
    let mut visited = HashSet::new();
    build(graph, id, 0, "", &mut visited, &mut out);
    out
}

fn build(
    graph: &Graph,
    id: &str,
    depth: usize,
    label: &str,
    visited: &mut HashSet<String>,
    out: &mut String,
) {
    let Some(node) = graph.nodes.get(id) else {
        return;
    };
    let indent = "  ".repeat(depth);
    if !visited.insert(id.to_string()) {
        let _ = writeln!(out, "{indent}{label}{id} (see above)");
        return;
    }
    let _ = writeln!(
        out,
        "{indent}{label}{id} [{} {}]: {}",
        node.kind.as_str(),
        node.status.as_str(),
        node.content
    );
    if depth >= 8 {
        return;
    }
    for edge in graph.edges_of(id) {
        match edge.kind {
            EdgeType::MotivatedBy if edge.from == id => {
                build(graph, &edge.to, depth + 1, "motivated by: ", visited, out)
            }
            EdgeType::Supersedes if edge.from == id => {
                build(graph, &edge.to, depth + 1, "supersedes: ", visited, out)
            }
            EdgeType::Supersedes if edge.to == id => build(
                graph,
                &edge.from,
                depth + 1,
                "superseded by: ",
                visited,
                out,
            ),
            _ => {}
        }
    }
}
