//! Every workload, once per engine. Group names are workloads, function
//! names are engines, so criterion reports them side by side.

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use flux_ecs_comparison::engines::{
    bevy::Bevy, flecs::Flecs, flux::Flux, hecs::Hecs, shipyard::Shipyard,
};
use flux_ecs_comparison::{Engine, MOST_ENTITIES, Scheduled, TracksChanges};
use std::hint::black_box;
use std::time::Duration;

/// glibc adapts to the allocations it has seen, which favours whichever
/// engine runs last. This allocator treats all alike.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const ENTITIES: usize = 10_000;
/// Enough bodies to leave every cache level but the last.
const MANY: usize = MOST_ENTITIES;
const PER_FRAGMENT: usize = 20;

/// A fixed permutation of `entities`, so lookups do not follow storage order.
fn shuffled<T: Copy>(entities: &[T]) -> Vec<T> {
    let mut out = entities.to_vec();
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    for last in (1..out.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.swap(last, (state % (last as u64 + 1)) as usize);
    }
    out
}

fn contest<E: Engine>(c: &mut Criterion) {
    let mut bench = |workload: &str, run: &mut dyn FnMut(&mut criterion::Bencher)| {
        c.benchmark_group(workload)
            .bench_function(E::NAME, |b| run(b));
    };

    bench("spawn_10k", &mut |b| {
        b.iter_batched_ref(
            E::world,
            |world| E::spawn_each(world, ENTITIES),
            BatchSize::LargeInput,
        );
    });
    bench("spawn_bulk_10k", &mut |b| {
        b.iter_batched_ref(
            E::world,
            |world| E::spawn_bulk(world, ENTITIES),
            BatchSize::LargeInput,
        );
    });
    bench("despawn_10k", &mut |b| {
        b.iter_batched_ref(
            || {
                let mut world = E::world();
                let entities = E::spawn_each(&mut world, ENTITIES);
                (world, entities)
            },
            |(world, entities)| E::despawn_each(world, entities),
            BatchSize::LargeInput,
        );
    });

    for (workload, count) in [("iterate_10k", ENTITIES), ("iterate_200k", MANY)] {
        let mut world = E::world();
        E::spawn_bulk(&mut world, count);
        let mut query = E::moving(&mut world);
        bench(workload, &mut |b| {
            b.iter(|| E::integrate(&mut world, &mut query));
        });
        if count == ENTITIES {
            bench("iterate_10k_for_loop", &mut |b| {
                b.iter(|| E::integrate_in_loop(&mut world, &mut query));
            });
        }
    }

    let mut world = E::world();
    E::spawn_fragments(&mut world, PER_FRAGMENT);
    let mut query = E::fragmented(&mut world);
    bench("iterate_26_fragments", &mut |b| {
        b.iter(|| E::double(&mut world, &mut query));
    });

    let mut world = E::world();
    let entities = E::spawn_each(&mut world, ENTITIES);
    bench("add_remove_10k", &mut |b| {
        b.iter(|| {
            E::add_each(&mut world, &entities);
            E::remove_each(&mut world, &entities);
        });
    });

    bench("attach_detach_10k", &mut |b| {
        b.iter(|| {
            E::attach_each(&mut world, &entities);
            E::detach_each(&mut world, &entities);
        });
    });

    E::make_selectable(&mut world, &entities);
    bench("toggle_10k", &mut |b| {
        b.iter(|| {
            E::select(&mut world, &entities);
            E::deselect(&mut world, &entities);
        });
    });

    // Scattered evenly, which is the worst case for whoever keeps the marked
    // apart from the rest.
    for (workload, step) in [("iterate_selected_5k", 2), ("iterate_selected_500", 20)] {
        let some: Vec<E::Entity> = entities.iter().copied().step_by(step).collect();
        E::select(&mut world, &some);
        let mut query = E::selected(&mut world);
        assert_eq!(E::integrate_selected(&mut world, &mut query), some.len());
        bench(workload, &mut |b| {
            b.iter(|| E::integrate_selected(&mut world, &mut query));
        });
        if step == 20 {
            let mut others = E::unselected(&mut world);
            let expected = ENTITIES - some.len();
            assert_eq!(E::integrate_unselected(&mut world, &mut others), expected);
            bench("iterate_all_but_500", &mut |b| {
                b.iter(|| E::integrate_unselected(&mut world, &mut others));
            });
        }
        E::deselect(&mut world, &some);
        assert_eq!(E::integrate_selected(&mut world, &mut query), 0);
    }

    let scattered = shuffled(&entities);
    let mut reading = E::reading(&mut world);
    bench("lookup_10k", &mut |b| {
        b.iter(|| black_box(E::lookup(&mut world, &mut reading, &scattered)));
    });
}

/// One frame of a made-up game: mostly systems that go through everything, and
/// a little of whatever else happens.
fn frame_contest<E: Engine>(c: &mut Criterion) {
    let mut world = E::world();
    let mut entities = E::spawn_each(&mut world, ENTITIES);
    let mut moving = E::moving(&mut world);
    let mut reading = E::reading(&mut world);
    let mut frame = 0;
    c.benchmark_group("frame_10k").bench_function(E::NAME, |b| {
        b.iter(|| {
            for _ in 0..5 {
                E::integrate_in_loop(&mut world, &mut moving);
            }
            // One in a hundred dies, is born, or gets something and loses it.
            let first = frame % 100 * 100;
            frame += 1;
            E::despawn_each(&mut world, &entities[first..first + 100]);
            let born = E::spawn_each(&mut world, 100);
            entities[first..first + 100].copy_from_slice(&born);
            let other = (first + 5000) % ENTITIES;
            E::attach_each(&mut world, &entities[other..other + 100]);
            let sum = E::lookup(&mut world, &mut reading, &entities[other..other + 100]);
            E::detach_each(&mut world, &entities[other..other + 100]);
            black_box(sum)
        });
    });
}

/// One frame of another game, in which little is the same for everyone: few
/// systems go through everything, but entities look each other up, are picked
/// out for a moment, and die in no particular order.
fn brawl_contest<E: Engine>(c: &mut Criterion) {
    let mut world = E::world();
    let mut entities = shuffled(&E::spawn_each(&mut world, ENTITIES));
    E::make_selectable(&mut world, &entities);
    let mut moving = E::moving(&mut world);
    let mut selected = E::selected(&mut world);
    let mut reading = E::reading(&mut world);
    let mut frame = 0;
    c.benchmark_group("brawl_10k").bench_function(E::NAME, |b| {
        b.iter(|| {
            E::integrate_in_loop(&mut world, &mut moving);
            let first = frame % 20 * 500;
            frame += 1;
            let sum = E::lookup(&mut world, &mut reading, &entities[..ENTITIES / 2]);
            let picked = &entities[first..first + 500];
            E::select(&mut world, picked);
            for _ in 0..3 {
                E::integrate_selected(&mut world, &mut selected);
            }
            E::deselect(&mut world, picked);
            E::despawn_each(&mut world, &entities[first..first + 250]);
            let born = E::spawn_each(&mut world, 250);
            E::make_selectable(&mut world, &born);
            entities[first..first + 250].copy_from_slice(&born);
            black_box(sum)
        });
    });
}

fn schedule_contest<E: Scheduled>(c: &mut Criterion) {
    let mut world = E::world();
    let mut schedule = E::churn(&mut world);
    c.benchmark_group("commands_1k")
        .bench_function(E::NAME, |b| b.iter(|| E::run(&mut world, &mut schedule)));

    for (workload, single_threaded) in [("schedule_8_serial", true), ("schedule_8_pool", false)] {
        let mut world = E::world();
        let mut schedule = E::schedule(&mut world, single_threaded);
        c.benchmark_group(workload)
            .bench_function(E::NAME, |b| b.iter(|| E::run(&mut world, &mut schedule)));
    }
}

fn change_contest<E: TracksChanges>(c: &mut Criterion) {
    let mut world = E::world();
    let entities = E::spawn_tracked(&mut world, ENTITIES);
    let few: Vec<E::Entity> = entities.iter().copied().step_by(100).collect();
    let mut query = E::changed(&mut world);
    assert_eq!(E::visit_changed(&mut world, &mut query), ENTITIES);
    c.benchmark_group("write_100_find_changed_of_10k")
        .bench_function(E::NAME, |b| {
            b.iter(|| {
                E::write_tracked(&mut world, &few);
                assert_eq!(E::visit_changed(&mut world, &mut query), few.len());
            });
        });
}

fn config() -> Criterion {
    Criterion::default()
        .warm_up_time(Duration::from_millis(200))
        .measurement_time(Duration::from_millis(600))
        .sample_size(15)
}

criterion_group! {
    name = benches;
    config = config();
    targets = contest::<Flux>, contest::<Bevy>, contest::<Hecs>, contest::<Shipyard>,
        contest::<Flecs>, frame_contest::<Flux>, frame_contest::<Bevy>, frame_contest::<Hecs>,
        frame_contest::<Shipyard>, frame_contest::<Flecs>, brawl_contest::<Flux>,
        brawl_contest::<Bevy>, brawl_contest::<Hecs>, brawl_contest::<Shipyard>,
        brawl_contest::<Flecs>, schedule_contest::<Flux>, schedule_contest::<Bevy>,
        change_contest::<Flux>, change_contest::<Bevy>
}
criterion_main!(benches);
