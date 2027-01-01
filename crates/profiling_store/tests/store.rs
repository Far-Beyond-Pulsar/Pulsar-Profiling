//! A recording gives back what was written, whatever level or path reads it.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use profiling_api::records::{AllocKind, Record};
use profiling_api::ProfileEvent;
use profiling_store::synth::{generate, Collect, Config};
use profiling_store::{Fetch, Progress, Recording, Writer, LOD_LEVELS};

type Key = (u64, u64);

fn config() -> Config {
    Config {
        frames: 900,
        spans_per_frame: 300,
        ..Default::default()
    }
}

/// Everything a `ProfileEvent` holds, as one comparable line.
#[allow(clippy::too_many_arguments)]
fn line(
    scope: u64,
    parent: u64,
    name: &str,
    thread: u64,
    thread_name: &str,
    process: u32,
    parent_name: &str,
    start: u64,
    duration: u64,
    depth: u32,
    location: &str,
    metadata: &str,
    track: &str,
) -> String {
    format!(
        "{scope}|{parent}|{name}|{thread}|{thread_name}|{process}|{parent_name}|{start}|{duration}|{depth}|{location}|{metadata}|{track}"
    )
}

fn expected(e: &ProfileEvent) -> String {
    line(
        e.scope_id,
        e.parent_scope_id.unwrap_or(0),
        &e.name,
        e.thread_id,
        e.thread_name.as_deref().unwrap_or(""),
        e.process_id,
        e.parent_name.as_deref().unwrap_or(""),
        e.start_ns,
        e.duration_ns,
        e.depth,
        e.location.as_deref().unwrap_or(""),
        e.metadata.as_deref().unwrap_or(""),
        e.track_name.as_deref().unwrap_or(""),
    )
}

struct Fixture {
    _dir: tempfile::TempDir,
    path: PathBuf,
    truth: Collect,
}

fn write(config: &Config) -> Fixture {
    let mut truth = Collect::default();
    generate(config, &mut truth);
    // Metadata is rare in the generator: give some scopes their own.
    for (i, e) in truth.events.iter_mut().enumerate() {
        if i % 97 == 0 {
            e.metadata = Some(format!("n={i}"));
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.pprec");
    let mut writer = Writer::create(&path).unwrap();
    for e in &truth.events {
        writer.event(e);
    }
    for r in &truth.records {
        writer.record(r);
    }
    let stats = writer.finish().unwrap();
    assert_eq!(stats.events, truth.events.len() as u64);
    Fixture {
        _dir: dir,
        path,
        truth,
    }
}

fn read_all(recording: &Recording) -> BTreeMap<Key, String> {
    let mut out = BTreeMap::new();
    recording
        .for_each_span(
            0,
            u64::MAX,
            &Progress::default(),
            |_| true,
            |track, chunk, r| {
                let t = recording.tracks[track as usize];
                let lane = recording.lanes[t.lane as usize];
                out.insert(
                    (r.start_ns, r.scope_id),
                    line(
                        r.scope_id,
                        r.parent_scope_id,
                        recording.string(r.name),
                        lane.thread_id,
                        recording.string(r.thread_name),
                        lane.process_id,
                        recording.string(r.parent_name),
                        r.start_ns,
                        r.duration_ns,
                        t.depth,
                        recording.string(r.location),
                        chunk.metadata_of(r).unwrap_or(""),
                        recording.string(lane.track_name),
                    ),
                );
            },
        )
        .unwrap();
    out
}

#[test]
fn every_event_field_survives() {
    let f = write(&config());
    let recording = Recording::open(&f.path).unwrap();
    assert!(!recording.recovered);
    let got = read_all(&recording);
    assert_eq!(got.len(), f.truth.events.len());
    for e in &f.truth.events {
        assert_eq!(got.get(&(e.start_ns, e.scope_id)), Some(&expected(e)));
    }
}

#[test]
fn self_time_is_the_duration_less_the_children() {
    let f = write(&config());
    let recording = Recording::open(&f.path).unwrap();
    let mut children: HashMap<u64, u64> = HashMap::new();
    for e in &f.truth.events {
        if let (Some(p), true) = (e.parent_scope_id, e.depth > 0) {
            *children.entry(p).or_default() += e.duration_ns;
        }
    }
    let mut checked = 0;
    recording
        .for_each_span(
            0,
            u64::MAX,
            &Progress::default(),
            |_| true,
            |_, _, r| {
                let c = children.get(&r.scope_id).copied().unwrap_or(0);
                assert_eq!(r.self_ns, r.duration_ns.saturating_sub(c));
                checked += 1;
            },
        )
        .unwrap();
    assert_eq!(checked, f.truth.events.len());
}

#[test]
fn an_aggregation_over_any_range_equals_a_scan() {
    let f = write(&config());
    let recording = Recording::open(&f.path).unwrap();
    let first = recording.totals.t_min;
    let span = recording.totals.t_max - first;
    for (a, b) in [(0, 1000), (137, 141), (250, 900), (999, 1000), (0, 1)] {
        let t0 = first + span / 1000 * a;
        let t1 = if b == 1000 {
            u64::MAX
        } else {
            first + span / 1000 * b
        };
        let got = recording
            .aggregate(t0, t1, &Progress::default(), |_| true)
            .unwrap()
            .unwrap();
        let mut want: BTreeMap<(u64, String), (u64, u64, u64)> = BTreeMap::new();
        for e in f
            .truth
            .events
            .iter()
            .filter(|e| e.start_ns >= t0 && e.start_ns < t1)
        {
            let w = want.entry((e.thread_id, e.name.clone())).or_default();
            w.0 += 1;
            w.1 += e.duration_ns;
            w.2 = w.2.max(e.duration_ns);
        }
        let got: BTreeMap<(u64, String), (u64, u64, u64)> = got
            .iter()
            .map(|g| {
                (
                    (
                        recording.lanes[g.lane as usize].thread_id,
                        recording.string(g.agg.name).to_owned(),
                    ),
                    (g.agg.calls, g.agg.total_ns, g.agg.max_ns),
                )
            })
            .collect();
        assert_eq!(got, want, "range {a}..{b}");
    }
}

#[test]
fn a_cancelled_aggregation_gives_nothing() {
    let f = write(&config());
    let recording = Recording::open(&f.path).unwrap();
    let progress = Progress::default();
    progress
        .cancel
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(recording
        .aggregate(0, u64::MAX, &progress, |_| true)
        .unwrap()
        .is_none());
}

/// Every level of detail accounts for every span of its track, and what is
/// asked for at a zoom is bounded by the screen, not the data.
#[test]
fn levels_of_detail_cover_every_span_and_stay_screen_sized() {
    let f = write(&Config {
        frames: 2400,
        spans_per_frame: 500,
        ..Default::default()
    });
    let recording = Recording::open(&f.path).unwrap();
    let mut levels_seen = [false; LOD_LEVELS];
    for (id, index) in recording.index.iter().enumerate() {
        let spans = index.span_count();
        for (level, list) in index.lod.iter().enumerate() {
            let Some(list) = list else { continue };
            levels_seen[level] = true;
            let mut count = 0u64;
            let mut busy = 0u64;
            for &c in &list.chunks {
                for b in recording.blocks(c).unwrap().iter() {
                    count += u64::from(b.count);
                    busy += b.busy_ns;
                    assert!(b.end_ns >= b.start_ns);
                    assert!(
                        b.count == 1
                            || b.end_ns - b.start_ns <= profiling_store::LOD_WIDTHS_NS[level],
                        "a merged block is no wider than its level"
                    );
                }
            }
            assert_eq!(count, spans, "track {id} level {level}");
            let truth: u64 = index
                .raw
                .chunks
                .iter()
                .map(|&c| {
                    recording
                        .raw(c)
                        .unwrap()
                        .rows
                        .iter()
                        .map(|r| r.duration_ns)
                        .sum::<u64>()
                })
                .sum();
            assert_eq!(busy, truth);
        }
    }
    assert!(levels_seen.iter().filter(|s| **s).count() >= 4);
    let (t0, t1) = (recording.totals.t_min, recording.totals.t_max);
    let width_px = 1600.0;
    for zoom in [1u64, 10, 100, 1000] {
        let end = t0 + (t1 - t0) / zoom;
        let ns_per_px = (end - t0) as f64 / width_px;
        for track in 0..recording.tracks.len() as u32 {
            let mut items = Vec::new();
            let mut missing = Vec::new();
            recording
                .visible(
                    track,
                    t0,
                    end,
                    ns_per_px,
                    Fetch::Read,
                    &mut items,
                    &mut missing,
                )
                .unwrap();
            assert!(missing.is_empty());
            assert!(
                items.len() < 4 * width_px as usize + 64,
                "track {track} at 1/{zoom}: {} items",
                items.len()
            );
        }
    }
}

/// The UI path: without reading, the view reports what it needs and shows
/// something for the range meanwhile; once loaded it matches a reading query.
#[test]
fn a_cache_only_query_reports_what_it_lacks_then_matches() {
    let f = write(&config());
    let recording = Recording::open(&f.path).unwrap();
    recording.load_overview().unwrap();
    let (t0, t1) = (recording.totals.t_min, recording.totals.t_min + 100_000_000);
    let ns_per_px = (t1 - t0) as f64 / 1200.0;
    for track in 0..recording.tracks.len() as u32 {
        let mut items = Vec::new();
        let mut missing = Vec::new();
        recording
            .visible(
                track,
                t0,
                t1,
                ns_per_px,
                Fetch::CacheOnly,
                &mut items,
                &mut missing,
            )
            .unwrap();
        if !missing.is_empty() {
            assert!(!items.is_empty(), "a hole is covered while it loads");
            for r in &missing {
                recording.load(r).unwrap();
            }
        }
        let mut after = Vec::new();
        let mut still = Vec::new();
        recording
            .visible(
                track,
                t0,
                t1,
                ns_per_px,
                Fetch::CacheOnly,
                &mut after,
                &mut still,
            )
            .unwrap();
        let mut read = Vec::new();
        recording
            .visible(
                track,
                t0,
                t1,
                ns_per_px,
                Fetch::Read,
                &mut read,
                &mut Vec::new(),
            )
            .unwrap();
        assert!(still.is_empty());
        assert_eq!(after, read);
    }
}

#[test]
fn the_cache_keeps_its_budget() {
    let f = write(&config());
    let budget = 2 << 20;
    let recording = Recording::open_with(&f.path, budget).unwrap();
    for index in &recording.index {
        for &c in &index.raw.chunks {
            recording.raw(c).unwrap();
            let stats = recording.cache_stats();
            assert!(stats.bytes <= budget, "{} > {budget}", stats.bytes);
        }
    }
    assert!(recording.cache_stats().evictions > 0);
}

#[test]
fn frames_memory_links_gaps_and_headset_come_back() {
    let f = write(&Config {
        frames: 5200,
        spans_per_frame: 60,
        ..Default::default()
    });
    let recording = Recording::open(&f.path).unwrap();
    let mut frames: BTreeMap<&str, usize> = BTreeMap::new();
    let (mut links, mut gaps, mut headset) = (0, 0, 0);
    for r in &f.truth.records {
        match r {
            Record::Frame(m) => *frames.entry(m.stream.as_str()).or_default() += 1,
            Record::Link(_) => links += 1,
            Record::Gap(g) => gaps += g.lost,
            Record::Headset(_) => headset += 1,
            _ => {}
        }
    }
    let got: BTreeMap<&str, usize> = recording
        .streams
        .iter()
        .map(|s| (recording.string(s.name), s.frames.len()))
        .collect();
    assert_eq!(got, frames);
    assert_eq!(recording.links_in(0, u64::MAX).unwrap().len(), links);
    assert_eq!(recording.totals.lost, gaps);
    assert_eq!(recording.gaps.iter().map(|g| g.lost).sum::<u64>(), gaps);
    assert_eq!(recording.headset.len(), headset);
    let series = &recording.memory[0];
    assert!(series.points.last().unwrap().video_allocated.unwrap() > 1 << 30);
    assert!(series.owners_at(u64::MAX).unwrap().len() == 8);

    // The live allocations at any time equal a replay of every event.
    let all: Vec<_> = f
        .truth
        .records
        .iter()
        .filter_map(|r| match r {
            Record::Alloc(a) => Some(a),
            _ => None,
        })
        .collect();
    assert!(all.len() > 3000);
    for at in [0.0, 0.03, 0.41, 0.77, 1.0] {
        let t = recording.totals.t_min
            + ((recording.totals.t_max - recording.totals.t_min) as f64 * at) as u64;
        let mut live = HashMap::new();
        for a in &all {
            if a.t_ns > t && a.kind != AllocKind::Baseline {
                continue;
            }
            if a.kind == AllocKind::Free {
                live.remove(&a.id);
            } else {
                live.insert(a.id, a.size);
            }
        }
        let got: HashMap<u64, u64> = recording
            .allocations_at(t)
            .unwrap()
            .into_iter()
            .map(|(id, a)| (id, a.size))
            .collect();
        assert_eq!(got, live, "at {at}");
    }
}

/// A recording cut off mid-write opens, with what was flushed intact.
#[test]
fn an_unfinished_recording_opens_with_what_was_flushed() {
    let f = write(&config());
    let bytes = std::fs::read(&f.path).unwrap();
    let truth: BTreeMap<Key, String> = f
        .truth
        .events
        .iter()
        .map(|e| ((e.start_ns, e.scope_id), expected(e)))
        .collect();
    for fraction in [0.3, 0.7, 0.999] {
        let cut = f
            .path
            .with_extension(format!("cut{}", (fraction * 1000.0) as u32));
        std::fs::write(&cut, &bytes[..(bytes.len() as f64 * fraction) as usize]).unwrap();
        let recording = Recording::open(&cut).unwrap();
        assert!(recording.recovered);
        let got = read_all(&recording);
        assert!(got.len() as u64 == recording.totals.events && !got.is_empty());
        for (key, line) in &got {
            assert_eq!(truth.get(key), Some(line));
        }
    }
    // Garbage is refused, not read.
    std::fs::write(&f.path, b"not a recording at all, definitely").unwrap();
    assert!(Recording::open(&f.path).is_err());
}

/// Corrupt bytes anywhere give an error or a shorter recording, never a
/// panic.
#[test]
fn corrupt_bytes_never_panic() {
    let f = write(&Config {
        frames: 60,
        spans_per_frame: 100,
        ..Default::default()
    });
    let bytes = std::fs::read(&f.path).unwrap();
    let mut seed = 12345u64;
    let path = f.path.with_extension("bad");
    for _ in 0..200 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let mut bad = bytes.clone();
        let at = (seed >> 7) as usize % bad.len();
        let end = (at + 1 + (seed >> 40) as usize % 64).min(bad.len());
        for b in &mut bad[at..end] {
            *b ^= (seed >> 13) as u8 | 1;
        }
        std::fs::write(&path, &bad).unwrap();
        if let Ok(recording) = Recording::open(&path) {
            let _ = recording.aggregate(0, u64::MAX, &Progress::default(), |_| true);
            for track in 0..recording.tracks.len() as u32 {
                let _ = recording.visible(
                    track,
                    0,
                    u64::MAX,
                    1.0e9,
                    Fetch::Read,
                    &mut Vec::new(),
                    &mut Vec::new(),
                );
            }
            let _ = recording.allocations_at(u64::MAX);
        }
    }
}

#[test]
fn the_sql_table_matches_the_events() {
    let f = write(&config());
    let recording = Arc::new(Recording::open(&f.path).unwrap());
    let conn = profiling_store::sql::open(recording.clone()).unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM profile_events WHERE name != '__FRAME_MARKER__'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count as usize, f.truth.events.len());
    let markers: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM profile_events WHERE name = '__FRAME_MARKER__'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(markers, 3 * 900);
    // Constraints the table pushes down give what a scan gives.
    let (lo, hi) = (
        recording.totals.t_min + 1_000_000_000,
        recording.totals.t_min + 2_000_000_000,
    );
    let (n, total): (i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), SUM(duration_ns) FROM profile_events \
             WHERE start_ns >= ?1 AND start_ns < ?2 AND name = 'record passes' AND thread_id = 102",
            [lo as i64, hi as i64],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let want: Vec<_> = f
        .truth
        .events
        .iter()
        .filter(|e| {
            e.start_ns >= lo && e.start_ns < hi && e.name == "record passes" && e.thread_id == 102
        })
        .collect();
    assert_eq!(n as usize, want.len());
    assert_eq!(
        total as u64,
        want.iter().map(|e| e.duration_ns).sum::<u64>()
    );
    let none: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM profile_events WHERE name = 'no such scope'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(none, 0);
    assert!(conn.execute("DELETE FROM profile_events", []).is_err());
}

/// A recording of the earlier SQLite form opens through conversion with the
/// same events and its frame markers as a stream.
#[test]
fn an_sqlite_recording_converts() {
    let mut truth = Collect::default();
    generate(
        &Config {
            frames: 120,
            spans_per_frame: 150,
            memory: false,
            ..Default::default()
        },
        &mut truth,
    );
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("flamegraph_old.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE profile_events (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, \
             thread_id INTEGER NOT NULL, thread_name TEXT, process_id INTEGER NOT NULL, parent_name TEXT, \
             start_ns INTEGER NOT NULL, duration_ns INTEGER NOT NULL, depth INTEGER NOT NULL, \
             location TEXT, metadata TEXT, scope_id INTEGER NOT NULL DEFAULT 0, parent_scope_id INTEGER, track_name TEXT)",
        )
        .unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO profile_events (name, thread_id, thread_name, process_id, parent_name, start_ns, \
                     duration_ns, depth, location, metadata, scope_id, parent_scope_id, track_name) \
                     VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
                )
                .unwrap();
            for e in &truth.events {
                stmt.execute(rusqlite::params![
                    e.name,
                    e.thread_id as i64,
                    e.thread_name,
                    e.process_id,
                    e.parent_name,
                    e.start_ns as i64,
                    e.duration_ns as i64,
                    e.depth,
                    e.location,
                    e.metadata,
                    e.scope_id as i64,
                    e.parent_scope_id.map(|p| p as i64),
                    e.track_name
                ])
                .unwrap();
            }
            for i in 0..50i64 {
                let end = 1_800_000_000_000_000_000i64 + i * 8_000_000 + 7_000_000;
                stmt.execute(rusqlite::params![
                    "__FRAME_MARKER__",
                    102i64,
                    "Helio Runtimes",
                    4242u32,
                    Option::<String>::None,
                    end,
                    7_000_000i64,
                    0u32,
                    Option::<String>::None,
                    Option::<String>::None,
                    0i64,
                    Option::<i64>::None,
                    Option::<String>::None
                ])
                .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    let path = profiling_store::import::open_cached(&db, &Progress::default())
        .unwrap()
        .unwrap();
    let recording = Recording::open(&path).unwrap();
    let got = read_all(&recording);
    assert_eq!(got.len(), truth.events.len());
    for e in &truth.events {
        assert_eq!(got.get(&(e.start_ns, e.scope_id)), Some(&expected(e)));
    }
    assert_eq!(recording.streams.len(), 1);
    assert_eq!(
        recording.string(recording.streams[0].name),
        "Frame · Helio Runtimes"
    );
    assert_eq!(recording.streams[0].frames.len(), 50);
    assert_eq!(
        recording.streams[0].frames[0].start_ns,
        1_800_000_000_000_000_000
    );
    assert!(recording.memory.is_empty() && !recording.has_allocations());
    // A second open reuses the conversion.
    assert_eq!(
        profiling_store::import::open_cached(&db, &Progress::default()).unwrap(),
        Some(path)
    );
}

/// A producer that marks no frames but loops a known frame scope still gets a
/// frame stream, marked as inferred; a declared frame scope makes one that is
/// not; a thread that marks frames keeps only its marks. Declarations come
/// back.
#[test]
fn frame_streams_come_from_marks_declarations_or_known_loops() {
    use profiling_api::records::{Declaration, FrameMark, ScopeCategory};
    let event = |id: u64, name: &str, thread: u64, start: u64| ProfileEvent {
        scope_id: id,
        parent_scope_id: None,
        name: name.into(),
        thread_id: thread,
        thread_name: Some(format!("t{thread}")),
        process_id: 1,
        parent_name: None,
        start_ns: start,
        duration_ns: 8_000_000,
        depth: 0,
        location: None,
        metadata: None,
        track_name: None,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vr.pprec");
    let mut writer = Writer::create(&path).unwrap();
    writer.record(&Record::Declare(Declaration::Scope {
        name: "VR::wait for headset (xrWaitFrame)".into(),
        category: ScopeCategory::IdleWait,
    }));
    writer.record(&Record::Declare(Declaration::Stream {
        stream: "Headset".into(),
        budget_ns: 11_111_111,
    }));
    writer.record(&Record::Declare(Declaration::FrameScope {
        scope: "present loop".into(),
        stream: "Compositor".into(),
    }));
    for i in 0..10u64 {
        writer.event(&event(1 + i * 4, "VR::frame", 7, i * 11_000_000));
        writer.event(&event(2 + i * 4, "present loop", 8, i * 11_000_000));
        // This thread marks its frames: its scopes make no second stream.
        writer.event(&event(3 + i * 4, "Game::Frame", 9, i * 16_000_000));
        writer.record(&Record::Frame(FrameMark {
            stream: "Game".into(),
            start_ns: i * 16_000_000,
            duration_ns: 8_000_000,
            thread_id: 9,
            process_id: 1,
        }));
    }
    writer.finish().unwrap();
    let recording = Recording::open(&path).unwrap();
    let mut streams: Vec<(&str, bool, usize)> = recording
        .streams
        .iter()
        .map(|s| (recording.string(s.name), s.inferred, s.frames.len()))
        .collect();
    streams.sort();
    assert_eq!(
        streams,
        [
            ("Compositor", false, 10),
            ("Game", false, 10),
            ("VR::frame", true, 10)
        ]
    );
    let id = |text: &str| recording.strings.iter().position(|s| &**s == text).unwrap() as u32;
    assert_eq!(
        recording.scope_categories[&id("VR::wait for headset (xrWaitFrame)")],
        ScopeCategory::IdleWait
    );
    assert_eq!(recording.stream_budgets[&id("Headset")], 11_111_111);
}

/// GPU work reported for a frame widens that frame's bounds: the frame running
/// when the work was submitted, however late the GPU ran it. Several views join
/// into one GPU part, and work whose frame is not held widens nothing.
#[test]
fn gpu_work_bounds_the_frame_it_was_submitted_in() {
    use profiling_api::records::{FrameGpuWork, FrameMark};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bounds.pprec");
    let mut writer = Writer::create(&path).unwrap();
    for i in 0..4u64 {
        writer.record(&Record::Frame(FrameMark {
            stream: "Viewport".into(),
            start_ns: 10_000_000 + i * 10_000_000,
            duration_ns: 4_000_000,
            thread_id: 9,
            process_id: 1,
        }));
    }
    let work = |submitted_ns, start_ns, end_ns| {
        Record::FrameGpu(FrameGpuWork {
            stream: "Viewport".into(),
            process_id: 1,
            submitted_ns,
            start_ns,
            end_ns,
        })
    };
    // Frame 1's two views, run while frames 2 and 3 were on the CPU.
    writer.record(&work(23_000_000, 31_000_000, 36_000_000));
    writer.record(&work(23_500_000, 36_000_000, 42_000_000));
    // Submitted before the first held frame, and between two frames.
    writer.record(&work(5_000_000, 11_000_000, 90_000_000));
    writer.record(&work(17_000_000, 18_000_000, 90_000_000));
    writer.finish().unwrap();
    let recording = Recording::open(&path).unwrap();
    let stream = &recording.streams[0];
    assert!(stream.has_gpu);
    let frame = stream.frames[1];
    assert_eq!(frame.gpu(), Some((31_000_000, 42_000_000)));
    assert_eq!(
        (frame.bounds_start_ns(), frame.bounds_end_ns()),
        (20_000_000, 42_000_000)
    );
    assert_eq!(frame.end_ns(), 24_000_000, "the CPU part is unchanged");
    assert_eq!(frame.cost_ns(), 11_000_000, "the longer part, not the span");
    for i in [0, 2, 3] {
        assert_eq!(stream.frames[i].gpu(), None, "frame {i}");
    }
    assert_eq!(stream.gpu_frame_at(35_000_000), Some(1));
    assert_eq!(stream.gpu_frame_at(25_000_000), None);
    assert_eq!(
        stream.frames_covering(41_000_000).collect::<Vec<_>>(),
        [3, 1]
    );
    assert_eq!(
        stream.frames_covering(31_000_000).collect::<Vec<_>>(),
        [2, 1]
    );
}

#[test]
fn refresh_adds_what_was_written_since_and_reads_the_index_once_finished() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.pprec");
    let mut writer = Writer::create(&path).unwrap();
    let scope = |id: u64, thread: u64, name: &str| ProfileEvent {
        scope_id: id,
        parent_scope_id: None,
        name: name.to_owned(),
        thread_id: thread,
        thread_name: None,
        process_id: 1,
        parent_name: None,
        start_ns: id * 1_000,
        duration_ns: 500,
        depth: 0,
        location: None,
        track_name: None,
        metadata: Some(format!("m{id}")),
    };
    let names = |recording: &Recording| {
        let mut out = Vec::new();
        for (track, index) in recording.index.iter().enumerate() {
            for &chunk in &index.raw.chunks {
                let raw = recording.raw(chunk).unwrap();
                for row in &raw.rows {
                    let name = recording.string(row.name);
                    out.push(format!("{track}:{name}:{}", raw.metadata_of(row).unwrap()));
                }
            }
        }
        out.sort();
        out
    };

    writer.event(&scope(1, 1, "first"));
    writer.flush_all();
    let opened = Recording::open(&path).unwrap();
    assert!(opened.recovered);
    assert_eq!(names(&opened), ["0:first:m1"]);
    assert!(opened.refresh().unwrap().is_none());

    // A new name and a new thread, so new definitions come with the blocks.
    writer.event(&scope(2, 2, "second"));
    writer.flush_all();
    let refreshed = opened.refresh().unwrap().expect("the file grew");
    assert!(refreshed.recovered);
    assert_eq!(names(&refreshed), ["0:first:m1", "1:second:m2"]);
    assert_eq!(refreshed.totals.events, 2);
    assert_eq!(refreshed.totals.t_max, 2_500);
    assert_eq!(names(&opened), ["0:first:m1"]);

    writer.event(&scope(3, 1, "third"));
    writer.finish().unwrap();
    let finished = refreshed.refresh().unwrap().expect("the file was finished");
    assert!(!finished.recovered);
    assert_eq!(
        names(&finished),
        ["0:first:m1", "0:third:m3", "1:second:m2"]
    );
    assert!(finished.refresh().unwrap().is_none());
}
