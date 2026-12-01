//! What a recording holds, as the reader gives it, and how each block's
//! payload is encoded.

use crate::codec::{Corrupt, Dec, DecResult, Enc};

pub use profiling_api::records::{AllocKind, ScopeCategory};

/// A string of the recording's table. 0 is the empty string ("none").
pub type StrId = u32;

/// A lane: one process's thread, or one of its logical tracks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lane {
    pub process_id: u32,
    pub thread_id: u64,
    /// The logical track (`GPU`, `Input latency`), 0 for a plain thread.
    pub track_name: StrId,
    /// The thread's latest nickname, 0 when it never had one.
    pub name: StrId,
    /// The deepest nesting seen on the lane.
    pub max_depth: u32,
}

/// One nesting depth of one lane: the unit of storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Track {
    pub lane: u32,
    pub depth: u32,
}

/// One finished scope, as stored. Everything a [`profiling_api::ProfileEvent`]
/// holds (process, thread and depth come from its track).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    pub start_ns: u64,
    pub duration_ns: u64,
    /// Duration less the direct children on the same lane.
    pub self_ns: u64,
    pub scope_id: u64,
    /// 0 when it has no parent. May name a scope on another lane.
    pub parent_scope_id: u64,
    pub name: StrId,
    pub thread_name: StrId,
    pub parent_name: StrId,
    pub location: StrId,
    /// Index + 1 into the chunk's metadata strings; 0 for none.
    pub metadata: u32,
}

impl Row {
    #[inline]
    pub fn end_ns(&self) -> u64 {
        self.start_ns.saturating_add(self.duration_ns)
    }
}

/// A decoded raw chunk: rows in start order.
#[derive(Debug, Default)]
pub struct RawChunk {
    pub rows: Vec<Row>,
    /// The chunk's metadata strings (they are often unique per scope, so they
    /// stay out of the shared table).
    pub metadata: Vec<String>,
}

impl RawChunk {
    pub fn metadata_of(&self, row: &Row) -> Option<&str> {
        self.metadata
            .get(row.metadata.checked_sub(1)? as usize)
            .map(String::as_str)
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.rows.capacity() * std::mem::size_of::<Row>()
            + self
                .metadata
                .iter()
                .map(|m| m.capacity() + 24)
                .sum::<usize>()
    }

    pub(crate) fn encode(&self, e: &mut Enc) {
        let mut start = 0;
        let mut scope = 0;
        e.var(self.metadata.len() as u64);
        for m in &self.metadata {
            e.str(m);
        }
        e.var(self.rows.len() as u64);
        for r in &self.rows {
            e.delta(start, r.start_ns);
            start = r.start_ns;
            e.var(r.duration_ns);
            e.var(r.duration_ns.saturating_sub(r.self_ns));
            e.delta(scope, r.scope_id);
            scope = r.scope_id;
            if r.parent_scope_id == 0 {
                e.var(0);
            } else {
                // Nearby ids make a small number; shifted by one so 0 means none.
                let d = r.parent_scope_id.wrapping_sub(r.scope_id) as i64;
                e.var((((d << 1) ^ (d >> 63)) as u64).wrapping_add(1));
            }
            e.var(u64::from(r.name));
            e.var(u64::from(r.thread_name));
            e.var(u64::from(r.parent_name));
            e.var(u64::from(r.location));
            e.var(u64::from(r.metadata));
        }
    }

    pub(crate) fn decode(bytes: &[u8]) -> DecResult<Self> {
        let mut d = Dec::new(bytes);
        let n = d.count()?;
        let mut metadata = Vec::with_capacity(n);
        for _ in 0..n {
            metadata.push(d.str()?);
        }
        let n = d.count()?;
        let mut rows = Vec::with_capacity(n);
        let mut start = 0;
        let mut scope = 0;
        for _ in 0..n {
            start = d.delta(start)?;
            let duration_ns = d.var()?;
            let child = d.var()?;
            scope = d.delta(scope)?;
            let parent = match d.var()? {
                0 => 0,
                v => {
                    let v = v - 1;
                    let signed = ((v >> 1) as i64) ^ -((v & 1) as i64);
                    scope.wrapping_add(signed as u64)
                }
            };
            rows.push(Row {
                start_ns: start,
                duration_ns,
                self_ns: duration_ns.saturating_sub(child),
                scope_id: scope,
                parent_scope_id: parent,
                name: d.var32()?,
                thread_name: d.var32()?,
                parent_name: d.var32()?,
                location: d.var32()?,
                metadata: d.var32()?,
            });
        }
        Ok(Self { rows, metadata })
    }
}

/// Totals of one name over a set of scopes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NameAgg {
    pub name: StrId,
    pub calls: u64,
    pub total_ns: u64,
    pub self_ns: u64,
    pub min_ns: u64,
    pub max_ns: u64,
    /// Where the longest call starts, so a view can jump to it.
    pub max_start_ns: u64,
    pub max_scope_id: u64,
}

impl NameAgg {
    pub fn add_row(&mut self, r: &Row) {
        if self.calls == 0 || r.duration_ns < self.min_ns {
            self.min_ns = r.duration_ns;
        }
        self.calls += 1;
        self.total_ns += r.duration_ns;
        self.self_ns += r.self_ns;
        if r.duration_ns >= self.max_ns {
            self.max_ns = r.duration_ns;
            self.max_start_ns = r.start_ns;
            self.max_scope_id = r.scope_id;
        }
    }

    pub fn merge(&mut self, other: &NameAgg) {
        if other.calls > 0 && (self.calls == 0 || other.min_ns < self.min_ns) {
            self.min_ns = other.min_ns;
        }
        self.calls += other.calls;
        self.total_ns += other.total_ns;
        self.self_ns += other.self_ns;
        if other.max_ns >= self.max_ns {
            self.max_ns = other.max_ns;
            self.max_start_ns = other.max_start_ns;
            self.max_scope_id = other.max_scope_id;
        }
    }
}

pub(crate) fn encode_aggs(aggs: &[NameAgg], e: &mut Enc) {
    e.var(aggs.len() as u64);
    for a in aggs {
        e.var(u64::from(a.name));
        e.var(a.calls);
        e.var(a.total_ns);
        e.var(a.self_ns);
        e.var(a.min_ns);
        e.var(a.max_ns);
        e.var(a.max_start_ns);
        e.var(a.max_scope_id);
    }
}

pub(crate) fn decode_aggs(bytes: &[u8]) -> DecResult<Vec<NameAgg>> {
    let mut d = Dec::new(bytes);
    let n = d.count()?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(NameAgg {
            name: d.var32()?,
            calls: d.var()?,
            total_ns: d.var()?,
            self_ns: d.var()?,
            min_ns: d.var()?,
            max_ns: d.var()?,
            max_start_ns: d.var()?,
            max_scope_id: d.var()?,
        });
    }
    Ok(out)
}

/// A run of neighbouring spans of one track, merged for a level of detail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    pub start_ns: u64,
    pub end_ns: u64,
    /// The time its spans cover (the rest of the block is gaps).
    pub busy_ns: u64,
    pub count: u32,
    /// The longest member's name, duration and scope id.
    pub name: StrId,
    pub longest_ns: u64,
    pub longest_scope_id: u64,
}

pub(crate) fn encode_blocks(blocks: &[Block], e: &mut Enc) {
    e.var(blocks.len() as u64);
    let mut start = 0;
    let mut scope = 0;
    for b in blocks {
        e.delta(start, b.start_ns);
        start = b.start_ns;
        e.var(b.end_ns.saturating_sub(b.start_ns));
        e.var(b.busy_ns);
        e.var(u64::from(b.count));
        e.var(u64::from(b.name));
        e.var(b.longest_ns);
        e.delta(scope, b.longest_scope_id);
        scope = b.longest_scope_id;
    }
}

pub(crate) fn decode_blocks(bytes: &[u8]) -> DecResult<Vec<Block>> {
    let mut d = Dec::new(bytes);
    let n = d.count()?;
    let mut out = Vec::with_capacity(n);
    let mut start = 0;
    let mut scope = 0;
    for _ in 0..n {
        start = d.delta(start)?;
        let len = d.var()?;
        let busy_ns = d.var()?;
        let count = d.var32()?;
        let name = d.var32()?;
        let longest_ns = d.var()?;
        scope = d.delta(scope)?;
        out.push(Block {
            start_ns: start,
            end_ns: start.saturating_add(len),
            busy_ns,
            count,
            name,
            longest_ns,
            longest_scope_id: scope,
        });
    }
    Ok(out)
}

/// One frame of a stream: the CPU interval its producer marked, and the GPU
/// interval reported for it. With a pipelined renderer the GPU part ends after
/// the CPU part, often after later frames have begun.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Frame {
    /// The CPU part, as marked.
    pub start_ns: u64,
    pub duration_ns: u64,
    pub thread_id: u64,
    pub process_id: u32,
    /// The GPU work reported for the frame; both 0 when none was. Not part of
    /// the frame's own block: joined when the recording is opened.
    pub gpu_start_ns: u64,
    pub gpu_end_ns: u64,
}

impl Frame {
    /// Where the CPU part ends.
    #[inline]
    pub fn end_ns(&self) -> u64 {
        self.start_ns.saturating_add(self.duration_ns)
    }

    /// The GPU part, if one was reported.
    #[inline]
    pub fn gpu(&self) -> Option<(u64, u64)> {
        (self.gpu_end_ns > 0).then_some((self.gpu_start_ns, self.gpu_end_ns))
    }

    /// Where the frame's work begins, on either processor.
    #[inline]
    pub fn bounds_start_ns(&self) -> u64 {
        self.gpu()
            .map_or(self.start_ns, |(start, _)| start.min(self.start_ns))
    }

    /// Where the frame's work ends, on either processor.
    #[inline]
    pub fn bounds_end_ns(&self) -> u64 {
        self.end_ns().max(self.gpu_end_ns)
    }

    /// What the frame costs against a budget: the longer of its two parts.
    /// Pipelined parts run beside other frames' work, so the time from the
    /// first to the last of them is latency, not cost.
    #[inline]
    pub fn cost_ns(&self) -> u64 {
        self.gpu().map_or(self.duration_ns, |(start, end)| {
            end.saturating_sub(start).max(self.duration_ns)
        })
    }

    /// Widen the GPU part to cover `[start_ns, end_ns]` (another view's work).
    pub(crate) fn add_gpu(&mut self, start_ns: u64, end_ns: u64) {
        if end_ns == 0 || end_ns < start_ns {
            return;
        }
        self.gpu_start_ns = match self.gpu() {
            Some((start, _)) => start.min(start_ns),
            None => start_ns,
        };
        self.gpu_end_ns = self.gpu_end_ns.max(end_ns);
    }
}

/// GPU work reported for a stream's frame, before it is joined to the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameGpu {
    pub stream: StrId,
    pub process_id: u32,
    pub submitted_ns: u64,
    pub start_ns: u64,
    pub end_ns: u64,
}

pub(crate) fn encode_frames(frames: &[Frame], e: &mut Enc) {
    e.var(frames.len() as u64);
    let mut start = 0;
    for f in frames {
        e.delta(start, f.start_ns);
        start = f.start_ns;
        e.var(f.duration_ns);
        e.var(f.thread_id);
        e.var(u64::from(f.process_id));
    }
}

pub(crate) fn decode_frames(bytes: &[u8], out: &mut Vec<Frame>) -> DecResult<()> {
    let mut d = Dec::new(bytes);
    let n = d.count()?;
    out.reserve(n);
    let mut start = 0;
    for _ in 0..n {
        start = d.delta(start)?;
        out.push(Frame {
            start_ns: start,
            duration_ns: d.var()?,
            thread_id: d.var()?,
            process_id: d.var32()?,
            ..Default::default()
        });
    }
    Ok(())
}

/// One memory sample. `None` fields were not read by that sample.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemoryRow {
    pub t_ns: u64,
    pub process_id: u32,
    pub video_allocated: Option<u64>,
    pub video_reserved: Option<u64>,
    pub process_private: Option<u64>,
    pub owners: Vec<(StrId, u64)>,
}

pub(crate) fn encode_memory(rows: &[MemoryRow], e: &mut Enc) {
    e.var(rows.len() as u64);
    let mut t = 0;
    for m in rows {
        e.delta(t, m.t_ns);
        t = m.t_ns;
        e.var(u64::from(m.process_id));
        e.opt(m.video_allocated);
        e.opt(m.video_reserved);
        e.opt(m.process_private);
        e.var(m.owners.len() as u64);
        for &(owner, bytes) in &m.owners {
            e.var(u64::from(owner));
            e.var(bytes);
        }
    }
}

pub(crate) fn decode_memory(bytes: &[u8], out: &mut Vec<MemoryRow>) -> DecResult<()> {
    let mut d = Dec::new(bytes);
    let n = d.count()?;
    out.reserve(n);
    let mut t = 0;
    for _ in 0..n {
        t = d.delta(t)?;
        let process_id = d.var32()?;
        let video_allocated = d.opt()?;
        let video_reserved = d.opt()?;
        let process_private = d.opt()?;
        let k = d.count()?;
        let mut owners = Vec::with_capacity(k);
        for _ in 0..k {
            owners.push((d.var32()?, d.var()?));
        }
        out.push(MemoryRow {
            t_ns: t,
            process_id,
            video_allocated,
            video_reserved,
            process_private,
            owners,
        });
    }
    Ok(())
}

/// One video allocation appearing or going away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllocEvent {
    pub t_ns: u64,
    pub process_id: u32,
    pub kind: AllocKind,
    pub id: u64,
    pub size: u64,
    pub owner: StrId,
    pub label: StrId,
}

fn encode_alloc(a: &AllocEvent, e: &mut Enc) {
    e.var(u64::from(a.process_id));
    e.u8(match a.kind {
        AllocKind::Baseline => 0,
        AllocKind::Alloc => 1,
        AllocKind::Free => 2,
    });
    e.var(a.id);
    e.var(a.size);
    e.var(u64::from(a.owner));
    e.var(u64::from(a.label));
}

fn decode_alloc(t_ns: u64, d: &mut Dec) -> DecResult<AllocEvent> {
    let process_id = d.var32()?;
    let kind = match d.u8()? {
        0 => AllocKind::Baseline,
        1 => AllocKind::Alloc,
        2 => AllocKind::Free,
        _ => return Err(Corrupt),
    };
    Ok(AllocEvent {
        t_ns,
        process_id,
        kind,
        id: d.var()?,
        size: d.var()?,
        owner: d.var32()?,
        label: d.var32()?,
    })
}

/// Allocation events (also the form of a checkpoint's live set).
pub(crate) fn encode_allocs(events: &[AllocEvent], e: &mut Enc) {
    e.var(events.len() as u64);
    let mut t = 0;
    for a in events {
        e.delta(t, a.t_ns);
        t = a.t_ns;
        encode_alloc(a, e);
    }
}

pub(crate) fn decode_allocs(bytes: &[u8]) -> DecResult<Vec<AllocEvent>> {
    let mut d = Dec::new(bytes);
    let n = d.count()?;
    let mut out = Vec::with_capacity(n);
    let mut t = 0;
    for _ in 0..n {
        t = d.delta(t)?;
        out.push(decode_alloc(t, &mut d)?);
    }
    Ok(out)
}

/// A recorded link between two scopes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Link {
    pub t_ns: u64,
    pub process_id: u32,
    pub from_scope: u64,
    pub to_scope: u64,
    pub label: StrId,
}

pub(crate) fn encode_links(links: &[Link], e: &mut Enc) {
    e.var(links.len() as u64);
    let mut t = 0;
    for l in links {
        e.delta(t, l.t_ns);
        t = l.t_ns;
        e.var(u64::from(l.process_id));
        e.var(l.from_scope);
        e.var(l.to_scope);
        e.var(u64::from(l.label));
    }
}

pub(crate) fn decode_links(bytes: &[u8]) -> DecResult<Vec<Link>> {
    let mut d = Dec::new(bytes);
    let n = d.count()?;
    let mut out = Vec::with_capacity(n);
    let mut t = 0;
    for _ in 0..n {
        t = d.delta(t)?;
        out.push(Link {
            t_ns: t,
            process_id: d.var32()?,
            from_scope: d.var()?,
            to_scope: d.var()?,
            label: d.var32()?,
        });
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Headset {
    pub t_ns: u64,
    pub process_id: u32,
    pub predicted_display_ns: u64,
    pub predicted_period_ns: u64,
    pub should_render: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Counter {
    pub t_ns: u64,
    pub process_id: u32,
    pub name: StrId,
    pub unit: StrId,
    pub value: f64,
}

/// An interval where data was lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gap {
    pub start_ns: u64,
    pub end_ns: u64,
    pub process_id: u32,
    pub lost: u64,
    pub what: StrId,
}

/// A producer's declaration ([`profiling_api::records::Declaration`]), with
/// its names in the string table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Declared {
    Scope {
        name: StrId,
        category: ScopeCategory,
    },
    Stream {
        stream: StrId,
        budget_ns: u64,
    },
    FrameScope {
        scope: StrId,
        stream: StrId,
    },
}

const CATEGORIES: [ScopeCategory; 6] = [
    ScopeCategory::Work,
    ScopeCategory::IdleWait,
    ScopeCategory::LockWait,
    ScopeCategory::Runtime,
    ScopeCategory::Rendering,
    ScopeCategory::Interface,
];

/// The rare records, kept together.
#[derive(Debug, Default)]
pub(crate) struct Misc {
    pub gaps: Vec<Gap>,
    pub headset: Vec<Headset>,
    pub counters: Vec<Counter>,
    pub processes: Vec<(u32, StrId)>,
    pub declared: Vec<Declared>,
    pub frame_gpu: Vec<FrameGpu>,
}

impl Misc {
    pub fn is_empty(&self) -> bool {
        self.gaps.is_empty()
            && self.headset.is_empty()
            && self.counters.is_empty()
            && self.processes.is_empty()
            && self.declared.is_empty()
            && self.frame_gpu.is_empty()
    }

    pub fn len(&self) -> usize {
        self.gaps.len()
            + self.headset.len()
            + self.counters.len()
            + self.processes.len()
            + self.declared.len()
            + self.frame_gpu.len()
    }

    pub fn encode(&self, e: &mut Enc) {
        e.var(self.gaps.len() as u64);
        for g in &self.gaps {
            e.var(g.start_ns);
            e.var(g.end_ns.saturating_sub(g.start_ns));
            e.var(u64::from(g.process_id));
            e.var(g.lost);
            e.var(u64::from(g.what));
        }
        e.var(self.headset.len() as u64);
        for h in &self.headset {
            e.var(h.t_ns);
            e.var(u64::from(h.process_id));
            e.var(h.predicted_display_ns);
            e.var(h.predicted_period_ns);
            e.u8(u8::from(h.should_render));
        }
        e.var(self.counters.len() as u64);
        for c in &self.counters {
            e.var(c.t_ns);
            e.var(u64::from(c.process_id));
            e.var(u64::from(c.name));
            e.var(u64::from(c.unit));
            e.u64(c.value.to_bits());
        }
        e.var(self.processes.len() as u64);
        for &(pid, name) in &self.processes {
            e.var(u64::from(pid));
            e.var(u64::from(name));
        }
        e.var(self.declared.len() as u64);
        for d in &self.declared {
            match *d {
                Declared::Scope { name, category } => {
                    e.u8(0);
                    e.var(u64::from(name));
                    e.u8(CATEGORIES.iter().position(|c| *c == category).unwrap_or(0) as u8);
                }
                Declared::Stream { stream, budget_ns } => {
                    e.u8(1);
                    e.var(u64::from(stream));
                    e.var(budget_ns);
                }
                Declared::FrameScope { scope, stream } => {
                    e.u8(2);
                    e.var(u64::from(scope));
                    e.var(u64::from(stream));
                }
            }
        }
        // Last, so that blocks written before it existed end here.
        e.var(self.frame_gpu.len() as u64);
        for g in &self.frame_gpu {
            e.var(u64::from(g.stream));
            e.var(u64::from(g.process_id));
            e.var(g.submitted_ns);
            e.var(g.start_ns);
            e.var(g.end_ns.saturating_sub(g.start_ns));
        }
    }

    pub fn decode_into(&mut self, bytes: &[u8]) -> DecResult<()> {
        let mut d = Dec::new(bytes);
        for _ in 0..d.count()? {
            let start_ns = d.var()?;
            self.gaps.push(Gap {
                start_ns,
                end_ns: start_ns.saturating_add(d.var()?),
                process_id: d.var32()?,
                lost: d.var()?,
                what: d.var32()?,
            });
        }
        for _ in 0..d.count()? {
            self.headset.push(Headset {
                t_ns: d.var()?,
                process_id: d.var32()?,
                predicted_display_ns: d.var()?,
                predicted_period_ns: d.var()?,
                should_render: d.u8()? != 0,
            });
        }
        for _ in 0..d.count()? {
            self.counters.push(Counter {
                t_ns: d.var()?,
                process_id: d.var32()?,
                name: d.var32()?,
                unit: d.var32()?,
                value: f64::from_bits(d.u64()?),
            });
        }
        for _ in 0..d.count()? {
            self.processes.push((d.var32()?, d.var32()?));
        }
        for _ in 0..d.count()? {
            self.declared.push(match d.u8()? {
                0 => Declared::Scope {
                    name: d.var32()?,
                    category: *CATEGORIES.get(d.u8()? as usize).ok_or(Corrupt)?,
                },
                1 => Declared::Stream {
                    stream: d.var32()?,
                    budget_ns: d.var()?,
                },
                2 => Declared::FrameScope {
                    scope: d.var32()?,
                    stream: d.var32()?,
                },
                _ => return Err(Corrupt),
            });
        }
        if d.is_empty() {
            return Ok(());
        }
        for _ in 0..d.count()? {
            let stream = d.var32()?;
            let process_id = d.var32()?;
            let submitted_ns = d.var()?;
            let start_ns = d.var()?;
            self.frame_gpu.push(FrameGpu {
                stream,
                process_id,
                submitted_ns,
                start_ns,
                end_ns: start_ns.saturating_add(d.var()?),
            });
        }
        Ok(())
    }
}

/// How many log buckets a duration histogram has: four per power of two.
pub const HIST_BUCKETS: usize = 168;

#[inline]
pub fn hist_bucket(ns: u64) -> u8 {
    if ns < 2 {
        return 0;
    }
    let log = 63 - ns.leading_zeros();
    // The two bits below the top one split each octave in four.
    let quarter = if log >= 2 { (ns >> (log - 2)) & 3 } else { 0 };
    ((u64::from(log) * 4 + quarter) as usize).min(HIST_BUCKETS - 1) as u8
}

/// The middle of a bucket, in nanoseconds.
pub fn hist_value(bucket: u8) -> u64 {
    let log = u64::from(bucket / 4);
    let quarter = u64::from(bucket % 4);
    let base = 1u64 << log;
    base + base * quarter / 4 + base / 8
}

/// The duration spread of one name on one lane, for percentiles without
/// reading its rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Histogram {
    /// Sorted by bucket.
    pub buckets: Vec<(u8, u64)>,
}

impl Histogram {
    pub fn add(&mut self, ns: u64) {
        let b = hist_bucket(ns);
        match self.buckets.binary_search_by_key(&b, |e| e.0) {
            Ok(i) => self.buckets[i].1 += 1,
            Err(i) => self.buckets.insert(i, (b, 1)),
        }
    }

    pub fn count(&self) -> u64 {
        self.buckets.iter().map(|b| b.1).sum()
    }

    /// The duration at fraction `q` (0 to 1), approximate to a quarter octave.
    pub fn quantile(&self, q: f64) -> u64 {
        let total = self.count();
        if total == 0 {
            return 0;
        }
        let rank = ((total - 1) as f64 * q.clamp(0.0, 1.0)).round() as u64;
        let mut seen = 0;
        for &(b, n) in &self.buckets {
            seen += n;
            if seen > rank {
                return hist_value(b);
            }
        }
        hist_value(self.buckets.last().map_or(0, |b| b.0))
    }
}
