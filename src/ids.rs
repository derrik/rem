use crate::graph::Graph;

/// Stable meaningful IDs: the first few words of the content, slugified.
/// Human-greppable in the event log by design.
pub fn slugify(content: &str) -> String {
    let words: Vec<&str> = content
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(6)
        .collect();
    let slug: String = words.join("-").to_lowercase().chars().take(48).collect();
    if slug.is_empty() {
        "node".to_string()
    } else {
        slug
    }
}

pub fn unique_id(graph: &Graph, content: &str) -> String {
    let base = slugify(content);
    if !graph.nodes.contains_key(&base) {
        return base;
    }
    for n in 2u32.. {
        let candidate = format!("{base}-{n}");
        if !graph.nodes.contains_key(&candidate) {
            return candidate;
        }
    }
    unreachable!()
}

/// IDs double as index/ filenames, so they must be path-safe.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}
