//! Each call's answer, kept between analyses with what the resolver read to
//! give it, so the next analysis resolves only the calls whose reads changed.
//!
//! Resolving the calls is most of a warm analysis: on a 1 800-file Python application, over half the time.
//! Editing one file changes what a handful of calls elsewhere read — a name
//! declared or removed, an import that now leads somewhere else — and leaves
//! the reads of every other call answering the same. A call whose input is
//! the same, and whose every read ([`crate::reads`]) answers the same against
//! this analysis's tables, gets the answer it got last time; that answer is
//! taken from here instead of being worked out again.
//!
//! # What is kept, and what is not
//!
//! Kept, call by call, for two [`Step`]s: the first resolution, which each
//! call gets on its own, and the first pass that follows chains of calls,
//! which also reads the lines of the chain tables the other calls fill — each
//! line read is kept with a digest of what it held. Everything else — the
//! later chain passes, the operators, the macros — still runs in full.
//!
//! # Why a kept answer cannot be stale
//!
//! An answer is filed under a digest of the call it was asked about, and
//! each read under a digest of its table, its key and its answer. The
//! resolver reads nothing outside its tables and the questions it notes; a
//! read of a table this build does not have answers "changed". What the reads
//! cannot see is in the context the store is filed under: the build of the
//! engine (the cache directory's), the list of files, where the tree is, and
//! the options. A store written under another context is not opened.
//!
//! A store that cannot be read back — damaged, truncated, from another layout
//! — is ignored, and every call is resolved. Nothing about it can fail an
//! analysis. `verify` never uses it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::models::{CallEdge, CallResolution, Placement};
use crate::reads::{Check, Question, Read};

/// A map hashed the fast way: its keys are this process's own.
type FastMap<K, V> = HashMap<K, V, foldhash::fast::RandomState>;

/// The layout of a store; another one is not read.
const MAGIC: &[u8] = b"muundo-calls-v1\n";

/// A step of the resolution whose answers are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Step {
    /// Each call resolved on its own.
    EachCall,
    /// The first pass following chains of calls.
    FirstChainPass,
    /// The rules that end resolution: the operators a tree answers, and the
    /// calls Python makes.
    LastRules,
}

impl Step {
    /// The step as the store writes it.
    fn number(self) -> u64 {
        match self {
            Step::EachCall => 0,
            Step::FirstChainPass => 1,
            Step::LastRules => 2,
        }
    }

    /// The step the store wrote as `number`.
    fn of(number: u64) -> Option<Self> {
        match number {
            0 => Some(Step::EachCall),
            1 => Some(Step::FirstChainPass),
            2 => Some(Step::LastRules),
            _ => None,
        }
    }
}

/// Where the store of one analysed tree lives, and the context its answers
/// hold in.
pub(crate) struct CallStore {
    path: PathBuf,
    context: u64,
}

impl CallStore {
    /// The store at `path` (see [`path_of`]), for an analysis whose context
    /// digests to `context`.
    pub(crate) fn new(path: PathBuf, context: u64) -> Self {
        CallStore { path, context }
    }

    /// What `read` read back, when it was kept under this store's context.
    pub(crate) fn earlier(&self, read: Option<Earlier>) -> Option<Earlier> {
        read.filter(|earlier| earlier.context == self.context)
    }

    /// The answers of an analysis of this tree, as they come: the entries
    /// are put in a file beside the store once they are many.
    pub(crate) fn kept(&self) -> Kept {
        self.path
            .parent()
            .map_or_else(Kept::default, |dir| Kept::spilling_into(dir.to_owned()))
    }

    /// Keep `kept`, replacing what was there, unless it is what was there —
    /// on another thread, so the analysis goes on meanwhile. A store that
    /// cannot be written is not a reason to fail an analysis.
    pub(crate) fn keep(self, mut kept: Kept, earlier: Option<Earlier>) -> Pending<()> {
        Pending::start(move || {
            if kept.unchanged(earlier.as_ref().map(|old| old.entries.len())) {
                return;
            }
            kept.encode_deferred(earlier.as_ref());
            drop(earlier);
            let Some(parent) = self.path.parent() else {
                return;
            };
            if std::fs::create_dir_all(parent).is_err() {
                return;
            }
            let temporary = temporary_name(parent, "tmp");
            let written = std::fs::File::create(&temporary)
                .and_then(|mut file| kept.write_into(self.context, &mut file));
            if written.is_err() || std::fs::rename(&temporary, &self.path).is_err() {
                let _ = std::fs::remove_file(&temporary);
            }
        })
    }
}

/// Where the store of the tree at `root` lives in the cache directory `dir`,
/// for an analysis that places it under `anchor` and `containment_root` and
/// binds unique names or not. The part of the context that no edit of the
/// tree changes names the store: two callers that analyse one tree
/// differently — the command line and a server — keep a store each, rather
/// than each finding the other's and answering every call again.
pub(crate) fn path_of(
    dir: &Path,
    root: &Path,
    anchor: &Path,
    containment_root: &Path,
    bind_unique_names: bool,
) -> PathBuf {
    let mut h = blake3::Hasher::new();
    for part in [root, anchor, containment_root] {
        let part = part.as_os_str().as_encoded_bytes();
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part);
    }
    h.update(&[u8::from(bind_unique_names)]);
    let name = h.finalize().to_hex();
    dir.join("calls").join(&name[..32])
}

/// Start reading back the store at `path`, on another thread: it is read
/// while the resolver builds its tables.
pub(crate) fn read_back(path: PathBuf) -> Pending<Option<Earlier>> {
    Pending::start(move || decode(&std::fs::read(path).ok()?))
}

/// Work on another thread. Where no thread can be had, the work is not
/// done: reading back is then a miss, and keeping is skipped.
pub(crate) struct Pending<T>(Option<std::thread::JoinHandle<T>>);

impl<T: Send + 'static> Pending<T> {
    /// Start `work` on a thread of its own.
    fn start(work: impl FnOnce() -> T + Send + 'static) -> Self {
        Pending(
            std::thread::Builder::new()
                .name("muundo-calls".into())
                .spawn(work)
                .ok(),
        )
    }

    /// Wait for the work; `None` where it could not be done.
    pub(crate) fn wait(self) -> Option<T> {
        self.0?.join().ok()
    }
}

/// The digest of what a kept answer depends on beside its reads: the files
/// and their languages, the options, and `facts` — anything else the caller
/// knows the resolver to read outside its tables.
pub(crate) fn context_of<'f>(
    files: impl Iterator<Item = (&'f str, crate::parser::Language)>,
    bind_unique_names: bool,
    facts: &[u64],
) -> u64 {
    let mut h = blake3::Hasher::new();
    h.update(MAGIC);
    h.update(&[u8::from(bind_unique_names)]);
    for fact in facts {
        h.update(&fact.to_le_bytes());
    }
    for (path, language) in files {
        h.update(&(path.len() as u64).to_le_bytes());
        h.update(path.as_bytes());
        h.update(&crate::reads::digest_of(&language).to_le_bytes());
    }
    u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap_or_default())
}

/// A line of the chain tables, as a first chain pass reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Row<'r> {
    /// What one file placed under one name: `(file, name)`.
    Placed(&'r str, &'r str),
    /// Where one declaration is called from.
    Site(&'r str),
}

/// What a step answered for one call.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Outcome {
    /// The call's answer; `None` where the step left the call as it was.
    pub(crate) edge: Option<CallEdge>,
    /// The chain lines read, `(file, name)` or the declaration, each with
    /// the digest of what it held.
    pub(crate) placed: Vec<(String, String, u64)>,
    /// The call sites read, by declaration, each with its digest.
    pub(crate) sites: Vec<(String, u64)>,
    /// The further calls the step made of this one.
    pub(crate) more: Vec<CallEdge>,
}

/// The answers an earlier analysis kept, handed out once each.
pub(crate) struct Earlier {
    /// The context they were kept under.
    context: u64,
    /// Every string the answers hold, end to end.
    text: String,
    /// Where each string starts and ends in `text`.
    strings: Vec<(u32, u32)>,
    reads: Vec<Read>,
    questions: FastMap<u64, Question>,
    /// Whether each read answers the same now; asked once, when first needed.
    holds: Vec<Option<bool>>,
    entries: Vec<StoredEntry>,
    /// The reads of every entry, one entry after the other.
    read_numbers: Vec<u32>,
    /// The chain lines of every entry, one entry after the other.
    rows: Vec<StoredRow>,
    /// The further calls of every entry, one entry after the other.
    more: Vec<StoredEdge>,
    /// The entries filed under each step and call, the last one handed out
    /// first.
    by_input: FastMap<(Step, u64), Vec<u32>>,
    /// How many answers were handed out, by step.
    handed: FastMap<Step, usize>,
}

/// One kept answer, its strings by number.
struct StoredEntry {
    edge: Option<StoredEdge>,
    /// Where its reads start and end in `read_numbers`.
    reads: (u32, u32),
    /// Where its chain lines start and end in `rows`.
    rows: (u32, u32),
    /// Where its further calls start and end in `more`.
    more: (u32, u32),
}

/// A kept call, its strings by number.
struct StoredEdge {
    caller: u32,
    callee: u32,
    file_path: u32,
    line_number: u32,
    resolution: Option<CallResolution>,
    resolved_by: Option<u32>,
    placed_by: Option<Placement>,
    wrote: Option<u32>,
    column: Option<u32>,
    declaration_line: Option<u32>,
}

/// A kept chain line: `(file, name)` placed, or a declaration's sites.
struct StoredRow {
    site: bool,
    first: u32,
    /// The name of a placed line; unused for sites.
    second: u32,
    digest: u64,
}

impl Earlier {
    /// String number `n`.
    fn text_of(&self, n: u32) -> &str {
        let (start, end) = self.strings[n as usize];
        &self.text[start as usize..end as usize]
    }

    /// The kept answer of `step` for the call that digests to `input`, when
    /// every read it made answers the same against `check` and every chain
    /// line it read holds what `row_holds` says it now holds: its number,
    /// for [`Self::outcome`].
    pub(crate) fn take(
        &mut self,
        step: Step,
        input: u64,
        check: &Check<'_>,
        mut row_holds: impl FnMut(Row<'_>, u64) -> bool,
    ) -> Option<u32> {
        let at = *self.by_input.get(&(step, input))?.last()?;
        let entry = &self.entries[at as usize];
        let (start, end) = entry.reads;
        for &r in &self.read_numbers[start as usize..end as usize] {
            let r = r as usize;
            let holds = *self.holds[r].get_or_insert_with(|| {
                let read = &self.reads[r];
                check.holds(read, self.questions.get(&read.key))
            });
            if !holds {
                return None;
            }
        }
        let (start, end) = entry.rows;
        for row in &self.rows[start as usize..end as usize] {
            let line = if row.site {
                Row::Site(self.text_of(row.first))
            } else {
                Row::Placed(self.text_of(row.first), self.text_of(row.second))
            };
            if !row_holds(line, row.digest) {
                return None;
            }
        }
        self.by_input.get_mut(&(step, input))?.pop();
        *self.handed.entry(step).or_default() += 1;
        Some(at)
    }

    /// Check every read against `check` at once, those of tables on every
    /// thread: [`Self::take`] then only looks the answer up. The questions
    /// are asked on this thread, which the resolver they ask belongs to.
    pub(crate) fn check_all(&mut self, check: &Check<'_>) {
        use rayon::prelude::*;
        let tables = check.tables();
        let questions = &self.questions;
        self.holds
            .par_iter_mut()
            .zip(self.reads.par_iter())
            .filter(|(_, read)| !questions.contains_key(&read.key))
            .for_each(|(holds, read)| *holds = Some(tables.holds(read)));
        for (holds, read) in self.holds.iter_mut().zip(&self.reads) {
            if let Some(question) = questions.get(&read.key) {
                *holds = Some(check.holds(read, Some(question)));
            }
        }
    }

    /// The answer kept under number `at`.
    pub(crate) fn outcome(&self, at: u32) -> Outcome {
        let entry = &self.entries[at as usize];
        let text = |n: u32| self.text_of(n).to_owned();
        let (start, end) = entry.rows;
        let rows = &self.rows[start as usize..end as usize];
        let (first, last) = entry.more;
        Outcome {
            edge: entry.edge.as_ref().map(|e| self.edge_of(e)),
            placed: rows
                .iter()
                .filter(|r| !r.site)
                .map(|r| (text(r.first), text(r.second), r.digest))
                .collect(),
            sites: rows
                .iter()
                .filter(|r| r.site)
                .map(|r| (text(r.first), r.digest))
                .collect(),
            more: self.more[first as usize..last as usize]
                .iter()
                .map(|e| self.edge_of(e))
                .collect(),
        }
    }

    /// A kept call, its strings read back.
    fn edge_of(&self, e: &StoredEdge) -> CallEdge {
        let text = |n: u32| self.text_of(n).to_owned();
        CallEdge {
            caller: text(e.caller),
            callee: text(e.callee),
            file_path: text(e.file_path),
            line_number: e.line_number,
            resolution: e.resolution,
            resolved_by: e.resolved_by.map(text),
            placed_by: e.placed_by,
            wrote: e.wrote.map(text),
            column: e.column,
            declaration_line: e.declaration_line,
            open_reason: None,
        }
    }

    /// How many answers of `step` [`Self::take`] handed out.
    pub(crate) fn handed_out(&self, step: Step) -> usize {
        self.handed.get(&step).copied().unwrap_or(0)
    }
}

/// Bytes written, little-endian, counts as varints.
#[derive(Default)]
struct Out {
    bytes: Vec<u8>,
}

impl Out {
    /// A number, seven bits a byte.
    fn var(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.bytes.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.bytes.push(v as u8);
    }

    /// A digest, eight bytes.
    fn word(&mut self, v: u64) {
        self.bytes.extend_from_slice(&v.to_le_bytes());
    }

    /// A string, its length first.
    fn text(&mut self, s: &str) {
        self.var(s.len() as u64);
        self.bytes.extend_from_slice(s.as_bytes());
    }
}

/// Bytes read back; every read answers `None` past the end.
struct In<'b> {
    bytes: &'b [u8],
}

impl<'b> In<'b> {
    /// A number written by [`Out::var`].
    fn var(&mut self) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let (&b, rest) = self.bytes.split_first()?;
            self.bytes = rest;
            v |= u64::from(b & 0x7f) << shift;
            if b < 0x80 {
                return Some(v);
            }
        }
        None
    }

    /// A digest written by [`Out::word`].
    fn word(&mut self) -> Option<u64> {
        let (head, rest) = self.bytes.split_first_chunk::<8>()?;
        self.bytes = rest;
        Some(u64::from_le_bytes(*head))
    }

    /// A number that fits 32 bits.
    fn small(&mut self) -> Option<u32> {
        u32::try_from(self.var()?).ok()
    }

    /// `0` read as none, else the number minus one.
    fn maybe(&mut self) -> Option<Option<u32>> {
        match self.small()? {
            0 => Some(None),
            n => Some(Some(n - 1)),
        }
    }

    /// A string written by [`Out::text`].
    fn text(&mut self) -> Option<&'b str> {
        let len = usize::try_from(self.var()?).ok()?;
        let (head, rest) = self.bytes.split_at_checked(len)?;
        self.bytes = rest;
        std::str::from_utf8(head).ok()
    }

    /// Every string, end to end, and where each starts and ends.
    fn strings(&mut self) -> Option<(String, Vec<(u32, u32)>)> {
        let mut text = String::new();
        let mut strings = Vec::new();
        for _ in 0..self.var()? {
            let s = self.text()?;
            let start = u32::try_from(text.len()).ok()?;
            text.push_str(s);
            strings.push((start, u32::try_from(text.len()).ok()?));
        }
        Some((text, strings))
    }

    /// One question, as [`Encoder::bytes`] writes it.
    fn question(&mut self) -> Option<Question> {
        Some(match self.var()? {
            0 => Question::Reaches(
                usize::try_from(self.var()?).ok()?,
                usize::try_from(self.var()?).ok()?,
            ),
            1 => Question::PythonRoots(self.text()?.to_owned()),
            2 => Question::CrateRoot(self.text()?.to_owned()),
            3 => Question::TsConfig(self.text()?.to_owned()),
            4 => Question::GoModule(self.text()?.to_owned()),
            5 => Question::Composer(self.text()?.to_owned()),
            6 => Question::CrateNamed(self.text()?.to_owned()),
            _ => return None,
        })
    }
}

/// Each distinct string once, by number.
#[derive(Default)]
struct Strings {
    numbers: FastMap<Arc<str>, u32>,
    order: Vec<Arc<str>>,
}

impl Strings {
    /// The number of `s`, given it on first sight.
    fn number(&mut self, s: &str) -> u64 {
        if let Some(&n) = self.numbers.get(s) {
            return u64::from(n);
        }
        let n = self.order.len() as u32;
        let shared: Arc<str> = Arc::from(s);
        self.order.push(shared.clone());
        self.numbers.insert(shared, n);
        u64::from(n)
    }

    /// `0` for none, else the string's number plus one.
    fn maybe(&mut self, s: Option<&str>) -> u64 {
        s.map_or(0, |s| self.number(s) + 1)
    }
}

/// The wire spelling of each value of an enum met so far: a handful of
/// values, each spelled once.
struct Spellings<T> {
    known: Vec<(T, String)>,
}

impl<T> Default for Spellings<T> {
    /// No value spelled yet.
    fn default() -> Self {
        Spellings { known: Vec::new() }
    }
}

impl<T: Copy + PartialEq + serde::Serialize> Spellings<T> {
    /// The spelling of `value`.
    fn of(&mut self, value: Option<T>) -> Option<&str> {
        let v = value?;
        let at = match self.known.iter().position(|(k, _)| *k == v) {
            Some(at) => at,
            None => {
                let spelled = serde_json::to_value(v)
                    .ok()
                    .and_then(|s| s.as_str().map(str::to_owned))
                    .unwrap_or_default();
                self.known.push((v, spelled));
                self.known.len() - 1
            }
        };
        Some(self.known[at].1.as_str())
    }
}

/// An enum from its wire spelling.
fn unspelled<T: serde::de::DeserializeOwned>(s: &str) -> Option<T> {
    serde_json::from_value(serde_json::Value::String(s.to_owned())).ok()
}

/// The number a question that asks about one path is written under, as
/// [`Decoder::question`] reads it back.
fn text_question_code(question: &Question) -> u64 {
    match question {
        Question::Reaches(..) => 0,
        Question::PythonRoots(_) => 1,
        Question::CrateRoot(_) => 2,
        Question::TsConfig(_) => 3,
        Question::GoModule(_) => 4,
        Question::Composer(_) => 5,
        Question::CrateNamed(_) => 6,
    }
}

/// `0` for none, else the number plus one.
fn maybe_number(v: Option<u32>) -> u64 {
    v.map_or(0, |v| u64::from(v) + 1)
}

/// How many bytes of the answers' encoding are held in memory before they
/// are put in a file beside the store, whose bytes go on from there.
const SPILL_AT: usize = 32 << 20;

/// The answers of this analysis, written as they come: each one is encoded
/// at once — its strings, reads and questions by number, each kept once —
/// rather than held whole until the end. What the encoding of the entries
/// comes to is put in a file beside the store once it is large, so what an
/// analysis holds does not grow with the number of calls but with the
/// number of distinct strings and reads. The store is closed and written
/// down at the end, by [`CallStore::keep`].
#[derive(Default)]
pub(crate) struct Kept {
    encoder: Encoder,
    /// Whether any answer was worked out by this analysis.
    fresh: bool,
    /// The answers taken from the earlier store before the first one was
    /// worked out, not yet encoded: where none ever is, the store is what it
    /// was and none need be.
    deferred: Vec<(Step, u64, u32)>,
    /// How many answers of each step were worked out by this analysis.
    worked: [usize; 3],
    /// Where the entries are put once there are many: none, and they stay
    /// in memory.
    spill_dir: Option<PathBuf>,
    /// How many bytes of entries are held in memory before they are put in
    /// the file.
    spill_at: usize,
    spill: Option<Spill>,
    /// Whether the entries could not be put in the file: the store is then
    /// not written.
    failed: bool,
}

/// The entries put aside in a file, removed when this is dropped.
struct Spill {
    file: std::fs::File,
    path: PathBuf,
}

impl Drop for Spill {
    /// Remove the file.
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A name no other temporary file of this process has.
fn temporary_name(parent: &Path, what: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    parent.join(format!(".{}.{n}.{what}", std::process::id()))
}

#[cfg(feature = "test-hooks")]
impl Kept {
    /// How many answers of `step` this analysis worked out itself.
    pub(crate) fn worked_out(&self, step: Step) -> usize {
        self.worked[step.number() as usize]
    }
}

impl Kept {
    /// No answer yet; the encoding of the entries is put in a file in `dir`
    /// once it is large.
    pub(crate) fn spilling_into(dir: PathBuf) -> Self {
        Kept {
            spill_dir: Some(dir),
            spill_at: SPILL_AT,
            ..Kept::default()
        }
    }

    /// Keep the answer of `step` for the call that digests to `input`,
    /// handed out by [`Earlier::take`] as number `at`.
    pub(crate) fn add_earlier(&mut self, step: Step, input: u64, at: u32, earlier: &Earlier) {
        if self.failed {
            return;
        }
        if !self.fresh {
            self.deferred.push((step, input, at));
            return;
        }
        self.encoder.earlier(step, input, at, earlier);
        self.put_aside();
    }

    /// Encode the answers taken from `earlier` that were waiting for it.
    fn encode_deferred(&mut self, earlier: Option<&Earlier>) {
        let Some(earlier) = earlier else { return };
        for (step, input, at) in std::mem::take(&mut self.deferred) {
            if self.failed {
                return;
            }
            self.encoder.earlier(step, input, at, earlier);
            self.put_aside();
        }
    }

    /// Keep `outcome` of `step` for the call that digests to `input`, worked
    /// out by this analysis with `reads`; `earlier` is the store the answers
    /// taken so far came from.
    pub(crate) fn add_fresh(
        &mut self,
        step: Step,
        input: u64,
        outcome: Outcome,
        reads: Vec<Read>,
        earlier: Option<&Earlier>,
    ) {
        self.encode_deferred(earlier);
        self.fresh = true;
        self.worked[step.number() as usize] += 1;
        if self.failed {
            return;
        }
        self.encoder.fresh(step, input, &outcome, &reads);
        self.put_aside();
    }

    /// How many answers this analysis worked out, whatever the step.
    #[cfg(test)]
    fn worked_out_total(&self) -> usize {
        self.worked.iter().sum()
    }

    /// Put the entries encoded so far in the file, once they are many.
    fn put_aside(&mut self) {
        let Some(dir) = self.spill_dir.as_deref() else {
            return;
        };
        if self.encoder.body.bytes.len() < self.spill_at {
            return;
        }
        let spill = match self.spill.take() {
            Some(spill) => Some(spill),
            None => std::fs::create_dir_all(dir).ok().and_then(|()| {
                let path = temporary_name(dir, "entries");
                let file = std::fs::File::create(&path).ok()?;
                Some(Spill { file, path })
            }),
        };
        use std::io::Write;
        self.spill = spill.and_then(|mut spill| {
            spill.file.write_all(&self.encoder.body.bytes).ok()?;
            Some(spill)
        });
        if self.spill.is_some() {
            self.encoder.body.bytes.clear();
        } else {
            self.failed = true;
            self.encoder = Encoder::default();
        }
    }

    /// Whether the store need not be written: every answer came from an
    /// earlier store of `earlier` entries, and none of its entries was
    /// dropped.
    fn unchanged(&self, earlier: Option<usize>) -> bool {
        let count = self.encoder.count + self.deferred.len() as u64;
        !self.fresh && earlier.is_some_and(|old| old as u64 == count)
    }

    /// The store's bytes: the layout, the context, the strings, the reads,
    /// the questions, the entries, and a digest of all of it. `None` where
    /// every answer came from `earlier`, and nothing else was dropped.
    #[cfg(test)]
    fn bytes(mut self, earlier: Option<&Earlier>, context: u64) -> Option<Vec<u8>> {
        if self.unchanged(earlier.map(|old| old.entries.len())) {
            return None;
        }
        self.encode_deferred(earlier);
        let mut bytes = Vec::new();
        self.write_into(context, &mut bytes).ok()?;
        Some(bytes)
    }

    /// Write the store to `to`: the layout, the context, the strings, the
    /// reads, the questions, the entries, and a digest of all of it.
    fn write_into(self, context: u64, to: &mut impl std::io::Write) -> std::io::Result<()> {
        if self.failed {
            return Err(std::io::Error::other("the entries were not kept"));
        }
        let mut sink = Sink {
            to,
            hasher: blake3::Hasher::new(),
        };
        let spilled = self.spill.as_ref().map(|spill| spill.path.clone());
        self.encoder.write_into(context, &mut sink, spilled)?;
        let digest = sink.hasher.finalize();
        sink.to.write_all(digest.as_bytes())
    }
}

/// What is written, and the digest of it.
struct Sink<'w, W: std::io::Write> {
    to: &'w mut W,
    hasher: blake3::Hasher,
}

impl<W: std::io::Write> Sink<'_, W> {
    /// Write `bytes`.
    fn put(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.hasher.update(bytes);
        self.to.write_all(bytes)
    }

    /// Write what `out` holds, once it holds much.
    fn drain(&mut self, out: &mut Out) -> std::io::Result<()> {
        if out.bytes.len() >= 1 << 20 {
            self.flush(out)?;
        }
        Ok(())
    }

    /// Write what `out` holds.
    fn flush(&mut self, out: &mut Out) -> std::io::Result<()> {
        self.put(&out.bytes)?;
        out.bytes.clear();
        Ok(())
    }
}

/// The store, written entry by entry: strings and reads by number.
#[derive(Default)]
struct Encoder {
    strings: Strings,
    resolutions: Spellings<CallResolution>,
    placements: Spellings<Placement>,
    /// The number each string of the earlier store was given, `u32::MAX`
    /// for none yet.
    of_earlier_strings: Vec<u32>,
    /// The number each read of the earlier store was given, `u32::MAX` for
    /// none yet.
    of_earlier_reads: Vec<u32>,
    of_fresh: FastMap<Read, u32>,
    reads: Vec<Read>,
    questions: Vec<(u64, Question)>,
    body: Out,
    count: u64,
}

impl Encoder {
    /// Write an entry of the earlier store, renumbered.
    fn earlier(&mut self, step: Step, input: u64, at: u32, earlier: &Earlier) {
        let entry = &earlier.entries[at as usize];
        let (start, end) = entry.reads;
        let mut numbers: Vec<u32> = earlier.read_numbers[start as usize..end as usize]
            .iter()
            .map(|&r| self.earlier_read(r, earlier))
            .collect();
        numbers.sort_unstable();
        self.head(step, input);
        match &entry.edge {
            Some(e) => {
                self.body.var(1);
                self.earlier_edge(e, earlier);
            }
            None => self.body.var(0),
        }
        self.read_numbers(&numbers);
        let (start, end) = entry.rows;
        let rows = &earlier.rows[start as usize..end as usize];
        self.body.var(rows.len() as u64);
        for row in rows {
            self.body.var(u64::from(row.site));
            let first = self.earlier_string(row.first, earlier);
            self.body.var(first);
            if !row.site {
                let second = self.earlier_string(row.second, earlier);
                self.body.var(second);
            }
            self.body.word(row.digest);
        }
        let (first, last) = entry.more;
        let more = &earlier.more[first as usize..last as usize];
        self.body.var(more.len() as u64);
        for e in more {
            self.earlier_edge(e, earlier);
        }
    }

    /// Write a call of the earlier store.
    fn earlier_edge(&mut self, e: &StoredEdge, earlier: &Earlier) {
        let text = |n: u32| earlier.text_of(n);
        let resolution = self.resolutions.of(e.resolution).map(str::to_owned);
        let placed_by = self.placements.of(e.placed_by).map(str::to_owned);
        self.edge(StoredEdgeText {
            caller: text(e.caller),
            callee: text(e.callee),
            file_path: text(e.file_path),
            line_number: e.line_number,
            resolution: resolution.as_deref(),
            resolved_by: e.resolved_by.map(text),
            placed_by: placed_by.as_deref(),
            wrote: e.wrote.map(text),
            column: e.column,
            declaration_line: e.declaration_line,
        });
    }

    /// Write a call this analysis worked out.
    fn call(&mut self, e: &CallEdge) {
        let resolution = self.resolutions.of(e.resolution).map(str::to_owned);
        let placed_by = self.placements.of(e.placed_by).map(str::to_owned);
        let CallEdge {
            caller,
            callee,
            file_path,
            line_number,
            resolution: _,
            resolved_by,
            placed_by: _,
            wrote,
            column,
            declaration_line,
            open_reason: _,
        } = e;
        self.edge(StoredEdgeText {
            caller,
            callee,
            file_path,
            line_number: *line_number,
            resolution: resolution.as_deref(),
            resolved_by: resolved_by.as_deref(),
            placed_by: placed_by.as_deref(),
            wrote: wrote.as_deref(),
            column: *column,
            declaration_line: *declaration_line,
        });
    }

    /// Write an entry this analysis worked out.
    fn fresh(&mut self, step: Step, input: u64, outcome: &Outcome, reads: &[Read]) {
        let mut numbers: Vec<u32> = reads.iter().map(|&read| self.fresh_read(read)).collect();
        numbers.sort_unstable();
        self.head(step, input);
        match &outcome.edge {
            Some(e) => {
                self.body.var(1);
                self.call(e);
            }
            None => self.body.var(0),
        }
        self.read_numbers(&numbers);
        self.body
            .var((outcome.placed.len() + outcome.sites.len()) as u64);
        for (file, name, digest) in &outcome.placed {
            self.body.var(0);
            let file = self.strings.number(file);
            self.body.var(file);
            let name = self.strings.number(name);
            self.body.var(name);
            self.body.word(*digest);
        }
        for (target, digest) in &outcome.sites {
            self.body.var(1);
            let target = self.strings.number(target);
            self.body.var(target);
            self.body.word(*digest);
        }
        self.body.var(outcome.more.len() as u64);
        for e in &outcome.more {
            self.call(e);
        }
    }

    /// The step and the call an entry is filed under.
    fn head(&mut self, step: Step, input: u64) {
        self.count += 1;
        self.body.var(step.number());
        self.body.word(input);
    }

    /// The reads of an entry, by number, in order.
    fn read_numbers(&mut self, numbers: &[u32]) {
        self.body.var(numbers.len() as u64);
        let mut last = 0u32;
        for &n in numbers {
            self.body.var(u64::from(n - last));
            last = n;
        }
    }

    /// The number of string `n` of the earlier store.
    fn earlier_string(&mut self, n: u32, earlier: &Earlier) -> u64 {
        if self.of_earlier_strings.len() < earlier.strings.len() {
            self.of_earlier_strings
                .resize(earlier.strings.len(), u32::MAX);
        }
        let known = self.of_earlier_strings[n as usize];
        if known != u32::MAX {
            return u64::from(known);
        }
        let number = self.strings.number(earlier.text_of(n));
        self.of_earlier_strings[n as usize] = number as u32;
        number
    }

    /// The number of read `r` of the earlier store.
    fn earlier_read(&mut self, r: u32, earlier: &Earlier) -> u32 {
        if self.of_earlier_reads.len() < earlier.reads.len() {
            self.of_earlier_reads.resize(earlier.reads.len(), u32::MAX);
        }
        let r = r as usize;
        if self.of_earlier_reads[r] == u32::MAX {
            let read = earlier.reads[r];
            let asked = earlier.questions.get(&read.key).cloned();
            self.of_earlier_reads[r] = self.push(read, asked);
        }
        self.of_earlier_reads[r]
    }

    /// The number of a read this analysis made.
    fn fresh_read(&mut self, read: Read) -> u32 {
        if let Some(&n) = self.of_fresh.get(&read) {
            return n;
        }
        let asked = (read.table >= 300)
            .then(|| crate::reads::question(read.key))
            .flatten();
        let n = self.push(read, asked);
        self.of_fresh.insert(read, n);
        n
    }

    /// Give `read` the next number, and keep the question it asked.
    fn push(&mut self, read: Read, asked: Option<Question>) -> u32 {
        if let Some(question) = asked {
            self.questions.push((read.key, question));
        }
        self.reads.push(read);
        (self.reads.len() - 1) as u32
    }

    /// Write one call, its strings by number.
    fn edge(&mut self, e: StoredEdgeText<'_>) {
        for s in [e.caller, e.callee, e.file_path] {
            let n = self.strings.number(s);
            self.body.var(n);
        }
        self.body.var(u64::from(e.line_number));
        for s in [e.resolution, e.resolved_by, e.placed_by, e.wrote] {
            let n = self.strings.maybe(s);
            self.body.var(n);
        }
        self.body.var(maybe_number(e.column));
        self.body.var(maybe_number(e.declaration_line));
    }

    /// Everything but the digest that closes it: the layout, the context,
    /// the strings, the reads, the questions, and the entries — those put
    /// aside in the file `spilled` first, then those still held.
    fn write_into<W: std::io::Write>(
        self,
        context: u64,
        sink: &mut Sink<'_, W>,
        spilled: Option<PathBuf>,
    ) -> std::io::Result<()> {
        let mut out = Out::default();
        out.bytes.extend_from_slice(MAGIC);
        out.word(context);
        out.var(self.strings.order.len() as u64);
        for s in &self.strings.order {
            out.text(s);
            sink.drain(&mut out)?;
        }
        out.var(self.reads.len() as u64);
        for read in &self.reads {
            out.var(u64::from(read.table));
            out.word(read.key);
            out.word(read.answer);
            sink.drain(&mut out)?;
        }
        out.var(self.questions.len() as u64);
        for (key, question) in &self.questions {
            out.word(*key);
            match question {
                Question::Reaches(from, to) => {
                    out.var(0);
                    out.var(*from as u64);
                    out.var(*to as u64);
                }
                Question::PythonRoots(text)
                | Question::CrateRoot(text)
                | Question::TsConfig(text)
                | Question::GoModule(text)
                | Question::Composer(text)
                | Question::CrateNamed(text) => {
                    out.var(text_question_code(question));
                    out.text(text);
                }
            }
            sink.drain(&mut out)?;
        }
        out.var(self.count);
        sink.flush(&mut out)?;
        if let Some(path) = spilled {
            use std::io::Read as _;
            let mut file = std::fs::File::open(path)?;
            let mut chunk = vec![0u8; 1 << 20];
            loop {
                let n = file.read(&mut chunk)?;
                if n == 0 {
                    break;
                }
                sink.put(&chunk[..n])?;
            }
        }
        sink.put(&self.body.bytes)
    }
}

/// A call to write, its texts borrowed and its enums spelled.
struct StoredEdgeText<'t> {
    caller: &'t str,
    callee: &'t str,
    file_path: &'t str,
    line_number: u32,
    resolution: Option<&'t str>,
    resolved_by: Option<&'t str>,
    placed_by: Option<&'t str>,
    wrote: Option<&'t str>,
    column: Option<u32>,
    declaration_line: Option<u32>,
}

/// A store's bytes read back, when they are whole and of this layout.
fn decode(bytes: &[u8]) -> Option<Earlier> {
    let (content, digest) = bytes.split_at_checked(bytes.len().checked_sub(32)?)?;
    if blake3::hash(content).as_bytes() != digest {
        return None;
    }
    let mut at = In {
        bytes: content.strip_prefix(MAGIC)?,
    };
    let context = at.word()?;
    let (text, strings) = at.strings()?;
    let reads: Vec<Read> = (0..at.var()?)
        .map(|_| {
            Some(Read {
                table: u16::try_from(at.var()?).ok()?,
                key: at.word()?,
                answer: at.word()?,
            })
        })
        .collect::<Option<_>>()?;
    let questions = (0..at.var()?)
        .map(|_| Some((at.word()?, at.question()?)))
        .collect::<Option<FastMap<_, _>>>()?;
    let mut decoder = Decoder {
        at,
        strings: &strings,
        text: &text,
        reads: reads.len(),
        resolutions: FastMap::default(),
        placements: FastMap::default(),
        read_numbers: Vec::new(),
        rows: Vec::new(),
        more: Vec::new(),
    };
    let count = usize::try_from(decoder.at.var()?).ok()?;
    let mut entries = Vec::with_capacity(count.min(content.len()));
    let mut by_input: FastMap<(Step, u64), Vec<u32>> = FastMap::default();
    for i in 0..count {
        let step = Step::of(decoder.at.var()?)?;
        let input = decoder.at.word()?;
        entries.push(decoder.entry()?);
        by_input
            .entry((step, input))
            .or_default()
            .push(u32::try_from(i).ok()?);
    }
    if !decoder.at.bytes.is_empty() {
        return None;
    }
    let (read_numbers, rows, more) = (decoder.read_numbers, decoder.rows, decoder.more);
    Some(Earlier {
        context,
        text,
        strings,
        holds: vec![None; reads.len()],
        reads,
        questions,
        entries,
        read_numbers,
        rows,
        more,
        by_input,
        handed: FastMap::default(),
    })
}

/// The entries of a store, read back one by one.
struct Decoder<'b, 's> {
    at: In<'b>,
    strings: &'s [(u32, u32)],
    text: &'s str,
    /// How many reads the store holds.
    reads: usize,
    resolutions: FastMap<u32, CallResolution>,
    placements: FastMap<u32, Placement>,
    read_numbers: Vec<u32>,
    rows: Vec<StoredRow>,
    more: Vec<StoredEdge>,
}

impl Decoder<'_, '_> {
    /// A string's number, when the store holds that many.
    fn string(&mut self) -> Option<u32> {
        let n = self.at.small()?;
        ((n as usize) < self.strings.len()).then_some(n)
    }

    /// A string's number or none, when the store holds that many.
    fn maybe_string(&mut self) -> Option<Option<u32>> {
        match self.at.maybe()? {
            Some(n) if (n as usize) >= self.strings.len() => None,
            n => Some(n),
        }
    }

    /// An enum spelled by string `n`, read once per string.
    fn spelled<T: Copy + serde::de::DeserializeOwned>(
        n: Option<u32>,
        known: &mut FastMap<u32, T>,
        text: impl Fn(u32) -> String,
    ) -> Option<Option<T>> {
        let Some(n) = n else { return Some(None) };
        if let Some(v) = known.get(&n) {
            return Some(Some(*v));
        }
        let v: T = unspelled(&text(n))?;
        known.insert(n, v);
        Some(Some(v))
    }

    /// One entry, as [`Encoder::earlier`] and [`Encoder::fresh`] write it.
    fn entry(&mut self) -> Option<StoredEntry> {
        let edge = match self.at.var()? {
            0 => None,
            1 => Some(self.edge()?),
            _ => return None,
        };
        let reads = self.read_numbers()?;
        let rows = self.rows()?;
        let start = u32::try_from(self.more.len()).ok()?;
        for _ in 0..self.at.var()? {
            let e = self.edge()?;
            self.more.push(e);
        }
        let more = (start, u32::try_from(self.more.len()).ok()?);
        Some(StoredEntry {
            edge,
            reads,
            rows,
            more,
        })
    }

    /// An entry's reads, by number: where they start and end.
    fn read_numbers(&mut self) -> Option<(u32, u32)> {
        let start = u32::try_from(self.read_numbers.len()).ok()?;
        let mut last = 0u32;
        for _ in 0..self.at.var()? {
            last = last.checked_add(self.at.small()?)?;
            if last as usize >= self.reads {
                return None;
            }
            self.read_numbers.push(last);
        }
        Some((start, u32::try_from(self.read_numbers.len()).ok()?))
    }

    /// An entry's chain lines: where they start and end.
    fn rows(&mut self) -> Option<(u32, u32)> {
        let start = u32::try_from(self.rows.len()).ok()?;
        for _ in 0..self.at.var()? {
            let row = match self.at.var()? {
                0 => StoredRow {
                    site: false,
                    first: self.string()?,
                    second: self.string()?,
                    digest: self.at.word()?,
                },
                1 => StoredRow {
                    site: true,
                    first: self.string()?,
                    second: 0,
                    digest: self.at.word()?,
                },
                _ => return None,
            };
            self.rows.push(row);
        }
        Some((start, u32::try_from(self.rows.len()).ok()?))
    }

    /// One call, as [`Encoder::edge`] writes it.
    fn edge(&mut self) -> Option<StoredEdge> {
        let [caller, callee, file_path] = [self.string()?, self.string()?, self.string()?];
        let line_number = self.at.small()?;
        let resolution = self.maybe_string()?;
        let resolved_by = self.maybe_string()?;
        let placed_by = self.maybe_string()?;
        let wrote = self.maybe_string()?;
        let column = self.at.maybe()?;
        let declaration_line = self.at.maybe()?;
        let (strings, text) = (self.strings, self.text);
        let text_of = |n: u32| {
            let (start, end) = strings[n as usize];
            text[start as usize..end as usize].to_owned()
        };
        let resolution = Self::spelled(resolution, &mut self.resolutions, text_of)?;
        let placed_by = Self::spelled(placed_by, &mut self.placements, text_of)?;
        Some(StoredEdge {
            caller,
            callee,
            file_path,
            line_number,
            resolution,
            resolved_by,
            placed_by,
            wrote,
            column,
            declaration_line,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(callee: &str) -> CallEdge {
        CallEdge {
            caller: "a.py::f".into(),
            callee: callee.into(),
            file_path: "a.py".into(),
            line_number: 3,
            resolution: Some(CallResolution::InTree),
            resolved_by: None,
            placed_by: Some(Placement::CallersFile),
            wrote: Some("g".into()),
            column: Some(5),
            declaration_line: None,
            open_reason: None,
        }
    }

    fn read(table: u16, key: u64) -> Read {
        Read {
            table,
            key,
            answer: key * 7,
        }
    }

    /// A store of two answers, one of each step.
    fn two_answers() -> Kept {
        let mut kept = Kept::default();
        let first = Outcome {
            edge: Some(edge("a.py::g")),
            ..Outcome::default()
        };
        kept.add_fresh(
            Step::EachCall,
            11,
            first,
            vec![read(3, 1), read(9, 2)],
            None,
        );
        let second = Outcome {
            edge: None,
            placed: vec![("a.py".into(), "g".into(), 42)],
            sites: vec![("a.py::g".into(), 43)],
            more: vec![edge("a.py::h")],
        };
        kept.add_fresh(Step::FirstChainPass, 12, second, vec![read(3, 1)], None);
        kept
    }

    struct Nothing;

    impl crate::reads::Answers for Nothing {
        fn answer(&self, _: &Question) -> u64 {
            0
        }
    }

    #[test]
    fn what_is_kept_reads_back_as_it_was() {
        let bytes = two_answers()
            .bytes(None, 99)
            .expect("fresh answers are written");
        let mut earlier = decode(&bytes).expect("reads back");
        assert_eq!(earlier.context, 99);
        // No table is known to this check, so no read holds...
        let check = Check::new(&[], &Nothing);
        assert!(earlier
            .take(Step::EachCall, 11, &check, |_, _| true)
            .is_none());
        // ...and an entry is handed out only once it has been taken.
        assert_eq!(earlier.handed_out(Step::EachCall), 0);
        let at = earlier.by_input[&(Step::EachCall, 11)][0];
        assert_eq!(earlier.outcome(at).edge, Some(edge("a.py::g")));
        let at = earlier.by_input[&(Step::FirstChainPass, 12)][0];
        let outcome = earlier.outcome(at);
        assert_eq!(outcome.edge, None);
        assert_eq!(
            outcome.placed,
            vec![("a.py".to_string(), "g".to_string(), 42)]
        );
        assert_eq!(outcome.sites, vec![("a.py::g".to_string(), 43)]);
        assert_eq!(outcome.more, vec![edge("a.py::h")]);
    }

    #[test]
    fn answers_taken_from_the_earlier_store_are_written_again_alike() {
        let bytes = two_answers().bytes(None, 99).expect("written");
        let earlier = decode(&bytes).expect("reads back");
        let mut again = Kept::default();
        again.add_earlier(Step::EachCall, 11, 0, &earlier);
        again.add_earlier(Step::FirstChainPass, 12, 1, &earlier);
        assert!(
            again.bytes(Some(&earlier), 99).is_none(),
            "nothing new and nothing dropped: the store stays as it is"
        );
        let mut fewer = Kept::default();
        fewer.add_earlier(Step::FirstChainPass, 12, 1, &earlier);
        let rewritten =
            decode(&fewer.bytes(Some(&earlier), 99).expect("one dropped")).expect("reads back");
        assert_eq!(rewritten.entries.len(), 1);
        assert_eq!(rewritten.outcome(0), earlier.outcome(1));
        assert_eq!(
            rewritten.reads,
            vec![read(3, 1)],
            "the reads no entry makes are dropped"
        );
    }

    #[test]
    fn a_store_that_is_not_whole_is_not_read() {
        let bytes = two_answers().bytes(None, 99).expect("written");
        assert!(decode(&bytes[..bytes.len() - 1]).is_none(), "truncated");
        let mut flipped = bytes.clone();
        flipped[MAGIC.len() + 9] ^= 1;
        assert!(decode(&flipped).is_none(), "damaged");
        assert!(decode(b"").is_none(), "empty");
    }

    #[test]
    fn a_store_kept_under_another_context_is_not_used() {
        let dir = std::env::temp_dir().join(format!("muundo-call-store-{}", std::process::id()));
        let tree = Path::new("/tree");
        let store = CallStore::new(path_of(&dir, tree, tree, tree, false), 5);
        let read = decode(&two_answers().bytes(None, 6).expect("written"));
        assert!(store.earlier(read).is_none());
        let read = decode(&two_answers().bytes(None, 5).expect("written"));
        assert!(store.earlier(read).is_some());
    }

    /// `n` answers, each with its own call and some reads and questions
    /// shared with the others.
    fn many_answers(kept: &mut Kept, n: u64) {
        for i in 0..n {
            let outcome = Outcome {
                edge: Some(edge(&format!("a.py::g{i}"))),
                placed: vec![("a.py".into(), format!("n{i}"), i)],
                sites: vec![(format!("a.py::s{i}"), i + 1)],
                more: vec![edge(&format!("a.py::h{i}"))],
            };
            let step = if i.is_multiple_of(2) {
                Step::EachCall
            } else {
                Step::FirstChainPass
            };
            kept.add_fresh(step, i, outcome, vec![read(3, i % 5), read(9, i)], None);
        }
    }

    fn spill_files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|d| d.flatten().map(|e| e.path()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn entries_put_aside_in_a_file_are_written_as_if_they_were_held() {
        let dir = std::env::temp_dir().join(format!("muundo-spill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut held = Kept::default();
        many_answers(&mut held, 200);
        let mut put_aside = Kept::spilling_into(dir.clone());
        put_aside.spill_at = 64;
        many_answers(&mut put_aside, 200);
        assert!(put_aside.spill.is_some(), "the entries went to a file");
        assert!(
            put_aside.encoder.body.bytes.len() < 64 + 1024,
            "and are not held in memory"
        );
        assert_eq!(put_aside.worked_out_total(), 200);
        let held = held.bytes(None, 7).expect("written");
        let put_aside = put_aside.bytes(None, 7).expect("written");
        assert_eq!(held, put_aside, "the same store, byte for byte");
        let mut earlier = decode(&put_aside).expect("reads back");
        assert_eq!(earlier.entries.len(), 200);
        let at = earlier.by_input[&(Step::FirstChainPass, 7)][0];
        assert_eq!(earlier.outcome(at).sites, vec![("a.py::s7".to_string(), 8)]);
        assert!(earlier
            .take(Step::EachCall, 4, &Check::new(&[], &Nothing), |_, _| true)
            .is_none());
        assert!(spill_files(&dir).is_empty(), "the file is gone with it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn entries_put_aside_are_removed_when_the_analysis_ends_without_writing() {
        let dir = std::env::temp_dir().join(format!("muundo-spill-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut kept = Kept::spilling_into(dir.clone());
        kept.spill_at = 64;
        many_answers(&mut kept, 50);
        assert_eq!(spill_files(&dir).len(), 1);
        drop(kept);
        assert!(spill_files(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_store_kept_through_a_file_is_read_back_and_kept_alike() {
        let dir = std::env::temp_dir().join(format!("muundo-kept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let tree = Path::new("/tree");
        let path = path_of(&dir, tree, tree, tree, false);
        let store = CallStore::new(path.clone(), 5);
        let mut kept = store.kept();
        kept.spill_at = 64;
        many_answers(&mut kept, 120);
        assert!(store.keep(kept, None).wait().is_some());
        let first = std::fs::read(&path).expect("kept");
        let leftovers: Vec<_> = spill_files(path.parent().expect("a directory"))
            .into_iter()
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.'))
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "no temporary file is left: {leftovers:?}"
        );
        // Taking every answer again and working out none writes nothing new.
        let store = CallStore::new(path.clone(), 5);
        let earlier = store
            .earlier(read_back(path.clone()).wait().flatten())
            .expect("opened");
        let mut again = store.kept();
        for (at, i) in (0..120u32).zip(0u64..) {
            let step = if i.is_multiple_of(2) {
                Step::EachCall
            } else {
                Step::FirstChainPass
            };
            again.add_earlier(step, i, at, &earlier);
        }
        assert!(store.keep(again, Some(earlier)).wait().is_some());
        assert_eq!(std::fs::read(&path).expect("kept"), first, "left as it was");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn answers_taken_before_and_after_one_worked_out_are_kept_in_order() {
        let dir = std::env::temp_dir().join(format!("muundo-mixed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut first = Kept::default();
        many_answers(&mut first, 30);
        let earlier = decode(&first.bytes(None, 5).expect("written")).expect("reads back");
        // Answers 0, 1 and 2 taken, a new one worked out, then answer 5 taken.
        let mut kept = Kept::spilling_into(dir.clone());
        kept.spill_at = 64;
        let step = |i: u64| {
            if i.is_multiple_of(2) {
                Step::EachCall
            } else {
                Step::FirstChainPass
            }
        };
        for i in [0u64, 1, 2] {
            kept.add_earlier(step(i), i, i as u32, &earlier);
        }
        assert!(
            !kept.fresh && kept.deferred.len() == 3,
            "waiting for a reason to be written"
        );
        let outcome = Outcome {
            edge: Some(edge("a.py::new")),
            ..Outcome::default()
        };
        kept.add_fresh(
            Step::EachCall,
            1000,
            outcome,
            vec![read(3, 1), read(9, 77)],
            Some(&earlier),
        );
        assert!(kept.deferred.is_empty());
        kept.add_earlier(step(5), 5, 5, &earlier);
        let rewritten =
            decode(&kept.bytes(Some(&earlier), 5).expect("written")).expect("reads back");
        assert_eq!(rewritten.entries.len(), 5);
        let inputs: Vec<u64> = {
            let mut all: Vec<(u32, u64)> = rewritten
                .by_input
                .iter()
                .flat_map(|((_, input), at)| at.iter().map(|&n| (n, *input)))
                .collect();
            all.sort_unstable();
            all.into_iter().map(|(_, input)| input).collect()
        };
        assert_eq!(
            inputs,
            vec![0, 1, 2, 1000, 5],
            "in the order they were kept"
        );
        assert_eq!(rewritten.outcome(0), earlier.outcome(0));
        assert_eq!(rewritten.outcome(2), earlier.outcome(2));
        assert_eq!(rewritten.outcome(3).edge, Some(edge("a.py::new")));
        assert_eq!(rewritten.outcome(4), earlier.outcome(5));
        assert!(spill_files(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
