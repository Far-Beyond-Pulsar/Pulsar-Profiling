//! The bodies of `profiling_api::records`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use profiling_api::records::{Declaration, FrameMark, MemorySample, Record, RecordsApi};

use crate::profiler::{ProfilerImpl, MAX_PENDING_RECORDS};
use crate::scope::{current_scope_context, current_thread_id, init_profiler};

pub(crate) const API: RecordsApi = RecordsApi {
    submit_record,
    drain_records,
    record_frame,
    record_link,
    current_scope_id,
    now_ns,
    process_private_bytes,
    set_memory_capture,
    memory_capture,
    declare,
    submit_declarations,
};

static MEMORY_CAPTURE: AtomicBool = AtomicBool::new(false);
static DECLARED: Mutex<Vec<Declaration>> = Mutex::new(Vec::new());
/// Past this many distinct declarations a producer is declaring per item, not
/// per name: ignore the rest.
const MAX_DECLARATIONS: usize = 4096;

fn declare(declaration: Declaration) {
    {
        let mut declared = DECLARED.lock().unwrap_or_else(|e| e.into_inner());
        if declared.contains(&declaration) || declared.len() >= MAX_DECLARATIONS {
            return;
        }
        declared.push(declaration.clone());
    }
    submit_record(Record::Declare(declaration));
}

fn submit_declarations() {
    let declared = DECLARED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for declaration in declared {
        submit_record(Record::Declare(declaration));
    }
}

fn submit_record(record: Record) {
    let profiler = init_profiler();
    if !profiler.is_enabled() {
        return;
    }
    if profiler.records.len() >= MAX_PENDING_RECORDS {
        ProfilerImpl::count_dropped(profiler, 1);
        return;
    }
    profiler.records.push(record);
}

fn drain_records(out: &mut Vec<Record>) {
    let profiler = init_profiler();
    while let Some(record) = profiler.records.pop() {
        out.push(record);
    }
}

fn record_frame(stream: &str, duration_ms: f32) {
    let profiler = init_profiler();
    if !profiler.is_enabled() || !duration_ms.is_finite() || duration_ms < 0.0 {
        return;
    }
    let end = now_ns();
    let duration_ns = (f64::from(duration_ms) * 1_000_000.0) as u64;
    let process_id = profiler.get_process_id();
    submit_record(Record::Frame(FrameMark {
        stream: stream.to_owned(),
        start_ns: end.saturating_sub(duration_ns),
        duration_ns,
        thread_id: current_thread_id(),
        process_id,
    }));
    if let Some(bytes) = process_private_bytes() {
        submit_record(Record::Memory(MemorySample {
            t_ns: end,
            process_id,
            process_private: Some(bytes),
            ..Default::default()
        }));
    }
}

fn record_link(from_scope: u64, to_scope: u64, label: &str) {
    let profiler = init_profiler();
    if !profiler.is_enabled() || from_scope == 0 || to_scope == 0 {
        return;
    }
    submit_record(Record::Link(profiling_api::records::LinkRecord {
        t_ns: now_ns(),
        process_id: profiler.get_process_id(),
        from_scope,
        to_scope,
        label: label.to_owned(),
    }));
}

fn current_scope_id() -> Option<u64> {
    current_scope_context().parent_scope_id
}

pub(crate) fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

#[cfg(windows)]
fn process_private_bytes() -> Option<u64> {
    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCountersEx {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(
            process: isize,
            counters: *mut ProcessMemoryCountersEx,
            cb: u32,
        ) -> i32;
    }
    let mut counters = ProcessMemoryCountersEx {
        cb: std::mem::size_of::<ProcessMemoryCountersEx>() as u32,
        ..Default::default()
    };
    // SAFETY: the pseudo handle needs no closing, and `counters` is a live
    // buffer of the size passed.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    (ok != 0).then_some(counters.private_usage as u64)
}

#[cfg(target_os = "linux")]
fn process_private_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let kib = status
        .lines()
        .find_map(|l| l.strip_prefix("RssAnon:"))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?;
    Some(kib * 1024)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn process_private_bytes() -> Option<u64> {
    None
}

fn set_memory_capture(on: bool) {
    MEMORY_CAPTURE.store(on, Ordering::Relaxed);
}

fn memory_capture() -> bool {
    MEMORY_CAPTURE.load(Ordering::Relaxed)
}
