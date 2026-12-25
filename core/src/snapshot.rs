//! One name for one analysis.
//!
//! A report already says everything that decided its answers — the digest of
//! every source file it read, every configuration it consumed, every place a
//! configuration had to stay absent, the options it ran with and the engine
//! that ran them. What it could not do is say all of that in ONE string, so
//! two reports could not be compared, cached or referred to without carrying
//! the whole document around.
//!
//! [`snapshot_id`] is that string: a BLAKE3 digest over those inputs, and over
//! nothing else.
//!
//! # What is deliberately NOT in it
//!
//! * **The findings.** Entities, call edges, metrics. The id names what was
//!   analysed, not what was found — so a change in the engine's output for
//!   unchanged inputs shows up as a report that differs at the same id, which
//!   is exactly the thing worth seeing.
//! * **`extracted_at` and `analyzed_at`.** Two runs of the same build over the
//!   same tree are the same snapshot; a clock is not an input.
//! * **`repository_name` and any path to the root.** The same tree analysed at
//!   another path is the same snapshot. A directory name is not evidence.
//! * **`analyzer_provenance.program`.** The binary that ran the engine — `muundo`
//!   or a program built on it — and what it records beside its name. The same
//!   engine, grammars and language modules over the same bytes and options
//!   read the same thing whichever binary links them; what a program adds that
//!   does change the reading is a language module, which is in.
//!
//! # What IS in it, and why each one changes the answer
//!
//! The engine build and every grammar version (a parser upgrade reads the same
//! bytes differently), the options (`--languages rust` sees another tree than
//! no filter), the source digests, the configuration digests, and the recorded
//! absences (a `tsconfig.json` that did not exist re-points every alias when it
//! appears — the files are unchanged and the answers are not).
//!
//! # A git revision is not this
//!
//! It is context to attach beside it. An uncommitted tree has no revision, and
//! one revision analysed with two option sets is two snapshots. Identity comes
//! from what was read.

use crate::models::AnalysisReport;

/// The version of the digest recipe itself, so an id made by a later rule can
/// never be mistaken for one made by this rule.
const RECIPE: &str = "muundo-snapshot-v2";

/// The lines of [`snapshot_id`] that name what produced the report: the engine,
/// its grammars, any language server and any language module.
fn engine_lines(p: &crate::models::AnalyzerProvenance, line: &mut impl FnMut(&str, &str)) {
    line("engine", &p.muundo_version);
    line("tree_sitter", &p.tree_sitter_version);
    for (grammar, version) in &p.grammar_versions {
        // A BTreeMap, so the order is the map's and not the run's.
        line("grammar", &format!("{grammar}={version}"));
    }
    // A LANGUAGE SERVER IS PART OF WHAT PRODUCED THIS REPORT. Its answer is a
    // function of the toolchain and the project, so two runs under different
    // toolchains are two different analyses; without this they would carry the
    // same id and different content, and `verify` would pass on one it should
    // refuse.
    for (resolver, identity) in &p.resolvers {
        line("resolver", &format!("{resolver}={identity}"));
    }
    // A LANGUAGE MODULE IS ENGINE CODE TOO, and not this crate's. Under its own
    // tag and only where there is one: a report made with none keeps its id.
    for (language, build) in &p.language_modules {
        line("language_module", &format!("{language}={build}"));
    }
}

/// The id of the analysis this report came from: BLAKE3 over its inputs.
///
/// Deterministic, and independent of where the tree sits or when it was read.
/// The same build, options and bytes give the same id on any machine.
pub fn snapshot_id(report: &AnalysisReport) -> String {
    let mut hasher = blake3::Hasher::new();
    let mut line = |label: &str, value: &str| {
        // Length-prefixed, so no value can spell a field separator and shift
        // the meaning of the next one.
        hasher.update(label.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(&(value.len() as u64).to_le_bytes());
        hasher.update(value.as_bytes());
        hasher.update(b"\x1e");
    };

    line("recipe", RECIPE);
    line("schema", &report.version);

    engine_lines(&report.analyzer_provenance, &mut line);

    // The options, as the report itself records them. `None` is a report that
    // did not record them, which is a different snapshot from one that ran
    // with the defaults — and says so rather than borrowing a default.
    match report.configuration() {
        Some(config) => line(
            "configuration",
            &serde_json::to_string(config).unwrap_or_default(),
        ),
        None => line("configuration", "<unrecorded>"),
    }

    // Sorted by construction: `file_hashes` is a BTreeMap.
    for (path, hash) in &report.file_hashes {
        line("source", &format!("{path}={hash}"));
    }

    // Vecs, so sort the rendered lines rather than trusting the walk order:
    // two analyses of one tree must agree even if the walk visited it in
    // another order.
    for entry in rendered_inputs(&report.config_inputs) {
        line("config", &entry);
    }

    for entry in rendered_selections(&report.config_selections) {
        line("selection", &entry);
    }
    // The `go.mod` walk, the same evidence for Go. Under its own tag, and
    // only where there is one: a report that read no Go keeps the id it had.
    for entry in rendered_selections(&report.module_selections) {
        line("module_selection", &entry);
    }
    // And the `composer.json` walk for PHP, the same way.
    for entry in rendered_selections(&report.composer_selections) {
        line("composer_selection", &entry);
    }

    // Completeness is input evidence, not a finding. A file we declined to
    // read or a stage that stopped early changes the evidence behind every
    // answer, even where the files that were read are unchanged.
    for (tag, entry) in rendered_completeness(report) {
        line(tag, &entry);
    }

    hasher.finalize().to_hex().to_string()
}

/// Files skipped and stages cut short, as the id reads them: tagged lines,
/// each kind sorted.
fn rendered_completeness(report: &AnalysisReport) -> Vec<(&'static str, String)> {
    let mut skipped: Vec<String> = report
        .skipped_files
        .iter()
        .map(|file| {
            let code = file
                .reason_code
                .map(|reason| reason.code())
                .unwrap_or("unclassified");
            format!("{}|{}|{}", file.path, code, file.reason)
        })
        .collect();
    skipped.sort();
    let mut partial: Vec<String> = report
        .partial_analysis
        .iter()
        .map(|note| format!("{}|{}", note.stage, note.detail))
        .collect();
    partial.sort();
    skipped
        .into_iter()
        .map(|entry| ("skipped", entry))
        .chain(partial.into_iter().map(|entry| ("partial", entry)))
        .collect()
}

/// Configurations read, as the id reads them: `path=hash|kind`, sorted.
fn rendered_inputs(inputs: &[crate::models::ConfigInput]) -> Vec<String> {
    let mut lines: Vec<String> = inputs
        .iter()
        .map(|c| {
            let kind = serde_json::to_string(&c.kind).unwrap_or_default();
            format!("{}={}|{}", c.path, c.hash, kind)
        })
        .collect();
    lines.sort();
    lines
}

/// Configuration records as the id reads them: one line each, sorted, so two
/// analyses of one tree agree whatever order the walk visited it in.
fn rendered_selections(records: &[crate::models::ConfigSelection]) -> Vec<String> {
    let mut lines: Vec<String> = records
        .iter()
        .map(|s| {
            format!(
                "{}|{}|{}|{}",
                s.context,
                s.candidates.join(","),
                s.selected.as_deref().unwrap_or(""),
                s.decided_outside_root,
            )
        })
        .collect();
    lines.sort();
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ConfigInput, ConfigInputKind};

    /// The smallest report this build accepts, built the way a consumer's
    /// would be: parsed, not hand-constructed, so the test cannot drift from
    /// the shape the parser enforces.
    fn report() -> AnalysisReport {
        let document = format!(
            r#"{{"repository_name":"here","extracted_at":"2026-09-20T00:00:00Z",
                 "version":"{}","entities":[],"dependencies":[],"call_edges":[],
                 "metrics_by_entity":{{}},
                 "fragility":{{"score":0.0,"level":"low","risk_factors":[]}},
                 "hotspots":[],"metadata":{{}},
                 "file_hashes":{{"a.py":"aaaa","b.py":"bbbb"}},
                 "analyzer_provenance":{{"muundo_version":"1.0.0",
                   "tree_sitter_version":"0.25.10","grammar_versions":{{}},
                   "analyzed_at":"2026-09-20T00:00:00Z"}}}}"#,
            crate::REPORT_SCHEMA_VERSION,
        );
        serde_json::from_str(&document).expect("the fixture is a report")
    }

    /// The clock and the directory name are not inputs, so they cannot change
    /// the id — otherwise nothing could be compared across two runs.
    #[test]
    fn the_same_inputs_give_the_same_id_whenever_and_wherever_they_are_read() {
        let first = report();
        let mut second = report();
        second.extracted_at = "2031-01-01T12:00:00Z".to_string();
        second.analyzer_provenance.analyzed_at = "2031-01-01T12:00:00Z".to_string();
        second.repository_name = "a-copy-elsewhere".to_string();
        assert_eq!(snapshot_id(&first), snapshot_id(&second));
    }

    /// The binary that ran the engine is not an input: the same analysis made
    /// by `muundo` and by a program built on it — under any licence it
    /// records — has one id.
    #[test]
    fn the_program_that_ran_the_engine_is_not_an_input() {
        let plain = report();
        let mut by_a_program = report();
        by_a_program.analyzer_provenance.program = Some(
            crate::models::ProgramIdentity::new("my-analyzer", "1.0.0")
                .with_detail("application", "ledger"),
        );
        assert_eq!(snapshot_id(&plain), snapshot_id(&by_a_program));
    }

    /// What was FOUND does not name what was READ. A report whose entities
    /// differ at one id is the interesting case, not an impossible one.
    #[test]
    fn what_was_found_does_not_name_what_was_read() {
        let first = report();
        let mut second = report();
        second.entities = serde_json::from_str(
            r#"[{"name":"f","qualified_name":"a.py::f","type":"function",
                 "file_path":"a.py","line_number":1}]"#,
        )
        .expect("an entity");
        assert_eq!(snapshot_id(&first), snapshot_id(&second));
    }

    /// Every input moves it: one byte of source, one file that appeared, one
    /// grammar release, one engine build, one configuration read.
    #[test]
    fn every_input_moves_the_id() {
        let base = snapshot_id(&report());

        let mut changed_source = report();
        changed_source
            .file_hashes
            .insert("a.py".to_string(), "aaab".to_string());
        assert_ne!(base, snapshot_id(&changed_source), "a source byte");

        let mut added_file = report();
        added_file
            .file_hashes
            .insert("c.py".to_string(), "cccc".to_string());
        assert_ne!(base, snapshot_id(&added_file), "a file that appeared");

        let mut changed_grammar = report();
        changed_grammar
            .analyzer_provenance
            .grammar_versions
            .insert("python".to_string(), "0.25.1".to_string());
        assert_ne!(base, snapshot_id(&changed_grammar), "a grammar release");

        let mut changed_engine = report();
        changed_engine.analyzer_provenance.muundo_version = "1.0.1".to_string();
        assert_ne!(base, snapshot_id(&changed_engine), "an engine build");

        let mut changed_config = report();
        changed_config.config_inputs.push(ConfigInput {
            path: "tsconfig.json".to_string(),
            hash: "dddd".to_string(),
            kind: ConfigInputKind::TsConfig,
        });
        assert_ne!(base, snapshot_id(&changed_config), "a configuration read");
    }

    /// A value must not be able to spell the separator between two fields and
    /// pass for the next one: `a.py=aaaa` beside an empty neighbour reads like
    /// two entries unless each value carries its own length.
    #[test]
    fn a_value_cannot_impersonate_the_field_after_it() {
        let mut first = report();
        first.file_hashes.clear();
        first
            .file_hashes
            .insert("a.py=aaaa\u{1e}source\u{1f}b.py".to_string(), String::new());

        let mut second = report();
        second.file_hashes.clear();
        second
            .file_hashes
            .insert("a.py".to_string(), "aaaa".to_string());
        second.file_hashes.insert("b.py".to_string(), String::new());

        assert_ne!(snapshot_id(&first), snapshot_id(&second));
    }
}
