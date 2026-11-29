//! Utility functions for profiling

use crate::boundary::api;
use crate::events::ProfileEvent;
use crate::profiler::Profiler;

#[inline]
pub fn set_thread_name(name: impl Into<String>) {
    set_thread_name_owned(name.into());
}

/// Assign a logical profiling track to the current producer. This is not an
/// OS thread name and remains valid for CPU workers, async jobs, and queues.
#[inline]
pub fn set_track_name(name: impl Into<String>) {
    set_track_name_owned(name.into());
}

pulsar_boundary::boundary! {
    /// The implementation's functions of this module.
    pub struct UtilitiesApi via (api().utilities);
    free {
        #[doc(hidden)]
        pub fn set_thread_name_owned(name: String);
        #[doc(hidden)]
        pub fn set_track_name_owned(name: String);
        pub fn enable_profiling(profiler: &Profiler);
        pub fn disable_profiling(profiler: &Profiler);
        pub fn is_profiling_enabled(profiler: &Profiler) -> bool;
        pub fn collect_events(profiler: &Profiler) -> Vec<ProfileEvent>;
        pub fn get_all_events(profiler: &Profiler) -> Vec<ProfileEvent>;
        pub fn clear_events(profiler: &Profiler);
        pub fn record_frame_time(frame_time_ms: f32);
    }
}
