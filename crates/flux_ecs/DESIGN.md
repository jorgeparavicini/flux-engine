# flux_ecs design

What the crate is built on, and why. Code comments explain the local; this
file explains the choices that span modules.

## Rules everything follows

1. **Safe code cannot cause undefined behaviour**, in any build profile.
2. **User code never runs while storage is inconsistent.** Destructors, hooks
   and closures run only after rows, lengths and entity locations agree.
3. **Each fact is declared once.** Access is declared where a parameter is
   initialised, entity locations are written by one module, and a query
   selects rows in one place for every form of iteration.
4. **Thread count never changes a result.** Serial and pooled execution run
   the same plan.

## Storage

**A table per component set, one growable array per component.** An entity's
location is `(table, row)`; removal swaps the last row in, so a table never has
holes. A table with one row costs a few dozen bytes, and a system sees a whole
table as one slice.

*Not fixed-size chunks.* Chunks bound the pause of a growing table and keep
addresses stable, but cost a partly filled block per component set, a directory
of holes, and an extra hop per lookup. What chunks are good for (skipping
unchanged data, splitting work) needs only *logical* blocks: `BLOCK_ROWS`
consecutive rows that share change ticks and are the unit of parallel work.

**Sparse sets for components that come and go.** `#[component(sparse)]` keeps a
component out of the table, so adding or removing it moves nothing. A sparse
marker is also how a component is switched on and off; there is no separate
enable bit. A query that requires a sparse component iterates the smallest such
set instead of the tables.

**Moves are planned once.** The table reached by inserting or removing a bundle,
and the column copies that takes, are cached per (table, bundle).

## Identity and threads

`TypeId` is the runtime identity of a component; `ComponentId(u32)` is its dense
index in one world. Every cached state carries the `WorldId` it was made for and
refuses another.

`Component` and `Resource` require `Send + Sync`. Values bound to a thread are
`NonSend` resources: `World` itself is `!Send`, and a system that names one runs
on the thread that called the schedule.

## Change detection

The world has one clock. A system run takes a tick; its writes carry it, and
whatever is applied afterwards carries a later one. A reader sees ticks after
its own last run.

Every column keeps ticks per block. `#[component(track_rows)]` adds ticks per
row, making `Added` and `Changed` exact for that component; without it they are
exact per block and may report neighbours. `&mut T` says "I write these rows";
`Mut<T>` marks a row only when it is dereferenced mutably.

Moving an entity between tables is neither `Added` nor `Changed` for the
components it keeps, except that a block takes the newest tick of what enters it.

## Queries

`QueryData` and `QueryFilter` resolve in two steps: `plan` once per table (column
indices, cached in `QueryState`), `bind` once per visit (pointers). Iteration is a
sequence of *spans*, contiguous selected rows of one table; `iter`, `for_each`,
`par_for_each`, `chunks` and `get` are all built on spans.

A query that aliases itself (`(&T, &mut T)`) does not compile. Two parameters
that alias are rejected when the system is added, unless `With`/`Without` proves
them disjoint.

## Resources, relations, events

**Resources** are not entities. They drop in reverse order of insertion.

**A relation is a component that holds its target**, such as `ChildOf(Entity)`.
The world keeps the reverse index, so relating entities creates no tables. A
relation states what happens to its sources when the target dies: they lose the
relation, or are despawned with it. Relation components cannot be mutated in
place, only replaced.

**Events** live in a resource per type and are dropped two `World::end_frame`
calls after they were sent, read or not.

## Deferred work

`Commands` record into a byte arena. Entity ids are real as soon as they are
reserved: each `Commands` in a stage owns every *n*-th free id, which is
deterministic without atomics. Ids are committed before the first command is
applied, so nothing can take them.

Hooks and observers receive a `DeferredWorld`: they may read, write values and
queue commands, never change structure under a running operation. Queued work is
applied when the triggering operation is complete, iteratively.

## Schedule

Systems are ordered by insertion, refined by `before`, `after` and `chain`.
Compiling yields *stages*:

- a system starts after every system it is ordered after, and after every
  earlier system whose access conflicts with its own;
- commands of a system are applied before any system ordered after it starts,
  and at the end of the schedule otherwise; that boundary is a stage;
- a system with `&mut World` is a stage of its own;
- a run condition is a read-only system whose access joins its target's.

Within a stage systems run on a persistent work-stealing pool, shared with
`par_for_each`. A failed system publishes no commands; the stage finishes, and
`Schedule::run` returns the first failure in order.

## Trade-offs taken

| Choice | Gives up |
|---|---|
| contiguous growable columns | bounded pause when a huge table doubles; stable addresses |
| non-fragmenting relations | children of one parent being adjacent in memory |
| component-level conflicts with `With`/`Without` | parallelism between queries disjoint only by accident |
| stages for command visibility | a system waiting for a flush it does not need |
| `World: !Send` | moving a world between threads |
