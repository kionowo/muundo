//! `max_call_text_bytes`: what a file's calls may keep of the text they were
//! made on.

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> std::path::PathBuf {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-call-text-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch dir");
    dir
}

/// A Rust builder chain of `links` calls to `step`, ended by `done`.
fn a_chain_of(dir: &std::path::Path, links: usize) {
    let steps: String = (0..links).map(|i| format!(".step({i})")).collect();
    std::fs::write(
        dir.join("lib.rs"),
        format!(
            "pub struct B;\nimpl B {{\n pub fn new() -> B {{ B }}\n \
             pub fn step(self, x: u32) -> B {{ self }}\n \
             pub fn done(self) -> u32 {{ 1 }}\n}}\n\
             pub fn make() -> u32 {{\n B::new(){steps}.done()\n}}\n"
        ),
    )
    .unwrap();
}

fn analysed(dir: &std::path::Path, max_call_text_bytes: u64) -> muundo_core::AnalysisReport {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        max_call_text_bytes,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

/// Within the budget, every call of the chain is typed through it; past the
/// budget, the later calls keep their own name behind `<cut>`, and the file is
/// named as read in part.
#[test]
fn calls_past_the_budget_keep_their_name_and_the_file_says_so() {
    let dir = scratch("chain");
    a_chain_of(&dir, 40);
    let whole = analysed(&dir, muundo_core::DEFAULT_MAX_CALL_TEXT_BYTES);
    assert!(
        whole.partial_analysis.is_empty(),
        "{:?}",
        whole.partial_analysis
    );
    assert!(
        whole
            .call_edges
            .iter()
            .filter(|e| e.callee.ends_with("::step"))
            .count()
            == 40,
        "every step resolves within the budget"
    );

    let cut = analysed(&dir, 2_000);
    let notes: Vec<_> = cut
        .partial_analysis
        .iter()
        .filter(|n| n.stage == "call_text_budget")
        .collect();
    assert_eq!(notes.len(), 1, "{:?}", cut.partial_analysis);
    assert_eq!(notes[0].file.as_deref(), Some("lib.rs"));
    assert!(!cut.is_complete());
    assert!(
        cut.call_edges
            .iter()
            .any(|e| e.wrote.as_deref() == Some("<cut>.step") || e.callee == "<cut>.step"),
        "a call past the budget keeps its own name"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A report made with the default does not write the field, so its bytes and
/// its snapshot id are what they were; one made with another value writes it.
#[test]
fn only_a_budget_other_than_the_default_is_written() {
    let dir = scratch("written");
    a_chain_of(&dir, 3);
    let written = |bytes| {
        serde_json::to_value(analysed(&dir, bytes)).unwrap()["analyzer_provenance"]["configuration"]
            .get("max_call_text_bytes")
            .cloned()
    };
    assert_eq!(written(muundo_core::DEFAULT_MAX_CALL_TEXT_BYTES), None);
    assert_eq!(written(1_000), Some(serde_json::json!(1_000)));
    let _ = std::fs::remove_dir_all(&dir);
}
