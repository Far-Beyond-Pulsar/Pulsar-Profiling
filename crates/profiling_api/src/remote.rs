//! Cross-process profiling: a profiled process publishes its instrumentation
//! events through shared memory, and a viewer in another process (the
//! editor's profiler) discovers it and pulls them without locks.
//!
//! # Layout
//!
//! Each profilable process maps one file, `<dir>/<pid>.pprof` (see
//! [`default_dir`]; `/dev/shm` on Linux, so it never touches a disk; the
//! temp directory on Windows and macOS, where the mapped pages stay in the
//! page cache):
//!
//! - a [`HEADER_SIZE`] header: magic, version, pid, kind, name, project,
//!   start time, a heartbeat, the control word the viewer writes, and the
//!   ring positions;
//! - a byte ring of `ring_capacity` bytes holding length-prefixed encoded
//!   [`ProfileEvent`]s.
//!
//! # Lock-free, end to end
//!
//! Instrumented threads never touch shared memory: `profile_scope!` pushes
//! onto the in-process lock-free queue exactly as before. One publisher
//! thread per target drains that queue into the ring (the single producer)
//! and the viewer reads it (the single consumer). Positions are monotonic
//! byte counters; the producer publishes with a release store of
//! `write_pos` after copying a record in, the consumer frees space with a
//! release store of `read_pos` after copying it out. A full ring drops the
//! record and counts it in `dropped`: the profiled process never waits.
//!
//! # Control
//!
//! Nothing is recorded until a viewer asks. The viewer claims the target
//! (`viewer_pid`), skips anything left in the ring and sets
//! [`CONTROL_RECORD`]; the publisher sees the change, clears and enables
//! the in-process profiler and starts streaming. Clearing the bit disables
//! it again. Until then the publisher only refreshes its heartbeat.
//!
//! # Platforms
//!
//! Windows, macOS and Linux alike: a file mapping (`memmap2`) shared by
//! both processes, plain atomics for the header and ring positions (both
//! processes run on the same machine, so the same layout and memory
//! model), and file listing for discovery. Only two things differ per
//! platform: the directory ([`default_dir`]) and how a target left behind
//! by a crashed process is recognised (`is_leftover`).
//!
//! # Opting in
//!
//! A game publishes only when started with [`ARG_FLAG`] or with
//! [`ENV_FLAG`] set ([`requested`]); the editor launches games with the
//! variable set.
//!
//! # The publisher's thread
//!
//! The caller starts it: every function that publishes takes a spawner
//! ([`SpawnThread`]), the way rayon's `ThreadPoolBuilder::spawn_handler`
//! does, so a host with its own thread registry lists the thread there.
//! [`std_thread`] starts a plain named thread.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;

use memmap2::MmapMut;

use crate::boundary::api;
use crate::events::ProfileEvent;

/// Environment variable that makes a process publish itself for profiling.
pub const ENV_FLAG: &str = "PULSAR_PROFILE";
/// Command-line flag with the same effect.
pub const ARG_FLAG: &str = "--pulsar-profile";
/// Overrides [`default_dir`].
pub const DIR_ENV: &str = "PULSAR_PROFILER_DIR";

/// Bytes reserved for the header; the ring starts here.
pub const HEADER_SIZE: usize = 4096;
/// Ring size of a target made by [`serve`]: at ~100 bytes an event, a few
/// hundred thousand events of slack between two viewer reads.
pub const DEFAULT_RING_BYTES: usize = 32 << 20;
/// The largest ring a target file may claim. The consumer trusts the header
/// for its copies out of the mapping, so a claim past this (or zero) is a
/// corrupt or hostile file, not a target.
pub const MAX_RING_BYTES: u64 = 1 << 32;
/// A target whose heartbeat is older than this is listed as not responding.
pub const STALE_AFTER_MS: u64 = 2_000;

/// Viewer control bit: stream events.
pub const CONTROL_RECORD: u32 = 1;
/// Viewer control bit: lift the target's frame-rate cap while recording
/// (see [`crate::set_uncap_frame_rate`]).
pub const CONTROL_UNCAP: u32 = 2;
/// Viewer control bit: capture per-frame video memory while recording
/// (see [`crate::memory_capture`]).
pub const CONTROL_MEMORY: u32 = 4;

/// A mapped target file, here for [`TargetConnection`]'s layout.
#[doc(hidden)]
pub struct Region {
    pub ptr: *mut u8,
    pub ring_capacity: u64,
}

// SAFETY: `ptr` points into a mapping that outlives the `Region` (the owner
// keeps the map alongside it), and the region is only accessed through
// atomics in the header and through the SPSC protocol for the ring (disjoint
// byte ranges per side), so moving it to another thread is sound.
unsafe impl Send for Region {}
// SAFETY: as for `Send`: concurrent `&Region` use touches shared bytes only
// through the header atomics, and the ring through the SPSC protocol.
unsafe impl Sync for Region {}

/// What a target says about itself.
#[derive(Clone, Debug)]
pub struct TargetDescription {
    /// `"editor"`, `"game"`, ...
    pub kind: String,
    pub name: String,
    pub project: String,
}

/// A running publisher. Dropping it stops the thread and removes the file.
pub struct Publisher {
    #[doc(hidden)]
    pub stop: Arc<AtomicBool>,
    #[doc(hidden)]
    pub thread: Option<JoinHandle<()>>,
    #[doc(hidden)]
    pub path: PathBuf,
}

impl Publisher {
    /// The file other processes discover this target by.
    #[inline]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

pulsar_boundary::boundary! {
    /// The implementation's functions for [`Publisher`].
    pub struct PublisherApi via (api().publisher);
    impl Publisher {
        #[doc(hidden)]
        pub fn finish(&mut self);
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Name of the publisher's thread, as passed to the [`SpawnThread`].
pub const PUBLISHER_THREAD: &str = "pulsar-profiler-publisher";

/// The work a publisher's thread runs.
pub type ThreadWork = Box<dyn FnOnce() + Send + 'static>;

/// Starts the publisher's thread: `(name, work)`, returning its handle.
pub trait SpawnThread: FnOnce(&str, ThreadWork) -> io::Result<JoinHandle<()>> {}
impl<F: FnOnce(&str, ThreadWork) -> io::Result<JoinHandle<()>>> SpawnThread for F {}

/// Publish this process for profiling in [`default_dir`].
pub fn serve(description: TargetDescription, spawn: impl SpawnThread) -> io::Result<Publisher> {
    serve_in(&default_dir(), description, DEFAULT_RING_BYTES, spawn)
}

/// Publish this process in [`default_dir`] for the rest of its life (once;
/// later calls return the first outcome and do not call `spawn`). Returns
/// whether it is published.
pub fn publish_process(description: TargetDescription, spawn: impl SpawnThread) -> bool {
    published()
        .get_or_init(|| match serve(description, spawn) {
            Ok(publisher) => Some(publisher),
            Err(error) => {
                eprintln!("pulsar profiler: could not publish this process: {error}");
                None
            }
        })
        .is_some()
}

/// Publish this process in `dir` with a ring of `ring_bytes`; `spawn` starts
/// the publisher's thread.
pub fn serve_in(
    dir: &Path,
    description: TargetDescription,
    ring_bytes: usize,
    spawn: impl SpawnThread,
) -> io::Result<Publisher> {
    let (map, region, path) = create_target(dir, description, ring_bytes)?;
    let stop = Arc::new(AtomicBool::new(false));
    let thread = spawn(
        PUBLISHER_THREAD,
        Box::new({
            let stop = Arc::clone(&stop);
            move || {
                // The mapping lives as long as the thread uses it.
                let _map = map;
                publish_loop(&region, &stop);
            }
        }),
    )?;
    Ok(Publisher {
        stop,
        thread: Some(thread),
        path,
    })
}

/// A profilable process found by [`list_targets`].
#[derive(Clone, Debug)]
pub struct TargetInfo {
    pub path: PathBuf,
    pub pid: u32,
    pub kind: String,
    pub name: String,
    pub project: String,
    pub started_unix_ms: u64,
    /// Milliseconds since the target's last heartbeat.
    pub heartbeat_age_ms: u64,
    /// The target is streaming to a viewer.
    pub recording: bool,
    /// The viewer that controls it, if any.
    pub viewer_pid: Option<u32>,
}

pulsar_boundary::boundary! {
    /// The implementation's functions for [`TargetInfo`].
    pub struct TargetInfoApi via (api().target_info);
    impl TargetInfo {
        /// The target's publisher is alive (recent heartbeat).
        pub fn responsive(&self) -> bool;
        /// This is the calling process.
        pub fn is_current_process(&self) -> bool;
    }
}

/// A viewer's connection to one target.
pub struct TargetConnection {
    #[doc(hidden)]
    pub region: Region,
    #[doc(hidden)]
    pub _map: MmapMut,
    #[doc(hidden)]
    pub pid: u32,
    /// This connection's viewer token (see `Header::viewer`).
    #[doc(hidden)]
    pub token: u64,
    #[doc(hidden)]
    pub owns_control: bool,
    #[doc(hidden)]
    pub scratch: Vec<u8>,
    #[doc(hidden)]
    pub memory_capture: bool,
}

impl TargetConnection {
    #[inline]
    pub fn pid(&self) -> u32 {
        self.pid
    }
}

pulsar_boundary::boundary! {
    /// The implementation's functions for [`TargetConnection`].
    pub struct TargetConnectionApi via (api().target_connection);
    impl TargetConnection {
        /// Map the target at `path`.
        pub fn open(path: &Path) -> io::Result<TargetConnection>;
        /// Milliseconds since the target's last heartbeat.
        pub fn heartbeat_age_ms(&self) -> u64;
        /// The target acknowledged recording (it is streaming).
        pub fn is_streaming(&self) -> bool;
        /// Records the target dropped because the ring was full.
        pub fn dropped(&self) -> u64;
        /// Claim the target and ask it to stream. Fails if another live viewer
        /// controls it.
        pub fn start_recording(&mut self, uncap_frame_rate: bool) -> Result<(), String>;
        /// Ask the target to stop streaming and release it.
        pub fn stop_recording(&mut self);
        /// Append every event published since the last call to `out`; returns
        /// how many.
        pub fn read_events(&mut self, out: &mut Vec<ProfileEvent>) -> usize;
        /// [`Self::read_events`] that also appends the other records.
        pub fn read_batch(&mut self, events: &mut Vec<ProfileEvent>, records: &mut Vec<crate::records::Record>) -> usize;
        /// Ask the target to capture video memory per frame; call before
        /// [`Self::start_recording`].
        pub fn request_memory_capture(&mut self, on: bool);
        #[doc(hidden)]
        pub fn finish(&mut self);
    }
}

impl Drop for TargetConnection {
    fn drop(&mut self) {
        self.finish();
    }
}

pulsar_boundary::boundary! {
    /// The implementation's free functions of this module.
    pub struct RemoteApi via (api().remote);
    free {
        /// Where targets publish: [`DIR_ENV`] if set, else `/dev/shm/pulsar-profiler`
        /// where that exists, else `<temp>/pulsar-profiler`.
        pub fn default_dir() -> PathBuf;
        /// Whether this process was asked to publish itself ([`ENV_FLAG`] set to
        /// anything but `0`, or [`ARG_FLAG`] on the command line).
        pub fn requested() -> bool;
        /// Encode `event` into `out` (cleared first).
        pub fn encode_event(event: &ProfileEvent, out: &mut Vec<u8>);
        /// Decode one event encoded by [`encode_event`]. `None` if malformed.
        pub fn decode_event(bytes: &[u8]) -> Option<ProfileEvent>;
        /// A [`SpawnThread`] that starts a plain std thread with that name.
        pub fn std_thread(name: &str, work: ThreadWork) -> io::Result<JoinHandle<()>>;
        /// Every profilable process in [`default_dir`], newest first.
        pub fn list_targets() -> Vec<TargetInfo>;
        /// Every profilable process in `dir`, newest first. Files left behind by
        /// processes that exited are removed.
        pub fn list_targets_in(dir: &Path) -> Vec<TargetInfo>;
        #[doc(hidden)]
        pub fn published() -> &'static OnceLock<Option<Publisher>>;
        #[doc(hidden)]
        pub fn create_target(dir: &Path, description: TargetDescription, ring_bytes: usize) -> io::Result<(MmapMut, Region, PathBuf)>;
        #[doc(hidden)]
        pub fn publish_loop(region: &Region, stop: &AtomicBool);
    }
}
