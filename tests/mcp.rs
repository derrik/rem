use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::{json, Value};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_store() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rem-mcp-test-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Server {
    fn start(dir: &PathBuf) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rem"))
            .arg("serve")
            .env("REM_DIR", dir)
            .env("REM_NO_SEM", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut server = Server {
            child,
            stdin,
            stdout,
        };
        // MCP handshake.
        let resp = server.request(json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}
        }));
        assert_eq!(resp["result"]["serverInfo"]["name"], "rem");
        server.notify(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        server
    }

    fn notify(&mut self, msg: Value) {
        writeln!(self.stdin, "{msg}").unwrap();
    }

    fn request(&mut self, msg: Value) -> Value {
        writeln!(self.stdin, "{msg}").unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn call(&mut self, id: u64, tool: &str, arguments: Value) -> (String, bool) {
        let resp = self.request(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}
        }));
        let result = &resp["result"];
        let text = result["content"][0]["text"].as_str().unwrap().to_string();
        (text, result["isError"].as_bool().unwrap())
    }

    fn shutdown(mut self) {
        drop(self.stdin);
        self.child.wait().unwrap();
    }
}

#[test]
fn initialize_and_list_tools() {
    let dir = temp_store();
    let mut server = Server::start(&dir);
    let resp = server.request(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
    let names: Vec<&str> = resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["memory_recall", "memory_why", "memory_record"]);

    let resp = server.request(json!({"jsonrpc": "2.0", "id": 2, "method": "nonexistent/method"}));
    assert_eq!(resp["error"]["code"], -32601);
    server.shutdown();
}

#[test]
fn record_recall_why_roundtrip() {
    let dir = temp_store();
    let mut server = Server::start(&dir);

    let (text, is_error) = server.call(
        1,
        "memory_record",
        json!({"type": "constraint", "content": "Zero heavy dependencies allowed in rem", "project": "rem"}),
    );
    assert!(!is_error, "{text}");
    let constraint_id = text.strip_prefix("recorded ").unwrap().trim().to_string();

    let (text, is_error) = server.call(
        2,
        "memory_record",
        json!({
            "type": "decision",
            "content": "Use std HashMap instead of petgraph for the graph",
            "relates_to": [format!("motivated_by:{constraint_id}")]
        }),
    );
    assert!(!is_error, "{text}");
    assert!(!text.contains("note:"), "no skipped edges expected: {text}");
    let decision_id = text.strip_prefix("recorded ").unwrap().trim().to_string();

    let (text, is_error) = server.call(3, "memory_recall", json!({"query": "petgraph hashmap"}));
    assert!(!is_error, "{text}");
    assert!(text.contains(&decision_id), "entry node in results: {text}");
    assert!(
        text.contains(&constraint_id),
        "spread reaches the constraint: {text}"
    );
    assert!(text.contains("via"), "why-trail present: {text}");

    // memory_why resolves both exact ids and plain-English phrases.
    let (text, is_error) = server.call(4, "memory_why", json!({"topic": decision_id}));
    assert!(!is_error, "{text}");
    assert!(
        text.contains(&format!("motivated by: {constraint_id}")),
        "{text}"
    );

    let (text, is_error) = server.call(5, "memory_why", json!({"topic": "petgraph hashmap graph"}));
    assert!(!is_error, "{text}");
    assert!(text.contains(&decision_id), "{text}");

    let (text, is_error) = server.call(
        6,
        "memory_record",
        json!({"type": "opinion", "content": "x"}),
    );
    assert!(is_error, "unknown type must be a tool error: {text}");

    server.shutdown();
}

#[test]
fn record_supersedes_marks_old_node() {
    let dir = temp_store();
    let mut server = Server::start(&dir);

    let (text, _) = server.call(
        1,
        "memory_record",
        json!({"type": "decision", "content": "Store embeddings in sqlite"}),
    );
    let old_id = text.strip_prefix("recorded ").unwrap().trim().to_string();

    let (text, is_error) = server.call(
        2,
        "memory_record",
        json!({
            "type": "decision",
            "content": "Delegate embeddings to sem entirely",
            "relates_to": [format!("supersedes:{old_id}")]
        }),
    );
    assert!(!is_error, "{text}");
    let new_id = text.strip_prefix("recorded ").unwrap().trim().to_string();

    let (text, is_error) = server.call(3, "memory_why", json!({"topic": new_id}));
    assert!(!is_error, "{text}");
    assert!(text.contains(&format!("supersedes: {old_id}")), "{text}");
    assert!(
        text.contains("superseded"),
        "old node marked superseded: {text}"
    );

    server.shutdown();
}
