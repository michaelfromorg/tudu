//! Incremental state management for `tudu`.
//!
//! State is persisted to `.tudu/state.json` so the sync engine can run
//! incrementally: it records each tracked TODO's last-known position and
//! anchor, the provider metadata (ETag, last-seen timestamp) needed for
//! conditional requests and conflict detection, and a per-file content hash
//! used to skip unchanged files on the next run.
//!
//! Writes are atomic (write-temp-then-rename) so a crash mid-write never
//! leaves a partial state file. The schema carries a `version` field; an
//! unknown future version is rejected with an actionable error, and an older
//! supported version is migrated forward.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use xxhash_rust::xxh64;

use crate::anchor::Anchor;
use crate::error::{Result, TuduError};

/// The state schema version this build writes and understands.
pub const STATE_VERSION: u32 = 1;

/// The on-disk state file: a versioned list of per-TODO entries plus the
/// per-file content hashes that drive incremental scanning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateFile {
    /// Schema version. [`STATE_VERSION`] is current; older supported versions
    /// are migrated on load, newer ones are rejected.
    pub version: u32,
    /// Per-TODO mappings (file, line, ref, anchor, provider metadata).
    #[serde(default)]
    pub todos: Vec<TodoEntry>,
    /// `file path -> content hash` for incremental scanning.
    #[serde(default)]
    pub file_hashes: BTreeMap<String, String>,
}

impl Default for StateFile {
    fn default() -> Self {
        Self::new()
    }
}

impl StateFile {
    /// An empty state at the current schema version.
    pub fn new() -> Self {
        Self {
            version: STATE_VERSION,
            todos: Vec::new(),
            file_hashes: BTreeMap::new(),
        }
    }

    /// Loads state from `path`, returning `Ok(None)` when no state exists yet.
    ///
    /// A state file with an unsupported (newer) version is rejected with a
    /// clear error; an older supported version is migrated forward. A
    /// structurally invalid file is a configuration error.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let bytes = fs::read(path).map_err(|source| TuduError::read_file(path, source))?;
        let raw: serde_json::Value = serde_json::from_slice(&bytes).map_err(TuduError::Json)?;
        let version = raw
            .get("version")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| TuduError::config_invalid("state.json is missing the 'version' field"))?
            as u32;

        if version > STATE_VERSION {
            return Err(TuduError::config_invalid(format!(
                "unsupported state version {version}; this tudu supports up to version {STATE_VERSION}"
            )));
        }

        // Older supported versions deserialize with serde defaults filling any
        // fields the older schema lacked, then we bump the version forward.
        let mut state: StateFile = serde_json::from_value(raw).map_err(TuduError::Json)?;
        state.version = STATE_VERSION;
        Ok(Some(state))
    }

    /// Atomically writes the state to `path` (temp-then-rename).
    ///
    /// The temp file lives in the same directory as `path`, so the final
    /// rename is atomic on a single filesystem and a crash mid-write leaves
    /// either the previous complete state or the new one — never a partial
    /// file at `path`.
    pub fn save(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_string_pretty(self).map_err(TuduError::Json)?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|source| TuduError::write_file(parent, source))?;
        }
        let tmp = tmp_path_for(path);
        fs::write(&tmp, json).map_err(|source| TuduError::write_file(&tmp, source))?;
        fs::rename(&tmp, path).map_err(|source| {
            // Best effort: clean up the orphaned temp file.
            let _ = fs::remove_file(&tmp);
            TuduError::write_file(path, source)
        })?;
        Ok(())
    }

    /// Looks up the persisted entry for `(file, ref)`.
    pub fn find(&self, file: &str, reference: &str) -> Option<&TodoEntry> {
        self.todos
            .iter()
            .find(|entry| entry.file == file && entry.reference == reference)
    }

    /// Looks up the persisted entry for `reference` in any file.
    pub fn find_by_ref(&self, reference: &str) -> Option<&TodoEntry> {
        self.todos.iter().find(|entry| entry.reference == reference)
    }

    /// Inserts or replaces the entry for `(file, ref)`.
    pub fn upsert(&mut self, entry: TodoEntry) {
        if let Some(existing) = self
            .todos
            .iter_mut()
            .find(|e| e.file == entry.file && e.reference == entry.reference)
        {
            *existing = entry;
        } else {
            self.todos.push(entry);
        }
    }

    /// Removes the entry for `(file, ref)`, returning it if present.
    pub fn remove(&mut self, file: &str, reference: &str) -> Option<TodoEntry> {
        let position = self
            .todos
            .iter()
            .position(|e| e.file == file && e.reference == reference)?;
        Some(self.todos.remove(position))
    }

    /// Drops entries left behind by TODOs that moved to another file.
    ///
    /// `live` lists the `(file, ref)` pairs present in the current scan. An
    /// entry whose ref is live somewhere, but not in its own file, is stale:
    /// the TODO moved and a fresh entry tracks it at its new path. Entries
    /// whose ref is not live at all are kept; they describe removed TODOs the
    /// reconciler still has to handle.
    pub fn prune_moved(&mut self, live: &[(String, String)]) {
        self.todos.retain(|entry| {
            let ref_is_live = live
                .iter()
                .any(|(_, reference)| *reference == entry.reference);
            !ref_is_live
                || live
                    .iter()
                    .any(|(file, reference)| *file == entry.file && *reference == entry.reference)
        });
    }

    /// Records the current content hash for `file`, used for incremental
    /// scanning on the next run.
    pub fn record_file_hash(&mut self, file: &str, content: &str) {
        self.file_hashes
            .insert(file.to_string(), file_content_hash(content));
    }

    /// Whether `file`'s stored content hash matches `content`, i.e. the file
    /// is unchanged since the last run and may be skipped.
    pub fn file_is_unchanged(&self, file: &str, content: &str) -> bool {
        self.file_hashes.get(file) == Some(&file_content_hash(content))
    }
}

/// One tracked TODO's persisted state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoEntry {
    /// Repository-relative file path.
    pub file: String,
    /// 1-based line number of the TODO at the last run.
    pub line: usize,
    /// The issue reference, e.g. `TASK-123`.
    #[serde(rename = "ref")]
    pub reference: String,
    /// The persisted anchor (context hash + window) for relocation.
    pub anchor: AnchorEntry,
    /// Provider caching ETag, when the provider returned one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// Provider caching `Last-Modified` header, when the provider returned one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    /// ISO-8601 timestamp of the last run that observed this TODO.
    pub last_seen: String,
    /// Last observed TODO comment text, for conflict detection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_todo_text: Option<String>,
    /// Last observed issue title, for conflict detection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_issue_title: Option<String>,
    /// The TODO's own `close_on_delete` attribute, kept so the choice still
    /// applies once the comment is gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_on_delete: Option<bool>,
}

/// The persisted form of an [`Anchor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnchorEntry {
    /// The context hash as a lowercase hex string.
    pub context_hash: String,
    /// `[before, after]` window lines.
    pub window: [u32; 2],
}

impl AnchorEntry {
    /// Builds the persisted form from an in-memory [`Anchor`].
    pub fn from_anchor(anchor: Anchor) -> Self {
        Self {
            context_hash: format!("{:016x}", anchor.context_hash),
            window: [anchor.window.0, anchor.window.1],
        }
    }

    /// Reconstructs the in-memory [`Anchor`], parsing the hex hash.
    ///
    /// Returns `None` when the stored hash is not a valid hex string, so a
    /// corrupt state entry degrades to a lost anchor instead of a panic.
    pub fn to_anchor(&self) -> Option<Anchor> {
        let context_hash = u64::from_str_radix(&self.context_hash, 16).ok()?;
        Some(Anchor {
            context_hash,
            window: (self.window[0], self.window[1]),
        })
    }
}

/// The temp path used by [`StateFile::save`] for the atomic rename.
///
/// Kept deterministic (not random) so a crash leaves at most one recognizable
/// temp file rather than an unbounded set.
fn tmp_path_for(path: &Path) -> PathBuf {
    let mut tmp = path.to_path_buf();
    let mut name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "state.json".to_string());
    name.push_str(".tmp");
    tmp.set_file_name(name);
    tmp
}

/// Computes a content hash for a file, used for incremental scanning.
///
/// The hash is over the file content with `\r\n` normalized to `\n`, so a
/// line-ending-only change does not trigger a rescan.
pub fn file_content_hash(content: &str) -> String {
    let normalized = content.replace("\r\n", "\n");
    format!("{:016x}", xxh64::xxh64(normalized.as_bytes(), 0))
}

/// An incremental scan plan: which files must be rescanned and which may be
/// skipped because their content hash matches the stored state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncrementalPlan {
    /// Files whose stored hash differs (or which are new) — rescan these.
    pub rescan: Vec<PathBuf>,
    /// Files whose stored hash matches — skip these.
    pub skipped: Vec<PathBuf>,
}

/// Plans an incremental scan from the discovered files and the stored hashes.
///
/// `discovered` is `(path, content)` for every file the walker would scan.
/// A file is skipped when its stored hash equals its current hash; otherwise
/// it is rescanned. Files present in state but absent from `discovered` are
/// deleted and are handled by the reconciler, not this planner.
pub fn plan_incremental(
    discovered: &[(PathBuf, String)],
    stored_hashes: &BTreeMap<String, String>,
) -> IncrementalPlan {
    let mut rescan = Vec::new();
    let mut skipped = Vec::new();
    for (path, content) in discovered {
        let key = path.display().to_string();
        let current = file_content_hash(content);
        if stored_hashes.get(&key) == Some(&current) {
            skipped.push(path.clone());
        } else {
            rescan.push(path.clone());
        }
    }
    IncrementalPlan { rescan, skipped }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anchor::DEFAULT_CONTEXT_LINES;

    /// VAL-SYNC-049: a fresh repo produces a state.json with version + todos.
    #[test]
    fn empty_state_has_version_and_todos_array() {
        let state = StateFile::new();
        assert_eq!(state.version, STATE_VERSION);
        assert!(state.todos.is_empty());
    }

    /// VAL-SYNC-049 / VAL-SYNC-060: saving and loading round-trips an empty
    /// (no-TODO) repo state.
    #[test]
    fn empty_state_round_trips() {
        let dir = tempdir();
        let path = dir.join(".tudu/state.json");
        StateFile::new().save(&path).expect("save succeeds");

        assert!(path.exists(), "state.json is created on first run");
        let loaded = StateFile::load(&path)
            .expect("load succeeds")
            .expect("state exists");
        assert_eq!(loaded.version, STATE_VERSION);
        assert!(loaded.todos.is_empty());
    }

    /// VAL-SYNC-050: each tracked TODO is persisted with file, line, ref, and
    /// anchor.
    #[test]
    fn per_todo_mapping_is_persisted() {
        let mut state = StateFile::new();
        let anchor = Anchor::compute("a\nb\n// TODO(TASK-1): x\nc\nd\n", 3, DEFAULT_CONTEXT_LINES);
        state.upsert(TodoEntry {
            file: "src/lib.rs".to_string(),
            line: 3,
            reference: "TASK-1".to_string(),
            anchor: AnchorEntry::from_anchor(anchor),
            etag: None,
            last_modified: None,
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: Some("x".to_string()),
            last_issue_title: Some("x".to_string()),
            close_on_delete: None,
        });

        let dir = tempdir();
        let path = dir.join(".tudu/state.json");
        state.save(&path).expect("save succeeds");
        let loaded = StateFile::load(&path)
            .expect("load succeeds")
            .expect("state exists");

        let entry = loaded
            .find("src/lib.rs", "TASK-1")
            .expect("entry persisted");
        assert_eq!(entry.file, "src/lib.rs");
        assert_eq!(entry.line, 3);
        assert_eq!(entry.reference, "TASK-1");
        let restored = entry.anchor.to_anchor().expect("anchor parses");
        assert_eq!(restored.context_hash, anchor.context_hash);
        assert_eq!(restored.window, anchor.window);
    }

    /// VAL-SYNC-051: provider metadata (etag, last_seen) is cached.
    #[test]
    fn provider_metadata_is_cached() {
        let mut state = StateFile::new();
        state.upsert(TodoEntry {
            file: "src/lib.rs".to_string(),
            line: 3,
            reference: "TASK-1".to_string(),
            anchor: AnchorEntry::from_anchor(Anchor::compute("a\nb\nc\n", 2, 3)),
            etag: Some("W/\"abc\"".to_string()),
            last_modified: Some("Wed, 01 Jan 2025 00:00:00 GMT".to_string()),
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: None,
            last_issue_title: None,
            close_on_delete: None,
        });

        let dir = tempdir();
        let path = dir.join(".tudu/state.json");
        state.save(&path).expect("save succeeds");
        let loaded = StateFile::load(&path)
            .expect("load succeeds")
            .expect("state exists");

        let entry = loaded.find("src/lib.rs", "TASK-1").expect("entry");
        assert_eq!(entry.etag.as_deref(), Some("W/\"abc\""));
        assert_eq!(
            entry.last_modified.as_deref(),
            Some("Wed, 01 Jan 2025 00:00:00 GMT")
        );
        assert_eq!(entry.last_seen, "2025-08-18T00:00:00Z");
    }

    /// VAL-SYNC-052: unchanged files are skipped by the incremental planner.
    #[test]
    fn incremental_scan_skips_unchanged_files() {
        let content = "a\nb\n// TODO: x\nc\nd\n";
        let hash = file_content_hash(content);
        let mut stored = BTreeMap::new();
        stored.insert("src/lib.rs".to_string(), hash);

        let discovered = vec![(PathBuf::from("src/lib.rs"), content.to_string())];
        let plan = plan_incremental(&discovered, &stored);
        assert!(plan.rescan.is_empty());
        assert_eq!(plan.skipped, vec![PathBuf::from("src/lib.rs")]);
    }

    /// VAL-SYNC-053: a changed file triggers a rescan of only that file.
    #[test]
    fn changed_file_triggers_rescan() {
        let a = "a\nb\n// TODO: x\nc\nd\n";
        let b = "a\nb\n// TODO: y\nc\nd\n";
        let mut stored = BTreeMap::new();
        stored.insert("src/a.rs".to_string(), file_content_hash(a));
        stored.insert("src/b.rs".to_string(), file_content_hash(b));

        // Only b.rs changed.
        let b_changed = "a\nb\n// TODO: CHANGED\nc\nd\n";
        let discovered = vec![
            (PathBuf::from("src/a.rs"), a.to_string()),
            (PathBuf::from("src/b.rs"), b_changed.to_string()),
        ];
        let plan = plan_incremental(&discovered, &stored);
        assert_eq!(plan.rescan, vec![PathBuf::from("src/b.rs")]);
        assert_eq!(plan.skipped, vec![PathBuf::from("src/a.rs")]);
    }

    /// VAL-SYNC-052: a line-ending-only change does not trigger a rescan.
    #[test]
    fn line_ending_only_change_is_unchanged() {
        let lf = "a\nb\n// TODO: x\nc\nd\n";
        let crlf = "a\r\nb\r\n// TODO: x\r\nc\r\nd\r\n";
        let mut stored = BTreeMap::new();
        stored.insert("src/lib.rs".to_string(), file_content_hash(lf));
        let plan = plan_incremental(&[(PathBuf::from("src/lib.rs"), crlf.to_string())], &stored);
        assert!(plan.rescan.is_empty(), "{plan:?}");
    }

    /// VAL-SYNC-054: an unknown future version is rejected.
    #[test]
    fn unknown_version_is_rejected() {
        let dir = tempdir();
        let path = dir.join("state.json");
        fs::write(&path, "{\"version\":999,\"todos\":[]}").expect("write");

        let error = StateFile::load(&path).expect_err("must reject");
        let message = error.to_string();
        assert!(
            message.contains("unsupported state version 999"),
            "{message}"
        );
    }

    /// VAL-SYNC-054: the current version loads fine.
    #[test]
    fn current_version_loads() {
        let dir = tempdir();
        let path = dir.join(".tudu/state.json");
        let state = StateFile::new();
        state.save(&path).expect("save");
        let loaded = StateFile::load(&path).expect("load").expect("present");
        assert_eq!(loaded.version, STATE_VERSION);
    }

    /// VAL-SYNC-055: an older supported version migrates forward without
    /// data loss.
    #[test]
    fn older_version_migrates_forward() {
        let dir = tempdir();
        let path = dir.join("state.json");
        // A version-0 state: no file_hashes, a single TODO entry.
        let legacy = r#"{
            "version": 0,
            "todos": [
                {
                    "file": "src/lib.rs",
                    "line": 3,
                    "ref": "TASK-1",
                    "anchor": {"context_hash": "0000000000000001", "window": [3, 3]},
                    "last_seen": "2025-08-18T00:00:00Z"
                }
            ]
        }"#;
        fs::write(&path, legacy).expect("write");

        let loaded = StateFile::load(&path).expect("migrates").expect("present");
        assert_eq!(loaded.version, STATE_VERSION);
        assert_eq!(loaded.todos.len(), 1);
        assert_eq!(loaded.todos[0].reference, "TASK-1");
        // file_hashes defaulted to empty.
        assert!(loaded.file_hashes.is_empty());
    }

    /// VAL-SYNC-055: a state missing the version field is rejected with an
    /// actionable message rather than silently mis-parsed.
    #[test]
    fn missing_version_is_rejected() {
        let dir = tempdir();
        let path = dir.join("state.json");
        fs::write(&path, "{\"todos\":[]}").expect("write");
        let error = StateFile::load(&path).expect_err("must reject");
        assert!(error.to_string().contains("version"), "{}", error);
    }

    /// VAL-SYNC-056: the anchor is persisted and reused for relocation across
    /// runs.
    #[test]
    fn anchor_persisted_and_reused_for_relocation() {
        use crate::anchor::relocate;

        let original = "l1\nl2\nl3\n// TODO(TASK-1): fix\nl5\nl6\nl7\n";
        let n = DEFAULT_CONTEXT_LINES;
        let anchor = Anchor::compute(original, 4, n);

        // Run 1: persist state with the anchor.
        let mut state = StateFile::new();
        state.upsert(TodoEntry {
            file: "src/lib.rs".to_string(),
            line: 4,
            reference: "TASK-1".to_string(),
            anchor: AnchorEntry::from_anchor(anchor),
            etag: None,
            last_modified: None,
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: None,
            last_issue_title: None,
            close_on_delete: None,
        });
        let dir = tempdir();
        let path = dir.join(".tudu/state.json");
        state.save(&path).expect("save");

        // Run 2: load state, shift the file, relocate using the persisted
        // anchor.
        let loaded = StateFile::load(&path).expect("load").expect("present");
        let entry = loaded.find("src/lib.rs", "TASK-1").expect("entry");
        let stored_anchor = entry.anchor.to_anchor().expect("anchor");

        let shifted = "x\ny\nz\nl1\nl2\nl3\n// TODO(TASK-1): fix\nl5\nl6\nl7\n";
        let relocation = relocate(
            Path::new("src/lib.rs"),
            entry.line,
            stored_anchor.context_hash,
            n,
            crate::anchor::DEFAULT_NEARBY_RADIUS,
            Some(shifted),
            &[],
        );
        assert_eq!(relocation.line(), Some(7));
    }

    /// VAL-SYNC-057: a deleted file does not crash; relocation reports a lost
    /// anchor (the reconciler treats it as TODO-removed).
    #[test]
    fn deleted_file_is_handled_gracefully() {
        use crate::anchor::relocate;

        let original = "l1\nl2\nl3\n// TODO(TASK-1): fix\nl5\nl6\nl7\n";
        let anchor = Anchor::compute(original, 4, DEFAULT_CONTEXT_LINES);

        let mut state = StateFile::new();
        state.upsert(TodoEntry {
            file: "src/lib.rs".to_string(),
            line: 4,
            reference: "TASK-1".to_string(),
            anchor: AnchorEntry::from_anchor(anchor),
            etag: None,
            last_modified: None,
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: None,
            last_issue_title: None,
            close_on_delete: None,
        });
        let dir = tempdir();
        let path = dir.join(".tudu/state.json");
        state.save(&path).expect("save");
        let loaded = StateFile::load(&path).expect("load").expect("present");
        let entry = loaded.find("src/lib.rs", "TASK-1").expect("entry");
        let stored = entry.anchor.to_anchor().expect("anchor");

        // The file is gone and there is no fallback candidate.
        let relocation = relocate(
            Path::new("src/lib.rs"),
            entry.line,
            stored.context_hash,
            DEFAULT_CONTEXT_LINES,
            crate::anchor::DEFAULT_NEARBY_RADIUS,
            None,
            &[],
        );
        assert!(relocation.is_lost());
    }

    /// VAL-SYNC-058: state is written atomically (no partial file left, no
    /// lingering temp).
    #[test]
    fn state_is_atomically_written() {
        let dir = tempdir();
        let path = dir.join(".tudu/state.json");
        let tmp = tmp_path_for(&path);
        assert!(!tmp.exists(), "no temp before save");

        StateFile::new().save(&path).expect("save");
        assert!(path.exists(), "state exists after save");
        assert!(!tmp.exists(), "temp is gone after atomic rename");

        // The saved file is complete and parseable.
        let loaded = StateFile::load(&path).expect("load").expect("present");
        assert_eq!(loaded.version, STATE_VERSION);
    }

    /// VAL-SYNC-058: a pre-existing state is replaced atomically; the old
    /// content is never partially overwritten.
    #[test]
    fn save_replaces_existing_state_atomically() {
        let dir = tempdir();
        let path = dir.join(".tudu/state.json");

        let mut first = StateFile::new();
        first.upsert(TodoEntry {
            file: "a.rs".to_string(),
            line: 1,
            reference: "TASK-1".to_string(),
            anchor: AnchorEntry::from_anchor(Anchor::compute("a\nb\nc\n", 2, 3)),
            etag: None,
            last_modified: None,
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: None,
            last_issue_title: None,
            close_on_delete: None,
        });
        first.save(&path).expect("first save");

        let second = StateFile::new();
        second.save(&path).expect("second save");

        let loaded = StateFile::load(&path).expect("load").expect("present");
        assert!(loaded.todos.is_empty(), "second save replaced the first");
    }

    /// VAL-SYNC-059: last_seen and the last-observed text/title are persisted
    /// for conflict detection.
    #[test]
    fn last_seen_is_persisted_for_conflict_detection() {
        let mut state = StateFile::new();
        state.upsert(TodoEntry {
            file: "src/lib.rs".to_string(),
            line: 3,
            reference: "TASK-1".to_string(),
            anchor: AnchorEntry::from_anchor(Anchor::compute("a\nb\nc\n", 2, 3)),
            etag: None,
            last_modified: None,
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: Some("old text".to_string()),
            last_issue_title: Some("old title".to_string()),
            close_on_delete: None,
        });
        let dir = tempdir();
        let path = dir.join(".tudu/state.json");
        state.save(&path).expect("save");
        let loaded = StateFile::load(&path).expect("load").expect("present");
        let entry = loaded.find("src/lib.rs", "TASK-1").expect("entry");
        assert_eq!(entry.last_todo_text.as_deref(), Some("old text"));
        assert_eq!(entry.last_issue_title.as_deref(), Some("old title"));
        assert_eq!(entry.last_seen, "2025-08-18T00:00:00Z");
    }

    /// VAL-SYNC-060: a scan over a repo with zero TODOs writes a valid state
    /// with an empty todos array.
    #[test]
    fn empty_repo_writes_valid_empty_state() {
        let dir = tempdir();
        let path = dir.join(".tudu/state.json");
        let state = StateFile::new();
        state.save(&path).expect("save");

        let raw = fs::read_to_string(&path).expect("read");
        let value: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(value["version"], STATE_VERSION);
        assert!(value["todos"].is_array());
        assert!(value["todos"].as_array().unwrap().is_empty());
    }

    /// VAL-SYNC-013: a two-run flow persists the anchor and reuses it to
    /// relocate a shifted TODO.
    #[test]
    fn anchor_persisted_and_reused_across_runs() {
        use crate::anchor::relocate;

        let original = "l1\nl2\nl3\n// TODO(TASK-1): fix\nl5\nl6\nl7\n";
        let n = DEFAULT_CONTEXT_LINES;

        // Run 1: compute and persist the anchor.
        let anchor = Anchor::compute(original, 4, n);
        let mut state = StateFile::new();
        state.upsert(TodoEntry {
            file: "src/lib.rs".to_string(),
            line: 4,
            reference: "TASK-1".to_string(),
            anchor: AnchorEntry::from_anchor(anchor),
            etag: None,
            last_modified: None,
            last_seen: "2025-08-18T00:00:00Z".to_string(),
            last_todo_text: None,
            last_issue_title: None,
            close_on_delete: None,
        });
        let dir = tempdir();
        let path = dir.join(".tudu/state.json");
        state.save(&path).expect("run 1 save");

        // Run 2: load, shift the file, relocate.
        let loaded = StateFile::load(&path).expect("load").expect("present");
        let entry = loaded.find("src/lib.rs", "TASK-1").expect("entry");
        let stored = entry.anchor.to_anchor().expect("anchor");

        let shifted = "new\nl1\nl2\nl3\n// TODO(TASK-1): fix\nl5\nl6\nl7\n";
        let relocation = relocate(
            Path::new("src/lib.rs"),
            entry.line,
            stored.context_hash,
            n,
            crate::anchor::DEFAULT_NEARBY_RADIUS,
            Some(shifted),
            &[],
        );
        assert_eq!(relocation.line(), Some(5));
        assert_eq!(relocation.file(), Some(Path::new("src/lib.rs")));
    }

    #[test]
    fn upsert_replaces_existing_entry() {
        let mut state = StateFile::new();
        let anchor = AnchorEntry::from_anchor(Anchor::compute("a\nb\nc\n", 2, 3));
        state.upsert(TodoEntry {
            file: "a.rs".to_string(),
            line: 2,
            reference: "TASK-1".to_string(),
            anchor: anchor.clone(),
            etag: None,
            last_modified: None,
            last_seen: "t1".to_string(),
            last_todo_text: None,
            last_issue_title: None,
            close_on_delete: None,
        });
        state.upsert(TodoEntry {
            file: "a.rs".to_string(),
            line: 9,
            reference: "TASK-1".to_string(),
            anchor,
            etag: None,
            last_modified: None,
            last_seen: "t2".to_string(),
            last_todo_text: None,
            last_issue_title: None,
            close_on_delete: None,
        });
        assert_eq!(state.todos.len(), 1);
        assert_eq!(state.todos[0].line, 9);
        assert_eq!(state.todos[0].last_seen, "t2");
    }

    #[test]
    fn prune_moved_drops_entry_for_a_ref_now_in_another_file() {
        let mut state = StateFile::new();
        state.upsert(entry("old.rs", "TASK-1"));
        state.upsert(entry("new.rs", "TASK-1"));

        state.prune_moved(&[("new.rs".to_string(), "TASK-1".to_string())]);

        let files: Vec<&str> = state.todos.iter().map(|e| e.file.as_str()).collect();
        assert_eq!(files, vec!["new.rs"]);
    }

    #[test]
    fn prune_moved_keeps_entries_for_removed_refs() {
        let mut state = StateFile::new();
        state.upsert(entry("lib.rs", "TASK-2"));

        state.prune_moved(&[("lib.rs".to_string(), "TASK-1".to_string())]);

        assert_eq!(state.todos.len(), 1);
    }

    fn entry(file: &str, reference: &str) -> TodoEntry {
        TodoEntry {
            file: file.to_string(),
            line: 1,
            reference: reference.to_string(),
            anchor: AnchorEntry {
                context_hash: "0".to_string(),
                window: [0, 0],
            },
            etag: None,
            last_modified: None,
            last_seen: "2026-01-01T00:00:00Z".to_string(),
            last_todo_text: None,
            last_issue_title: None,
            close_on_delete: None,
        }
    }

    #[test]
    fn record_and_check_file_hash() {
        let mut state = StateFile::new();
        let content = "a\nb\nc\n";
        state.record_file_hash("a.rs", content);
        assert!(state.file_is_unchanged("a.rs", content));
        assert!(!state.file_is_unchanged("a.rs", "a\nb\nCHANGED\n"));
        assert!(!state.file_is_unchanged("other.rs", content));
    }

    /// A unique temp dir for a test, so parallel tests never share a path.
    fn tempdir() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tudu-state-test-{}-{}-{}",
            std::process::id(),
            nanos,
            id
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }
}
