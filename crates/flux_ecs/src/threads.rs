//! When to share work with the threads of the pool. Nobody else asks it for help
//! with the parts of one piece of work.

use rayon_core::Scope;
use std::cell::Cell;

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

/// Runs both, at the same time if there is help.
pub fn join<A: Send, B: Send>(
    first: impl FnOnce() -> A + Send,
    second: impl FnOnce() -> B + Send,
) -> (A, B) {
    if have_help() {
        rayon_core::join(first, second)
    } else {
        (first(), second())
    }
}

/// Runs `work` with a scope to leave some of it to others, or with `None` if
/// there is no help. Returns once all of it is done.
pub fn share<'scope>(work: impl FnOnce(Option<&Scope<'scope>>)) {
    if have_help() {
        rayon_core::in_place_scope(|scope| work(Some(scope)));
    } else {
        work(None);
    }
}
