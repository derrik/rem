use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_store() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rem-consolidate-test-{}-{}",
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
        .env("REM_NO_SEM", "1")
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

/// Seed a store with two provisional nodes (one good, one junk), two
/// repetitive active preferences, and an established decision, then return
/// the canned "LLM output" exercising all four actions plus invalid ones.
fn seed(dir: &PathBuf) -> String {
    for (args, _) in [
        (
            vec![
                "add",
                "preference",
                "User rejected adding tokio, std threads suffice",
                "--id",
                "rejected-tokio",
            ],
            (),
        ),
        (
            vec![
                "add",
                "preference",
                "User rejected adding clap, hand-rolled args suffice",
                "--id",
                "rejected-clap",
            ],
            (),
        ),
        (
            vec![
                "add",
                "decision",
                "Config lives in a single TOML file",
                "--id",
                "config-toml",
            ],
            (),
        ),
        (
            vec![
                "add",
                "constraint",
                "Config must be split per-environment",
                "--id",
                "config-split",
                "--provisional",
            ],
            (),
        ),
        (
            vec![
                "add",
                "entity",
                "something vague about stuff",
                "--id",
                "vague-junk",
                "--provisional",
            ],
            (),
        ),
    ] {
        ok(&rem(dir, &args));
    }

    let actions = concat!(
        "{\"action\":\"promote\",\"id\":\"config-split\"}\n",
        "{\"action\":\"discard\",\"id\":\"vague-junk\"}\n",
        "{\"action\":\"merge\",\"ids\":[\"rejected-tokio\",\"rejected-clap\"],\"type\":\"preference\",",
        "\"content\":\"Prefers zero-dependency std-only solutions; has rejected tokio and clap when std sufficed\"}\n",
        "{\"action\":\"contradict\",\"id\":\"config-split\",\"with\":\"config-toml\"}\n",
        // Everything below must be rejected, not applied.
        "{\"action\":\"promote\",\"id\":\"hallucinated-node\"}\n",
        "{\"action\":\"discard\",\"id\":\"config-toml\"}\n",
    );
    let path = dir.join("canned-actions.jsonl");
    std::fs::write(&path, actions).unwrap();
    format!("cat '{}'", path.display())
}

#[test]
fn consolidate_applies_validated_actions_and_compacts() {
    let dir = temp_store();
    let llm = seed(&dir);

    let out = ok(&rem(&dir, &["consolidate", "--llm", &llm]));
    assert!(out.contains("promote config-split"), "{out}");
    assert!(out.contains("discard vague-junk"), "{out}");
    assert!(
        out.contains("merge rejected-tokio + rejected-clap ->"),
        "{out}"
    );
    assert!(
        out.contains("contradiction flagged: config-split ⚡ config-toml"),
        "{out}"
    );
    assert!(out.contains("rejected: promote hallucinated-node"), "{out}");
    assert!(out.contains("rejected: discard config-toml"), "{out}");
    assert!(out.contains("applied 4 action(s), rejected 2"), "{out}");
    assert!(out.contains("compacted:"), "{out}");
    assert!(dir.join("snapshot.json").exists());
    assert!(
        !dir.join("events.jsonl").exists(),
        "log folded into snapshot"
    );

    // Promotion, discard, and merge all landed in the graph.
    assert!(ok(&rem(&dir, &["show", "config-split"])).contains("active"));
    assert!(ok(&rem(&dir, &["show", "vague-junk"])).contains("superseded"));
    assert!(ok(&rem(&dir, &["show", "rejected-tokio"])).contains("superseded"));
    let merged = ok(&rem(&dir, &["grep", "zero-dependency std-only"]));
    let merged_id = merged.split('\t').next().unwrap().trim().to_string();
    let why = ok(&rem(&dir, &["why", &merged_id]));
    assert!(why.contains("supersedes: rejected-tokio"), "{why}");
    assert!(why.contains("supersedes: rejected-clap"), "{why}");
    // The contradicts edge is visible on the established node.
    assert!(ok(&rem(&dir, &["show", "config-toml"])).contains("contradicts"));
}

#[test]
fn consolidate_dry_run_changes_nothing() {
    let dir = temp_store();
    let llm = seed(&dir);

    let out = ok(&rem(&dir, &["consolidate", "--dry", "--llm", &llm]));
    assert!(out.contains("proposed: promote config-split"), "{out}");
    assert!(
        out.contains("dry run: 4 action(s) would apply, 2 rejected"),
        "{out}"
    );

    assert!(ok(&rem(&dir, &["show", "config-split"])).contains("provisional"));
    assert!(ok(&rem(&dir, &["show", "vague-junk"])).contains("provisional"));
    assert!(
        dir.join("events.jsonl").exists(),
        "no compaction on dry run"
    );
}

#[test]
fn consolidate_with_no_actions_still_compacts() {
    let dir = temp_store();
    ok(&rem(
        &dir,
        &["add", "decision", "Something recent", "--id", "recent-node"],
    ));

    let out = ok(&rem(&dir, &["consolidate", "--llm", "echo NONE"]));
    assert!(out.contains("applied 0 action(s)"), "{out}");
    assert!(out.contains("compacted:"), "{out}");
    assert!(!dir.join("events.jsonl").exists());
    assert!(ok(&rem(&dir, &["show", "recent-node"])).contains("active"));
}

/// Ingest `n` provisional nodes with ids that sort in creation order.
fn seed_backlog(dir: &PathBuf, n: usize) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rem"))
        .arg("ingest")
        .env("REM_DIR", dir)
        .env("REM_NO_SEM", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for i in 0..n {
        writeln!(stdin, r#"{{"type":"decision","content":"backlog{i:03}"}}"#).unwrap();
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

/// Run consolidate with an LLM that leaves everything alone; return the
/// command's output and the prompt the LLM was shown.
fn consolidate_leaving_all(dir: &PathBuf, extra: &[&str]) -> (String, String) {
    let prompt = dir.join("prompt.txt");
    let llm = format!("cat > '{}'; echo NONE", prompt.display());
    let mut args = vec!["consolidate", "--llm", &llm];
    args.extend(extra);
    let out = ok(&rem(dir, &args));
    (out, std::fs::read_to_string(&prompt).unwrap())
}

#[test]
fn nodes_left_alone_do_not_block_newer_ones_from_review() {
    let dir = temp_store();
    seed_backlog(&dir, 101);

    let (out, first) = consolidate_leaving_all(&dir, &[]);
    assert!(first.contains("backlog000") && first.contains("backlog099"));
    assert!(!first.contains("backlog100"), "over the per-run cap");
    assert!(
        out.contains("1 node(s) still waiting for a first review"),
        "{out}"
    );

    let (out, second) = consolidate_leaving_all(&dir, &[]);
    assert!(
        second.contains("backlog100"),
        "a node that never had a turn goes ahead of ones already reviewed"
    );
    assert!(
        !out.contains("run again"),
        "everything has had a turn: {out}"
    );
}

#[test]
fn dry_and_failed_runs_do_not_count_as_review() {
    let dir = temp_store();
    seed_backlog(&dir, 101);

    consolidate_leaving_all(&dir, &["--dry"]);
    assert!(
        !rem(&dir, &["consolidate", "--llm", "cat >/dev/null; false"])
            .status
            .success()
    );

    let (_, prompt) = consolidate_leaving_all(&dir, &[]);
    assert!(prompt.contains("backlog000"));
    assert!(!prompt.contains("backlog100"));
}

/// Run consolidate with an LLM that records being called and answers with
/// `answer`; return the output and whether the LLM ran.
fn consolidate_watching_llm(dir: &PathBuf, answer: &str, extra: &[&str]) -> (String, bool) {
    let called = dir.join("llm-called");
    let _ = std::fs::remove_file(&called);
    let llm = format!(
        "cat >/dev/null; touch '{}'; echo '{answer}'",
        called.display()
    );
    let mut args = vec!["consolidate", "--llm", &llm];
    args.extend(extra);
    let out = ok(&rem(dir, &args));
    (out, called.exists())
}

#[test]
fn llm_is_skipped_until_something_new_arrives() {
    let dir = temp_store();
    seed_backlog(&dir, 2);
    ok(&rem(
        &dir,
        &["add", "decision", "Explicit", "--id", "first"],
    ));

    let (out, called) = consolidate_watching_llm(&dir, "NONE", &[]);
    assert!(called);
    assert!(out.contains("all caught up"), "{out}");

    let (out, called) = consolidate_watching_llm(&dir, "NONE", &[]);
    assert!(!called, "everything was already reviewed: {out}");
    assert!(out.contains("nothing new to review"), "{out}");

    let (_, called) = consolidate_watching_llm(&dir, "NONE", &["--force"]);
    assert!(called, "--force reviews again anyway");

    // Explicit records are new too: they can merge with or contradict others.
    ok(&rem(&dir, &["add", "decision", "Later", "--id", "second"]));
    let (_, called) = consolidate_watching_llm(&dir, "NONE", &[]);
    assert!(called);
}

#[test]
fn consolidations_own_output_is_not_new_material() {
    let dir = temp_store();
    seed_backlog(&dir, 3);
    let merge = r#"{"action":"merge","ids":["backlog000","backlog001"],"type":"decision","content":"Merged"}"#;
    let (out, _) = consolidate_watching_llm(&dir, merge, &[]);
    assert!(out.contains("applied 1 action(s)"), "{out}");

    let (out, called) = consolidate_watching_llm(&dir, "NONE", &[]);
    assert!(!called, "the merged node needs no review: {out}");
}
