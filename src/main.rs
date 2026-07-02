mod decay;
mod event;
mod graph;
mod recall;
mod store;
mod types;

use std::collections::HashSet;
use std::io::{self, BufRead};
use std::process::exit;

use event::Event;
use graph::Graph;
use store::Store;
use types::{new_edge, EdgeType, Node, NodeType, Provenance, Status};

const USAGE: &str = "\
rem — agent memory graph

usage:
  rem add <type> <content...> [--id ID] [--edge TYPE:TARGET]... [--supersedes ID]
                              [--project P] [--session S] [--provisional]
  rem show <id>
  rem grep <pattern...>
  rem recent [--n N]
  rem recall <query...> [--k N] [--dry]
  rem why <id>
  rem promote <id>
  rem ingest [--project P] [--session S]   # JSONL {\"type\",\"content\",\"relates_to\"?} on stdin
  rem compact

node types: decision | constraint | entity | preference | failure
edge types: motivated_by | supersedes | applies_to | contradicts | co_occurred

store: $REM_DIR, default ~/.rem
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match run(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("rem: {e}");
            1
        }
    };
    exit(code);
}

fn run(args: &[String]) -> io::Result<i32> {
    let Some(cmd) = args.first() else {
        print!("{USAGE}");
        return Ok(2);
    };
    let rest = &args[1..];
    match cmd.as_str() {
        "add" => cmd_add(rest),
        "show" => cmd_show(rest),
        "grep" => cmd_grep(rest),
        "recent" => cmd_recent(rest),
        "recall" => cmd_recall(rest),
        "why" => cmd_why(rest),
        "promote" => cmd_promote(rest),
        "ingest" => cmd_ingest(rest),
        "compact" => cmd_compact(),
        "help" | "--help" | "-h" => {
            print!("{USAGE}");
            Ok(0)
        }
        other => {
            eprintln!("rem: unknown command '{other}'\n");
            print!("{USAGE}");
            Ok(2)
        }
    }
}

struct Parsed {
    positional: Vec<String>,
    flags: Vec<(String, String)>,
    bools: HashSet<String>,
}

impl Parsed {
    fn get(&self, key: &str) -> Option<&str> {
        self.flags
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn all(&self, key: &str) -> Vec<&str> {
        self.flags
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

fn parse_args(args: &[String], value_flags: &[&str], bool_flags: &[&str]) -> io::Result<Parsed> {
    let mut parsed = Parsed {
        positional: Vec::new(),
        flags: Vec::new(),
        bools: HashSet::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if let Some(name) = arg.strip_prefix("--") {
            if bool_flags.contains(&name) {
                parsed.bools.insert(name.to_string());
            } else if value_flags.contains(&name) {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| bad_input(format!("--{name} needs a value")))?;
                parsed.flags.push((name.to_string(), value.clone()));
            } else {
                return Err(bad_input(format!("unknown flag --{name}")));
            }
        } else {
            parsed.positional.push(arg.clone());
        }
        i += 1;
    }
    Ok(parsed)
}

fn bad_input(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn open_store() -> io::Result<Store> {
    Store::open(Store::default_dir())
}

fn cmd_add(args: &[String]) -> io::Result<i32> {
    let p = parse_args(
        args,
        &["id", "edge", "supersedes", "project", "session"],
        &["provisional"],
    )?;
    let mut positional = p.positional.iter();
    let Some(type_name) = positional.next() else {
        eprintln!("rem: usage: rem add <type> <content...>");
        return Ok(2);
    };
    let Some(kind) = NodeType::parse(type_name) else {
        eprintln!(
            "rem: unknown node type '{type_name}' (decision|constraint|entity|preference|failure)"
        );
        return Ok(2);
    };
    let content = positional.cloned().collect::<Vec<_>>().join(" ");
    let content = content.trim().to_string();
    if content.is_empty() {
        eprintln!("rem: content required");
        return Ok(2);
    }

    let mut store = open_store()?;
    let now = store::now();
    let id = match p.get("id") {
        Some(id) => {
            if !valid_id(id) {
                return Err(bad_input(format!(
                    "invalid id '{id}' (ascii alphanumerics, '-', '_', '.'; no leading '.')"
                )));
            }
            if store.graph.nodes.contains_key(id) {
                return Err(bad_input(format!("node '{id}' already exists")));
            }
            id.to_string()
        }
        None => unique_id(&store.graph, &content),
    };
    let provisional = p.bools.contains("provisional");
    let node = Node {
        id: id.clone(),
        kind,
        content,
        strength: if provisional { 0.4 } else { 0.6 },
        stability: decay::INITIAL_STABILITY_DAYS,
        last_activated: now,
        created_at: now,
        provenance: Provenance {
            session: p.get("session").map(str::to_string),
            project: p.get("project").map(str::to_string),
        },
        status: if provisional {
            Status::Provisional
        } else {
            Status::Active
        },
    };

    let mut events = vec![Event::NodeCreated { ts: now, node }];
    for spec in p.all("edge") {
        let (type_name, target) = spec
            .split_once(':')
            .ok_or_else(|| bad_input(format!("--edge wants TYPE:TARGET, got '{spec}'")))?;
        let edge_kind = EdgeType::parse(type_name)
            .ok_or_else(|| bad_input(format!("unknown edge type '{type_name}'")))?;
        if !store.graph.nodes.contains_key(target) {
            return Err(bad_input(format!("edge target '{target}' does not exist")));
        }
        events.push(Event::EdgeCreated {
            ts: now,
            edge: new_edge(&id, edge_kind, target, 1.0, now),
        });
    }
    if let Some(old) = p.get("supersedes") {
        if !store.graph.nodes.contains_key(old) {
            return Err(bad_input(format!("superseded node '{old}' does not exist")));
        }
        events.push(Event::EdgeCreated {
            ts: now,
            edge: new_edge(&id, EdgeType::Supersedes, old, 1.0, now),
        });
        events.push(Event::NodeSuperseded {
            ts: now,
            id: old.to_string(),
            by: id.clone(),
        });
    }

    for event in &events {
        store.append(event)?;
    }
    println!("{id}");
    Ok(0)
}

fn cmd_show(args: &[String]) -> io::Result<i32> {
    let p = parse_args(args, &[], &[])?;
    let Some(id) = p.positional.first() else {
        eprintln!("rem: usage: rem show <id>");
        return Ok(2);
    };
    let store = open_store()?;
    let now = store::now();
    let Some(node) = store.graph.nodes.get(id) else {
        eprintln!("rem: no node '{id}'");
        return Ok(1);
    };
    println!("id:         {}", node.id);
    println!("type:       {}", node.kind.as_str());
    println!("status:     {}", node.status.as_str());
    println!("content:    {}", node.content);
    println!(
        "strength:   {:.2}   stability: {:.1}d   activation: {:.3}",
        node.strength,
        node.stability,
        decay::effective_activation(node, now)
    );
    println!(
        "created:    {} ago   last activated: {} ago",
        ago(now, node.created_at),
        ago(now, node.last_activated)
    );
    if node.provenance.project.is_some() || node.provenance.session.is_some() {
        println!(
            "provenance: project={} session={}",
            node.provenance.project.as_deref().unwrap_or("-"),
            node.provenance.session.as_deref().unwrap_or("-")
        );
    }
    let mut edges: Vec<_> = store.graph.edges_of(id).collect();
    edges.sort_by(|a, b| a.id.cmp(&b.id));
    if !edges.is_empty() {
        println!("edges:");
        for edge in edges {
            let (direction, other) = if edge.from == *id {
                ("→", &edge.to)
            } else {
                ("←", &edge.from)
            };
            let other_content = store
                .graph
                .nodes
                .get(other)
                .map_or(String::new(), |n| trunc(&n.content, 60));
            println!(
                "  {direction} {} {} (w={:.2})  {}",
                edge.kind.as_str(),
                other,
                edge.weight,
                other_content
            );
        }
    }
    Ok(0)
}

fn cmd_grep(args: &[String]) -> io::Result<i32> {
    let p = parse_args(args, &[], &[])?;
    let pattern = p.positional.join(" ").to_lowercase();
    if pattern.is_empty() {
        eprintln!("rem: usage: rem grep <pattern...>");
        return Ok(2);
    }
    let store = open_store()?;
    let mut nodes: Vec<_> = store.graph.nodes.values().collect();
    nodes.sort_by(|a, b| a.id.cmp(&b.id));
    let mut matched = 0;
    for node in nodes {
        let haystack =
            format!("{} {} {}", node.id, node.kind.as_str(), node.content).to_lowercase();
        if haystack.contains(&pattern) {
            println!(
                "{}\t{}/{}\t{}",
                node.id,
                node.kind.as_str(),
                node.status.as_str(),
                node.content
            );
            matched += 1;
        }
    }
    Ok(if matched == 0 { 1 } else { 0 })
}

fn cmd_recent(args: &[String]) -> io::Result<i32> {
    let p = parse_args(args, &["n"], &[])?;
    let n: usize = match p.get("n").map(str::parse).transpose() {
        Ok(n) => n.unwrap_or(10),
        Err(_) => return Err(bad_input("--n wants a number".into())),
    };
    let store = open_store()?;
    let now = store::now();
    let mut nodes: Vec<_> = store.graph.nodes.values().collect();
    nodes.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    for node in nodes.into_iter().take(n) {
        println!(
            "{:>6}  {:<11} {:<10} {:<36} {}",
            ago(now, node.created_at),
            node.status.as_str(),
            node.kind.as_str(),
            node.id,
            trunc(&node.content, 70)
        );
    }
    Ok(0)
}

fn cmd_recall(args: &[String]) -> io::Result<i32> {
    let p = parse_args(args, &["k"], &["dry"])?;
    let query = p.positional.join(" ");
    if query.trim().is_empty() {
        eprintln!("rem: usage: rem recall <query...>");
        return Ok(2);
    }
    let k: usize = match p.get("k").map(str::parse).transpose() {
        Ok(k) => k.unwrap_or(8),
        Err(_) => return Err(bad_input("--k wants a number".into())),
    };
    let mut store = open_store()?;
    let now = store::now();
    let results = recall::recall(&mut store, &query, k, p.bools.contains("dry"), now)?;
    if results.is_empty() {
        eprintln!("rem: no results for '{query}'");
        return Ok(1);
    }
    for result in &results {
        let node = &store.graph.nodes[&result.id];
        println!(
            "{:5.3}  {:<10} {:<11} {}",
            result.score,
            node.kind.as_str(),
            node.status.as_str(),
            result.id
        );
        println!("       {}", node.content);
        if let Some(trail) = &result.trail {
            println!("       via {trail}");
        }
    }
    Ok(0)
}

fn cmd_why(args: &[String]) -> io::Result<i32> {
    let p = parse_args(args, &[], &[])?;
    let Some(id) = p.positional.first() else {
        eprintln!("rem: usage: rem why <id>");
        return Ok(2);
    };
    let store = open_store()?;
    if !store.graph.nodes.contains_key(id) {
        eprintln!("rem: no node '{id}'");
        return Ok(1);
    }
    let mut visited = HashSet::new();
    print_why(&store.graph, id, 0, "", &mut visited);
    Ok(0)
}

fn print_why(graph: &Graph, id: &str, depth: usize, label: &str, visited: &mut HashSet<String>) {
    let indent = "  ".repeat(depth);
    let Some(node) = graph.nodes.get(id) else {
        return;
    };
    if !visited.insert(id.to_string()) {
        println!("{indent}{label}{id} (see above)");
        return;
    }
    println!(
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
                print_why(graph, &edge.to, depth + 1, "motivated by: ", visited)
            }
            EdgeType::Supersedes if edge.from == id => {
                print_why(graph, &edge.to, depth + 1, "supersedes: ", visited)
            }
            EdgeType::Supersedes if edge.to == id => {
                print_why(graph, &edge.from, depth + 1, "superseded by: ", visited)
            }
            _ => {}
        }
    }
}

fn cmd_promote(args: &[String]) -> io::Result<i32> {
    let p = parse_args(args, &[], &[])?;
    let Some(id) = p.positional.first() else {
        eprintln!("rem: usage: rem promote <id>");
        return Ok(2);
    };
    let mut store = open_store()?;
    let Some(node) = store.graph.nodes.get(id) else {
        eprintln!("rem: no node '{id}'");
        return Ok(1);
    };
    if node.status != Status::Provisional {
        eprintln!("rem: '{id}' is {}, not provisional", node.status.as_str());
        return Ok(1);
    }
    store.append(&Event::NodePromoted {
        ts: store::now(),
        id: id.clone(),
    })?;
    println!("promoted {id}");
    Ok(0)
}

/// Ingest extractor output: one JSON object per line, tolerant of stray
/// prose and the literal "NONE" the extraction prompt emits when a session
/// contained nothing worth keeping.
fn cmd_ingest(args: &[String]) -> io::Result<i32> {
    #[derive(serde::Deserialize)]
    struct IngestLine {
        #[serde(rename = "type")]
        kind: String,
        content: String,
        #[serde(default)]
        relates_to: Vec<String>,
    }

    let p = parse_args(args, &["project", "session"], &[])?;
    let mut store = open_store()?;
    let mut count = 0usize;
    for line in io::stdin().lock().lines() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() || line == "NONE" {
            continue;
        }
        let parsed: IngestLine = match serde_json::from_str(line) {
            Ok(parsed) => parsed,
            Err(_) => {
                eprintln!("rem: ingest: skipping non-JSON line: {}", trunc(line, 80));
                continue;
            }
        };
        let Some(kind) = NodeType::parse(&parsed.kind) else {
            eprintln!("rem: ingest: skipping unknown type '{}'", parsed.kind);
            continue;
        };
        let content = parsed.content.trim().to_string();
        if content.is_empty() {
            continue;
        }
        let now = store::now();
        let id = unique_id(&store.graph, &content);
        let node = Node {
            id: id.clone(),
            kind,
            content,
            strength: 0.4,
            stability: decay::INITIAL_STABILITY_DAYS,
            last_activated: now,
            created_at: now,
            provenance: Provenance {
                session: p.get("session").map(str::to_string),
                project: p.get("project").map(str::to_string),
            },
            status: Status::Provisional,
        };
        store.append(&Event::NodeCreated { ts: now, node })?;
        for target in &parsed.relates_to {
            if store.graph.nodes.contains_key(target) {
                store.append(&Event::EdgeCreated {
                    ts: now,
                    edge: new_edge(&id, EdgeType::AppliesTo, target, 1.0, now),
                })?;
            } else {
                eprintln!("rem: ingest: '{id}' relates_to unknown node '{target}', skipping edge");
            }
        }
        println!("{id}");
        count += 1;
    }
    eprintln!("rem: ingested {count} node(s)");
    Ok(0)
}

fn cmd_compact() -> io::Result<i32> {
    let mut store = open_store()?;
    store.compact(store::now())?;
    println!(
        "compacted: {} nodes, {} edges",
        store.graph.nodes.len(),
        store.graph.edges.len()
    );
    Ok(0)
}

fn slugify(content: &str) -> String {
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

fn unique_id(graph: &Graph, content: &str) -> String {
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

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

fn trunc(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

fn ago(now: i64, ts: i64) -> String {
    let secs = (now - ts).max(0);
    if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}
