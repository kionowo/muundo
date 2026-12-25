//! `fn into_resettable(self) -> Resettable<T>;` inside a `trait` is a
//! declaration, and muundo read only the impls.
//!
//! A trait method has no body in the trait, so nothing was extracted — and a
//! call written `val.into_resettable().into_option()` could not follow the
//! chain, because its first link named something muundo had never heard of.
//!
//! The receiver's type is written too, in both spellings Rust has: `impl
//! Trait` and `<T: Trait>`. The second writes it twice — `val` is a `T`, a `T`
//! is an `IntoResettable` — and only the second names a declaration.
//!
//! Measured against rustc's own debug info on clap: 1 356 calls placed becomes
//! 1 568, and nine member probes that had been failing hold again.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway directory that belongs to exactly this call.
fn scratch() -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-rust-trait-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[test]
fn a_chain_through_a_trait_method_is_followed_in_both_spellings() {
    let dir = scratch();
    std::fs::write(
        dir.join("a.rs"),
        "pub enum Resettable<T> { Value(T), Reset }\n\
         pub trait IntoResettable<T> { fn into_resettable(self) -> Resettable<T>; }\n\
         impl<T> Resettable<T> {\n\
         \x20   pub fn into_option(self) -> Option<T> { None }\n\
         }\n\
         pub fn bounded<T: IntoResettable<u8>>(val: T) -> Option<u8> {\n\
         \x20   val.into_resettable().into_option()\n\
         }\n\
         pub fn written(val: impl IntoResettable<u8>) -> Option<u8> {\n\
         \x20   val.into_resettable().into_option()\n\
         }\n",
    )
    .expect("write");

    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let at = |line: u32| -> Vec<String> {
        report
            .call_edges
            .iter()
            .filter(|e| e.line_number == line)
            .map(|e| e.callee.clone())
            .collect()
    };
    for (line, spelling) in [(7, "<T: Trait>"), (10, "impl Trait")] {
        let found = at(line);
        assert!(
            found.contains(&"a.rs::IntoResettable::into_resettable".to_string()),
            "{spelling}: the trait declares the first link: {found:?}",
        );
        assert!(
            found.contains(&"a.rs::Resettable::into_option".to_string()),
            "{spelling}: what it returns places the second: {found:?}",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
