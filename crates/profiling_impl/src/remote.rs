//! The bodies of `profiling_api::remote` (whose documentation describes the
//! layout and the protocol), with the shared header and the ring.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::thread::JoinHandle;
use std::time::Duration;

use memmap2::{Mmap, MmapMut};
use profiling_api::remote::{
    Publisher, PublisherApi, Region, RemoteApi, TargetConnection, TargetConnectionApi,
    TargetDescription, TargetInfo, TargetInfoApi, ThreadWork, ARG_FLAG, CONTROL_MEMORY,
    CONTROL_RECORD, CONTROL_UNCAP, DIR_ENV, ENV_FLAG, HEADER_SIZE, MAX_RING_BYTES, STALE_AFTER_MS,
};

use profiling_api::records::{GapRecord, Record};

use crate::events::ProfileEvent;
use crate::profiler::{Profiler, ProfilerImpl};
use crate::remote_records::{self, TAG_EVENT};
use crate::scope::init_profiler;

pub(crate) const API: RemoteApi = RemoteApi {
    default_dir,
    requested,
    encode_event,
    decode_event,
    std_thread,
    list_targets,
    list_targets_in,
    published,
    create_target,
    publish_loop,
};

pub(crate) const PUBLISHER_API: PublisherApi = PublisherApi {
    finish: <Publisher as PublisherImpl>::finish,
};

pub(crate) const TARGET_INFO_API: TargetInfoApi = TargetInfoApi {
    responsive: <TargetInfo as TargetInfoImpl>::responsive,
    is_current_process: <TargetInfo as TargetInfoImpl>::is_current_process,
};

pub(crate) const TARGET_CONNECTION_API: TargetConnectionApi = TargetConnectionApi {
    open: <TargetConnection as TargetConnectionImpl>::open,
    heartbeat_age_ms: <TargetConnection as TargetConnectionImpl>::heartbeat_age_ms,
    is_streaming: <TargetConnection as TargetConnectionImpl>::is_streaming,
    dropped: <TargetConnection as TargetConnectionImpl>::dropped,
    start_recording: <TargetConnection as TargetConnectionImpl>::start_recording,
    stop_recording: <TargetConnection as TargetConnectionImpl>::stop_recording,
    read_events: <TargetConnection as TargetConnectionImpl>::read_events,
    read_batch: <TargetConnection as TargetConnectionImpl>::read_batch,
    request_memory_capture: <TargetConnection as TargetConnectionImpl>::request_memory_capture,
    finish: <TargetConnection as TargetConnectionImpl>::finish,
};

trait RegionImpl {
    fn header(&self) -> &Header;
    fn ring(&self) -> *mut u8;
    fn copy_in(&self, pos: u64, bytes: &[u8]);
    fn copy_out(&self, pos: u64, out: &mut [u8]);
    fn push(&self, record: &[u8]) -> bool;
}

trait PublisherImpl {
    fn finish(&mut self);
}

trait TargetInfoImpl {
    fn responsive(&self) -> bool;
    fn is_current_process(&self) -> bool;
}

trait TargetConnectionImpl {
    fn open(path: &Path) -> io::Result<TargetConnection>;
    fn heartbeat_age_ms(&self) -> u64;
    fn is_streaming(&self) -> bool;
    fn dropped(&self) -> u64;
    fn start_recording(&mut self, uncap_frame_rate: bool) -> Result<(), String>;
    fn stop_recording(&mut self);
    fn read_events(&mut self, out: &mut Vec<ProfileEvent>) -> usize;
    fn read_batch(&mut self, events: &mut Vec<ProfileEvent>, records: &mut Vec<Record>) -> usize;
    fn request_memory_capture(&mut self, on: bool);
    fn finish(&mut self);
}

const MAGIC: u64 = u64::from_le_bytes(*b"PLSRPROF");
/// 2: ring records start with a tag byte (scope event or [`Record`]).
const VERSION: u32 = 2;
/// How often the publisher refreshes its heartbeat while idle.
const IDLE_POLL: Duration = Duration::from_millis(100);
/// How often it drains the event queue while recording.
const RECORDING_POLL: Duration = Duration::from_millis(2);
#[repr(C, align(64))]
struct Padded<T>(T);

/// The shared header. `repr(C)` and only atomics or fields written before
/// `magic` is published, so both processes agree on it.
#[repr(C)]
struct Header {
    /// Written last, with release ordering: a reader that sees it sees a
    /// fully initialised header.
    magic: AtomicU64,
    version: u32,
    pid: u32,
    started_unix_ms: u64,
    ring_capacity: u64,
    kind_len: u32,
    name_len: u32,
    project_len: u32,
    _reserved: u32,
    kind: [u8; 32],
    name: [u8; 128],
    project: [u8; 1024],
    /// Refreshed by the publisher; see [`STALE_AFTER_MS`].
    heartbeat_unix_ms: Padded<AtomicU64>,
    /// Written by the viewer: [`CONTROL_RECORD`], [`CONTROL_UNCAP`].
    control: AtomicU32,
    /// The viewer connection that owns the control word, 0 when none:
    /// its pid in the high 32 bits, a per-process connection number below.
    viewer: AtomicU64,
    /// Written by the publisher: 1 while it is streaming.
    recording: AtomicU32,
    /// Producer position (bytes ever written). Only the publisher stores.
    write_pos: Padded<AtomicU64>,
    /// Consumer position (bytes ever read). Only the viewer stores.
    read_pos: Padded<AtomicU64>,
    /// Records the publisher dropped because the ring was full.
    dropped: Padded<AtomicU64>,
}

const _: () = assert!(std::mem::size_of::<Header>() <= HEADER_SIZE);

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn default_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os(DIR_ENV) {
        return PathBuf::from(dir);
    }
    let shm = Path::new("/dev/shm");
    if shm.is_dir() {
        return shm.join("pulsar-profiler");
    }
    std::env::temp_dir().join("pulsar-profiler")
}

fn requested() -> bool {
    std::env::var(ENV_FLAG).is_ok_and(|v| v != "0" && !v.is_empty())
        || std::env::args().any(|arg| arg == ARG_FLAG)
}

fn copy_str(dst: &mut [u8], src: &str) -> u32 {
    // Truncate on a char boundary.
    let mut n = src.len().min(dst.len());
    while !src.is_char_boundary(n) {
        n -= 1;
    }
    dst[..n].copy_from_slice(&src.as_bytes()[..n]);
    n as u32
}

fn read_str(bytes: &[u8], len: u32) -> String {
    String::from_utf8_lossy(&bytes[..(len as usize).min(bytes.len())]).into_owned()
}

// ---- event encoding -------------------------------------------------------------

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_opt_str(out: &mut Vec<u8>, s: Option<&str>) {
    match s {
        None => put_u32(out, u32::MAX),
        Some(s) => {
            put_u32(out, s.len() as u32);
            out.extend_from_slice(s.as_bytes());
        }
    }
}

fn encode_event(event: &ProfileEvent, out: &mut Vec<u8>) {
    out.clear();
    put_u64(out, event.scope_id);
    put_u64(out, event.parent_scope_id.map_or(0, |p| p.wrapping_add(1)));
    put_u64(out, event.thread_id);
    put_u32(out, event.process_id);
    put_u64(out, event.start_ns);
    put_u64(out, event.duration_ns);
    put_u32(out, event.depth);
    put_opt_str(out, Some(&event.name));
    put_opt_str(out, event.thread_name.as_deref());
    put_opt_str(out, event.parent_name.as_deref());
    put_opt_str(out, event.location.as_deref());
    put_opt_str(out, event.metadata.as_deref());
    put_opt_str(out, event.track_name.as_deref());
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Some(head)
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn opt_str(&mut self) -> Option<Option<String>> {
        let len = self.u32()?;
        if len == u32::MAX {
            return Some(None);
        }
        Some(Some(
            String::from_utf8_lossy(self.take(len as usize)?).into_owned(),
        ))
    }
}

fn decode_event(bytes: &[u8]) -> Option<ProfileEvent> {
    let mut r = Reader(bytes);
    let scope_id = r.u64()?;
    let parent = r.u64()?;
    let thread_id = r.u64()?;
    let process_id = r.u32()?;
    let start_ns = r.u64()?;
    let duration_ns = r.u64()?;
    let depth = r.u32()?;
    Some(ProfileEvent {
        scope_id,
        parent_scope_id: parent.checked_sub(1),
        thread_id,
        process_id,
        start_ns,
        duration_ns,
        depth,
        name: r.opt_str()??,
        thread_name: r.opt_str()?,
        parent_name: r.opt_str()?,
        location: r.opt_str()?,
        metadata: r.opt_str()?,
        track_name: r.opt_str()?,
    })
}

// ---- the ring --------------------------------------------------------------------

impl RegionImpl for Region {
    fn header(&self) -> &Header {
        // SAFETY: the mapping is at least HEADER_SIZE bytes, page aligned.
        unsafe { &*(self.ptr as *const Header) }
    }

    fn ring(&self) -> *mut u8 {
        // SAFETY: the ring follows the header inside the mapping.
        unsafe { self.ptr.add(HEADER_SIZE) }
    }

    /// Copy `bytes` into the ring at byte position `pos`, wrapping.
    fn copy_in(&self, pos: u64, bytes: &[u8]) {
        let cap = self.ring_capacity as usize;
        let off = (pos % self.ring_capacity) as usize;
        let first = bytes.len().min(cap - off);
        // SAFETY: both ranges lie inside the ring; the producer owns
        // [write_pos, read_pos + capacity).
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ring().add(off), first);
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr().add(first),
                self.ring(),
                bytes.len() - first,
            );
        }
    }

    /// Copy `out.len()` bytes out of the ring from byte position `pos`.
    fn copy_out(&self, pos: u64, out: &mut [u8]) {
        let cap = self.ring_capacity as usize;
        let off = (pos % self.ring_capacity) as usize;
        let first = out.len().min(cap - off);
        // SAFETY: the consumer owns [read_pos, write_pos).
        unsafe {
            std::ptr::copy_nonoverlapping(self.ring().add(off), out.as_mut_ptr(), first);
            std::ptr::copy_nonoverlapping(
                self.ring(),
                out.as_mut_ptr().add(first),
                out.len() - first,
            );
        }
    }

    /// Producer: append one record. `false` (and counted as dropped) when
    /// the ring has no room.
    fn push(&self, record: &[u8]) -> bool {
        let header = self.header();
        let needed = 4 + record.len() as u64;
        let write = header.write_pos.0.load(Ordering::Relaxed);
        let read = header.read_pos.0.load(Ordering::Acquire);
        if needed > self.ring_capacity / 4 || write - read + needed > self.ring_capacity {
            header.dropped.0.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        self.copy_in(write, &(record.len() as u32).to_le_bytes());
        self.copy_in(write + 4, record);
        header.write_pos.0.store(write + needed, Ordering::Release);
        true
    }
}

fn open_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).open(path)
}

fn validate(map: &[u8]) -> io::Result<&Header> {
    if map.len() < HEADER_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a profiling target",
        ));
    }
    // SAFETY: the mapping holds at least a header; only atomics are read
    // before the magic check.
    let header = unsafe { &*(map.as_ptr() as *const Header) };
    if header.magic.load(Ordering::Acquire) != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a profiling target (yet)",
        ));
    }
    if header.version != VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("profiling target version {}", header.version),
        ));
    }
    // Every copy out of the ring divides by the capacity and indexes with
    // it, so a header another process wrote has to be sane before any of
    // that runs.
    if header.ring_capacity == 0 || header.ring_capacity > MAX_RING_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("profiling target ring size {}", header.ring_capacity),
        ));
    }
    if (map.len() as u64) < HEADER_SIZE as u64 + header.ring_capacity {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated profiling target",
        ));
    }
    Ok(header)
}

// ---- the publishing side ---------------------------------------------------------

impl PublisherImpl for Publisher {
    /// The body of `Drop`.
    fn finish(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

fn std_thread(name: &str, work: ThreadWork) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(work)
}

/// What `publish_process` published: the process's one publisher.
fn published() -> &'static OnceLock<Option<Publisher>> {
    static PUBLISHER: OnceLock<Option<Publisher>> = OnceLock::new();
    &PUBLISHER
}

/// Creates and maps this process's target file in `dir` with a ring of
/// `ring_bytes`: `serve_in` up to starting the publisher's thread.
fn create_target(
    dir: &Path,
    description: TargetDescription,
    ring_bytes: usize,
) -> io::Result<(MmapMut, Region, PathBuf)> {
    std::fs::create_dir_all(dir)?;
    let pid = std::process::id();
    let path = dir.join(format!("{pid}.pprof"));
    let ring_capacity = ring_bytes.max(4096) as u64;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)?;
    file.set_len(HEADER_SIZE as u64 + ring_capacity)?;
    // SAFETY: the file is ours; other processes only map it, and every
    // shared access goes through the header atomics and the SPSC ring.
    let mut map = unsafe { MmapMut::map_mut(&file)? };
    {
        // SAFETY: freshly created, zero-filled, and not yet published (the
        // magic is still 0), so no reader looks at these fields yet.
        let header = unsafe { &mut *(map.as_mut_ptr() as *mut Header) };
        header.version = VERSION;
        header.pid = pid;
        header.started_unix_ms = now_unix_ms();
        header.ring_capacity = ring_capacity;
        header.kind_len = copy_str(&mut header.kind, &description.kind);
        header.name_len = copy_str(&mut header.name, &description.name);
        header.project_len = copy_str(&mut header.project, &description.project);
        header
            .heartbeat_unix_ms
            .0
            .store(now_unix_ms(), Ordering::Relaxed);
        header.magic.store(MAGIC, Ordering::Release);
    }
    let region = Region {
        ptr: map.as_mut_ptr(),
        ring_capacity,
    };
    Ok((map, region, path))
}

fn publish_loop(region: &Region, stop: &AtomicBool) {
    let header = region.header();
    let profiler = init_profiler();
    let mut recording = false;
    let mut batch = Vec::new();
    let mut other = Vec::new();
    let mut record = Vec::new();
    let mut body = Vec::new();
    let mut dropped_seen = 0u64;
    let mut last_drain_ns = crate::records::now_ns();
    while !stop.load(Ordering::Acquire) {
        header
            .heartbeat_unix_ms
            .0
            .store(now_unix_ms(), Ordering::Relaxed);
        let control = header.control.load(Ordering::Acquire);
        let want = control & CONTROL_RECORD != 0;
        if recording && !want {
            // What closed before the viewer asked to stop still goes out.
            stream(
                profiler,
                region,
                &mut batch,
                &mut other,
                &mut record,
                &mut body,
                &mut dropped_seen,
                &mut last_drain_ns,
            );
        }
        if want != recording {
            // Edge-triggered: a process that also profiles itself locally
            // (the editor) is only affected when a viewer starts or stops.
            if want {
                ProfilerImpl::clear(profiler);
                ProfilerImpl::enable(profiler);
            } else {
                ProfilerImpl::disable(profiler);
            }
            crate::options::set_uncap_frame_rate(want && control & CONTROL_UNCAP != 0);
            profiling_api::records::set_memory_capture(want && control & CONTROL_MEMORY != 0);
            dropped_seen = profiler.dropped_event_count();
            last_drain_ns = crate::records::now_ns();
            if want {
                profiling_api::records::submit_declarations();
            }
            recording = want;
            header.recording.store(u32::from(want), Ordering::Release);
        }
        if recording {
            stream(
                profiler,
                region,
                &mut batch,
                &mut other,
                &mut record,
                &mut body,
                &mut dropped_seen,
                &mut last_drain_ns,
            );
        }
        std::thread::sleep(if recording { RECORDING_POLL } else { IDLE_POLL });
    }
    if recording {
        ProfilerImpl::disable(profiler);
        crate::options::set_uncap_frame_rate(false);
        profiling_api::records::set_memory_capture(false);
    }
    header.recording.store(0, Ordering::Release);
}

/// Move what is waiting in the profiler into the ring.
#[allow(clippy::too_many_arguments)] // the publisher loop's buffers, kept across passes
fn stream(
    profiler: &Profiler,
    region: &Region,
    batch: &mut Vec<ProfileEvent>,
    other: &mut Vec<Record>,
    record: &mut Vec<u8>,
    body: &mut Vec<u8>,
    dropped_seen: &mut u64,
    last_drain_ns: &mut u64,
) {
    ProfilerImpl::drain_pending(profiler, batch);
    for event in batch.drain(..) {
        encode_event(&event, body);
        record.clear();
        record.push(TAG_EVENT);
        record.extend_from_slice(body);
        region.push(record);
    }
    profiling_api::records::drain_records(other);
    // What the producer queue itself refused is lost data too.
    let dropped = profiler.dropped_event_count();
    let now = crate::records::now_ns();
    if dropped > *dropped_seen {
        other.push(Record::Gap(GapRecord {
            start_ns: *last_drain_ns,
            end_ns: now,
            process_id: profiler.get_process_id(),
            lost: dropped - *dropped_seen,
            what: "producer queue full".into(),
        }));
        *dropped_seen = dropped;
    }
    *last_drain_ns = now;
    for item in other.drain(..) {
        record.clear();
        remote_records::encode(&item, record);
        region.push(record);
    }
}

// ---- the viewing side --------------------------------------------------------------

impl TargetInfoImpl for TargetInfo {
    fn responsive(&self) -> bool {
        self.heartbeat_age_ms <= STALE_AFTER_MS
    }

    fn is_current_process(&self) -> bool {
        self.pid == std::process::id()
    }
}

fn describe(path: &Path) -> io::Result<TargetInfo> {
    let file = File::open(path)?;
    // SAFETY: read-only mapping; fields are read after the magic check.
    let map = unsafe { Mmap::map(&file)? };
    let header = validate(&map)?;
    let viewer = header.viewer.load(Ordering::Acquire);
    Ok(TargetInfo {
        path: path.to_owned(),
        pid: header.pid,
        kind: read_str(&header.kind, header.kind_len),
        name: read_str(&header.name, header.name_len),
        project: read_str(&header.project, header.project_len),
        started_unix_ms: header.started_unix_ms,
        heartbeat_age_ms: now_unix_ms()
            .saturating_sub(header.heartbeat_unix_ms.0.load(Ordering::Relaxed)),
        recording: header.recording.load(Ordering::Acquire) != 0,
        viewer_pid: (viewer != 0).then_some((viewer >> 32) as u32),
    })
}

/// Whether process `pid` still exists (best effort; `true` when unknown).
fn process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only checks for existence and permission.
        let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
        result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// Whether a target that stopped heartbeating belongs to a process that
/// exited. Unix asks the OS about the pid. Windows cannot delete a file
/// some process still maps, so deleting it is the test: it only succeeds
/// for a leftover (the caller's own open connections aside).
fn is_leftover(info: &TargetInfo) -> bool {
    if cfg!(unix) {
        !process_alive(info.pid)
    } else {
        std::fs::remove_file(&info.path).is_ok()
    }
}

fn list_targets() -> Vec<TargetInfo> {
    list_targets_in(&default_dir())
}

fn list_targets_in(dir: &Path) -> Vec<TargetInfo> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut targets: Vec<TargetInfo> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "pprof"))
        .filter_map(|path| match describe(&path) {
            Ok(info) if !TargetInfoImpl::responsive(&info) && is_leftover(&info) => {
                let _ = std::fs::remove_file(&path);
                None
            }
            Ok(info) => Some(info),
            Err(_) => {
                // Unreadable. On Windows a live target's file cannot be
                // deleted, so this only ever removes leftovers.
                if !cfg!(unix) {
                    let _ = std::fs::remove_file(&path);
                }
                None
            }
        })
        .collect();
    targets.sort_by_key(|target| std::cmp::Reverse(target.started_unix_ms));
    targets
}

fn next_viewer_token() -> u64 {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    (u64::from(std::process::id()) << 32) | u64::from(NEXT.fetch_add(1, Ordering::Relaxed))
}

impl TargetConnectionImpl for TargetConnection {
    fn open(path: &Path) -> io::Result<Self> {
        let file = open_file(path)?;
        // SAFETY: shared mapping; see `Region`.
        let mut map = unsafe { MmapMut::map_mut(&file)? };
        let (pid, ring_capacity) = {
            let header = validate(&map)?;
            (header.pid, header.ring_capacity)
        };
        let region = Region {
            ptr: map.as_mut_ptr(),
            ring_capacity,
        };
        Ok(Self {
            region,
            _map: map,
            pid,
            token: next_viewer_token(),
            owns_control: false,
            scratch: Vec::new(),
            memory_capture: false,
        })
    }

    fn heartbeat_age_ms(&self) -> u64 {
        now_unix_ms().saturating_sub(
            self.region
                .header()
                .heartbeat_unix_ms
                .0
                .load(Ordering::Relaxed),
        )
    }

    fn is_streaming(&self) -> bool {
        self.region.header().recording.load(Ordering::Acquire) != 0
    }

    fn dropped(&self) -> u64 {
        self.region.header().dropped.0.load(Ordering::Relaxed)
    }

    fn start_recording(&mut self, uncap_frame_rate: bool) -> Result<(), String> {
        let header = self.region.header();
        let mut owner = header.viewer.load(Ordering::Acquire);
        loop {
            // A viewer that died without releasing the target is taken over.
            if owner != 0 && owner != self.token && process_alive((owner >> 32) as u32) {
                return Err(format!(
                    "process {} is already recording this target",
                    owner >> 32
                ));
            }
            match header.viewer.compare_exchange(
                owner,
                self.token,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(current) => owner = current,
            }
        }
        self.owns_control = true;
        // Skip anything a previous session left in the ring.
        let write = header.write_pos.0.load(Ordering::Acquire);
        header.read_pos.0.store(write, Ordering::Release);
        let mut control = CONTROL_RECORD | if uncap_frame_rate { CONTROL_UNCAP } else { 0 };
        if self.memory_capture {
            control |= CONTROL_MEMORY;
        }
        header.control.store(control, Ordering::Release);
        Ok(())
    }

    fn stop_recording(&mut self) {
        if !self.owns_control {
            return;
        }
        let header = self.region.header();
        header.control.store(0, Ordering::Release);
        let _ = header
            .viewer
            .compare_exchange(self.token, 0, Ordering::AcqRel, Ordering::Acquire);
        self.owns_control = false;
    }

    fn read_events(&mut self, out: &mut Vec<ProfileEvent>) -> usize {
        let mut records = Vec::new();
        TargetConnectionImpl::read_batch(self, out, &mut records)
    }

    fn request_memory_capture(&mut self, on: bool) {
        self.memory_capture = on;
    }

    fn read_batch(&mut self, out: &mut Vec<ProfileEvent>, records: &mut Vec<Record>) -> usize {
        let header = self.region.header();
        let write = header.write_pos.0.load(Ordering::Acquire);
        let mut read = header.read_pos.0.load(Ordering::Relaxed);
        let cap = header.ring_capacity;
        // The positions are another process's. A write position behind the
        // read position, or further ahead than the ring holds, is not this
        // consumer's state (the file was re-created under a reused pid, or
        // torn): resynchronise rather than underflow or read past the ring.
        if write < read || write - read > cap {
            header.read_pos.0.store(write, Ordering::Release);
            return 0;
        }
        let before = out.len();
        while write - read >= 4 {
            let mut len = [0u8; 4];
            self.region.copy_out(read, &mut len);
            let len = u32::from_le_bytes(len) as u64;
            if len > cap - 4 {
                // No record this ring could hold: corrupt. Skip to the
                // producer's position instead of copying past the mapping.
                read = write;
                break;
            }
            if write - read < 4 + len {
                break;
            }
            self.scratch.resize(len as usize, 0);
            self.region.copy_out(read + 4, &mut self.scratch);
            match self.scratch.first() {
                Some(&TAG_EVENT) => {
                    if let Some(event) = decode_event(&self.scratch[1..]) {
                        out.push(event);
                    }
                }
                Some(_) => {
                    if let Some(record) = remote_records::decode(&self.scratch) {
                        records.push(record);
                    }
                }
                None => {}
            }
            read += 4 + len;
        }
        header.read_pos.0.store(read, Ordering::Release);
        out.len() - before
    }

    /// The body of `Drop`.
    fn finish(&mut self) {
        TargetConnectionImpl::stop_recording(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(i: u64) -> ProfileEvent {
        ProfileEvent {
            scope_id: i,
            parent_scope_id: i.is_multiple_of(2).then_some(i / 2),
            name: format!("scope-{i}"),
            thread_id: 7,
            thread_name: Some("worker ✓".into()),
            process_id: 42,
            parent_name: None,
            start_ns: 1_000 + i,
            duration_ns: 10 * i,
            depth: (i % 5) as u32,
            location: Some("file.rs:1".into()),
            metadata: None,
            track_name: Some("gpu".into()),
        }
    }

    #[test]
    fn events_round_trip() {
        let mut buf = Vec::new();
        for i in 0..10 {
            let e = event(i);
            encode_event(&e, &mut buf);
            let d = decode_event(&buf).unwrap();
            assert_eq!(
                (
                    d.scope_id,
                    d.parent_scope_id,
                    d.name,
                    d.thread_name,
                    d.start_ns,
                    d.duration_ns,
                    d.depth,
                    d.location,
                    d.metadata,
                    d.track_name
                ),
                (
                    e.scope_id,
                    e.parent_scope_id,
                    e.name,
                    e.thread_name,
                    e.start_ns,
                    e.duration_ns,
                    e.depth,
                    e.location,
                    e.metadata,
                    e.track_name
                )
            );
        }
        assert!(
            decode_event(&buf[..buf.len() - 1]).is_none(),
            "truncated records are rejected"
        );
    }

    #[test]
    fn the_ring_wraps_and_drops_instead_of_blocking() {
        let dir = tempfile_dir("ring");
        // A second mapping of the same file stands in for another process.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(dir.join("r.pprof"))
            .unwrap();
        let cap = 4096u64;
        file.set_len(HEADER_SIZE as u64 + cap).unwrap();
        // SAFETY: the file is private to this test; the other mappings of it are
        // below and reach it only through the header atomics and the SPSC ring.
        let mut producer_map = unsafe { MmapMut::map_mut(&file).unwrap() };
        let producer = Region {
            ptr: producer_map.as_mut_ptr(),
            ring_capacity: cap,
        };
        // SAFETY: the mapping is `HEADER_SIZE + cap` bytes, page aligned, and no
        // other thread is using it yet.
        unsafe { &mut *(producer_map.as_mut_ptr() as *mut Header) }.ring_capacity = cap;
        // SAFETY: as for `producer_map`.
        let mut consumer_map = unsafe { MmapMut::map_mut(&file).unwrap() };
        let consumer = TargetConnection {
            region: Region {
                ptr: consumer_map.as_mut_ptr(),
                ring_capacity: cap,
            },
            // SAFETY: as for `producer_map`.
            _map: unsafe { MmapMut::map_mut(&file).unwrap() },
            pid: 0,
            token: 0,
            owns_control: false,
            scratch: Vec::new(),
            memory_capture: false,
        };
        let mut consumer = consumer;
        let mut buf = Vec::new();
        let mut next = 0u64;
        let mut seen = Vec::new();
        // Many laps around a 4 KiB ring.
        for _ in 0..200 {
            for _ in 0..7 {
                encode_event(&event(next), &mut buf);
                buf.insert(0, TAG_EVENT);
                assert!(producer.push(&buf));
                next += 1;
            }
            consumer.read_events(&mut seen);
        }
        assert_eq!(seen.len() as u64, next);
        assert!(seen
            .iter()
            .enumerate()
            .all(|(i, e)| e.scope_id == i as u64 && e.name == format!("scope-{i}")));
        // Fill without reading: pushes fail and are counted, never block.
        let mut refused = 0;
        for i in 0..1000 {
            encode_event(&event(i), &mut buf);
            buf.insert(0, TAG_EVENT);
            if !producer.push(&buf) {
                refused += 1;
            }
        }
        assert!(refused > 900);
        assert_eq!(consumer.dropped(), refused);
        drop(consumer_map);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn tempfile_dir(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pulsar-profiler-unit-{test}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
