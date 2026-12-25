# flux_ecs design

What the crate is built on, and why. Comments in the code explain what is local
to it; this file explains the choices that span modules.

## Rules everything follows

1. **Safe code cannot cause undefined behaviour**, in any build profile.
2. **User code never runs while storage is inconsistent.** Destructors, hooks,
   observers and iterators run only when rows, entity locations and relation
   links agree.
3. **Each fact is declared once.** Access is declared where a parameter is
   initialised, `structure.rs` alone moves rows and writes locations, and
   `query/iter.rs` alone decides which rows a query visits.
4. **Thread count never changes a result.** Serial and pooled execution run the
   same plan; only the side effects that user code hides from the ECS, such as
   writing through a lock, can tell them apart.

## Layers

Each uses only itself and those before it:

| Layer | Modules |
|---|---|
| ids, time and threads | `entity`, `entity_map`, `hash`, `panics`, `threads`, `tick` |
| types | `component`, `requirement`, `bundle`, `relation`, `reaction` |
| storage | `storage`: columns, tables, flags, sparse sets, and when what is in them changed |
| structure | `structure`: every change to what entities have |
| resources | `resource`, `access`: what is not on entities, and who may touch what |
| query | `query` |
| world | `world`, `event`, `command`, `system`, `observer` |
| on top | `schedule`, `hierarchy`, `condition` |

The signature of a hook names the world, which is the one exception.
`tests/layers.rs` checks this.

## Storage

**A table per set of components, one growable array per component.** An entity's
location is a table and a row. Removal moves the last row into the gap, so
tables have no holes, and a system sees a whole table as one slice.

*Not fixed-size chunks.* Chunks bound the pause when a table grows and keep
addresses stable, but cost a partly filled block per component set, a directory
of holes, and a hop per lookup. What they are otherwise good for needs only
*logical* blocks: 256 consecutive rows that share change ticks. Work is divided
among threads by rows, independently of blocks.

**Sparse sets for components that come and go.** `#[component(sparse)]` keeps a
component out of the table's columns, so adding or removing it moves nothing. A
query that needs one follows the smallest such set if that is cheaper than
scanning the tables.

**Bits for markers.** A sparse component without data is not in a set but a bit
per row, next to the table's columns. Queries test 64 rows at once, so it is as
quick to filter by as to toggle: this is how to switch something on and off. The
price is that the table's other components are not packed: a query for one marked
entity in a thousand looks at a bit of each. A table has no bits for markers that
none of its entities ever had.

**Changes are planned once.** The table reached by inserting or removing a
bundle, and the column copies that takes, are kept per table and bundle. That
includes the components that others require: an entity moves once, however much
comes along. Their values are made before anything moves, as making them is user
code.

**Running out of memory** in the middle of a change ends the process. A program
may turn that into a panic, and unwinding would expose half-changed storage.

**Memory** is kept at its peak until `World::shrink_to_fit`. Entity indices are
handed out in pages, so arrays indexed by entity are paged too.

## Identity and threads

`TypeId` is a component's identity at run time; `ComponentId` is its dense index
in one world. Every prepared query and schedule knows its world. A query refuses
another; a schedule starts over.

`World` is `Send + Sync`, because components and resources are. Values bound to
a thread live in `NonSendResources` beside the world. They are lent to
`Schedule::run_with`, and systems that use them run on the calling thread.

`&mut World` is a parameter like any other, which conflicts with whatever else
touches the world. There is no second kind of system.

## Change detection

The world has one clock, a `u64` that never wraps. A run of a system takes a
tick and its writes carry it. Whatever is applied afterwards carries a later
one. A reader sees ticks after its own last run.

Every column keeps ticks per block, which `MaybeChanged` compares: it may report
neighbours. `#[component(tracked)]` adds ticks per entity, which `Added` and
`Changed` need, and makes mutable access yield `Mut`, which marks a value only
when it is written through. Using the exact filters on an untracked component
does not compile, so neither ever surprises.

Components in sparse sets always have ticks per entity: neighbours there may
belong to different tables, which systems may write at the same time. A marker
kept as bits has ticks per block, unless it is tracked, which puts it in a set.

Moving between tables is no change. An entity takes its ticks along.

## Queries

A `Term`, something fetched or filtered by, resolves in steps, each as early as
possible: `init` once, `plan` once per table (kept), `bind` once per visit of a
table, and the rest per block, per 64 rows or per row. Iteration is a sequence of *spans*, runs
of rows of one table; `iter`, `chunks_mut` and the parallel methods differ only
in what they do with them.

Entities with the table component `Disabled` are left out of every query that does
not mention it, which is decided per table and costs nothing per entity. That is
also why even a query for one sparse component has to know the entity's table.

A query that aliases itself, such as `(&T, &mut T)`, does not compile. Two
parameters of a system that alias are rejected when the schedule prepares it,
which is at its first run, unless `With` and `Without` prove them disjoint. For a
sparse component there is an exception. Two systems may then write entities of the
same block at the same time, and it keeps the newest tick. `MaybeChanged` looks at
nothing else, so what it lets pass would depend on who was first: it conflicts with
the other query's writes all the same.

## Resources, relations, events

**Resources** are not entities. A world drops its entities first, then its
resources, the last inserted first. `World::resource_scope` lends one out, next
to the rest of the world, without it losing its place in that order.

**A relation is a component that holds its target**, such as `ChildOf(Entity)`.
The world keeps the reverse index, so relating entities creates no tables. When
the target dies, its sources lose the relation or die with it. Relations are
replaced, never written in place, which keeps the index right. Pointing at a
dead entity is treated as if it had died just after. Cycles are allowed; they
are despawned as a whole, and `propagate` does not reach them.

**Events** are resources. They are dropped at the second `World::end_frame`
after they were sent, read or not. A reader that comes too late is told how many
it missed.

## Reactions

A component has four moments: `Add` and `Remove` around the time an entity has
it, `Insert` and `Discard` around each value. Its author reacts with hooks,
everyone else with observers, which are systems. Observers also react to
signals, which are any type, sent to one entity or to nobody in particular.

Both see a consistent world and cannot change its structure, only queue
commands. Those are applied when the operation that caused them is complete, and
what follows from one command comes before the next. The outermost operation
does all the work, so chains of reactions do not nest. A schedule or system that
runs within a command is the exception: it is complete when it returns, like
anywhere else.

That operation is also where a panic is dealt with. Hooks, observers and
destructors that panic keep neither the change from being completed nor others
from being told. Then whatever was still to be applied is given up, along with
entities that were waiting for it, and the first panic goes on. An operation
within a command goes on with its own panic where it was called. Observers are
back in place by then, and ids that a panicking one reserved are used up. The
commands of each system are an operation of their own. So a panic, in a system or
in one of its commands, costs the other systems nothing: what they recorded is
applied before the panic goes on. The one whose command it was loses the rest of
its commands.

Work shared among threads is done to the end even if a part of it panics, with or
without threads, and the same panic goes on.

An observer that fails is reported by the schedule that is running, like a
system. Outside of one there is nobody to tell, so it panics.

## Commands

Recorded as closures in one buffer per `Commands` parameter, which keeps its
memory. They are applied as an operation like any other, see above: there is one
path for whatever changes a world later, and one place that cleans up. Entity ids are real
at once: the `Commands` of a stage deal out free slots one by one and then whole
pages, each its own, so they need no synchronisation and ids do not depend on
timing. Ids of failed systems are never used again, as they may have escaped.

## Hierarchies

`propagate` marks what changed and the way up from there, and visits only that
and everything below it. If much changed, it visits everything without asking.

## Schedule

Systems are sorted by their explicit constraints, and otherwise by when they
were added. Of two systems that conflict, the earlier in this sequence goes
first. Then those that have to wait for fewer rounds of commands, the *waves*,
move ahead of the others, past anything they do not conflict with. In this a
system and its conditions are one. So the systems of plugins that know nothing of
each other share stages, although one plugin was added after the other. The plan
is a list of *stages*, with commands applied between them:

- a system is in a later stage than every system with commands that it goes
  after, whether told to or because of a conflict, so it sees what they did;
- a system with commands is in no earlier stage than any system before it in the
  sequence, so nobody sees the work of a later system;
- a system with `&mut World` has a stage to itself, even next to systems that
  touch nothing.

Within a stage, a system starts as soon as those it waits for are done, on
whichever thread finished the last of them.

A run condition is a system too, placed before those it guards. It also goes
after everything these are told to go after, however that was said, to see the
same as they will. Left out is what comes after one of them itself, be it only
because the two conflict or one of them has commands: a condition never changes
the order of others. This is only about order: the condition is asked even if one
of those failed.

A failed system cancels those that were *told* to go after it. A system without
its `Single` entity is merely skipped. Neither moves on its last run, so it
misses no change.

## What was traded

| Choice | Gives up |
|---|---|
| contiguous growable columns | a bounded pause when a huge table doubles; stable addresses |
| relations as data | children of one parent being adjacent; several targets per relation; queries by target |
| conflicts by component, with `With` and `Without` | parallelism between queries that are disjoint only by accident |
| stages | a system waiting for commands it does not need |
| systems sorted by rounds of commands | whether one sees the commands of another that nothing orders it against, and that it does not conflict with, following from the order they were added |
| ids that do not depend on timing | commands inside `par_for_each`; use `par_filter_map` |
| one way to change entities, with bundles, requirements and observers | shipyard adds to one set through a typed view of it, and spends 3 to 4 ns where this spends 15, or 45 if the entity moves |
| a few bits per entity for the sparse sets it has been in, not a list | beyond 29 sets some share a bit, and despawning asks one too many |
| markers as bits in tables, not an archetype level above them as in bevy | entities with the same markers lying side by side, and thus `chunks_mut` on them; a table with many different markers looks through a list of them |
| entity slots in pages, so that threads can hand out ids in bulk | half a nanosecond per lookup |
