//! Ask a language server where a call goes.
//!
//! muundo reads text. A language server reads a BUILD: it knows what a name
//! holds, which overload an argument list picks, and what a receiver's type is
//! — the three things this tool declines to guess. Measured on `anyhow`, of the
//! 69 call sites rustc compiled and muundo did not place, a language server has
//! an answer for 35.
//!
//! # What this costs, and what it must not cost
//!
//! **It is opt-in and it degrades.** A server needs a resolvable project —
//! `cargo metadata`, a `compile_commands.json`, a classpath — and muundo reads
//! trees that do not build. 29 of fmt's 47 translation units do not compile and
//! muundo read them all. Without a server, or with one that cannot open the
//! project, nothing changes.
//!
//! **It must not cost the snapshot its meaning.** Unlike a language model, a
//! server's answer IS a function of the tree, the toolchain and the project
//! configuration — so it stays reproducible, but only if the server's identity
//! is hashed with everything else. Two runs under different toolchains would
//! otherwise carry the same id and different content, and `verify` would pass
//! on a report it should refuse. The server's name and version go into
//! `analyzer_provenance.resolvers`, which the snapshot recipe already covers.
//!
//! **Every edge it answers says so.** `resolved_by` names the server, so a
//! reader can tell a binding this crate proved from one a compiler did.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// How long to wait for one answer before giving up on it.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a server must stay silent after `initialized` to count as ready.
///
/// Capped at a quarter of the start deadline, so a short deadline still leaves
/// room for `initialize` itself: a fixed 20 s against a 10 s deadline could
/// never succeed.
const QUIET: Duration = Duration::from_secs(20);

/// How long a question asked while the server was still opening a project may
/// wait for that work to end before it is asked again.
const WORK_TIMEOUT: Duration = Duration::from_secs(120);

/// The longest a single wait blocks before looking at cancellation again.
const POLL: Duration = Duration::from_millis(50);

/// What [`place_unresolved`] reports when the analysis was cancelled while the
/// server was starting or answering. The analysis itself then returns
/// `Error::Cancelled` at its next check.
const CANCELLED: &str = "cancelled";

/// The refusal for a server that did not finish opening the project in time.
fn too_slow(seconds: f64) -> String {
    format!("the server did not finish opening the project within {seconds}s")
}

/// What a server has said, while it opens the project, about being ready.
#[derive(Debug, Default)]
struct Readiness {
    /// It sends `experimental/serverStatus` (rust-analyzer does).
    reports_status: bool,
    /// The last status it sent said `quiescent`.
    quiescent: bool,
    /// Progress tokens it began and has not ended.
    open_progress: HashSet<String>,
}

impl Readiness {
    /// Read one message from the server.
    fn observe(&mut self, message: &serde_json::Value) {
        match message.get("method").and_then(|m| m.as_str()) {
            Some("experimental/serverStatus") => {
                self.reports_status = true;
                self.quiescent = message
                    .pointer("/params/quiescent")
                    .and_then(|q| q.as_bool())
                    .unwrap_or(false);
            }
            Some("$/progress") => {
                let Some(token) = message.pointer("/params/token").map(|t| t.to_string()) else {
                    return;
                };
                match message
                    .pointer("/params/value/kind")
                    .and_then(|k| k.as_str())
                {
                    Some("begin") => {
                        self.open_progress.insert(token);
                    }
                    Some("end") => {
                        self.open_progress.remove(&token);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// The server has SAID it is ready: quiescent, nothing in progress.
    fn says_ready(&self) -> bool {
        self.reports_status && self.quiescent && self.open_progress.is_empty()
    }

    /// Silence can count as readiness: nothing in progress, and no status
    /// that says otherwise.
    fn settled(&self) -> bool {
        self.open_progress.is_empty() && (!self.reports_status || self.quiescent)
    }
}

/// What a server calls this file's language.
///
/// A server that is told the wrong one opens the document with the wrong
/// parser and answers nothing — the id was `rust` for every file, so `--lsp
/// clangd` would have been a silent no-op on a C tree.
fn language_id(file: &str) -> &'static str {
    const IDS: &[(&str, &str)] = &[
        ("rs", "rust"),
        ("c", "c"),
        ("h", "c"),
        ("cc", "cpp"),
        ("cpp", "cpp"),
        ("cxx", "cpp"),
        ("hpp", "cpp"),
        ("hh", "cpp"),
        ("hxx", "cpp"),
        ("py", "python"),
        ("go", "go"),
        ("java", "java"),
        ("cs", "csharp"),
        ("kt", "kotlin"),
        ("kts", "kotlin"),
        ("ts", "typescript"),
        ("tsx", "typescriptreact"),
        ("js", "javascript"),
        ("jsx", "javascriptreact"),
        ("mjs", "javascript"),
        ("cjs", "javascript"),
        // ArkTS has an id of its own. A TypeScript server does not know it and
        // will decline the file, which is the right outcome: an `.ets` file is
        // not TypeScript — its ArkUI body does not parse as one — and a server
        // told otherwise answers about a document it read wrongly.
        ("ets", "ets"),
        ("ads", "ada"),
        ("adb", "ada"),
    ];
    let extension = std::path::Path::new(file)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    IDS.iter()
        .find(|(suffix, _)| *suffix == extension)
        .map(|(_, id)| *id)
        .unwrap_or("plaintext")
}

/// Where a server says a call goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A declaration in the tree being analysed, at this path and 1-based line.
    InTree(String, u32),
    /// A declaration outside it — the standard library, a dependency.
    Outside,
}

/// How a server counts the `character` of a position.
///
/// LSP 3.17 lets the client offer encodings and the server pick one; a server
/// that picks nothing means UTF-16. A tree-sitter column is a BYTE offset, so
/// a call written after `é` or an emoji is at a different `character` in each
/// encoding — asking with the byte offset asks about the wrong token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PositionEncoding {
    Utf8,
    Utf16,
    Utf32,
}

impl PositionEncoding {
    /// What the server chose in its `initialize` result.
    fn negotiated(result: &serde_json::Value) -> Self {
        match result
            .pointer("/capabilities/positionEncoding")
            .and_then(|v| v.as_str())
        {
            Some("utf-8") => Self::Utf8,
            Some("utf-32") => Self::Utf32,
            // Absent, `utf-16`, or a name this client never offered: the
            // protocol's default is UTF-16.
            _ => Self::Utf16,
        }
    }

    /// The `character` of the byte offset `byte` on `line`, or `None` when
    /// the offset is past the line or inside a character.
    fn character(self, line: &str, byte: usize) -> Option<u32> {
        let before = line.get(..byte)?;
        let units = match self {
            Self::Utf8 => before.len(),
            Self::Utf16 => before.encode_utf16().count(),
            Self::Utf32 => before.chars().count(),
        };
        u32::try_from(units).ok()
    }
}

/// What came of one wait on the server.
enum Received {
    Message(serde_json::Value),
    /// The deadline passed with nothing to read.
    Expired,
    /// The server closed its output: it exited.
    Closed,
    /// The analysis this server works for was cancelled.
    Cancelled,
}

/// A running language server, and what it answered.
pub struct Server {
    child: Child,
    stdin: ChildStdin,
    replies: Receiver<serde_json::Value>,
    next_id: i64,
    pub(crate) root: PathBuf,
    /// What to put in the provenance: `<command> <version>`.
    pub identity: String,
    encoding: PositionEncoding,
    /// The documents already sent with `didOpen`. Opening one twice without a
    /// `didClose` is a protocol error; some servers log it, some drop the
    /// second copy, none need it.
    opened: HashSet<String>,
    /// What the server has said since the handshake about work under way.
    /// typescript-language-server opens a project only when the first file
    /// of it is opened, and answers `[]` until it has.
    working: Readiness,
}

impl Server {
    /// Start a server over a tree, or say why it could not be started.
    ///
    /// `command` is the executable — `rust-analyzer`, `clangd`. The handshake
    /// is the LSP one: `initialize`, then `initialized`, then a wait for the
    /// server to say it has finished opening the project.
    ///
    /// `start_timeout` is ONE deadline for all of it. It used to bound
    /// `initialize` alone, and the readiness wait after it lasted until the
    /// server fell silent — so a server that kept sending progress or log
    /// notifications held the analysis forever, whatever the setting said.
    ///
    /// The analysis's cancellation reaches every wait here: a cancelled
    /// request stops waiting within `POLL` and the error is `CANCELLED`.
    pub fn start(command: &str, root: &Path, start_timeout: Duration) -> Result<Self, String> {
        let deadline = Instant::now() + start_timeout;
        // ARGUMENTS ARE PART OF THE COMMAND. `pyright-langserver` and
        // `typescript-language-server` only speak LSP when told `--stdio`, and
        // a flag that took a bare program name could not start either of them.
        let mut words = command_words(command)?.into_iter();
        let program = words.next().ok_or("an empty language-server command")?;
        let mut child = Command::new(&program)
            .args(words)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start {program}: {e}"))?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let (tx, replies) = channel();
        std::thread::spawn(move || read_messages(BufReader::new(stdout), &tx));
        let mut server = Server {
            child,
            stdin,
            replies,
            next_id: 0,
            root: root.to_path_buf(),
            identity: command.to_string(),
            encoding: PositionEncoding::Utf16,
            opened: HashSet::new(),
            working: Readiness::default(),
        };
        server.handshake(command, start_timeout, deadline)?;
        Ok(server)
    }

    /// The LSP opening: `initialize`, `initialized`, then wait for indexing —
    /// all before `deadline`.
    fn handshake(
        &mut self,
        command: &str,
        start_timeout: Duration,
        deadline: Instant,
    ) -> Result<(), String> {
        let seconds = start_timeout.as_secs_f64();
        let reply = self.initialize(command, seconds, deadline)?;
        let version = reply
            .pointer("/serverInfo/version")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        self.identity = format!("{command} {version}");
        self.encoding = PositionEncoding::negotiated(&reply);
        self.notify("initialized", serde_json::json!({}));
        self.wait_until_quiet(QUIET.min(start_timeout / 4), seconds, deadline)
    }

    /// Ask `initialize` and return the server's `result`.
    fn initialize(
        &mut self,
        command: &str,
        seconds: f64,
        deadline: Instant,
    ) -> Result<serde_json::Value, String> {
        let uri = file_uri::from_native(&self.root)
            .ok_or_else(|| format!("{} has no file URI", self.root.display()))?;
        let answer = self.ask(
            "initialize",
            serde_json::json!({
                "processId": std::process::id(),
                "rootUri": uri,
                "workspaceFolders": [{ "uri": uri, "name": "root" }],
                "capabilities": {
                    "general": { "positionEncodings": ["utf-16", "utf-8", "utf-32"] },
                    "textDocument": { "definition": { "linkSupport": true } },
                    // SAY WHEN IT IS READY, rather than be judged by silence:
                    // progress reports, and rust-analyzer's own status.
                    "window": { "workDoneProgress": true },
                    "experimental": { "serverStatusNotification": true }
                },
            }),
            deadline,
        );
        // A SERVER THAT REFUSES IS NOT A SERVER THAT IS SILENT.
        // typescript-language-server answers `initialize` with "Could not find
        // a valid TypeScript installation", and a client that only reads
        // `result` waits out its timeout and reports the wrong reason.
        match answer {
            Received::Message(message) => match message.get("error") {
                Some(problem) => {
                    let text = problem
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("no message");
                    Err(format!("{command} refused to start: {text}"))
                }
                None => Ok(message.get("result").cloned().unwrap_or_default()),
            },
            Received::Expired => Err(format!(
                "the server did not answer `initialize` within {seconds}s"
            )),
            Received::Closed => Err("the server exited before answering `initialize`".to_string()),
            Received::Cancelled => Err(CANCELLED.to_string()),
        }
    }

    /// Wait for `quiet` without a message, inside `deadline`.
    ///
    /// A server opens the project in the background and says so with a
    /// progress notification. Waiting for silence is the portable form of
    /// "it is ready": an answer asked too early is `null`, which reads as
    /// "no definition" and would be recorded as one.
    ///
    /// Silence is waited for INSIDE the same deadline. A server that never
    /// falls silent is a server that did not finish opening the project in
    /// the time it was given, and the analysis goes on without it.
    ///
    /// **And silence is not readiness while the server says otherwise.**
    /// rust-analyzer can stay silent for seconds while `cargo metadata` runs,
    /// before it reports any progress; on a loaded machine a four-second
    /// silence was read as "ready", the question was asked too early, and the
    /// answer was nothing. A server that reports its status is ready when it
    /// says `quiescent`, and a progress it opened must end first ([`Readiness`]).
    fn wait_until_quiet(
        &mut self,
        quiet: Duration,
        seconds: f64,
        deadline: Instant,
    ) -> Result<(), String> {
        let mut readiness = Readiness::default();
        loop {
            let now = Instant::now();
            let wait = quiet.min(deadline.saturating_duration_since(now));
            let outcome = if wait.is_zero() {
                Some(Err(too_slow(seconds)))
            } else {
                let received = self.receive(now + wait);
                self.while_opening(received, wait == quiet, seconds, &mut readiness)
            };
            if let Some(done) = outcome {
                return done;
            }
        }
    }

    /// What one event means while the project opens: `None` to keep waiting,
    /// `Some` with the verdict otherwise. `full_wait` says the silence lasted
    /// the whole quiet period rather than running into the deadline.
    fn while_opening(
        &mut self,
        received: Received,
        full_wait: bool,
        seconds: f64,
        readiness: &mut Readiness,
    ) -> Option<Result<(), String>> {
        match received {
            // Requests are answered, notifications read: either way the
            // server is not silent yet, unless it has just said it is ready.
            Received::Message(message) => self
                .hear_while_opening(&message, readiness)
                .then_some(Ok(())),
            Received::Expired if full_wait => readiness.settled().then_some(Ok(())),
            Received::Expired => Some(Err(too_slow(seconds))),
            Received::Closed => Some(Err(
                "the server exited while opening the project".to_string()
            )),
            Received::Cancelled => Some(Err(CANCELLED.to_string())),
        }
    }

    /// Answer or read one message that arrives while the project opens;
    /// `true` when it is the server saying it is ready.
    fn hear_while_opening(
        &mut self,
        message: &serde_json::Value,
        readiness: &mut Readiness,
    ) -> bool {
        self.answer_server_request(message);
        readiness.observe(message);
        readiness.says_ready()
    }

    /// Where the thing at this position is declared.
    ///
    /// `None` is "the server has no answer", which is not the same as
    /// [`Target::Outside`] — one is ignorance and the other is a fact.
    /// `character` is already in the negotiated position encoding.
    pub fn definition(&mut self, file: &str, line: u32, character: u32) -> Option<Target> {
        let params = self.position(file, line, character)?;
        let mut reply = self.request("textDocument/definition", params.clone(), REPLY_TIMEOUT);
        // AN ANSWER GIVEN WHILE A PROJECT IS STILL OPENING IS ASKED AGAIN.
        // Opening a file starts that work, and until it ends the server
        // answers `[]`, or names the `import` line rather than the
        // declaration: about one question in twelve came back
        // empty on a large web client, and one in seventy once the client
        // waited for the work to end.
        if !self.working.open_progress.is_empty() && self.wait_for_the_work() {
            reply = self.request("textDocument/definition", params, REPLY_TIMEOUT);
        }
        self.target_of(&reply?)
    }

    /// Every place in the tree the server says names the same thing as this
    /// position — declarations included — as (path, 1-based line).
    ///
    /// `None` is no answer. A place outside the tree is left out.
    pub fn references(
        &mut self,
        file: &str,
        line: u32,
        character: u32,
    ) -> Option<Vec<(String, u32)>> {
        let mut params = self.position(file, line, character)?;
        params["context"] = serde_json::json!({ "includeDeclaration": true });
        let reply = self.request("textDocument/references", params, REPLY_TIMEOUT)?;
        let found = reply
            .as_array()?
            .iter()
            .filter_map(|location| {
                let uri = location.get("uri")?.as_str()?;
                let line = location.pointer("/range/start/line")?.as_u64()? as u32 + 1;
                match place(&file_uri::to_native(uri)?, &self.root, line)? {
                    Target::InTree(file, line) => Some((file, line)),
                    Target::Outside => None,
                }
            })
            .collect();
        Some(found)
    }

    /// The parameters naming one position of `file`, which is opened first
    /// when it has not been.
    fn position(&mut self, file: &str, line: u32, character: u32) -> Option<serde_json::Value> {
        let path = self.root.join(file);
        let uri = file_uri::from_native(&path)?;
        if !self.opened.contains(&uri) {
            let text = std::fs::read_to_string(&path).ok()?;
            self.notify(
                "textDocument/didOpen",
                serde_json::json!({ "textDocument": {
                    "uri": uri, "languageId": language_id(file), "version": 1, "text": text }}),
            );
            self.opened.insert(uri.clone());
        }
        Some(serde_json::json!({
            "textDocument": { "uri": uri },
            "position": { "line": line.saturating_sub(1), "character": character },
        }))
    }

    /// Wait until every piece of work the server announced has ended; `false`
    /// when it has not within [`WORK_TIMEOUT`], or the server went away.
    fn wait_for_the_work(&mut self) -> bool {
        let deadline = Instant::now() + WORK_TIMEOUT;
        while !self.working.open_progress.is_empty() {
            let Received::Message(message) = self.receive(deadline) else {
                return false;
            };
            self.working.observe(&message);
            self.answer_server_request(&message);
        }
        true
    }

    /// The first location a `definition` reply names, placed against the tree.
    fn target_of(&self, reply: &serde_json::Value) -> Option<Target> {
        let first = match reply {
            serde_json::Value::Array(items) => items.first()?,
            other => other,
        };
        let uri = first
            .get("targetUri")
            .or_else(|| first.get("uri"))?
            .as_str()?;
        let range = first
            .get("targetSelectionRange")
            .or_else(|| first.get("range"))?;
        let line = range.pointer("/start/line")?.as_u64()? as u32 + 1;
        place(&file_uri::to_native(uri)?, &self.root, line)
    }

    /// Send a request and wait for its `result`, dropping an error reply.
    fn request(
        &mut self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Option<serde_json::Value> {
        match self.ask(method, params, Instant::now() + timeout) {
            Received::Message(message) => message.get("result").cloned(),
            _ => None,
        }
    }

    /// Send a request and wait, until `deadline`, for the WHOLE reply — error
    /// included.
    fn ask(&mut self, method: &str, params: serde_json::Value, deadline: Instant) -> Received {
        self.next_id += 1;
        let id = self.next_id;
        self.send(serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params
        }));
        loop {
            let message = match self.receive(deadline) {
                Received::Message(message) => message,
                other => return other,
            };
            // A MESSAGE THAT CARRIES A `method` IS A REQUEST, not a reply —
            // even when it carries an id, because a server numbers its own
            // requests from 1 in the same way the client does. The Ada server
            // asks `window/workDoneProgress/create` with id 1 before answering
            // anything, and matching on the id alone read that question as the
            // answer to the client's first question: 14 411 call sites, none
            // placed, and the server perfectly healthy.
            if message.get("method").is_some() {
                self.working.observe(&message);
                self.answer_server_request(&message);
                continue;
            }
            if message.get("id").and_then(|v| v.as_i64()) == Some(id) {
                return Received::Message(message);
            }
        }
    }

    /// Wait for the next message, until `until`, looking at cancellation at
    /// least every [`POLL`].
    ///
    /// Cancellation is the analysis's own token, installed on this thread for
    /// the post-parse stages (`cancel::CancelScope`) — the stage this client
    /// runs in. The server is asked from that thread and nowhere else.
    fn receive(&mut self, until: Instant) -> Received {
        loop {
            if crate::cancel::current_is_cancelled() {
                return Received::Cancelled;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Received::Expired;
            }
            match self.replies.recv_timeout(left.min(POLL)) {
                Ok(message) => return Received::Message(message),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Received::Closed,
            }
        }
    }

    /// Answer a request the SERVER made, so it is not left waiting.
    ///
    /// The ones a server asks unprompted — `window/workDoneProgress/create`,
    /// `client/registerCapability` — are satisfied by an empty success, and a
    /// client that never answers leaves some servers holding the turn.
    /// `workspace/configuration` is the exception: its result is one value per
    /// item asked, and `null` for the whole list is a malformed answer that
    /// some servers treat as a failure to configure.
    fn answer_server_request(&mut self, message: &serde_json::Value) {
        let (Some(id), Some(method)) = (message.get("id"), message.get("method")) else {
            return; // a notification, or a stray reply: nothing to answer
        };
        let result = match method.as_str() {
            Some("workspace/configuration") => {
                let asked = message
                    .pointer("/params/items")
                    .and_then(|items| items.as_array())
                    .map_or(0, Vec::len);
                serde_json::Value::Array(vec![serde_json::Value::Null; asked])
            }
            _ => serde_json::Value::Null,
        };
        let id = id.clone();
        self.send(serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    /// Send a notification, which has no reply.
    fn notify(&mut self, method: &str, params: serde_json::Value) {
        self.send(serde_json::json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// Frame one message the way LSP does: a header, a blank line, the body.
    fn send(&mut self, message: serde_json::Value) {
        let body = message.to_string();
        let _ = write!(self.stdin, "Content-Length: {}\r\n\r\n{body}", body.len());
        let _ = self.stdin.flush();
    }
}

impl Drop for Server {
    /// Never leave a server running: it holds a project index and a lot of
    /// memory, and a harness that starts one per tree would leak them.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Place a declaration the server found at `path` against the tree at `root`.
///
/// `root` is canonical (see [`place_unresolved`]); `path` is what the server
/// wrote, decoded. It is resolved with `canonicalize` before the comparison —
/// a server may name the file through a symlink, with a `.` or `..` in it, or
/// in a spelling (`\\?\`, a drive letter's case) that only resolution makes
/// comparable. A path that does not exist is compared as written. One the
/// comparison cannot put under the root is OUTSIDE.
///
/// A path under the root that has no report spelling (`source_path`), or that
/// still climbs with `..`, cannot be a file of the report, so it is no answer
/// rather than a claim either way.
fn place(path: &Path, root: &Path, line: u32) -> Option<Target> {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let Ok(relative) = resolved.strip_prefix(root) else {
        // A declaration the server found in the standard library or a
        // dependency. That is evidence the call left the tree, which is
        // exactly what `outside` means and what muundo could not prove.
        return Some(Target::Outside);
    };
    // A DEPENDENCY INSTALLED INSIDE THE TREE is still a dependency: the server
    // reads `node_modules` and a virtualenv's `site-packages` where they sit,
    // and the walk never reports a file of either.
    if relative.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some("node_modules" | "site-packages")
        )
    }) {
        return Some(Target::Outside);
    }
    if !relative
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    let spelling = crate::source_path::to_report_path(relative).ok()?;
    Some(Target::InTree(spelling.into_string(), line))
}

/// File URIs, both ways (RFC 8089), on Unix and Windows paths alike.
///
/// The client used to write `file://` + the path, and read a reply by
/// stripping `file://`. Neither encodes nor decodes: a root with a space, a
/// `%`, a `#` or a non-ASCII name was sent as a malformed URI (a `#` starts a
/// fragment, so the server saw a different directory), and the URI a server
/// sent back, percent-encoded as it must be, never matched the root — every
/// declaration in such a tree was recorded as OUTSIDE it.
///
/// Encoding is `percent-encoding`'s; the path rules — a drive letter after a
/// leading `/`, a UNC host in the authority, `\\?\` stripped — are written
/// here against an explicit [`Style`], so the Windows form is exercised by
/// tests on every platform rather than only where `cfg(windows)` holds.
pub(crate) mod file_uri {
    use percent_encoding::{percent_decode_str, percent_encode, AsciiSet, NON_ALPHANUMERIC};
    use std::path::{Path, PathBuf};

    /// Everything except RFC 3986 `pchar` and `/` is encoded. `%`, `#`, `?`
    /// and space are encoded; `:` stays, as a drive letter writes it.
    const PATH: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~')
        .remove(b'/')
        .remove(b'!')
        .remove(b'$')
        .remove(b'&')
        .remove(b'\'')
        .remove(b'(')
        .remove(b')')
        .remove(b'*')
        .remove(b'+')
        .remove(b',')
        .remove(b';')
        .remove(b'=')
        .remove(b':')
        .remove(b'@');

    /// Which operating system's path a URI stands for.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Style {
        Posix,
        // Built off Windows only by the tests, which is the point: the
        // Windows form is checked on every platform.
        #[cfg_attr(unix, allow(dead_code))]
        Windows,
    }

    /// The URI of an absolute native path.
    pub(crate) fn from_native(path: &Path) -> Option<String> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            encode(path.as_os_str().as_bytes(), Style::Posix)
        }
        #[cfg(not(unix))]
        {
            encode(path.to_str()?.as_bytes(), Style::Windows)
        }
    }

    /// The native path a `file:` URI names, or `None` for another scheme, a
    /// remote host this platform cannot reach, or a URI that does not decode
    /// to one path.
    pub(crate) fn to_native(uri: &str) -> Option<PathBuf> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            Some(PathBuf::from(std::ffi::OsString::from_vec(decode(
                uri,
                Style::Posix,
            )?)))
        }
        #[cfg(not(unix))]
        {
            Some(PathBuf::from(
                String::from_utf8(decode(uri, Style::Windows)?).ok()?,
            ))
        }
    }

    /// The URI of an absolute path written in `style`.
    pub(crate) fn encode(path: &[u8], style: Style) -> Option<String> {
        match style {
            Style::Posix => path
                .starts_with(b"/")
                .then(|| format!("file://{}", percent_encode(path, PATH))),
            Style::Windows => {
                let text = std::str::from_utf8(path).ok()?;
                // `canonicalize` answers in the verbatim form; a URI has none.
                let text = match text.strip_prefix(r"\\?\UNC\") {
                    Some(unc) => format!(r"\\{unc}"),
                    None => text.strip_prefix(r"\\?\").unwrap_or(text).to_string(),
                };
                let slashed = text.replace('\\', "/");
                if let Some(unc) = slashed.strip_prefix("//") {
                    let (host, rest) = unc.split_once('/')?;
                    return (!host.is_empty()).then(|| {
                        format!("file://{host}/{}", percent_encode(rest.as_bytes(), PATH))
                    });
                }
                is_drive(&slashed)
                    .then(|| format!("file:///{}", percent_encode(slashed.as_bytes(), PATH)))
            }
        }
    }

    /// The path bytes a `file:` URI names, written in `style`.
    pub(crate) fn decode(uri: &str, style: Style) -> Option<Vec<u8>> {
        let (scheme, rest) = uri.split_once(':')?;
        if !scheme.eq_ignore_ascii_case("file") {
            return None;
        }
        // A query or a fragment is not part of the path: a `#` in a filename
        // arrives encoded, and a bare one ends the path.
        let rest = rest.split(['?', '#']).next().unwrap_or_default();
        let (host, path) = split_authority(rest);
        if !path.starts_with('/') {
            return None;
        }
        // An encoded separator would forge a component boundary the URI's
        // own `/` did not draw, and a NUL ends a path before its last byte.
        let lower = path.to_ascii_lowercase();
        if lower.contains("%2f") || lower.contains("%00") {
            return None;
        }
        let local = host.is_empty() || host.eq_ignore_ascii_case("localhost");
        match style {
            Style::Posix => local.then(|| percent_decode_str(path).collect()),
            // An encoded backslash would forge a separator, as `%2f` would.
            Style::Windows if lower.contains("%5c") => None,
            Style::Windows => decode_windows(host, path, local),
        }
    }

    /// `file:///p` and `file://host/p` carry an authority; `file:/p` does not.
    fn split_authority(rest: &str) -> (&str, &str) {
        match rest.strip_prefix("//") {
            Some(after) => match after.find('/') {
                Some(at) => after.split_at(at),
                None => (after, ""),
            },
            None => ("", rest),
        }
    }

    /// The Windows path an already-checked URI path names: a UNC share for a
    /// remote host, else a drive.
    fn decode_windows(host: &str, path: &str, local: bool) -> Option<Vec<u8>> {
        let text = percent_decode_str(path).decode_utf8().ok()?;
        if !local {
            return Some(format!(r"\\{host}{}", text.replace('/', "\\")).into_bytes());
        }
        let mut drive = text.strip_prefix('/')?.to_string();
        // `file:///c|/x` is the legacy spelling of `c:`.
        if drive.as_bytes().get(1) == Some(&b'|') {
            drive.replace_range(1..2, ":");
        }
        if !is_drive(&drive) {
            return None;
        }
        if drive.len() == 2 {
            drive.push('/');
        }
        Some(drive.replace('/', "\\").into_bytes())
    }

    /// `C:` or `C:/…` — a drive letter and nothing else before the first `/`.
    fn is_drive(text: &str) -> bool {
        let bytes = text.as_bytes();
        bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2 || bytes[2] == b'/')
    }
}

/// Read framed messages off the server's stdout until it closes.
fn read_messages(
    mut out: BufReader<std::process::ChildStdout>,
    tx: &std::sync::mpsc::Sender<serde_json::Value>,
) {
    loop {
        let Some(length) = read_header(&mut out) else {
            return;
        };
        let mut body = vec![0u8; length];
        if std::io::Read::read_exact(&mut out, &mut body).is_err() {
            return;
        }
        match serde_json::from_slice(&body) {
            Ok(value) => {
                if tx.send(value).is_err() {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

/// The `Content-Length` of the next message, or `None` at end of stream.
fn read_header(out: &mut BufReader<std::process::ChildStdout>) -> Option<usize> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if out.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            return length;
        }
        if let Some(value) = trimmed.strip_prefix("Content-Length:") {
            length = value.trim().parse().ok();
        }
    }
}

/// Ask a server about every call this analysis could not place.
///
/// Returns what to record in `analyzer_provenance.resolvers`, how many edges
/// the server placed and how many it only confirmed. A budget bounds the pass:
/// one request per unplaced edge is thousands on a real crate, and a pass that
/// runs for an hour is a pass nobody turns on. When the budget runs out the
/// rest are left as they were — never guessed at, and the caller says the pass
/// was cut short.
///
/// WHAT NOTHING PLACED IS ASKED ABOUT FIRST. An `outside` edge already carries
/// this analysis's evidence; the server can only confirm it. Asked in report
/// order, the C of the Modelica Standard Library spent the whole budget on
/// 2 629 such edges and reached one of its 62 `undetermined` ones.
///
/// PLACED MEANS CHANGED. An answer that leaves the edge's resolution and
/// callee as they were is a confirmation: the edge names the server, but the
/// count does not claim it — "1024 placed" on that same tree changed nothing.
///
/// The server is started at the CANONICAL anchor of `root` — the directory
/// every report path is relative to — so what it names can be compared with
/// the report's own paths.
pub fn place_unresolved(
    command: &str,
    root: &Path,
    edges: &mut [crate::models::CallEdge],
    entities: &[crate::models::Entity],
    budget: usize,
    start_seconds: u64,
    left_alone: &dyn Fn(&crate::models::CallEdge) -> bool,
) -> Result<(String, usize, usize, bool), String> {
    use crate::models::CallResolution;
    let canonical = root
        .canonicalize()
        .map_err(|e| format!("cannot resolve {}: {e}", root.display()))?;
    let anchor = crate::source_path::analysis_anchor(&canonical);
    let mut server = Server::start(command, anchor, Duration::from_secs(start_seconds))?;
    let identity = server.identity.clone();
    let declared = declarations_by_position(entities);
    let shapes = TypeMembers::of(entities);
    let mut order: Vec<usize> = (0..edges.len())
        .filter(|&i| edges[i].resolution != Some(CallResolution::InTree) && !left_alone(&edges[i]))
        .collect();
    // Stable: within each group the report's own order is kept.
    order.sort_by_key(|&i| edges[i].resolution == Some(CallResolution::Outside));
    let (mut placed, mut confirmed, mut asked) = (0usize, 0usize, 0usize);
    for i in order {
        if crate::cancel::current_is_cancelled() {
            return Err(CANCELLED.to_string());
        }
        if asked >= budget {
            return Ok((identity, placed, confirmed, true));
        }
        asked += 1;
        let edge = &mut edges[i];
        let before = (edge.resolution, edge.callee.clone());
        if apply_answer(&mut server, edge, &declared, &shapes, &identity) {
            if before == (edge.resolution, edge.callee.clone()) {
                confirmed += 1;
            } else {
                placed += 1;
            }
        }
    }
    Ok((identity, placed, confirmed, false))
}

/// One edge: ask, and record whatever comes back.
fn apply_answer(
    server: &mut Server,
    edge: &mut crate::models::CallEdge,
    declared: &HashMap<(String, u32), String>,
    shapes: &TypeMembers,
    identity: &str,
) -> bool {
    let Some(column) = callee_column(server, edge) else {
        return false;
    };
    match server.definition(&edge.file_path, edge.line_number, column) {
        Some(Target::InTree(file, line)) => match declared.get(&(file, line)) {
            Some(name) => {
                edge.callee = name.clone();
                edge.resolution = Some(crate::models::CallResolution::InTree);
                edge.resolved_by = Some(identity.to_string());
                true
            }
            // The server named a place in the tree that no declaration of this
            // report starts at — a closure, a macro expansion, a line this
            // analysis does not model. Nothing is claimed.
            None => false,
        },
        // A NAME THE TREE ALSO DECLARES ON THIS VALUE'S TYPE is not settled by
        // the platform's declaration. ky types a response as
        // `{ json: …; clone: … } & Response` and replaces `json` at run time
        // when an option is set; the server names `lib.dom.d.ts` alone, while
        // the references of the call reach ky's own `json` too. Such a call
        // is left as it was.
        Some(Target::Outside)
            if called_name(edge).is_some_and(|name| shapes.names.contains(name))
                && tree_declares_it_too(server, edge, column, declared, shapes) =>
        {
            false
        }
        Some(Target::Outside) => {
            edge.resolution = Some(crate::models::CallResolution::Outside);
            edge.resolved_by = Some(identity.to_string());
            true
        }
        None => false,
    }
}

/// The members the tree declares on a TYPE — an interface, a type alias —
/// rather than on a value.
struct TypeMembers<'a> {
    /// Their names, to know without asking that a call cannot be one of them.
    names: HashSet<&'a str>,
    /// Their qualified names.
    members: HashSet<&'a str>,
}

impl<'a> TypeMembers<'a> {
    /// The members of every interface and type alias among `entities`.
    fn of(entities: &'a [crate::models::Entity]) -> Self {
        let types: HashSet<&str> = entities
            .iter()
            .filter(|e| e.entity_type == crate::models::EntityKind::Interface)
            .map(|e| e.qualified_name.as_str())
            .collect();
        let members: Vec<&crate::models::Entity> = entities
            .iter()
            .filter(|e| {
                e.qualified_name
                    .rsplit_once("::")
                    .is_some_and(|(owner, _)| types.contains(owner))
            })
            .collect();
        TypeMembers {
            names: members.iter().map(|e| e.name.as_str()).collect(),
            members: members.iter().map(|e| e.qualified_name.as_str()).collect(),
        }
    }
}

/// Whether a reference of the call at `column` is a member the tree declares
/// on a type, spelled with the called name. No answer is a no: the server's
/// own answer stands.
///
/// A member of a CLASS or an object does not count: a server relates every
/// implementation of `Storage.getItem` to it, and a test's in-memory storage
/// says nothing of what `window.localStorage.getItem` runs.
fn tree_declares_it_too(
    server: &mut Server,
    edge: &crate::models::CallEdge,
    column: u32,
    declared: &HashMap<(String, u32), String>,
    shapes: &TypeMembers,
) -> bool {
    let Some(name) = called_name(edge) else {
        return false;
    };
    let Some(found) = server.references(&edge.file_path, edge.line_number, column) else {
        return false;
    };
    found.into_iter().any(|place| {
        declared.get(&place).is_some_and(|qualified| {
            shapes.members.contains(qualified.as_str())
                && qualified.rsplit("::").next() == Some(name)
        })
    })
}

/// The name a call ends with: `json` in `response.clone().json`.
fn called_name(edge: &crate::models::CallEdge) -> Option<&str> {
    let written = edge.wrote.as_deref().unwrap_or(&edge.callee);
    let written = written.rsplit("::").next()?;
    written.rsplit('.').next()?.rsplit("->").next()
}

/// Where on its line the called name is written, in the server's encoding.
///
/// THE EXTRACTOR'S COLUMN FIRST. It recorded the token it read the call from,
/// so it tells apart two calls of one name on one line — `a.len() + b.len()`
/// — which a search of the line's text cannot: that found the first `len`
/// twice and asked the server about it twice, so both edges were bound to
/// whatever the first one reached.
///
/// Without a column, the text is searched, and the answer is used only when
/// the name is called ONCE on that line. A SUBSTRING IS NOT A NAME either:
/// `line.find("New")` on `return NewHash(md5.New(), …)` lands inside
/// `NewHash`, so the name is matched as a whole word, and only where a `(`
/// follows it.
///
/// Either way the result is a byte offset, converted to the position encoding
/// the server chose; asking in bytes put every call after a non-ASCII
/// character on the wrong token.
fn callee_column(server: &Server, edge: &crate::models::CallEdge) -> Option<u32> {
    let text = std::fs::read_to_string(server.root.join(&edge.file_path)).ok()?;
    let line = text
        .lines()
        .nth(edge.line_number.checked_sub(1)? as usize)?;
    let byte = match edge.column {
        Some(column) => column.checked_sub(1)? as usize,
        None => {
            let written = edge.callee.rsplit("::").next()?;
            let leaf = written.rsplit('.').next()?.rsplit("->").next()?;
            only_call(line, leaf)?
        }
    };
    server.encoding.character(line, byte)
}

/// The byte offset of `name` on this line when it is called there exactly
/// once; `None` when it is not called, or called more than once.
fn only_call(line: &str, name: &str) -> Option<usize> {
    let mut found = whole_word_calls(line, name);
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

/// Every offset of `name` on this line, as a whole word that is then CALLED.
fn whole_word_calls<'a>(line: &'a str, name: &'a str) -> impl Iterator<Item = usize> + 'a {
    let bytes = line.as_bytes();
    line.match_indices(name)
        .map(|(start, _)| start)
        .filter(move |&start| {
            if name.is_empty() {
                return false;
            }
            let end = start + name.len();
            let before_ok = start == 0 || !crate::c_decoration::is_word(bytes[start - 1]);
            let after = line[end..].trim_start();
            let after_ok = !bytes
                .get(end)
                .is_some_and(|b| crate::c_decoration::is_word(*b))
                && (after.starts_with('(') || after.starts_with("::<") || after.starts_with('<'));
            before_ok && after_ok
        })
}

/// Every declaration by the position it starts at, which is what a server names.
fn declarations_by_position(entities: &[crate::models::Entity]) -> HashMap<(String, u32), String> {
    let mut found = HashMap::new();
    for entity in entities {
        found.insert(
            (entity.file_path.clone(), entity.line_number),
            entity.qualified_name.clone(),
        );
    }
    // A CALL THE SERVER PLACES ON A CLASS constructs it: `fmt::pipe()` runs
    // `pipe::pipe()`, which `os.cc` defines while the class is in `os.h`. The
    // class's position stands for its one constructor; where it writes
    // several, for none — the server did not say which.
    for (at, constructors) in constructors_by_class(entities) {
        match constructors.as_slice() {
            [] => {}
            [one] => {
                found.insert(at, one.clone());
            }
            _ => {
                found.remove(&at);
            }
        }
    }
    found
}

/// Each C++ class or struct's position, with the constructors it declares,
/// in any file: `os.cc::fmt::pipe::pipe` is `os.h::fmt::pipe`'s.
fn constructors_by_class(entities: &[crate::models::Entity]) -> Vec<((String, u32), Vec<String>)> {
    use crate::models::EntityKind::{Class, Struct};
    let without_the_file = |qn: &str| qn.split_once("::").map(|(_, rest)| rest.to_string());
    let mut by_path: HashMap<String, Vec<String>> = HashMap::new();
    for e in entities {
        let mut parts = e.qualified_name.rsplit("::");
        let (Some(leaf), Some(owner)) = (parts.next(), parts.next()) else {
            continue;
        };
        if leaf == owner {
            if let Some(class_path) = e
                .qualified_name
                .rsplit_once("::")
                .and_then(|(class, _)| without_the_file(class))
            {
                by_path
                    .entry(class_path)
                    .or_default()
                    .push(e.qualified_name.clone());
            }
        }
    }
    let cpp = |path: &str| {
        [".h", ".hh", ".hpp", ".hxx", ".cc", ".cpp", ".cxx"]
            .iter()
            .any(|x| path.ends_with(x))
    };
    entities
        .iter()
        .filter(|e| matches!(e.entity_type, Class | Struct) && cpp(&e.file_path))
        .filter_map(|e| {
            let path = without_the_file(&e.qualified_name)?;
            Some((
                (e.file_path.clone(), e.line_number),
                by_path.get(&path).cloned().unwrap_or_default(),
            ))
        })
        .collect()
}

/// The words of a language-server command: split on white space, except
/// inside double or single quotes, so `"C:\Program Files\clangd.exe" --log=error`
/// is two words. No escapes and no expansion: the command is never given to a
/// shell.
fn command_words(command: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote: Option<char> = None;
    for c in command.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => word.get_or_insert_with(String::new).push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                word.get_or_insert_with(String::new);
            }
            (None, c) if c.is_whitespace() => words.extend(word.take()),
            (None, c) => word.get_or_insert_with(String::new).push(c),
        }
    }
    if let Some(q) = quote {
        return Err(format!("an unclosed {q} in the language-server command"));
    }
    words.extend(word);
    Ok(words)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_quoted_program_path_is_one_word() {
        assert_eq!(
            super::command_words(r#""C:\Program Files\LLVM\clangd.exe" --log=error"#),
            Ok(vec![
                r"C:\Program Files\LLVM\clangd.exe".to_string(),
                "--log=error".to_string()
            ])
        );
        assert_eq!(
            super::command_words("pyright-langserver   --stdio"),
            Ok(vec![
                "pyright-langserver".to_string(),
                "--stdio".to_string()
            ])
        );
        assert_eq!(super::command_words("''"), Ok(vec![String::new()]));
        assert!(super::command_words("\"unclosed").is_err());
    }

    /// A class's position stands for its one constructor, defined in
    /// another file; a class with two stands for nothing; one with none
    /// stays itself.
    #[test]
    fn a_class_the_server_names_is_its_one_constructor() {
        use crate::models::{Entity, EntityKind};
        let entity = |qn: &str, line: u32, kind: EntityKind| {
            let mut e: Entity = serde_json::from_value(serde_json::json!({
                "name": qn.rsplit("::").next().unwrap(),
                "qualified_name": qn,
                "type": "function",
                "file_path": qn.split("::").next().unwrap(),
                "line_number": line,
            }))
            .expect("an entity");
            e.entity_type = kind;
            e
        };
        let entities = vec![
            entity("os.h::fmt::pipe", 306, EntityKind::Class),
            entity("os.cc::fmt::pipe::pipe", 342, EntityKind::Method),
            entity("os.h::fmt::file", 200, EntityKind::Class),
            entity("os.cc::fmt::file::file", 10, EntityKind::Method),
            entity("os.cc::fmt::file::file", 20, EntityKind::Method),
            entity("os.h::fmt::plain", 100, EntityKind::Struct),
        ];
        let at = super::declarations_by_position(&entities);
        assert_eq!(
            at.get(&("os.h".to_string(), 306)).map(String::as_str),
            Some("os.cc::fmt::pipe::pipe")
        );
        assert_eq!(at.get(&("os.h".to_string(), 200)), None);
        assert_eq!(
            at.get(&("os.h".to_string(), 100)).map(String::as_str),
            Some("os.h::fmt::plain")
        );
    }

    /// A status that is not quiescent, or a progress still open, keeps a
    /// silent server from counting as ready; quiescent with nothing open
    /// says it is; a server saying neither is judged by silence alone.
    #[test]
    fn readiness_is_what_the_server_says_before_it_is_silence() {
        use super::Readiness;
        use serde_json::json;
        let mut r = Readiness::default();
        assert!(r.settled() && !r.says_ready(), "a server that says nothing");
        r.observe(&json!({"method": "$/progress", "params": {"token": "load", "value": {"kind": "begin"}}}));
        assert!(!r.settled(), "a progress is open");
        r.observe(&json!({"method": "experimental/serverStatus", "params": {"quiescent": false}}));
        r.observe(
            &json!({"method": "$/progress", "params": {"token": "load", "value": {"kind": "end"}}}),
        );
        assert!(!r.settled() && !r.says_ready(), "not quiescent yet");
        r.observe(&json!({"method": "experimental/serverStatus", "params": {"quiescent": true}}));
        assert!(r.says_ready() && r.settled());
        r.observe(
            &json!({"method": "$/progress", "params": {"token": 7, "value": {"kind": "begin"}}}),
        );
        assert!(!r.says_ready(), "a numeric token is a token too");
    }

    use super::file_uri::{decode, encode, Style};
    use super::*;

    #[test]
    fn a_posix_path_round_trips_through_its_uri() {
        let path = "/tmp/a b/100%/x#y?z/café/日本.rs";
        let uri = encode(path.as_bytes(), Style::Posix).unwrap();
        assert_eq!(
            uri,
            "file:///tmp/a%20b/100%25/x%23y%3Fz/caf%C3%A9/%E6%97%A5%E6%9C%AC.rs"
        );
        assert_eq!(decode(&uri, Style::Posix).unwrap(), path.as_bytes());
        // A server may encode less (or more) than this client does; both decode.
        assert_eq!(
            decode("file:///tmp/a%20b/caf\u{e9}.rs", Style::Posix).unwrap(),
            "/tmp/a b/café.rs".as_bytes()
        );
        assert_eq!(
            decode("file://localhost/tmp/%61.rs", Style::Posix).unwrap(),
            b"/tmp/a.rs"
        );
        assert_eq!(
            decode("file:/tmp/x.rs", Style::Posix).unwrap(),
            b"/tmp/x.rs"
        );
    }

    #[test]
    fn what_is_not_one_local_path_decodes_to_nothing() {
        // Another scheme: a declaration inside a jar, an untitled buffer.
        assert_eq!(
            decode("jdt://contents/rt.jar/String.class", Style::Posix),
            None
        );
        // A remote host is not a file on this Unix machine.
        assert_eq!(decode("file://server/share/x.rs", Style::Posix), None);
        // An encoded separator would invent a directory.
        assert_eq!(decode("file:///tmp/a%2Fb.rs", Style::Posix), None);
        assert_eq!(decode("file:///tmp/a%00b.rs", Style::Posix), None);
        // A bare `#` ends the path: what follows is a fragment.
        assert_eq!(decode("file:///tmp/a#L3", Style::Posix).unwrap(), b"/tmp/a");
    }

    #[test]
    fn a_windows_drive_path_round_trips_through_its_uri() {
        let path = r"C:\Users\Jo Doe\100%\a#b\café.rs";
        let uri = encode(path.as_bytes(), Style::Windows).unwrap();
        assert_eq!(uri, "file:///C:/Users/Jo%20Doe/100%25/a%23b/caf%C3%A9.rs");
        assert_eq!(decode(&uri, Style::Windows).unwrap(), path.as_bytes());
        // VS Code's spelling: lower-case drive, colon encoded.
        assert_eq!(
            decode("file:///c%3A/work/src/x.rs", Style::Windows).unwrap(),
            r"c:\work\src\x.rs".as_bytes()
        );
        // The legacy `|`, and a bare drive.
        assert_eq!(
            decode("file:///D|/x.rs", Style::Windows).unwrap(),
            r"D:\x.rs".as_bytes()
        );
        assert_eq!(decode("file:///D:", Style::Windows).unwrap(), br"D:\");
        // What `canonicalize` returns on Windows is the verbatim form.
        assert_eq!(
            encode(r"\\?\C:\work\x.rs".as_bytes(), Style::Windows).unwrap(),
            "file:///C:/work/x.rs"
        );
        // A Windows URI path that names no drive is not a Windows path.
        assert_eq!(decode("file:///work/x.rs", Style::Windows), None);
        assert_eq!(decode("file:///C:/a%5Cb.rs", Style::Windows), None);
    }

    #[test]
    fn a_unc_path_keeps_its_host() {
        let uri = encode(r"\\server\share\a b.rs".as_bytes(), Style::Windows).unwrap();
        assert_eq!(uri, "file://server/share/a%20b.rs");
        assert_eq!(
            decode(&uri, Style::Windows).unwrap(),
            r"\\server\share\a b.rs".as_bytes()
        );
        assert_eq!(
            encode(r"\\?\UNC\server\share\x.rs".as_bytes(), Style::Windows).unwrap(),
            "file://server/share/x.rs"
        );
    }

    /// The whole road on THIS platform: a root whose name needs encoding, its
    /// URI, the URI a server sends back, and the verdict — in the tree.
    #[test]
    fn a_declaration_under_an_awkward_root_is_in_the_tree() {
        let root =
            std::env::temp_dir().join(format!("muundo-uri a b%41#c-café-{}", std::process::id()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "fn f() {}\n").unwrap();
        let root = root.canonicalize().unwrap();
        let file = root.join("src").join("lib.rs");
        let uri = file_uri::from_native(&file).unwrap();
        assert!(!uri.contains(' ') && !uri[7..].contains('#'), "{uri}");
        let back = file_uri::to_native(&uri).unwrap();
        // The same FILE, not the same spelling: a URI has no verbatim form, so
        // on Windows the `\\?\` that `canonicalize` wrote is gone on the way
        // back (see `encode`), and `place` resolves before it compares.
        assert_eq!(back.canonicalize().unwrap(), file);
        assert_eq!(
            place(&back, &root, 1),
            Some(Target::InTree("src/lib.rs".to_string(), 1))
        );
        // Through a spelling only resolution makes comparable.
        let dotted = root.join("src").join(".").join("lib.rs");
        assert_eq!(
            place(&dotted, &root, 1),
            Some(Target::InTree("src/lib.rs".to_string(), 1))
        );
        let elsewhere = std::env::temp_dir().join(format!(
            "muundo-uri-not-this-root-{}.rs",
            std::process::id()
        ));
        assert_eq!(place(&elsewhere, &root, 1), Some(Target::Outside));
        let installed = root.join("node_modules").join("zod").join("index.d.ts");
        assert_eq!(place(&installed, &root, 1), Some(Target::Outside));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_byte_column_becomes_the_servers_character() {
        // `é` is 2 bytes, 1 UTF-16 unit, 1 char; `😀` is 4 bytes, 2 units, 1 char.
        let line = r#"let s = "é😀"; v.len()"#;
        let byte = line.find("len").unwrap();
        assert_eq!(
            PositionEncoding::Utf8.character(line, byte),
            Some(byte as u32)
        );
        assert_eq!(
            PositionEncoding::Utf16.character(line, byte),
            Some(byte as u32 - 1 - 2)
        );
        assert_eq!(
            PositionEncoding::Utf32.character(line, byte),
            Some(byte as u32 - 1 - 3)
        );
        // Inside a character, or past the line: no position.
        let inside = line.find('é').unwrap() + 1;
        assert_eq!(PositionEncoding::Utf16.character(line, inside), None);
        assert_eq!(
            PositionEncoding::Utf16.character(line, line.len() + 1),
            None
        );
    }

    #[test]
    fn a_name_called_twice_on_a_line_is_not_searched_for() {
        assert_eq!(only_call("a.len() + b.len()", "len"), None);
        assert_eq!(only_call("x.length + b.len()", "len"), Some(13));
        assert_eq!(only_call("NewHash(md5.New())", "New"), Some(12));
        assert_eq!(only_call("no call here", "len"), None);
    }

    #[test]
    fn the_negotiated_encoding_defaults_to_utf16() {
        let chose = |v: serde_json::Value| PositionEncoding::negotiated(&v);
        assert_eq!(chose(serde_json::json!({})), PositionEncoding::Utf16);
        assert_eq!(
            chose(serde_json::json!({"capabilities": {"positionEncoding": "utf-8"}})),
            PositionEncoding::Utf8
        );
        assert_eq!(
            chose(serde_json::json!({"capabilities": {"positionEncoding": "utf-32"}})),
            PositionEncoding::Utf32
        );
        assert_eq!(
            chose(serde_json::json!({"capabilities": {"positionEncoding": "ebcdic"}})),
            PositionEncoding::Utf16
        );
    }
}
