//! The implementation of `profiling_api`: the bodies and the process's profiler
//! state. A cdylib the API loads at run time; nothing depends on it.
//!
//! Each file holds the bodies for the API file of the same name.

#![warn(clippy::undocumented_unsafe_blocks)]

pub(crate) use profiling_api::events;

// A browser has no SQLite, and the API has no `database` module there.
#[cfg(not(target_arch = "wasm32"))]
mod database;
mod options;
mod profiler;
mod records;
mod remote;
mod remote_records;
mod scope;
mod utilities;

use profiler::{Profiler, ProfilerImpl};
use profiling_api::{ProfileEvent, RootApi};
use scope::init_profiler;

pulsar_boundary::export!(profiling_impl_api, profiling_api::boundary, API);

static API: profiling_api::boundary::Api = profiling_api::boundary::Api {
    root: RootApi {
        enable_profiling,
        disable_profiling,
        is_profiling_enabled,
        collect_events,
        get_all_events,
        clear_events,
        record_frame_time,
    },
    profiler: profiler::API,
    scope: scope::API,
    scope_fns: scope::FNS_API,
    scope_unsafe: scope::UNSAFE_API,
    options: options::API,
    records: records::API,
    utilities: utilities::API,
    #[cfg(not(target_arch = "wasm32"))]
    database: database::API,
    remote: remote::API,
    publisher: remote::PUBLISHER_API,
    target_info: remote::TARGET_INFO_API,
    target_connection: remote::TARGET_CONNECTION_API,
};

/// For a browser, which loads no libraries: the program links this crate in (as
/// `profiling_impl_web`) and calls this before anything else profiles.
#[cfg(target_arch = "wasm32")]
pub fn install_static() {
    profiling_api::boundary::install(&API);
}

#[inline]
fn get_global_profiler() -> &'static Profiler {
    init_profiler()
}

fn enable_profiling() {
    ProfilerImpl::enable(get_global_profiler());
}

fn disable_profiling() {
    ProfilerImpl::disable(get_global_profiler());
}

fn is_profiling_enabled() -> bool {
    get_global_profiler().is_enabled()
}

fn collect_events() -> Vec<ProfileEvent> {
    ProfilerImpl::collect_events(get_global_profiler())
}

fn get_all_events() -> Vec<ProfileEvent> {
    ProfilerImpl::get_all_events(get_global_profiler())
}

fn clear_events() {
    ProfilerImpl::clear(get_global_profiler());
}

fn record_frame_time(frame_time_ms: f32) {
    utilities::record_frame_time(frame_time_ms);
}
