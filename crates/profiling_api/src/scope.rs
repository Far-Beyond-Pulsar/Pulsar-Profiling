//! RAII scope guard for profiling

use std::time::Instant;

use crate::boundary::api;
use crate::profiler::Profiler;

/// What a plugin library needs to share this copy's profiler; pass it to
/// [`attach_host`] in the plugin. Valid for the life of the process.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HostProfiler {
    pub profiler: *const Profiler,
    pub profiler_size: usize,
    pub allocate_scope_id: fn() -> u64,
}

/// Symbol exported by [`export_profiler_attach!`].
pub const ATTACH_SYMBOL: &str = "_plugin_attach_profiler";

/// Export `_plugin_attach_profiler` from a plugin library so the plugin
/// manager can share the editor's profiler with it.
/// `plugin_editor_api::export_plugin!` invokes it.
#[macro_export]
macro_rules! export_profiler_attach {
    () => {
        /// Called by the plugin manager before `_plugin_create`.
        ///
        /// # Safety
        ///
        /// `host` is the host's `profiling::scope::HostProfiler`.
        #[no_mangle]
        pub unsafe extern "C" fn _plugin_attach_profiler(host: *const ::std::ffi::c_void) -> bool {
            // A panic must not unwind across the FFI boundary (it would
            // abort the editor): the host reads it as a refusal.
            ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                // SAFETY: the plugin manager passes the host's `HostProfiler`,
                // as documented above.
                unsafe { $crate::scope::attach_host(host.cast()) }
            }))
            .unwrap_or(false)
        }
    };
}

/// Thread-local profiling state
#[derive(Default)]
pub struct ThreadState {
    #[doc(hidden)]
    pub scope_stack: Vec<ScopeFrame>,
    #[doc(hidden)]
    pub thread_id: Option<u64>,
}

/// What [`ThreadState`] holds, here for its layout.
#[doc(hidden)]
pub struct ScopeFrame {
    pub name: ScopeName,
    pub id: u64,
}

#[doc(hidden)]
pub enum ScopeName {
    Static(&'static str),
    Owned(String),
}

/// RAII scope guard for profiling
pub struct ProfileScope {
    /// Only present for an active scope. Keeping this optional lets the
    /// disabled path avoid touching the platform clock at all; profiling
    /// instrumentation is present throughout the engine and must be almost
    /// free when the viewer is not recording.
    #[doc(hidden)]
    pub start: Option<Instant>,
    #[doc(hidden)]
    pub start_ns: u64,
    #[doc(hidden)]
    pub depth: u32,
    #[doc(hidden)]
    pub thread_id: u64,
    #[doc(hidden)]
    pub scope_id: u64,
    #[doc(hidden)]
    pub parent_scope_id: Option<u64>,
    #[doc(hidden)]
    pub track_name: Option<String>,
    #[doc(hidden)]
    pub active: bool,
    #[doc(hidden)]
    pub location: Option<String>,
}

impl ProfileScope {
    /// Begin a new profiling scope
    #[inline]
    pub fn new(name: impl Into<String>) -> Self {
        Self::new_owned(name.into())
    }

    /// Begin a scope whose logical parent was captured on another thread or
    /// queue. The parent relationship is identity-based, not name-based.
    #[inline]
    pub fn new_with_context(name: impl Into<String>, context: ScopeContext) -> Self {
        Self::new_owned_with_context(name.into(), context)
    }

    /// Begin a new profiling scope with file location
    #[inline]
    pub fn new_with_location(name: impl Into<String>, location: Option<String>) -> Self {
        Self::new_owned_with_location(name.into(), location)
    }

    /// [`Self::new_static_at`] for a name known at run time.
    pub fn new_at(name: impl Into<String>, location: &'static str) -> Self {
        // With the profiler off the name is not converted.
        if !init_profiler().is_enabled() {
            return Self::inactive();
        }
        Self::new_owned_at(name.into(), location)
    }
}

pulsar_boundary::boundary! {
    /// The implementation's functions for [`ProfileScope`].
    pub struct ScopeApi via (api().scope);
    impl ProfileScope {
        /// Begin a scope whose label is a compile-time string.
        ///
        /// The macro uses this path for string literals so the hot path does not
        /// allocate a label until the event is actually emitted.
        pub fn new_static(name: &'static str) -> ProfileScope;
        /// Begin a static-label scope at a source location known at compile time
        /// (`concat!(file!(), ":", line!())`). With the profiler off nothing is
        /// formatted or allocated: the location becomes a `String` only for a
        /// scope that is recorded.
        pub fn new_static_at(name: &'static str, location: &'static str) -> ProfileScope;
        /// Begin a static-label scope with file location.
        pub fn new_static_with_location(name: &'static str, location: Option<String>) -> ProfileScope;
        #[doc(hidden)]
        pub fn new_owned(name: String) -> ProfileScope;
        #[doc(hidden)]
        pub fn new_owned_with_context(name: String, context: ScopeContext) -> ProfileScope;
        #[doc(hidden)]
        pub fn new_owned_with_location(name: String, location: Option<String>) -> ProfileScope;
        #[doc(hidden)]
        pub fn new_owned_at(name: String, location: &'static str) -> ProfileScope;
        #[doc(hidden)]
        pub fn inactive() -> ProfileScope;
        #[doc(hidden)]
        pub fn finish(&mut self);
    }
}

impl Drop for ProfileScope {
    #[inline]
    fn drop(&mut self) {
        self.finish();
    }
}

/// Capture the currently active logical scope for work handed to another
/// thread or queue. The context contains identity, not a thread-local stack.
#[derive(Clone, Debug, Default)]
pub struct ScopeContext {
    pub parent_scope_id: Option<u64>,
    pub depth: u32,
    pub track_name: Option<String>,
}

/// Record an already-finished span that ended just now and lasted `elapsed`, at
/// the calling thread's current stack depth (a child of whatever scope is
/// open). For call sites that time themselves cheaply and only want a flamegraph
/// entry when the work turned out to be slow, e.g. one per listener or callback.
pub fn record_elapsed(name: impl Into<String>, elapsed: std::time::Duration) {
    // With the profiler off the name is not converted.
    if !init_profiler().is_enabled() {
        return;
    }
    record_elapsed_owned(name.into(), elapsed);
}

pulsar_boundary::boundary! {
    /// The implementation's free functions of this module.
    pub struct ScopeFnsApi via (api().scope_fns);
    free {
        pub fn allocate_scope_id() -> u64;
        pub fn init_profiler() -> &'static Profiler;
        /// The handle to pass to plugins.
        pub fn host_handle() -> HostProfiler;
        /// A scope named `prefix` + `name` for a name only known at run time but drawn
        /// from a small fixed set (a class name, a system label), so the string is
        /// built once per distinct pair, leaked, and reused: nothing is formatted or
        /// allocated per call. With the profiler off this is one atomic load and an
        /// inactive guard, the same as `profile_scope!` with a literal.
        ///
        /// For a per-entity loop, call it once per class outside the loop. Never use it
        /// for an unbounded set of names (an entity id, a path): the interned names
        /// live for the process.
        pub fn interned_scope(prefix: &'static str, name: &'static str) -> ProfileScope;
        pub fn current_scope_context() -> ScopeContext;
        #[doc(hidden)]
        pub fn record_elapsed_owned(name: String, elapsed: std::time::Duration);
    }
}

pulsar_boundary::boundary! {
    /// The implementation's `unsafe` functions of this module.
    pub struct ScopeUnsafeApi via (api().scope_unsafe);
    unsafe free {
        /// Route this copy's scopes to the host's profiler. Refuses (`false`) a
        /// profiler of a different layout, i.e. one built from other sources. Call
        /// it before the plugin records anything.
        ///
        /// # Safety
        ///
        /// `host` must point to a [`host_handle`] of a copy of this crate built by
        /// the same compiler from the same sources, in this process.
        pub unsafe fn attach_host(host: *const HostProfiler) -> bool;
    }
}
