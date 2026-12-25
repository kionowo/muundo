//! Pre-open validation of a path referenced by a verification report.
//!
//! `muundo verify --report` hashes files NAMED BY THE REPORT — an
//! untrusted input. Opening such a path blindly is exploitable long before
//! any bytes are hashed:
//!
//! - a FIFO blocks `open(2)` indefinitely when no writer exists (durable
//!   hang on a path the report chose);
//! - a device (`/dev/zero`, `/dev/tty`, …) blocks or streams forever;
//! - a symlink redirects the hash to a file the operator never intended,
//!   and the mismatch output then DISCLOSES the digest of that file — a
//!   hash oracle over anything readable;
//! - an arbitrary absolute path does the same without needing a symlink.
//!
//! [`check_verification_path`] rejects all four BEFORE any `open(2)`:
//! containment under an operator-chosen root is decided first (so existence
//! is not probed outside the root), then the file must exist and be a
//! regular, non-symlink file. The caller still re-checks the OPENED handle
//! (`O_NOFOLLOW`/`O_NONBLOCK` + `fstat`) — this pre-check shrinks the
//! window, the post-open check closes the race.
//!
//! Lives in the core crate (not the CLI binary) so the fuzz harness can
//! drive it with arbitrary path bytes separately from report
//! deserialization.

use std::path::Path;

/// Why a report-referenced path was refused (or is absent). Stable,
/// human-readable causes — the CLI surfaces them verbatim in its structured
/// `errors` output.
#[derive(Debug, PartialEq, Eq)]
pub enum VerifyPathError {
    /// The file does not exist (containment already established). The one
    /// case a report legitimately describes as "missing".
    Missing,
    /// The path resolves outside the verification root.
    OutsideRoot,
    /// The final path component is a symlink — refused, never followed.
    Symlink,
    /// Exists but is not a regular file (FIFO, device, socket, directory…).
    NotRegular(&'static str),
    /// Metadata could not be read (permissions, I/O error, …).
    Unreadable(String),
}

/// Why a GUARDED OPEN did not return a handle.
///
/// `std::io::Error` cannot carry this on Windows: the guard refuses a
/// final-component reparse point and a handle that landed outside the root by
/// returning `PermissionDenied`, which is the same thing the OS returns for an
/// ACL that simply denies the read. A caller mapping io kinds therefore called
/// every locked file a sandbox violation — and on the HTTP surface that is a
/// 422 and a page for whoever owns the deployment.
///
/// So the guard says WHICH, and the caller decides what it means.
#[derive(Debug)]
pub enum GuardedOpenError {
    /// The final component is a symlink or a reparse point, and this open does
    /// not follow one. A proven containment event.
    SymlinkRefused,
    /// The handle landed outside the containment root. A proven containment
    /// event.
    OutsideRoot,
    /// The handle is not a regular file (a directory, a device, a pipe).
    NotRegular,
    /// The open itself failed — the file is gone, or unreadable, or the
    /// storage is not answering. NOT a containment event.
    Io(std::io::Error),
}

impl GuardedOpenError {
    /// The code a report and a refusal carry for this failure. One place, so
    /// the guard's decision and the word published for it cannot drift.
    pub fn code(&self) -> crate::models::SkipReason {
        use crate::models::SkipReason;
        match self {
            Self::SymlinkRefused => SkipReason::ContainmentOpenRefused,
            Self::OutsideRoot => SkipReason::ContainmentEscape,
            Self::NotRegular => SkipReason::NotARegularFile,
            Self::Io(e) if e.kind() == std::io::ErrorKind::NotFound => SkipReason::UnresolvablePath,
            Self::Io(_) => SkipReason::Unreadable,
        }
    }
}

impl std::fmt::Display for GuardedOpenError {
    /// The refusal in words, for the local log; an I/O failure prints its cause.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SymlinkRefused => {
                write!(f, "refusing to open a symlink or reparse point")
            }
            Self::OutsideRoot => {
                write!(f, "the opened handle resolves outside the containment root")
            }
            Self::NotRegular => write!(f, "not a regular file"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<std::io::Error> for GuardedOpenError {
    /// A plain I/O failure: the open failed, and nothing was refused.
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<GuardedOpenError> for std::io::Error {
    /// For the callers that still take an `io::Error` — the guarded open is one
    /// primitive with two shapes, not two implementations.
    fn from(error: GuardedOpenError) -> Self {
        match error {
            GuardedOpenError::Io(e) => e,
            refusal => {
                std::io::Error::new(std::io::ErrorKind::PermissionDenied, refusal.to_string())
            }
        }
    }
}

impl std::fmt::Display for VerifyPathError {
    /// The cause as the CLI prints it in its structured `errors` output.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VerifyPathError::Missing => write!(f, "file not found"),
            VerifyPathError::OutsideRoot => {
                write!(f, "path resolves outside the verification root")
            }
            VerifyPathError::Symlink => {
                write!(f, "refusing to follow symlink")
            }
            VerifyPathError::NotRegular(kind) => {
                write!(f, "not a regular file ({kind})")
            }
            VerifyPathError::Unreadable(cause) => write!(f, "{cause}"),
        }
    }
}

/// Coarse file-type label for [`VerifyPathError::NotRegular`].
fn file_type_label(ft: &std::fs::FileType) -> &'static str {
    if ft.is_dir() {
        return "directory";
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if ft.is_fifo() {
            return "FIFO";
        }
        if ft.is_char_device() {
            return "character device";
        }
        if ft.is_block_device() {
            return "block device";
        }
        if ft.is_socket() {
            return "socket";
        }
    }
    "special file"
}

/// Validate `path` for verification hashing under `root`.
///
/// Order matters: containment is decided FIRST (from the path's parent
/// directory, resolved through any symlinked intermediates), so this never
/// acts as an existence oracle for files outside the root. Then the final
/// component must exist, must not be a symlink, and must be a regular file.
///
/// Total and panic-free for arbitrary `path` bytes (fuzzed).
pub fn check_verification_path(path: &Path, root: &Path) -> Result<(), VerifyPathError> {
    let canonical_root = root.canonicalize().map_err(|e| {
        VerifyPathError::Unreadable(format!(
            "verification root {} is unusable: {e}",
            root.display()
        ))
    })?;
    check_under_canonical_root(path, &canonical_root)
}

/// [`check_verification_path`] against a root that is ALREADY canonical — the
/// form a [`PinnedRoot`] holds, so the root is resolved once per run and never
/// again per file.
fn check_under_canonical_root(path: &Path, canonical_root: &Path) -> Result<(), VerifyPathError> {
    // A `..` component can never name a contained file, and when it sits above
    // a MISSING intermediate directory the parent can't be canonicalized — the
    // lexical fallback below would then mislabel an escape attempt
    // (`root/absent/../../../etc/passwd`) as a benign `Missing`. Reject `..`
    // up front so an escape is reported as `OutsideRoot`. (`open_beneath`
    // already refuses it at the handle; this fixes the error taxonomy.)
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(VerifyPathError::OutsideRoot);
    }
    check_parent_contained(path, canonical_root)?;
    check_final_component_regular(path)
}

/// Containment of `path`'s parent directory, with symlinked intermediates
/// resolved. Decided before anything is learned about the final component, so
/// the check is never an existence oracle outside the root.
fn check_parent_contained(path: &Path, canonical_root: &Path) -> Result<(), VerifyPathError> {
    // Containment: resolve the PARENT directory (symlinked intermediates
    // included) and require it inside the root. The final component is
    // deliberately NOT resolved — a symlink there is refused below, and the
    // caller's `O_NOFOLLOW` open enforces the same on the live handle.
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(VerifyPathError::NotRegular("filesystem root"));
    };
    let canonical_parent = match parent.canonicalize() {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Parent absent ⇒ the file is absent. Only report that once the
            // path is KNOWN to be in-root lexically-ish; a missing parent
            // cannot be resolved, so fall back to refusing containment when
            // the unresolved parent does not sit under the root.
            return if parent.starts_with(canonical_root) {
                Err(VerifyPathError::Missing)
            } else {
                Err(VerifyPathError::OutsideRoot)
            };
        }
        Err(e) => {
            return Err(VerifyPathError::Unreadable(format!(
                "cannot resolve parent: {e}"
            )))
        }
    };
    if !canonical_parent.starts_with(canonical_root) {
        return Err(VerifyPathError::OutsideRoot);
    }
    Ok(())
}

/// The final component of an already-contained path: it must exist, must not
/// be a symlink, and must be a regular file.
fn check_final_component_regular(path: &Path) -> Result<(), VerifyPathError> {
    // Existence + type of the final component, WITHOUT following symlinks.
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(VerifyPathError::Missing),
        Err(e) => return Err(VerifyPathError::Unreadable(format!("cannot stat: {e}"))),
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Err(VerifyPathError::Symlink);
    }
    if !ft.is_file() {
        return Err(VerifyPathError::NotRegular(file_type_label(&ft)));
    }
    Ok(())
}

/// Whether `path` is `root` itself or lies beneath it, tolerating a difference
/// of path FORM between the two.
///
/// `starts_with` compares components literally, and on Windows the same
/// directory has several spellings: a canonicalised path is VERBATIM
/// (`\\?\C:\Users\runneradmin\...`) while the path a caller holds may carry an
/// 8.3 short name (`C:\Users\RUNNER~1\...`). Comparing those two literally says
/// "outside the root" about a file that is plainly inside it, which silently
/// emptied the Python project-root walk and the Rust crate-root walk: not one
/// ancestor passed the boundary check, so no anchor root was ever recorded and
/// in-root imports stopped resolving.
///
/// The literal check runs first and answers almost every call. Canonicalising
/// both sides is the fallback, and it only ever ACCEPTS more — it compares the
/// real directories the two spellings name.
pub fn is_beneath(root: &Path, path: &Path) -> bool {
    if path.starts_with(root) {
        return true;
    }
    match (root.canonicalize(), path.canonicalize()) {
        (Ok(root), Ok(path)) => path.starts_with(root),
        // A path that cannot be canonicalised (missing, or unreadable) is not
        // proven inside — refusing is the conservative answer for a boundary.
        _ => false,
    }
}

/// The path a HANDLE actually resolves to, asked of the kernel.
///
/// `GetFinalPathNameByHandleW` answers for the HANDLE, not for a name typed
/// again. That is what makes it usable for containment: a name can be made to
/// mean something else between two lookups, and a handle is bound to the file
/// the open landed on.
///
/// It is NOT frozen, though, and believing otherwise is a mistake this file
/// made once. The kernel reconstructs the path by walking the tree AS IT IS
/// WHEN ASKED, so disturbing an ancestor can change the answer — including to
/// one outside the root, which is then refused. Fail-closed, and the test
/// `windows_a_parent_swapped_after_the_open_never_yields_outside_bytes` is what
/// pins the property that actually matters.
///
/// The answer comes back in the `\\?\` form, which is also what
/// `Path::canonicalize` produces on Windows — so the two are comparable without
/// normalising either.
#[cfg(windows)]
fn final_path_of(file: &std::fs::File) -> std::io::Result<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED, VOLUME_NAME_DOS,
    };

    let handle = file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
    let flags = FILE_NAME_NORMALIZED | VOLUME_NAME_DOS;

    // First call with a zero length asks for the size (in WCHARs, NUL included).
    let needed = unsafe { GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, flags) };
    if needed == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut buf = vec![0u16; needed as usize];
    let written = unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), needed, flags) };
    if written == 0 || written >= needed {
        return Err(std::io::Error::last_os_error());
    }
    buf.truncate(written as usize);
    Ok(std::path::PathBuf::from(std::ffi::OsString::from_wide(
        &buf,
    )))
}

/// Open `path` under `root` on Windows, deciding containment from the HANDLE.
///
/// There is no `openat2` here, so this is built from the two things Windows
/// does give, and it is worth being exact about what each buys.
///
/// `FILE_FLAG_OPEN_REPARSE_POINT` is the `O_NOFOLLOW` of Windows: the open
/// returns a handle to the reparse point ITSELF rather than following it, so a
/// final component swapped for a junction or a symlink is caught on the handle
/// and never read through.
///
/// `GetFinalPathNameByHandleW` is what closes the PARENT case, and it is the
/// difference between this and the version it replaces. That one re-resolved
/// the pathname to decide containment, so a parent directory swapped for a
/// junction at the right instant left the handle outside the root while the
/// checks looked at a name inside it — and the read was allowed. Asking the
/// handle removes that second lookup: what is compared is where the open
/// actually landed.
///
/// The guarantee, stated as what a caller can rely on rather than as an
/// absence of races: NO SEQUENCE OF SWAPS YIELDS OUTSIDE BYTES. Either the
/// open is refused, or the handle returned is the in-root file. A disturbed
/// ancestor can turn an accept into a refusal — the reported path is
/// reconstructed from the tree as it stands — and that direction is harmless.
/// The other direction is the one that would matter, and it does not happen.
#[cfg(windows)]
pub(crate) fn open_beneath_windows(
    root: &Path,
    path: &Path,
) -> Result<std::fs::File, GuardedOpenError> {
    open_windows_landing(path, |landed| relative_to_root(root, landed).is_some())
}

/// The body of [`open_beneath_windows`], with the containment question passed
/// in: a root given by name accepts either spelling of itself, and a PINNED
/// root accepts only the canonical one it was pinned as (see [`PinnedRoot`]).
#[cfg(windows)]
fn open_windows_landing(
    path: &Path,
    is_contained: impl Fn(&Path) -> bool,
) -> Result<std::fs::File, GuardedOpenError> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

    // From <winnt.h>. std exposes neither, and naming them here beats two bare
    // hex literals at the call site.
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;

    // Test-only seam: a swap staged HERE, between the open and every check
    // below, is the race this function exists to have no answer to. See
    // `windows_a_parent_swapped_after_the_open_changes_nothing`.
    #[cfg(test)]
    after_open_hook();

    // We asked NOT to follow, so a reparse point here means the final component
    // IS one: the handle is the link, never its target.
    let opened = file.metadata()?;
    if opened.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(GuardedOpenError::SymlinkRefused);
    }

    // Containment decided on the HANDLE, not on the name. The caller's root is
    // already canonical, so both sides are in the same `\\?\` form.
    let landed = final_path_of(&file)?;
    if !is_contained(&landed) {
        return Err(GuardedOpenError::OutsideRoot);
    }

    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(GuardedOpenError::NotRegular);
    }
    Ok(file)
}

// Installed by a test to run between the open and the checks. A doc comment
// cannot attach to a `thread_local!` body, so this is a plain one.
#[cfg(all(windows, test))]
thread_local! {
    static AFTER_OPEN: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(all(windows, test))]
fn after_open_hook() {
    AFTER_OPEN.with(|h| {
        if let Some(f) = h.borrow_mut().as_mut() {
            f();
        }
    });
}

/// Do two `(device, inode)` pairs name the same file?
///
/// One rule, one place: the swap an attacker can actually stage replaces a
/// file with another ON THE SAME DEVICE, so only the inode differs. A check
/// demanding BOTH to differ waves that one through. The rule was written twice
/// — here and in the parser's read path — and only one copy carried the fix.
/// What a DIRECTORY is, as the filesystem identifies it — so a later check can
/// ask whether a path still names the same one.
///
/// Unix uses `(device, inode)`; Windows uses the volume serial number and the
/// file index, read from an OPEN HANDLE, which is the equivalent pair there.
///
/// **Capturing it can fail, and a failure is never a match.** The first version
/// stored an `Option` and answered "yes, still the same" when it had captured
/// nothing — so a root that could not be stat'ed, and a Windows host where
/// nothing was captured at all, passed the check by default. A guard that
/// cannot see is a guard that must refuse, not one that waves through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirectoryIdentity {
    key: (u64, u64),
}

impl DirectoryIdentity {
    /// What `path` names now, or why it could not be read.
    pub fn of(path: &Path) -> std::io::Result<Self> {
        Ok(Self {
            key: directory_key(path)?,
        })
    }

    /// Does `path` still name what this identity was taken from?
    ///
    /// A path that cannot be read now answers NO: it was readable when the
    /// identity was captured, so something changed.
    pub fn still_matches(self, path: &Path) -> bool {
        directory_key(path).is_ok_and(|now| now == self.key)
    }
}

/// Unix: the (device, inode) pair of `path`, following symlinks.
#[cfg(unix)]
fn directory_key(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

/// Windows: the pair is read from an open handle, because that is the only
/// place it exists. `FILE_FLAG_BACKUP_SEMANTICS` is what lets a DIRECTORY be
/// opened at all; without it the open fails with "access denied" and the check
/// would refuse every analysis.
#[cfg(windows)]
fn directory_key(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;

    // `std::os::windows::fs::MetadataExt::{volume_serial_number, file_index}`
    // would say this in two lines, and are unstable (`windows_by_handle`). The
    // Win32 call is what they wrap.
    let handle = dir.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    #[allow(
        unsafe_code,
        reason = "GetFileInformationByHandle fills a caller-owned struct from a \
                  handle this function opened and still owns; the only pointer \
                  it takes is to that local, and the return value is checked."
    )]
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((u64::from(info.dwVolumeSerialNumber), index))
}

/// WHICH STORAGE a path lives on, as one number.
///
/// Unix calls it the device id; Windows calls it the volume serial number, and
/// both answer the same question: is this directory on the same storage as the
/// one above it? The discovery walk asks it at every directory so it can stop
/// at a nested mount instead of walking into storage nobody named — and on
/// Windows it had no way to ask at all, so the walk never stopped and the
/// report never said it had crossed anything. The promise was kept on one
/// platform and quietly not on the other.
///
/// `None` when the path cannot be read: not knowing is not the same as knowing
/// it is elsewhere, and the walk treats it as "carry on" rather than pruning a
/// tree for a transient failure.
pub(crate) fn storage_of(path: &Path) -> Option<u64> {
    directory_key(path).ok().map(|(storage, _)| storage)
}

/// Whether an opened handle and the in-tree path are one file: the same
/// (device, inode) pair.
#[cfg(unix)]
pub(crate) fn is_same_file(opened: (u64, u64), in_tree: (u64, u64)) -> bool {
    opened.0 == in_tree.0 && opened.1 == in_tree.1
}

/// `path` expressed relative to `root`, tolerating a difference of path FORM
/// between the two.
///
/// `strip_prefix` compares components literally, and on Windows a canonicalised
/// path is VERBATIM (`\\?\C:\Users\...`) while the root it was derived from
/// usually is not (`C:\`). Those two prefix components are not equal, so a
/// plain `strip_prefix` reported every canonical path as "outside the
/// containment root" — which is how a tsconfig sitting directly under the root
/// came to be refused, and with it every alias the config declared.
///
/// Unix is unaffected (no path prefixes). The fallback only ever accepts paths
/// that are genuinely beneath the root: the canonical root is a real ancestor,
/// not a lexical coincidence.
fn relative_to_root<'a>(root: &Path, path: &'a Path) -> Option<&'a Path> {
    if let Ok(rel) = path.strip_prefix(root) {
        return Some(rel);
    }
    let canonical_root = root.canonicalize().ok()?;
    path.strip_prefix(&canonical_root).ok()
}

/// Open `path` for reading, PROVING the opened handle lives beneath `root`:
/// no component of the path may be a symlink, the final file must be a
/// regular file, and the open never blocks (a writer-less FIFO returns
/// instead of hanging).
///
/// Preferred mechanism (Linux): `openat2(2)` on a freshly opened `root`
/// directory handle with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS` — the KERNEL
/// enforces containment and symlink refusal for EVERY component atomically
/// with the open, so no pre-open check can be raced by a parent- or
/// final-component swap.
///
/// Fallback (non-Linux Unix, or kernels without `openat2`): open with
/// `O_NOFOLLOW | O_NONBLOCK`, then bind the HANDLE to the canonical in-root
/// file — the path must canonicalize inside `root` AND the (dev, ino) of the
/// opened handle must equal that canonical file's. A swap that redirected the
/// open (even one reverted before the canonicalize) yields an identity
/// mismatch and is rejected. Same pattern as `parser::read_source_bytes`.
/// (Residual: a hard link to an out-of-root file placed inside the root defeats
/// identity binding — creating one requires ownership of the target under
/// `fs.protected_hardlinks`, and the openat2 path is not affected.)
///
/// On non-Unix, best effort: plain open + canonical containment + regular-file
/// check on the handle (symlink creation is privileged on Windows and FIFOs
/// don't exist).
///
/// Regardless of mechanism, the returned handle has been `fstat`-checked to be
/// a REGULAR file.
pub fn open_beneath(root: &Path, path: &Path) -> std::io::Result<std::fs::File> {
    use std::io::{Error as IoError, ErrorKind};

    // The path must be lexically under root, with no `..` components — the
    // beneath-resolution below needs a relative path, and `..` would let a
    // lexical prefix lie.
    let rel = relative_to_root(root, path).ok_or_else(|| {
        IoError::new(
            ErrorKind::PermissionDenied,
            "path is not under the containment root",
        )
    })?;
    if rel
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(IoError::new(
            ErrorKind::PermissionDenied,
            "path contains non-normal components",
        ));
    }

    #[cfg(target_os = "linux")]
    {
        match openat2_beneath(root, rel) {
            Ok(file) => return finish_regular_check(file),
            // Kernel without openat2 (pre-5.6) → fall through to the
            // identity-bound fallback. Any OTHER error is a real refusal.
            // MUTATION NOTE: this guard is only ever EXERCISED on a kernel
            // without openat2 (pre-5.6). On a newer one the call above
            // succeeds and returns before reaching here, so replacing the
            // guard survives every measurement taken on a modern kernel.
            Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
            Err(e) => return Err(e),
        }
    }

    #[cfg(unix)]
    {
        open_beneath_fallback(root, path)
    }
    #[cfg(windows)]
    {
        // This entry point answers `io::Error`; the classification is for the
        // caller that asked for it (see `GuardedOpenError`).
        open_beneath_windows(root, path).map_err(std::io::Error::from)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let file = std::fs::File::open(path)?;
        let canonical = path.canonicalize()?;
        if relative_to_root(root, &canonical).is_none() {
            return Err(IoError::new(
                ErrorKind::PermissionDenied,
                "path resolves outside the containment root at open time",
            ));
        }
        finish_regular_check(file)
    }
}

/// Identity-bound fallback open (see [`open_beneath`]'s doc): `O_NOFOLLOW |
/// O_NONBLOCK` (final-symlink refusal, no FIFO hang), then the handle's
/// (dev, ino) must equal the canonical in-root file's. Strictly WEAKER than
/// the openat2 path on one point only: a symlinked INTERMEDIATE directory
/// that stays inside the root is accepted (the file is genuinely beneath the
/// root — identity binding proves it); openat2 refuses any symlinked
/// component outright.
#[cfg(unix)]
fn open_beneath_fallback(root: &Path, path: &Path) -> std::io::Result<std::fs::File> {
    use std::io::{Error as IoError, ErrorKind};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .read(true)
        // MUTATION NOTE: `|` read as `^` is EQUIVALENT here — these constants
        // occupy disjoint bits, so the two operators compute the same value
        // and no test can tell them apart.
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let opened = file.metadata()?;
    let canonical = path.canonicalize()?;
    if relative_to_root(root, &canonical).is_none() {
        return Err(IoError::new(
            ErrorKind::PermissionDenied,
            "path resolves outside the containment root at open time",
        ));
    }
    let in_tree = std::fs::metadata(&canonical)?;
    if !is_same_file((opened.dev(), opened.ino()), (in_tree.dev(), in_tree.ino())) {
        return Err(IoError::new(
            ErrorKind::PermissionDenied,
            "opened handle does not match the in-root file (possible symlink swap)",
        ));
    }
    finish_regular_check(file)
}

/// The opened handle must be a REGULAR file — authoritative `fstat` on the
/// live handle (FIFOs/devices/directories refused after a non-blocking open).
#[cfg(not(windows))]
fn finish_regular_check(file: std::fs::File) -> std::io::Result<std::fs::File> {
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// `openat2(2)` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS` relative to a
/// just-opened `root` directory handle.
#[cfg(target_os = "linux")]
fn openat2_beneath(root: &Path, rel: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    // The root itself is operator-chosen and canonicalized by callers; opening
    // it O_DIRECTORY pins the tree the resolution is anchored to.
    // MUTATION NOTE: `|` read as `^` is EQUIVALENT (disjoint bits). Read as
    // `&` it yields 0, which loses two DEFENCE-IN-DEPTH flags with no
    // observable effect from inside the process: opening a directory read-only
    // succeeds without `O_DIRECTORY` anyway (and `openat2` below refuses a
    // non-directory dirfd), and a missing `O_CLOEXEC` only shows up in a child
    // process no test here spawns.
    let root_dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(root)?;
    openat2_in(&root_dir, rel)
}

#[allow(
    unsafe_code,
    reason = "openat2(2) has no libc wrapper, and it IS the containment primitive: nothing safe can express `open this path and refuse to leave the root`. The `open_how` struct is stack-owned for the duration of the call, the path a `CString` that outlives it, and the raw descriptor is handed to `File::from_raw_fd` exactly once — so ownership transfers and nothing else can close it."
)]
/// `openat2(2)` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS` relative to an
/// ALREADY OPEN directory handle — the one [`openat2_beneath`] opens, or the
/// one a [`PinnedRoot`] holds. Struct/consts defined locally — the syscall ABI
/// is stable and this avoids depending on libc exposing them.
#[cfg(target_os = "linux")]
fn openat2_in(root_dir: &std::fs::File, rel: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    /// The kernel's `struct open_how`, laid out exactly as `openat2(2)` reads it.
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    const RESOLVE_NO_SYMLINKS: u64 = 0x04;
    const RESOLVE_BENEATH: u64 = 0x08;

    let c_rel = std::ffi::CString::new(rel.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in path"))?;
    // MUTATION NOTE: every `|` here joins disjoint bits, so reading one as `^`
    // computes the same value — equivalent, not untested. Reading the first
    // one as `&` drops `O_NOFOLLOW` (`O_RDONLY` is 0), which changes nothing
    // observable: `RESOLVE_NO_SYMLINKS` on the line below already makes the
    // kernel refuse a symlink anywhere in the resolution.
    let how = OpenHow {
        flags: (libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS,
    };
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root_dir.as_raw_fd(),
            c_rel.as_ptr(),
            &how as *const OpenHow,
            std::mem::size_of::<OpenHow>(),
        )
    };
    // MUTATION NOTE: `<` read as `<=` rejects a VALID descriptor 0, which the
    // kernel only ever hands back when this process has closed its standard
    // input. No test can arrange that without breaking the test harness it
    // runs in, so the mutant survives permanently.
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { std::fs::File::from_raw_fd(fd as i32) })
}

/// A verification root opened ONCE and held for the whole run.
///
/// `verify` used to keep the root as a canonical PATH and hand that string to
/// every per-file open, and every open opened the directory by name again. Swap
/// the root for a symlink to another tree between two files and the next open
/// landed in that tree: the name still looked right, and the mismatch output
/// printed the digest of a file outside the boundary. What is pinned here is
/// the directory itself — a descriptor on Unix — so renaming or replacing the
/// name afterwards changes nothing about which tree is read.
///
/// The canonical path is kept too, spelled as the root was when it was pinned.
/// [`PinnedRoot::check`] compares against it and never resolves the root again,
/// so once the name is swapped, a path through it resolves elsewhere and the
/// advisory check calls it outside the root.
///
/// Windows has no descriptor-relative open. There the file is opened by name
/// and the landing point of the HANDLE must sit under the pinned spelling,
/// which a swapped root cannot satisfy — refused, never read.
#[derive(Debug)]
pub struct PinnedRoot {
    path: std::path::PathBuf,
    #[cfg(unix)]
    dir: std::fs::File,
}

impl PinnedRoot {
    /// Resolve and open `root`, once.
    ///
    /// The canonical name is opened without following a final symlink, and the
    /// directory opened must be the one the name designated a moment before —
    /// so a swap staged between the two steps is refused rather than pinned.
    pub fn pin(root: &Path) -> std::io::Result<Self> {
        let path = root.canonicalize()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let dir = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)?;
            let opened = dir.metadata()?;
            let named = std::fs::metadata(&path)?;
            if !is_same_file((opened.dev(), opened.ino()), (named.dev(), named.ino())) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "the root changed while it was being opened",
                ));
            }
            Ok(Self { path, dir })
        }
        #[cfg(not(unix))]
        {
            Ok(Self { path })
        }
    }

    /// The root, spelled as it was resolved when it was pinned.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// [`check_verification_path`] under this root, which is not resolved
    /// again: the same advisory taxonomy (missing, outside, symlink, special
    /// file) in the same oracle-free order.
    pub fn check(&self, path: &Path) -> Result<(), VerifyPathError> {
        check_under_canonical_root(path, &self.path)
    }

    /// [`open_beneath`] under this root: every component resolved from the
    /// PINNED directory, never from its name; no symlink followed anywhere;
    /// non-blocking; the handle proven a regular file.
    pub fn open(&self, path: &Path) -> std::io::Result<std::fs::File> {
        use std::io::{Error as IoError, ErrorKind};
        let not_under = || {
            IoError::new(
                ErrorKind::PermissionDenied,
                "path is not under the pinned root",
            )
        };
        let rel = match path.strip_prefix(&self.path) {
            Ok(rel) => rel.to_path_buf(),
            // Another spelling of a place under the root (an 8.3 name on
            // Windows, a symlinked prefix on Unix). The PARENT is resolved,
            // never the final component, and what it resolves to must still
            // sit under the pinned spelling — through a swapped root it does
            // not, and the open is refused.
            Err(_) => {
                let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                    return Err(not_under());
                };
                let resolved = parent.canonicalize().map_err(|_| not_under())?.join(name);
                resolved
                    .strip_prefix(&self.path)
                    .map_err(|_| not_under())?
                    .to_path_buf()
            }
        };
        if rel.as_os_str().is_empty()
            || rel
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(IoError::new(
                ErrorKind::PermissionDenied,
                "path must name a file beneath the pinned root",
            ));
        }

        #[cfg(target_os = "linux")]
        {
            match openat2_in(&self.dir, &rel) {
                Ok(file) => return finish_regular_check(file),
                // Pre-5.6 kernel: the descriptor-relative walk below holds the
                // same line one component at a time.
                Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {}
                Err(e) => return Err(e),
            }
        }
        #[cfg(unix)]
        {
            openat_walk(&self.dir, &rel).and_then(finish_regular_check)
        }
        #[cfg(windows)]
        {
            let root = &self.path;
            open_windows_landing(&self.path.join(&rel), |landed| landed.starts_with(root))
                .map_err(IoError::from)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let named = self.path.join(&rel);
            let file = std::fs::File::open(&named)?;
            if !named.canonicalize()?.starts_with(&self.path) {
                return Err(IoError::new(
                    ErrorKind::PermissionDenied,
                    "path resolves outside the pinned root at open time",
                ));
            }
            finish_regular_check(file)
        }
    }
}

#[allow(
    unsafe_code,
    reason = "openat(2) relative to a directory descriptor is the only way to resolve a path from a directory already held rather than from its name. Each path component is a `CString` that outlives its call, and every descriptor returned is handed to `File::from_raw_fd` exactly once, so it is owned and closed by that `File`."
)]
/// Open `rel` beneath `root_dir` one component at a time, each `openat(2)`
/// relative to the directory the previous one returned, every one of them
/// `O_NOFOLLOW`: a symlink anywhere is refused (`ELOOP`/`ENOTDIR`), and no
/// component is ever looked up by a name that starts outside `root_dir`.
/// `rel` holds only normal components — the caller has refused `..`, `.` and
/// absolute parts. The final open is non-blocking, so a FIFO cannot hang it.
///
/// This is the Unix path wherever `openat2` is missing (other Unixes, Linux
/// before 5.6), and it refuses exactly what `RESOLVE_BENEATH |
/// RESOLVE_NO_SYMLINKS` refuses.
#[cfg(unix)]
fn openat_walk(root_dir: &std::fs::File, rel: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    let open_at = |dir: &std::fs::File, name: &std::ffi::OsStr, flags: libc::c_int| {
        let c_name = std::ffi::CString::new(name.as_bytes())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in path"))?;
        let fd = unsafe { libc::openat(dir.as_raw_fd(), c_name.as_ptr(), flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { std::fs::File::from_raw_fd(fd) })
    };

    let names: Vec<&std::ffi::OsStr> = rel.components().map(|c| c.as_os_str()).collect();
    let Some((last, dirs)) = names.split_last() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "empty path",
        ));
    };
    let mut held: Option<std::fs::File> = None;
    for name in dirs {
        let dir = held.as_ref().unwrap_or(root_dir);
        held = Some(open_at(
            dir,
            name,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )?);
    }
    open_at(
        held.as_ref().unwrap_or(root_dir),
        last,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn base(tag: &str) -> std::path::PathBuf {
        // The tag is a label, not an identity: `beneath` was already chosen by
        // two tests. The counter is what makes the directory belong to this call.
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "muundo-vpath-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    /// The swap `verify` has to survive: the root's NAME is repointed at
    /// another tree after the root was pinned. Every open goes through the
    /// pinned directory, so what comes back is the original file — never the
    /// one outside — and the advisory check, which compares with the pinned
    /// spelling, calls the new name outside the root.
    #[cfg(unix)]
    #[test]
    fn a_root_swapped_after_pinning_never_yields_outside_bytes() {
        use std::io::Read;
        let b = base("pinned-swap");
        let root = b.join("root");
        let outside = b.join("outside");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(outside.join("sub")).unwrap();
        fs::write(root.join("sub/a.txt"), "inside").unwrap();
        fs::write(outside.join("sub/a.txt"), "outside").unwrap();

        let pinned = PinnedRoot::pin(&root).unwrap();
        fs::rename(&root, b.join("root.old")).unwrap();
        std::os::unix::fs::symlink(&outside, &root).unwrap();

        let read = |file: std::io::Result<fs::File>| {
            let mut text = String::new();
            file.expect("the pinned tree is still there")
                .read_to_string(&mut text)
                .unwrap();
            text
        };
        let target = pinned.path().join("sub/a.txt");
        assert_eq!(
            read(pinned.open(&target)),
            "inside",
            "the open follows the pinned directory, not the swapped name",
        );
        // The walk a kernel without openat2 takes must hold the same line.
        assert_eq!(
            read(openat_walk(&pinned.dir, Path::new("sub/a.txt")).and_then(finish_regular_check)),
            "inside",
        );
        assert_eq!(
            pinned.check(&target),
            Err(VerifyPathError::OutsideRoot),
            "the root is not resolved again, so the swapped name is outside it",
        );

        let _ = fs::remove_dir_all(&b);
    }

    /// Pinning changes where resolution starts, not what it refuses: a
    /// symlink anywhere, a `..`, the root itself and a path elsewhere are all
    /// still refused — by the openat2 path and by the component walk alike.
    #[cfg(unix)]
    #[test]
    fn a_pinned_root_refuses_what_a_named_root_refuses() {
        let b = base("pinned-refuse");
        let root = b.join("root");
        fs::create_dir_all(root.join("real")).unwrap();
        fs::write(root.join("real/f.txt"), "x").unwrap();
        fs::write(b.join("secret.txt"), "s").unwrap();
        std::os::unix::fs::symlink(root.join("real/f.txt"), root.join("final_link.txt")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("dir_link")).unwrap();

        let pinned = PinnedRoot::pin(&root).unwrap();
        let p = pinned.path().to_path_buf();
        assert!(pinned.open(&p.join("real/f.txt")).is_ok());
        assert!(openat_walk(&pinned.dir, Path::new("real/f.txt")).is_ok());

        for (label, path) in [
            ("a final symlink", p.join("final_link.txt")),
            ("a symlinked directory", p.join("dir_link/f.txt")),
            ("a parent component", p.join("../secret.txt")),
            ("the root itself", p.clone()),
            ("a path outside the root", b.join("secret.txt")),
            ("a directory", p.join("real")),
        ] {
            assert!(
                pinned.open(&path).is_err(),
                "{label} must be refused: {}",
                path.display()
            );
        }
        for (label, rel) in [
            ("a final symlink", "final_link.txt"),
            ("a symlinked directory", "dir_link/f.txt"),
        ] {
            assert!(
                openat_walk(&pinned.dir, Path::new(rel)).is_err(),
                "the component walk refuses {label} too",
            );
        }

        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn is_beneath_accepts_the_same_directory_written_differently() {
        // The boundary answers one question: is this file inside the tree we
        // were pointed at? The literal comparison answers almost every call —
        // and when it does not, canonicalising BOTH sides is what stops a file
        // that is plainly inside from being called outside. Losing that
        // fallback does not fail loudly: whole project-root walks silently
        // record nothing, and in-root imports stop resolving.
        let b = base("beneath");
        let root = b.join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/file.txt"), "x").unwrap();
        let canonical_root = root.canonicalize().unwrap();

        assert!(
            is_beneath(&canonical_root, &canonical_root),
            "a root contains itself"
        );
        assert!(is_beneath(
            &canonical_root,
            &canonical_root.join("sub/file.txt")
        ));

        // Same file, reached through a SYMLINKED directory: the spelling
        // shares not one component with the root, so the literal comparison
        // says "outside". Only canonicalising both sides sees that it names
        // the very same file — and without that, a project reached through a
        // linked path records no anchor root at all and its imports stop
        // resolving, with nothing reported as wrong.
        #[cfg(unix)]
        {
            let link = b.join("linked-root");
            std::os::unix::fs::symlink(&canonical_root, &link).unwrap();
            let through_link = link.join("sub/file.txt");
            assert!(
                !through_link.starts_with(&canonical_root),
                "the spelling really is unlike the root",
            );
            assert!(
                is_beneath(&canonical_root, &through_link),
                "{} names a file inside {}",
                through_link.display(),
                canonical_root.display(),
            );
        }

        // Genuinely outside, and a path that does not exist at all: both
        // refused, because "not proven inside" is the only safe answer at a
        // boundary.
        let outside = b.join("elsewhere");
        fs::create_dir_all(&outside).unwrap();
        assert!(!is_beneath(
            &canonical_root,
            &outside.canonicalize().unwrap()
        ));
        assert!(!is_beneath(
            &canonical_root,
            &b.join("nothing-here/at-all.txt")
        ));

        // A path INSIDE the root that does not exist yet is still inside it.
        // Canonicalising cannot answer for a file that is not there, so the
        // literal comparison is what decides — and callers ask this about
        // paths they are about to create.
        assert!(
            is_beneath(&canonical_root, &canonical_root.join("not-created-yet.txt")),
            "a file that does not exist yet is still inside the tree",
        );

        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn a_path_that_is_absent_is_told_apart_from_one_that_is_outside() {
        // Two refusals that must not be confused. "Missing" means the caller
        // named a file that is not there — an ordinary, reportable fact.
        // "OutsideRoot" means the caller tried to reach beyond the tree, which
        // is a containment breach. Report a breach as a missing file and the
        // one thing worth alarming about is filed as routine.
        let b = base("taxonomy");
        let root = b.join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/real.txt"), "x").unwrap();
        let root = root.canonicalize().unwrap();

        assert!(check_verification_path(&root.join("sub/real.txt"), &root).is_ok());

        assert!(
            matches!(
                check_verification_path(&root.join("sub/absent.txt"), &root),
                Err(VerifyPathError::Missing)
            ),
            "a file that is simply not there",
        );
        assert!(
            matches!(
                check_verification_path(&root.join("no-such-dir/absent.txt"), &root),
                Err(VerifyPathError::Missing)
            ),
            "its parent is not there either, and that is still just missing",
        );

        let outside = b.join("outside.txt");
        fs::write(&outside, "x").unwrap();
        assert!(
            matches!(
                check_verification_path(&outside, &root),
                Err(VerifyPathError::OutsideRoot)
            ),
            "a real file beyond the tree is a containment refusal",
        );

        // A directory is not a file to verify, and a symlink is refused
        // without being followed.
        assert!(matches!(
            check_verification_path(&root.join("sub"), &root),
            Err(VerifyPathError::NotRegular(_))
        ));
        #[cfg(unix)]
        {
            let link = root.join("sub/link.txt");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(
                matches!(
                    check_verification_path(&link, &root),
                    Err(VerifyPathError::Symlink)
                ),
                "a symlink is refused as a symlink, not followed to what it names",
            );
        }

        let _ = fs::remove_dir_all(&b);
    }

    #[cfg(unix)]
    #[test]
    fn open_beneath_refuses_a_symlink_that_leaves_the_tree() {
        // This is the live-handle half of containment: whatever the path check
        // concluded, the OPEN itself must not follow a link out of the tree.
        // It is the check that actually holds when a link is swapped between
        // the two.
        let b = base("openbeneath");
        let root = b.join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("inside.txt"), "contents").unwrap();
        let secret = b.join("secret.txt");
        fs::write(&secret, "not yours").unwrap();
        let root = root.canonicalize().unwrap();

        assert!(
            open_beneath(&root, &root.join("inside.txt")).is_ok(),
            "a real file inside"
        );

        std::os::unix::fs::symlink(&secret, root.join("escape.txt")).unwrap();
        assert!(
            open_beneath(&root, &root.join("escape.txt")).is_err(),
            "a link pointing out of the tree must not open",
        );

        // A directory is not a file, and `..` never names a contained file.
        assert!(
            open_beneath(&root, &root).is_err(),
            "the root is a directory"
        );
        assert!(open_beneath(&root, &root.join("../secret.txt")).is_err());

        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn parent_dir_escape_over_missing_intermediate_is_outside_root_not_missing() {
        let b = base("dotdot");
        fs::create_dir_all(b.join("root")).unwrap();
        let root = b.join("root").canonicalize().unwrap();
        // `absent` does not exist, so the parent can't be canonicalized; the
        // `..` chain escapes the root. Must be OutsideRoot, not Missing.
        let escape = root
            .join("absent")
            .join("..")
            .join("..")
            .join("etc")
            .join("passwd");
        assert_eq!(
            check_verification_path(&escape, &root),
            Err(VerifyPathError::OutsideRoot),
        );
        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn regular_in_root_file_is_accepted() {
        let b = base("ok");
        fs::write(b.join("f.txt"), "x").unwrap();
        assert_eq!(check_verification_path(&b.join("f.txt"), &b), Ok(()));
        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn missing_in_root_file_is_missing_not_error() {
        let b = base("miss");
        assert_eq!(
            check_verification_path(&b.join("absent.txt"), &b),
            Err(VerifyPathError::Missing),
        );
        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn out_of_root_path_is_refused_before_any_existence_probe() {
        let b = base("oob");
        fs::create_dir_all(b.join("root")).unwrap();
        fs::write(b.join("secret.txt"), "s").unwrap();
        // Existing AND non-existing out-of-root paths yield the SAME error —
        // no existence oracle.
        assert_eq!(
            check_verification_path(&b.join("secret.txt"), &b.join("root")),
            Err(VerifyPathError::OutsideRoot),
        );
        assert_eq!(
            check_verification_path(&b.join("nope.txt"), &b.join("root")),
            Err(VerifyPathError::OutsideRoot),
        );
        let _ = fs::remove_dir_all(&b);
    }

    #[allow(
        unsafe_code,
        reason = "mkfifo(3) has no safe wrapper and is the only way to create the node this test refuses. The path is a `CString` that outlives the call, and the return code is checked."
    )]
    #[cfg(unix)]
    #[test]
    fn symlink_fifo_and_device_are_refused() {
        let b = base("special");
        fs::write(b.join("target.txt"), "t").unwrap();
        std::os::unix::fs::symlink(b.join("target.txt"), b.join("link.txt")).unwrap();
        assert_eq!(
            check_verification_path(&b.join("link.txt"), &b),
            Err(VerifyPathError::Symlink),
        );
        // A symlinked INTERMEDIATE that escapes the root is out-of-root.
        std::os::unix::fs::symlink("/etc", b.join("etcdir")).unwrap();
        assert_eq!(
            check_verification_path(&b.join("etcdir").join("hostname"), &b),
            Err(VerifyPathError::OutsideRoot),
        );
        // FIFO.
        let fifo = b.join("pipe");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc_mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(
            check_verification_path(&fifo, &b),
            Err(VerifyPathError::NotRegular("FIFO")),
        );
        // Character device (in-root check needs root="/" to reach /dev).
        assert_eq!(
            check_verification_path(Path::new("/dev/zero"), Path::new("/")),
            Err(VerifyPathError::NotRegular("character device")),
        );
        // Directory.
        assert_eq!(
            check_verification_path(&b, &std::env::temp_dir()),
            Err(VerifyPathError::NotRegular("directory")),
        );
        let _ = fs::remove_dir_all(&b);
    }

    #[cfg(unix)]
    extern "C" {
        #[link_name = "mkfifo"]
        fn libc_mkfifo(path: *const std::ffi::c_char, mode: u32) -> i32;
    }

    #[allow(
        unsafe_code,
        reason = "mkfifo(3) has no safe wrapper and is the only way to create the node this test refuses. The path is a `CString` that outlives the call, and the return code is checked."
    )]
    /// `open_beneath` is the RACE-CLOSING primitive: these tests drive it
    /// DIRECTLY with attack states already in place — modelling a swap that
    /// happened after any advisory pre-open validation — so no timing is
    /// involved and the refusals are deterministic.
    #[cfg(unix)]
    #[test]
    fn open_beneath_refuses_symlinks_fifos_and_escapes() {
        let b = base("beneath");
        fs::create_dir_all(b.join("root").join("sub")).unwrap();
        fs::write(b.join("root").join("ok.txt"), "fine").unwrap();
        fs::write(b.join("root").join("sub").join("deep.txt"), "fine").unwrap();
        fs::write(b.join("secret.txt"), "secret").unwrap();
        let root = b.join("root").canonicalize().unwrap();

        // A regular in-root file opens (top-level and nested).
        assert!(open_beneath(&root, &root.join("ok.txt")).is_ok());
        assert!(open_beneath(&root, &root.join("sub").join("deep.txt")).is_ok());

        // FINAL-component symlink (even to an IN-ROOT file) is refused — this
        // is the post-validation final-swap state.
        std::os::unix::fs::symlink(root.join("ok.txt"), root.join("final_link.txt")).unwrap();
        assert!(
            open_beneath(&root, &root.join("final_link.txt")).is_err(),
            "final-component symlink must be refused",
        );

        // PARENT-component symlink escaping the root — the post-validation
        // parent-swap state. The lexical path is under root; only
        // beneath/identity binding can catch it.
        std::os::unix::fs::symlink(&b, root.join("pdir")).unwrap();
        assert!(
            open_beneath(&root, &root.join("pdir").join("secret.txt")).is_err(),
            "parent-component symlink escape must be refused",
        );
        // Parent symlink to an IN-ROOT directory: refused on the openat2 path
        // (component-wise no-symlink resolution). The identity-bound fallback
        // legitimately accepts it — the file provably lives beneath the root.
        if cfg!(target_os = "linux") {
            std::os::unix::fs::symlink(root.join("sub"), root.join("pdir2")).unwrap();
            assert!(
                open_beneath(&root, &root.join("pdir2").join("deep.txt")).is_err(),
                "any symlinked component must be refused by openat2 resolution",
            );
        }

        // FIFO: must return an error PROMPTLY, not block on open.
        let fifo = root.join("pipe.json");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc_mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let root2 = root.clone();
        std::thread::spawn(move || {
            let _ = tx.send(open_beneath(&root2, &root2.join("pipe.json")).is_err());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(refused) => assert!(refused, "a FIFO must be refused, not opened"),
            Err(_) => panic!("open_beneath HUNG on a FIFO — blocking-open regression"),
        }

        // Lexical escapes: outside path and `..` component.
        assert!(open_beneath(&root, &b.join("secret.txt")).is_err());
        assert!(open_beneath(&root, &root.join("..").join("secret.txt")).is_err());
        let _ = fs::remove_dir_all(&b);
    }

    #[allow(
        unsafe_code,
        reason = "mkfifo(3) has no safe wrapper and is the only way to create the node this test refuses. The path is a `CString` that outlives the call, and the return code is checked."
    )]
    /// The ENOSYS fallback is normally shadowed by openat2 — drive it
    /// DIRECTLY so its refusals are covered on every kernel.
    #[cfg(unix)]
    #[test]
    fn open_beneath_fallback_binds_the_handle_to_the_in_root_file() {
        let b = base("fallback");
        fs::create_dir_all(b.join("root")).unwrap();
        fs::write(b.join("root").join("ok.txt"), "fine").unwrap();
        fs::write(b.join("secret.txt"), "secret").unwrap();
        let root = b.join("root").canonicalize().unwrap();

        assert!(open_beneath_fallback(&root, &root.join("ok.txt")).is_ok());
        // Final symlink → O_NOFOLLOW refuses at the kernel level.
        std::os::unix::fs::symlink(root.join("ok.txt"), root.join("link.txt")).unwrap();
        assert!(open_beneath_fallback(&root, &root.join("link.txt")).is_err());
        // Parent symlink ESCAPING the root → canonical containment refuses.
        std::os::unix::fs::symlink(&b, root.join("out")).unwrap();
        assert!(open_beneath_fallback(&root, &root.join("out").join("secret.txt")).is_err(),);
        // FIFO → O_NONBLOCK opens without hanging, fstat type check refuses.
        let fifo = root.join("pipe.json");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc_mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert!(open_beneath_fallback(&root, &fifo).is_err());
        let _ = fs::remove_dir_all(&b);
    }
    /// A root given in a form that is EQUIVALENT to, but not textually a prefix
    /// of, the canonical path must still be accepted.
    ///
    /// This is the Windows verbatim-prefix defect (`\\?\C:\...` vs `C:\`)
    /// reproduced on Unix with a symlinked root, where it is testable. Before
    /// the fix, `open_beneath` refused the file as "not under the containment
    /// root" and the caller silently dropped the config it was reading.
    #[cfg(unix)]
    #[test]
    fn a_root_in_non_canonical_form_still_contains_its_own_files() {
        let b = base("nonanon-root");
        let real = b.join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("tsconfig.json"), b"{}").unwrap();

        let link = b.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        // Root named through the symlink, file named canonically: the two
        // spellings disagree textually while denoting the same directory.
        let file = real.canonicalize().unwrap().join("tsconfig.json");
        assert!(
            file.strip_prefix(&link).is_err(),
            "test would be vacuous otherwise"
        );
        open_beneath(&link, &file).expect("a file under the root is readable");
    }

    /// The tolerance must not turn into "any root that shares a canonical
    /// ancestor": a path genuinely outside the root is still refused.
    #[test]
    fn a_path_outside_the_root_is_still_refused() {
        let b = base("outside-root");
        let inside = b.join("inside");
        let outside = b.join("outside");
        std::fs::create_dir(&inside).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("f.txt"), b"x").unwrap();
        let err = open_beneath(&inside, &outside.join("f.txt")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    }

    /// A refusal a caller can act on has to say WHICH refusal it is. These
    /// sentences are what a user reads when `verify` declines a file, and a
    /// blank Display turns four different situations — outside the root, a
    /// symlink, absent, unreadable — into the same silence.
    #[test]
    fn every_refusal_says_which_refusal_it_is() {
        let rendered = |e: VerifyPathError| e.to_string();
        let missing = rendered(VerifyPathError::Missing);
        let outside = rendered(VerifyPathError::OutsideRoot);
        let symlink = rendered(VerifyPathError::Symlink);
        let not_regular = rendered(VerifyPathError::NotRegular("FIFO"));
        let unreadable = rendered(VerifyPathError::Unreadable("permission denied".into()));

        for (name, text) in [
            ("Missing", &missing),
            ("OutsideRoot", &outside),
            ("Symlink", &symlink),
            ("NotRegular", &not_regular),
            ("Unreadable", &unreadable),
        ] {
            assert!(!text.trim().is_empty(), "{name} renders to nothing");
        }
        assert!(missing.contains("not found"), "{missing}");
        assert!(outside.contains("outside"), "{outside}");
        assert!(symlink.contains("symlink"), "{symlink}");

        // And they are told APART — one shared sentence is as useless as none.
        let all = [&missing, &outside, &symlink, &not_regular, &unreadable];
        for (i, a) in all.iter().enumerate() {
            for b in all.iter().skip(i + 1) {
                assert_ne!(a, b, "two refusals render the same sentence");
            }
        }
    }

    /// "Absent" and "I could not look" are different answers, and the caller
    /// acts on them differently: a missing file is a stale report, an
    /// unreadable one is a permissions problem on the machine. Reading every
    /// error as "absent" reports a directory nobody may enter as a file that
    /// is not there.
    #[cfg(unix)]
    #[test]
    fn a_path_we_may_not_look_at_is_unreadable_not_missing() {
        use std::os::unix::fs::PermissionsExt;
        let b = base("unreadable");
        let root = b.join("root");
        fs::create_dir_all(root.join("closed")).unwrap();
        fs::write(root.join("closed").join("file.txt"), "x").unwrap();
        fs::create_dir_all(root.join("closed").join("deeper")).unwrap();
        let root = root.canonicalize().unwrap();

        // Shut the directory: entering it now fails with EACCES, not ENOENT.
        fs::set_permissions(root.join("closed"), fs::Permissions::from_mode(0o000)).unwrap();

        // The FINAL component cannot be stat-ed.
        let err = check_verification_path(&root.join("closed").join("file.txt"), &root)
            .expect_err("an unreadable path is refused");
        assert!(
            matches!(err, VerifyPathError::Unreadable(_)),
            "a file we may not stat is Unreadable, not {err:?}",
        );

        // The PARENT cannot be resolved.
        let err =
            check_verification_path(&root.join("closed").join("deeper").join("file.txt"), &root)
                .expect_err("an unreadable parent is refused");
        assert!(
            matches!(err, VerifyPathError::Unreadable(_)),
            "a parent we may not resolve is Unreadable, not {err:?}",
        );

        // Re-open it so the cleanup can run.
        fs::set_permissions(root.join("closed"), fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_dir_all(&b);
    }

    /// Windows containment, on a real Windows runner. `mklink /J` needs no
    /// elevation, which is what makes a junction the shape worth testing:
    /// anyone who can write inside the tree can create one.
    ///
    /// Three cases, and the third is the one that says the rule is not
    /// vacuous — an ordinary in-root file must still open.
    #[cfg(windows)]
    #[test]
    fn windows_refuses_reparse_points_and_escapes() {
        use std::process::Command;

        let b = base("win-reparse");
        let root = b.join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub").join("ok.txt"), "inside").unwrap();
        fs::create_dir_all(b.join("outside")).unwrap();
        fs::write(b.join("outside").join("secret.txt"), "outside").unwrap();
        let root = root.canonicalize().unwrap();

        // Non-vacuity FIRST: if this fails, every refusal below proves nothing.
        assert!(
            open_beneath(&root, &root.join("sub").join("ok.txt")).is_ok(),
            "an ordinary in-root file must open",
        );

        // FINAL component is a junction to a directory outside the root. The
        // open asks not to follow, so the handle is the reparse point itself.
        let link = root.join("linked");
        let st = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(b.join("outside"))
            .status()
            .expect("mklink runs");
        assert!(st.success(), "mklink /J must succeed without elevation");
        assert!(
            open_beneath(&root, &link.join("secret.txt")).is_err(),
            "a path through a junction leaving the root must be refused",
        );
        assert!(
            open_beneath(&root, &link).is_err(),
            "the junction itself must be refused, not followed",
        );

        // PARENT component is a junction: the open follows it, and the
        // containment check on the resolved path is what refuses.
        let parent_link = root.join("sub2");
        let st = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&parent_link)
            .arg(b.join("outside"))
            .status()
            .expect("mklink runs");
        assert!(st.success());
        assert!(
            open_beneath(&root, &parent_link.join("secret.txt")).is_err(),
            "a parent junction that escapes the root must be refused",
        );

        let _ = fs::remove_dir_all(&b);
    }

    /// The DANGEROUS ordering, staged deliberately: the parent is a junction
    /// out of the root WHEN WE OPEN, and a genuine in-root directory by the
    /// time the checks look.
    ///
    /// That order is the whole attack. The handle lands on the attacker's file;
    /// the checks then see a name that is honest. Any containment that decides
    /// by re-reading the NAME says yes here and hands back outside bytes — the
    /// version this replaced did exactly that.
    ///
    /// A first attempt at this test staged the harmless order instead — inside
    /// at open, junction at check — which no implementation can fail. It passed
    /// against code that had the bug.
    ///
    /// Every filesystem step is asserted. A `mklink` that silently did nothing,
    /// or a `remove_dir` that failed because the directory was busy, would
    /// leave the transition unstaged and the test green for no reason.
    #[cfg(windows)]
    #[test]
    fn windows_outside_at_open_then_inside_at_check_never_yields_outside_bytes() {
        use std::io::Read;
        use std::process::Command;

        let b = base("win-swap");
        let root = b.join("root");
        fs::create_dir_all(&root).expect("create root");
        fs::create_dir_all(b.join("outside")).expect("create outside");
        fs::write(b.join("outside").join("f.txt"), "OUTSIDE").expect("write outside file");
        let root = root.canonicalize().expect("canonicalize root");
        let sub = root.join("sub");
        let outside = b.join("outside");

        // The requested parent STARTS as a junction leaving the root.
        let st = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&sub)
            .arg(&outside)
            .status()
            .expect("mklink runs");
        assert!(st.success(), "mklink /J must succeed without elevation");
        assert!(
            fs::symlink_metadata(&sub)
                .expect("the junction exists")
                .file_type()
                .is_symlink(),
            "the staged parent must really be a reparse point",
        );

        // After the open, it becomes a real in-root directory holding a real
        // in-root file — so every name the checks read is honest.
        let staged = std::cell::Cell::new(false);
        let s2 = sub.clone();
        AFTER_OPEN.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                if staged.replace(true) {
                    return; // once: the transition, not a loop
                }
                fs::remove_dir(&s2).expect("the junction is removed (not its target)");
                fs::create_dir(&s2).expect("a genuine in-root directory replaces it");
                fs::write(s2.join("f.txt"), "INSIDE").expect("holding a genuine in-root file");
            }));
        });
        let verdict = open_beneath(&root, &sub.join("f.txt"));
        AFTER_OPEN.with(|h| *h.borrow_mut() = None);

        // The transition must actually have happened, or this proves nothing.
        assert_eq!(
            fs::read_to_string(sub.join("f.txt")).expect("the in-root file is there now"),
            "INSIDE",
            "the after-open transition did not run: the test would pass vacuously",
        );

        match verdict {
            Err(_) => {} // refused: the required outcome
            Ok(mut f) => {
                let mut got = String::new();
                f.read_to_string(&mut got)
                    .expect("read the returned handle");
                panic!(
                    "a handle that landed OUTSIDE the root was accepted because the names \
                     were honest by the time we checked; it reads {got:?}",
                );
            }
        }

        let _ = fs::remove_dir_all(&b);
    }

    /// Non-vacuity, kept separate: undisturbed, an ordinary in-root file opens
    /// and reads as itself. Without this, a primitive that refused everything
    /// would satisfy every refusal above.
    #[cfg(windows)]
    #[test]
    fn windows_an_ordinary_in_root_file_opens_and_reads_as_itself() {
        use std::io::Read;

        let b = base("win-plain");
        let root = b.join("root");
        fs::create_dir_all(root.join("sub")).expect("create tree");
        fs::write(root.join("sub").join("f.txt"), "INSIDE").expect("write file");
        let root = root.canonicalize().expect("canonicalize root");

        let mut got = String::new();
        open_beneath(&root, &root.join("sub").join("f.txt"))
            .expect("an undisturbed in-root file opens")
            .read_to_string(&mut got)
            .expect("and reads");
        assert_eq!(got, "INSIDE");

        let _ = fs::remove_dir_all(&b);
    }

    /// The static attack, with no timing at all: the parent IS a junction out
    /// of the root before we ever open, and stays one.
    #[cfg(windows)]
    #[test]
    fn windows_a_standing_parent_junction_is_refused() {
        use std::process::Command;

        let b = base("win-static");
        let root = b.join("root");
        fs::create_dir_all(&root).expect("create root");
        fs::create_dir_all(b.join("outside")).expect("create outside");
        fs::write(b.join("outside").join("f.txt"), "OUTSIDE").expect("write outside file");
        let root = root.canonicalize().expect("canonicalize root");
        let sub = root.join("sub");

        let st = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&sub)
            .arg(b.join("outside"))
            .status()
            .expect("mklink runs");
        assert!(st.success(), "mklink /J must succeed without elevation");
        assert!(
            open_beneath(&root, &sub.join("f.txt")).is_err(),
            "a parent junction leaving the root must be refused",
        );

        let _ = fs::remove_dir_all(&b);
    }

    /// Diagnostic, not a guarantee: prints what the kernel reports for a handle
    /// opened THROUGH a junction and then having that junction replaced by a
    /// genuine directory — the dangerous ordering, shown rather than asserted.
    /// Kept because an earlier version of this file encoded a wrong belief
    /// about what `GetFinalPathNameByHandleW` does, and the next person to
    /// doubt it should be able to look.
    #[cfg(windows)]
    #[test]
    fn windows_final_path_under_the_dangerous_ordering() {
        use std::process::Command;

        let b = base("win-finalpath");
        let root = b.join("root");
        fs::create_dir_all(&root).expect("create root");
        fs::create_dir_all(b.join("outside")).expect("create outside");
        fs::write(b.join("outside").join("f.txt"), "OUTSIDE").expect("write outside file");
        let root = root.canonicalize().expect("canonicalize root");
        let sub = root.join("sub");

        let st = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&sub)
            .arg(b.join("outside"))
            .status()
            .expect("mklink runs");
        assert!(st.success());

        let file = std::fs::File::open(sub.join("f.txt")).expect("open through the junction");
        let at_open = final_path_of(&file);
        eprintln!("  handle opened THROUGH a junction -> {at_open:?}");

        fs::remove_dir(&sub).expect("remove the junction");
        fs::create_dir(&sub).expect("replace it with a real directory");
        fs::write(sub.join("f.txt"), "INSIDE").expect("holding a real file");
        let after = final_path_of(&file);
        eprintln!("  after the names became honest    -> {after:?}");
        eprintln!("  containment root                 -> {root:?}");

        let _ = fs::remove_dir_all(&b);
    }
}
