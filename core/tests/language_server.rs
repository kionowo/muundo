//! A language server places what reading the source cannot, and says so.
//!
//! Opt-in, because it needs what muundo otherwise does not: a project the
//! server can open. Measured on `anyhow` against rustc's own debug info, the
//! call sites muundo places correctly go from **59 to 119 of 120**.
//!
//! The test needs `rust-analyzer` on PATH and a network-free cargo project. It
//! SKIPS rather than fails when the server is absent: a machine without one is
//! not a machine where muundo is broken.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway crate that belongs to exactly this call.
fn crate_at(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-lsp-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).expect("scratch dir");
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    dir
}

/// Is a server available to ask?
fn server_available() -> bool {
    std::process::Command::new("rust-analyzer")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn a_server_places_a_call_and_the_report_names_it() {
    if !server_available() {
        return; // no server here; nothing to say about one
    }
    let dir = crate_at("places");
    // `v.len()` is a method on a receiver whose type muundo does not track, so
    // reading the source leaves it `undetermined`. The server knows.
    std::fs::write(
        dir.join("src/lib.rs"),
        "pub fn width(v: &Vec<u8>) -> usize {\n    v.len()\n}\n",
    )
    .unwrap();

    let plain = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let asked = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        language_server: Some("rust-analyzer".to_string()),
        language_server_budget: 16,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let resolution = |r: &muundo_core::AnalysisReport| {
        r.call_edges
            .iter()
            .find(|e| e.callee.ends_with("len"))
            .map(|e| (e.resolution, e.resolved_by.clone()))
    };
    // Reading the source alone cannot PLACE `v.len()` — but it can say the
    // call left: this tree declares neither `v` nor `len`, so `Vec::len` is
    // somewhere else. What the server adds is the declaration itself.
    assert_eq!(
        resolution(&plain),
        Some((Some(muundo_core::models::CallResolution::Outside), None)),
        "reading the source alone cannot place a method on a receiver",
    );
    let (placed, by) = resolution(&asked).expect("the edge is still reported");
    assert_eq!(
        placed,
        Some(muundo_core::models::CallResolution::Outside),
        "the server finds `Vec::len` in the standard library, which is outside \
         this tree — evidence muundo could not produce on its own",
    );
    assert!(
        by.is_some_and(|name| name.starts_with("rust-analyzer")),
        "and the edge names what proved it: {:?}",
        asked.analyzer_provenance.resolvers,
    );

    // THE SNAPSHOT MUST NOT BE THE SAME. A server's answer depends on a
    // toolchain this machine happens to have; two runs under different ones
    // are two analyses, and sharing an id would let `verify` pass on a report
    // it should refuse.
    assert_ne!(
        muundo_core::snapshot::snapshot_id(&plain),
        muundo_core::snapshot::snapshot_id(&asked),
        "asking a server is part of what produced the report",
    );
    assert!(
        asked
            .analyzer_provenance
            .resolvers
            .contains_key("rust-analyzer"),
        "and the provenance names it: {:?}",
        asked.analyzer_provenance.resolvers,
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_report_made_with_a_server_is_not_replayed_by_a_verifier_without_one() {
    if !server_available() {
        return;
    }
    let dir = crate_at("verify");
    std::fs::write(
        dir.join("src/lib.rs"),
        "pub fn f(v: &Vec<u8>) -> usize { v.len() }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        language_server: Some("rust-analyzer".to_string()),
        language_server_budget: 8,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let verdict = muundo_core::verify::verify(
        &report,
        &dir,
        None,
        muundo_core::verify::VerifyLimits::default(),
        &muundo_core::cancel::CancellationToken::new(),
    )
    .expect("a verdict, not a refusal");
    assert_eq!(
        verdict.reproduction.state, "not_attempted",
        "a replay that asks nobody would compare against a WEAKER analysis: {:?}",
        verdict.reproduction,
    );
    assert_eq!(verdict.reproduction.reason, "resolver_absent");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A message with a `method` is a REQUEST, even when it carries an id.
///
/// A server numbers its own requests from 1, exactly as the client does. The
/// Ada server asks `window/workDoneProgress/create` with id 1 before it
/// answers anything, and a client matching on the id alone read that question
/// as the answer to its own first question: on ada-util, 14 411 call sites and
/// not one placed, with the server perfectly healthy.
///
/// The stand-in is a five-line server: it asks first, then answers. A real one
/// is not needed to pin the rule, and this runs anywhere Python does.
#[test]
fn a_question_from_the_server_is_not_an_answer() {
    let dir = crate_at("interleaved");
    std::fs::write(
        dir.join("src/lib.rs"),
        "pub fn f(v: &Vec<u8>) -> usize {\n    v.len()\n}\n",
    )
    .unwrap();
    let script = dir.join("server.py");
    std::fs::write(
        &script,
        r#"import json, sys

def read():
    head = b""
    while not head.endswith(b"\r\n\r\n"):
        byte = sys.stdin.buffer.read(1)
        if not byte:
            return None
        head += byte
    size = int(
        [l for l in head.split(b"\r\n") if l.lower().startswith(b"content-length")][0]
        .split(b":")[1]
    )
    return json.loads(sys.stdin.buffer.read(size))

def write(obj):
    body = json.dumps(obj).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
    sys.stdout.buffer.flush()

while True:
    message = read()
    if message is None:
        break
    if message.get("method") == "initialize":
        # A QUESTION FIRST, carrying the same id the client used.
        write({"jsonrpc": "2.0", "id": message["id"],
               "method": "window/workDoneProgress/create",
               "params": {"token": "t"}})
        write({"jsonrpc": "2.0", "id": message["id"],
               "result": {"capabilities": {}, "serverInfo": {"version": "0.0.0"}}})
    elif message.get("method") == "textDocument/definition":
        write({"jsonrpc": "2.0", "id": message["id"],
               "method": "window/workDoneProgress/create",
               "params": {"token": "t"}})
        write({"jsonrpc": "2.0", "id": message["id"], "result": []})
"#,
    )
    .unwrap();

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        language_server: Some(format!("python3 {}", script.display())),
        language_server_budget: 8,
        // Readiness is two seconds of silence inside this deadline.
        language_server_start_seconds: STARTUP,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");

    let identity = report
        .analyzer_provenance
        .resolvers
        .values()
        .next()
        .cloned()
        .unwrap_or_default();
    assert!(
        !identity.starts_with("unavailable"),
        "the handshake must read past the server's own question: {identity}"
    );
    assert!(
        identity.contains("0.0.0"),
        "the version comes from the REPLY, not from the question: {identity}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// A scriptable stand-in server.
//
// One Python file, told what to do by its first argument. It writes what it
// was asked to a log, one JSON object per line, so a test can check what the
// client SENT — the position, the URI, the answers to the server's own
// questions — rather than only what it recorded.
//
//   log    answer every definition with nothing
//   uri    decode the URIs it is sent, refuse one that names no file, and
//          answer a definition with the declaration at line `DECL`
//   asks   as `uri`, but ask `workspace/configuration` after `initialized`
//          and answer definitions only once that question was answered well
//   opening as `uri`, but the first `didOpen` starts a piece of work: the
//          definition asked during it is answered with nothing, and the
//          work ends just after
//   noisy  after `initialized`, send notifications for ever
//   mute   never answer `initialize`
// ---------------------------------------------------------------------------

const FAKE_SERVER: &str = r#"import json, os, sys, time
from pathlib import Path
from urllib.parse import urlparse
from urllib.request import url2pathname

mode, log = sys.argv[1], sys.argv[2]
extra = sys.argv[3] if len(sys.argv) > 3 else ""

def read():
    head = b""
    while not head.endswith(b"\r\n\r\n"):
        byte = sys.stdin.buffer.read(1)
        if not byte:
            return None
        head += byte
    size = int(
        [l for l in head.split(b"\r\n") if l.lower().startswith(b"content-length")][0]
        .split(b":")[1]
    )
    return json.loads(sys.stdin.buffer.read(size))

def write(obj):
    body = json.dumps(obj).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
    sys.stdout.buffer.flush()

def note(obj):
    with open(log, "a", encoding="utf-8") as f:
        f.write(json.dumps(obj) + "\n")

def to_path(uri):
    parts = urlparse(uri)
    if parts.scheme != "file" or parts.fragment or parts.query:
        return None
    # The platform's own reading: `/C:/x` is `C:\x` on Windows, and the
    # percent-decoding is the same on every platform.
    return url2pathname(parts.path)

configured = False
working = False
while True:
    m = read()
    if m is None:
        break
    method = m.get("method")
    if method == "initialize":
        note({"initialize": m["params"]["rootUri"]})
        if mode == "mute":
            continue
        root = to_path(m["params"]["rootUri"])
        if root is None or not os.path.isdir(root):
            write({"jsonrpc": "2.0", "id": m["id"],
                   "error": {"code": -1, "message": "no such root: " + m["params"]["rootUri"]}})
            continue
        capabilities = {}
        if mode == "log" and extra:
            capabilities["positionEncoding"] = extra
        write({"jsonrpc": "2.0", "id": m["id"],
               "result": {"capabilities": capabilities, "serverInfo": {"version": "9.9.9"}}})
    elif method == "initialized":
        if mode == "noisy":
            while True:
                write({"jsonrpc": "2.0", "method": "window/logMessage",
                       "params": {"type": 4, "message": "still indexing"}})
                time.sleep(0.01)
        if mode == "asks":
            write({"jsonrpc": "2.0", "id": "cfg", "method": "workspace/configuration",
                   "params": {"items": [{"section": "a"}, {"section": "b"}]}})
    elif method is None and m.get("id") == "cfg":
        configured = m.get("result") == [None, None]
        note({"configured": configured})
    elif method == "textDocument/didOpen":
        note({"didOpen": m["params"]["textDocument"]["uri"]})
        if mode == "opening":
            working = True
            write({"jsonrpc": "2.0", "method": "$/progress",
                   "params": {"token": "w", "value": {"kind": "begin", "title": "opening"}}})
    elif method == "textDocument/definition":
        position = m["params"]["position"]
        note({"definition": [position["line"], position["character"]]})
        answer = []
        if working:
            write({"jsonrpc": "2.0", "id": m["id"], "result": answer})
            time.sleep(0.2)
            working = False
            write({"jsonrpc": "2.0", "method": "$/progress",
                   "params": {"token": "w", "value": {"kind": "end"}}})
            continue
        if mode == "intersection":
            answer = [{"uri": Path(extra).as_uri(),
                       "range": {"start": {"line": 0, "character": 0},
                                 "end": {"line": 0, "character": 4}}}]
            write({"jsonrpc": "2.0", "id": m["id"], "result": answer})
            continue
        if mode in ("uri", "opening") or (mode == "asks" and configured):
            path = to_path(m["params"]["textDocument"]["uri"])
            if path is None or not os.path.isfile(path):
                write({"jsonrpc": "2.0", "id": m["id"],
                       "error": {"code": -1, "message": "no such file"}})
                continue
            line = int(extra)
            answer = [{"uri": Path(path).as_uri(),
                       "range": {"start": {"line": line, "character": 4},
                                 "end": {"line": line, "character": 6}}}]
        write({"jsonrpc": "2.0", "id": m["id"], "result": answer})
    elif method == "textDocument/references":
        position = m["params"]["position"]
        note({"references": [position["line"], position["character"]]})
        # The platform's declaration, and the tree's: the type's member on
        # line 1 for the call on line 3, the class's method on line 6 else.
        here = m["params"]["textDocument"]["uri"]
        tree = 1 if position["line"] == 3 else 6
        answer = [{"uri": Path(extra).as_uri(),
                   "range": {"start": {"line": 0, "character": 0},
                             "end": {"line": 0, "character": 4}}},
                  {"uri": here,
                   "range": {"start": {"line": tree, "character": 2},
                             "end": {"line": tree, "character": 6}}}]
        write({"jsonrpc": "2.0", "id": m["id"], "result": answer})
"#;

/// The stand-in server, its log, and the command that runs it.
///
/// Both live in a directory of their own with a plain name: the command is
/// split on whitespace, and the TREE is what a test gives an awkward name.
struct Fake {
    dir: PathBuf,
    log: PathBuf,
}

impl Fake {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "muundo-fake-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("server.py"), FAKE_SERVER).unwrap();
        let log = dir.join("log.jsonl");
        Fake { dir, log }
    }

    fn command(&self, mode: &str, extra: &str) -> String {
        format!(
            "python3 {} {mode} {} {extra}",
            self.dir.join("server.py").display(),
            self.log.display()
        )
    }

    /// Every line of the log that carries `key`.
    fn noted(&self, key: &str) -> Vec<serde_json::Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter_map(|v| v.get(key).cloned())
            .collect()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// How long a stand-in server may take to open the project, in seconds.
///
/// Readiness is a quarter of this in silence, so every test waits that long:
/// 20 gives 5 s of silence and 15 s for `initialize`. Eight was too tight for
/// a Python interpreter starting on a loaded Windows runner, where two of
/// these tests failed with "did not finish opening the project within 8s";
/// sixty made each test wait 15 s.
const STARTUP: u64 = 20;

fn analyze_with(dir: &std::path::Path, command: String, start: u64) -> muundo_core::AnalysisReport {
    muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.to_path_buf(),
        language_server: Some(command),
        language_server_budget: 16,
        language_server_start_seconds: start,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds")
}

fn resolver_note(report: &muundo_core::AnalysisReport) -> String {
    report
        .analyzer_provenance
        .resolvers
        .values()
        .next()
        .cloned()
        .unwrap_or_default()
}

/// The UTF-16 column of the `nth` occurrence of `needle` on `line`.
fn utf16_column(line: &str, needle: &str, nth: usize) -> u64 {
    let byte = line.match_indices(needle).nth(nth).unwrap().0;
    line[..byte].encode_utf16().count() as u64
}

/// TWO CALLS OF ONE NAME ON ONE LINE ARE TWO QUESTIONS.
///
/// The column used to come from searching the line for the name, which finds
/// the first `len` twice: the server was asked about `a.len()` for both edges,
/// so `b.len()` was bound to wherever `a.len()` goes. With the extractor's own
/// column each call is asked about at its own token.
#[test]
fn two_calls_of_one_name_on_one_line_are_asked_about_separately() {
    let dir = crate_at("same-line");
    let line = "pub fn f(a: &Vec<u8>, b: &Vec<u8>) -> usize { a.len() + b.len() }";
    std::fs::write(dir.join("src/lib.rs"), format!("{line}\n")).unwrap();
    let fake = Fake::new("same-line");
    let report = analyze_with(&dir, fake.command("log", ""), STARTUP);
    assert!(
        !resolver_note(&report).starts_with("unavailable"),
        "{}",
        resolver_note(&report)
    );

    let mut asked: Vec<(u64, u64)> = fake
        .noted("definition")
        .iter()
        .map(|p| (p[0].as_u64().unwrap(), p[1].as_u64().unwrap()))
        .collect();
    asked.sort_unstable();
    assert_eq!(
        asked,
        vec![
            (0, utf16_column(line, "len", 0)),
            (0, utf16_column(line, "len", 1))
        ],
        "each `len` is asked about at its own token"
    );
    // And the document is opened once, however many calls it holds.
    assert_eq!(
        fake.noted("didOpen").len(),
        1,
        "{:?}",
        fake.noted("didOpen")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A POSITION IS COUNTED IN THE SERVER'S UNITS, NOT IN BYTES.
///
/// `é` is two bytes and one UTF-16 unit; `😀` is four bytes and two units.
/// Asked in bytes, the server was pointed three units past `len` — at the
/// argument list, or at nothing.
#[test]
fn a_call_after_non_ascii_text_is_asked_about_in_the_servers_encoding() {
    let line = r#"pub fn g(v: &Vec<u8>) -> usize { let _s = "é😀"; v.len() }"#;
    let byte = line.find("len").unwrap() as u64;
    for (encoding, expected) in [
        ("", utf16_column(line, "len", 0)), // nothing chosen: UTF-16
        ("utf-16", utf16_column(line, "len", 0)),
        ("utf-8", byte),
        ("utf-32", line[..byte as usize].chars().count() as u64),
    ] {
        let dir = crate_at("non-ascii");
        std::fs::write(dir.join("src/lib.rs"), format!("{line}\n")).unwrap();
        let fake = Fake::new("non-ascii");
        let report = analyze_with(&dir, fake.command("log", encoding), STARTUP);
        assert!(
            !resolver_note(&report).starts_with("unavailable"),
            "{}",
            resolver_note(&report)
        );
        let asked: Vec<u64> = fake
            .noted("definition")
            .iter()
            .map(|p| p[1].as_u64().unwrap())
            .collect();
        assert_eq!(asked, vec![expected], "encoding {encoding:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A tree whose directory name a URI must encode.
fn awkward_crate(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo lsp {tag} 100% #1 café 日本-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    dir
}

/// The source of a call the server places at 0-based line 2, `pub fn go`.
///
/// muundo must not place it alone, or the server is never asked: the call is
/// on what a function pointer returns. (It was `items[0].go()` on `&[S]`
/// until a slice came to name its element.)
const METHOD_CALL: &str = "pub struct S;\nimpl S {\n    pub fn go(&self) {}\n}\n\
                           pub fn run(make: fn() -> S) {\n    make().go();\n}\n";

/// A DECLARATION IN THE TREE IS IN THE TREE, whatever its directory is called.
///
/// The URI was `file://` glued to the path: a space, a `%`, a `#` or a
/// non-ASCII letter made it malformed (the server read the root up to the
/// `#`), and the URI a server sends back — encoded, as it must be — never
/// matched the root, so the declaration was recorded as OUTSIDE the tree.
#[test]
fn a_declaration_under_a_root_that_needs_encoding_stays_in_the_tree() {
    let dir = awkward_crate("uri");
    std::fs::write(dir.join("src/lib.rs"), METHOD_CALL).unwrap();
    let fake = Fake::new("uri");
    let report = analyze_with(&dir, fake.command("uri", "2"), STARTUP);
    assert!(
        !resolver_note(&report).starts_with("unavailable"),
        "the server must find the root the client named: {}",
        resolver_note(&report)
    );
    let edge = report
        .call_edges
        .iter()
        .find(|e| e.callee.ends_with("go"))
        .expect("the call to `go` is reported");
    assert_eq!(
        edge.resolution,
        Some(muundo_core::models::CallResolution::InTree),
        "the server named a file of this tree: {edge:?}"
    );
    assert!(
        edge.resolved_by
            .as_deref()
            .is_some_and(|s| s.contains("9.9.9")),
        "and the server is what placed it: {edge:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// AN ANSWER GIVEN WHILE THE SERVER IS STILL OPENING A PROJECT IS ASKED AGAIN.
///
/// typescript-language-server opens a project when the first file of it is
/// opened, and answers `[]` until that work ends: on a large web client
/// about one question in twelve came back empty, and one in seventy once the
/// client waited for it.
#[test]
fn a_question_answered_during_the_servers_work_is_asked_again_after_it() {
    let dir = awkward_crate("opening");
    std::fs::write(dir.join("src/lib.rs"), METHOD_CALL).unwrap();
    let fake = Fake::new("opening");
    let report = analyze_with(&dir, fake.command("opening", "2"), STARTUP);
    let edge = report
        .call_edges
        .iter()
        .find(|e| e.callee.ends_with("go"))
        .expect("the call to `go` is reported");
    assert_eq!(
        edge.resolution,
        Some(muundo_core::models::CallResolution::InTree),
        "the second answer is the one kept: {edge:?}"
    );
    let asked = fake.noted("definition");
    assert!(
        asked
            .iter()
            .any(|p| asked.iter().filter(|q| *q == p).count() == 2),
        "the question asked during the work is asked again: {asked:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A NAME THE TREE ALSO DECLARES ON THE VALUE'S TYPE IS NOT THE PLATFORM'S.
///
/// `Reply = { json: … } & Response`, and a reply this analysis cannot type
/// alone, as a test's `await ky(…)`: the server names the platform's `json`,
/// and the references of the call reach the tree's `json` too, so the call is
/// left open. `text`, which no type of the tree declares, is the platform's,
/// and nobody asks for its references. Nor does a class's `json` count: a
/// server relates every implementation of a member to it.
#[test]
fn a_member_the_tree_declares_beside_the_platforms_is_not_called_outside() {
    let dir = crate_at("intersection");
    std::fs::write(
        dir.join("src/reply.ts"),
        "export type Reply = {\n\
         \x20 json: () => unknown;\n\
         } & Response;\n\
         export async function read(load: Function) { const reply = await load(); return reply.json(); }\n\
         export function text(reply: Reply) { return reply.text(); }\n\
         export class Canned {\n\
         \x20 json() { return 1; }\n\
         }\n\
         export async function plain(load: Function) { const response = await load(); return response.json(); }\n",
    )
    .unwrap();
    let fake = Fake::new("intersection");
    let platform = fake.dir.join("lib.dom.d.ts");
    std::fs::write(&platform, "interface Response {}\n").unwrap();
    let report = analyze_with(
        &dir,
        fake.command("intersection", &platform.display().to_string()),
        STARTUP,
    );
    let on = |line: u32, name: &str| {
        report
            .call_edges
            .iter()
            .find(|e| e.line_number == line && e.callee.ends_with(name))
            .unwrap_or_else(|| panic!("`{name}` on line {line}: {:?}", report.call_edges))
            .clone()
    };
    let json = on(4, "json");
    assert_ne!(
        json.resolution,
        Some(muundo_core::models::CallResolution::Outside),
        "the tree's `json` is one of its declarations: {json:?}"
    );
    assert_eq!(
        on(5, "text").resolution,
        Some(muundo_core::models::CallResolution::Outside),
        "`text` is the platform's alone"
    );
    assert_eq!(
        on(9, "json").resolution,
        Some(muundo_core::models::CallResolution::Outside),
        "a class implementing `json` is not the platform's type: {:?}",
        on(9, "json")
    );
    assert_eq!(
        fake.noted("references").len(),
        2,
        "only `json` is looked up"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// One call this analysis already places `outside`, then one nothing places.
const OUTSIDE_THEN_OPEN: &str =
    "pub fn f(v: &Vec<u8>) -> usize {\n    v.len()\n}\npub fn g() -> usize {\n    frobnicate()\n}\n";

/// WHAT NOTHING PLACED IS ASKED ABOUT FIRST.
///
/// Asked in report order, the C of the Modelica Standard Library spent the
/// whole budget confirming 2 629 calls already placed `outside` and reached
/// one of its 62 `undetermined` ones. With a budget of one question, the one
/// asked is the call nothing placed, though it comes later in the file.
#[test]
fn a_call_nothing_placed_is_asked_about_before_one_already_outside() {
    let dir = crate_at("order");
    std::fs::write(dir.join("src/lib.rs"), OUTSIDE_THEN_OPEN).unwrap();
    let fake = Fake::new("order");
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        language_server: Some(fake.command("log", "")),
        language_server_budget: 1,
        language_server_start_seconds: STARTUP,
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    assert!(
        resolver_note(&report).ends_with("budget reached)"),
        "{}",
        resolver_note(&report)
    );
    let asked: Vec<u64> = fake
        .noted("definition")
        .iter()
        .map(|p| p[0].as_u64().unwrap())
        .collect();
    assert_eq!(asked, vec![4], "`frobnicate()` is line 5, `v.len()` line 2");
    let _ = std::fs::remove_dir_all(&dir);
}

/// PLACED MEANS CHANGED.
///
/// The server names a declaration outside the tree for both calls. For
/// `frobnicate()` that is new — the call was `undetermined` — and it is
/// counted as placed; for `v.len()`, which this analysis already placed
/// `outside`, it is a confirmation. "1024 placed" on the Modelica C was 1 024
/// confirmations and not one change.
#[test]
fn a_server_that_agrees_with_the_analysis_places_nothing() {
    let dir = crate_at("confirms");
    std::fs::write(dir.join("src/lib.rs"), OUTSIDE_THEN_OPEN).unwrap();
    let fake = Fake::new("confirms");
    let platform = fake.dir.join("libc.h");
    std::fs::write(&platform, "int frobnicate(void);\n").unwrap();
    let report = analyze_with(
        &dir,
        fake.command("intersection", &platform.display().to_string()),
        STARTUP,
    );
    let note = resolver_note(&report);
    assert!(note.ends_with("(1 placed, 1 confirmed)"), "{note}");
    for edge in &report.call_edges {
        assert_eq!(
            edge.resolution,
            Some(muundo_core::models::CallResolution::Outside),
            "{edge:?}"
        );
        assert!(edge.resolved_by.is_some(), "both name the server: {edge:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A SERVER THAT NEVER FALLS SILENT DOES NOT HOLD THE ANALYSIS.
///
/// Readiness is a wait for silence. It used to have no bound of its own, so a
/// server logging every ten milliseconds kept the analysis waiting for ever,
/// whatever `--lsp-start-timeout` said.
#[test]
fn a_server_that_keeps_talking_is_given_up_on_at_the_deadline() {
    let dir = crate_at("noisy");
    std::fs::write(
        dir.join("src/lib.rs"),
        "pub fn f(v: &Vec<u8>) -> usize { v.len() }\n",
    )
    .unwrap();
    let fake = Fake::new("noisy");
    let started = std::time::Instant::now();
    let report = analyze_with(&dir, fake.command("noisy", ""), 2);
    let took = started.elapsed();
    let note = resolver_note(&report);
    assert!(
        note.starts_with("unavailable") && note.contains("did not finish opening"),
        "a clear reason, recorded: {note}"
    );
    assert!(took < std::time::Duration::from_secs(60), "took {took:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A QUESTION ASKED WHILE THE CLIENT WAITS FOR READINESS IS ANSWERED.
///
/// The wait used to read and discard everything, requests included — and a
/// server waiting on `workspace/configuration` before it indexes waits for
/// ever. The answer is also the right SHAPE: one value per item asked.
#[test]
fn a_question_after_initialized_is_answered() {
    let dir = crate_at("asks");
    std::fs::write(dir.join("src/lib.rs"), METHOD_CALL).unwrap();
    let fake = Fake::new("asks");
    let report = analyze_with(&dir, fake.command("asks", "2"), STARTUP);
    assert_eq!(
        fake.noted("configured"),
        vec![serde_json::Value::Bool(true)],
        "the question is answered, once, with one value per item"
    );
    let edge = report
        .call_edges
        .iter()
        .find(|e| e.callee.ends_with("go"))
        .expect("the call to `go` is reported");
    assert!(
        edge.resolved_by.is_some(),
        "and the configured server's answer is used: {edge:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// CANCELLING AN ANALYSIS STOPS THE WAIT FOR ITS SERVER.
///
/// The server here never answers `initialize`, and the deadline is two
/// minutes. The analysis is cancelled once the server has been asked; it must
/// return `Cancelled` in seconds, not when the deadline runs out.
#[test]
fn a_cancelled_analysis_stops_waiting_for_its_server() {
    let dir = crate_at("cancel");
    std::fs::write(
        dir.join("src/lib.rs"),
        "pub fn f(v: &Vec<u8>) -> usize { v.len() }\n",
    )
    .unwrap();
    let fake = Fake::new("cancel");
    let token = muundo_core::CancellationToken::new();
    let trip = token.clone();
    let log = fake.log.clone();
    let canceller = std::thread::spawn(move || {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while std::time::Instant::now() < until {
            if std::fs::read_to_string(&log).is_ok_and(|t| t.contains("initialize")) {
                trip.cancel();
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        false
    });
    let started = std::time::Instant::now();
    let outcome = muundo_core::analyze_with_cancel(
        &muundo_core::AnalyzeOptions {
            root: dir.clone(),
            language_server: Some(fake.command("mute", "")),
            language_server_budget: 16,
            language_server_start_seconds: 120,
            ..muundo_core::AnalyzeOptions::default()
        },
        &token,
    );
    let took = started.elapsed();
    assert!(canceller.join().unwrap(), "the server was asked to start");
    assert!(
        matches!(outcome, Err(muundo_core::Error::Cancelled)),
        "a cancelled analysis says so: {:?}",
        outcome.map(|r| r.analyzer_provenance.resolvers)
    );
    assert!(took < std::time::Duration::from_secs(60), "took {took:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
