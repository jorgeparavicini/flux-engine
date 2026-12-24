//! When and how to share work with the threads of the pool, which nobody else
//! deals with.

pub use rayon_core::Scope;
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

thread_local! {
    /// Whether this thread is to do everything itself.
    static IS_ALONE: Cell<bool> = const { Cell::new(false) };
}

/// Runs `work` without help from other threads, whatever it calls.
pub fn alone<R>(work: impl FnOnce() -> R) -> R {
    /// Also restores what was before if `work` panics.
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            IS_ALONE.set(self.0);
        }
    }

    let _restore = Restore(IS_ALONE.replace(true));
    work()
}

/// Whether other threads could help. Asking may start the pool.
pub fn have_help() -> bool {
    !IS_ALONE.get() && rayon_core::current_num_threads() > 1
}

/// Whether this thread belongs to the pool.
pub fn is_in_pool() -> bool {
    rayon_core::current_thread_index().is_some()
}

/// Runs both, at the same time if there is help. Both are run to the end even if
/// the other panics, and the panic of the first counts.
pub fn join<A: Send, B: Send>(
    first: impl FnOnce() -> A + Send,
    second: impl FnOnce() -> B + Send,
) -> (A, B) {
    if have_help() {
        rayon_core::join(first, second)
    } else {
        let first = catch_unwind(AssertUnwindSafe(first));
        let second = catch_unwind(AssertUnwindSafe(second));
        let first = first.unwrap_or_else(|panic| resume_unwind(panic));
        (first, second.unwrap_or_else(|panic| resume_unwind(panic)))
    }
}

/// Runs `work` with a scope to leave some of it to others. Returns once all of
/// it is done.
pub fn scope<'scope>(work: impl FnOnce(&Scope<'scope>)) {
    rayon_core::in_place_scope(work);
}

/// [`scope`], or `None` in place of it if there is no help.
pub fn share<'scope>(work: impl FnOnce(Option<&Scope<'scope>>)) {
    if have_help() {
        scope(|scope| work(Some(scope)));
    } else {
        work(None);
    }
}
