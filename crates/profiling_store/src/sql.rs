//! A recording as the earlier SQLite form: a read-only virtual table
//! `profile_events` with the same columns (and `self_ns`), so SQL written for
//! that form runs unchanged. Constraints on `start_ns`, `name` and
//! `thread_id` skip the chunks that cannot match.
//!
//! Frame marks appear as the `__FRAME_MARKER__` rows they used to be
//! (`start_ns` is when the frame ended; `thread_name` is the stream).

use std::borrow::Cow;
use std::ffi::CStr;
use std::marker::PhantomData;
use std::os::raw::c_int;
use std::sync::Arc;

use rusqlite::vtab::{
    sqlite3_vtab, sqlite3_vtab_cursor, Context, Filters, IndexConstraintOp, IndexInfo, Module,
    VTab, VTabConnection, VTabCursor,
};
use rusqlite::{Connection, Error, Result};

use crate::model::{RawChunk, Row, StrId};
use crate::reader::Recording;

const SCHEMA: &CStr = c"CREATE TABLE x(id INTEGER, scope_id INTEGER, parent_scope_id INTEGER, \
    name TEXT, thread_id INTEGER, thread_name TEXT, process_id INTEGER, parent_name TEXT, \
    start_ns INTEGER, duration_ns INTEGER, depth INTEGER, location TEXT, metadata TEXT, \
    track_name TEXT, self_ns INTEGER)";
const COL_NAME: c_int = 3;
const COL_THREAD: c_int = 4;
const COL_START: c_int = 8;

const MARKER: &str = "__FRAME_MARKER__";

// Bits of the plan number: which constraints `filter` gets, in this order.
const LOWER: c_int = 1;
const UPPER: c_int = 2;
const BY_NAME: c_int = 4;
const BY_THREAD: c_int = 8;

/// An in-memory database whose `profile_events` is `recording`, with the
/// `session_metadata` table the earlier form had.
pub fn open(recording: Arc<Recording>) -> Result<Connection> {
    let conn = Connection::open_in_memory()?;
    conn.execute_batch(
        "CREATE TABLE session_metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?;
    for (key, value) in [
        ("format", crate::EXTENSION.to_owned()),
        ("start_unix_ns", recording.totals.t_min.to_string()),
        ("events", recording.totals.events.to_string()),
        ("records_lost", recording.totals.lost.to_string()),
        ("recovered", recording.recovered.to_string()),
    ] {
        conn.execute(
            "INSERT INTO session_metadata (key, value) VALUES (?1, ?2)",
            (key, value),
        )?;
    }
    const MODULE: Module<Table> = Module::eponymous_only_module();
    conn.create_module(c"profile_events", &MODULE, Some(recording))?;
    conn.execute_batch("PRAGMA query_only = ON;")?;
    Ok(conn)
}

#[repr(C)]
struct Table {
    /// Must be first.
    base: sqlite3_vtab,
    recording: Arc<Recording>,
}

// SAFETY: `base` is the first field of the `repr(C)` struct, as SQLite
// requires, and the table is read-only.
unsafe impl<'vtab> VTab<'vtab> for Table {
    type Aux = Arc<Recording>;
    type Cursor = Cursor<'vtab>;

    fn connect(
        _db: &mut VTabConnection,
        aux: Option<&Self::Aux>,
        _module: &[u8],
        _database: &[u8],
        _table: &[u8],
        _args: &[&[u8]],
    ) -> Result<(Cow<'static, CStr>, Self)> {
        let recording = aux
            .cloned()
            .ok_or_else(|| Error::ModuleError("no recording".into()))?;
        Ok((
            Cow::Borrowed(SCHEMA),
            Self {
                base: sqlite3_vtab::default(),
                recording,
            },
        ))
    }

    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut found: [Option<usize>; 4] = [None; 4];
        for (i, c) in info.constraints().enumerate() {
            if !c.is_usable() {
                continue;
            }
            let slot = match (c.column(), c.operator()) {
                (
                    COL_START,
                    IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_GE
                    | IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_GT,
                ) => 0,
                (
                    COL_START,
                    IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_LE
                    | IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_LT,
                ) => 1,
                (COL_NAME, IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_EQ) => 2,
                (COL_THREAD, IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_EQ) => 3,
                _ => continue,
            };
            found[slot].get_or_insert(i);
        }
        let mut plan = 0;
        let mut argument = 1;
        let mut cost = self.recording.totals.events.max(1) as f64;
        for (slot, bit) in [LOWER, UPPER, BY_NAME, BY_THREAD].into_iter().enumerate() {
            let Some(i) = found[slot] else { continue };
            plan |= bit;
            // SQLite still checks each row (`omit` stays false): the filter
            // only skips chunks.
            info.constraint_usage(i).set_argv_index(argument);
            argument += 1;
            cost /= if bit == BY_NAME { 20.0 } else { 4.0 };
        }
        info.set_idx_num(plan);
        info.set_estimated_cost(cost.max(1.0));
        info.set_estimated_rows(cost.max(1.0) as i64);
        Ok(true)
    }

    fn open(&'vtab mut self) -> Result<Cursor<'vtab>> {
        Ok(Cursor {
            base: sqlite3_vtab_cursor::default(),
            recording: self.recording.clone(),
            plan: Vec::new(),
            next_chunk: 0,
            chunk: None,
            row: 0,
            track: 0,
            marker: None,
            markers: false,
            rowid: 0,
            lower: i64::MIN,
            upper: i64::MAX,
            name: None,
            thread: None,
            done: true,
            life: PhantomData,
        })
    }
}

#[repr(C)]
struct Cursor<'vtab> {
    /// Must be first.
    base: sqlite3_vtab_cursor,
    recording: Arc<Recording>,
    /// (track, chunk index) still to scan.
    plan: Vec<(u32, usize)>,
    next_chunk: usize,
    chunk: Option<Arc<RawChunk>>,
    row: usize,
    track: u32,
    /// (stream, frame) of the next frame-marker row.
    marker: Option<(usize, usize)>,
    markers: bool,
    rowid: i64,
    lower: i64,
    upper: i64,
    name: Option<StrId>,
    thread: Option<i64>,
    done: bool,
    life: PhantomData<&'vtab Table>,
}

impl Cursor<'_> {
    fn row_matches(&self, r: &Row) -> bool {
        let start = r.start_ns as i64;
        start >= self.lower && start <= self.upper && self.name.is_none_or(|n| r.name == n)
    }

    /// Move to the next matching raw row, or on to the frame markers.
    fn settle(&mut self) -> Result<()> {
        loop {
            if let Some(chunk) = &self.chunk {
                while self.row < chunk.rows.len() && !self.row_matches(&chunk.rows[self.row]) {
                    self.row += 1;
                }
                if self.row < chunk.rows.len() {
                    self.done = false;
                    return Ok(());
                }
                self.chunk = None;
            }
            let Some(&(track, i)) = self.plan.get(self.next_chunk) else {
                break;
            };
            self.next_chunk += 1;
            let index = &self.recording.index[track as usize];
            // The aggregate says which names a chunk holds.
            if let (Some(name), Some(block)) = (self.name, index.aggregate_of(i)) {
                let aggs = self
                    .recording
                    .aggregates(block)
                    .map_err(|e| Error::ModuleError(e.to_string()))?;
                if !aggs.iter().any(|a| a.name == name) {
                    continue;
                }
            }
            self.chunk = Some(
                self.recording
                    .raw_uncached(index.raw.chunks[i])
                    .map_err(|e| Error::ModuleError(e.to_string()))?,
            );
            self.row = 0;
            self.track = track;
        }
        // Then the frame markers.
        if self.markers {
            let (mut stream, mut frame) = self.marker.unwrap_or((0, 0));
            while let Some(s) = self.recording.streams.get(stream) {
                while let Some(f) = s.frames.get(frame) {
                    let end = f.end_ns() as i64;
                    if end >= self.lower
                        && end <= self.upper
                        && self.thread.is_none_or(|t| t == f.thread_id as i64)
                    {
                        self.marker = Some((stream, frame));
                        self.done = false;
                        return Ok(());
                    }
                    frame += 1;
                }
                stream += 1;
                frame = 0;
            }
        }
        self.done = true;
        Ok(())
    }
}

// SAFETY: `base` is the first field of the `repr(C)` struct, as SQLite
// requires.
unsafe impl VTabCursor for Cursor<'_> {
    fn filter(&mut self, plan: c_int, _text: Option<&str>, args: &Filters<'_>) -> Result<()> {
        let recording = self.recording.clone();
        let mut values = args.iter();
        let mut number = || -> i64 {
            match values.next() {
                Some(rusqlite::types::ValueRef::Integer(v)) => v,
                Some(rusqlite::types::ValueRef::Real(v)) => v as i64,
                _ => 0,
            }
        };
        self.lower = if plan & LOWER != 0 {
            number()
        } else {
            i64::MIN
        };
        self.upper = if plan & UPPER != 0 {
            number()
        } else {
            i64::MAX
        };
        let mut empty = false;
        let mut name_text = None;
        self.name = None;
        if plan & BY_NAME != 0 {
            let text = match values.next() {
                Some(rusqlite::types::ValueRef::Text(t)) => String::from_utf8_lossy(t).into_owned(),
                _ => String::new(),
            };
            self.name = recording
                .strings
                .iter()
                .position(|s| **s == *text)
                .map(|i| i as StrId);
            empty = self.name.is_none();
            name_text = Some(text);
        }
        self.thread = None;
        if plan & BY_THREAD != 0 {
            self.thread = match values.next() {
                Some(rusqlite::types::ValueRef::Integer(v)) => Some(v),
                _ => None,
            };
        }
        self.markers = name_text.as_deref().is_none_or(|n| n == MARKER);
        self.marker = None;
        self.chunk = None;
        self.next_chunk = 0;
        self.rowid = 0;
        self.plan.clear();
        if !empty {
            let from = self.lower.max(0) as u64;
            let to = self.upper.max(0) as u64;
            for (track, index) in recording.index.iter().enumerate() {
                let lane = &recording.lanes[recording.tracks[track].lane as usize];
                if self.thread.is_some_and(|t| t != lane.thread_id as i64) {
                    continue;
                }
                for i in index.raw.overlapping(from, to) {
                    self.plan.push((track as u32, i));
                }
            }
        }
        self.settle()
    }

    fn next(&mut self) -> Result<()> {
        self.rowid += 1;
        if self.chunk.is_some() {
            self.row += 1;
        } else if let Some((stream, frame)) = self.marker {
            self.marker = Some((stream, frame + 1));
        }
        self.settle()
    }

    fn eof(&self) -> bool {
        self.done
    }

    fn column(&self, ctx: &mut Context, column: c_int) -> Result<()> {
        let recording = &self.recording;
        let text = |ctx: &mut Context, id: StrId| -> Result<()> {
            if id == 0 {
                ctx.set_result(&rusqlite::types::Null)
            } else {
                ctx.set_result(&recording.string(id))
            }
        };
        if let Some(chunk) = &self.chunk {
            let r = chunk.rows[self.row];
            let track = recording.tracks[self.track as usize];
            let lane = &recording.lanes[track.lane as usize];
            return match column {
                0 => ctx.set_result(&(self.rowid + 1)),
                1 => ctx.set_result(&(r.scope_id as i64)),
                2 => ctx.set_result(&(r.parent_scope_id != 0).then_some(r.parent_scope_id as i64)),
                COL_NAME => ctx.set_result(&recording.string(r.name)),
                COL_THREAD => ctx.set_result(&(lane.thread_id as i64)),
                5 => text(ctx, r.thread_name),
                6 => ctx.set_result(&i64::from(lane.process_id)),
                7 => text(ctx, r.parent_name),
                COL_START => ctx.set_result(&(r.start_ns as i64)),
                9 => ctx.set_result(&(r.duration_ns as i64)),
                10 => ctx.set_result(&i64::from(track.depth)),
                11 => text(ctx, r.location),
                12 => ctx.set_result(&chunk.metadata_of(&r)),
                13 => text(ctx, lane.track_name),
                _ => ctx.set_result(&(r.self_ns as i64)),
            };
        }
        let Some((stream, frame)) = self.marker else {
            return ctx.set_result(&rusqlite::types::Null);
        };
        let s = &recording.streams[stream];
        let f = s.frames[frame];
        match column {
            0 => ctx.set_result(&(self.rowid + 1)),
            1 => ctx.set_result(&0i64),
            COL_NAME => ctx.set_result(&MARKER),
            COL_THREAD => ctx.set_result(&(f.thread_id as i64)),
            5 => text(ctx, s.name),
            6 => ctx.set_result(&i64::from(f.process_id)),
            COL_START => ctx.set_result(&(f.end_ns() as i64)),
            9 | 14 => ctx.set_result(&(f.duration_ns as i64)),
            10 => ctx.set_result(&0i64),
            _ => ctx.set_result(&rusqlite::types::Null),
        }
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.rowid + 1)
    }
}
