//! The workspace's lints have to reach the crates they are meant to guard.
//!
//! `[workspace.lints]` in the root manifest is a DECLARATION. A member crate
//! gets none of it unless the member says `[lints] workspace = true`. Nobody
//! did, so `unsafe_code = "warn"` and the clippy set read as enabled in the
//! root manifest while all four crates compiled without them — nineteen
//! `unsafe` sites went unremarked for as long as the rule existed.
//!
//! Adding the block fixes it once. This is what stops the next member from
//! shipping without it, because nothing else would say so: a crate that
//! silently opts out of a lint looks exactly like a crate with nothing to
//! report.

use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    // This test lives in `core/tests/`; the workspace root is its grandparent.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("core/ has a parent")
        .to_path_buf()
}

/// The `members` list of the root manifest, read as text.
///
/// Deliberately not a TOML parser: this test exists so a missing three-line
/// block fails the build, and pulling a parser in to read three lines would
/// add a dependency to the one crate that has to stay light.
fn members(root: &Path) -> Vec<String> {
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("root Cargo.toml");
    let start = manifest
        .find("members")
        .and_then(|i| manifest[i..].find('[').map(|j| i + j + 1))
        .expect("[workspace] has a members list");
    let end = start + manifest[start..].find(']').expect("members list closes");
    manifest[start..end]
        .split(',')
        .map(|m| m.trim().trim_matches('"').to_string())
        .filter(|m| !m.is_empty())
        .collect()
}

#[test]
fn every_workspace_member_inherits_the_workspace_lints() {
    let root = workspace_root();
    let members = members(&root);
    assert!(
        members.len() >= 4,
        "expected at least core, cli, server and python; found {members:?}",
    );

    let mut missing = Vec::new();
    // THE VENDORED GRAMMARS are upstream's code with one fix each, members
    // only so they are packaged with the rest; muundo's lints are not theirs
    // to answer, and their bindings are `unsafe` by construction.
    for member in members.iter().filter(|m| !m.starts_with("grammars/")) {
        let manifest = root.join(member).join("Cargo.toml");
        let text = match std::fs::read_to_string(&manifest) {
            Ok(t) => t,
            // A member listed but not checked out is somebody else's problem;
            // this test is about the ones that are here.
            Err(_) => continue,
        };
        // `[lints]` followed by `workspace = true`, in that order, with only
        // blank lines or comments between.
        let inherits = text.find("[lints]").is_some_and(|i| {
            text[i..]
                .lines()
                .skip(1)
                .take_while(|l| !l.trim_start().starts_with('['))
                .any(|l| l.split_whitespace().collect::<Vec<_>>() == ["workspace", "=", "true"])
        });
        if !inherits {
            missing.push(member.clone());
        }
    }

    assert!(
        missing.is_empty(),
        "these workspace members do not inherit the workspace lints: {missing:?}.\n\
         Add this to each of their Cargo.toml files:\n\n    [lints]\n    workspace = true\n\n\
         Without it `[workspace.lints]` in the root manifest applies to nothing in \
         that crate, and a rule that applies to nothing is not a rule.",
    );
}

#[test]
fn the_workspace_actually_declares_the_lints_being_inherited() {
    // The inheritance above is worth nothing if the root declares no lints:
    // every member would dutifully inherit an empty set and the test would
    // still pass.
    let manifest =
        std::fs::read_to_string(workspace_root().join("Cargo.toml")).expect("root Cargo.toml");
    assert!(
        manifest.contains("[workspace.lints.rust]"),
        "the root manifest must declare the rust lints the members inherit",
    );
    assert!(
        manifest.contains("unsafe_code"),
        "`unsafe_code` is the lint this whole arrangement exists for",
    );
}
