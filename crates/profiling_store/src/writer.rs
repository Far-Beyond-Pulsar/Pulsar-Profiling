//! Writing a recording while it is made.
//!
//! The writer holds only what is not yet on disk: at most one partial chunk
//! per track (plus its open level-of-detail blocks), one partial block of each
//! record kind, the string table and the live video allocations. Its memory
//! does not grow with the length of the recording.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use profiling_api::records::{Declaration, Record};
use profiling_api::ProfileEvent;

use crate::codec::Enc;
use crate::format::*;
use crate::model::*;

/// Partial chunks older than this are written at the next
/// [`Writer::flush_stale`], so a crash loses little and a reader of the
/// unfinished file sees recent data.
pub const STALE_AFTER: Duration = Duration::from_secs(2);
/// Distinct strings the shared table takes; past it, new ones read as
/// [`TABLE_FULL`].
const MAX_STRINGS: usize = 1 << 21;
const TABLE_FULL: &str = "(string table full)";
/// Allocation events between two checkpoints of the live set.
const CHECKPOINT_EVERY: usize = 32_768;
const RECORD_ROWS: usize = 1024;
/// Parents that never arrive (their scope was never closed while recording)
/// must not accumulate.
const MAX_OPEN_PARENTS: usize = 1 << 16;
/// A level that keeps more than this share of a track's spans is not worth
/// storing: the finer data is nearly as small.
const LOD_KEEP_RATIO: f64 = 0.55;
/// Spans a track must have seen before its levels are judged.
const LOD_JUDGE_AFTER: u64 = 4096;
/// Gaps of the same kind closer than this are one gap.
const GAP_MERGE_NS: u64 = 100_000_000;

#[derive(Default)]
struct Interner {
    map: HashMap<Box<str>, StrId>,
    strings: Vec<Box<str>>,
    /// Strings not yet written to a `Strings` block.
    written: usize,
}

impl Interner {
    fn new() -> Self {
        let mut s = Self::default();
        s.intern("");
        s.intern(TABLE_FULL);
        s
    }

    fn intern(&mut self, text: &str) -> StrId {
        if let Some(&id) = self.map.get(text) {
            return id;
        }
        if self.strings.len() >= MAX_STRINGS {
            return 1;
        }
        let id = self.strings.len() as StrId;
        self.strings.push(text.into());
        self.map.insert(text.into(), id);
        id
    }

    fn opt(&mut self, text: Option<&str>) -> StrId {
        text.map_or(0, |t| self.intern(t))
    }
}

struct LodState {
    /// The block being grown.
    open: Option<Block>,
    done: Vec<Block>,
    /// Blocks finished so far, to judge whether the level is worth keeping.
    produced: u64,
    keep: bool,
    chunks: Vec<ChunkRef>,
}

struct TrackState {
    rows: Vec<Row>,
    metadata: Vec<String>,
    since: Instant,
    chunks: Vec<(ChunkRef, ChunkRef)>,
    lod: [LodState; LOD_LEVELS],
    spans: u64,
    judged: bool,
}

impl TrackState {
    fn new() -> Self {
        Self {
            rows: Vec::new(),
            metadata: Vec::new(),
            since: Instant::now(),
            chunks: Vec::new(),
            lod: std::array::from_fn(|_| LodState {
                open: None,
                done: Vec::new(),
                produced: 0,
                keep: true,
                chunks: Vec::new(),
            }),
            spans: 0,
            judged: false,
        }
    }
}

struct Pending<T> {
    items: Vec<T>,
    since: Instant,
    chunks: Vec<ChunkRef>,
}

impl<T> Default for Pending<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            since: Instant::now(),
            chunks: Vec::new(),
        }
    }
}

impl<T> Pending<T> {
    fn push(&mut self, item: T) {
        if self.items.is_empty() {
            self.since = Instant::now();
        }
        self.items.push(item);
    }

    fn stale(&self, age: Duration) -> bool {
        !self.items.is_empty() && self.since.elapsed() >= age
    }
}

/// Frames taken from a frame scope, kept until the end: only then is it known
/// whether the thread marked frames itself.
struct Derived {
    scope: StrId,
    thread_id: u64,
    frames: Vec<Frame>,
}

struct StreamState {
    name: StrId,
    /// Derived from scopes rather than marked by the producer.
    inferred: bool,
    frames: Pending<Frame>,
    count: u64,
}

#[derive(Default)]
struct LaneState {
    /// Time already spent by finished children, by parent scope id.
    child_ns: HashMap<u64, u64>,
}

/// Live numbers of a recording in progress.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WriterStats {
    pub events: u64,
    pub bytes: u64,
    pub lanes: usize,
    pub frames: u64,
    pub memory_samples: u64,
    pub allocations: u64,
    /// Records known to be lost, from gap records.
    pub lost: u64,
}

pub struct Writer {
    out: BufWriter<File>,
    path: PathBuf,
    pos: u64,
    strings: Interner,
    lanes: Vec<Lane>,
    lane_state: Vec<LaneState>,
    lane_ids: HashMap<(u32, u64, StrId), u32>,
    tracks: Vec<Track>,
    track_state: Vec<TrackState>,
    track_ids: HashMap<(u32, u32), u32>,
    /// Lanes whose definition is not on disk yet.
    lanes_dirty: bool,
    streams: Vec<StreamState>,
    stream_ids: HashMap<StrId, usize>,
    /// Frame scopes and the stream each makes, with whether the stream is
    /// inferred (known names) or declared by the producer.
    frame_scopes: HashMap<StrId, (StrId, bool)>,
    derived: Vec<Derived>,
    /// Threads that mark frames themselves.
    marked_threads: std::collections::HashSet<u64>,
    memory: Pending<MemoryRow>,
    allocs: Pending<AllocEvent>,
    live: HashMap<u64, AllocEvent>,
    since_checkpoint: usize,
    /// (checkpoint block, how many alloc chunks precede it)
    checkpoints: Vec<(ChunkRef, u32)>,
    links: Pending<Link>,
    misc: Misc,
    misc_since: Instant,
    misc_chunks: Vec<ChunkRef>,
    histograms: HashMap<(u32, StrId), Histogram>,
    stats: WriterStats,
    t_min: u64,
    t_max: u64,
    scratch: Enc,
    error: Option<io::Error>,
}

impl Writer {
    pub fn create(path: &Path) -> io::Result<Self> {
        let file = File::create(path)?;
        let mut out = BufWriter::with_capacity(1 << 20, file);
        let mut header = [0u8; FILE_HEADER_LEN as usize];
        header[..8].copy_from_slice(&MAGIC);
        header[8..12].copy_from_slice(&VERSION.to_le_bytes());
        out.write_all(&header)?;
        Ok(Self {
            out,
            path: path.to_owned(),
            pos: FILE_HEADER_LEN,
            strings: Interner::new(),
            lanes: Vec::new(),
            lane_state: Vec::new(),
            lane_ids: HashMap::new(),
            tracks: Vec::new(),
            track_state: Vec::new(),
            track_ids: HashMap::new(),
            lanes_dirty: false,
            streams: Vec::new(),
            stream_ids: HashMap::new(),
            frame_scopes: HashMap::new(),
            derived: Vec::new(),
            marked_threads: Default::default(),
            memory: Pending::default(),
            allocs: Pending::default(),
            live: HashMap::new(),
            since_checkpoint: 0,
            checkpoints: Vec::new(),
            links: Pending::default(),
            misc: Misc::default(),
            misc_since: Instant::now(),
            misc_chunks: Vec::new(),
            histograms: HashMap::new(),
            stats: WriterStats::default(),
            t_min: u64::MAX,
            t_max: 0,
            scratch: Enc::default(),
            error: None,
        }
        .with_known_frame_scopes())
    }

    fn with_known_frame_scopes(mut self) -> Self {
        for scope in crate::interpret::KNOWN_FRAME_SCOPES {
            let id = self.strings.intern(scope);
            self.frame_scopes.insert(id, (id, true));
        }
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn stats(&self) -> WriterStats {
        WriterStats {
            bytes: self.pos,
            lanes: self.lanes.len(),
            ..self.stats
        }
    }

    /// The first write error, if any: after it the recording is incomplete.
    pub fn error(&self) -> Option<&io::Error> {
        self.error.as_ref()
    }

    fn see_time(&mut self, start: u64, end: u64) {
        self.t_min = self.t_min.min(start);
        self.t_max = self.t_max.max(end);
    }

    // ---- blocks -------------------------------------------------------------

    /// Append a block; `scratch` holds its payload.
    fn write_block(
        &mut self,
        kind: Kind,
        level: u8,
        track: u32,
        count: u32,
        t: (u64, u64),
    ) -> ChunkRef {
        let payload = std::mem::take(&mut self.scratch.0);
        let header = BlockHeader {
            kind,
            level,
            track,
            count,
            len: payload.len() as u32,
            t_min: t.0,
            t_max: t.1,
        };
        let chunk = ChunkRef {
            offset: self.pos + BLOCK_HEADER_LEN as u64,
            len: header.len,
            count,
            t_min: t.0,
            t_max: t.1,
        };
        if self.error.is_none() {
            let result = self
                .out
                .write_all(&header.encode())
                .and_then(|()| self.out.write_all(&payload));
            match result {
                Ok(()) => self.pos += (BLOCK_HEADER_LEN + payload.len()) as u64,
                Err(e) => self.error = Some(e),
            }
        }
        self.scratch.0 = payload;
        self.scratch.0.clear();
        chunk
    }

    /// Write the strings and lanes later blocks refer to, so an unfinished
    /// file stays readable.
    fn flush_definitions(&mut self) {
        if self.strings.written < self.strings.strings.len() {
            let first = self.strings.written;
            self.scratch.var(first as u64);
            self.scratch
                .var((self.strings.strings.len() - first) as u64);
            for s in &self.strings.strings[first..] {
                self.scratch.str(s);
            }
            let count = (self.strings.strings.len() - first) as u32;
            self.strings.written = self.strings.strings.len();
            self.write_block(Kind::Strings, 0, 0, count, (0, 0));
        }
        if self.lanes_dirty {
            self.lanes_dirty = false;
            encode_lanes(&self.lanes, &self.tracks, &mut self.scratch);
            let count = self.lanes.len() as u32;
            self.write_block(Kind::Lanes, 0, 0, count, (0, 0));
        }
    }

    // ---- scope events -------------------------------------------------------

    fn lane_of(&mut self, e: &ProfileEvent) -> u32 {
        let track_name = self.strings.opt(e.track_name.as_deref());
        let key = (e.process_id, e.thread_id, track_name);
        let id = match self.lane_ids.get(&key) {
            Some(&id) => id,
            None => {
                let id = self.lanes.len() as u32;
                self.lanes.push(Lane {
                    process_id: e.process_id,
                    thread_id: e.thread_id,
                    track_name,
                    name: 0,
                    max_depth: 0,
                });
                self.lane_state.push(LaneState::default());
                self.lane_ids.insert(key, id);
                self.lanes_dirty = true;
                id
            }
        };
        let lane = &self.lanes[id as usize];
        if let Some(name) = e.thread_name.as_deref() {
            if self.strings.strings.get(lane.name as usize).map(|s| &**s) != Some(name) {
                let name = self.strings.intern(name);
                self.lanes[id as usize].name = name;
                self.lanes_dirty = true;
            }
        }
        if e.depth > self.lanes[id as usize].max_depth {
            self.lanes[id as usize].max_depth = e.depth;
            self.lanes_dirty = true;
        }
        id
    }

    fn track_of(&mut self, lane: u32, depth: u32) -> u32 {
        match self.track_ids.get(&(lane, depth)) {
            Some(&id) => id,
            None => {
                let id = self.tracks.len() as u32;
                self.tracks.push(Track { lane, depth });
                self.track_state.push(TrackState::new());
                self.track_ids.insert((lane, depth), id);
                self.lanes_dirty = true;
                id
            }
        }
    }

    /// Add one finished scope. Scopes of a lane arrive in the order they end
    /// (children before parents), which is how the profiler produces them.
    pub fn event(&mut self, e: &ProfileEvent) {
        let lane = self.lane_of(e);
        let name = self.strings.intern(&e.name);
        let thread_name = self.strings.opt(e.thread_name.as_deref());
        let parent_name = self.strings.opt(e.parent_name.as_deref());
        let location = self.strings.opt(e.location.as_deref());

        let state = &mut self.lane_state[lane as usize];
        let children = state.child_ns.remove(&e.scope_id).unwrap_or(0);
        let self_ns = e.duration_ns.saturating_sub(children);
        let parent = e.parent_scope_id.unwrap_or(0);
        if parent != 0 && e.depth > 0 {
            if state.child_ns.len() >= MAX_OPEN_PARENTS {
                state.child_ns.clear();
            }
            *state.child_ns.entry(parent).or_default() += e.duration_ns;
        }

        if self.frame_scopes.contains_key(&name) {
            let at = match self
                .derived
                .iter()
                .position(|d| d.scope == name && d.thread_id == e.thread_id)
            {
                Some(at) => at,
                None => {
                    self.derived.push(Derived {
                        scope: name,
                        thread_id: e.thread_id,
                        frames: Vec::new(),
                    });
                    self.derived.len() - 1
                }
            };
            self.derived[at].frames.push(Frame {
                start_ns: e.start_ns,
                duration_ns: e.duration_ns,
                thread_id: e.thread_id,
                process_id: e.process_id,
                ..Default::default()
            });
        }

        let track = self.track_of(lane, e.depth) as usize;
        let end = e.start_ns.saturating_add(e.duration_ns);
        self.see_time(e.start_ns, end);
        self.stats.events += 1;
        self.histograms
            .entry((lane, name))
            .or_default()
            .add(e.duration_ns);

        let t = &mut self.track_state[track];
        if t.rows.is_empty() {
            t.since = Instant::now();
        }
        let metadata = match &e.metadata {
            Some(m) => {
                // Repeated metadata (the GPU passes of one readback) is
                // stored once per chunk.
                if t.metadata.last().is_some_and(|l| l == m) {
                    t.metadata.len() as u32
                } else {
                    t.metadata.push(m.clone());
                    t.metadata.len() as u32
                }
            }
            None => 0,
        };
        let row = Row {
            start_ns: e.start_ns,
            duration_ns: e.duration_ns,
            self_ns,
            scope_id: e.scope_id,
            parent_scope_id: parent,
            name,
            thread_name,
            parent_name,
            location,
            metadata,
        };
        t.rows.push(row);
        t.spans += 1;
        for (level, lod) in t.lod.iter_mut().enumerate() {
            if !lod.keep {
                continue;
            }
            let width = LOD_WIDTHS_NS[level];
            match &mut lod.open {
                Some(b)
                    if row.start_ns >= b.start_ns && end.max(b.end_ns) - b.start_ns <= width =>
                {
                    b.end_ns = b.end_ns.max(end);
                    b.busy_ns += row.duration_ns;
                    b.count += 1;
                    if row.duration_ns > b.longest_ns {
                        b.longest_ns = row.duration_ns;
                        b.name = row.name;
                        b.longest_scope_id = row.scope_id;
                    }
                }
                open => {
                    let next = Block {
                        start_ns: row.start_ns,
                        end_ns: end,
                        busy_ns: row.duration_ns,
                        count: 1,
                        name: row.name,
                        longest_ns: row.duration_ns,
                        longest_scope_id: row.scope_id,
                    };
                    if let Some(done) = open.replace(next) {
                        lod.done.push(done);
                        lod.produced += 1;
                    }
                }
            }
        }
        if !t.judged && t.spans >= LOD_JUDGE_AFTER {
            t.judged = true;
            for lod in &mut t.lod {
                if lod.produced as f64 > t.spans as f64 * LOD_KEEP_RATIO {
                    lod.keep = false;
                    lod.open = None;
                    lod.done = Vec::new();
                    // Chunks already written would cover only the start of the
                    // recording: drop them from the index.
                    lod.chunks = Vec::new();
                }
            }
        }
        if t.rows.len() >= CHUNK_ROWS {
            self.flush_track(track);
        }
        self.flush_lod(track, false);
    }

    fn flush_track(&mut self, track: usize) {
        if self.track_state[track].rows.is_empty() {
            return;
        }
        self.flush_definitions();
        let t = &mut self.track_state[track];
        let mut chunk = RawChunk {
            rows: std::mem::take(&mut t.rows),
            metadata: std::mem::take(&mut t.metadata),
        };
        // A track's spans nearly always arrive in start order.
        if !chunk
            .rows
            .windows(2)
            .all(|w| w[0].start_ns <= w[1].start_ns)
        {
            chunk.rows.sort_by_key(|r| r.start_ns);
        }
        let t_min = chunk.rows[0].start_ns;
        let t_max = chunk.rows.iter().map(Row::end_ns).max().unwrap_or(t_min);
        let count = chunk.rows.len() as u32;
        chunk.encode(&mut self.scratch);
        let raw = self.write_block(Kind::Raw, 0, track as u32, count, (t_min, t_max));

        let mut aggs: Vec<NameAgg> = Vec::new();
        for r in &chunk.rows {
            match aggs.iter_mut().find(|a| a.name == r.name) {
                Some(a) => a.add_row(r),
                None => {
                    let mut a = NameAgg {
                        name: r.name,
                        ..Default::default()
                    };
                    a.add_row(r);
                    aggs.push(a);
                }
            }
        }
        encode_aggs(&aggs, &mut self.scratch);
        let agg = self.write_block(
            Kind::Aggregate,
            0,
            track as u32,
            aggs.len() as u32,
            (t_min, t_max),
        );
        let t = &mut self.track_state[track];
        t.chunks.push((raw, agg));
        // Keep the buffers' capacity for the next chunk.
        chunk.rows.clear();
        t.rows = chunk.rows;
    }

    /// Write full level-of-detail chunks; with `all`, partial ones too.
    fn flush_lod(&mut self, track: usize, all: bool) {
        for level in 0..LOD_LEVELS {
            let lod = &mut self.track_state[track].lod[level];
            if lod.done.len() < LOD_ROWS && !(all && !lod.done.is_empty()) {
                continue;
            }
            let blocks = std::mem::take(&mut lod.done);
            self.flush_definitions();
            let t_min = blocks.iter().map(|b| b.start_ns).min().unwrap_or(0);
            let t_max = blocks.iter().map(|b| b.end_ns).max().unwrap_or(0);
            encode_blocks(&blocks, &mut self.scratch);
            let chunk = self.write_block(
                Kind::Lod,
                level as u8,
                track as u32,
                blocks.len() as u32,
                (t_min, t_max),
            );
            self.track_state[track].lod[level].chunks.push(chunk);
        }
    }

    // ---- records --------------------------------------------------------------

    pub fn record(&mut self, record: &Record) {
        match record {
            Record::Frame(f) => {
                let name = self.strings.intern(&f.stream);
                self.marked_threads.insert(f.thread_id);
                let at = *self.stream_ids.entry(name).or_insert_with(|| {
                    self.streams.push(StreamState {
                        name,
                        inferred: false,
                        frames: Pending::default(),
                        count: 0,
                    });
                    self.streams.len() - 1
                });
                self.see_time(f.start_ns, f.start_ns.saturating_add(f.duration_ns));
                self.stats.frames += 1;
                let stream = &mut self.streams[at];
                stream.count += 1;
                stream.frames.push(Frame {
                    start_ns: f.start_ns,
                    duration_ns: f.duration_ns,
                    thread_id: f.thread_id,
                    process_id: f.process_id,
                    ..Default::default()
                });
                if stream.frames.items.len() >= RECORD_ROWS {
                    self.flush_stream(at);
                }
            }
            Record::Memory(m) => {
                let owners = m
                    .owners
                    .iter()
                    .map(|(o, b)| (self.strings.intern(o), *b))
                    .collect();
                self.see_time(m.t_ns, m.t_ns);
                self.stats.memory_samples += 1;
                self.memory.push(MemoryRow {
                    t_ns: m.t_ns,
                    process_id: m.process_id,
                    video_allocated: m.video_allocated,
                    video_reserved: m.video_reserved,
                    process_private: m.process_private,
                    owners,
                });
                if self.memory.items.len() >= RECORD_ROWS {
                    self.flush_memory();
                }
            }
            Record::Alloc(a) => {
                let event = AllocEvent {
                    t_ns: a.t_ns,
                    process_id: a.process_id,
                    kind: a.kind.clone(),
                    id: a.id,
                    size: a.size,
                    owner: self.strings.intern(&a.owner),
                    label: self.strings.intern(&a.label),
                };
                self.see_time(a.t_ns, a.t_ns);
                self.stats.allocations += 1;
                match event.kind {
                    AllocKind::Free => {
                        self.live.remove(&event.id);
                    }
                    _ => {
                        self.live.insert(event.id, event.clone());
                    }
                }
                self.allocs.push(event);
                self.since_checkpoint += 1;
                if self.allocs.items.len() >= RECORD_ROWS {
                    self.flush_allocs();
                }
                if self.since_checkpoint >= CHECKPOINT_EVERY {
                    self.checkpoint(a.t_ns);
                }
            }
            Record::Link(l) => {
                let label = self.strings.intern(&l.label);
                self.links.push(Link {
                    t_ns: l.t_ns,
                    process_id: l.process_id,
                    from_scope: l.from_scope,
                    to_scope: l.to_scope,
                    label,
                });
                if self.links.items.len() >= RECORD_ROWS {
                    self.flush_links();
                }
            }
            Record::Headset(h) => {
                self.touch_misc();
                self.misc.headset.push(Headset {
                    t_ns: h.t_ns,
                    process_id: h.process_id,
                    predicted_display_ns: h.predicted_display_ns,
                    predicted_period_ns: h.predicted_period_ns,
                    should_render: h.should_render,
                });
            }
            Record::Counter(c) => {
                self.touch_misc();
                let counter = Counter {
                    t_ns: c.t_ns,
                    process_id: c.process_id,
                    name: self.strings.intern(&c.name),
                    unit: self.strings.intern(&c.unit),
                    value: c.value,
                };
                self.misc.counters.push(counter);
            }
            Record::Gap(g) => {
                self.touch_misc();
                self.stats.lost += g.lost;
                let gap = Gap {
                    start_ns: g.start_ns,
                    end_ns: g.end_ns,
                    process_id: g.process_id,
                    lost: g.lost,
                    what: self.strings.intern(&g.what),
                };
                match self.misc.gaps.iter_mut().rev().find(|p| {
                    p.what == gap.what
                        && p.process_id == gap.process_id
                        && gap.start_ns <= p.end_ns.saturating_add(GAP_MERGE_NS)
                }) {
                    Some(p) => {
                        p.start_ns = p.start_ns.min(gap.start_ns);
                        p.end_ns = p.end_ns.max(gap.end_ns);
                        p.lost += gap.lost;
                    }
                    None => self.misc.gaps.push(gap),
                }
            }
            Record::Declare(d) => {
                self.touch_misc();
                let declared = match d {
                    Declaration::Scope { name, category } => Declared::Scope {
                        name: self.strings.intern(name),
                        category: *category,
                    },
                    Declaration::Stream { stream, budget_ns } => Declared::Stream {
                        stream: self.strings.intern(stream),
                        budget_ns: *budget_ns,
                    },
                    Declaration::FrameScope { scope, stream } => {
                        let scope = self.strings.intern(scope);
                        let stream = self.strings.intern(stream);
                        self.frame_scopes.insert(scope, (stream, false));
                        Declared::FrameScope { scope, stream }
                    }
                };
                self.misc.declared.push(declared);
            }
            Record::Process(p) => {
                self.touch_misc();
                let name = self.strings.intern(&p.name);
                self.misc.processes.push((p.process_id, name));
            }
            Record::FrameGpu(g) => {
                self.touch_misc();
                self.see_time(g.start_ns, g.end_ns);
                let stream = self.strings.intern(&g.stream);
                self.misc.frame_gpu.push(FrameGpu {
                    stream,
                    process_id: g.process_id,
                    submitted_ns: g.submitted_ns,
                    start_ns: g.start_ns,
                    end_ns: g.end_ns,
                });
            }
        }
        if self.misc.len() >= RECORD_ROWS {
            self.flush_misc();
        }
    }

    fn touch_misc(&mut self) {
        if self.misc.is_empty() {
            self.misc_since = Instant::now();
        }
    }

    fn flush_stream(&mut self, at: usize) {
        if self.streams[at].frames.items.is_empty() {
            return;
        }
        self.flush_definitions();
        let frames = std::mem::take(&mut self.streams[at].frames.items);
        let t_min = frames.iter().map(|f| f.start_ns).min().unwrap_or(0);
        let t_max = frames.iter().map(Frame::end_ns).max().unwrap_or(0);
        encode_frames(&frames, &mut self.scratch);
        let chunk = self.write_block(
            Kind::Frames,
            0,
            self.streams[at].name,
            frames.len() as u32,
            (t_min, t_max),
        );
        self.streams[at].frames.chunks.push(chunk);
    }

    fn flush_memory(&mut self) {
        if self.memory.items.is_empty() {
            return;
        }
        self.flush_definitions();
        let rows = std::mem::take(&mut self.memory.items);
        let t = span(rows.iter().map(|r| r.t_ns));
        encode_memory(&rows, &mut self.scratch);
        let chunk = self.write_block(Kind::Memory, 0, 0, rows.len() as u32, t);
        self.memory.chunks.push(chunk);
    }

    fn flush_allocs(&mut self) {
        if self.allocs.items.is_empty() {
            return;
        }
        self.flush_definitions();
        let rows = std::mem::take(&mut self.allocs.items);
        let t = span(rows.iter().map(|r| r.t_ns));
        encode_allocs(&rows, &mut self.scratch);
        let chunk = self.write_block(Kind::Allocs, 0, 0, rows.len() as u32, t);
        self.allocs.chunks.push(chunk);
    }

    /// The whole live set, so a viewer replays only what came after it.
    fn checkpoint(&mut self, t_ns: u64) {
        self.flush_allocs();
        self.flush_definitions();
        let mut live: Vec<AllocEvent> = self.live.values().cloned().collect();
        live.sort_by_key(|a| a.id);
        for a in &mut live {
            a.kind = AllocKind::Baseline;
        }
        encode_allocs(&live, &mut self.scratch);
        let chunk = self.write_block(Kind::Checkpoint, 0, 0, live.len() as u32, (t_ns, t_ns));
        self.checkpoints
            .push((chunk, self.allocs.chunks.len() as u32));
        self.since_checkpoint = 0;
    }

    fn flush_links(&mut self) {
        if self.links.items.is_empty() {
            return;
        }
        self.flush_definitions();
        let rows = std::mem::take(&mut self.links.items);
        let t = span(rows.iter().map(|r| r.t_ns));
        encode_links(&rows, &mut self.scratch);
        let chunk = self.write_block(Kind::Links, 0, 0, rows.len() as u32, t);
        self.links.chunks.push(chunk);
    }

    fn flush_misc(&mut self) {
        if self.misc.is_empty() {
            return;
        }
        self.flush_definitions();
        let misc = std::mem::take(&mut self.misc);
        misc.encode(&mut self.scratch);
        let count = misc.len() as u32;
        let chunk = self.write_block(Kind::Misc, 0, 0, count, (0, 0));
        self.misc_chunks.push(chunk);
    }

    /// Write every partial chunk now and push the file to the OS, so a reader
    /// of the unfinished file sees all that was added. Each call can make small
    /// chunks: use it when the producer falls quiet, not on a timer.
    pub fn flush_all(&mut self) {
        self.flush_older_than(Duration::ZERO);
        if self.error.is_none() {
            if let Err(e) = self.out.flush() {
                self.error = Some(e);
            }
        }
    }

    /// Write partial chunks that have waited [`STALE_AFTER`] and push the file
    /// to the OS. Call about once a second while recording.
    pub fn flush_stale(&mut self) {
        self.flush_older_than(STALE_AFTER);
        if self.error.is_none() {
            if let Err(e) = self.out.flush() {
                self.error = Some(e);
            }
        }
    }

    fn flush_older_than(&mut self, age: Duration) {
        for track in 0..self.track_state.len() {
            let t = &self.track_state[track];
            if !t.rows.is_empty() && t.since.elapsed() >= age {
                self.flush_track(track);
            }
        }
        for at in 0..self.streams.len() {
            if self.streams[at].frames.stale(age) {
                self.flush_stream(at);
            }
        }
        if self.memory.stale(age) {
            self.flush_memory();
        }
        if self.allocs.stale(age) {
            self.flush_allocs();
        }
        if self.links.stale(age) {
            self.flush_links();
        }
        if !self.misc.is_empty() && self.misc_since.elapsed() >= age {
            self.flush_misc();
        }
    }

    /// Make a stream of each frame scope whose thread marked no frames.
    fn add_derived_streams(&mut self) {
        for d in std::mem::take(&mut self.derived) {
            let Some(&(stream, inferred)) = self.frame_scopes.get(&d.scope) else {
                continue;
            };
            // One occurrence of a guessed name is not a frame loop.
            if self.marked_threads.contains(&d.thread_id) || (inferred && d.frames.len() < 2) {
                continue;
            }
            // Two threads running the same frame scope are two streams.
            let mut name = stream;
            let mut n = 2;
            while self.stream_ids.contains_key(&name) {
                let text = format!("{} · {n}", self.strings.strings[stream as usize]);
                name = self.strings.intern(&text);
                n += 1;
            }
            let at = self.streams.len();
            self.stream_ids.insert(name, at);
            self.streams.push(StreamState {
                name,
                inferred,
                frames: Pending::default(),
                count: d.frames.len() as u64,
            });
            for f in d.frames {
                self.stats.frames += 1;
                self.streams[at].frames.push(f);
                if self.streams[at].frames.items.len() >= RECORD_ROWS {
                    self.flush_stream(at);
                }
            }
            self.flush_stream(at);
        }
    }

    /// Write everything and the index. The recording is complete only after
    /// this.
    pub fn finish(mut self) -> io::Result<WriterStats> {
        self.add_derived_streams();
        for track in 0..self.track_state.len() {
            self.flush_track(track);
            for lod in &mut self.track_state[track].lod {
                if let Some(open) = lod.open.take() {
                    lod.done.push(open);
                }
            }
            self.flush_lod(track, true);
        }
        self.flush_older_than(Duration::ZERO);
        self.flush_definitions();

        let index = self.encode_index();
        self.scratch = index;
        let chunk = self.write_block(Kind::Index, 0, 0, 0, (0, 0));
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        let mut trailer = [0u8; TRAILER_LEN as usize];
        trailer[..8].copy_from_slice(&(chunk.offset - BLOCK_HEADER_LEN as u64).to_le_bytes());
        trailer[8..].copy_from_slice(&END_MAGIC);
        self.out.write_all(&trailer)?;
        self.pos += TRAILER_LEN;
        self.out.flush()?;
        self.out.get_ref().sync_all()?;
        Ok(self.stats())
    }

    fn encode_index(&mut self) -> Enc {
        let mut e = Enc::default();
        e.var(self.stats.events);
        e.var(if self.t_min == u64::MAX {
            0
        } else {
            self.t_min
        });
        e.var(self.t_max);
        e.var(self.stats.lost);

        e.var(self.strings.strings.len() as u64);
        for s in &self.strings.strings {
            e.str(s);
        }
        encode_lanes(&self.lanes, &self.tracks, &mut e);
        for t in &self.track_state {
            let raw: Vec<ChunkRef> = t.chunks.iter().map(|c| c.0).collect();
            let agg: Vec<ChunkRef> = t.chunks.iter().map(|c| c.1).collect();
            encode_chunks(&raw, &mut e);
            encode_chunks(&agg, &mut e);
            let mut kept = 0u8;
            for (level, lod) in t.lod.iter().enumerate() {
                if lod.keep {
                    kept |= 1 << level;
                }
            }
            e.u8(kept);
            for (level, lod) in t.lod.iter().enumerate() {
                if kept & (1 << level) != 0 {
                    encode_chunks(&lod.chunks, &mut e);
                }
            }
        }
        e.var(self.streams.len() as u64);
        for s in &self.streams {
            e.var(u64::from(s.name));
            e.u8(u8::from(s.inferred));
            encode_chunks(&s.frames.chunks, &mut e);
        }
        encode_chunks(&self.memory.chunks, &mut e);
        encode_chunks(&self.allocs.chunks, &mut e);
        let blocks: Vec<ChunkRef> = self.checkpoints.iter().map(|c| c.0).collect();
        encode_chunks(&blocks, &mut e);
        for c in &self.checkpoints {
            e.var(u64::from(c.1));
        }
        encode_chunks(&self.links.chunks, &mut e);
        encode_chunks(&self.misc_chunks, &mut e);

        let mut keys: Vec<&(u32, StrId)> = self.histograms.keys().collect();
        keys.sort_unstable();
        e.var(keys.len() as u64);
        for key in keys {
            e.var(u64::from(key.0));
            e.var(u64::from(key.1));
            let h = &self.histograms[key];
            e.var(h.buckets.len() as u64);
            for &(b, n) in &h.buckets {
                e.u8(b);
                e.var(n);
            }
        }
        e
    }
}

pub(crate) fn encode_lanes(lanes: &[Lane], tracks: &[Track], e: &mut Enc) {
    e.var(lanes.len() as u64);
    for l in lanes {
        e.var(u64::from(l.process_id));
        e.var(l.thread_id);
        e.var(u64::from(l.track_name));
        e.var(u64::from(l.name));
        e.var(u64::from(l.max_depth));
    }
    e.var(tracks.len() as u64);
    for t in tracks {
        e.var(u64::from(t.lane));
        e.var(u64::from(t.depth));
    }
}

fn span(times: impl Iterator<Item = u64>) -> (u64, u64) {
    times.fold((u64::MAX, 0), |(lo, hi), t| (lo.min(t), hi.max(t)))
}
