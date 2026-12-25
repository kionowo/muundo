//! One representation for the identity of a source file.
//!
//! A file's path is not decoration in a report: it is the key of every per-file
//! map the analyzer builds, the leading component of every qualified name
//! (`<file>::<scope>::<name>`), and what a verifier re-hashes to decide whether
//! a report describes the tree in front of it. Two files that end up with the
//! same spelling are therefore not a display glitch — one silently replaces the
//! other in a `BTreeMap`, and the digest, the metrics and the call graph all
//! describe a file that was never analysed.
//!
//! So the conversion from a native path to that spelling lives here, once, and
//! it either succeeds losslessly or refuses. The two ways it can refuse are the
//! two ways the spelling stops being an identity:
//!
//! * bytes that are not UTF-8 — `to_string_lossy` replaces each offending
//!   sequence with U+FFFD, so `a\xffb` and `a\xfeb` become the same string;
//! * the two-colon separator — `qualified_name` joins with `::` and every
//!   reader splits on it, so a file named `a::b.py` is indistinguishable from
//!   the entity `b.py` inside a directory named `a`.
//!
//! Neither is exotic on Unix, where a filename is any byte sequence without
//! `/` or NUL.

use std::path::Path;

/// Why a native path has no report spelling.
///
/// Carried to the caller rather than logged, because the only honest response
/// is to record the file as skipped: a report that quietly omits a file it
/// could not name looks complete and is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathRejection {
    /// The path is not valid UTF-8. Converting it would fuse distinct files.
    NotUtf8,
    /// The path contains `::`, the separator qualified names are built and
    /// split on.
    ContainsQualifiedNameSeparator,
    /// Unix only: the path contains a backslash, which is an ordinary filename
    /// character here and a directory separator on Windows.
    ContainsBackslash,
}

impl PathRejection {
    /// What to record in `SkippedFile::reason`.
    ///
    /// Says what muundo will not do and why, so a reader can rename the file
    /// rather than wonder whether the tool crashed.
    pub fn reason(self) -> &'static str {
        match self {
            PathRejection::NotUtf8 => {
                "path is not valid UTF-8; muundo identifies files by their path \
                 and a lossy conversion would give two distinct files the same identity"
            }
            PathRejection::ContainsQualifiedNameSeparator => {
                "path contains '::', which muundo uses to separate a file from the \
                 entity inside it, so the qualified name would be ambiguous"
            }
            PathRejection::ContainsBackslash => {
                "path contains a backslash, which is a filename character on this \
                 platform and a directory separator on Windows; rewriting it would \
                 give this file the identity of a different one"
            }
        }
    }
}

impl std::fmt::Display for PathRejection {
    /// The fixed sentence of [`PathRejection::reason`].
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason())
    }
}

/// The report spelling of `path`, or why it has none.
///
/// POSIX separators on every platform. Callers open these paths again, and
/// Windows accepts `/`, so nothing downstream loses the ability to read the
/// file — while identifiers and lookups agree with each other, which
/// normalising at any single downstream site would not achieve.
///
/// The `::` check runs on the NORMALISED string, so a Windows path can never
/// acquire the separator through the backslash rewrite.
pub fn to_report_path(path: &Path) -> Result<SourceIdentity, PathRejection> {
    let text = path.to_str().ok_or(PathRejection::NotUtf8)?;
    let normalised = separators_to_posix(text)?;
    if normalised.contains("::") {
        return Err(PathRejection::ContainsQualifiedNameSeparator);
    }
    Ok(SourceIdentity(normalised))
}

/// A path that has been CHECKED to be carryable as a report identity.
///
/// The point is the private field: the only way to obtain one is
/// [`to_report_path`] (or `analyzer::source_identity`, which delegates to it),
/// so nothing downstream can be handed a name that was never validated.
///
/// Without it the parser took `Option<&str>`, and any caller could pass
/// `"a::b.py"` — defeating the refusal the rest of this module exists to
/// enforce, from inside. A type is the only guard that cannot be forgotten at a
/// call site.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceIdentity(String);

impl SourceIdentity {
    /// The identity as the report spells it.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consume it, for a caller that owns the string from here on.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl std::fmt::Display for SourceIdentity {
    /// The identity exactly as the report spells it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Rewrite `\` to `/` where `\` is a separator — and only there.
///
/// **On Windows it is a separator; on Unix it is an ordinary filename
/// character.** Rewriting unconditionally is what the old code did, and it
/// merged two different Unix files: a file literally named `a\b.py` and the
/// file `b.py` inside a directory `a` both came out as `a/b.py`. That is the
/// same collision the UTF-8 refusal exists to prevent, arriving by a different
/// road — one digest, one qualified name, two files.
///
/// A Unix path carrying a backslash is therefore refused rather than rewritten.
/// It could instead be escaped into some reversible spelling, but every reader
/// of a report — and every consumer matching `pkg/x.py::f` — would have to learn
/// to unescape it, to represent a filename almost nobody writes on purpose.
/// Refusing says so out loud and costs one `SkippedFile`.
#[cfg(windows)]
fn separators_to_posix(text: &str) -> Result<String, PathRejection> {
    Ok(text.replace('\\', "/"))
}

/// Unix: a backslash is a filename character, so a path carrying one is
/// refused rather than rewritten — see the Windows twin above.
#[cfg(not(windows))]
fn separators_to_posix(text: &str) -> Result<String, PathRejection> {
    if text.contains('\\') {
        return Err(PathRejection::ContainsBackslash);
    }
    Ok(text.to_string())
}

/// The directory an analysis is anchored at: the root itself, or its parent
/// when the root IS a single file.
///
/// One helper, because three places need the same answer and disagreeing is a
/// defect in each of them. Report relativization already did this inline; entry
/// -point classification did not, and a single-file root therefore relativized
/// to the EMPTY string — so `test_api.py` analysed on its own presented no
/// filename to the classifier at all and seeded reachability as if it were
/// production code.
pub fn analysis_anchor(root: &Path) -> &Path {
    if root.is_file() {
        root.parent().unwrap_or(root)
    } else {
        root
    }
}

/// Strip `root` from the front of an already-normalised report path.
///
/// Both sides are brought into the same alphabet before comparing. Normalising
/// only the value left the comparison between `//?/C:/work/x.rs` and
/// `\\?\C:\work`, which share no component at all — so on Windows nothing was
/// stripped and every report carried the analysing machine's directories.
/// `canonicalize()` returns the verbatim `\\?\` form there; it is not an exotic
/// input, it is the only input.
///
/// The prefix must end at a COMPONENT boundary: a root of `/tmp/a` must not
/// shorten `/tmp/abc/x.py`. A path outside the root is returned normalised but
/// otherwise untouched, rather than mangled into something that looks relative.
pub fn root_relative(value: &str, root: &Path) -> String {
    root_relative_borrowed(value, root).into_owned()
}

/// [`root_relative`], borrowing from `value` where no separator has to be
/// rewritten: a report rewrites every path and every qualified name it
/// carries, and most are already their own answer.
pub(crate) fn root_relative_borrowed<'v>(value: &'v str, root: &Path) -> std::borrow::Cow<'v, str> {
    if cfg!(windows) {
        return std::borrow::Cow::Owned(root_relative_rewritten(value, root));
    }
    let root = root.to_string_lossy();
    let root = root.trim_end_matches('/');
    match value.strip_prefix(root) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            std::borrow::Cow::Borrowed(rest.trim_start_matches('/'))
        }
        _ => std::borrow::Cow::Borrowed(value),
    }
}

/// [`root_relative`] with separators rewritten first, where `\\` is one.
fn root_relative_rewritten(value: &str, root: &Path) -> String {
    // The SAME separator rule as `to_report_path`, or the two disagree about
    // where a component ends. On Unix a backslash stays a filename character
    // here too: rewriting it would let a root of `a` shorten a file named
    // `a\b.py`, which is not beneath it.
    let normalised = posix_for_compare(value);
    let root_normalised = posix_for_compare(&root.to_string_lossy());
    let root_normalised = root_normalised.trim_end_matches('/');
    match normalised.strip_prefix(root_normalised) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            rest.trim_start_matches('/').to_string()
        }
        _ => normalised,
    }
}

/// Infallible counterpart of [`separators_to_posix`], for comparing two paths.
///
/// A value reaching here has already been through `to_report_path`, so on Unix
/// it carries no backslash to rewrite; the root has not, which is why this must
/// leave a Unix backslash alone rather than assume there is none.
fn posix_for_compare(text: &str) -> String {
    if cfg!(windows) {
        text.replace('\\', "/")
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_path_keeps_its_spelling() {
        assert_eq!(
            to_report_path(Path::new("pkg/api.py")).unwrap().as_str(),
            "pkg/api.py"
        );
    }

    /// Windows: a backslash IS the separator, so it is rewritten.
    #[cfg(windows)]
    #[test]
    fn backslashes_become_posix_separators() {
        assert_eq!(
            to_report_path(Path::new(r"pkg\api.py")).unwrap().as_str(),
            "pkg/api.py"
        );
    }

    /// Unix: a backslash is an ordinary filename character, and rewriting it
    /// would hand one file another file's identity.
    #[cfg(unix)]
    #[test]
    fn a_unix_path_carrying_a_backslash_is_refused_rather_than_rewritten() {
        // The premise: the old unconditional rewrite made these two equal.
        let literal = r"a\b.py"; // ONE file whose name contains a backslash
        let nested = "a/b.py"; // b.py inside the directory a
        assert_ne!(literal, nested);
        assert_eq!(literal.replace('\\', "/"), nested, "the collision, stated");

        assert_eq!(
            to_report_path(Path::new(literal)),
            Err(PathRejection::ContainsBackslash),
        );
        assert_eq!(to_report_path(Path::new(nested)).unwrap().as_str(), nested);
    }

    /// The separator is refused, because a qualified name is split on it.
    ///
    /// `a::b.py::f` cannot be told apart from the entity `f` in the file
    /// `a::b.py` or the entity `b.py::f` in the file `a` — and `analyzed_file_of`
    /// splits at the FIRST `::`, so it would attribute the finding to a file
    /// named `a`, which does not exist.
    #[test]
    fn a_path_carrying_the_separator_is_refused() {
        assert_eq!(
            to_report_path(Path::new("a::b.py")),
            Err(PathRejection::ContainsQualifiedNameSeparator)
        );
        // A single colon is fine: it is not the separator.
        assert!(to_report_path(Path::new("a:b.py")).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn two_distinct_non_utf8_paths_are_both_refused_rather_than_fused() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let first = Path::new(OsStr::from_bytes(b"pkg/a\xffb.py"));
        let second = Path::new(OsStr::from_bytes(b"pkg/a\xfeb.py"));

        // The two differ as paths...
        assert_ne!(first, second);
        // ...and a lossy conversion would give them ONE spelling, which is the
        // collision this refusal exists to prevent.
        assert_eq!(first.to_string_lossy(), second.to_string_lossy());

        assert_eq!(to_report_path(first), Err(PathRejection::NotUtf8));
        assert_eq!(to_report_path(second), Err(PathRejection::NotUtf8));
    }

    #[test]
    fn a_root_is_stripped_once_from_the_front() {
        let root = Path::new("/tmp/a/b");
        assert_eq!(root_relative("/tmp/a/b/tmp/a/b/x.py", root), "tmp/a/b/x.py");
        assert_eq!(root_relative("/tmp/a/b/x.py", root), "x.py");
    }

    #[test]
    fn a_path_outside_the_root_is_left_alone() {
        assert_eq!(
            root_relative("/tmp/a/other/x.py", Path::new("/tmp/a/b")),
            "/tmp/a/other/x.py"
        );
    }

    #[test]
    fn a_root_that_is_only_a_text_prefix_strips_nothing() {
        assert_eq!(
            root_relative("/tmp/abc/x.py", Path::new("/tmp/a")),
            "/tmp/abc/x.py"
        );
    }

    /// Windows only, now: `\\?\C:\work` is a root there and one odd-looking
    /// filename component on Unix. The assertion used to run everywhere, which
    /// is precisely the assumption that merged two Unix files.
    #[cfg(windows)]
    #[test]
    fn a_root_spelled_with_backslashes_is_still_stripped() {
        assert_eq!(
            root_relative(r"\\?\C:\work\pkg\api.py", Path::new(r"\\?\C:\work")),
            "pkg/api.py"
        );
    }

    /// And on Unix the same spelling is left alone: a root of `a` must not
    /// shorten a FILE called `a\b.py`, which does not live beneath it.
    #[cfg(unix)]
    #[test]
    fn a_unix_backslash_is_not_a_component_boundary() {
        assert_eq!(root_relative(r"a\b.py", Path::new("a")), r"a\b.py");
    }

    #[test]
    fn the_anchor_of_a_directory_root_is_itself() {
        let dir = std::env::temp_dir();
        assert_eq!(analysis_anchor(&dir), dir.as_path());
    }

    #[test]
    fn the_anchor_of_a_single_file_root_is_its_directory() {
        let dir =
            std::env::temp_dir().join(format!("muundo-anchor-{}-{}", std::process::id(), line!()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("api.py");
        std::fs::write(&file, "x = 1\n").unwrap();

        assert_eq!(analysis_anchor(&file), dir.as_path());
        // Which is the whole point: the file keeps a NAME to classify.
        assert_eq!(
            root_relative(&file.to_string_lossy(), analysis_anchor(&file)),
            "api.py"
        );
        // Anchored at the file itself it would have none.
        assert_eq!(root_relative(&file.to_string_lossy(), &file), "");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_root_itself_becomes_empty() {
        assert_eq!(root_relative("/tmp/a/b", Path::new("/tmp/a/b")), "");
    }
}
