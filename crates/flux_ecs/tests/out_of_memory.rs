//! Running out of memory in the middle of a structural change, in a program
//! that turns that into a panic. Storage must not be used half changed, so the
//! process has to end or the change has to be complete.
#![feature(alloc_error_hook)]
#![cfg(all(unix, not(miri)))]

use flux_ecs::{ChildOf, Commands, Component, Entity, With, World};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::Command;

thread_local! {
    /// How many allocations succeed before one fails.
    static LEFT: Cell<usize> = const { Cell::new(usize::MAX) };
}

struct Failing;

// SAFETY: passes everything on to the system's allocator, or fails.
unsafe impl GlobalAlloc for Failing {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let left = LEFT.get();
        if left != usize::MAX {
            // Fails once, so that reporting it works.
            LEFT.set(left.checked_sub(1).unwrap_or(usize::MAX));
        }
        if left == 0 {
            return std::ptr::null_mut();
        }
        // SAFETY: passed on from the caller.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        // SAFETY: passed on from the caller.
        unsafe { System.dealloc(at, layout) };
    }
}

#[global_allocator]
static ALLOCATOR: Failing = Failing;

#[derive(Component, PartialEq, Debug)]
struct Name(String);
#[derive(Component, PartialEq, Debug)]
struct Label(String);
#[derive(Component, PartialEq, Debug)]
#[component(sparse)]
struct Mark(String);
#[derive(Component, PartialEq, Debug)]
#[component(sparse)]
struct Stain(String);
#[derive(Component)]
#[component(sparse)]
struct Seen;

const CHILD: &str = "FLUX_ECS_FAIL_AFTER";

/// Changes a world, with one allocation failing, and then uses all of it.
fn change(fail_after: usize) {
    std::alloc::set_alloc_error_hook(|_| panic!("out of memory"));
    let text = || String::from("some text on the heap");
    let mut world = World::new();
    let entities: Vec<_> = (0..4)
        .map(|_| world.spawn((Name(text()), Label(text()), Mark(text()), Stain(text()))))
        .collect();
    // Prepared before, and caught up with new tables during the failure.
    let mut every_name = world.query::<(Entity, &mut Name)>();
    assert_eq!(every_name.on(&mut world).count(), 4);
    let _ = catch_unwind(AssertUnwindSafe(|| {
        LEFT.set(fail_after);
        world.spawn((Name(text()), Label(text())));
        world.insert(entities[0], Mark(text()));
        world.insert(entities[1], Seen);
        world.take::<Name>(entities[1]);
        world.remove::<Label>(entities[2]);
        world.shrink_to_fit();
        world.spawn((Name(text()), Label(text()), Mark(text())));
        world.despawn(entities[3]);
        world.insert(entities[0], ChildOf(entities[1]));
        let _ = world.run_system(move |mut commands: Commands| {
            commands.spawn(Name(text()));
            commands.spawn(Name(text()));
        });
        every_name.on(&mut world);
    }));
    LEFT.set(usize::MAX);

    let mut names = world.query::<&Name>();
    assert!(names.on(&mut world).iter().all(|name| name.0 == text()));
    let mut seen = HashSet::new();
    for (entity, name) in &mut every_name.on(&mut world) {
        assert!(seen.insert(entity), "{entity:?} is listed twice");
        name.0 = text();
    }
    for entity in &entities[..2] {
        world.insert(*entity, ChildOf(entities[2]));
    }
    let sources = world.sources::<ChildOf>(entities[2]);
    assert_eq!(sources.iter().collect::<HashSet<_>>().len(), sources.len());
    for _ in 0..3 {
        let new = world.spawn(Label(text()));
        assert!(!seen.contains(&new) && world.components(new).count() == 1);
    }
    let mut marked = world.query_filtered::<Entity, With<Seen>>();
    let marked: Vec<Entity> = marked.on(&mut world).iter().collect();
    assert!(marked.is_empty() || marked == [entities[1]]);
    assert_eq!(world.has::<Seen>(entities[1]), !marked.is_empty());
    for entity in entities {
        assert!(
            world
                .get::<Label>(entity)
                .is_none_or(|label| label.0 == text())
        );
        world.insert(entity, (Name(text()), Label(text()), Mark(text())));
    }
}

#[test]
fn running_out_of_memory_never_leaves_storage_half_changed() {
    if let Ok(fail_after) = std::env::var(CHILD) {
        change(fail_after.parse().unwrap());
        return;
    }
    let mut aborted = 0;
    for fail_after in 0..90 {
        let output = Command::new(std::env::current_exe().unwrap())
            .env(CHILD, fail_after.to_string())
            .output()
            .unwrap();
        // A failed check would exit with a code of its own; freeing the wrong
        // memory ends in `SIGSEGV` or a message from the allocator.
        let ended_by_us = std::os::unix::process::ExitStatusExt::signal(&output.status) == Some(6)
            && !String::from_utf8_lossy(&output.stderr).contains("free()");
        assert!(
            output.status.success() || ended_by_us,
            "allocation {fail_after}: {output:?}"
        );
        aborted += usize::from(ended_by_us);
    }
    assert!(aborted > 0, "some failure hits the middle of a change");
}
