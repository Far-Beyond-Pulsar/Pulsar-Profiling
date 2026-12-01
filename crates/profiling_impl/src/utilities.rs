//! Utility functions for profiling

use profiling_api::utilities::UtilitiesApi;

use crate::events::ProfileEvent;
use crate::profiler::{Profiler, ProfilerImpl};
use crate::scope::{THREAD_NAME, TRACK_NAME};

pub(crate) const API: UtilitiesApi = UtilitiesApi {
    set_thread_name_owned,
    set_track_name_owned,
    enable_profiling,
    disable_profiling,
    is_profiling_enabled,
    collect_events,
    get_all_events,
    clear_events,
    record_frame_time,
};

fn set_thread_name_owned(name: String) {
    THREAD_NAME.with(|tn| {
        *tn.borrow_mut() = Some(name);
    });
}

fn set_track_name_owned(name: String) {
    TRACK_NAME.with(|track| *track.borrow_mut() = Some(name));
}

pub(crate) fn enable_profiling(profiler: &Profiler) {
    ProfilerImpl::enable(profiler);
}

pub(crate) fn disable_profiling(profiler: &Profiler) {
    ProfilerImpl::disable(profiler);
}

pub(crate) fn is_profiling_enabled(profiler: &Profiler) -> bool {
    profiler.is_enabled()
}

pub(crate) fn collect_events(profiler: &Profiler) -> Vec<ProfileEvent> {
    ProfilerImpl::collect_events(profiler)
}

pub(crate) fn get_all_events(profiler: &Profiler) -> Vec<ProfileEvent> {
    ProfilerImpl::get_all_events(profiler)
}

pub(crate) fn clear_events(profiler: &Profiler) {
    ProfilerImpl::clear(profiler);
}

pub(crate) fn record_frame_time(frame_time_ms: f32) {
    profiling_api::records::record_frame("Frame", frame_time_ms);
}
