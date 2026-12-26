//! What to do about panics of user code when more has to be done before one may
//! go on: the first counts.

use std::any::Any;
use std::mem::forget;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::thread;

pub type Panic = Box<dyn Any + Send>;

/// Runs `work` and catches its panic. Whoever calls this makes sure that nobody
/// sees anything half done.
pub fn attempt<T>(work: impl FnOnce() -> T) -> thread::Result<T> {
    catch_unwind(AssertUnwindSafe(work))
}

/// Both results, or the panic of the first that has one.
pub fn both<A, B>(first: thread::Result<A>, second: thread::Result<B>) -> thread::Result<(A, B)> {
    match (first, second) {
        (Ok(first), Ok(second)) => Ok((first, second)),
        (Err(first), Err(later)) => {
            ignore(later);
            Err(first)
        }
        (Err(panic), Ok(value)) => {
            quietly(|| drop(value));
            Err(panic)
        }
        (Ok(value), Err(panic)) => {
            quietly(|| drop(value));
            Err(panic)
        }
    }
}

/// Goes on with a panic.
pub fn raise(panic: Panic) -> ! {
    resume_unwind(panic)
}

/// Goes on with the panic, if it is one.
pub fn go_on<T>(result: thread::Result<T>) -> T {
    result.unwrap_or_else(|panic| raise(panic))
}

/// Runs `work`, which must not get in the way of a panic that is to go on.
pub fn quietly(work: impl FnOnce()) {
    if let Err(panic) = attempt(work) {
        ignore(panic);
    }
}

/// Gives up a panic that came after another. It is not dropped, as that may panic
/// yet again.
pub fn ignore(panic: Panic) {
    forget(panic);
}
