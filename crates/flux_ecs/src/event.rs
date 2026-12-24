//! Messages from systems to systems.

use crate::World;
use crate::access::SystemAccess;
use crate::resource::{Resource, ResourceId};
use crate::system::{ParamError, SystemCx, SystemParam};
use crate::tick::Kept;
use std::collections::VecDeque;

/// The events of type `E` sent lately, oldest first.
///
/// Every event has a number, counting up from the world's first, so a reader
/// only has to remember how far it got.
pub struct Events<E> {
    buffer: VecDeque<E>,
    /// The number of the first event in the buffer.
    first: u64,
    /// The number of the first event of the current frame.
    frame: u64,
}

impl<E> Default for Events<E> {
    fn default() -> Self {
        Self {
            buffer: VecDeque::new(),
            first: 0,
            frame: 0,
        }
    }
}

impl<E: Send + Sync + 'static> Resource for Events<E> {}

impl<E> Events<E> {
    pub fn send(&mut self, event: E) {
        self.buffer.push_back(event);
    }

    /// The number the next event will get.
    fn end(&self) -> u64 {
        self.first + self.buffer.len() as u64
    }

    /// Drops the events of the previous frame.
    pub(crate) fn end_frame(&mut self) {
        let old = usize::try_from(self.frame - self.first).expect("part of the buffer");
        let end = self.end();
        // The numbers first: dropping an event may panic.
        self.first = std::mem::replace(&mut self.frame, end);
        self.buffer.drain(..old);
    }
}

/// Sends events, as a system parameter.
///
/// An event reaches every [`EventReader`] of its type that runs before the
/// second [`World::end_frame`] after it was sent. Readers added after this
/// system see it in the same run of the schedule.
///
/// ```
/// use flux_ecs::{EventReader, EventWriter, IntoSystems, Schedule, World};
///
/// #[derive(PartialEq, Debug)]
/// struct Landed {
///     speed: f32,
/// }
///
/// fn land(mut landings: EventWriter<Landed>) {
///     landings.send(Landed { speed: 4.0 });
/// }
/// fn play_sound(mut landings: EventReader<Landed>) {
///     for landing in landings.read() {
///         assert_eq!(landing, &Landed { speed: 4.0 });
///     }
/// }
///
/// let mut world = World::new();
/// let mut schedule = Schedule::new();
/// schedule.add((land, play_sound).chain());
/// for _frame in 0..3 {
///     schedule.run(&mut world).unwrap();
///     // Drops what was sent in the frame before this one.
///     world.end_frame();
/// }
/// ```
pub struct EventWriter<'w, E: Send + Sync + 'static>(&'w mut Events<E>);

impl<E: Send + Sync + 'static> EventWriter<'_, E> {
    /// Sends one event.
    pub fn send(&mut self, event: E) {
        self.0.send(event);
    }

    /// Sends several events, in order.
    pub fn send_batch(&mut self, events: impl IntoIterator<Item = E>) {
        self.0.buffer.extend(events);
    }
}

/// Receives events, as a system parameter. Every reader sees every event
/// once. See [`EventWriter`] for an example.
pub struct EventReader<'w, 's, E: Send + Sync + 'static> {
    events: &'w Events<E>,
    next: &'s mut u64,
    missed: u64,
}

impl<E: Send + Sync + 'static> EventReader<'_, '_, E> {
    /// The events not read yet, oldest first. Those left over when the
    /// iterator is dropped are read next time.
    pub fn read(&mut self) -> impl Iterator<Item = &E> {
        let read = usize::try_from(*self.next - self.events.first).unwrap_or(usize::MAX);
        let next = &mut *self.next;
        let unread = self.events.buffer.iter().skip(read);
        unread.inspect(move |_| *next += 1)
    }

    /// How many events are there to be read. Unlike [`read`](Self::read), this
    /// leaves them unread.
    #[must_use]
    pub fn len(&self) -> usize {
        usize::try_from(self.events.end() - *self.next).unwrap_or(usize::MAX)
    }

    /// Whether there is nothing to be read.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Skips the events not read yet.
    ///
    /// ```
    /// use flux_ecs::EventReader;
    ///
    /// struct Hit;
    ///
    /// /// Makes one sound, however many hits there were.
    /// fn play_sound(mut hits: EventReader<Hit>) {
    ///     if !hits.is_empty() {
    ///         println!("ouch");
    ///         hits.clear();
    ///     }
    /// }
    /// # flux_ecs::World::new().run_system(play_sound).unwrap();
    /// ```
    pub fn clear(&mut self) {
        *self.next = self.events.end();
    }

    /// How many events were dropped before this reader got to them, since its
    /// previous run.
    #[must_use]
    pub const fn missed(&self) -> u64 {
        self.missed
    }
}

/// Makes sure the buffer exists, and declares the use of it.
fn init<E: Send + Sync + 'static>(
    world: &mut World,
    access: &mut SystemAccess,
    write: bool,
) -> ResourceId {
    world.events::<E>();
    let id = world.resources.register::<Events<E>>();
    access.add_resource(id, write);
    id
}

// SAFETY: declares a write of the buffer.
unsafe impl<E: Send + Sync + 'static> SystemParam for EventWriter<'_, E> {
    type State = ResourceId;
    type Item<'w, 's> = EventWriter<'w, E>;

    fn init(world: &mut World, access: &mut SystemAccess) -> ResourceId {
        init::<E>(world, access, true)
    }

    unsafe fn fetch<'w, 's>(
        &mut id: &'s mut ResourceId,
        cx: &SystemCx<'w, 's>,
    ) -> Result<EventWriter<'w, E>, ParamError> {
        // SAFETY: the declared write makes this the only use.
        let events = unsafe { cx.world().resources.get_mut::<Events<E>>(id) };
        Ok(EventWriter(
            events.ok_or_else(ParamError::missing::<Events<E>>)?.0,
        ))
    }
}

/// Where an [`EventReader`] is.
pub struct ReaderState {
    events: ResourceId,
    /// The number of the next event to read.
    next: Kept<u64>,
    /// How many were gone when the latest run started.
    missed: u64,
}

// SAFETY: declares a read of the buffer.
unsafe impl<E: Send + Sync + 'static> SystemParam for EventReader<'_, '_, E> {
    type State = ReaderState;
    type Item<'w, 's> = EventReader<'w, 's, E>;

    /// A new reader starts with the events still in the buffer.
    fn init(world: &mut World, access: &mut SystemAccess) -> ReaderState {
        let next = world.events::<E>().first;
        ReaderState {
            events: init::<E>(world, access, false),
            next: Kept::new(next),
            missed: 0,
        }
    }

    unsafe fn fetch<'w, 's>(
        state: &'s mut ReaderState,
        cx: &SystemCx<'w, 's>,
    ) -> Result<EventReader<'w, 's, E>, ParamError> {
        // SAFETY: passed on from the caller.
        unsafe { Self::check(state, cx) }?;
        // SAFETY: the declared read excludes writers.
        let events = unsafe { cx.world().resources.get::<Events<E>>(state.events) };
        let (events, _) = events.ok_or_else(ParamError::missing::<Events<E>>)?;
        Ok(EventReader {
            events,
            next: &mut state.next.value,
            missed: state.missed,
        })
    }

    unsafe fn check(state: &mut ReaderState, cx: &SystemCx<'_, '_>) -> Result<(), ParamError> {
        // SAFETY: the declared read excludes writers.
        let events = unsafe { cx.world().resources.get::<Events<E>>(state.events) };
        let (events, _) = events.ok_or_else(ParamError::missing::<Events<E>>)?;
        // Within a run, a `ParamSet` may fetch the reader several times.
        if state.next.begin(cx.run) {
            state.missed = events.first.saturating_sub(state.next.value);
            state.next.value += state.missed;
        }
        Ok(())
    }
}
