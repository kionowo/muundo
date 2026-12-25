//! The code at the line an answer names — read from the tree, and only when
//! the file is still the one the snapshot read.
//!
//! An answer from the index is a list of places: a declaration at
//! `src/rank.rs:42`, a call at `src/main.rs:17`. Whoever asked then opens each
//! file to see what is there. An excerpt saves that step, and it would be easy
//! to save it wrongly: the snapshot is from some time ago, and the line in the
//! file today may be another line entirely. So each file is hashed first, with
//! the digest the snapshot recorded for it, and an excerpt is given only when
//! the two are the same. Otherwise the place says why there is none —
//! `changed_since_snapshot`, `missing`, `unreadable`, `not_in_snapshot` — and
//! the answer itself is unchanged.

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::Path;

use serde_json::{json, Value};

/// How many lines an excerpt holds unless asked otherwise: the head of a
/// declaration, or a call and what follows it.
pub const EXCERPT_LINES: usize = 8;

/// The most a file may hold for an excerpt to be read from it.
const MAX_EXCERPT_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Give every place in `answer` — an object with a `file_path` and a
/// `line_number` — the lines of code there, up to `max_lines` and never past
/// its `end_line`, read from the tree at `root`.
pub fn attach(
    answer: &mut Value,
    root: &Path,
    recorded: &BTreeMap<String, String>,
    max_lines: usize,
) {
    let pinned = crate::verify_path::PinnedRoot::pin(root).ok();
    let mut files: HashMap<String, Result<Vec<String>, &'static str>> = HashMap::new();
    let mut read = |path: &str| -> Result<Vec<String>, &'static str> {
        files
            .entry(path.to_string())
            .or_insert_with(|| lines_of(pinned.as_ref(), path, recorded))
            .clone()
    };
    walk(answer, &mut read, max_lines.max(1));
}

/// Visit every object of the answer, children first.
fn walk(
    value: &mut Value,
    read: &mut dyn FnMut(&str) -> Result<Vec<String>, &'static str>,
    max_lines: usize,
) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(|v| walk(v, read, max_lines)),
        Value::Object(fields) => {
            for v in fields.values_mut() {
                walk(v, read, max_lines);
            }
            let place = (
                fields.get("file_path").and_then(Value::as_str),
                fields.get("line_number").and_then(Value::as_u64),
            );
            if let (Some(path), Some(line)) = place {
                let end = fields.get("end_line").and_then(Value::as_u64);
                let excerpt = excerpt_at(read(path), line, end, max_lines);
                fields.insert("excerpt".to_string(), excerpt);
            }
        }
        _ => {}
    }
}

/// The excerpt of one place, or why there is none.
fn excerpt_at(
    lines: Result<Vec<String>, &'static str>,
    line: u64,
    end: Option<u64>,
    max_lines: usize,
) -> Value {
    let lines = match lines {
        Ok(lines) => lines,
        Err(why) => return json!({ "unavailable": why }),
    };
    let first = line.max(1) as usize;
    let last = end
        .map_or(first, |end| end as usize)
        .max(first)
        .min(first + max_lines - 1)
        .min(lines.len());
    if first > lines.len() {
        return json!({ "unavailable": "past_the_end" });
    }
    json!({ "from": first, "text": lines[first - 1..last].join("\n") })
}

/// A file's lines, when it still hashes to what the snapshot recorded.
fn lines_of(
    pinned: Option<&crate::verify_path::PinnedRoot>,
    path: &str,
    recorded: &BTreeMap<String, String>,
) -> Result<Vec<String>, &'static str> {
    let want = recorded.get(path).ok_or("not_in_snapshot")?;
    let pinned = pinned.ok_or("unreadable")?;
    let file = pinned.open(&pinned.path().join(path)).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "missing"
        } else {
            "unreadable"
        }
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_EXCERPT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "unreadable")?;
    if bytes.len() as u64 > MAX_EXCERPT_FILE_BYTES {
        return Err("unreadable");
    }
    if blake3::hash(&bytes).to_hex().as_str() != want {
        return Err("changed_since_snapshot");
    }
    Ok(String::from_utf8_lossy(&bytes)
        .lines()
        .map(str::to_string)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory that belongs to exactly this call.
    fn scratch(tag: &str) -> std::path::PathBuf {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "muundo-excerpt-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    #[test]
    fn an_excerpt_is_given_only_from_the_file_the_snapshot_read() {
        let dir = scratch("same");
        let text = "fn a() {}\nfn b() {\n    a();\n}\n";
        std::fs::write(dir.join("m.rs"), text).expect("write");
        let recorded = BTreeMap::from([(
            "m.rs".to_string(),
            blake3::hash(text.as_bytes()).to_hex().to_string(),
        )]);
        let mut answer = json!({ "result": [
            { "file_path": "m.rs", "line_number": 2, "end_line": 4 },
            { "file_path": "m.rs", "line_number": 3 },
            { "file_path": "gone.rs", "line_number": 1 },
        ]});
        attach(&mut answer, &dir, &recorded, 8);
        assert_eq!(
            answer["result"][0]["excerpt"],
            json!({ "from": 2, "text": "fn b() {\n    a();\n}" })
        );
        assert_eq!(
            answer["result"][1]["excerpt"],
            json!({ "from": 3, "text": "    a();" })
        );
        assert_eq!(
            answer["result"][2]["excerpt"],
            json!({ "unavailable": "not_in_snapshot" })
        );

        std::fs::write(dir.join("m.rs"), "fn b() {}\n").expect("rewrite");
        let mut answer = json!({ "file_path": "m.rs", "line_number": 2 });
        attach(&mut answer, &dir, &recorded, 8);
        assert_eq!(
            answer["excerpt"],
            json!({ "unavailable": "changed_since_snapshot" })
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_path_outside_the_root_is_never_read() {
        let dir = scratch("inside");
        let outside = scratch("outside");
        std::fs::write(outside.join("secret.rs"), "x").expect("write");
        let escape = format!(
            "../{}/secret.rs",
            outside.file_name().unwrap().to_string_lossy()
        );
        let recorded = BTreeMap::from([(escape.clone(), blake3::hash(b"x").to_hex().to_string())]);
        let mut answer = json!({ "file_path": escape, "line_number": 1 });
        attach(&mut answer, &dir, &recorded, 8);
        assert!(answer["excerpt"]["unavailable"].is_string(), "{answer}");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
