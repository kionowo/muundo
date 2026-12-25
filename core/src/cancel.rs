//! Cooperative cancellation for long-running analysis.
//!
//! The analysis pipeline (`analyzer::analyze_with_cancel`) is CPU-bound and
//! cannot be forcibly stopped from the outside once it has started — tokio's
//! `spawn_blocking` tasks in particular run to completion on their blocking
//! thread. To let request-scoped work (e.g. the HTTP server's `/analyze`
//! handler) release backend capacity after a client/timeout cancellation,
//! the analyzer polls a shared [`CancellationToken`] at safe boundaries
//! (file collection, parse-loop batches, metric passes) and returns
//! [`Error::Cancelled`](crate::Error::Cancelled) as soon as the token is
//! tripped.
//!
//! The token is a plain shared atomic flag: cheap to clone, thread-safe,
//! and set-once. Callers that don't need cancellation can either build
//! `CancellationToken::new()` and drop it, or call the non-cancellable
//! wrapper `analyzer::analyze`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Cooperative cancellation handle.
///
/// Clones share the same underlying flag. Once [`cancel`](Self::cancel) is
/// called, every clone observes the cancelled state; the flag never resets.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    flag: Arc<AtomicBool>,
}

impl CancellationToken {
    /// Build a fresh, not-yet-cancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Trip the cancellation flag. Idempotent; additional calls are no-ops.
    ///
    /// Also wakes anyone parked on a budget-capacity wait: those sleepers are
    /// blocked on memory that a cancelled request will never need, so leaving
    /// them to time out would add avoidable latency to teardown. The waits keep
    /// their bounded timeout regardless, so a missed notification only costs a
    /// few milliseconds rather than correctness.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        crate::parser::wake_capacity_waiters();
    }

    /// True if this token (or any of its clones) has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    /// Convert the token state into a `Result`. Returns `Err(Error::Cancelled)`
    /// when the flag is set so callers can bubble up via `?` at check points.
    pub(crate) fn check(&self) -> crate::error::Result<()> {
        if self.is_cancelled() {
            Err(crate::error::Error::Cancelled)
        } else {
            Ok(())
        }
    }
}

// --- Current-thread cancellation scope -------------------------------------
//
// The per-language extractors (and the shared `walk_tree*` tree walkers they
// call) run entirely inside `parse_file_contained` on a single thread, but
// their signatures do NOT carry a `CancellationToken` — threading one through
// every extractor and helper would be invasive and churny. Instead
// `parse_file_contained` installs the active token as a THREAD-LOCAL for the
// duration of the extraction, and the deep tree walkers poll it cheaply. The
// scope is set-and-restore (RAII), so nested installs and re-entrancy are safe
// and a token never leaks past the file it belongs to.

thread_local! {
    static CURRENT: std::cell::RefCell<Option<CancellationToken>> =
        const { std::cell::RefCell::new(None) };
}

/// RAII guard installing `token` as the current thread's cancellation token for
/// its lifetime, restoring whatever was installed before on drop. Built by
/// [`CancelScope::install`]. Lets [`crate::parser::walk_tree`] & friends poll
/// cancellation via [`current_is_cancelled`] without a token parameter.
pub(crate) struct CancelScope {
    prev: Option<CancellationToken>,
}

impl CancelScope {
    /// Install `token` (a cheap `Arc` clone) as the current-thread token. Pass
    /// `None` to install "no cancellation" (still a real scope, so it restores
    /// any outer token on drop).
    pub(crate) fn install(token: Option<&CancellationToken>) -> Self {
        let prev = CURRENT.with(|c| std::mem::replace(&mut *c.borrow_mut(), token.cloned()));
        CancelScope { prev }
    }
}

impl Drop for CancelScope {
    /// Restore the token that was installed before this scope.
    fn drop(&mut self) {
        CURRENT.with(|c| *c.borrow_mut() = self.prev.take());
    }
}

/// True if the current thread's installed cancellation token (see
/// [`CancelScope`]) has been tripped. Returns false when no scope is active.
/// Cheap enough to call inside tight tree-walk loops (a thread-local read plus
/// one atomic load) when gated behind a periodic tick.
#[inline]
pub(crate) fn current_is_cancelled() -> bool {
    CURRENT.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_starts_live_and_stays_cancelled_once_tripped() {
        // The whole point of the token is that a long analysis can be told to
        // stop. A token that starts cancelled stops every run before it
        // begins; one that forgets it was cancelled lets a run continue after
        // the caller has gone.
        let token = CancellationToken::new();
        assert!(
            !token.is_cancelled(),
            "a fresh token has not been cancelled"
        );
        assert!(token.check().is_ok());

        token.cancel();
        assert!(token.is_cancelled());
        token.cancel();
        assert!(
            token.is_cancelled(),
            "cancelling twice is not cancelling back"
        );

        assert!(
            matches!(token.check(), Err(crate::error::Error::Cancelled)),
            "check() is how a call site bubbles the stop up through `?`",
        );
    }

    #[test]
    fn a_clone_is_the_same_token_not_a_copy_of_its_state() {
        // The token is handed to workers by clone. If a clone carried its own
        // flag, cancelling the original would stop nothing at all — the one
        // failure that looks exactly like success.
        let token = CancellationToken::new();
        let worker = token.clone();
        assert!(!worker.is_cancelled());

        token.cancel();
        assert!(worker.is_cancelled(), "the clone sees the cancellation");

        let later = token.clone();
        assert!(later.is_cancelled(), "and so does a clone taken afterwards");
    }

    #[test]
    fn a_scope_is_what_the_current_thread_answers_and_it_unwinds() {
        // Walkers poll cancellation without being handed a token: they ask the
        // thread. So the scope has to say the truth at every depth, and put
        // back what it found when it ends — a scope that leaks leaves an
        // unrelated later analysis answering "cancelled" forever.
        assert!(
            !current_is_cancelled(),
            "no scope installed, nothing to cancel"
        );

        let outer = CancellationToken::new();
        {
            let _scope = CancelScope::install(Some(&outer));
            assert!(!current_is_cancelled());
            outer.cancel();
            assert!(
                current_is_cancelled(),
                "the thread now answers for this token"
            );

            // An inner scope with NO token means "no cancellation here",
            // shadowing the outer one — that is what it is for.
            {
                let _inner = CancelScope::install(None);
                assert!(
                    !current_is_cancelled(),
                    "an inner scope with no token shadows the outer one",
                );
            }
            assert!(current_is_cancelled(), "and the outer token comes back");
        }
        assert!(!current_is_cancelled(), "the scope put back what it found");
    }
}
