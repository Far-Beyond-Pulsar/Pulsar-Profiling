//! Global profiler state management

use crossbeam_queue::SegQueue;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::boundary::api;
use crate::events::ProfileEvent;

/// Global profiler state
pub struct Profiler {
    #[doc(hidden)]
    pub enabled: AtomicBool,
    /// Lock-free producer queue. Profile scopes publish directly here; there
    /// is no channel mutex, rendezvous, or producer-side capacity wait.
    #[doc(hidden)]
    pub pending: SegQueue<ProfileEvent>,
    #[doc(hidden)]
    pub events: SegQueue<ProfileEvent>,
    #[doc(hidden)]
    pub retained_count: AtomicUsize,
    #[doc(hidden)]
    pub max_events: usize,
    #[doc(hidden)]
    pub dropped_events: AtomicU64,
    #[doc(hidden)]
    pub records: SegQueue<crate::records::Record>,
    #[doc(hidden)]
    pub process_id: u32,
}

/// Kept for source compatibility with embedders that configure the old queue.
pub const DEFAULT_EVENT_QUEUE_CAPACITY: usize = 131_072;

/// Retain enough data for a useful session while keeping `get_all_events()` a
/// bounded operation. The SQLite exporter can still persist each delta as it
/// is collected, so this is only the in-memory safety net.
pub const DEFAULT_RETAINED_EVENT_CAPACITY: usize = 1_000_000;

impl Profiler {
    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Number of events discarded because the producer queue was full.
    #[inline]
    pub fn dropped_event_count(&self) -> u64 {
        self.dropped_events.load(Ordering::Relaxed)
    }

    /// Number of events currently retained in memory.
    #[inline]
    pub fn retained_event_count(&self) -> usize {
        self.retained_count.load(Ordering::Relaxed)
    }

    /// Maximum number of events retained in memory.
    #[inline]
    pub fn max_event_count(&self) -> usize {
        self.max_events
    }

    #[inline]
    pub fn get_process_id(&self) -> u32 {
        self.process_id
    }
}

pulsar_boundary::boundary! {
    /// The implementation's functions for [`Profiler`].
    pub struct ProfilerApi via (api().profiler);
    impl Profiler {
        pub fn new() -> Profiler;
        /// Construct a profiler with explicit queue and retention limits.
        ///
        /// This is primarily useful for embedding and tests. Production callers
        /// should normally use [`Profiler::new`].
        pub fn with_capacity(queue_capacity: usize, max_events: usize) -> Profiler;
        pub fn enable(&self);
        pub fn disable(&self);
        pub fn submit_event(&self, event: ProfileEvent);
        pub fn collect_events(&self) -> Vec<ProfileEvent>;
        /// Move every pending event into `out` without retaining a copy. Used
        /// by the cross-process publisher (`remote`): the viewer keeps the
        /// session, so the profiled process must not.
        pub fn drain_pending(&self, out: &mut Vec<ProfileEvent>);
        pub fn get_all_events(&self) -> Vec<ProfileEvent>;
        pub fn clear(&self);
        /// Number of events waiting to be collected by the consumer.
        pub fn pending_event_count(&self) -> usize;
    }
}

impl Default for Profiler {
    fn default() -> Self {
        Self::new()
    }
}
