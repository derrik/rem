use serde::{Deserialize, Serialize};

use crate::types::{Edge, EdgeId, Node, NodeId};

/// One line of `events.jsonl`. The log is the canonical episodic record and
/// the stable interface; every state change is an event so replay always
/// reproduces the same graph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    NodeCreated {
        ts: i64,
        node: Node,
    },
    EdgeCreated {
        ts: i64,
        edge: Edge,
    },
    EdgeStrengthened {
        ts: i64,
        edge_id: EdgeId,
    },
    NodeActivated {
        ts: i64,
        id: NodeId,
    },
    NodeSuperseded {
        ts: i64,
        id: NodeId,
        by: NodeId,
    },
    NodeContradicted {
        ts: i64,
        id: NodeId,
        by: NodeId,
    },
    NodePromoted {
        ts: i64,
        id: NodeId,
    },
    /// Consolidation rejected a provisional node. Forgetting is a feature,
    /// deletion is not: the node stays in the graph, damped like superseded.
    NodeDiscarded {
        ts: i64,
        id: NodeId,
    },
    /// Consolidation showed a provisional node to the LLM, which left it
    /// alone. Sends it to the back of the review queue; nothing else changes.
    NodeReviewed {
        ts: i64,
        id: NodeId,
    },
}
