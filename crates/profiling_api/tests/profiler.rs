//! `Profiler`: retention and the producer queue, through the loaded implementation.

use profiling_api::{ProfileEvent, Profiler};

fn event(index: usize) -> ProfileEvent {
    ProfileEvent {
        scope_id: index as u64 + 1,
        parent_scope_id: None,
        name: format!("event-{index}"),
        thread_id: 1,
        thread_name: None,
        process_id: 1,
        parent_name: None,
        start_ns: index as u64,
        duration_ns: 1,
        depth: 0,
        location: None,
        metadata: None,
        track_name: None,
    }
}

#[test]
fn retention_is_bounded_and_keeps_the_newest_events() {
    let profiler = Profiler::with_capacity(32, 3);
    profiler.enable();
    for index in 0..8 {
        profiler.submit_event(event(index));
    }

    let collected = profiler.collect_events();
    assert_eq!(collected.len(), 8);
    assert_eq!(profiler.retained_event_count(), 3);
    assert_eq!(
        profiler
            .get_all_events()
            .iter()
            .map(|event| event.start_ns)
            .collect::<Vec<_>>(),
        vec![5, 6, 7]
    );
}

#[test]
fn producer_queue_never_blocks_or_drops_events() {
    let profiler = Profiler::with_capacity(1, 16);
    profiler.enable();
    for index in 0..64 {
        profiler.submit_event(event(index));
    }

    assert_eq!(profiler.dropped_event_count(), 0);
    assert_eq!(profiler.pending_event_count(), 64);
    assert_eq!(profiler.collect_events().len(), 64);
    profiler.clear();
    assert_eq!(profiler.dropped_event_count(), 0);
}
