use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::thread;

/// Steps that all have to be taken, even if one of them panics. The first panic
/// goes on afterwards.
pub struct Attempts(thread::Result<()>);

impl Attempts {
    pub const fn new() -> Self {
        Self(Ok(()))
    }

    pub fn attempt(&mut self, step: impl FnOnce()) {
        let result = catch_unwind(AssertUnwindSafe(step));
        if self.0.is_ok() {
            self.0 = result;
        }
    }

    pub fn result(self) -> thread::Result<()> {
        self.0
    }

    /// Goes on with the first panic, if there was one.
    pub fn finish(self) {
        self.0.unwrap_or_else(|panic| resume_unwind(panic));
    }
}
