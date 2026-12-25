use crate::component::Component;
use std::any::TypeId;

/// The components a query fetches, known at compile time.
///
/// It exists to reject queries that alias themselves, such as
/// `(&T, &mut T)`, before the program runs. Whether two *different* queries
/// conflict depends on their filters and is decided at run time.
pub enum Shape {
    /// One component, and whether it is written.
    #[expect(missing_docs, reason = "said above")]
    Component { id: TypeId, write: bool },
    /// Several parts, fetched together.
    All(&'static [&'static Self]),
}

impl Shape {
    /// Nothing.
    pub const EMPTY: &'static Self = &Self::All(&[]);

    /// Just `T`.
    #[must_use]
    pub const fn of<T: Component>(write: bool) -> Self {
        Self::Component {
            id: TypeId::of::<T>(),
            write,
        }
    }

    /// Whether some component is written and fetched a second time.
    #[must_use]
    pub const fn aliases_itself(&self) -> bool {
        let Self::All(parts) = self else {
            return false;
        };
        let mut i = 0;
        while i < parts.len() {
            if parts[i].aliases_itself() {
                return true;
            }
            let mut j = i + 1;
            while j < parts.len() {
                if parts[i].aliases(parts[j]) {
                    return true;
                }
                j += 1;
            }
            i += 1;
        }
        false
    }

    const fn aliases(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Component { id, write },
                Self::Component {
                    id: other,
                    write: also,
                },
            ) => *id == *other && (*write || *also),
            (Self::All(parts), other) | (other, Self::All(parts)) => {
                let mut i = 0;
                while i < parts.len() {
                    if parts[i].aliases(other) {
                        return true;
                    }
                    i += 1;
                }
                false
            }
        }
    }
}
