//! The answer of an earlier analysis of a tree, given again when nothing it
//! was made from has moved — not a byte of a file, not a configuration, not an
//! option.
//!
//! What is kept is the answer exactly as it was written out — the bytes the
//! command line printed — so giving it again costs reading it, and keeping it
//! costs writing what was printed anyway, beside printing it: no report is
//! encoded or decoded for it. A [`ReportReuse`] is taken before an analysis;
//! after it, [`ReportReuse::finish`] and [`ToKeep::writer`] keep its answer
//! as it is written out, on a thread of their own. An
//! answer is given again only when all of these hold, each checked afresh:
//!
//! - the same engine build (the cache directory's), the same options, the
//!   same `MUUNDO_*` environment, the same root, and the same form of answer;
//! - the same photograph of the tree: the path and the bytes of every file
//!   the walk sees — every file, not only the sources, hidden ones included,
//!   `.git` aside — and the target of every link;
//! - every look the analysis took beside its sources ([`crate::witness`]) —
//!   a configuration read, a marker looked for, a path made canonical —
//!   answers the same;
//! - the configuration evidence the report carries for a verifier holds:
//!   each place it found no configuration is still empty, and each
//!   configuration it read still hashes to what it recorded.
//!
//! An analysis that asks a language server, reads a Python environment or a
//! TypeScript library reads a world outside the tree, and is never kept.
//! An answer is kept only when the tree photographed before the analysis is
//! the tree photographed after it. Given again, it differs from a fresh one
//! only by the time it was made.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use crate::analyzer::AnalyzeOptions;
use crate::models::AnalysisReport;
use crate::verify::ConfigurationEvidence;
use crate::witness::Look;

/// An analysis of `options` through `cache`, for a caller that holds the
/// report rather than printing it: a full report whose every input is
/// unchanged is given again, read back from its JSON; otherwise the tree is
/// analysed and its report kept, as JSON written under `form`, on a thread of
/// its own — the caller does not wait for it. Without a cache, the tree is
/// analysed from nothing. The report is the one a fresh analysis gives, but
/// for the time it was made.
pub fn analyze_reusing(
    options: &AnalyzeOptions,
    cancel: &crate::cancel::CancellationToken,
    cache: Option<&crate::parse_cache::ParseCache>,
    form: &str,
) -> crate::error::Result<std::sync::Arc<AnalysisReport>> {
    let reuse = cache
        .filter(|_| options.plan == crate::analyzer::AnalysisPlan::Full)
        .and_then(|cache| ReportReuse::begin(options, cache, form));
    let given = reuse
        .as_ref()
        .and_then(ReportReuse::given_again)
        .and_then(|given| serde_json::from_slice(&given.bytes).ok());
    if let Some(report) = given {
        cancel.check()?;
        return Ok(std::sync::Arc::new(report));
    }
    let report = std::sync::Arc::new(crate::analyzer::analyze_with_parse_cache(
        options, cancel, cache,
    )?);
    if let Some(reuse) = reuse {
        let keeping = reuse.finish(&report);
        let kept = std::sync::Arc::clone(&report);
        let _ = std::thread::Builder::new()
            .name("muundo-keep".into())
            .spawn(move || {
                let mut out = std::io::BufWriter::with_capacity(1 << 20, keeping.writer());
                if serde_json::to_writer(&mut out, kept.as_ref()).is_ok() {
                    if let Ok(writer) = out.into_inner() {
                        writer.finish();
                    }
                }
            });
    }
    Ok(report)
}

/// The layout of a kept answer; another one is not read.
const MAGIC: &[u8] = b"muundo-answer-v1\n";

/// What a kept answer is filed under: everything the analysis was asked, and
/// the form the answer was written in.
fn key_of(options: &AnalyzeOptions, root: &Path, form: &str) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(MAGIC);
    let options = format!("{options:?}");
    // The languages modules registered read files the options do not name.
    let modules = crate::parser::language_module::registered_identity();
    // The program named in the answer, which another program must not be given.
    let program = format!("{:?}", crate::program::recorded());
    for part in [
        options.as_bytes(),
        root.as_os_str().as_encoded_bytes(),
        form.as_bytes(),
        modules.as_bytes(),
        program.as_bytes(),
    ] {
        h.update(&(part.len() as u64).to_le_bytes());
        h.update(part);
    }
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(name, _)| name.starts_with("MUUNDO_"))
        .collect();
    env.sort();
    for (name, value) in env {
        for part in [name, value] {
            h.update(&(part.len() as u64).to_le_bytes());
            h.update(part.as_bytes());
        }
    }
    *h.finalize().as_bytes()
}

/// Whether an analysis with these options reads only the tree: no language
/// server, no Python environment, no TypeScript library.
fn reads_only_the_tree(options: &AnalyzeOptions) -> bool {
    options.language_server.is_none()
        && options.python_env.is_none()
        && options.typescript_lib.is_none()
}

/// How a tree is photographed: whether the walk crosses into other file
/// systems, as the analysis's does, and how much it may read.
#[derive(Clone, Copy)]
struct Walk {
    /// [`AnalyzeOptions::cross_filesystem`].
    cross_filesystem: bool,
    /// [`AnalyzeOptions::max_file_count`]: the most files photographed.
    max_files: usize,
    /// [`AnalyzeOptions::max_total_bytes`]: the most bytes photographed.
    max_bytes: u64,
}

impl Walk {
    /// The walk an analysis of `options` is photographed with.
    fn of(options: &AnalyzeOptions) -> Self {
        Walk {
            cross_filesystem: options.cross_filesystem,
            max_files: options.max_file_count,
            max_bytes: options.max_total_bytes,
        }
    }
}

/// The photograph of the tree at `root`: every file the walk sees, by path,
/// with its bytes, and every link with its target. `None` when any of it
/// cannot be read — a tree that cannot be photographed is not answered again.
///
/// It reads no more than the analysis may: past the analysis's file count or
/// total bytes — counted over every file here, not only the sources — the
/// walk stops, and the tree is not answered again. A tree of that size is
/// analysed, or refused, as if nothing were kept.
///
/// The walk honours the tree's own `.gitignore` files, as the analysis's does,
/// and sees hidden files, which the analysis's does not: more is
/// photographed than is read, never less.
fn photograph(root: &Path, walk_with: Walk) -> Option<[u8; 32]> {
    use rayon::prelude::*;
    let mut entries: Vec<(PathBuf, bool)> = Vec::new();
    let walk = ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .parents(false)
        .follow_links(false)
        .same_file_system(!walk_with.cross_filesystem)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();
    let mut bytes = 0u64;
    for entry in walk {
        let entry = entry.ok()?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            continue;
        }
        if !kind.is_symlink() {
            bytes = bytes.saturating_add(entry.metadata().ok()?.len());
        }
        if entries.len() >= walk_with.max_files || bytes > walk_with.max_bytes {
            return None;
        }
        entries.push((entry.into_path(), kind.is_symlink()));
    }
    entries.sort();
    let digests: Vec<Option<[u8; 32]>> = entries
        .par_iter()
        .map(|(path, link)| {
            if *link {
                let target = std::fs::read_link(path).ok()?;
                Some(*blake3::hash(target.as_os_str().as_encoded_bytes()).as_bytes())
            } else {
                Some(*blake3::hash(&std::fs::read(path).ok()?).as_bytes())
            }
        })
        .collect();
    let mut h = blake3::Hasher::new();
    for ((path, link), digest) in entries.iter().zip(digests) {
        let path = path
            .strip_prefix(root)
            .unwrap_or(path)
            .as_os_str()
            .as_encoded_bytes();
        h.update(&(path.len() as u64).to_le_bytes());
        h.update(path);
        h.update(&[u8::from(*link)]);
        h.update(&digest?);
    }
    Some(*h.finalize().as_bytes())
}

/// An answer given again: the bytes to write out, made at this moment, and
/// whether the report they hold is complete.
pub struct GivenAgain {
    /// The answer as it was written out, with the time it was made replaced
    /// by now.
    pub bytes: Vec<u8>,
    /// [`AnalysisReport::is_complete`] of the report the answer holds.
    pub complete: bool,
}

/// One analysis's half of giving an answer again: the photograph taken before
/// it, and the record of the looks it takes while it runs.
///
/// Taken on the thread that then runs the analysis, which is the thread the
/// looks are recorded on.
pub struct ReportReuse {
    path: PathBuf,
    key: [u8; 32],
    photograph: [u8; 32],
    root: PathBuf,
    walk: Walk,
    record: crate::witness::Record,
}

impl ReportReuse {
    /// Begin, for an analysis of `options` whose answer is written in `form`
    /// (any name the caller gives its way of writing a report), kept in
    /// `cache`. `None` when the analysis reads outside the tree, or the tree
    /// cannot be photographed: then nothing is given again or kept.
    pub fn begin(
        options: &AnalyzeOptions,
        cache: &crate::parse_cache::ParseCache,
        form: &str,
    ) -> Option<Self> {
        if !reads_only_the_tree(options) {
            return None;
        }
        let root = options.root.canonicalize().ok()?;
        let photograph = photograph(&root, Walk::of(options))?;
        // One answer kept per tree and per form: the command line's and a
        // library's do not take each other's place.
        let mut name = blake3::Hasher::new();
        name.update(root.as_os_str().as_encoded_bytes());
        name.update(b"\0");
        name.update(form.as_bytes());
        let name = name.finalize().to_hex();
        Some(ReportReuse {
            path: cache.dir().join("answers").join(&name[..32]),
            key: key_of(options, &root, form),
            photograph,
            root,
            walk: Walk::of(options),
            record: crate::witness::Record::open(),
        })
    }

    /// The kept answer, when nothing it was made from has moved.
    pub fn given_again(&self) -> Option<GivenAgain> {
        if !self.filed_here() {
            return None;
        }
        let kept = Kept::read(&self.path)?;
        let holds = kept.key == self.key
            && kept.photograph == self.photograph
            && kept.looks.iter().all(|look| look.again() == look.answer)
            && kept.evidence.holds(&self.root);
        if !holds {
            return None;
        }
        let now = crate::analyzer::now_as_reported();
        Some(GivenAgain {
            bytes: restamped(kept.bytes, &kept.made_at, &kept.stamps, &now)?,
            complete: kept.complete,
        })
    }

    /// Whether the answer kept here was filed under this analysis's key and
    /// photograph: read off its first bytes, so an answer that cannot be
    /// given is never read whole.
    fn filed_here(&self) -> bool {
        let mut head = vec![0u8; MAGIC.len() + 64];
        std::fs::File::open(&self.path)
            .and_then(|mut file| file.read_exact(&mut head))
            .is_ok_and(|()| {
                head[..MAGIC.len()] == *MAGIC
                    && head[MAGIC.len()..MAGIC.len() + 32] == self.key[..]
                    && head[MAGIC.len() + 32..] == self.photograph[..]
            })
    }

    /// The analysis is over: what is needed to keep its answer, taken on
    /// the thread that ran it, which is where its looks were recorded. The
    /// answer itself is kept by [`ToKeep::writer`], on a thread of its own.
    pub fn finish(self, report: &AnalysisReport) -> ToKeep {
        ToKeep {
            looks: self.record.close(),
            evidence: ConfigurationEvidence::of(report),
            made_at: report.extracted_at.clone(),
            complete: report.is_complete(),
            path: self.path,
            key: self.key,
            photograph: self.photograph,
            root: self.root,
            walk: self.walk,
        }
    }
}

/// An analysis's answer, ready to be kept as it is written out.
pub struct ToKeep {
    looks: Vec<Look>,
    evidence: ConfigurationEvidence,
    made_at: String,
    complete: bool,
    path: PathBuf,
    key: [u8; 32],
    photograph: [u8; 32],
    root: PathBuf,
    walk: Walk,
}

impl ToKeep {
    /// A writer the answer is written to as it is written out: what it is
    /// given is kept, on a thread of its own, while the tree is photographed
    /// again beside it. [`KeepingWriter::finish`] waits for both.
    pub fn writer(self) -> KeepingWriter {
        let (sender, chunks) = std::sync::mpsc::sync_channel::<Chunk>(8);
        let worker = std::thread::Builder::new()
            .name("muundo-answer".into())
            .spawn(move || self.keep_from(&chunks))
            .ok();
        KeepingWriter {
            sender: worker.as_ref().map(|_| sender),
            worker,
            buffer: Vec::new(),
        }
    }

    /// Keep what arrives on `chunks` until its end, when the tree is still
    /// the one photographed before the analysis began; nothing otherwise.
    fn keep_from(self, chunks: &std::sync::mpsc::Receiver<Chunk>) {
        let Some(parent) = self.path.parent() else {
            return;
        };
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        let temporary = parent.join(format!(
            ".{}.{:?}.tmp",
            std::process::id(),
            std::thread::current().id()
        ));
        let kept = std::thread::scope(|scope| {
            let again = scope.spawn(|| photograph(&self.root, self.walk));
            let written = self.write_to(&temporary, chunks);
            written.is_some() && again.join().ok().flatten() == Some(self.photograph)
        });
        if !kept || std::fs::rename(&temporary, &self.path).is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
    }

    /// Write the kept answer at `temporary`: the layout, the key and the
    /// photograph, the answer as it arrives, then what the answer is checked
    /// by, the two lengths, and a digest of all of it. `None` when the answer
    /// did not arrive whole, or does not say once each when it was made.
    fn write_to(&self, temporary: &Path, chunks: &std::sync::mpsc::Receiver<Chunk>) -> Option<()> {
        let mut out =
            std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(temporary).ok()?);
        let mut digest = blake3::Hasher::new();
        let mut put_out = |part: &[u8]| -> Option<()> {
            digest.update(part);
            out.write_all(part).ok()
        };
        put_out(MAGIC)?;
        put_out(&self.key)?;
        put_out(&self.photograph)?;
        let mut stamps = Stamps::looking_for(&self.made_at);
        // The answer arrives in pieces, then its end; a sender gone before
        // the end is an answer cut short.
        let mut piece = chunks.recv().ok()?;
        while let Chunk::Bytes(bytes) = piece {
            stamps.read(&bytes);
            put_out(&bytes)?;
            piece = chunks.recv().ok()?;
        }
        let (answer_len, stamps) = stamps.found()?;
        let meta = self.meta(stamps)?;
        put_out(&meta)?;
        put_out(&(meta.len() as u64).to_le_bytes())?;
        put_out(&answer_len.to_le_bytes())?;
        let digest = digest.finalize();
        out.write_all(digest.as_bytes()).ok()?;
        out.flush().ok()
    }

    /// What a kept answer is checked by: the looks, the evidence, when it
    /// was made and where the answer says so, and whether it is complete.
    /// `None` where a look's path is not text, and could not be taken again
    /// as it was.
    fn meta(&self, stamps: [u64; 2]) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        out.extend_from_slice(&(self.looks.len() as u64).to_le_bytes());
        for look in &self.looks {
            out.push(look.kind_number());
            put(&mut out, look.path.to_str()?.as_bytes());
            out.extend_from_slice(&look.answer.to_le_bytes());
        }
        put(&mut out, &crate::pack::to_vec(&self.evidence).ok()?);
        put(&mut out, self.made_at.as_bytes());
        for stamp in stamps {
            out.extend_from_slice(&stamp.to_le_bytes());
        }
        out.push(u8::from(self.complete));
        Some(out)
    }
}

/// What the keeping thread is handed.
enum Chunk {
    /// More of the answer.
    Bytes(Vec<u8>),
    /// The answer is whole.
    End,
}

/// Where the answer is written to be kept, beside where it is written out.
/// Dropped without [`Self::finish`] — the answer was not written whole —
/// nothing is kept.
pub struct KeepingWriter {
    sender: Option<std::sync::mpsc::SyncSender<Chunk>>,
    worker: Option<std::thread::JoinHandle<()>>,
    buffer: Vec<u8>,
}

impl KeepingWriter {
    /// Hand the buffered bytes to the keeping thread.
    fn hand_over(&mut self) {
        if self.buffer.is_empty() {
            return;
        }
        let bytes = std::mem::take(&mut self.buffer);
        if let Some(sender) = &self.sender {
            if sender.send(Chunk::Bytes(bytes)).is_err() {
                self.sender = None;
            }
        }
    }

    /// The answer is whole: keep it, and wait until it is kept.
    pub fn finish(mut self) {
        self.hand_over();
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(Chunk::End);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl std::io::Write for KeepingWriter {
    /// Buffer `bytes`, handing them over a megabyte at a time.
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() >= 1 << 20 {
            self.hand_over();
        }
        Ok(bytes.len())
    }

    /// Nothing waits on a flush: the answer is kept at [`KeepingWriter::finish`].
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Where an answer says when it was made, found as it streams past: the
/// time as the report's `extracted_at` and as its provenance's `analyzed_at`,
/// written compact or pretty.
struct Stamps {
    /// Each spelling looked for, the field it is, and where the time starts
    /// in it.
    spellings: Vec<(Vec<u8>, usize, usize)>,
    /// What each field was found at, by offset into the answer.
    found: [Vec<u64>; 2],
    /// The last bytes read, which a spelling may continue from.
    tail: Vec<u8>,
    /// How many bytes were read.
    read: u64,
}

impl Stamps {
    /// Ready to find where an answer made at `made_at` says so.
    fn looking_for(made_at: &str) -> Self {
        let mut spellings = Vec::new();
        for (field_at, field) in ["extracted_at", "analyzed_at"].into_iter().enumerate() {
            for gap in ["", " "] {
                let written = format!("\"{field}\":{gap}\"{made_at}\"");
                let value_at = written.len() - made_at.len() - 1;
                spellings.push((written.into_bytes(), field_at, value_at));
            }
        }
        Stamps {
            spellings,
            found: [Vec::new(), Vec::new()],
            tail: Vec::new(),
            read: 0,
        }
    }

    /// Read the next `bytes` of the answer.
    fn read(&mut self, bytes: &[u8]) {
        let longest = self
            .spellings
            .iter()
            .map(|(s, _, _)| s.len())
            .max()
            .unwrap_or(1);
        // Across the seam: what was carried, and the start of `bytes`. A
        // spelling counted here begins in what was carried and ends in
        // `bytes`; one wholly in either was counted where it lies.
        let carried = self.tail.len();
        let mut seam = std::mem::take(&mut self.tail);
        seam.extend_from_slice(&bytes[..bytes.len().min(longest - 1)]);
        let seam_at = self.read - carried as u64;
        for (spelling, field, value_at) in &self.spellings {
            let across = memchr::memmem::find_iter(&seam, spelling)
                .filter(|&at| at < carried && at + spelling.len() > carried);
            for at in across {
                self.found[*field].push(seam_at + (at + value_at) as u64);
            }
            for at in memchr::memmem::find_iter(bytes, spelling) {
                self.found[*field].push(self.read + (at + value_at) as u64);
            }
        }
        self.read += bytes.len() as u64;
        // What a spelling may continue from: the last bytes read.
        self.tail = if bytes.len() >= longest - 1 {
            bytes[bytes.len() - (longest - 1)..].to_vec()
        } else {
            seam[seam.len().saturating_sub(longest - 1)..].to_vec()
        };
    }

    /// How long the answer was, and where it says when it was made — once
    /// each, or `None`.
    fn found(self) -> Option<(u64, [u64; 2])> {
        let [extracted, analyzed] = self.found;
        match (&extracted[..], &analyzed[..]) {
            ([one], [two]) => Some((self.read, [*one, *two])),
            _ => None,
        }
    }
}

/// `answer` made `now`: the time it was made, `made_at`, replaced where
/// `stamps` say it stands. `None` where it does not stand there.
fn restamped(mut answer: Vec<u8>, made_at: &str, stamps: &[u64; 2], now: &str) -> Option<Vec<u8>> {
    let mut stamps: Vec<usize> = stamps
        .iter()
        .map(|&s| usize::try_from(s).ok())
        .collect::<Option<_>>()?;
    // From the end, so an earlier offset stays right when the length changes.
    stamps.sort_unstable_by(|a, b| b.cmp(a));
    for at in stamps {
        if answer.get(at..at + made_at.len())? != made_at.as_bytes() {
            return None;
        }
        answer.splice(at..at + made_at.len(), now.bytes());
    }
    Some(answer)
}

/// `part`, its length first.
fn put(out: &mut Vec<u8>, part: &[u8]) {
    out.extend_from_slice(&(part.len() as u64).to_le_bytes());
    out.extend_from_slice(part);
}

/// An answer read back.
struct Kept {
    key: [u8; 32],
    photograph: [u8; 32],
    looks: Vec<Look>,
    evidence: ConfigurationEvidence,
    made_at: String,
    /// Where the answer says when it was made.
    stamps: [u64; 2],
    complete: bool,
    bytes: Vec<u8>,
}

/// Bytes read back in order; `None` past the end.
struct Reader<'b> {
    at: &'b [u8],
}

impl<'b> Reader<'b> {
    /// The next `n` bytes.
    fn take(&mut self, n: usize) -> Option<&'b [u8]> {
        let (head, rest) = self.at.split_at_checked(n)?;
        self.at = rest;
        Some(head)
    }

    /// A number written as eight bytes.
    fn word(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    /// A part written by [`put`].
    fn part(&mut self) -> Option<&'b [u8]> {
        let len = usize::try_from(self.word()?).ok()?;
        self.take(len)
    }
}

impl Kept {
    /// The answer kept at `path`, when it reads back whole and of this
    /// layout: see [`ToKeep::write_to`].
    fn read(path: &Path) -> Option<Self> {
        let mut bytes = std::fs::read(path).ok()?;
        let (content, digest) = bytes.split_at_checked(bytes.len().checked_sub(32)?)?;
        if blake3::hash(content).as_bytes() != digest {
            return None;
        }
        let body = content.strip_prefix(MAGIC)?;
        let (lengths_at, lengths) = body.split_at_checked(body.len().checked_sub(16)?)?;
        let meta_len = usize::try_from(u64::from_le_bytes(lengths[..8].try_into().ok()?)).ok()?;
        let answer_len = usize::try_from(u64::from_le_bytes(lengths[8..].try_into().ok()?)).ok()?;
        if 64 + answer_len + meta_len != lengths_at.len() {
            return None;
        }
        let key: [u8; 32] = lengths_at[..32].try_into().ok()?;
        let photograph: [u8; 32] = lengths_at[32..64].try_into().ok()?;
        let mut at = Reader {
            at: &lengths_at[64 + answer_len..],
        };
        let mut looks = Vec::new();
        for _ in 0..at.word()? {
            let kind = crate::witness::Kind::of(*at.take(1)?.first()?)?;
            let path = PathBuf::from(std::str::from_utf8(at.part()?).ok()?);
            let answer = at.word()?;
            looks.push(Look { kind, path, answer });
        }
        let evidence = crate::pack::from_slice(at.part()?).ok()?;
        let made_at = std::str::from_utf8(at.part()?).ok()?.to_owned();
        let stamps = [at.word()?, at.word()?];
        let complete = *at.take(1)?.first()? == 1;
        if !at.at.is_empty() {
            return None;
        }
        // The answer, kept in place: the bytes before it and after it go.
        let start = MAGIC.len() + 64;
        bytes.truncate(start + answer_len);
        bytes.drain(..start);
        Some(Kept {
            key,
            photograph,
            looks,
            evidence,
            made_at,
            stamps,
            complete,
            bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where `answer` says it was made, read in pieces of `size` bytes.
    fn stamps_read(answer: &[u8], made_at: &str, size: usize) -> Option<(u64, [u64; 2])> {
        let mut stamps = Stamps::looking_for(made_at);
        for piece in answer.chunks(size) {
            stamps.read(piece);
        }
        stamps.found()
    }

    #[test]
    fn the_time_is_found_once_however_the_answer_is_cut_and_replaced_there() {
        let compact = br#"{"extracted_at":"T1","x":"T1","p":{"analyzed_at":"T1"}}"#;
        for size in 1..=compact.len() {
            let (len, stamps) = stamps_read(compact, "T1", size).expect("each once");
            assert_eq!(len, compact.len() as u64);
            let again = restamped(compact.to_vec(), "T1", &stamps, "T22").expect("there");
            assert_eq!(
                again, br#"{"extracted_at":"T22","x":"T1","p":{"analyzed_at":"T22"}}"#,
                "pieces of {size}"
            );
        }
        let pretty = b"{\n  \"extracted_at\": \"T1\",\n  \"analyzed_at\": \"T1\"\n}";
        let (_, stamps) = stamps_read(pretty, "T1", 3).expect("each once");
        let again = restamped(pretty.to_vec(), "T1", &stamps, "T2").expect("there");
        assert_eq!(
            again,
            b"{\n  \"extracted_at\": \"T2\",\n  \"analyzed_at\": \"T2\"\n}"
        );
        let twice = br#"{"extracted_at":"T1","analyzed_at":"T1","analyzed_at":"T1"}"#;
        assert!(stamps_read(twice, "T1", 4).is_none());
        assert!(stamps_read(br#"{"x":1}"#, "T1", 4).is_none());
        assert!(restamped(b"{}".to_vec(), "T1", &[0, 0], "T2").is_none());
    }
}
