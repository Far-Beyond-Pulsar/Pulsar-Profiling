//! Sharing one profiler with a plugin library, through the loaded implementation.

use profiling_api::scope::{attach_host, host_handle};
use profiling_api::{allocate_scope_id, init_profiler};

#[test]
fn a_handle_of_this_layout_attaches_and_a_wrong_one_is_refused() {
    let mut handle = host_handle();
    // Attaching a copy's own handle is a no-op round trip.
    // SAFETY: `handle` is this copy's own `host_handle()`, live on the stack.
    assert!(unsafe { attach_host(&handle) });
    // SAFETY: `handle.profiler` is the process-lifetime profiler from `init_profiler`.
    assert!(std::ptr::eq(init_profiler(), unsafe { &*handle.profiler }));
    handle.profiler_size += 1;
    // SAFETY: as above; the size mismatch is rejected before anything is stored.
    assert!(!unsafe { attach_host(&handle) });
    let id = allocate_scope_id();
    assert!(allocate_scope_id() > id);
}
