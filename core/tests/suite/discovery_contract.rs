//! The discovery contract has to say the same thing everywhere it is stated.
//!
//! Which files an analysis covers is stated in three places: the Rust doc on
//! `list_source_files`, the Python doc on `MuundoAnalyzer.source_files`, and
//! `docs/REFERENCE.md`. All three advertised machine-local git rules as
//! honoured after the walk stopped honouring them — the code changed and the
//! three sentences did not, and the one a customer reads was the last anyone
//! would think to edit.
//!
//! `DISCOVERY_IGNORE_RULE` is the sentence. This test requires it verbatim in
//! the other two.

use muundo_core::DISCOVERY_IGNORE_RULE;

use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("core/ has a parent")
        .to_path_buf()
}

/// The sentence as it appears in a document: the Rust constant is written with
/// a line continuation, so its runtime value has the join already applied,
/// while a `.md` file or a `///` comment wraps wherever the line ended.
fn words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|w| w.trim_matches(|c: char| c == '/' || c == '#').to_string())
        .filter(|w| !w.is_empty())
        .collect()
}

fn states_the_rule(text: &str) -> bool {
    let needle = words(DISCOVERY_IGNORE_RULE);
    let haystack = words(text);
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_slice())
}

#[test]
fn discovery_contract_is_stated_the_same_everywhere() {
    let root = workspace_root();
    for relative in ["python/src/lib.rs", "docs/REFERENCE.md"] {
        let path = root.join(relative);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        assert!(
            states_the_rule(&text),
            "{relative} does not state the discovery contract.\n\n\
             Add this sentence, word for word (wrapping is fine):\n\n    {DISCOVERY_IGNORE_RULE}\n\n\
             It is `muundo_core::DISCOVERY_IGNORE_RULE`, and it is one sentence in three \
             places on purpose: when the walker changed, all three said the opposite of \
             what the code did, and nobody noticed until it was read back.",
        );
    }
}

#[test]
fn the_rust_documentation_states_it_too() {
    // The constant's own module is where the rule is enforced, so the doc that
    // sits above `list_source_files` must carry it as well — otherwise the one
    // source of wording documents everything except itself.
    let text = std::fs::read_to_string(workspace_root().join("core/src/analyzer.rs"))
        .expect("core/src/analyzer.rs");
    let doc = text
        .split("pub fn list_source_files")
        .next()
        .expect("the file has the function");
    assert!(
        doc.contains("Machine-local git rules are deliberately NOT applied"),
        "the Rust doc on list_source_files must say which rules are not applied",
    );
}

// ---------------------------------------------------------------------------
// Discovery surfaces its skips, and refuses a filter a full analysis refuses.
//
// `discover_source_files` used to drop the skipped files entirely and accept
// any language filter — a listing said "these are the files" while silently
// leaving some out, and `--languages nonsense` listed nothing instead of being
// refused. These pin the corrected contract: a bad filter is an error, and
// every skip is reported with `is_complete == false` and no walker error.
// ---------------------------------------------------------------------------

use muundo_core::{discover_source_files, AnalyzeOptions, SkipReason};

fn scratch(tag: &str) -> PathBuf {
    // Process id AND a per-call counter: the tag is a label the caller chose,
    // and only the counter makes the directory this call's own (a shared name
    // would let one test delete the directory another is reading). The counter
    // is read inline so it sits in the window `temp_dir_names_are_unique` scans.
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-discovery-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn options_for(root: &Path) -> AnalyzeOptions {
    AnalyzeOptions {
        root: root.to_path_buf(),
        languages: vec!["python".to_string()],
        ..AnalyzeOptions::default()
    }
}

#[test]
fn an_unknown_language_filter_is_refused_by_the_listing() {
    let dir = scratch("badfilter");
    std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();
    let mut options = options_for(&dir);
    options.languages = vec!["nonsense".to_string()];

    let err = discover_source_files(&options).expect_err("an unknown filter must be refused");
    assert!(
        err.to_string().to_lowercase().contains("nonsense")
            || err.to_string().to_lowercase().contains("language"),
        "the refusal names the bad filter: {err}",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_oversized_file_is_reported_as_a_skip_not_dropped() {
    let dir = scratch("toobig");
    std::fs::write(dir.join("m.py"), "def f():\n    return 1\n").unwrap();
    let mut options = options_for(&dir);
    options.max_file_size = 1; // every real file is over the cap

    let discovery = discover_source_files(&options).expect("the walk itself does not error");
    assert!(discovery.files.is_empty(), "nothing was admitted");
    assert!(
        discovery.notes.is_empty(),
        "no walker error, only a per-file skip"
    );
    assert!(
        !discovery.is_complete,
        "a skipped file makes the listing incomplete"
    );
    assert!(
        discovery
            .skipped
            .iter()
            .any(|s| s.reason_code == Some(SkipReason::FileTooLarge)),
        "the oversized file is surfaced as FileTooLarge: {:?}",
        discovery.skipped,
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_duplicate_symlink_alias_is_reported_as_a_skip() {
    let dir = scratch("dup");
    std::fs::write(dir.join("a.py"), "def f():\n    return 1\n").unwrap();
    // A second in-tree NAME for a file already admitted under its real path:
    // the symlink canonicalises to `a.py`, which the walk already yielded.
    std::os::unix::fs::symlink(dir.join("a.py"), dir.join("b.py")).unwrap();

    let discovery = discover_source_files(&options_for(&dir)).expect("no walker error");
    assert_eq!(discovery.files.len(), 1, "one identity is admitted once");
    assert!(discovery.notes.is_empty());
    assert!(!discovery.is_complete);
    assert!(
        discovery
            .skipped
            .iter()
            .any(|s| s.reason_code == Some(SkipReason::DuplicateAlias)),
        "the second name is surfaced as DuplicateAlias: {:?}",
        discovery.skipped,
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_non_utf8_filename_is_reported_as_a_skip() {
    use std::os::unix::ffi::OsStrExt;
    let dir = scratch("unnamable");
    std::fs::write(dir.join("ok.py"), "def f():\n    return 1\n").unwrap();
    // A .py whose name is not valid UTF-8 — muundo has no report spelling for it.
    let bad = std::ffi::OsStr::from_bytes(b"bad\xffname.py");
    if std::fs::write(dir.join(bad), "def g():\n    return 2\n").is_err() {
        // A filesystem that refuses the byte sequence: nothing to test here.
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let discovery = discover_source_files(&options_for(&dir)).expect("no walker error");
    assert!(
        discovery.notes.is_empty(),
        "a per-file skip, not a walker error"
    );
    assert!(
        discovery
            .skipped
            .iter()
            .any(|s| s.reason_code == Some(SkipReason::UnnamablePath)),
        "the non-UTF-8 name is surfaced as UnnamablePath: {:?}",
        discovery.skipped,
    );
    assert!(!discovery.is_complete);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The cache guidance must point at the complete result, not the notes-only
/// shim. `discover_source_files`' doc has to show the `is_complete` check, and
/// the old `list_source_files_with_status` has to be marked deprecated — so a
/// reader is steered to the API that carries the skips.
#[test]
fn the_cache_guidance_points_at_discover_and_is_complete() {
    let text = std::fs::read_to_string(workspace_root().join("core/src/analyzer.rs"))
        .expect("core/src/analyzer.rs");
    let discover_doc = text
        .split("pub fn discover_source_files")
        .next()
        .expect("the function exists");
    assert!(
        discover_doc.contains("is_complete"),
        "discover_source_files' doc must show the is_complete cache check",
    );
    let wrapper_doc = text
        .split("pub fn list_source_files_with_status")
        .next()
        .expect("the wrapper exists");
    assert!(
        wrapper_doc.contains("#[deprecated"),
        "list_source_files_with_status must be deprecated, steering callers to discover_source_files",
    );
}

/// The completeness-blind bare listing must be deprecated too. It returns
/// `Vec<String>` and nothing else, so a caller keying a cache digest on it
/// cannot tell a whole-tree listing from a subset the walk left files out of —
/// the exact hazard `SourceDiscovery::is_complete` exists to surface. A reader
/// who reaches for it must be steered to `discover_source_files`.
#[test]
fn the_bare_source_file_listing_is_deprecated() {
    let text = std::fs::read_to_string(workspace_root().join("core/src/analyzer.rs"))
        .expect("core/src/analyzer.rs");
    // The doc + attribute that sit immediately above the bare function: split
    // on the definition so the wrapper (`..._with_status`) can't stand in for it.
    let doc = text
        .split("pub fn list_source_files(options:")
        .next()
        .expect("the bare function exists");
    assert!(
        doc.contains("#[deprecated"),
        "list_source_files must be deprecated: it returns file names with no \
         completeness flag, so a cache keyed on it silently trusts a subset",
    );
}
