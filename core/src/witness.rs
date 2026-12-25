//! What an analysis looked at on the disk beside its source files, written
//! down so that a report is served again only where all of it still looks
//! the same (see `report_store`).
//!
//! The sources are not here: their bytes are the report's `file_hashes`, and
//! every file of the tree is photographed besides. What is here is the rest —
//! a configuration read, a marker file looked for, a path made canonical —
//! each with what it answered. Every look the analysis takes goes through a
//! function of this module, which takes the look and, while a record is open
//! on this thread, writes it down; [`Look::again`] takes the same look later
//! and digests the answer the same way.
//!
//! The record is per thread: every look of this kind is taken on the thread
//! that runs the analysis, the import resolver's included, whose caches are
//! not shared between threads.

use std::cell::RefCell;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};

/// One kind of look at a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Kind {
    /// Whether anything is there, following links.
    Exists,
    /// Whether a file is there, following links.
    IsFile,
    /// Whether a directory is there, following links.
    IsDir,
    /// What the entry itself is, a link not followed.
    Entry,
    /// Where the path leads, every link followed.
    Canonical,
    /// The bytes the file holds.
    Bytes,
}

impl Kind {
    /// The kind as a kept report writes it.
    fn number(self) -> u8 {
        match self {
            Kind::Exists => 0,
            Kind::IsFile => 1,
            Kind::IsDir => 2,
            Kind::Entry => 3,
            Kind::Canonical => 4,
            Kind::Bytes => 5,
        }
    }

    /// The kind written as `number`.
    pub(crate) fn of(number: u8) -> Option<Self> {
        [
            Kind::Exists,
            Kind::IsFile,
            Kind::IsDir,
            Kind::Entry,
            Kind::Canonical,
            Kind::Bytes,
        ]
        .into_iter()
        .find(|k| k.number() == number)
    }
}

/// One look, and the digest of what it answered.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Look {
    pub(crate) kind: Kind,
    pub(crate) path: PathBuf,
    pub(crate) answer: u64,
}

impl Look {
    /// Take the same look now: the digest of what it answers today.
    pub(crate) fn again(&self) -> u64 {
        match self.kind {
            Kind::Exists => digest_bool(self.path.exists()),
            Kind::IsFile => digest_bool(self.path.is_file()),
            Kind::IsDir => digest_bool(self.path.is_dir()),
            Kind::Entry => digest_entry(&self.path.symlink_metadata()),
            Kind::Canonical => digest_canonical(&self.path.canonicalize()),
            Kind::Bytes => digest_bytes(&std::fs::read(&self.path)),
        }
    }

    /// The number its kind is written as.
    pub(crate) fn kind_number(&self) -> u8 {
        self.kind.number()
    }
}

thread_local! {
    static RECORD: RefCell<Option<Vec<Look>>> = const { RefCell::new(None) };
}

/// A record of the looks taken on this thread, from [`Record::open`] until it
/// is closed or dropped.
pub(crate) struct Record(());

impl Record {
    /// Start writing down every look taken on this thread.
    pub(crate) fn open() -> Self {
        RECORD.set(Some(Vec::new()));
        Record(())
    }

    /// Every look written down, each once, in order.
    pub(crate) fn close(self) -> Vec<Look> {
        let mut looks = RECORD.take().unwrap_or_default();
        looks.sort();
        looks.dedup();
        looks
    }
}

impl Drop for Record {
    /// Stop writing down, however the analysis ended.
    fn drop(&mut self) {
        RECORD.set(None);
    }
}

/// Write `look` down, when a record is open.
fn note(kind: Kind, path: &Path, answer: impl FnOnce() -> u64) {
    RECORD.with_borrow_mut(|record| {
        if let Some(record) = record {
            record.push(Look {
                kind,
                path: path.to_path_buf(),
                answer: answer(),
            });
        }
    });
}

/// A digest that is the same in every process.
fn hasher() -> impl Hasher {
    foldhash::quality::FixedState::with_seed(0x0077_6974_6e65_7373).build_hasher()
}

/// The digest of a yes or a no.
fn digest_bool(answer: bool) -> u64 {
    let mut h = hasher();
    h.write_u8(u8::from(answer));
    h.finish()
}

/// What an entry is: a file, a directory or a link, or which error stood in
/// the way.
fn digest_entry(answer: &std::io::Result<std::fs::Metadata>) -> u64 {
    let mut h = hasher();
    match answer {
        Ok(meta) => {
            let kind = meta.file_type();
            h.write_u8(1);
            h.write_u8(
                u8::from(kind.is_file())
                    | u8::from(kind.is_dir()) << 1
                    | u8::from(kind.is_symlink()) << 2,
            );
        }
        Err(e) => {
            h.write_u8(0);
            h.write(format!("{:?}", e.kind()).as_bytes());
        }
    }
    h.finish()
}

/// The digest of where a path leads, or of which error stood in the way.
fn digest_canonical(answer: &std::io::Result<PathBuf>) -> u64 {
    let mut h = hasher();
    match answer {
        Ok(path) => {
            h.write_u8(1);
            h.write(path.as_os_str().as_encoded_bytes());
        }
        Err(e) => {
            h.write_u8(0);
            h.write(format!("{:?}", e.kind()).as_bytes());
        }
    }
    h.finish()
}

/// The digest of a file's bytes, or of which error stood in the way.
fn digest_bytes(answer: &std::io::Result<Vec<u8>>) -> u64 {
    let mut h = hasher();
    match answer {
        Ok(bytes) => {
            h.write_u8(1);
            h.write(blake3::hash(bytes).as_bytes());
        }
        Err(e) => {
            h.write_u8(0);
            h.write(format!("{:?}", e.kind()).as_bytes());
        }
    }
    h.finish()
}

/// [`Path::exists`], written down.
pub(crate) fn exists(path: &Path) -> bool {
    let answer = path.exists();
    note(Kind::Exists, path, || digest_bool(answer));
    answer
}

/// [`Path::is_file`], written down.
pub(crate) fn is_file(path: &Path) -> bool {
    let answer = path.is_file();
    note(Kind::IsFile, path, || digest_bool(answer));
    answer
}

/// [`Path::is_dir`], written down.
pub(crate) fn is_dir(path: &Path) -> bool {
    let answer = path.is_dir();
    note(Kind::IsDir, path, || digest_bool(answer));
    answer
}

/// [`Path::symlink_metadata`], written down.
pub(crate) fn symlink_metadata(path: &Path) -> std::io::Result<std::fs::Metadata> {
    let answer = path.symlink_metadata();
    note(Kind::Entry, path, || digest_entry(&answer));
    answer
}

/// [`Path::canonicalize`], written down.
pub(crate) fn canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    let answer = path.canonicalize();
    note(Kind::Canonical, path, || digest_canonical(&answer));
    answer
}

/// [`std::fs::read_to_string`], written down by the bytes it read.
pub(crate) fn read_to_string(path: &Path) -> std::io::Result<String> {
    let bytes = std::fs::read(path);
    note(Kind::Bytes, path, || digest_bytes(&bytes));
    String::from_utf8(bytes?).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// The bytes of `path` were read by some other door — a bounded, contained
/// open — and came to `bytes`, or could not be read: written down as
/// [`read_to_string`] writes a read.
pub(crate) fn read_by_another_door(path: &Path, bytes: Option<&[u8]>) {
    note(Kind::Bytes, path, || match bytes {
        Some(bytes) => digest_bytes(&Ok(bytes.to_vec())),
        None => digest_bytes(&std::fs::read(path)),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(what: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("muundo-witness-{what}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    #[test]
    fn a_look_taken_again_answers_the_same_until_the_disk_changes() {
        let dir = scratch("again");
        let file = dir.join("pyproject.toml");
        std::fs::write(&file, "[project]\n").expect("write");
        let record = Record::open();
        assert!(is_file(&file));
        assert!(!exists(&dir.join("setup.py")));
        assert_eq!(read_to_string(&file).expect("read"), "[project]\n");
        let _ = canonicalize(&file);
        let _ = symlink_metadata(&dir.join("tsconfig.json"));
        let looks = record.close();
        assert_eq!(looks.len(), 5);
        assert!(looks.iter().all(|look| look.again() == look.answer));

        std::fs::write(&file, "[project]\nname = \"x\"\n").expect("edit");
        std::fs::write(dir.join("setup.py"), "").expect("add");
        std::fs::write(dir.join("tsconfig.json"), "{}").expect("add");
        let changed: Vec<Kind> = looks
            .iter()
            .filter(|look| look.again() != look.answer)
            .map(|look| look.kind)
            .collect();
        assert_eq!(changed.len(), 3, "{changed:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_is_written_down_without_an_open_record() {
        let dir = scratch("closed");
        assert!(is_dir(&dir));
        let record = Record::open();
        let looks = record.close();
        assert!(looks.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
