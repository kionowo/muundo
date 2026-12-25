//! The process-wide budget-refusal counter, measured exactly.
//!
//! `configs_refused_for_budget()` is a process-wide accumulator, and it exists
//! for one reader: the `peak_rss` benchmark, which runs a whole analysis and
//! needs one number saying whether the SHARED allowance actually bit. A number
//! that also moves for an oversized config, a cancelled analysis or an
//! unreadable path would let that benchmark pass while measuring something
//! else — which is how two earlier versions of it passed the arrangement they
//! were written to catch.
//!
//! Why here and not beside the resolver: cargo runs each integration-test file
//! in its OWN process, so nothing else can move the counter between two reads.
//! In the library's unit-test binary the same assertion can only be `>= 1`,
//! because its tests run in parallel threads. "Exactly once" needs a process to
//! itself.
//!
//! And why ONE test function: the tests within this file would run in parallel
//! threads too. The cases run in sequence, in one function, for the same
//! reason.

use muundo_core::{analyze, configs_refused_for_budget, AnalyzeOptions};

/// A TypeScript tree whose sources and tsconfig each fit the allowance while
/// their SUM does not — the only shape where a shared budget and a separate one
/// behave differently.
fn write_tree(root: &std::path::Path, source_pad: usize, config_pad: usize) -> (u64, u64) {
    std::fs::create_dir_all(root.join("src")).expect("tree");
    // The module IMPORTS: import resolution is what opens a tsconfig, so a tree
    // of self-contained functions never reads one at all.
    let body = format!(
        "import {{ helper }} from '@app/helper';\nexport function f(a: number): number {{\n    \
         // {}\n    return helper(a);\n}}\n",
        "p".repeat(source_pad),
    );
    std::fs::write(root.join("src/m.ts"), &body).expect("source");
    let helper = "export function helper(a: number): number {\n    return a;\n}\n";
    std::fs::write(root.join("src/helper.ts"), helper).expect("helper");

    let config = format!(
        "{{\"compilerOptions\":{{\"baseUrl\":\".\",\"paths\":{{\"@app/*\":[\"src/*\"]}}}},\
         \"_\":\"{}\"}}",
        " ".repeat(config_pad),
    );
    std::fs::write(root.join("tsconfig.json"), &config).expect("config");
    ((body.len() + helper.len()) as u64, config.len() as u64)
}

#[test]
fn only_a_shared_budget_refusal_moves_the_process_wide_counter() {
    let root = std::env::temp_dir().join(format!("muundo-cfgctr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // The config is deliberately MUCH larger than the sources. The third case
    // below caps the per-file size between the two, and that only isolates the
    // config if the sources still fit: with both near the same size the sources
    // are skipped too, no import is resolved, no config is ever opened, and a
    // counter that was broken would read zero for the wrong reason.
    let (source_bytes, config_bytes) = write_tree(&root, 10_000, 200_000);

    let run = |max_total_bytes: u64, max_file_size: u64| -> u64 {
        let before = configs_refused_for_budget();
        let _ = analyze(&AnalyzeOptions {
            root: root.clone(),
            max_total_bytes,
            max_file_size,
            ..AnalyzeOptions::default()
        });
        configs_refused_for_budget() - before
    };

    // The fixture has to have the discriminating shape, or none of the three
    // measurements below mean anything.
    let allowance = source_bytes + config_bytes - 5_000;
    assert!(
        source_bytes < allowance && config_bytes < allowance,
        "each half must fit the allowance on its own \
         (source={source_bytes}, config={config_bytes}, allowance={allowance})",
    );

    // ONE SHARED ALLOWANCE, and it runs out partway: exactly one refusal.
    assert_eq!(
        run(allowance, u64::MAX),
        1,
        "a config that does not fit what the sources left must be refused, once",
    );

    // ROOM FOR BOTH — what a separate config budget would look like. Nothing
    // may be turned away, or the counter is measuring something other than the
    // shared allowance.
    assert_eq!(
        run((source_bytes + config_bytes) * 2, u64::MAX),
        0,
        "with room for both, no config is refused for want of budget",
    );

    // AN OVERSIZED CONFIG, with budget to spare. The config is skipped, and the
    // BUDGET counter must not move: the per-file cap turned it away, not the
    // allowance.
    assert_eq!(
        run(u64::MAX, config_bytes - 1),
        0,
        "the per-config cap is not the shared budget, and must not be counted as it",
    );

    let _ = std::fs::remove_dir_all(&root);
}
