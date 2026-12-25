//! A file read back from the parse cache must leave the report exactly as a
//! fresh parse would — every entity, every edge, every metric — and only the
//! files whose bytes changed may be parsed again.
//!
//! The tree holds one file per language, a cross-file import in Python and in
//! TypeScript (the import bindings are pre-materialised facts the cache must
//! carry), a TSX file (its tree is re-read on a hit), a `.h` that turns out to
//! be C++ (the language recorded is the one decided after reading), and YAML.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use muundo_core::{AnalyzeOptions, CancellationToken, ParseCache};

/// A throwaway directory that belongs to exactly this call.
fn scratch(what: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-parse-cache-{what}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Write one file, making the directories it needs.
fn put(dir: &Path, name: &str, body: &str) {
    let path = dir.join(name);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, body).expect("write");
}

/// A tree with something in it for every fact family the cache carries.
fn tree() -> PathBuf {
    let dir = scratch("tree");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/def_contains");
    for entry in std::fs::read_dir(&fixtures).expect("fixtures") {
        let entry = entry.expect("entry");
        std::fs::copy(entry.path(), dir.join(entry.file_name())).expect("copy");
    }
    put(&dir, "pkg/helpers.py", "def helper(x):\n    return x + 1\n");
    put(
        &dir,
        "pkg/main.py",
        "from pkg.helpers import helper\n\n\
         class Runner:\n\
         \x20   def run(self):\n\
         \x20       a = self\n\
         \x20       return helper(a.step())\n\n\
         \x20   def step(self):\n\
         \x20       return 1\n",
    );
    put(
        &dir,
        "web/util.ts",
        "export function format(s: string): string {\n  return s.trim();\n}\n",
    );
    put(
        &dir,
        "web/app.ts",
        "import { format } from './util';\n\
         export function handler(req: { headers: Record<string, string> }) {\n\
         \x20 return format(req.headers['x-id']);\n}\n",
    );
    put(
        &dir,
        "web/view.tsx",
        "import { format } from './util';\n\
         export function View(props: { name: string }) {\n\
         \x20 return <div>{format(props.name)}</div>;\n}\n",
    );
    put(
        &dir,
        "native/widget.h",
        "class Widget {\npublic:\n  void draw();\n  int size() const { return 1; }\n};\n",
    );
    put(&dir, "config/app.yaml", "name: demo\nreplicas: 2\n");
    dir
}

/// One analysis of `root`, through `cache` when given.
fn analyse(root: &Path, cache: Option<&ParseCache>) -> serde_json::Value {
    let options = AnalyzeOptions {
        root: root.to_path_buf(),
        ..AnalyzeOptions::default()
    };
    let report = muundo_core::analyze_with_parse_cache(&options, &CancellationToken::new(), cache)
        .expect("analysis succeeds");
    let mut value = serde_json::to_value(&report).expect("report serialises");
    // The clock is not an input, and the only thing two runs may differ by.
    value["extracted_at"] = serde_json::Value::Null;
    value["analyzer_provenance"]["analyzed_at"] = serde_json::Value::Null;
    value
}

/// How many files the report says it read.
fn files_in(report: &serde_json::Value) -> usize {
    report["file_hashes"].as_object().expect("a manifest").len()
}

#[test]
fn a_report_read_back_from_the_cache_is_the_report_a_fresh_parse_gives() {
    let root = tree();
    let fresh = analyse(&root, None);
    let files = files_in(&fresh);
    assert!(files >= 16, "every fixture was read: {files}");
    assert!(
        !fresh["call_edges"].as_array().expect("edges").is_empty(),
        "the tree has calls to compare"
    );

    let cache_dir = scratch("store");
    let cache = ParseCache::open(&cache_dir).expect("open");
    let filled = analyse(&root, Some(&cache));
    assert_eq!(cache.reused(), 0, "an empty cache has nothing to give");
    assert_eq!(cache.parsed(), files, "every file was parsed and kept");
    assert_eq!(filled, fresh, "filling the cache changes nothing");

    // A second process: a new handle on the same directory.
    let cache = ParseCache::open(&cache_dir).expect("reopen");
    let reused = analyse(&root, Some(&cache));
    assert_eq!(cache.parsed(), 0, "nothing changed, nothing is parsed");
    assert_eq!(cache.reused(), files, "every file is read back");
    assert_eq!(reused, fresh, "a report read back is the report parsed");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn an_edit_parses_the_file_it_touched_and_no_other() {
    let root = tree();
    let cache_dir = scratch("store");
    let warm = ParseCache::open(&cache_dir).expect("open");
    let before = analyse(&root, Some(&warm));
    let files = files_in(&before);

    // The helper gains a function the caller now uses: the edit changes
    // what a file that was NOT edited resolves to, which is exactly what a
    // cache of answers would get wrong and a cache of parses cannot.
    put(
        &root,
        "pkg/helpers.py",
        "def helper(x):\n    return x + 1\n\n\ndef step():\n    return 2\n",
    );
    let cache = ParseCache::open(&cache_dir).expect("reopen");
    let after = analyse(&root, Some(&cache));
    assert_eq!(cache.parsed(), 1, "only the edited file is parsed");
    assert_eq!(cache.reused(), files - 1, "every other file is read back");
    assert_eq!(after, analyse(&root, None), "and the report is a fresh one");
    assert_ne!(after, before, "the edit is in it");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cache_dir);
}

/// THE CALL ANSWERS KEPT BESIDE THE PARSES are a cache too: a store that
/// was damaged is not read, and the report is the one a fresh analysis gives.
#[test]
fn a_damaged_store_of_call_answers_is_not_read() {
    let root = tree();
    let cache_dir = scratch("store");
    let cache = ParseCache::open(&cache_dir).expect("open");
    let fresh = analyse(&root, Some(&cache));
    let stores: Vec<PathBuf> = walk(&cache_dir)
        .into_iter()
        .filter(|p| {
            p.parent()
                .and_then(|d| d.file_name())
                .is_some_and(|d| d == "calls")
        })
        .collect();
    assert_eq!(stores.len(), 1, "one tree, one store of answers");
    let mut bytes = std::fs::read(&stores[0]).expect("the store");
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x55;
    std::fs::write(&stores[0], bytes).expect("damage it");

    let cache = ParseCache::open(&cache_dir).expect("reopen");
    assert_eq!(analyse(&root, Some(&cache)), fresh);
    assert_eq!(
        analyse(&root, Some(&cache)),
        fresh,
        "and the store written again is read"
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cache_dir);
}

/// The same bytes under another name are another file: entities carry their
/// file in their qualified name, so a hit across names would rename them.
#[test]
fn a_moved_file_is_parsed_under_its_new_name() {
    let root = scratch("moved");
    put(&root, "a/one.py", "def f():\n    return 1\n");
    let cache_dir = scratch("store");
    let cache = ParseCache::open(&cache_dir).expect("open");
    analyse(&root, Some(&cache));

    std::fs::create_dir_all(root.join("b")).expect("dir");
    std::fs::rename(root.join("a/one.py"), root.join("b/one.py")).expect("move");
    let cache = ParseCache::open(&cache_dir).expect("reopen");
    let moved = analyse(&root, Some(&cache));
    assert_eq!(cache.parsed(), 1, "a new name is a new key");
    assert_eq!(moved, analyse(&root, None));

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cache_dir);
}

/// Copy a directory tree, file by file.
fn copy_tree(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).expect("a fixture directory") {
        let entry = entry.expect("entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            std::fs::create_dir_all(&target).expect("dir");
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("copy");
        }
    }
}

/// THE WARM REPORT IS EVIDENCE, IN EVERY LANGUAGE. `verify` replays the
/// analysis with no cache at all, so a report built from cached parses after
/// an edit must survive it — the edit being the risky case: `lib` changes,
/// and `app`, read back from the cache, must still be resolved against the
/// new `lib`.
#[test]
fn a_report_built_from_the_cache_after_an_edit_verifies_against_a_clean_replay() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/languages");
    for language in std::fs::read_dir(&fixtures).expect("the language fixtures") {
        let language = language.expect("entry").path();
        let root = scratch("verify");
        copy_tree(&language, &root);
        let cache_dir = scratch("verify-store");
        let cache = ParseCache::open(&cache_dir).expect("open");
        let options = AnalyzeOptions {
            root: root.clone(),
            ..AnalyzeOptions::default()
        };
        muundo_core::analyze_with_parse_cache(&options, &CancellationToken::new(), Some(&cache))
            .expect("the cache is filled");

        // An edit to the file that declares `helper`, which the other file
        // imports and calls: every fixture documents it the same way.
        let lib = walk(&root)
            .into_iter()
            .find(|p| std::fs::read_to_string(p).is_ok_and(|body| body.contains("one when asked")))
            .unwrap_or_else(|| panic!("helper's file in {}", language.display()));
        let mut body = std::fs::read_to_string(&lib).expect("lib");
        body.push('\n');
        std::fs::write(&lib, body).expect("edit");

        let cache = ParseCache::open(&cache_dir).expect("reopen");
        let warm = muundo_core::analyze_with_parse_cache(
            &options,
            &CancellationToken::new(),
            Some(&cache),
        )
        .expect("the warm analysis");
        assert_eq!(
            cache.parsed(),
            1,
            "{}: only the edited file",
            language.display()
        );
        let verdict = muundo_core::verify::verify(
            &warm,
            &root,
            None,
            muundo_core::verify::VerifyLimits::default(),
            &CancellationToken::new(),
        )
        .expect("the report is verifiable");
        assert!(
            verdict.verified && verdict.reproduction.state == "matched",
            "{}: {:?} {:?}",
            language.display(),
            verdict.reproduction,
            verdict.divergent_fields,
        );
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&cache_dir);
    }
}

/// Every file under `dir`.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).expect("dir") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            found.extend(walk(&path));
        } else {
            found.push(path);
        }
    }
    found
}

/// A fresh analysis of `root`, as it is written out — a float as its own
/// type writes it — without the time it was made.
fn written_fresh(root: &Path) -> serde_json::Value {
    let options = AnalyzeOptions {
        root: root.to_path_buf(),
        ..AnalyzeOptions::default()
    };
    let report = muundo_core::analyze_with_parse_cache(&options, &CancellationToken::new(), None)
        .expect("analysis succeeds");
    timeless(
        serde_json::from_slice(&serde_json::to_vec(&report).expect("serialises")).expect("parses"),
    )
}

/// The report without the time it was made: what serving it again keeps.
fn timeless(mut report: serde_json::Value) -> serde_json::Value {
    report["extracted_at"] = serde_json::Value::Null;
    report["analyzer_provenance"]["analyzed_at"] = serde_json::Value::Null;
    report
}

/// One analysis of `options` as the command line runs it — its last answer
/// given again when nothing moved, else analysed and kept as it is written
/// out — and whether it was given again.
fn answer_reusing(options: &AnalyzeOptions, cache_dir: &Path) -> (serde_json::Value, bool) {
    use std::io::Write;
    let cache = ParseCache::open(cache_dir).expect("open");
    let reuse = muundo_core::ReportReuse::begin(options, &cache, "test");
    if let Some(given) = reuse
        .as_ref()
        .and_then(muundo_core::ReportReuse::given_again)
    {
        let report = serde_json::from_slice(&given.bytes).expect("an answer given again parses");
        return (report, true);
    }
    let report =
        muundo_core::analyze_with_parse_cache(options, &CancellationToken::new(), Some(&cache))
            .expect("analysis succeeds");
    let answer = serde_json::to_vec(&report).expect("serialises");
    if let Some(reuse) = reuse {
        let mut keeping = reuse.finish(&report).writer();
        // In pieces, as a writer is handed them.
        for piece in answer.chunks(1000) {
            keeping.write_all(piece).expect("kept");
        }
        keeping.finish();
    }
    (serde_json::from_slice(&answer).expect("parses"), false)
}

/// [`answer_reusing`] of the whole tree at `root`, with the defaults.
fn analyse_reusing(root: &Path, cache_dir: &Path) -> (serde_json::Value, bool) {
    let options = AnalyzeOptions {
        root: root.to_path_buf(),
        ..AnalyzeOptions::default()
    };
    answer_reusing(&options, cache_dir)
}

/// A TREE IN WHICH NOTHING MOVED gets its last report again, and it is the
/// report a fresh analysis gives, but for the time it was made.
#[test]
fn an_unchanged_tree_is_served_its_last_report_when_asked() {
    let root = tree();
    let cache_dir = scratch("store");
    let (first, served) = analyse_reusing(&root, &cache_dir);
    assert!(!served, "nothing was kept yet");
    let (again, served) = analyse_reusing(&root, &cache_dir);
    assert!(served, "nothing moved");
    assert_eq!(timeless(again), timeless(first.clone()));
    assert_eq!(timeless(first), written_fresh(&root));

    // The library analyses unless its caller asks for the last answer.
    let cache = ParseCache::open(&cache_dir).expect("reopen");
    analyse(&root, Some(&cache));
    assert!(cache.reused() > 0, "without asking, the analysis runs");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cache_dir);
}

/// NOT AN IOTA. Any byte of the tree moving — a source, a file no analysis
/// reads, a configuration added where none was — and the analysis runs.
#[test]
fn a_tree_in_which_anything_moved_is_analysed_again() {
    let edits: [(&str, &str); 4] = [
        ("pkg/helpers.py", "def helper(x):\n    return x + 2\n"),
        ("README.md", "a file no analysis reads\n"),
        ("web/tsconfig.json", "{\"compilerOptions\": {}}\n"),
        (".hidden/notes.txt", "hidden, and photographed\n"),
    ];
    for (file, body) in edits {
        let root = tree();
        let cache_dir = scratch("store");
        analyse_reusing(&root, &cache_dir);
        put(&root, file, body);
        let (after, served) = analyse_reusing(&root, &cache_dir);
        assert!(!served, "{file} moved, and the report was served again");
        assert_eq!(timeless(after), written_fresh(&root), "{file}");
        let (_, served) = analyse_reusing(&root, &cache_dir);
        assert!(served, "{file}: kept again once analysed");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&cache_dir);
    }
}

/// AN ANALYSIS THAT READS OUTSIDE THE TREE is never served again: a Python
/// environment can change without a byte of the tree moving.
#[test]
fn an_analysis_reading_outside_the_tree_is_never_served_again() {
    let root = tree();
    let cache_dir = scratch("store");
    let env = scratch("env");
    let options = AnalyzeOptions {
        root: root.clone(),
        python_env: Some(env.clone()),
        ..AnalyzeOptions::default()
    };
    for _ in 0..2 {
        let (_, given) = answer_reusing(&options, &cache_dir);
        assert!(!given, "the analysis ran");
    }
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cache_dir);
    let _ = std::fs::remove_dir_all(&env);
}

/// A CONFIGURATION THE PHOTOGRAPH DOES NOT SEE — in a directory the tree's
/// `.gitignore` leaves out, inherited with `extends` — moves, and the
/// analysis runs: what the analysis read is checked beside the photograph.
#[test]
fn a_configuration_read_from_an_ignored_directory_is_checked_too() {
    let root = tree();
    put(&root, ".gitignore", "vendor/\n");
    put(
        &root,
        "vendor/base.json",
        "{\"compilerOptions\": {\"baseUrl\": \".\"}}\n",
    );
    put(
        &root,
        "web/tsconfig.json",
        "{\"extends\": \"../vendor/base.json\"}\n",
    );
    let cache_dir = scratch("store");
    analyse_reusing(&root, &cache_dir);
    let (_, served) = analyse_reusing(&root, &cache_dir);
    assert!(served, "nothing moved yet");
    put(
        &root,
        "vendor/base.json",
        "{\"compilerOptions\": {\"baseUrl\": \"..\"}}\n",
    );
    let (after, served) = analyse_reusing(&root, &cache_dir);
    assert!(
        !served,
        "an inherited configuration moved, and the report was served again"
    );
    assert_eq!(timeless(after), written_fresh(&root));
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cache_dir);
}

/// AN ANSWER NOT WRITTEN OUT WHOLE IS NOT KEPT, and a kept answer that was
/// damaged since is not given again: the analysis runs.
#[test]
fn an_answer_cut_short_or_damaged_is_not_given_again() {
    use std::io::Write;
    let root = tree();
    let cache_dir = scratch("store");
    let options = AnalyzeOptions {
        root: root.clone(),
        ..AnalyzeOptions::default()
    };
    let cache = ParseCache::open(&cache_dir).expect("open");
    let reuse = muundo_core::ReportReuse::begin(&options, &cache, "test").expect("begins");
    let report =
        muundo_core::analyze_with_parse_cache(&options, &CancellationToken::new(), Some(&cache))
            .expect("analysis succeeds");
    let mut keeping = reuse.finish(&report).writer();
    keeping.write_all(b"{\"half\": ").expect("written");
    drop(keeping);
    let (_, given) = analyse_reusing(&root, &cache_dir);
    assert!(!given, "an answer cut short was kept");

    let (_, given) = analyse_reusing(&root, &cache_dir);
    assert!(given, "kept once written whole");
    let answers: Vec<PathBuf> = walk(&cache_dir)
        .into_iter()
        .filter(|p| {
            p.parent()
                .and_then(|d| d.file_name())
                .is_some_and(|d| d == "answers")
        })
        .collect();
    assert_eq!(answers.len(), 1);
    let mut bytes = std::fs::read(&answers[0]).expect("the answer");
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x20;
    std::fs::write(&answers[0], bytes).expect("damage it");
    let (after, given) = analyse_reusing(&root, &cache_dir);
    assert!(!given, "a damaged answer was given again");
    assert_eq!(timeless(after), written_fresh(&root));
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cache_dir);
}

/// The kept answers in the cache directory `cache_dir`, waited for: a caller
/// holding the report keeps its answer on a thread of its own.
fn kept_answers(cache_dir: &Path, expected: usize) -> usize {
    let count = || {
        walk(cache_dir)
            .into_iter()
            .filter(|p| {
                p.parent()
                    .and_then(|d| d.file_name())
                    .is_some_and(|d| d == "answers")
                    && p.extension().is_none()
            })
            .count()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while count() < expected && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    count()
}

/// One analysis through `analyze_reusing`, as a server or a library runs it,
/// and whether it was given again: nothing was parsed or read back.
fn held_reusing(options: &AnalyzeOptions, cache_dir: &Path) -> (serde_json::Value, bool) {
    let cache = ParseCache::open(cache_dir).expect("open");
    let report =
        muundo_core::analyze_reusing(options, &CancellationToken::new(), Some(&cache), "held")
            .expect("analysis succeeds");
    let given = cache.reused() == 0 && cache.parsed() == 0;
    let written = serde_json::to_vec(report.as_ref()).expect("serialises");
    (serde_json::from_slice(&written).expect("parses"), given)
}

/// A CALLER THAT HOLDS THE REPORT — a server, a library — gets the report a
/// fresh analysis gives: given again where nothing moved, analysed where
/// anything did.
#[test]
fn a_report_held_rather_than_printed_is_given_again_only_where_nothing_moved() {
    let root = tree();
    let cache_dir = scratch("store");
    let options = AnalyzeOptions {
        root: root.clone(),
        ..AnalyzeOptions::default()
    };
    let (first, given) = held_reusing(&options, &cache_dir);
    assert!(!given, "nothing was kept yet");
    assert_eq!(timeless(first), written_fresh(&root));
    assert_eq!(kept_answers(&cache_dir, 1), 1, "the answer is kept");
    let (again, given) = held_reusing(&options, &cache_dir);
    assert!(given, "nothing moved");
    assert_eq!(timeless(again), written_fresh(&root));

    put(
        &root,
        "pkg/helpers.py",
        "def helper(x):\n    return x + 2\n",
    );
    let (after, given) = held_reusing(&options, &cache_dir);
    assert!(!given, "a file moved, and the report was given again");
    assert_eq!(timeless(after), written_fresh(&root));

    // Without a cache, from nothing.
    let report = muundo_core::analyze_reusing(&options, &CancellationToken::new(), None, "held")
        .expect("analysis succeeds");
    let written = serde_json::to_vec(report.as_ref()).expect("serialises");
    assert_eq!(
        timeless(serde_json::from_slice(&written).expect("parses")),
        written_fresh(&root)
    );
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cache_dir);
}

/// THE PHOTOGRAPH READS NO MORE THAN THE ANALYSIS MAY. A tree whose files —
/// every file, not only the sources — cross the analysis's byte budget is
/// analysed each time, and never kept: on a server, a caller cannot make the
/// photograph read what the analysis would refuse to.
#[test]
fn a_tree_too_large_to_photograph_is_analysed_and_not_kept() {
    let root = tree();
    let cache_dir = scratch("store");
    put(&root, "data/large.bin", &"x".repeat(1 << 20));
    let options = AnalyzeOptions {
        root: root.clone(),
        max_total_bytes: 1 << 20,
        ..AnalyzeOptions::default()
    };
    let cache = ParseCache::open(&cache_dir).expect("open");
    assert!(
        muundo_core::ReportReuse::begin(&options, &cache, "held").is_none(),
        "the photograph read past the budget"
    );
    let (_, given) = held_reusing(&options, &cache_dir);
    assert!(!given);
    let (_, given) = held_reusing(&options, &cache_dir);
    assert!(!given, "a tree over the budget was given again");
    assert_eq!(kept_answers(&cache_dir, 0), 0);
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cache_dir);
}

/// TWO CALLERS THAT ANALYSE ONE TREE DIFFERENTLY — the command line, and a
/// server bounded by its workspace — each keep their call answers, rather
/// than each finding the other's and answering every call again.
#[test]
fn two_callers_of_one_tree_keep_a_store_of_call_answers_each() {
    let root = tree();
    let cache_dir = scratch("store");
    let cache = ParseCache::open(&cache_dir).expect("open");
    let alone = AnalyzeOptions {
        root: root.clone(),
        ..AnalyzeOptions::default()
    };
    let bounded = AnalyzeOptions {
        containment_root: Some(root.parent().expect("parent").to_path_buf()),
        ..alone.clone()
    };
    for options in [&alone, &bounded] {
        muundo_core::analyze_with_parse_cache(options, &CancellationToken::new(), Some(&cache))
            .expect("analysis succeeds");
    }
    let stores = || {
        walk(&cache_dir)
            .into_iter()
            .filter(|p| {
                p.parent()
                    .and_then(|d| d.file_name())
                    .is_some_and(|d| d == "calls")
                    && p.extension().is_none()
            })
            .count()
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while stores() < 2 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(stores(), 2);
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cache_dir);
}

/// THE ORDER OF A REPORT IS AN INPUT TO WHOEVER DIFFS IT. leveldb's
/// `call_edges` listed the `operator==` calls in another order on every
/// run — they were gathered file by file out of a hash map — and snappy's
/// calls on a template parameter came out of a set. Twelve files of
/// comparisons and four writers make a reordering all but certain if
/// anything is read in a hash's order: the report is the same, byte for byte,
/// on every analysis, from a cold cache and from a warm one.
#[test]
fn a_report_is_the_same_byte_for_byte_on_every_run() {
    let root = scratch("order");
    put(
        &root,
        "key.h",
        "#define KV_CHECK(c) if (!(c)) return false\nnamespace kv {\nclass Key {\n public:\n  int v;\n};\ninline bool operator==(const Key& a, const Key& b) { return a.v == b.v; }\n}  // namespace kv\n",
    );
    for i in 0..12 {
        put(
            &root,
            &format!("use{i:02}.cc"),
            &format!("#include \"key.h\"\nnamespace kv {{\nbool same{i}(const Key& a, const Key& b) {{\n  return a == b;\n}}\n}}  // namespace kv\n"),
        );
    }
    let mut writers = String::from("namespace w {\n");
    for name in ["A", "B", "C", "D"] {
        writers.push_str(&format!(
            "class {name}Writer {{\n public:\n  void Append(int n) {{}}\n}};\n"
        ));
    }
    writers.push_str("template <class Writer> void Fill(Writer* writer) {\n  writer->Append(1);\n}\nvoid Run(AWriter* a, BWriter* b, CWriter* c, DWriter* d) {\n  Fill(a);\n  Fill(b);\n  Fill(c);\n  Fill(d);\n}\n}  // namespace w\n");
    put(&root, "writers.cc", &writers);
    let text = |value: &serde_json::Value| serde_json::to_string(value).expect("text");
    let first = text(&analyse(&root, None));
    for _ in 0..3 {
        assert_eq!(
            text(&analyse(&root, None)),
            first,
            "a second run reorders nothing"
        );
    }
    let cache_dir = scratch("order-store");
    let cold = ParseCache::open(&cache_dir).expect("open");
    assert_eq!(text(&analyse(&root, Some(&cold))), first, "a cold cache");
    let warm = ParseCache::open(&cache_dir).expect("reopen");
    assert_eq!(text(&analyse(&root, Some(&warm))), first, "a warm cache");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cache_dir);
}
