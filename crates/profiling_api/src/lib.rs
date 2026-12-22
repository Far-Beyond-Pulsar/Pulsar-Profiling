//! Ultra-fast instrumentation-based profiling inspired by engine trace viewers
//!
//! Unlike sampling profilers that interrupt threads, this uses explicit instrumentation
//! macros that are compiled in and record exact timing with minimal overhead.
//!
//! This crate is the public API, one shared library: a binary or plugin library
//! that links it shares one profiler and one SQLite. The bodies and the state are
//! in `profiling_impl`, which the first call loads (`boundary`).
//!
//! # Usage
//!
//! ```rust
//! use profiling_api::profile_scope;
//!
//! fn expensive_function() {
//!     profile_scope!("expensive_function");
//!     // Your code here - timing is automatically captured
//! }
//! ```

#![warn(clippy::undocumented_unsafe_blocks)]

pub mod boundary;
#[cfg(not(target_arch = "wasm32"))]
pub mod database;
pub mod events;
pub mod macros;
pub mod options;
pub mod profiler;
pub mod records;
pub mod remote;
pub mod scope;
pub mod utilities;

/// The old shared library `profiling_dylib` re-exported the profiler as
/// `profiling`: paths written through it keep working.
#[doc(hidden)]
pub use crate as profiling;

pub use events::ProfileEvent;
pub use options::{set_uncap_frame_rate, uncap_frame_rate};
pub use profiler::Profiler;
pub use records::{
    current_scope_id, declare, drain_records, memory_capture, now_ns, process_private_bytes,
    record_frame, record_link, set_memory_capture, submit_declarations, submit_record, Declaration,
    Record, ScopeCategory,
};
pub use scope::{
    allocate_scope_id, current_scope_context, init_profiler, interned_scope, record_elapsed,
    ProfileScope, ScopeContext,
};
// The root's own functions shadow the ones of the same names here.
pub use utilities::*;

use boundary::api;

pulsar_boundary::boundary! {
    /// The crate root's functions, on the process's profiler.
    pub struct RootApi via (api().root);
    free {
        /// Enable profiling globally
        pub fn enable_profiling();
        /// Disable profiling globally
        pub fn disable_profiling();
        /// Check if profiling is enabled
        pub fn is_profiling_enabled() -> bool;
        /// Collect all events captured so far (non-destructive)
        pub fn collect_events() -> Vec<ProfileEvent>;
        /// Get all captured events
        pub fn get_all_events() -> Vec<ProfileEvent>;
        /// Clear all captured events
        pub fn clear_events();
        /// Record a frame time (for FPS tracking in profiler UI)
        pub fn record_frame_time(frame_time_ms: f32);
    }
}

include!(concat!(env!("OUT_DIR"), "/native_exports.rs"));
