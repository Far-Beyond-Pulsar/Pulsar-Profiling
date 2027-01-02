//! The recording store's benchmark.
//!
//! ```text
//! cargo run --release -p profiling_store --example bench -- generate <file> <million events>
//! cargo run --release -p profiling_store --example bench -- view <file> [cache MiB]
//! cargo run --release -p profiling_store --example bench -- record <file> <seconds>
//! ```
//!
//! `generate` writes a synthetic recording and reports write throughput, file
//! size and the writer's peak memory. `view` opens it (run it as its own
//! process, so its peak memory is the viewer's) and reports the open time,
//! per-frame query cost while panning and zooming (from memory and cold),
//! range aggregation, and peak memory. `record` runs the real instrumentation
//! at speed through the in-process queue into a writer, as the editor's
//! recorder does.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use profiling_api::records::Record;
use profiling_api::ProfileEvent;
use profiling_store::synth::{generate, Config, Sink};
use profiling_store::{coalesce, Fetch, Item, Progress, Recording, Request, Writer};

/// (private bytes now, peak commit) of this process.
#[cfg(windows)]
fn memory() -> (u64, u64) {
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        faults: u32,
        peak_working_set: usize,
        working_set: usize,
        quota: [usize; 4],
        pagefile: usize,
        peak_pagefile: usize,
        private: usize,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(p: isize, c: *mut Counters, cb: u32) -> i32;
    }
    let mut c = Counters {
        cb: std::mem::size_of::<Counters>() as u32,
        ..Default::default()
    };
    // SAFETY: a live buffer of the size passed.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    (c.private as u64, c.peak_pagefile as u64)
}

#[cfg(not(windows))]
fn memory() -> (u64, u64) {
    (0, 0)
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1 << 20) as f64
}

fn percentiles(mut samples: Vec<f64>) -> (f64, f64, f64) {
    samples.sort_by(f64::total_cmp);
    let at = |q: f64| samples[((samples.len() - 1) as f64 * q) as usize];
    (at(0.5), at(0.95), at(1.0))
}

/// Times only the writer, not the generator that feeds it.
struct Timed {
    writer: Writer,
    events: Vec<ProfileEvent>,
    records: Vec<Record>,
    spent: Duration,
    last_flush: Instant,
    peak_private: u64,
}

impl Timed {
    fn drain(&mut self) {
        let start = Instant::now();
        for e in &self.events {
            self.writer.event(e);
        }
        for r in &self.records {
            self.writer.record(r);
        }
        if self.last_flush.elapsed() > Duration::from_secs(1) {
            self.writer.flush_stale();
            self.last_flush = Instant::now();
        }
        self.spent += start.elapsed();
        self.peak_private = self.peak_private.max(memory().0);
        self.events.clear();
        self.records.clear();
    }
}

impl Sink for Timed {
    fn event(&mut self, e: &ProfileEvent) {
        self.events.push(e.clone());
        if self.events.len() >= 16_384 {
            self.drain();
        }
    }
    fn record(&mut self, r: &Record) {
        self.records.push(r.clone());
    }
}

fn synth_config() -> Config {
    Config {
        spans_per_frame: 2000,
        workers: 6,
        ..Default::default()
    }
}

fn run_generate(path: &Path, millions: f64) {
    let config = synth_config();
    // Frames needed for the event count: measure a probe.
    let mut probe = profiling_store::synth::Collect::default();
    let per = generate(
        &Config {
            frames: 200,
            ..config.clone()
        },
        &mut probe,
    ) as f64
        / 200.0;
    drop(probe);
    let frames = (millions * 1.0e6 / per) as u64;
    let before = memory().0;
    let mut sink = Timed {
        writer: Writer::create(path).expect("create"),
        events: Vec::new(),
        records: Vec::new(),
        spent: Duration::ZERO,
        last_flush: Instant::now(),
        peak_private: 0,
    };
    let wall = Instant::now();
    generate(&Config { frames, ..config }, &mut sink);
    sink.drain();
    let spent = sink.spent;
    let peak = sink.peak_private;
    let finish = Instant::now();
    let stats = sink.writer.finish().expect("finish");
    let finish = finish.elapsed();
    println!(
        "generate: {} events, {} frames, {} lanes",
        stats.events, frames, stats.lanes
    );
    println!(
        "  wall                 {:.1} s (generator included)",
        wall.elapsed().as_secs_f64()
    );
    println!(
        "  writer throughput    {:.2} M events/s ({:.0} ns/event)",
        stats.events as f64 / spent.as_secs_f64() / 1.0e6,
        spent.as_nanos() as f64 / stats.events as f64
    );
    println!(
        "  finish (index+sync)  {:.0} ms",
        finish.as_secs_f64() * 1000.0
    );
    println!(
        "  file                 {:.2} GiB, {:.1} bytes/event",
        stats.bytes as f64 / (1u64 << 30) as f64,
        stats.bytes as f64 / stats.events as f64
    );
    println!(
        "  private memory       {:.0} MiB before, {:.0} MiB peak while writing (includes a 16k-event batch)",
        mib(before),
        mib(peak)
    );
}

/// One UI frame's data work: query every track for the window and merge what
/// shares pixels. Returns the number of items to draw.
fn frame(
    rec: &Recording,
    (t0, t1): (u64, u64),
    width: f64,
    items: &mut Vec<Item>,
    missing: &mut Vec<Request>,
) -> usize {
    let ns_per_px = (t1 - t0) as f64 / width;
    let mut drawn = 0;
    for track in 0..rec.tracks.len() as u32 {
        items.clear();
        rec.visible(track, t0, t1, ns_per_px, Fetch::CacheOnly, items, missing)
            .expect("query");
        coalesce(items, ns_per_px, 2.0);
        drawn += items.len();
    }
    drawn
}

fn run_view(path: &Path, cache_mib: usize) {
    let baseline = memory().0;
    let start = Instant::now();
    let rec = Recording::open_with(path, cache_mib << 20).expect("open");
    let opened = start.elapsed();
    let start = Instant::now();
    rec.load_overview().expect("overview");
    let overview = start.elapsed();
    let (first, last) = (rec.totals.t_min, rec.totals.t_max);
    let span = last - first;
    println!(
        "view: {} events, {:.2} GiB, {:.0} s recorded, {} tracks, cache budget {cache_mib} MiB",
        rec.totals.events,
        std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) as f64 / (1u64 << 30) as f64,
        span as f64 / 1.0e9,
        rec.tracks.len()
    );
    println!(
        "  open                 {:.0} ms",
        opened.as_secs_f64() * 1000.0
    );
    println!(
        "  load overview        {:.0} ms",
        overview.as_secs_f64() * 1000.0
    );
    println!(
        "  private memory open  {:.0} MiB",
        mib(memory().0.saturating_sub(baseline))
    );

    let width = 1600.0;
    let mut items = Vec::new();
    let mut missing = Vec::new();
    // Zoom levels from the whole recording to two milliseconds.
    let mut windows = vec![span];
    let mut w = span / 8;
    while w > 4_000_000 {
        windows.push(w);
        w /= 8;
    }
    windows.push(2_000_000);
    println!("  window          | new view until complete, ms p50/p95/max | pan frame from memory, ms p50/p95/max | items drawn max");
    let mut seed = 7u64;
    for &window in &windows {
        let mut cold = Vec::new();
        let mut warm = Vec::new();
        let mut drawn_max = 0;
        for _ in 0..12 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let at = first + (seed >> 11) % span.saturating_sub(window * 2).max(1);
            rec.clear_cache();
            // New view: ask from memory, load what is missing, ask again.
            // (The OS file cache is warm; this is read, decode and query.)
            let start = Instant::now();
            missing.clear();
            frame(&rec, (at, at + window), width, &mut items, &mut missing);
            for request in &missing {
                rec.load(request).expect("load");
            }
            missing.clear();
            frame(&rec, (at, at + window), width, &mut items, &mut missing);
            cold.push(start.elapsed().as_secs_f64() * 1000.0);
            // Pan: 60 frames, each moving 1% of the window; what is missing
            // is loaded between frames, as the background loader does.
            for step in 1..=60u64 {
                let at = at + window / 100 * step;
                let start = Instant::now();
                missing.clear();
                let drawn = frame(&rec, (at, at + window), width, &mut items, &mut missing);
                warm.push(start.elapsed().as_secs_f64() * 1000.0);
                drawn_max = drawn_max.max(drawn);
                for request in &missing {
                    rec.load(request).expect("load");
                }
            }
        }
        let c = percentiles(cold);
        let f = percentiles(warm);
        println!(
            "  {:>11.3} ms | {:>9.1} {:>9.1} {:>9.1}           | {:>8.2} {:>8.2} {:>8.2}            | {drawn_max}",
            window as f64 / 1.0e6,
            c.0,
            c.1,
            c.2,
            f.0,
            f.1,
            f.2
        );
    }
    if let Some(stream) = rec.streams.first() {
        let start = Instant::now();
        let n = stream.frames.len();
        let per = (n as f64 / width).max(1.0);
        let mut worst = vec![0u64; width as usize];
        for (i, f) in stream.frames.iter().enumerate() {
            let x = ((i as f64 / per) as usize).min(worst.len() - 1);
            worst[x] = worst[x].max(f.duration_ns);
        }
        std::hint::black_box(&worst);
        println!(
            "  strip scan of {n} frames   {:.1} ms (the UI keeps a pyramid instead)",
            start.elapsed().as_secs_f64() * 1000.0
        );
    }
    for (label, from, to) in [
        ("one frame", span / 2, span / 2 + 8_333_333),
        ("10 s range", span / 3, span / 3 + 10_000_000_000),
        ("whole recording", 0, span + 1),
    ] {
        rec.clear_cache();
        let start = Instant::now();
        let totals = rec
            .aggregate(first + from, first + to, &Progress::default(), |_| true)
            .expect("aggregate")
            .expect("not cancelled");
        let calls: u64 = totals.iter().map(|t| t.agg.calls).sum();
        println!(
            "  aggregate {label:<16} {:>8.1} ms ({} rows, {calls} calls)",
            start.elapsed().as_secs_f64() * 1000.0,
            totals.len()
        );
    }
    // Cancellation latency of a whole-recording aggregation.
    {
        rec.clear_cache();
        let progress = Arc::new(Progress::default());
        let (cancelled, took) = std::thread::scope(|s| {
            let task = s.spawn(|| {
                rec.aggregate(first, last, &progress, |_| true)
                    .expect("aggregate")
                    .is_none()
            });
            std::thread::sleep(Duration::from_millis(20));
            let asked = Instant::now();
            progress.cancel.store(true, Ordering::Release);
            let cancelled = task.join().expect("join");
            (cancelled, asked.elapsed())
        });
        println!(
            "  cancel               {:.1} ms ({})",
            took.as_secs_f64() * 1000.0,
            if cancelled { "stopped" } else { "had finished" }
        );
    }
    let stats = rec.cache_stats();
    println!(
        "  cache                {:.0} MiB of {:.0} MiB, {} reads ({:.0} MiB), {} evictions",
        mib(stats.bytes as u64),
        mib(stats.budget as u64),
        stats.reads,
        mib(stats.read_bytes),
        stats.evictions
    );
    println!(
        "  private memory       {:.0} MiB now, {:.0} MiB process peak",
        mib(memory().0),
        mib(memory().1)
    );
}

/// The live path: instrumented threads, the queue drained every 5 ms into a
/// writer.
fn run_record(path: &Path, seconds: f64) {
    // What one scope costs the instrumented thread, off and on.
    let cost = |n: u64| {
        let start = Instant::now();
        for _ in 0..n {
            profiling_api::profile_scope!("bench::empty");
        }
        start.elapsed().as_nanos() as f64 / n as f64
    };
    let off = cost(2_000_000);
    profiling_api::enable_profiling();
    let on = cost(400_000);
    let profiler = profiling_api::init_profiler();
    let mut sink = Vec::new();
    profiler.drain_pending(&mut sink);
    drop(sink);

    let stop = Arc::new(AtomicBool::new(false));
    #[expect(
        clippy::needless_collect,
        reason = "the producers must run while their events are drained"
    )]
    let producers: Vec<_> = (0..4)
        .map(|_| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut made = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..250 {
                        profiling_api::profile_scope!("bench::outer");
                        for _ in 0..3 {
                            profiling_api::profile_scope!("bench::inner");
                            std::hint::black_box((0..40u64).sum::<u64>());
                        }
                        made += 4;
                    }
                    profiling_api::record_frame("Bench", 1.0);
                    std::thread::sleep(Duration::from_millis(1));
                }
                made
            })
        })
        .collect();
    let dropped_before = profiler.dropped_event_count();
    let mut writer = Writer::create(path).expect("create");
    let mut events = Vec::new();
    let mut records = Vec::new();
    let mut busy = Duration::ZERO;
    let mut peak = 0u64;
    let mut flushed = Instant::now();
    let started = Instant::now();
    let drain = |writer: &mut Writer, events: &mut Vec<ProfileEvent>, records: &mut Vec<Record>| {
        profiler.drain_pending(events);
        profiling_api::drain_records(records);
        for e in events.drain(..) {
            writer.event(&e);
        }
        for r in records.drain(..) {
            writer.record(&r);
        }
    };
    while started.elapsed().as_secs_f64() < seconds {
        let t = Instant::now();
        drain(&mut writer, &mut events, &mut records);
        if flushed.elapsed() > Duration::from_secs(1) {
            writer.flush_stale();
            flushed = Instant::now();
        }
        busy += t.elapsed();
        peak = peak.max(memory().0);
        std::thread::sleep(Duration::from_millis(5));
    }
    stop.store(true, Ordering::Relaxed);
    let made: u64 = producers
        .into_iter()
        .map(|p| p.join().expect("producer"))
        .sum();
    drain(&mut writer, &mut events, &mut records);
    let dropped = profiler.dropped_event_count() - dropped_before;
    profiling_api::disable_profiling();
    let stats = writer.finish().expect("finish");
    println!("record: {seconds} s, 4 producer threads");
    println!("  scope cost           {off:.1} ns off, {on:.0} ns recording");
    println!(
        "  recorded             {} of {made} scopes ({:.2} M/s), {dropped} dropped",
        stats.events,
        stats.events as f64 / seconds / 1.0e6
    );
    println!(
        "  recorder thread      {:.0}% of one core",
        busy.as_secs_f64() / seconds * 100.0
    );
    println!("  private memory peak  {:.0} MiB", mib(peak));
    println!(
        "  file                 {:.0} MiB, {:.1} bytes/event",
        mib(stats.bytes),
        stats.bytes as f64 / stats.events.max(1) as f64
    );
}

/// Converting an earlier SQLite recording.
fn run_import(database: &Path) {
    let out = database.with_extension("converted.pprec");
    let start = Instant::now();
    let stats = profiling_store::import::convert(database, &out, &Progress::default())
        .expect("convert")
        .expect("not cancelled");
    let took = start.elapsed().as_secs_f64();
    println!(
        "import: {} events in {took:.1} s ({:.2} M/s), {:.0} MiB, private memory peak {:.0} MiB",
        stats.events,
        stats.events as f64 / took / 1.0e6,
        mib(stats.bytes),
        mib(memory().1)
    );
    let _ = std::fs::remove_file(out);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = args.get(1).map(PathBuf::from);
    let number =
        |i: usize, default: f64| args.get(i).and_then(|a| a.parse().ok()).unwrap_or(default);
    match (args.first().map(String::as_str), path) {
        (Some("generate"), Some(p)) => run_generate(&p, number(2, 10.0)),
        (Some("view"), Some(p)) => run_view(&p, number(2, 256.0) as usize),
        (Some("record"), Some(p)) => run_record(&p, number(2, 10.0)),
        (Some("import"), Some(p)) => run_import(&p),
        _ => eprintln!("usage: bench generate|view|record|import <file> [n]"),
    }
}
