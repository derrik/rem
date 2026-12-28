use serde::{Deserialize, Serialize};

pub type NodeId = String;
pub type EdgeId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeType {
    Decision,
    Constraint,
    Entity,
    Preference,
    Failure,
}

impl NodeType {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "decision" => Some(Self::Decision),
            "constraint" => Some(Self::Constraint),
            "entity" => Some(Self::Entity),
            "preference" => Some(Self::Preference),
            "failure" => Some(Self::Failure),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Constraint => "constraint",
            Self::Entity => "entity",
            Self::Preference => "preference",
            Self::Failure => "failure",
        }
    }

    /// Multiplier on stability when computing decay. A constraint stays true
    /// whether or not it is retrieved — it fades only via supersession.
    pub fn decay_multiplier(self) -> f64 {
        match self {
            Self::Constraint => f64::INFINITY,
            Self::Preference => 6.0,
            Self::Decision => 4.0,
            Self::Entity => 2.0,
            Self::Failure => 1.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Provisional,
    Active,
    Superseded,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provisional => "provisional",
            Self::Active => "active",
            Self::Superseded => "superseded",
        }
    }

    /// Damping applied at retrieval: current truth first, history reachable.
    pub fn retrieval_damp(self) -> f64 {
        match self {
            Self::Active => 1.0,
            Self::Provisional => 0.5,
            Self::Superseded => 0.1,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Provenance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub id: NodeId,
    #[serde(rename = "type")]
    pub kind: NodeType,
    pub content: String,
    pub strength: f64,
    /// FSRS-flavored stability in days: the decay time constant before the
    /// per-type multiplier. Grows with the interval between retrievals.
    pub stability: f64,
    pub last_activated: i64,
    pub created_at: i64,
    /// When consolidation last showed this node to the LLM; None if never.
    /// Orders the provisional backlog so every node gets its turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_at: Option<i64>,
    #[serde(default)]
    pub provenance: Provenance,
    pub status: Status,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeType {
    MotivatedBy,
    Supersedes,
    AppliesTo,
    Contradicts,
    CoOccurred,
}

impl EdgeType {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "motivated_by" => Some(Self::MotivatedBy),
            "supersedes" => Some(Self::Supersedes),
            "applies_to" => Some(Self::AppliesTo),
            "contradicts" => Some(Self::Contradicts),
            "co_occurred" => Some(Self::CoOccurred),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::MotivatedBy => "motivated_by",
            Self::Supersedes => "supersedes",
            Self::AppliesTo => "applies_to",
            Self::Contradicts => "contradicts",
            Self::CoOccurred => "co_occurred",
        }
    }

    /// How strongly activation propagates across this edge type.
    pub fn propagation_factor(self) -> f64 {
        match self {
            Self::MotivatedBy => 0.9,
            Self::Supersedes => 0.8,
            Self::AppliesTo => 0.7,
            Self::Contradicts => 0.6,
            Self::CoOccurred => 0.5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Edge {
    pub id: EdgeId,
    pub from: NodeId,
    pub to: NodeId,
    #[serde(rename = "type")]
    pub kind: EdgeType,
    pub weight: f64,
    pub created_at: i64,
    pub last_strengthened: i64,
}

/// Edge identity is (from, type, to); the ID spells that triple out so
/// `edge_strengthened` events (and humans grepping the log) can name it.
pub fn edge_id(from: &str, kind: EdgeType, to: &str) -> EdgeId {
    format!("{from}--{}--{to}", kind.as_str())
}

pub fn new_edge(from: &str, kind: EdgeType, to: &str, weight: f64, ts: i64) -> Edge {
    Edge {
        id: edge_id(from, kind, to),
        from: from.to_string(),
        to: to.to_string(),
        kind,
        weight,
        created_at: ts,
        last_strengthened: ts,
    }
}
