//! Build script: the exact version of the tree-sitter runtime and of each
//! grammar crate, exposed as compile-time env vars, and the digest of the
//! engine that keys the parse cache.
//!
//! The versions are what a report's `analyzer_provenance` names and what
//! `parser::verify_versions()` compares with the pinned major.minor constants
//! at start-up. In a checkout they come from the workspace `Cargo.lock`; built
//! from crates.io, where no lock is beside the crate, from the exact `=x.y.z`
//! pins of this crate's own (published) manifest — see `build/identity.rs`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

#[path = "build/identity.rs"]
mod identity;

/// Emit one `cargo:rustc-env` per grammar crate, `MUUNDO_LOCK_READ`, and
/// `MUUNDO_SOURCE_FINGERPRINT`.
///
/// `MUUNDO_LOCK_READ` is `1` when every version came from the workspace
/// `Cargo.lock`, and `0` when some or all came from the manifest's exact pins —
/// a crate built from crates.io. Either source names the version Cargo
/// built: an exact pin admits no other. A version neither names is emitted
/// empty.
fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let workspace = manifest_dir.parent().unwrap_or(&manifest_dir).to_path_buf();
    let lock_path = workspace.join("Cargo.lock");
    let manifest_path = manifest_dir.join("Cargo.toml");
    println!("cargo:rerun-if-changed={}", lock_path.display());
    println!("cargo:rerun-if-changed={}", manifest_path.display());
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build");

    // The lock beside the crate's DIRECTORY, a workspace's. The `Cargo.lock`
    // `cargo package` puts inside the published crate is not read: it is the
    // one muundo resolved, not the consumer's. The manifest's pins are what
    // the consumer's build is held to.
    let lock = fs::read_to_string(&lock_path).ok();
    let manifest = fs::read_to_string(&manifest_path).ok();
    if lock.is_none() {
        // Built from crates.io: expected, and the manifest's pins stand in.
        eprintln!(
            "muundo-core: no Cargo.lock at {}; grammar versions are the exact pins of {}",
            lock_path.display(),
            manifest_path.display()
        );
    }
    let (all_from_lock, versions) =
        identity::grammar_versions(lock.as_deref(), manifest.as_deref());
    for (env_var, version) in &versions {
        println!("cargo:rustc-env={env_var}={version}");
    }
    println!(
        "cargo:rustc-env=MUUNDO_LOCK_READ={}",
        if all_from_lock { 1 } else { 0 }
    );
    emit_source_fingerprint(&manifest_dir, &workspace, &versions);
}

/// Emit `MUUNDO_SOURCE_FINGERPRINT`: one digest of everything that decides
/// what a file parses into — this crate's source and manifest, the vendored
/// grammars and the lock when they are there, and the exact version of every
/// grammar whichever source named it.
///
/// The parse cache is keyed on it. `CARGO_PKG_VERSION` cannot do that job: it
/// stays `0.1.0` across every commit, so a cache keyed on it would serve the
/// facts an older extractor produced to a newer one, and nothing would say so.
/// Built from crates.io there is neither lock nor vendored grammar beside the
/// crate, and the versions are what keep two grammar patches apart. A miss
/// costs one parse; a stale hit is a wrong answer.
fn emit_source_fingerprint(manifest_dir: &Path, workspace: &Path, versions: &[(&str, String)]) {
    let src = manifest_dir.join("src");
    let grammars = workspace.join("grammars");
    println!("cargo:rerun-if-changed={}", src.display());
    println!("cargo:rerun-if-changed={}", grammars.display());

    let mut files = Vec::new();
    collect_files(&src, &mut files);
    collect_files(&grammars, &mut files);
    files.push(manifest_dir.join("Cargo.toml"));
    files.push(workspace.join("Cargo.lock"));
    files.sort();

    // Paths are hashed relative to the workspace, so two checkouts of one
    // commit share a cache. A file that is not there hashes as empty.
    let contents = files.into_iter().map(|file| {
        let relative = file.strip_prefix(workspace).unwrap_or(&file);
        let name = relative.to_string_lossy().into_owned();
        (name, fs::read(&file).unwrap_or_default())
    });
    println!(
        "cargo:rustc-env=MUUNDO_SOURCE_FINGERPRINT={:016x}",
        identity::fingerprint(contents, versions)
    );
}

/// Every regular file under `dir`, recursively; nothing when it is absent.
fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => collect_files(&path, out),
            Ok(kind) if kind.is_file() => out.push(path),
            _ => {}
        }
    }
}
