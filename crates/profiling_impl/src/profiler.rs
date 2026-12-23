//! Global profiler state management

use crossbeam_queue::SegQueue;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

pub(crate) use profiling_api::profiler::Profiler;
use profiling_api::profiler::{
    ProfilerApi, DEFAULT_EVENT_QUEUE_CAPACITY, DEFAULT_RETAINED_EVENT_CAPACITY,
};

use crate::events::ProfileEvent;

/// Events waiting for a consumer before new ones are refused (about 300 MB).
pub(crate) const MAX_PENDING_EVENTS: usize = 1 << 20;
/// The same bound for the other records.
pub(crate) const MAX_PENDING_RECORDS: usize = 1 << 18;

/// The bodies of [`Profiler`]'s functions.
pub(crate) trait ProfilerImpl {
    fn count_dropped(&self, n: u64);
    fn new() -> Self;
    fn with_capacity(queue_capacity: usize, max_events: usize) -> Self;
    fn enable(&self);
    fn disable(&self);
    fn submit_event(&self, event: ProfileEvent);
    fn collect_events(&self) -> Vec<ProfileEvent>;
    fn drain_pending(&self, out: &mut Vec<ProfileEvent>);
    fn get_all_events(&self) -> Vec<ProfileEvent>;
    fn clear(&self);
    fn pending_event_count(&self) -> usize;
}

pub(crate) const API: ProfilerApi = ProfilerApi {
    new: <Profiler as ProfilerImpl>::new,
    with_capacity: <Profiler as ProfilerImpl>::with_capacity,
    enable: <Profiler as ProfilerImpl>::enable,
    disable: <Profiler as ProfilerImpl>::disable,
    submit_event: <Profiler as ProfilerImpl>::submit_event,
    collect_events: <Profiler as ProfilerImpl>::collect_events,
    drain_pending: <Profiler as ProfilerImpl>::drain_pending,
    get_all_events: <Profiler as ProfilerImpl>::get_all_events,
    clear: <Profiler as ProfilerImpl>::clear,
    pending_event_count: <Profiler as ProfilerImpl>::pending_event_count,
};

impl ProfilerImpl for Profiler {
    fn count_dropped(&self, n: u64) {
        self.dropped_events.fetch_add(n, Ordering::Relaxed);
    }

    fn new() -> Self {
        <Self as ProfilerImpl>::with_capacity(
            DEFAULT_EVENT_QUEUE_CAPACITY,
            DEFAULT_RETAINED_EVENT_CAPACITY,
        )
    }

    fn with_capacity(queue_capacity: usize, max_events: usize) -> Self {
        let _ = queue_capacity;
        Self {
            enabled: AtomicBool::new(false),
            pending: SegQueue::new(),
            events: SegQueue::new(),
            retained_count: AtomicUsize::new(0),
            max_events: max_events.max(1),
            dropped_events: AtomicU64::new(0),
            records: SegQueue::new(),
            // A browser has no process ids, and asking for one panics.
            #[cfg(not(target_arch = "wasm32"))]
            process_id: std::process::id(),
            #[cfg(target_arch = "wasm32")]
            process_id: 0,
        }
    }

    fn enable(&self) {
        // Recording reads clocks `std` does not have in a browser: it stays off there.
        #[cfg(not(target_arch = "wasm32"))]
        self.enabled.store(true, Ordering::Release);
    }

    fn disable(&self) {
        self.enabled.store(false, Ordering::Release);
    }

    fn submit_event(&self, event: ProfileEvent) {
        // A consumer that stops keeping up must cost the process a bounded
        // amount of memory; what is refused is counted, and the recorder
        // shows it as lost data.
        if self.pending.len() >= MAX_PENDING_EVENTS {
            self.count_dropped(1);
            return;
        }
        self.pending.push(event);
    }

    fn collect_events(&self) -> Vec<ProfileEvent> {
        let mut collected = Vec::new();
        while let Some(event) = self.pending.pop() {
            collected.push(event);
        }

        for event in &collected {
            self.events.push(event.clone());
            self.retained_count.fetch_add(1, Ordering::Relaxed);
        }
        while self.retained_count.load(Ordering::Relaxed) > self.max_events {
            if self.events.pop().is_some() {
                self.retained_count.fetch_sub(1, Ordering::Relaxed);
            } else {
                break;
            }
        }
        collected
    }

    /// Move every pending event into `out` without retaining a copy. Used
    /// by the cross-process publisher ([`crate::remote`]): the viewer keeps
    /// the session, so the profiled process must not.
    fn drain_pending(&self, out: &mut Vec<ProfileEvent>) {
        while let Some(event) = self.pending.pop() {
            out.push(event);
        }
    }

    fn get_all_events(&self) -> Vec<ProfileEvent> {
        // This is called after collection stops when exporting a session. A
        // lock-free queue has no snapshot operation, so take and restore the
        // retained values without ever blocking a producer.
        let mut events = Vec::with_capacity(self.retained_count.load(Ordering::Relaxed));
        while let Some(event) = self.events.pop() {
            self.retained_count.fetch_sub(1, Ordering::Relaxed);
            events.push(event);
        }
        for event in &events {
            self.events.push(event.clone());
            self.retained_count.fetch_add(1, Ordering::Relaxed);
        }
        events
    }

    fn clear(&self) {
        while self.events.pop().is_some() {
            self.retained_count.fetch_sub(1, Ordering::Relaxed);
        }
        while self.pending.pop().is_some() {}
        while self.records.pop().is_some() {}
        self.dropped_events.store(0, Ordering::Relaxed);
    }

    /// Number of events waiting to be collected by the consumer.
    fn pending_event_count(&self) -> usize {
        self.pending.len()
    }
}
