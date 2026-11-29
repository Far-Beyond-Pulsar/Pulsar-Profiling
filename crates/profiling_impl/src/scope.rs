//! RAII scope guard for profiling

use once_cell::sync::OnceCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::thread;
use std::time::Instant;

use profiling_api::scope::{
    HostProfiler, ProfileScope, ScopeApi, ScopeContext, ScopeFnsApi, ScopeFrame, ScopeName,
    ScopeUnsafeApi, ThreadState,
};

use crate::events::ProfileEvent;
use crate::profiler::{Profiler, ProfilerImpl};

/// The bodies of [`ProfileScope`]'s functions and of its drop.
pub(crate) trait ProfileScopeImpl {
    fn new_owned(name: String) -> ProfileScope;
    fn new_owned_with_context(name: String, context: ScopeContext) -> ProfileScope;
    fn new_static(name: &'static str) -> ProfileScope;
    fn new_owned_with_location(name: String, location: Option<String>) -> ProfileScope;
    fn new_static_at(name: &'static str, location: &'static str) -> ProfileScope;
    fn new_owned_at(name: String, location: &'static str) -> ProfileScope;
    fn inactive() -> ProfileScope;
    fn new_static_with_location(name: &'static str, location: Option<String>) -> ProfileScope;
    fn finish(&mut self);
}

/// The private constructors the ones above share.
trait ProfileScopeNew {
    fn new_name(name: ScopeName, location: Option<String>) -> ProfileScope;
    fn new_name_with_parent(
        name: ScopeName,
        location: Option<String>,
        explicit_parent: Option<u64>,
        explicit_depth: Option<u32>,
        explicit_track: Option<String>,
    ) -> ProfileScope;
}

pub(crate) const API: ScopeApi = ScopeApi {
    new_static: <ProfileScope as ProfileScopeImpl>::new_static,
    new_static_at: <ProfileScope as ProfileScopeImpl>::new_static_at,
    new_static_with_location: <ProfileScope as ProfileScopeImpl>::new_static_with_location,
    new_owned: <ProfileScope as ProfileScopeImpl>::new_owned,
    new_owned_with_context: <ProfileScope as ProfileScopeImpl>::new_owned_with_context,
    new_owned_with_location: <ProfileScope as ProfileScopeImpl>::new_owned_with_location,
    new_owned_at: <ProfileScope as ProfileScopeImpl>::new_owned_at,
    inactive: <ProfileScope as ProfileScopeImpl>::inactive,
    finish: <ProfileScope as ProfileScopeImpl>::finish,
};

pub(crate) const FNS_API: ScopeFnsApi = ScopeFnsApi {
    allocate_scope_id,
    init_profiler,
    host_handle,
    interned_scope,
    current_scope_context,
    record_elapsed_owned,
};

pub(crate) const UNSAFE_API: ScopeUnsafeApi = ScopeUnsafeApi { attach_host };

static PROFILER: OnceCell<Profiler> = OnceCell::new();
static NEXT_SCOPE_ID: AtomicU64 = AtomicU64::new(1);

/// The host's profiler and scope-id allocator, once [`attach_host`] ran. A
/// plugin library statically links its own copy of this crate, whose
/// `PROFILER` the flamegraph never reads; attached, every scope the plugin
/// records lands in the editor's profiler instead.
static HOST_PROFILER: AtomicPtr<Profiler> = AtomicPtr::new(std::ptr::null_mut());
static HOST_ALLOC: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());

pub(crate) fn allocate_scope_id() -> u64 {
    let host = HOST_ALLOC.load(Ordering::Acquire);
    if !host.is_null() {
        // SAFETY: set by `attach_host` from the host's `allocate_scope_id`.
        let alloc: fn() -> u64 = unsafe { std::mem::transmute(host) };
        return alloc();
    }
    NEXT_SCOPE_ID.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn init_profiler() -> &'static Profiler {
    let host = HOST_PROFILER.load(Ordering::Acquire);
    if !host.is_null() {
        // SAFETY: set by `attach_host` to the host's process-lifetime profiler.
        return unsafe { &*host };
    }
    PROFILER.get_or_init(<Profiler as ProfilerImpl>::new)
}

/// The handle to pass to plugins.
pub(crate) fn host_handle() -> HostProfiler {
    HostProfiler {
        profiler: init_profiler(),
        profiler_size: std::mem::size_of::<Profiler>(),
        allocate_scope_id,
    }
}

/// Route this copy's scopes to the host's profiler. Refuses (`false`) a
/// profiler of a different layout, i.e. one built from other sources. Call
/// it before the plugin records anything.
///
/// # Safety
///
/// `host` must point to a [`host_handle`] of a copy of this crate built by
/// the same compiler from the same sources, in this process.
pub(crate) unsafe fn attach_host(host: *const HostProfiler) -> bool {
    // SAFETY: the caller guarantees `host` points to a live, same-layout
    // `HostProfiler` (the function's `# Safety` contract); it is `Copy`.
    let host = unsafe { *host };
    if host.profiler_size != std::mem::size_of::<Profiler>() || host.profiler.is_null() {
        return false;
    }
    // The host passing its own handle back to itself: already shared.
    if PROFILER
        .get()
        .is_some_and(|own| std::ptr::eq(own, host.profiler))
    {
        return true;
    }
    HOST_PROFILER.store(host.profiler as *mut Profiler, Ordering::Release);
    HOST_ALLOC.store(host.allocate_scope_id as *mut (), Ordering::Release);
    true
}

/// A scope named `prefix` + `name` for a name only known at run time but drawn
/// from a small fixed set (a class name, a system label), so the string is
/// built once per distinct pair, leaked, and reused: nothing is formatted or
/// allocated per call. With the profiler off this is one atomic load and an
/// inactive guard, the same as `profile_scope!` with a literal.
///
/// For a per-entity loop, call it once per class outside the loop. Never use it
/// for an unbounded set of names (an entity id, a path): the interned names
/// live for the process.
pub(crate) fn interned_scope(prefix: &'static str, name: &'static str) -> ProfileScope {
    use std::collections::HashMap;
    use std::sync::Mutex;

    static NAMES: OnceCell<Mutex<HashMap<(&'static str, &'static str), &'static str>>> =
        OnceCell::new();
    if !init_profiler().is_enabled() {
        return <ProfileScope as ProfileScopeImpl>::new_static("");
    }
    let mut names = NAMES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let interned = *names
        .entry((prefix, name))
        .or_insert_with(|| Box::leak(format!("{prefix}{name}").into_boxed_str()));
    drop(names);
    <ProfileScope as ProfileScopeImpl>::new_static(interned)
}

/// The bodies of [`ScopeName`]'s helpers.
trait ScopeNameImpl {
    fn as_str(&self) -> &str;
    fn into_string(self) -> String;
}

impl ScopeNameImpl for ScopeName {
    #[inline]
    fn as_str(&self) -> &str {
        match self {
            Self::Static(name) => name,
            Self::Owned(name) => name,
        }
    }

    #[inline]
    fn into_string(self) -> String {
        match self {
            Self::Static(name) => name.to_owned(),
            Self::Owned(name) => name,
        }
    }
}

thread_local! {
    pub(crate) static THREAD_STATE: std::cell::RefCell<ThreadState> = std::cell::RefCell::new(ThreadState::default());
    pub(crate) static THREAD_NAME: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TRACK_NAME: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

impl ProfileScopeImpl for ProfileScope {
    fn new_owned(name: String) -> Self {
        Self::new_name(ScopeName::Owned(name), None)
    }

    fn new_owned_with_context(name: String, context: ScopeContext) -> Self {
        // The scope is recorded on the thread that actually runs it, at that
        // thread's own stack depth. Only the parent *identity* crosses threads;
        // borrowing the parent thread's depth would float this span above
        // empty rows on the worker's lane.
        Self::new_name_with_parent(
            ScopeName::Owned(name),
            None,
            context.parent_scope_id,
            None,
            None,
        )
    }

    fn new_static(name: &'static str) -> Self {
        Self::new_name(ScopeName::Static(name), None)
    }

    fn new_owned_with_location(name: String, location: Option<String>) -> Self {
        Self::new_name(ScopeName::Owned(name), location)
    }

    fn new_static_at(name: &'static str, location: &'static str) -> Self {
        if !init_profiler().is_enabled() {
            return <Self as ProfileScopeImpl>::inactive();
        }
        Self::new_name(ScopeName::Static(name), Some(location.to_owned()))
    }

    fn new_owned_at(name: String, location: &'static str) -> Self {
        if !init_profiler().is_enabled() {
            return <Self as ProfileScopeImpl>::inactive();
        }
        Self::new_name(ScopeName::Owned(name), Some(location.to_owned()))
    }

    /// A scope that records nothing (the profiler is off).
    fn inactive() -> Self {
        Self {
            start: None,
            start_ns: 0,
            depth: 0,
            thread_id: 0,
            scope_id: 0,
            parent_scope_id: None,
            track_name: None,
            active: false,
            location: None,
        }
    }

    fn new_static_with_location(name: &'static str, location: Option<String>) -> Self {
        Self::new_name(ScopeName::Static(name), location)
    }

    /// The body of `Drop`.
    fn finish(&mut self) {
        if !self.active {
            return;
        }

        let Some(start) = self.start else {
            return;
        };
        let duration_ns = start.elapsed().as_nanos() as u64;

        // Never panic here: a guard can be embedded in another RAII type and
        // dropped out of order or on a different thread, and a panic in `drop`
        // during unwinding aborts the process. Drop the sample instead.
        let Some((name, parent_name)) = THREAD_STATE.with(|ts| {
            let mut state = ts.borrow_mut();
            let frame = state.scope_stack.pop()?;
            let parent_name = state
                .scope_stack
                .last()
                .map(|frame| frame.name.as_str().to_owned());
            Some((frame.name.into_string(), parent_name))
        }) else {
            return;
        };

        if !init_profiler().is_enabled() {
            return;
        }

        let event = ProfileEvent {
            scope_id: self.scope_id,
            parent_scope_id: self.parent_scope_id,
            name,
            thread_id: self.thread_id,
            // Explicit nickname first, then whatever the OS thread was spawned
            // with, so worker threads get a real lane label with no setup.
            thread_name: THREAD_NAME
                .with(|tn| tn.borrow().clone())
                .or_else(|| thread::current().name().map(str::to_owned)),
            process_id: init_profiler().get_process_id(),
            parent_name,
            start_ns: self.start_ns,
            duration_ns,
            depth: self.depth,
            location: self.location.take(),
            metadata: None,
            track_name: self.track_name.clone(),
        };

        ProfilerImpl::submit_event(init_profiler(), event);
    }
}

impl ProfileScopeNew for ProfileScope {
    fn new_name(name: ScopeName, location: Option<String>) -> Self {
        Self::new_name_with_parent(name, location, None, None, None)
    }

    fn new_name_with_parent(
        name: ScopeName,
        location: Option<String>,
        explicit_parent: Option<u64>,
        explicit_depth: Option<u32>,
        explicit_track: Option<String>,
    ) -> Self {
        if !init_profiler().is_enabled() {
            return <Self as ProfileScopeImpl>::inactive();
        }

        let start = Instant::now();
        let start_ns = get_time_ns();
        let (depth, thread_id, parent_scope_id) = THREAD_STATE.with(|ts| {
            let mut state = ts.borrow_mut();
            let depth = explicit_depth.unwrap_or(state.scope_stack.len() as u32);
            let thread_id = *state.thread_id.get_or_insert_with(get_thread_id);
            let parent_scope_id =
                explicit_parent.or_else(|| state.scope_stack.last().map(|frame| frame.id));
            let scope_id = allocate_scope_id();
            state.scope_stack.push(ScopeFrame { name, id: scope_id });
            (depth, thread_id, parent_scope_id)
        });
        let scope_id = THREAD_STATE.with(|ts| {
            ts.borrow()
                .scope_stack
                .last()
                .map(|frame| frame.id)
                .unwrap_or(0)
        });

        Self {
            start: Some(start),
            start_ns,
            depth,
            thread_id,
            scope_id,
            parent_scope_id,
            track_name: explicit_track.or_else(|| TRACK_NAME.with(|track| track.borrow().clone())),
            active: true,
            location,
        }
    }
}

fn get_time_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

fn get_thread_id() -> u64 {
    let thread_id = thread::current().id();
    let mut hasher = DefaultHasher::new();
    thread_id.hash(&mut hasher);
    hasher.finish()
}

pub(crate) fn current_thread_id() -> u64 {
    THREAD_STATE.with(|ts| {
        let mut state = ts.borrow_mut();
        *state.thread_id.get_or_insert_with(get_thread_id)
    })
}

pub(crate) fn current_scope_context() -> ScopeContext {
    ScopeContext {
        parent_scope_id: THREAD_STATE
            .with(|ts| ts.borrow().scope_stack.last().map(|frame| frame.id)),
        depth: THREAD_STATE.with(|ts| ts.borrow().scope_stack.len() as u32),
        track_name: TRACK_NAME.with(|track| track.borrow().clone()),
    }
}

fn record_elapsed_owned(name: String, elapsed: std::time::Duration) {
    let profiler = init_profiler();
    if !profiler.is_enabled() {
        return;
    }
    let duration_ns = elapsed.as_nanos() as u64;
    let start_ns = get_time_ns().saturating_sub(duration_ns);
    let (depth, thread_id, parent_scope_id, parent_name) = THREAD_STATE.with(|ts| {
        let mut state = ts.borrow_mut();
        let thread_id = *state.thread_id.get_or_insert_with(get_thread_id);
        (
            state.scope_stack.len() as u32,
            thread_id,
            state.scope_stack.last().map(|frame| frame.id),
            state
                .scope_stack
                .last()
                .map(|frame| frame.name.as_str().to_owned()),
        )
    });
    ProfilerImpl::submit_event(
        profiler,
        ProfileEvent {
            scope_id: allocate_scope_id(),
            parent_scope_id,
            name,
            thread_id,
            thread_name: THREAD_NAME
                .with(|tn| tn.borrow().clone())
                .or_else(|| thread::current().name().map(str::to_owned)),
            process_id: profiler.get_process_id(),
            parent_name,
            start_ns,
            duration_ns,
            depth,
            location: None,
            metadata: None,
            track_name: None,
        },
    );
}
