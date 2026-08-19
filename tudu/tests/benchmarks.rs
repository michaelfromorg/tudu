//! Performance benchmarks for the scan pipeline.
//!
//! These are deterministic integration tests that synthesize a repository of
//! roughly 100k lines of code, then measure cold and repeated ("incremental")
//! scan latency against the targets documented in `docs/PRD.md`:
//!
//! * cold scan of ~100k LOC:  target < 60s
//! * repeated/incremental scan: target < 10s
//!
//! They are regular `cargo test` cases (no nightly `#[bench]` or extra
//! dependencies required) so they run in the standard suite and CI. The
//! asserted bounds are the PRD targets with headroom; on commodity hardware the
//! measured times are typically a small fraction of the budgets, so the tests
//! do not flake.

use std::path::Path;
use std::time::Instant;

use tudu::scanner::{ScanOptions, scan_path_with};

mod support;

use support::TempTree;

/// Roughly how many lines of source the synthetic repository should hold.
const TARGET_LOC: usize = 100_000;

/// Build a throwaway repository of ~`TARGET_LOC` lines spread across many
/// supported files, each carrying a handful of tracked and untracked TODOs so
/// the parser and extractor do real work.
fn synthetic_repo() -> TempTree {
    let tree = TempTree::new("bench-100k");
    // 200 files x 500 lines = 100,000 LOC. Split across languages so the
    // registry lookup and per-language comment extraction are exercised.
    let files_per_dir = 50;
    let dirs = ["src", "lib", "tests", "vendor"];
    let extensions = ["rs", "py", "js", "go"];
    let lines_per_file = TARGET_LOC / (files_per_dir * dirs.len());

    for dir in dirs {
        for index in 0..files_per_dir {
            let ext = extensions[index % extensions.len()];
            let relative = format!("{dir}/module_{index:03}.{ext}");
            let mut content = String::with_capacity(lines_per_file * 40);
            for line in 0..lines_per_file {
                match line % 50 {
                    0 => content.push_str("// TODO(TASK-1000): tracked marker\n"),
                    1 => content.push_str("// TODO: untracked marker\n"),
                    2 => {
                        content.push_str("// FIXME(BUG-2000, labels=perf,cleanup): tracked fixme\n")
                    }
                    _ => content.push_str("fn noop() { let _ = line; }\n"),
                }
            }
            tree.write(&relative, &content);
        }
    }
    tree
}

/// A cold scan of a ~100k LOC repository must finish well under the 60s target.
#[test]
fn cold_scan_of_100k_loc_meets_target() {
    let tree = synthetic_repo();
    let path = tree.path();
    let loc = count_lines(path);

    let started = Instant::now();
    let todos = scan_path_with(path, &ScanOptions::default()).expect("scan succeeds");
    let elapsed = started.elapsed();

    assert!(
        !todos.is_empty(),
        "synthetic repo should produce TODOs, got none"
    );
    assert!(
        loc >= TARGET_LOC,
        "synthetic repo should hold at least {TARGET_LOC} lines, held {loc}"
    );

    // PRD target: cold scan < 60s. Use the documented budget directly.
    assert!(
        elapsed.as_secs() < 60,
        "cold scan of {loc} LOC took {elapsed:?}, target is <60s"
    );
}

/// A repeated scan (warm OS cache, the proxy for an incremental run) must finish
/// well under the 10s incremental target.
#[test]
fn repeated_scan_meets_incremental_target() {
    let tree = synthetic_repo();
    let path = tree.path();

    // Prime the OS file cache with one full pass.
    let _ = scan_path_with(path, &ScanOptions::default()).expect("priming scan succeeds");

    let started = Instant::now();
    let todos = scan_path_with(path, &ScanOptions::default()).expect("scan succeeds");
    let elapsed = started.elapsed();

    assert!(!todos.is_empty());
    // PRD target: incremental scan < 10s.
    assert!(
        elapsed.as_secs() < 10,
        "repeated scan took {elapsed:?}, target is <10s"
    );
}

/// Repeated scans of the same tree are deterministic in both ordering and count.
#[test]
fn repeated_scans_are_deterministic() {
    let tree = synthetic_repo();
    let path = tree.path();

    let first = scan_path_with(path, &ScanOptions::default()).expect("scan succeeds");
    let second = scan_path_with(path, &ScanOptions::default()).expect("scan succeeds");
    assert_eq!(first, second);
    assert!(!first.is_empty());
}

/// Counts the total number of lines across all files under `root`.
fn count_lines(root: &Path) -> usize {
    let mut total = 0;
    walk(root, &mut |path| {
        if let Ok(contents) = std::fs::read_to_string(path) {
            total += contents.lines().count();
        }
    });
    total
}

fn walk(root: &Path, visit: &mut impl FnMut(&Path)) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk(&path, visit);
        } else if path.is_file() {
            visit(&path);
        }
    }
}
