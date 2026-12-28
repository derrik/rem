use crate::types::Node;

pub const INITIAL_STABILITY_DAYS: f64 = 7.0;
/// Cap on per-retrieval stability growth: a retrieval at or past the "due"
/// point (interval >= stability) at most doubles stability.
const STABILITY_GROWTH: f64 = 1.0;
const STRENGTH_BUMP: f64 = 0.1;
const DAY_SECS: f64 = 86_400.0;

/// Ebbinghaus-style decay computed on the read path — no timers, no
/// background jobs. Per-type multipliers make constraints near-immortal
/// while episodic failures fade fast (see DESIGN.md "Memory dynamics").
pub fn effective_activation(node: &Node, now: i64) -> f64 {
    let tau_days = node.stability * node.kind.decay_multiplier();
    let base = if tau_days.is_infinite() {
        node.strength
    } else {
        let days = (now - node.last_activated).max(0) as f64 / DAY_SECS;
        node.strength * (-days / tau_days).exp()
    };
    base * node.status.retrieval_damp()
}

/// FSRS-flavored spacing effect: stability grows with the *interval* between
/// retrievals, so five confirmations in one day add almost nothing while a
/// monthly reconfirmation compounds. Simplified from FSRS; tune constants
/// against real usage, not intuition.
pub fn on_activation(node: &mut Node, ts: i64) {
    let interval_days = (ts - node.last_activated).max(0) as f64 / DAY_SECS;
    let due_ratio = (interval_days / node.stability).min(1.0);
    node.stability *= 1.0 + STABILITY_GROWTH * due_ratio;
    node.strength += STRENGTH_BUMP * (1.0 - node.strength);
    node.last_activated = ts;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{NodeType, Provenance, Status};

    const DAY: i64 = 86_400;

    fn node(kind: NodeType) -> Node {
        Node {
            id: "n".into(),
            kind,
            content: String::new(),
            strength: 0.6,
            stability: INITIAL_STABILITY_DAYS,
            last_activated: 0,
            created_at: 0,
            reviewed_at: None,
            provenance: Provenance::default(),
            status: Status::Active,
        }
    }

    #[test]
    fn constraint_never_decays() {
        let n = node(NodeType::Constraint);
        assert_eq!(effective_activation(&n, 365 * DAY), 0.6);
    }

    #[test]
    fn failure_decays_fast() {
        let n = node(NodeType::Failure);
        assert!(effective_activation(&n, 30 * DAY) < 0.02);
        assert!(effective_activation(&n, 0) > 0.5);
    }

    #[test]
    fn superseded_nodes_are_damped_not_gone() {
        let mut n = node(NodeType::Constraint);
        n.status = Status::Superseded;
        let act = effective_activation(&n, 0);
        assert!(act > 0.0 && act < 0.1);
    }

    #[test]
    fn spaced_retrieval_beats_massed() {
        let mut massed = node(NodeType::Preference);
        for i in 1..=5 {
            on_activation(&mut massed, i * 3600); // five times in five hours
        }
        let mut spaced = node(NodeType::Preference);
        for i in 1..=5 {
            on_activation(&mut spaced, i * 10 * DAY); // every ten days
        }
        assert!(
            spaced.stability > 2.0 * massed.stability,
            "spaced {} vs massed {}",
            spaced.stability,
            massed.stability
        );
    }
}
