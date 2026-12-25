//! Converting a recording of the earlier SQLite form (`profile_events`).
//!
//! The rows are streamed in the order the scopes ended, so memory stays
//! bounded however large the file is (SQLite sorts with temporary files).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use profiling_api::records::{FrameMark, Record};
use profiling_api::ProfileEvent;
use rusqlite::{Connection, OpenFlags};

use crate::query::Progress;
use crate::writer::{Writer, WriterStats};

const MARKER: &str = "__FRAME_MARKER__";

fn sql(e: rusqlite::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("sqlite: {e}"))
}

/// Where the converted form of `database` is kept: a `.cache` folder beside
/// it, named after its size and time so a changed file converts again.
pub fn cache_path(database: &Path) -> io::Result<PathBuf> {
    let meta = std::fs::metadata(database)?;
    let stamp = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    let stem = database
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("recording");
    Ok(database
        .parent()
        .unwrap_or(Path::new("."))
        .join(".cache")
        .join(format!(
            "{stem}-{}-{stamp}.{}",
            meta.len(),
            crate::EXTENSION
        )))
}

/// The converted recording of `database`, converting it first if needed.
/// `None` when cancelled.
pub fn open_cached(database: &Path, progress: &Progress) -> io::Result<Option<PathBuf>> {
    let cache = cache_path(database)?;
    if cache.exists() {
        return Ok(Some(cache));
    }
    if let Some(dir) = cache.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // A partial file must not be taken for a finished conversion.
    let partial = cache.with_extension("partial");
    match convert(database, &partial, progress)? {
        Some(_) => {
            std::fs::rename(&partial, &cache)?;
            Ok(Some(cache))
        }
        None => {
            let _ = std::fs::remove_file(&partial);
            Ok(None)
        }
    }
}

/// Convert `database` into `out`. `None` when cancelled.
pub fn convert(
    database: &Path,
    out: &Path,
    progress: &Progress,
) -> io::Result<Option<WriterStats>> {
    let conn = Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(sql)?;
    let mut columns = std::collections::HashSet::new();
    {
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_table_info('profile_events')")
            .map_err(sql)?;
        let names = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(sql)?;
        for name in names {
            columns.insert(name.map_err(sql)?);
        }
    }
    if columns.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "this database has no profile_events table",
        ));
    }
    // Older recordings lack the columns added for logical scope identity.
    let column = |name: &str, fallback: &str| {
        if columns.contains(name) {
            name.to_owned()
        } else {
            format!("{fallback} AS {name}")
        }
    };
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM profile_events", [], |r| r.get(0))
        .map_err(sql)?;
    progress.total.store(total.max(0) as u64, Ordering::Relaxed);
    progress.done.store(0, Ordering::Relaxed);
    let query = format!(
        "SELECT {}, {}, name, thread_id, thread_name, process_id, parent_name, start_ns, \
         duration_ns, depth, location, metadata, {}, rowid FROM profile_events \
         ORDER BY start_ns + duration_ns",
        column("scope_id", "0"),
        column("parent_scope_id", "NULL"),
        column("track_name", "NULL"),
    );
    let mut stmt = conn.prepare(&query).map_err(sql)?;
    let mut rows = stmt.query([]).map_err(sql)?;
    let mut writer = Writer::create(out)?;
    let mut seen = 0u64;
    while let Some(row) = rows.next().map_err(sql)? {
        seen += 1;
        if seen.is_multiple_of(8192) {
            progress.done.store(seen, Ordering::Relaxed);
            if progress.cancelled() {
                return Ok(None);
            }
        }
        let get = |i: usize| -> io::Result<i64> { row.get::<_, i64>(i).map_err(sql) };
        let text = |i: usize| -> io::Result<Option<String>> {
            row.get::<_, Option<String>>(i).map_err(sql)
        };
        let name: String = row.get(2).map_err(sql)?;
        let thread_id = get(3)? as u64;
        let thread_name = text(4)?;
        let process_id = get(5)? as u32;
        let start_ns = get(7)? as u64;
        let duration_ns = get(8)? as u64;
        if name == MARKER {
            // A marker is published when its frame ends; each thread that
            // marks frames is a stream of its own.
            let stream = thread_name
                .clone()
                .map_or_else(|| "Frame".to_owned(), |t| format!("Frame · {t}"));
            writer.record(&Record::Frame(FrameMark {
                stream,
                start_ns: start_ns.saturating_sub(duration_ns),
                duration_ns,
                thread_id,
                process_id,
            }));
            continue;
        }
        let mut scope_id = get(0)? as u64;
        if scope_id == 0 {
            // Identity did not exist yet: give each row its own, past any real
            // one, so lookups by id stay unambiguous.
            scope_id = (1 << 62) + get(13)? as u64;
        }
        writer.event(&ProfileEvent {
            scope_id,
            parent_scope_id: row.get::<_, Option<i64>>(1).map_err(sql)?.map(|p| p as u64),
            name,
            thread_id,
            thread_name,
            process_id,
            parent_name: text(6)?,
            start_ns,
            duration_ns,
            depth: get(9)?.max(0) as u32,
            location: text(10)?,
            metadata: text(11)?,
            track_name: text(12)?,
        });
        if let Some(e) = writer.error() {
            return Err(io::Error::new(e.kind(), e.to_string()));
        }
    }
    progress.done.store(seen, Ordering::Relaxed);
    writer.finish().map(Some)
}
