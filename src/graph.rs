use std::collections::HashMap;

use crate::decay;
use crate::event::Event;
use crate::types::{Edge, EdgeId, Node, NodeId, Status};

/// Saturating Hebbian increment: Δw = RATE / (1 + w), so repeated
/// strengthening has diminishing returns and no edge weight runs away
/// (rich-get-richer control, see DESIGN.md "Hebbian strengthening").
pub const HEBBIAN_RATE: f64 = 0.3;

#[derive(Debug, Default, Clone)]
pub struct Graph {
    pub nodes: HashMap<NodeId, Node>,
    pub edges: HashMap<EdgeId, Edge>,
    pub adjacency: HashMap<NodeId, Vec<EdgeId>>,
}

impl Graph {
    pub fn insert_node(&mut self, node: Node) {
        self.adjacency.entry(node.id.clone()).or_default();
        self.nodes.insert(node.id.clone(), node);
    }

    pub fn insert_edge(&mut self, edge: Edge) {
        if self.edges.contains_key(&edge.id) {
            return; // edge identity is (from, type, to); creation is idempotent
        }
        self.adjacency
            .entry(edge.from.clone())
            .or_default()
            .push(edge.id.clone());
        if edge.to != edge.from {
            self.adjacency
                .entry(edge.to.clone())
                .or_default()
                .push(edge.id.clone());
        }
        self.edges.insert(edge.id.clone(), edge);
    }

    pub fn degree(&self, id: &str) -> usize {
        self.adjacency.get(id).map_or(0, Vec::len)
    }

    pub fn edges_of<'a>(&'a self, id: &str) -> impl Iterator<Item = &'a Edge> {
        self.adjacency
            .get(id)
            .into_iter()
            .flatten()
            .filter_map(|eid| self.edges.get(eid))
    }

    /// The single mutation path: all writers go through events, so replaying
    /// the log always reproduces the same graph.
    pub fn apply(&mut self, event: &Event) {
        match event {
            Event::NodeCreated { node, .. } => self.insert_node(node.clone()),
            Event::EdgeCreated { edge, .. } => self.insert_edge(edge.clone()),
            Event::EdgeStrengthened { edge_id, ts } => {
                if let Some(edge) = self.edges.get_mut(edge_id) {
                    edge.weight += HEBBIAN_RATE / (1.0 + edge.weight);
                    edge.last_strengthened = *ts;
                }
            }
            Event::NodeActivated { id, ts } => {
                if let Some(node) = self.nodes.get_mut(id) {
                    decay::on_activation(node, *ts);
                }
            }
            Event::NodeSuperseded { id, .. } => {
                if let Some(node) = self.nodes.get_mut(id) {
                    node.status = Status::Superseded;
                }
            }
            // The contradicts edge (a separate edge_created event) carries
            // the structural signal; nothing else changes.
            Event::NodeContradicted { .. } => {}
            Event::NodePromoted { id, .. } => {
                if let Some(node) = self.nodes.get_mut(id) {
                    if node.status == Status::Provisional {
                        node.status = Status::Active;
                    }
                }
            }
            Event::NodeDiscarded { id, .. } => {
                if let Some(node) = self.nodes.get_mut(id) {
                    if node.status == Status::Provisional {
                        node.status = Status::Superseded;
                    }
                }
            }
            Event::NodeReviewed { id, ts } => {
                if let Some(node) = self.nodes.get_mut(id) {
                    node.reviewed_at = Some(*ts);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{new_edge, EdgeType, NodeType, Provenance};

    fn node(id: &str) -> Node {
        Node {
            id: id.into(),
            kind: NodeType::Decision,
            content: String::new(),
            strength: 0.6,
            stability: 7.0,
            last_activated: 0,
            created_at: 0,
            reviewed_at: None,
            provenance: Provenance::default(),
            status: Status::Active,
        }
    }

    #[test]
    fn strengthening_saturates() {
        let mut g = Graph::default();
        g.insert_node(node("a"));
        g.insert_node(node("b"));
        let e = new_edge("a", EdgeType::CoOccurred, "b", 0.3, 0);
        let eid = e.id.clone();
        g.apply(&Event::EdgeCreated { ts: 0, edge: e });

        let w0 = g.edges[&eid].weight;
        g.apply(&Event::EdgeStrengthened {
            ts: 1,
            edge_id: eid.clone(),
        });
        let w1 = g.edges[&eid].weight;
        g.apply(&Event::EdgeStrengthened {
            ts: 2,
            edge_id: eid.clone(),
        });
        let w2 = g.edges[&eid].weight;

        let first_delta = w1 - w0;
        let second_delta = w2 - w1;
        assert!(first_delta > 0.0);
        assert!(
            second_delta < first_delta,
            "increments must shrink as weight grows"
        );
    }

    #[test]
    fn edge_creation_is_idempotent() {
        let mut g = Graph::default();
        g.insert_node(node("a"));
        g.insert_node(node("b"));
        let e = new_edge("a", EdgeType::MotivatedBy, "b", 1.0, 0);
        g.insert_edge(e.clone());
        g.insert_edge(e);
        assert_eq!(g.edges.len(), 1);
        assert_eq!(g.degree("a"), 1);
        assert_eq!(g.degree("b"), 1);
    }

    #[test]
    fn supersession_and_promotion_change_status() {
        let mut g = Graph::default();
        let mut n = node("a");
        n.status = Status::Provisional;
        g.insert_node(n);
        g.apply(&Event::NodePromoted {
            ts: 1,
            id: "a".into(),
        });
        assert_eq!(g.nodes["a"].status, Status::Active);
        g.apply(&Event::NodeSuperseded {
            ts: 2,
            id: "a".into(),
            by: "b".into(),
        });
        assert_eq!(g.nodes["a"].status, Status::Superseded);
    }
}
