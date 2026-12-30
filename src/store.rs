use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::event::Event;
use crate::graph::Graph;
use crate::types::{Edge, Node};

const LOG_NAME: &str = "events.jsonl";
const SNAPSHOT_NAME: &str = "snapshot.json";

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    saved_at: i64,
    /// Rotated log files folded into this snapshot. A crash between writing
    /// the snapshot and deleting them must not replay their events twice.
    #[serde(default)]
    folded: Vec<String>,
    nodes: Vec<Node>,
    edges: Vec<Edge>,
}

/// Single compactor, many appenders (see DESIGN.md "Concurrency model").
/// Appenders hold the lock file shared; only compaction takes it exclusive.
pub struct Store {
    pub dir: PathBuf,
    pub graph: Graph,
    log_offset: u64,
    /// The files `graph` was read from; None if there was none. They stay open
    /// because a deleted file's inode number can go to the next new file, but
    /// not while someone still has the old one open.
    snapshot: Option<File>,
    log: Option<File>,
}

impl Store {
    pub fn default_dir() -> PathBuf {
        if let Ok(dir) = std::env::var("REM_DIR") {
            return PathBuf::from(dir);
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        Path::new(&home).join(".rem")
    }

    pub fn open(dir: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        let mut graph = Graph::default();
        let mut folded = Vec::new();
        let snapshot = open_existing(&dir.join(SNAPSHOT_NAME))?;
        if let Some(mut file) = snapshot.as_ref() {
            let mut data = String::new();
            file.read_to_string(&mut data)?;
            let snap: Snapshot = serde_json::from_str(&data).map_err(invalid)?;
            folded = snap.folded;
            for node in snap.nodes {
                graph.insert_node(node);
            }
            for edge in snap.edges {
                graph.insert_edge(edge);
            }
        }
        // Crash recovery: replay rotated logs a compactor never folded in;
        // clean up ones it did.
        for path in rotated_logs(&dir)? {
            let name = file_name(&path);
            if folded.iter().any(|f| f == &name) {
                let _ = fs::remove_file(&path);
            } else {
                replay_file(&mut graph, &File::open(&path)?, &path, 0)?;
            }
        }
        let log_path = dir.join(LOG_NAME);
        let log = open_existing(&log_path)?;
        let log_offset = match &log {
            Some(file) => replay_file(&mut graph, file, &log_path, 0)?,
            None => 0,
        };
        Ok(Self {
            dir,
            graph,
            log_offset,
            snapshot,
            log,
        })
    }

    fn log_path(&self) -> PathBuf {
        self.dir.join(LOG_NAME)
    }

    fn lock_file(&self) -> io::Result<File> {
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(self.dir.join("lock"))
    }

    /// Append one event, then apply it (plus any concurrent appends) to the
    /// in-memory graph. The shared lock never blocks other appenders, only a
    /// running compaction.
    pub fn append(&mut self, event: &Event) -> io::Result<()> {
        let mut line = serde_json::to_string(event).map_err(invalid)?;
        line.push('\n');
        let lock = self.lock_file()?;
        lock.lock_shared()?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path())?;
        // One write() syscall per event is the concurrency invariant:
        // O_APPEND makes it atomic, so concurrent appenders cannot
        // interleave mid-line. write_all could split across syscalls.
        let written = (&file).write(line.as_bytes())?;
        if written != line.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short append to events.jsonl",
            ));
        }
        drop(file);
        drop(lock);
        self.refresh()
    }

    /// Catch up with events other processes appended. If the snapshot or the
    /// log is not the file we read, someone compacted: reload.
    pub fn refresh(&mut self) -> io::Result<()> {
        let path = self.log_path();
        let log = open_existing(&path)?;
        let snapshot = open_existing(&self.dir.join(SNAPSHOT_NAME))?;
        if !same_file(&self.snapshot, &snapshot)? || !same_file(&self.log, &log)? {
            return self.reload();
        }
        if let Some(file) = &log {
            if file.metadata()?.len() < self.log_offset {
                return self.reload();
            }
            self.log_offset += replay_file(&mut self.graph, file, &path, self.log_offset)?;
        }
        Ok(())
    }

    fn reload(&mut self) -> io::Result<()> {
        *self = Self::open(self.dir.clone())?;
        Ok(())
    }

    /// Compact snapshot + log into a fresh snapshot. Rotate, never truncate:
    /// events appended mid-compaction must survive. The exclusive lock
    /// quiesces appenders for the duration.
    pub fn compact(&mut self, now: i64) -> io::Result<()> {
        let lock = self.lock_file()?;
        lock.lock()?;
        // What this graph lacks is lost once the snapshot is replaced and the
        // rotated logs are gone, so read everything again under the lock. That
        // covers leftover rotated logs (from a crashed compaction) too; fold
        // and remove them as well.
        self.reload()?;
        let mut folded: Vec<String> = rotated_logs(&self.dir)?
            .iter()
            .map(|p| file_name(p))
            .collect();
        let log = self.log_path();
        if log.exists() {
            let name = format!("events.{now}.{}.rotated.jsonl", std::process::id());
            fs::rename(&log, self.dir.join(&name))?;
            folded.push(name);
        }
        let mut nodes: Vec<Node> = self.graph.nodes.values().cloned().collect();
        nodes.sort_by(|a, b| a.id.cmp(&b.id));
        let mut edges: Vec<Edge> = self.graph.edges.values().cloned().collect();
        edges.sort_by(|a, b| a.id.cmp(&b.id));
        let snapshot = Snapshot {
            saved_at: now,
            folded: folded.clone(),
            nodes,
            edges,
        };
        let tmp = self.dir.join("snapshot.json.tmp");
        fs::write(
            &tmp,
            serde_json::to_string_pretty(&snapshot).map_err(invalid)?,
        )?;
        fs::rename(&tmp, self.dir.join(SNAPSHOT_NAME))?;
        for name in &folded {
            let _ = fs::remove_file(self.dir.join(name));
        }
        self.log_offset = 0;
        self.log = None;
        self.snapshot = open_existing(&self.dir.join(SNAPSHOT_NAME))?;
        Ok(())
    }
}

fn invalid(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

fn open_existing(path: &Path) -> io::Result<Option<File>> {
    match File::open(path) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn same_file(a: &Option<File>, b: &Option<File>) -> io::Result<bool> {
    Ok(match (a, b) {
        (Some(a), Some(b)) => {
            let (a, b) = (a.metadata()?, b.metadata()?);
            (a.dev(), a.ino()) == (b.dev(), b.ino())
        }
        (None, None) => true,
        _ => false,
    })
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

fn rotated_logs(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let name = file_name(&path);
        if name.starts_with("events.") && name.ends_with(".rotated.jsonl") {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

/// Replay complete lines from `offset`; returns bytes consumed. A trailing
/// line without '\n' is a concurrent append still in flight — left for the
/// next refresh. Malformed lines warn and skip: one corrupt line must not
/// brick the whole memory.
fn replay_file(graph: &mut Graph, mut file: &File, path: &Path, offset: u64) -> io::Result<u64> {
    file.seek(SeekFrom::Start(offset))?;
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    let mut consumed = 0usize;
    let mut start = 0usize;
    while let Some(nl) = data[start..].iter().position(|&b| b == b'\n') {
        let end = start + nl;
        let line = String::from_utf8_lossy(&data[start..end]);
        consumed = end + 1;
        start = end + 1;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Event>(line) {
            Ok(event) => graph.apply(&event),
            Err(e) => eprintln!(
                "rem: warning: skipping malformed event in {}: {e}",
                path.display()
            ),
        }
    }
    Ok(consumed as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{new_edge, EdgeType, NodeType, Provenance, Status};
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rem-store-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn node(id: &str, ts: i64) -> Node {
        Node {
            id: id.into(),
            kind: NodeType::Decision,
            content: format!("content of {id}"),
            strength: 0.6,
            stability: 7.0,
            last_activated: ts,
            created_at: ts,
            reviewed_at: None,
            provenance: Provenance::default(),
            status: Status::Active,
        }
    }

    #[test]
    fn roundtrip_reopen() {
        let dir = temp_dir();
        let mut s = Store::open(dir.clone()).unwrap();
        s.append(&Event::NodeCreated {
            ts: 1,
            node: node("a", 1),
        })
        .unwrap();
        s.append(&Event::NodeCreated {
            ts: 2,
            node: node("b", 2),
        })
        .unwrap();
        s.append(&Event::EdgeCreated {
            ts: 3,
            edge: new_edge("a", EdgeType::MotivatedBy, "b", 1.0, 3),
        })
        .unwrap();

        let reopened = Store::open(dir).unwrap();
        assert_eq!(reopened.graph.nodes, s.graph.nodes);
        assert_eq!(reopened.graph.edges, s.graph.edges);
    }

    #[test]
    fn compact_then_append_preserves_everything() {
        let dir = temp_dir();
        let mut s = Store::open(dir.clone()).unwrap();
        s.append(&Event::NodeCreated {
            ts: 1,
            node: node("a", 1),
        })
        .unwrap();
        s.append(&Event::NodeCreated {
            ts: 2,
            node: node("b", 2),
        })
        .unwrap();
        s.compact(100).unwrap();

        assert!(!dir.join(LOG_NAME).exists(), "log rotated away");
        assert!(dir.join("snapshot.json").exists());
        assert!(
            rotated_logs(&dir).unwrap().is_empty(),
            "rotated logs cleaned up"
        );

        s.append(&Event::NodeCreated {
            ts: 3,
            node: node("c", 3),
        })
        .unwrap();
        let reopened = Store::open(dir).unwrap();
        assert_eq!(reopened.graph.nodes.len(), 3);
    }

    #[test]
    fn stale_reader_detects_compaction() {
        let dir = temp_dir();
        let mut writer = Store::open(dir.clone()).unwrap();
        let mut reader = Store::open(dir).unwrap();

        writer
            .append(&Event::NodeCreated {
                ts: 1,
                node: node("a", 1),
            })
            .unwrap();
        reader.refresh().unwrap();
        assert_eq!(reader.graph.nodes.len(), 1);

        writer
            .append(&Event::NodeCreated {
                ts: 2,
                node: node("b", 2),
            })
            .unwrap();
        writer.compact(50).unwrap();
        writer
            .append(&Event::NodeCreated {
                ts: 3,
                node: node("c", 3),
            })
            .unwrap();

        reader.refresh().unwrap();
        assert_eq!(
            reader.graph.nodes.len(),
            3,
            "reader reloads across compaction"
        );
    }

    fn add(s: &mut Store, id: &str) {
        s.append(&Event::NodeCreated {
            ts: 1,
            node: node(id, 1),
        })
        .unwrap();
    }

    #[test]
    fn reader_from_before_the_first_log_detects_compaction() {
        let dir = temp_dir();
        let mut reader = Store::open(dir.clone()).unwrap();
        let mut writer = Store::open(dir).unwrap();
        add(&mut writer, "a");
        writer.compact(50).unwrap();
        reader.refresh().unwrap();
        assert_eq!(reader.graph.nodes.len(), 1, "only the snapshot has it");
        add(&mut writer, "b");
        reader.refresh().unwrap();
        assert_eq!(reader.graph.nodes.len(), 2);
    }

    #[test]
    fn reader_detects_every_compaction() {
        let dir = temp_dir();
        let mut reader = Store::open(dir.clone()).unwrap();
        let mut writer = Store::open(dir).unwrap();
        for i in 1..=20 {
            add(&mut writer, &format!("n{i}"));
            if i % 3 != 0 {
                writer.compact(i).unwrap();
            }
            if i % 2 == 0 {
                reader.refresh().unwrap();
                assert_eq!(reader.graph.nodes.len(), i as usize);
            }
        }
    }

    #[test]
    fn compaction_by_a_stale_store_loses_nothing() {
        let dir = temp_dir();
        let mut stale = Store::open(dir.clone()).unwrap();
        let mut writer = Store::open(dir.clone()).unwrap();
        add(&mut writer, "a");
        writer.compact(50).unwrap();
        add(&mut writer, "b");
        stale.compact(60).unwrap();
        assert_eq!(Store::open(dir).unwrap().graph.nodes.len(), 2);
    }

    #[test]
    fn compaction_folds_logs_that_a_crashed_one_left() {
        let dir = temp_dir();
        let mut stale = Store::open(dir.clone()).unwrap();
        add(&mut Store::open(dir.clone()).unwrap(), "a");
        // A compactor that rotated the log and died before it wrote the snapshot.
        fs::rename(dir.join(LOG_NAME), dir.join("events.1.1.rotated.jsonl")).unwrap();
        stale.compact(60).unwrap();
        assert_eq!(Store::open(dir).unwrap().graph.nodes.len(), 1);
    }

    #[test]
    fn concurrent_appends_do_not_interleave() {
        let dir = temp_dir();
        Store::open(dir.clone()).unwrap();

        let threads: Vec<_> = (0..8)
            .map(|t| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    let mut s = Store::open(dir).unwrap();
                    for i in 0..25 {
                        let id = format!("t{t}-n{i}");
                        s.append(&Event::NodeCreated {
                            ts: 1,
                            node: node(&id, 1),
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }

        let s = Store::open(dir).unwrap();
        assert_eq!(
            s.graph.nodes.len(),
            200,
            "every appended event survives intact"
        );
    }
}
