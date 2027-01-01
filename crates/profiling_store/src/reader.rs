//! Opening a recording reads its index, the string table and the small series
//! (frames, memory totals, gaps); scope data is read a chunk at a time into a
//! cache with a byte budget.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::codec::{Corrupt, Dec, DecResult};
use crate::format::*;
use crate::model::*;

/// How far past a frame's marked end its submissions may be stamped: the mark
/// dates the frame from a duration, so the two clocks' readings differ a bit.
const SUBMIT_SLACK_NS: u64 = 500_000;
/// Frames of other processes sharing a stream's name that are looked past.
const OTHER_PROCESS_FRAMES: usize = 8;

/// Give each frame the GPU work submitted while it ran. Work whose frame the
/// recording does not hold (submitted before the first, or in a gap) is left
/// out: it must not widen a neighbour.
fn join_frame_gpu(streams: &mut [Stream], work: &[FrameGpu]) {
    for w in work {
        let Some(stream) = streams.iter_mut().find(|s| s.name == w.stream) else {
            continue;
        };
        let upto = stream
            .frames
            .partition_point(|f| f.start_ns <= w.submitted_ns);
        let frame = stream.frames[..upto]
            .iter_mut()
            .rev()
            .take(OTHER_PROCESS_FRAMES)
            .find(|f| f.process_id == w.process_id);
        if let Some(frame) = frame {
            if w.submitted_ns <= frame.end_ns().saturating_add(SUBMIT_SLACK_NS) {
                frame.add_gpu(w.start_ns, w.end_ns);
            }
        }
    }
}

/// The default budget of decoded chunks a reader keeps.
pub const DEFAULT_CACHE_BYTES: usize = 256 << 20;

fn corrupt(_: Corrupt) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "corrupt recording block")
}

/// The chunks of one series, in start order, searchable by time even when
/// chunks overlap.
#[derive(Debug, Default)]
pub struct ChunkList {
    pub chunks: Vec<ChunkRef>,
    /// The latest end among the chunks up to each index.
    reach: Vec<u64>,
    /// The position each chunk had in write order (to pair it with its
    /// aggregate).
    pub order: Vec<u32>,
}

impl ChunkList {
    fn new(written: Vec<ChunkRef>) -> Self {
        let mut order: Vec<u32> = (0..written.len() as u32).collect();
        order.sort_by_key(|&i| written[i as usize].t_min);
        let chunks: Vec<ChunkRef> = order.iter().map(|&i| written[i as usize]).collect();
        let mut max = 0;
        let reach = chunks
            .iter()
            .map(|c| {
                max = max.max(c.t_max);
                max
            })
            .collect();
        Self {
            chunks,
            reach,
            order,
        }
    }

    /// Indices of the chunks that overlap `[t0, t1]`.
    pub fn overlapping(&self, t0: u64, t1: u64) -> impl Iterator<Item = usize> + '_ {
        let from = self.reach.partition_point(|&r| r < t0);
        (from..self.chunks.len())
            .take_while(move |&i| self.chunks[i].t_min <= t1)
            .filter(move |&i| self.chunks[i].t_max >= t0)
    }
}

#[derive(Debug, Default)]
pub struct TrackIndex {
    pub raw: ChunkList,
    /// Aggregate blocks, by the raw chunk's write position.
    aggregates: Vec<ChunkRef>,
    /// Levels of detail; `None` where the writer found a level not worth
    /// keeping (the finer data is read instead).
    pub lod: [Option<ChunkList>; LOD_LEVELS],
}

impl TrackIndex {
    pub fn aggregate_of(&self, raw_index: usize) -> Option<ChunkRef> {
        self.aggregates
            .get(self.raw.order[raw_index] as usize)
            .copied()
    }

    pub fn span_count(&self) -> u64 {
        self.raw.chunks.iter().map(|c| u64::from(c.count)).sum()
    }
}

#[derive(Debug)]
pub struct Stream {
    pub name: StrId,
    /// Derived from the scopes of a known frame loop, not marked or declared
    /// by the producer.
    pub inferred: bool,
    /// Every frame, in start order.
    pub frames: Vec<Frame>,
    /// Whether any frame has a reported GPU part.
    pub has_gpu: bool,
}

/// How many frames can be in flight on the GPU: the furthest back a frame
/// still running at a moment can have started.
const FRAMES_IN_FLIGHT: usize = 16;

impl Stream {
    /// The frame whose GPU part covers the moment `t`.
    pub fn gpu_frame_at(&self, t: u64) -> Option<usize> {
        let upto = self.frames.partition_point(|f| f.start_ns <= t);
        (upto.saturating_sub(FRAMES_IN_FLIGHT)..upto)
            .rev()
            .find(|&i| {
                self.frames[i]
                    .gpu()
                    .is_some_and(|(start, end)| start <= t && t <= end)
            })
    }

    /// The frames whose bounds cover the moment `t`, newest first: more than
    /// one while the GPU still runs an earlier frame.
    pub fn frames_covering(&self, t: u64) -> impl Iterator<Item = usize> + '_ {
        let upto = self.frames.partition_point(|f| f.start_ns <= t);
        (upto.saturating_sub(FRAMES_IN_FLIGHT)..upto)
            .rev()
            .filter(move |&i| t <= self.frames[i].bounds_end_ns())
    }

    /// The index of the last frame that starts at or before `t`.
    pub fn frame_at(&self, t: u64) -> Option<usize> {
        self.frames
            .partition_point(|f| f.start_ns <= t)
            .checked_sub(1)
    }
}

/// One point of the memory series: the last known value of each total.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryPoint {
    pub t_ns: u64,
    pub video_allocated: Option<u64>,
    pub video_reserved: Option<u64>,
    pub process_private: Option<u64>,
}

/// The memory totals of one process over the recording.
#[derive(Debug, Default)]
pub struct MemorySeries {
    pub process_id: u32,
    pub points: Vec<MemoryPoint>,
    /// Samples that reported owners: (time, per-owner bytes).
    pub owners: Vec<(u64, Vec<(StrId, u64)>)>,
}

impl MemorySeries {
    /// The totals as of `t`.
    pub fn at(&self, t: u64) -> Option<MemoryPoint> {
        let i = self.points.partition_point(|p| p.t_ns <= t);
        self.points.get(i.checked_sub(1)?).copied()
    }

    pub fn owners_at(&self, t: u64) -> Option<&[(StrId, u64)]> {
        let i = self.owners.partition_point(|p| p.0 <= t);
        Some(&self.owners.get(i.checked_sub(1)?)?.1)
    }
}

#[derive(Debug, Default)]
pub struct Totals {
    pub events: u64,
    pub t_min: u64,
    pub t_max: u64,
    /// Records known to be lost.
    pub lost: u64,
}

// ---- the cache -------------------------------------------------------------

#[derive(Clone)]
enum Cached {
    Raw(Arc<RawChunk>),
    Blocks(Arc<Vec<Block>>),
    Aggregates(Arc<Vec<NameAgg>>),
    Links(Arc<Vec<Link>>),
    Allocs(Arc<Vec<AllocEvent>>),
}

struct Entry {
    value: Cached,
    bytes: usize,
    used: u64,
    pinned: bool,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<u64, Entry>,
    bytes: usize,
    clock: u64,
}

/// What the cache holds and has done.
#[derive(Clone, Copy, Debug, Default)]
pub struct CacheStats {
    pub bytes: usize,
    pub budget: usize,
    pub entries: usize,
    /// Blocks read from the file since opening.
    pub reads: u64,
    pub read_bytes: u64,
    pub evictions: u64,
}

pub struct Recording {
    path: PathBuf,
    file: File,
    #[cfg(not(any(unix, windows)))]
    seek: Mutex<()>,
    pub strings: Vec<Arc<str>>,
    pub lanes: Vec<Lane>,
    pub tracks: Vec<Track>,
    pub index: Vec<TrackIndex>,
    /// `lane_tracks[lane][depth]`.
    pub lane_tracks: Vec<Vec<Option<u32>>>,
    pub streams: Vec<Stream>,
    pub memory: Vec<MemorySeries>,
    pub gaps: Vec<Gap>,
    pub headset: Vec<Headset>,
    pub counters: Vec<Counter>,
    pub processes: HashMap<u32, StrId>,
    /// What producers declared: scope names' categories.
    pub scope_categories: HashMap<StrId, ScopeCategory>,
    /// Declared streams' budgets in nanoseconds (0: none given).
    pub stream_budgets: HashMap<StrId, u64>,
    pub totals: Totals,
    pub histograms: HashMap<(u32, StrId), Histogram>,
    alloc_chunks: ChunkList,
    /// Alloc chunks in write order, for replay after a checkpoint.
    alloc_written: Vec<ChunkRef>,
    checkpoints: Vec<(ChunkRef, u32)>,
    link_chunks: ChunkList,
    /// The file had no index (the recording was not finished) and it was
    /// rebuilt from the blocks: what was not flushed is missing.
    pub recovered: bool,
    /// Where walking an unfinished file stopped, for [`Recording::refresh`].
    tail: Option<Tail>,
    /// Shared by a recording and its refreshed successors: a block never
    /// moves in the file.
    cache: Arc<Mutex<Cache>>,
    budget: usize,
    reads: AtomicU64,
    read_bytes: AtomicU64,
    evictions: AtomicU64,
}

/// What [`Recording::open`] collects before it is a recording.
#[derive(Clone, Default)]
struct RawIndex {
    events: u64,
    t_min: u64,
    t_max: u64,
    lost: u64,
    strings: Vec<Arc<str>>,
    lanes: Vec<Lane>,
    tracks: Vec<Track>,
    raw: Vec<Vec<ChunkRef>>,
    aggregates: Vec<Vec<ChunkRef>>,
    lod: Vec<[Option<Vec<ChunkRef>>; LOD_LEVELS]>,
    streams: Vec<(StrId, bool, Vec<ChunkRef>)>,
    memory: Vec<ChunkRef>,
    allocs: Vec<ChunkRef>,
    checkpoints: Vec<(ChunkRef, u32)>,
    links: Vec<ChunkRef>,
    misc: Vec<ChunkRef>,
    histograms: HashMap<(u32, StrId), Histogram>,
}

impl RawIndex {
    fn ensure_track(&mut self, track: usize) {
        while self.raw.len() <= track {
            self.raw.push(Vec::new());
            self.aggregates.push(Vec::new());
            self.lod.push(Default::default());
        }
    }

    fn decode(bytes: &[u8]) -> DecResult<Self> {
        let mut d = Dec::new(bytes);
        let mut out = Self {
            events: d.var()?,
            t_min: d.var()?,
            t_max: d.var()?,
            lost: d.var()?,
            ..Default::default()
        };
        let n = d.count()?;
        out.strings.reserve(n);
        for _ in 0..n {
            out.strings.push(d.str()?.into());
        }
        decode_lanes(&mut d, &mut out.lanes, &mut out.tracks)?;
        for _ in 0..out.tracks.len() {
            out.raw.push(decode_chunks(&mut d)?);
            out.aggregates.push(decode_chunks(&mut d)?);
            let kept = d.u8()?;
            let mut levels: [Option<Vec<ChunkRef>>; LOD_LEVELS] = Default::default();
            for (level, slot) in levels.iter_mut().enumerate() {
                if kept & (1 << level) != 0 {
                    *slot = Some(decode_chunks(&mut d)?);
                }
            }
            out.lod.push(levels);
        }
        for _ in 0..d.count()? {
            let name = d.var32()?;
            let inferred = d.u8()? != 0;
            out.streams.push((name, inferred, decode_chunks(&mut d)?));
        }
        out.memory = decode_chunks(&mut d)?;
        out.allocs = decode_chunks(&mut d)?;
        let blocks = decode_chunks(&mut d)?;
        for b in blocks {
            out.checkpoints.push((b, d.var32()?));
        }
        out.links = decode_chunks(&mut d)?;
        out.misc = decode_chunks(&mut d)?;
        for _ in 0..d.count()? {
            let key = (d.var32()?, d.var32()?);
            let n = d.count()?;
            let mut h = Histogram::default();
            for _ in 0..n {
                h.buckets.push((d.u8()?, d.var()?));
            }
            out.histograms.insert(key, h);
        }
        Ok(out)
    }
}

fn decode_lanes(d: &mut Dec, lanes: &mut Vec<Lane>, tracks: &mut Vec<Track>) -> DecResult<()> {
    lanes.clear();
    tracks.clear();
    for _ in 0..d.count()? {
        lanes.push(Lane {
            process_id: d.var32()?,
            thread_id: d.var()?,
            track_name: d.var32()?,
            name: d.var32()?,
            max_depth: d.var32()?,
        });
    }
    for _ in 0..d.count()? {
        tracks.push(Track {
            lane: d.var32()?,
            depth: d.var32()?,
        });
    }
    Ok(())
}

fn read_exact_at(
    file: &File,
    #[cfg(not(any(unix, windows)))] lock: &Mutex<()>,
    buf: &mut [u8],
    offset: u64,
) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
    }
    #[cfg(windows)]
    {
        let mut done = 0;
        while done < buf.len() {
            let n = std::os::windows::fs::FileExt::seek_read(
                file,
                &mut buf[done..],
                offset + done as u64,
            )?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            done += n;
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _guard = lock.lock();
        let mut file = file;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(buf)
    }
}

/// The index rebuilt from a file without one, as far as its blocks are whole.
#[derive(Clone)]
struct Tail {
    index: RawIndex,
    /// Where the first block not read yet starts.
    pos: u64,
    /// The length of the file when it was last read.
    len: u64,
    /// A raw chunk whose aggregate has not been read: one cut off before it is
    /// dropped.
    pending_raw: Option<(usize, ChunkRef)>,
    /// Allocation blocks read, for the checkpoints that follow them.
    alloc_count: u32,
}

impl Tail {
    fn new() -> Self {
        Self {
            index: RawIndex {
                t_min: u64::MAX,
                ..Default::default()
            },
            pos: FILE_HEADER_LEN,
            len: 0,
            pending_raw: None,
            alloc_count: 0,
        }
    }

    /// Read the blocks from where the last call stopped, up to the first one
    /// that is incomplete or corrupt.
    fn read_on(&mut self, file: &mut File, len: u64) -> io::Result<()> {
        let mut header_bytes = [0u8; BLOCK_HEADER_LEN];
        let mut payload = Vec::new();
        file.seek(SeekFrom::Start(self.pos))?;
        let mut reader = io::BufReader::with_capacity(1 << 20, file);
        self.len = len;
        let index = &mut self.index;
        while self.pos + BLOCK_HEADER_LEN as u64 <= len {
            reader.read_exact(&mut header_bytes)?;
            let Ok(header) = BlockHeader::decode(&header_bytes) else {
                break;
            };
            let offset = self.pos + BLOCK_HEADER_LEN as u64;
            if offset + u64::from(header.len) > len {
                break;
            }
            payload.resize(header.len as usize, 0);
            reader.read_exact(&mut payload)?;
            let next = offset + u64::from(header.len);
            let chunk = ChunkRef {
                offset,
                len: header.len,
                count: header.count,
                t_min: header.t_min,
                t_max: header.t_max,
            };
            let track = header.track as usize;
            if matches!(header.kind, Kind::Raw | Kind::Frames | Kind::Memory) {
                index.t_min = index.t_min.min(header.t_min);
                index.t_max = index.t_max.max(header.t_max);
            }
            match header.kind {
                Kind::Strings => {
                    let mut d = Dec::new(&payload);
                    let (Ok(first), Ok(count)) = (d.var(), d.var()) else {
                        break;
                    };
                    if first as usize != index.strings.len() {
                        break;
                    }
                    for _ in 0..count {
                        match d.str() {
                            Ok(s) => index.strings.push(s.into()),
                            Err(_) => break,
                        }
                    }
                }
                Kind::Lanes => {
                    let mut d = Dec::new(&payload);
                    if decode_lanes(&mut d, &mut index.lanes, &mut index.tracks).is_err() {
                        break;
                    }
                }
                Kind::Raw => {
                    if track >= index.tracks.len() {
                        break;
                    }
                    index.ensure_track(track);
                    self.pending_raw = Some((track, chunk));
                }
                Kind::Aggregate => {
                    if let Some((t, raw)) = self.pending_raw.take().filter(|(t, _)| *t == track) {
                        index.ensure_track(t);
                        index.events += u64::from(raw.count);
                        index.raw[t].push(raw);
                        index.aggregates[t].push(chunk);
                    }
                }
                Kind::Frames => {
                    let name = header.track;
                    match index.streams.iter_mut().find(|s| s.0 == name) {
                        Some(s) => s.2.push(chunk),
                        None => index.streams.push((name, false, vec![chunk])),
                    }
                }
                Kind::Memory => index.memory.push(chunk),
                Kind::Allocs => {
                    index.allocs.push(chunk);
                    self.alloc_count += 1;
                }
                Kind::Checkpoint => index.checkpoints.push((chunk, self.alloc_count)),
                Kind::Links => index.links.push(chunk),
                Kind::Misc => index.misc.push(chunk),
                // Levels of detail of an unfinished recording may be partial;
                // the raw data is complete and is used instead.
                Kind::Lod | Kind::Index => {}
            }
            // Only a block that was taken in is passed over.
            self.pos = next;
        }
        for _ in index.raw.len()..index.tracks.len() {
            index.ensure_track(index.raw.len());
        }
        Ok(())
    }

    /// What has been read, as the index of a recording.
    fn index(&self) -> RawIndex {
        let mut index = self.index.clone();
        if index.t_min == u64::MAX {
            index.t_min = 0;
        }
        index
    }
}

impl Recording {
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_with(path, DEFAULT_CACHE_BYTES)
    }

    /// Open with a budget of `cache_bytes` for decoded chunks.
    pub fn open_with(path: &Path, cache_bytes: usize) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        let mut header = [0u8; FILE_HEADER_LEN as usize];
        file.read_exact(&mut header)?;
        if header[..8] != MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a Pulsar profiling recording",
            ));
        }
        let version = u32::from_le_bytes(header[8..12].try_into().expect("4 bytes"));
        if version != VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "recording format version {version} is not supported (this reads {VERSION})"
                ),
            ));
        }
        let (index, tail) = match Self::read_index(&mut file, len)? {
            Some(index) => (index, None),
            None => {
                let mut tail = Tail::new();
                tail.read_on(&mut file, len)?;
                (tail.index(), Some(tail))
            }
        };
        Self::build(path, file, index, tail, cache_bytes, Arc::default())
    }

    /// The recording with the blocks written since this one was read, sharing
    /// its cache; `None` when there are none, or when this one is of a
    /// finished file. One that is finished now is read from its index.
    pub fn refresh(&self) -> io::Result<Option<Self>> {
        let Some(tail) = &self.tail else {
            return Ok(None);
        };
        let mut file = File::open(&self.path)?;
        let len = file.metadata()?.len();
        if len <= tail.len {
            return Ok(None);
        }
        let (index, tail) = match Self::read_index(&mut file, len)? {
            Some(index) => (index, None),
            None => {
                let mut tail = tail.clone();
                tail.read_on(&mut file, len)?;
                (tail.index(), Some(tail))
            }
        };
        Self::build(
            &self.path,
            file,
            index,
            tail,
            self.budget,
            Arc::clone(&self.cache),
        )
        .map(Some)
    }

    fn read_index(file: &mut File, len: u64) -> io::Result<Option<RawIndex>> {
        if len < FILE_HEADER_LEN + TRAILER_LEN {
            return Ok(None);
        }
        let mut trailer = [0u8; TRAILER_LEN as usize];
        file.seek(SeekFrom::Start(len - TRAILER_LEN))?;
        file.read_exact(&mut trailer)?;
        if trailer[8..] != END_MAGIC {
            return Ok(None);
        }
        let at = u64::from_le_bytes(trailer[..8].try_into().expect("8 bytes"));
        if at < FILE_HEADER_LEN || at + BLOCK_HEADER_LEN as u64 > len {
            return Ok(None);
        }
        let mut header = [0u8; BLOCK_HEADER_LEN];
        file.seek(SeekFrom::Start(at))?;
        file.read_exact(&mut header)?;
        let Ok(header) = BlockHeader::decode(&header) else {
            return Ok(None);
        };
        if header.kind != Kind::Index || at + BLOCK_HEADER_LEN as u64 + u64::from(header.len) > len
        {
            return Ok(None);
        }
        let mut payload = vec![0u8; header.len as usize];
        file.read_exact(&mut payload)?;
        Ok(RawIndex::decode(&payload).ok())
    }

    fn build(
        path: &Path,
        file: File,
        raw: RawIndex,
        tail: Option<Tail>,
        cache_bytes: usize,
        cache: Arc<Mutex<Cache>>,
    ) -> io::Result<Self> {
        let recovered = tail.is_some();
        let mut index = Vec::with_capacity(raw.tracks.len());
        for ((chunks, aggregates), lod) in raw.raw.into_iter().zip(raw.aggregates).zip(raw.lod) {
            index.push(TrackIndex {
                raw: ChunkList::new(chunks),
                aggregates,
                lod: lod.map(|l| l.map(ChunkList::new)),
            });
        }
        let mut lane_tracks: Vec<Vec<Option<u32>>> = vec![Vec::new(); raw.lanes.len()];
        for (id, t) in raw.tracks.iter().enumerate() {
            let slot = lane_tracks
                .get_mut(t.lane as usize)
                .ok_or_else(|| corrupt(Corrupt))?;
            if slot.len() <= t.depth as usize {
                slot.resize(t.depth as usize + 1, None);
            }
            slot[t.depth as usize] = Some(id as u32);
        }
        let mut this = Self {
            path: path.to_owned(),
            file,
            #[cfg(not(any(unix, windows)))]
            seek: Mutex::new(()),
            strings: raw.strings,
            lanes: raw.lanes,
            tracks: raw.tracks,
            index,
            lane_tracks,
            streams: Vec::new(),
            memory: Vec::new(),
            gaps: Vec::new(),
            headset: Vec::new(),
            counters: Vec::new(),
            processes: HashMap::new(),
            scope_categories: HashMap::new(),
            stream_budgets: HashMap::new(),
            totals: Totals {
                events: raw.events,
                t_min: raw.t_min,
                t_max: raw.t_max,
                lost: raw.lost,
            },
            histograms: raw.histograms,
            alloc_chunks: ChunkList::new(raw.allocs.clone()),
            alloc_written: raw.allocs,
            checkpoints: raw.checkpoints,
            link_chunks: ChunkList::new(raw.links),
            recovered,
            tail,
            cache,
            budget: cache_bytes,
            reads: AtomicU64::new(0),
            read_bytes: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        };
        for (name, inferred, chunks) in raw.streams {
            let mut frames = Vec::new();
            for c in chunks {
                decode_frames(&this.read(c)?, &mut frames).map_err(corrupt)?;
            }
            frames.sort_by_key(|f| f.start_ns);
            this.streams.push(Stream {
                name,
                inferred,
                frames,
                has_gpu: false,
            });
        }
        let mut samples = Vec::new();
        for c in raw.memory {
            decode_memory(&this.read(c)?, &mut samples).map_err(corrupt)?;
        }
        this.memory = memory_series(samples);
        let mut misc = Misc::default();
        for c in raw.misc {
            let bytes = this.read(c)?;
            misc.decode_into(&bytes).map_err(corrupt)?;
        }
        misc.gaps.sort_by_key(|g| g.start_ns);
        misc.headset.sort_by_key(|h| h.t_ns);
        misc.counters.sort_by_key(|c| c.t_ns);
        join_frame_gpu(&mut this.streams, &misc.frame_gpu);
        for stream in &mut this.streams {
            stream.has_gpu = stream.frames.iter().any(|f| f.gpu().is_some());
        }
        this.gaps = misc.gaps;
        this.headset = misc.headset;
        this.counters = misc.counters;
        this.processes = misc.processes.into_iter().collect();
        for d in misc.declared {
            match d {
                Declared::Scope { name, category } => {
                    this.scope_categories.insert(name, category);
                }
                Declared::Stream { stream, budget_ns } => {
                    this.stream_budgets.insert(stream, budget_ns);
                }
                Declared::FrameScope { .. } => {}
            }
        }
        if recovered {
            this.totals.lost = this.gaps.iter().map(|g| g.lost).sum();
        }
        Ok(this)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn string(&self, id: StrId) -> &str {
        self.strings.get(id as usize).map_or("", |s| s)
    }

    pub fn shared_string(&self, id: StrId) -> Arc<str> {
        self.strings
            .get(id as usize)
            .cloned()
            .unwrap_or_else(|| "".into())
    }

    fn read(&self, chunk: ChunkRef) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; chunk.len as usize];
        read_exact_at(
            &self.file,
            #[cfg(not(any(unix, windows)))]
            &self.seek,
            &mut buf,
            chunk.offset,
        )?;
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.read_bytes
            .fetch_add(u64::from(chunk.len), Ordering::Relaxed);
        Ok(buf)
    }

    // ---- cached blocks ------------------------------------------------------

    fn peek(&self, offset: u64) -> Option<Cached> {
        let mut cache = self.cache.lock();
        cache.clock += 1;
        let clock = cache.clock;
        let entry = cache.entries.get_mut(&offset)?;
        entry.used = clock;
        Some(entry.value.clone())
    }

    fn insert(&self, offset: u64, value: Cached, bytes: usize, pinned: bool) {
        let mut cache = self.cache.lock();
        cache.clock += 1;
        let used = cache.clock;
        let bytes = bytes + 96;
        if let Some(old) = cache.entries.insert(
            offset,
            Entry {
                value,
                bytes,
                used,
                pinned,
            },
        ) {
            cache.bytes -= old.bytes;
        }
        cache.bytes += bytes;
        if cache.bytes > self.budget {
            // Drop the longest unused until a tenth of the budget is free, so
            // eviction runs in batches.
            let target = self.budget / 10 * 9;
            let mut order: Vec<(u64, u64)> = cache
                .entries
                .iter()
                .filter(|(&k, e)| !e.pinned && k != offset)
                .map(|(&k, e)| (e.used, k))
                .collect();
            order.sort_unstable();
            for (_, key) in order {
                if cache.bytes <= target {
                    break;
                }
                if let Some(old) = cache.entries.remove(&key) {
                    cache.bytes -= old.bytes;
                    self.evictions.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    pub fn cache_stats(&self) -> CacheStats {
        let cache = self.cache.lock();
        CacheStats {
            bytes: cache.bytes,
            budget: self.budget,
            entries: cache.entries.len(),
            reads: self.reads.load(Ordering::Relaxed),
            read_bytes: self.read_bytes.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
        }
    }

    pub fn clear_cache(&self) {
        let mut cache = self.cache.lock();
        cache.entries.retain(|_, e| e.pinned);
        cache.bytes = cache.entries.values().map(|e| e.bytes).sum();
    }

    /// A raw chunk if it is in memory; never reads the file.
    pub fn cached_raw(&self, chunk: ChunkRef) -> Option<Arc<RawChunk>> {
        match self.peek(chunk.offset)? {
            Cached::Raw(r) => Some(r),
            _ => None,
        }
    }

    /// A level-of-detail chunk if it is in memory; never reads the file.
    pub fn cached_blocks(&self, chunk: ChunkRef) -> Option<Arc<Vec<Block>>> {
        match self.peek(chunk.offset)? {
            Cached::Blocks(b) => Some(b),
            _ => None,
        }
    }

    pub fn raw(&self, chunk: ChunkRef) -> io::Result<Arc<RawChunk>> {
        if let Some(r) = self.cached_raw(chunk) {
            return Ok(r);
        }
        let value = Arc::new(RawChunk::decode(&self.read(chunk)?).map_err(corrupt)?);
        let bytes = value.heap_bytes();
        self.insert(chunk.offset, Cached::Raw(value.clone()), bytes, false);
        Ok(value)
    }

    /// A raw chunk for a one-pass scan: taken from the cache when it is
    /// there, but not put into it, so a whole-recording scan does not evict
    /// what the view shows.
    pub fn raw_uncached(&self, chunk: ChunkRef) -> io::Result<Arc<RawChunk>> {
        if let Some(r) = self.cached_raw(chunk) {
            return Ok(r);
        }
        Ok(Arc::new(
            RawChunk::decode(&self.read(chunk)?).map_err(corrupt)?,
        ))
    }

    fn blocks_pinned(&self, chunk: ChunkRef, pinned: bool) -> io::Result<Arc<Vec<Block>>> {
        if let Some(b) = self.cached_blocks(chunk) {
            return Ok(b);
        }
        let value = Arc::new(decode_blocks(&self.read(chunk)?).map_err(corrupt)?);
        let bytes = value.capacity() * std::mem::size_of::<Block>();
        self.insert(chunk.offset, Cached::Blocks(value.clone()), bytes, pinned);
        Ok(value)
    }

    pub fn blocks(&self, chunk: ChunkRef) -> io::Result<Arc<Vec<Block>>> {
        self.blocks_pinned(chunk, false)
    }

    pub fn aggregates(&self, chunk: ChunkRef) -> io::Result<Arc<Vec<NameAgg>>> {
        if let Some(Cached::Aggregates(a)) = self.peek(chunk.offset) {
            return Ok(a);
        }
        let value = Arc::new(decode_aggs(&self.read(chunk)?).map_err(corrupt)?);
        let bytes = value.capacity() * std::mem::size_of::<NameAgg>();
        self.insert(
            chunk.offset,
            Cached::Aggregates(value.clone()),
            bytes,
            false,
        );
        Ok(value)
    }

    /// Keep the coarsest level that covers each track in memory, so a view
    /// always has something to draw while finer data loads. Stops at a
    /// quarter of the budget.
    pub fn load_overview(&self) -> io::Result<()> {
        let mut used = 0;
        for level in (0..LOD_LEVELS).rev() {
            for track in 0..self.index.len() {
                // One level per track: the coarsest that exists, plus the next
                // coarsest while it is cheap.
                let Some(list) = &self.index[track].lod[level] else {
                    continue;
                };
                if level < LOD_LEVELS - 3 {
                    continue;
                }
                for &chunk in &list.chunks {
                    if used > self.budget / 4 {
                        return Ok(());
                    }
                    let blocks = self.blocks_pinned(chunk, true)?;
                    used += blocks.len() * std::mem::size_of::<Block>();
                }
            }
        }
        Ok(())
    }

    // ---- links and allocations ---------------------------------------------

    /// Recorded links made in `[t0, t1]`.
    pub fn links_in(&self, t0: u64, t1: u64) -> io::Result<Vec<Link>> {
        let mut out = Vec::new();
        for i in self.link_chunks.overlapping(t0, t1) {
            let chunk = self.link_chunks.chunks[i];
            let links = match self.peek(chunk.offset) {
                Some(Cached::Links(l)) => l,
                _ => {
                    let value = Arc::new(decode_links(&self.read(chunk)?).map_err(corrupt)?);
                    let bytes = value.capacity() * std::mem::size_of::<Link>();
                    self.insert(chunk.offset, Cached::Links(value.clone()), bytes, false);
                    value
                }
            };
            out.extend(links.iter().filter(|l| l.t_ns >= t0 && l.t_ns <= t1));
        }
        Ok(out)
    }

    pub fn has_allocations(&self) -> bool {
        !self.alloc_written.is_empty()
    }

    fn alloc_chunk(&self, chunk: ChunkRef) -> io::Result<Arc<Vec<AllocEvent>>> {
        if let Some(Cached::Allocs(a)) = self.peek(chunk.offset) {
            return Ok(a);
        }
        let value = Arc::new(decode_allocs(&self.read(chunk)?).map_err(corrupt)?);
        let bytes = value.capacity() * std::mem::size_of::<AllocEvent>();
        self.insert(chunk.offset, Cached::Allocs(value.clone()), bytes, false);
        Ok(value)
    }

    /// Allocation events in `(t0, t1]`, without the baseline.
    pub fn alloc_events_in(&self, t0: u64, t1: u64) -> io::Result<Vec<AllocEvent>> {
        let mut out = Vec::new();
        for i in self.alloc_chunks.overlapping(t0, t1) {
            let events = self.alloc_chunk(self.alloc_chunks.chunks[i])?;
            out.extend(
                events
                    .iter()
                    .filter(|a| a.t_ns > t0 && a.t_ns <= t1 && a.kind != AllocKind::Baseline)
                    .cloned(),
            );
        }
        out.sort_by_key(|a| a.t_ns);
        Ok(out)
    }

    /// Every video allocation live at `t`: the nearest checkpoint before it
    /// and the events since.
    pub fn allocations_at(&self, t: u64) -> io::Result<HashMap<u64, AllocEvent>> {
        let mut live = HashMap::new();
        let mut from = 0;
        let checkpoint = self.checkpoints.iter().rev().find(|c| c.0.t_max <= t);
        if let Some(&(chunk, chunks_before)) = checkpoint {
            for a in self.alloc_chunk(chunk)?.iter() {
                live.insert(a.id, a.clone());
            }
            from = chunks_before as usize;
        }
        for &chunk in self.alloc_written.iter().skip(from) {
            if chunk.t_min > t {
                break;
            }
            for a in self.alloc_chunk(chunk)?.iter() {
                // The baseline describes the recording's start whatever its
                // time stamp.
                if a.t_ns > t && a.kind != AllocKind::Baseline {
                    continue;
                }
                if a.kind == AllocKind::Free {
                    live.remove(&a.id);
                } else {
                    live.insert(a.id, a.clone());
                }
            }
        }
        Ok(live)
    }
}

fn memory_series(mut samples: Vec<MemoryRow>) -> Vec<MemorySeries> {
    samples.sort_by_key(|s| s.t_ns);
    let mut out: Vec<MemorySeries> = Vec::new();
    for s in samples {
        let series = match out.iter().position(|o| o.process_id == s.process_id) {
            Some(i) => &mut out[i],
            None => {
                out.push(MemorySeries {
                    process_id: s.process_id,
                    ..Default::default()
                });
                out.last_mut().expect("just pushed")
            }
        };
        let last = series.points.last().copied().unwrap_or_default();
        let point = MemoryPoint {
            t_ns: s.t_ns,
            video_allocated: s.video_allocated.or(last.video_allocated),
            video_reserved: s.video_reserved.or(last.video_reserved),
            process_private: s.process_private.or(last.process_private),
        };
        match series.points.last_mut() {
            // Samples of one instant (video and process sampled apart) are
            // one point.
            Some(p) if p.t_ns == point.t_ns => *p = point,
            _ => series.points.push(point),
        }
        if !s.owners.is_empty() {
            series.owners.push((s.t_ns, s.owners));
        }
    }
    out
}
