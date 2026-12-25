//! `muundo query` as an agent uses it: words instead of exact names, the tree
//! as it is instead of a snapshot kept by hand, and the code at each place.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_muundo");

/// A throwaway directory that belongs to exactly this call.
fn scratch(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-cli-asking-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// Run muundo against the store in `store`, and return its exit code and
/// standard output.
fn muundo(store: &Path, args: &[&str]) -> (i32, String) {
    let out = Command::new(BIN)
        .env("MUUNDO_SNAPSHOT_DIR", store)
        .args(args)
        .output()
        .expect("run muundo");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr),
    )
}

/// A tree with a loader, a caller of it, and two methods named `rank`.
fn tree(root: &Path) {
    let files = [
        ("app/catalog.py", "class Catalog:\n    def rank(self):\n        return 1\n\n\ndef load_catalog():\n    return Catalog()\n"),
        ("app/main.py", "from app.catalog import load_catalog\n\n\ndef start():\n    return load_catalog()\n"),
        ("app/other.py", "class Other:\n    def rank(self):\n        return 2\n"),
    ];
    for (path, text) in files {
        std::fs::create_dir_all(root.join(path).parent().expect("dir")).expect("dir");
        std::fs::write(root.join(path), text).expect("source");
    }
}

#[test]
fn words_find_the_place_and_the_text_shows_the_code() {
    let (dir, store) = (scratch("tree"), scratch("store"));
    tree(&dir);
    let root = dir.to_string_lossy().to_string();
    let (code, out) = muundo(
        &store,
        &[
            "query",
            "search",
            "load",
            "catalog",
            "--current",
            &root,
            "--format",
            "text",
            "--excerpts",
        ],
    );
    assert_eq!(code, 0, "{out}");
    let lines: Vec<&str> = out.lines().collect();
    assert!(
        lines[0].starts_with("snapshot ") && lines[0].contains("(analysed now)"),
        "{out}"
    );
    assert_eq!(
        lines[1], "app/catalog.py:6  app/catalog.py::load_catalog",
        "{out}"
    );
    assert_eq!(lines[2].trim(), "6 | def load_catalog():", "{out}");

    // The second question reuses the snapshot: nothing moved.
    let (_, again) = muundo(
        &store,
        &[
            "query",
            "callers",
            "load_catalog",
            "--current",
            &root,
            "--format",
            "text",
        ],
    );
    assert!(!again.contains("analysed now"), "{again}");
    assert!(
        again.contains("app/main.py:5  app/main.py::start  [in_tree]"),
        "{again}"
    );

    // A short name two declarations answer to is refused, naming both.
    let (code, ambiguous) = muundo(&store, &["query", "entity", "rank", "--current", &root]);
    assert_eq!(code, 2, "{ambiguous}");
    assert!(
        ambiguous.contains("\"reason\": \"entity_ambiguous\""),
        "{ambiguous}"
    );
    assert!(
        ambiguous.contains("app/catalog.py::Catalog::rank")
            && ambiguous.contains("app/other.py::Other::rank")
    );
    let (code, one) = muundo(
        &store,
        &["query", "entity", "Catalog.rank", "--current", &root],
    );
    assert_eq!(code, 0, "{one}");
    assert!(
        one.contains("\"qualified_name\": \"app/catalog.py::Catalog::rank\""),
        "{one}"
    );

    // An edited file: the next answer is about the new tree, and says so.
    std::fs::write(
        dir.join("app/catalog.py"),
        "def load_catalog():\n    return 0\n",
    )
    .expect("edit");
    let (_, edited) = muundo(
        &store,
        &[
            "query",
            "search",
            "rank",
            "--current",
            &root,
            "--format",
            "text",
        ],
    );
    assert!(edited.contains("analysed now"), "{edited}");
    assert!(!edited.contains("Catalog::rank"), "{edited}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&store);
}

#[test]
fn a_label_names_a_snapshot_and_an_excerpt_is_never_from_a_changed_file() {
    let (dir, store) = (scratch("labelled"), scratch("labelled-store"));
    tree(&dir);
    let root = dir.to_string_lossy().to_string();
    let (code, saved) = muundo(
        &store,
        &[
            "snapshot",
            "save",
            "--root",
            &root,
            "--label",
            "the-catalog",
        ],
    );
    assert_eq!(code, 0, "{saved}");
    let (code, out) = muundo(
        &store,
        &[
            "query",
            "search",
            "load",
            "--snapshot",
            "the-catalog",
            "--excerpts",
        ],
    );
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("\"text\": \"def load_catalog():\\n    return Catalog()\""),
        "{out}"
    );

    std::fs::write(
        dir.join("app/catalog.py"),
        "\n\n\n\n\ndef load_catalog():\n    return 0\n",
    )
    .expect("edit");
    let (_, stale) = muundo(
        &store,
        &[
            "query",
            "search",
            "load",
            "--snapshot",
            "the-catalog",
            "--excerpts",
        ],
    );
    assert!(
        stale.contains("\"unavailable\": \"changed_since_snapshot\""),
        "{stale}"
    );

    let (code, bad) = muundo(&store, &["query", "summary", "--format", "yaml"]);
    assert_eq!(code, 2, "{bad}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&store);
}

#[test]
fn install_declares_the_server_and_uninstall_takes_it_back() {
    let dir = scratch("install");
    std::fs::write(dir.join("CLAUDE.md"), "# Ours\n").expect("write");
    let repo = dir.to_string_lossy().to_string();
    let store = scratch("install-store");
    let (code, out) = muundo(&store, &["install", "claude", "--dir", &repo]);
    assert_eq!(code, 0, "{out}");
    let config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join(".mcp.json")).expect("written"))
            .expect("json");
    assert!(config["mcpServers"]["muundo"]["command"]
        .as_str()
        .is_some_and(|c| c.ends_with("muundo-mcp")));
    let notes = std::fs::read_to_string(dir.join("CLAUDE.md")).expect("read");
    assert!(
        notes.starts_with("# Ours\n") && notes.contains("muundo:begin"),
        "{notes}"
    );
    let (code, _) = muundo(&store, &["uninstall", "claude", "--dir", &repo]);
    assert_eq!(code, 0);
    assert!(!dir.join(".mcp.json").exists());
    assert_eq!(
        std::fs::read_to_string(dir.join("CLAUDE.md")).expect("read"),
        "# Ours\n"
    );
    let (code, _) = muundo(&store, &["install", "cursor", "--dir", &repo]);
    assert_eq!(code, 2, "an agent muundo does not know is refused");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&store);
}
