//! What a viewer asks of a recording: the spans of a visible range at the
//! detail the screen can show, the spans around one span, and totals over a
//! range.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use crate::format::{ChunkRef, LOD_LEVELS, LOD_WIDTHS_NS};
use crate::model::*;
use crate::reader::Recording;

/// Something to draw on a track: one span, or a run of merged ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Item {
    pub start_ns: u64,
    pub end_ns: u64,
    /// The time spans cover inside it (the duration, for one span).
    pub busy_ns: u64,
    /// How many spans it stands for; 0 for a range still being loaded.
    pub count: u32,
    /// The (longest) span's name.
    pub name: StrId,
    pub longest_ns: u64,
    /// The (longest) span's scope id.
    pub scope_id: u64,
    /// For a single raw span, its parent; 0 otherwise.
    pub parent_scope_id: u64,
}

impl Item {
    fn of_row(r: &Row) -> Self {
        Self {
            start_ns: r.start_ns,
            end_ns: r.end_ns(),
            busy_ns: r.duration_ns,
            count: 1,
            name: r.name,
            longest_ns: r.duration_ns,
            scope_id: r.scope_id,
            parent_scope_id: r.parent_scope_id,
        }
    }

    fn of_block(b: &Block) -> Self {
        Self {
            start_ns: b.start_ns,
            end_ns: b.end_ns,
            busy_ns: b.busy_ns,
            count: b.count,
            name: b.name,
            longest_ns: b.longest_ns,
            scope_id: b.longest_scope_id,
            parent_scope_id: 0,
        }
    }

    pub fn is_loading(&self) -> bool {
        self.count == 0
    }
}

/// One block a view still needs from the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub track: u32,
    /// `None` for raw spans.
    pub level: Option<u8>,
    pub chunk: ChunkRef,
}

/// How [`Recording::visible`] treats data that is not in memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fetch {
    /// Read it now (background work, tests).
    Read,
    /// Never read the file: report it as a [`Request`] and answer with the
    /// coarser data in memory meanwhile (the UI thread).
    CacheOnly,
}

/// The level of detail to show at `ns_per_px`: the coarsest whose blocks are
/// at most one and a half pixels, or `None` for the raw spans.
pub fn level_for(ns_per_px: f64) -> Option<usize> {
    let target = ns_per_px * 1.5;
    (0..LOD_LEVELS)
        .rev()
        .find(|&l| (LOD_WIDTHS_NS[l] as f64) <= target)
}

/// Totals of one name on one lane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaneAgg {
    pub lane: u32,
    pub agg: NameAgg,
}

/// A running aggregation's progress and its stop switch.
#[derive(Debug, Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub cancel: AtomicBool,
}

impl Progress {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn fraction(&self) -> f32 {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            0.0
        } else {
            self.done.load(Ordering::Relaxed) as f32 / total as f32
        }
    }
}

/// One raw span found in the recording.
#[derive(Clone)]
pub struct Found {
    pub track: u32,
    pub chunk: Arc<crate::model::RawChunk>,
    pub row: usize,
}

impl Found {
    pub fn row(&self) -> Row {
        self.chunk.rows[self.row]
    }
}

impl Recording {
    /// The track of `lane` at `depth`.
    pub fn track(&self, lane: u32, depth: u32) -> Option<u32> {
        *self.lane_tracks.get(lane as usize)?.get(depth as usize)?
    }

    /// Fill `out` with what `track` shows in `[t0, t1]` at `ns_per_px`;
    /// `missing` collects what [`Fetch::CacheOnly`] could not give.
    /// Returns the level used.
    #[allow(clippy::too_many_arguments)]
    pub fn visible(
        &self,
        track: u32,
        t0: u64,
        t1: u64,
        ns_per_px: f64,
        fetch: Fetch,
        out: &mut Vec<Item>,
        missing: &mut Vec<Request>,
    ) -> io::Result<Option<usize>> {
        let Some(index) = self.index.get(track as usize) else {
            return Ok(None);
        };
        // A level the writer dropped (it saved little) falls back to the
        // finer one.
        let mut level = level_for(ns_per_px);
        while let Some(l) = level {
            if index.lod[l].is_some() {
                break;
            }
            level = l.checked_sub(1);
        }
        let list = match level {
            Some(l) => index.lod[l].as_ref().expect("checked above"),
            None => &index.raw,
        };
        let before = out.len();
        let mut holes: Vec<(u64, u64)> = Vec::new();
        for i in list.overlapping(t0, t1) {
            let chunk = list.chunks[i];
            match level {
                Some(_) => {
                    let blocks = match fetch {
                        Fetch::Read => Some(self.blocks(chunk)?),
                        Fetch::CacheOnly => self.cached_blocks(chunk),
                    };
                    match blocks {
                        Some(blocks) => push_range(
                            blocks.as_slice(),
                            t0,
                            t1,
                            |b| (b.start_ns, b.end_ns),
                            |b| out.push(Item::of_block(b)),
                        ),
                        None => {
                            missing.push(Request {
                                track,
                                level: level.map(|l| l as u8),
                                chunk,
                            });
                            holes.push((chunk.t_min.max(t0), chunk.t_max.min(t1)));
                        }
                    }
                }
                None => {
                    let raw = match fetch {
                        Fetch::Read => Some(self.raw(chunk)?),
                        Fetch::CacheOnly => self.cached_raw(chunk),
                    };
                    match raw {
                        Some(raw) => push_range(
                            raw.rows.as_slice(),
                            t0,
                            t1,
                            |r| (r.start_ns, r.end_ns()),
                            |r| out.push(Item::of_row(r)),
                        ),
                        None => {
                            missing.push(Request {
                                track,
                                level: None,
                                chunk,
                            });
                            holes.push((chunk.t_min.max(t0), chunk.t_max.min(t1)));
                        }
                    }
                }
            }
        }
        for (a, b) in holes {
            self.fill_hole(index, level, a, b, out);
        }
        // Chunks of one track rarely overlap; holes and overlapping chunks
        // can put items out of order.
        let added = &mut out[before..];
        if !added.windows(2).all(|w| w[0].start_ns <= w[1].start_ns) {
            added.sort_by_key(|i| i.start_ns);
        }
        Ok(level)
    }

    /// What to show for `[t0, t1]` while its data loads: the finest coarser
    /// level fully in memory, else a "loading" item.
    fn fill_hole(
        &self,
        index: &crate::reader::TrackIndex,
        level: Option<usize>,
        t0: u64,
        t1: u64,
        out: &mut Vec<Item>,
    ) {
        let first = level.map_or(0, |l| l + 1);
        for coarser in first..LOD_LEVELS {
            let Some(list) = &index.lod[coarser] else {
                continue;
            };
            let cached: Option<Vec<_>> = list
                .overlapping(t0, t1)
                .map(|i| self.cached_blocks(list.chunks[i]))
                .collect();
            match cached {
                Some(chunks) if !chunks.is_empty() => {
                    for blocks in chunks {
                        push_range(
                            blocks.as_slice(),
                            t0,
                            t1,
                            |b| (b.start_ns, b.end_ns),
                            |b| {
                                let mut item = Item::of_block(b);
                                item.start_ns = item.start_ns.max(t0);
                                item.end_ns = item.end_ns.min(t1);
                                out.push(item);
                            },
                        );
                    }
                    return;
                }
                _ => {}
            }
        }
        out.push(Item {
            start_ns: t0,
            end_ns: t1,
            busy_ns: 0,
            count: 0,
            name: 0,
            longest_ns: 0,
            scope_id: 0,
            parent_scope_id: 0,
        });
    }

    /// Read what a view reported missing (on a background thread).
    pub fn load(&self, request: &Request) -> io::Result<()> {
        match request.level {
            Some(_) => self.blocks(request.chunk).map(drop),
            None => self.raw(request.chunk).map(drop),
        }
    }

    /// The span of `track` covering `t` (the latest started, if several).
    pub fn span_at(&self, track: u32, t: u64) -> io::Result<Option<Found>> {
        let Some(index) = self.index.get(track as usize) else {
            return Ok(None);
        };
        let mut best: Option<Found> = None;
        for i in index.raw.overlapping(t, t) {
            let chunk = self.raw(index.raw.chunks[i])?;
            let end = chunk.rows.partition_point(|r| r.start_ns <= t);
            if let Some(row) = chunk.rows[..end].iter().rposition(|r| r.end_ns() >= t) {
                if best
                    .as_ref()
                    .is_none_or(|b| b.row().start_ns <= chunk.rows[row].start_ns)
                {
                    best = Some(Found { track, chunk, row });
                }
            }
        }
        Ok(best)
    }

    /// The span with `scope_id` among those of `track` overlapping
    /// `[t0, t1]`.
    pub fn span_by_id(
        &self,
        track: u32,
        scope_id: u64,
        t0: u64,
        t1: u64,
    ) -> io::Result<Option<Found>> {
        let Some(index) = self.index.get(track as usize) else {
            return Ok(None);
        };
        for i in index.raw.overlapping(t0, t1) {
            let chunk = self.raw(index.raw.chunks[i])?;
            if let Some(row) = chunk.rows.iter().position(|r| r.scope_id == scope_id) {
                return Ok(Some(Found { track, chunk, row }));
            }
        }
        Ok(None)
    }

    /// The span with `scope_id` on any track, searching what overlaps
    /// `[t0, t1]`.
    pub fn find_scope(&self, scope_id: u64, t0: u64, t1: u64) -> io::Result<Option<Found>> {
        for track in 0..self.tracks.len() as u32 {
            if let Some(found) = self.span_by_id(track, scope_id, t0, t1)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// The spans around the one at (`lane`, `depth`, `t`) on its thread:
    /// every shallower span covering `t`, outermost first.
    pub fn ancestors(&self, lane: u32, depth: u32, t: u64) -> io::Result<Vec<Found>> {
        let mut out = Vec::new();
        for d in 0..depth {
            if let Some(track) = self.track(lane, d) {
                if let Some(found) = self.span_at(track, t)? {
                    out.push(found);
                }
            }
        }
        Ok(out)
    }

    /// Spans of `track` starting in `[t0, t1]`, at most `limit`.
    pub fn spans_starting_in(
        &self,
        track: u32,
        t0: u64,
        t1: u64,
        limit: usize,
    ) -> io::Result<Vec<Found>> {
        let mut out = Vec::new();
        let Some(index) = self.index.get(track as usize) else {
            return Ok(out);
        };
        for i in index.raw.overlapping(t0, t1) {
            let chunk = self.raw(index.raw.chunks[i])?;
            let from = chunk.rows.partition_point(|r| r.start_ns < t0);
            for row in from..chunk.rows.len() {
                if chunk.rows[row].start_ns > t1 || out.len() >= limit {
                    break;
                }
                out.push(Found {
                    track,
                    chunk: chunk.clone(),
                    row,
                });
            }
        }
        out.sort_by_key(|f| f.row().start_ns);
        Ok(out)
    }

    /// Every raw span starting in `[t0, t1)` of the lanes `keep` accepts,
    /// chunk by chunk, without filling the cache.
    pub fn for_each_span(
        &self,
        t0: u64,
        t1: u64,
        progress: &Progress,
        mut keep: impl FnMut(u32) -> bool,
        mut f: impl FnMut(u32, &RawChunk, &Row),
    ) -> io::Result<bool> {
        for (id, index) in self.index.iter().enumerate() {
            if !keep(self.tracks[id].lane) {
                continue;
            }
            for i in index.raw.overlapping(t0, t1) {
                if progress.cancelled() {
                    return Ok(false);
                }
                let chunk = self.raw_uncached(index.raw.chunks[i])?;
                for row in &chunk.rows {
                    if row.start_ns >= t0 && row.start_ns < t1 {
                        f(id as u32, &chunk, row);
                    }
                }
            }
        }
        Ok(true)
    }

    /// Totals per (lane, name) of the spans starting in `[t0, t1)`. Chunks
    /// wholly inside the range are answered from their totals. `None` when
    /// cancelled.
    pub fn aggregate(
        &self,
        t0: u64,
        t1: u64,
        progress: &Progress,
        mut keep: impl FnMut(u32) -> bool,
    ) -> io::Result<Option<Vec<LaneAgg>>> {
        let tracks: Vec<usize> = (0..self.index.len())
            .filter(|&t| keep(self.tracks[t].lane))
            .collect();
        let total: usize = tracks
            .iter()
            .map(|&t| self.index[t].raw.overlapping(t0, t1).count())
            .sum();
        progress.total.store(total as u64, Ordering::Relaxed);
        progress.done.store(0, Ordering::Relaxed);
        let mut totals: HashMap<(u32, StrId), NameAgg> = HashMap::new();
        for t in tracks {
            let lane = self.tracks[t].lane;
            let index = &self.index[t];
            for i in index.raw.overlapping(t0, t1) {
                if progress.cancelled() {
                    return Ok(None);
                }
                let chunk = index.raw.chunks[i];
                // `t_max` is the latest end: a chunk ending inside the range
                // has every start inside it too.
                let whole = chunk.t_min >= t0 && chunk.t_max < t1;
                match index.aggregate_of(i).filter(|_| whole) {
                    Some(block) => {
                        for a in self.aggregates(block)?.iter() {
                            totals
                                .entry((lane, a.name))
                                .or_insert_with(|| NameAgg {
                                    name: a.name,
                                    ..Default::default()
                                })
                                .merge(a);
                        }
                    }
                    None => {
                        let raw = self.raw_uncached(chunk)?;
                        for r in raw
                            .rows
                            .iter()
                            .filter(|r| r.start_ns >= t0 && r.start_ns < t1)
                        {
                            totals
                                .entry((lane, r.name))
                                .or_insert_with(|| NameAgg {
                                    name: r.name,
                                    ..Default::default()
                                })
                                .add_row(r);
                        }
                    }
                }
                progress.done.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(Some(
            totals
                .into_iter()
                .map(|((lane, _), agg)| LaneAgg { lane, agg })
                .collect(),
        ))
    }
}

/// Emit the items of a start-sorted slice that overlap `[t0, t1]`.
///
/// Items of one track are disjoint, so their ends are sorted too and the first
/// one reaching `t0` is found by bisection; a few overlapping items (GPU
/// frames placed by estimate) are caught by stepping back.
fn push_range<T>(
    items: &[T],
    t0: u64,
    t1: u64,
    range: impl Fn(&T) -> (u64, u64),
    mut emit: impl FnMut(&T),
) {
    let mut from = items.partition_point(|i| range(i).1 < t0);
    let mut back = 0;
    while from > 0 && back < 8 {
        from -= 1;
        back += 1;
    }
    for item in &items[from..] {
        let (start, end) = range(item);
        if start > t1 {
            break;
        }
        if end >= t0 {
            emit(item);
        }
    }
}

/// Merge neighbouring items that would share pixels, so what is drawn is
/// bounded by the width in pixels, not by the number of spans. Items must be
/// in start order. Items narrower than `min_px` pixels join their neighbour
/// when the gap between them is under a pixel; a merged item keeps the
/// longest member's name.
pub fn coalesce(items: &mut Vec<Item>, ns_per_px: f64, min_px: f64) {
    if items.len() < 2 || ns_per_px <= 0.0 {
        return;
    }
    let narrow = (ns_per_px * min_px) as u64;
    let gap = ns_per_px as u64;
    let mut kept = 0;
    for i in 1..items.len() {
        let next = items[i];
        let current = &mut items[kept];
        let current_len = current.end_ns.saturating_sub(current.start_ns);
        let next_len = next.end_ns.saturating_sub(next.start_ns);
        if !current.is_loading()
            && !next.is_loading()
            && current_len < narrow
            && next_len < narrow
            && next.start_ns <= current.end_ns.saturating_add(gap)
        {
            current.end_ns = current.end_ns.max(next.end_ns);
            current.busy_ns += next.busy_ns;
            current.count += next.count;
            current.parent_scope_id = 0;
            if next.longest_ns > current.longest_ns {
                current.longest_ns = next.longest_ns;
                current.name = next.name;
                current.scope_id = next.scope_id;
            }
        } else {
            kept += 1;
            items[kept] = next;
        }
    }
    items.truncate(kept + 1);
}
