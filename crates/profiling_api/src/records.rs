//! What a recording holds besides finished scopes: frame marks per stream,
//! memory samples and allocations, links between scopes, headset timings,
//! producer-reported counters and the places where data was lost.
//!
//! Producers submit them with the functions here; they travel through the
//! in-process queue and the shared-memory ring beside the scope events. Every
//! record carries wall-clock nanoseconds since the Unix epoch, the clock scope
//! events use.

use serde::{Deserialize, Serialize};

use crate::boundary::api;

/// One finished frame of a named stream (`"Viewport"`, `"Game"`, `"Headset"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameMark {
    pub stream: String,
    /// When the frame started (the mark is submitted when it ends).
    pub start_ns: u64,
    pub duration_ns: u64,
    pub thread_id: u64,
    pub process_id: u32,
}

/// The GPU work done for one frame of a stream, reported when its timestamps
/// are read back (after the frame's [`FrameMark`]). It belongs to the frame of
/// `stream` that was running at `submitted_ns`, whose bounds then cover it.
/// Several (one per view) may name one frame. Report only measured times: an
/// estimated placement would bound the frame wrongly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameGpuWork {
    pub stream: String,
    pub process_id: u32,
    /// When the CPU submitted the work, inside the frame it was recorded for.
    pub submitted_ns: u64,
    /// When the GPU began and ended it, on the recording's clock.
    pub start_ns: u64,
    pub end_ns: u64,
}

/// Memory totals at one moment. A field a producer cannot read is `None`
/// (never zero): a viewer keeps the last known value of each field.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MemorySample {
    pub t_ns: u64,
    pub process_id: u32,
    /// Video memory covered by live allocations.
    pub video_allocated: Option<u64>,
    /// Video memory the driver blocks hold (allocated plus free space).
    pub video_reserved: Option<u64>,
    /// The process's private committed bytes (not its heap, not its working set).
    pub process_private: Option<u64>,
    /// Allocated video bytes by owner path. Empty when this sample does not
    /// report owners.
    pub owners: Vec<(String, u64)>,
}

/// One video allocation appearing or going away. `Baseline` records describe
/// what was already live when the recording started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AllocKind {
    Baseline,
    Alloc,
    Free,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocRecord {
    pub t_ns: u64,
    pub process_id: u32,
    pub kind: AllocKind,
    /// Identifies the allocation within the recording: a `Free` names the id
    /// its `Alloc` or `Baseline` used.
    pub id: u64,
    pub size: u64,
    pub owner: String,
    pub label: String,
}

/// A link the producer knows: `from` made `to` possible (a submission, a
/// signal and its wait). Unlike a parent, it says nothing about nesting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkRecord {
    pub t_ns: u64,
    pub process_id: u32,
    pub from_scope: u64,
    pub to_scope: u64,
    pub label: String,
}

/// What the OpenXR (or other headset) runtime said about one headset frame.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadsetFrame {
    /// When `xrWaitFrame` returned.
    pub t_ns: u64,
    pub process_id: u32,
    /// The runtime's predicted display time, converted to this clock.
    pub predicted_display_ns: u64,
    /// The runtime's predicted display period.
    pub predicted_period_ns: u64,
    /// `XrFrameState::shouldRender`.
    pub should_render: bool,
}

/// A value a producer or runtime reports over time (compositor GPU time, link
/// latency...). Shown only when a recording has it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CounterRecord {
    pub t_ns: u64,
    pub process_id: u32,
    pub name: String,
    pub value: f64,
    pub unit: String,
}

/// Data that was lost: a viewer must show it, never draw it as "nothing
/// happened".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GapRecord {
    pub start_ns: u64,
    pub end_ns: u64,
    pub process_id: u32,
    /// How many records were lost (0 when only the interval is known).
    pub lost: u64,
    /// What was lost and why ("scopes: shared-memory ring full").
    pub what: String,
}

/// A name for a process, so lanes can be grouped by it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessRecord {
    pub process_id: u32,
    pub name: String,
}

/// What a scope is doing, as its producer says. A viewer that is not told
/// guesses from the name, and marks what it guessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScopeCategory {
    Work,
    /// Waiting for something paced from outside (a display, a headset
    /// runtime, input): idle time, not a problem by itself.
    IdleWait,
    /// Waiting for another part of the program (a lock, a fence, a gate).
    LockWait,
    /// A call into an external runtime or driver.
    Runtime,
    Rendering,
    Interface,
}

/// Facts about names, declared once ([`declare`]) and written into every
/// recording made afterwards, so they cost the hot path nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Declaration {
    /// Every scope named `name` is of `category`.
    Scope {
        name: String,
        category: ScopeCategory,
    },
    /// A frame stream's budget (a headset's refresh period, a game's target);
    /// 0 when the producer names the stream without one.
    Stream { stream: String, budget_ns: u64 },
    /// Each scope named `scope` is one frame of `stream`, for producers that
    /// do not call [`record_frame`] for it.
    FrameScope { scope: String, stream: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Record {
    Frame(FrameMark),
    Memory(MemorySample),
    Alloc(AllocRecord),
    Link(LinkRecord),
    Headset(HeadsetFrame),
    Counter(CounterRecord),
    Gap(GapRecord),
    Process(ProcessRecord),
    Declare(Declaration),
    FrameGpu(FrameGpuWork),
}

pulsar_boundary::boundary! {
    /// The implementation's functions of this module.
    pub struct RecordsApi via (api().records);
    free {
        /// Queue `record` while a recording runs; nothing otherwise.
        pub fn submit_record(record: Record);
        /// Move every pending record into `out`.
        pub fn drain_records(out: &mut Vec<Record>);
        /// A frame of `stream` lasting `duration_ms` ended just now on this
        /// thread. Also samples the process's private memory.
        pub fn record_frame(stream: &str, duration_ms: f32);
        /// The producer knows `from` made `to` possible.
        pub fn record_link(from_scope: u64, to_scope: u64, label: &str);
        /// The id of the scope now open on this thread, to link from.
        pub fn current_scope_id() -> Option<u64>;
        /// Wall-clock nanoseconds since the Unix epoch, the recording's clock.
        pub fn now_ns() -> u64;
        /// This process's private committed bytes, where the platform tells.
        pub fn process_private_bytes() -> Option<u64>;
        /// A recording asked for per-frame video memory (an option the viewer
        /// sets, like the frame-rate cap).
        pub fn set_memory_capture(on: bool);
        /// Declare a fact about a scope or frame stream. Kept for the life of
        /// the process and written into each recording; call it once, where
        /// the producer starts (not per scope or frame).
        pub fn declare(declaration: Declaration);
        /// Queue every declaration made so far (a recorder calls this when a
        /// recording starts).
        pub fn submit_declarations();
        pub fn memory_capture() -> bool;
    }
}
