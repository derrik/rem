use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_store() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rem-cli-test-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn rem(dir: &PathBuf, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rem"))
        .args(args)
        .env("REM_DIR", dir)
        .env("REM_NO_SEM", "1") // hermetic: keyword fallback, no sem subprocess
        .output()
        .unwrap()
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn add_show_grep_recent() {
    let dir = temp_store();
    let out = ok(&rem(
        &dir,
        &[
            "add",
            "decision",
            "Use JSONL for the event log",
            "--id",
            "use-jsonl",
        ],
    ));
    assert_eq!(out.trim(), "use-jsonl");

    let out = ok(&rem(&dir, &["show", "use-jsonl"]));
    assert!(out.contains("Use JSONL for the event log"));
    assert!(out.contains("active"));

    let out = ok(&rem(&dir, &["grep", "jsonl"]));
    assert!(out.contains("use-jsonl"));

    let out = ok(&rem(&dir, &["recent"]));
    assert!(out.contains("use-jsonl"));
}

#[test]
fn recall_traverses_edges_with_why_trail() {
    let dir = temp_store();
    ok(&rem(
        &dir,
        &[
            "add",
            "constraint",
            "Zero heavy dependencies allowed in rem",
            "--id",
            "no-heavy-deps",
        ],
    ));
    ok(&rem(
        &dir,
        &[
            "add",
            "decision",
            "Use std HashMap instead of petgraph for the graph",
            "--id",
            "std-hashmap",
            "--edge",
            "motivated_by:no-heavy-deps",
        ],
    ));

    let out = ok(&rem(
        &dir,
        &["recall", "petgraph hashmap graph", "--k", "5"],
    ));
    assert!(out.contains("std-hashmap"), "entry node found: {out}");
    assert!(
        out.contains("no-heavy-deps"),
        "activation spread across the edge: {out}"
    );
    assert!(
        out.contains("via std-hashmap —motivated_by→ no-heavy-deps"),
        "why-trail rendered: {out}"
    );
}

#[test]
fn supersession_prefers_current_but_keeps_history() {
    let dir = temp_store();
    ok(&rem(
        &dir,
        &[
            "add",
            "decision",
            "Store embeddings in sqlite",
            "--id",
            "emb-sqlite",
        ],
    ));
    ok(&rem(
        &dir,
        &[
            "add",
            "decision",
            "Delegate embeddings to sem entirely",
            "--id",
            "emb-sem",
            "--supersedes",
            "emb-sqlite",
        ],
    ));

    let out = ok(&rem(&dir, &["show", "emb-sqlite"]));
    assert!(out.contains("superseded"));

    let out = ok(&rem(&dir, &["why", "emb-sem"]));
    assert!(out.contains("supersedes: emb-sqlite"));
}

#[test]
fn compact_preserves_data_across_cli_invocations() {
    let dir = temp_store();
    ok(&rem(
        &dir,
        &[
            "add",
            "preference",
            "Prefer rg over grep",
            "--id",
            "prefer-rg",
        ],
    ));
    ok(&rem(
        &dir,
        &[
            "add",
            "preference",
            "Prefer fd over find",
            "--id",
            "prefer-fd",
        ],
    ));
    ok(&rem(&dir, &["compact"]));
    ok(&rem(
        &dir,
        &[
            "add",
            "preference",
            "Prefer sem for semantic search",
            "--id",
            "prefer-sem",
        ],
    ));

    assert!(dir.join("snapshot.json").exists());
    for id in ["prefer-rg", "prefer-fd", "prefer-sem"] {
        ok(&rem(&dir, &["show", id]));
    }
}

#[test]
fn ingest_reads_extractor_jsonl_and_promote_activates() {
    let dir = temp_store();
    let mut child = Command::new(env!("CARGO_BIN_EXE_rem"))
        .args(["ingest", "--session", "s1", "--project", "/tmp/proj"])
        .env("REM_DIR", &dir)
        .env("REM_NO_SEM", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            b"{\"type\":\"preference\",\"content\":\"Prefers rg over grep for searching\"}\n\
              NONE\n\
              stray extractor prose that is not JSON\n",
        )
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let id = ok(&out).trim().to_string();
    assert!(!id.is_empty());

    let shown = ok(&rem(&dir, &["show", &id]));
    assert!(shown.contains("provisional"));
    assert!(shown.contains("session=s1"));

    ok(&rem(&dir, &["promote", &id]));
    let shown = ok(&rem(&dir, &["show", &id]));
    assert!(shown.contains("active"));
}

#[test]
fn usage_log_records_operations() {
    let dir = temp_store();
    ok(&rem(
        &dir,
        &[
            "add",
            "decision",
            "Track usage in a simple log",
            "--id",
            "usage-node",
        ],
    ));
    ok(&rem(&dir, &["recall", "usage log", "--k", "3"]));
    ok(&rem(&dir, &["why", "usage-node"]));

    let log = std::fs::read_to_string(dir.join("usage.log")).unwrap();
    assert!(log.contains("\tadd\tusage-node"), "{log}");
    assert!(log.contains("\trecall\tresults="), "{log}");
    assert!(log.contains("\twhy\tusage-node"), "{log}");
    for line in log.lines() {
        assert!(
            line.starts_with("20") && line.contains("T") && line.contains("Z\t"),
            "ISO-timestamped line: {line}"
        );
    }
}
