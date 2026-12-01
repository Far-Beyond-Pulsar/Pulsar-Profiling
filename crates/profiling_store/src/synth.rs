//! Synthetic recordings of any size, for tests and benchmarks.
//!
//! The shape follows a VR editor session: a headset thread and the editor's
//! threads running nested frames, workers, a GPU lane, frame streams, memory
//! samples and allocations, recorded links and a rare loss of data. Events
//! come out the way the profiler produces them: each thread's scopes in the
//! order they end, frame by frame. Everything follows the seed.

use profiling_api::records::{
    AllocKind, AllocRecord, FrameMark, GapRecord, HeadsetFrame, LinkRecord, MemorySample,
    ProcessRecord, Record,
};
use profiling_api::ProfileEvent;

/// Takes what a generator (or a collector) produces.
pub trait Sink {
    fn event(&mut self, event: &ProfileEvent);
    fn record(&mut self, record: &Record);
}

impl Sink for crate::Writer {
    fn event(&mut self, event: &ProfileEvent) {
        crate::Writer::event(self, event);
    }
    fn record(&mut self, record: &Record) {
        crate::Writer::record(self, record);
    }
}

/// Keeps everything, for tests and for the earlier SQLite form.
#[derive(Default)]
pub struct Collect {
    pub events: Vec<ProfileEvent>,
    pub records: Vec<Record>,
}

impl Sink for Collect {
    fn event(&mut self, event: &ProfileEvent) {
        self.events.push(event.clone());
    }
    fn record(&mut self, record: &Record) {
        self.records.push(record.clone());
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub seed: u64,
    /// Headset frames at 120 Hz.
    pub frames: u64,
    /// About how many scopes each frame has across all threads.
    pub spans_per_frame: u32,
    /// Worker threads beside the headset, renderer and UI threads.
    pub workers: u32,
    pub memory: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            seed: 11,
            frames: 600,
            spans_per_frame: 400,
            workers: 4,
            memory: true,
        }
    }
}

/// Scope names, by the lane kind that runs them.
const HEADSET: &[&str] = &[
    "record left eye",
    "record right eye",
    "gather scene",
    "record passes",
    "record mirror",
    "xrBeginFrame",
    "xrEndFrame",
];
const RENDER: &[&str] = &[
    "draw: Level viewport",
    "gather scene",
    "graph prepare",
    "record passes",
    "Shadow",
    "GBuffer",
    "GI",
    "Post",
    "helio_flush_gpu_mirror",
    "submit",
];
const UI: &[&str] = &[
    "UI frame",
    "layout",
    "prepaint",
    "paint",
    "text shaping",
    "wait: submit gate",
    "submit + present",
    "script: HUD.tick",
];
const WORK: &[&str] = &[
    "cook texture",
    "decode",
    "mip chain",
    "BC7 encode",
    "index assets",
    "physics step",
    "broadphase",
    "solve",
    "animation jobs",
    "cull",
    "script: PlayerController.tick",
    "script: CoinSpawner.tick",
];
const PASSES: &[&str] = &[
    "ShadowMap",
    "GBuffer",
    "GI reflections",
    "Reflect light",
    "Denoise",
    "Atmosphere",
    "PostProcess",
    "UI pass",
];
const OWNERS: &[(&str, u64)] = &[
    ("Helio/eye renderers", 4200),
    ("Helio/viewport targets", 1800),
    ("Helio/GI", 1200),
    ("Textures", 3600),
    ("SceneDB", 1500),
    ("XR swapchain", 900),
    ("UI", 400),
    ("Unscoped", 300),
];

const FRAME_NS: u64 = 8_333_333;
const PID: u32 = 4242;
const GPU_THREAD: u64 = 0;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }
}

struct LaneDef {
    thread_id: u64,
    name: &'static str,
    names: &'static [&'static str],
}

/// One scope tree: split `[start, start + duration]` into up to `budget`
/// scopes and emit them children first.
#[allow(clippy::too_many_arguments)] // a recursion's state, internal to it
fn tree(
    rng: &mut Rng,
    sink: &mut dyn Sink,
    next_id: &mut u64,
    lane: &LaneDef,
    parent: Option<(u64, &str)>,
    name: &str,
    start: u64,
    duration: u64,
    depth: u32,
    budget: u32,
) -> u64 {
    let id = *next_id;
    *next_id += 1;
    let mut remaining = budget.saturating_sub(1);
    if remaining > 0 && depth < 6 && duration > 2_000 {
        let children = 1 + rng.below(u64::from(remaining.min(7))) as u32;
        let slot = duration * 9 / 10 / u64::from(children);
        let mut at = start + duration / 20;
        for i in 0..children {
            let share = remaining / (children - i);
            remaining -= share;
            if share == 0 || slot < 200 {
                break;
            }
            let length = slot / 2 + rng.below(slot / 2);
            let child = lane.names[rng.below(lane.names.len() as u64) as usize];
            tree(
                rng,
                sink,
                next_id,
                lane,
                Some((id, name)),
                child,
                at,
                length,
                depth + 1,
                share,
            );
            at += slot;
        }
    }
    sink.event(&ProfileEvent {
        scope_id: id,
        parent_scope_id: parent.map(|p| p.0),
        name: name.to_owned(),
        thread_id: lane.thread_id,
        thread_name: Some(lane.name.to_owned()),
        process_id: PID,
        parent_name: parent.map(|p| p.1.to_owned()),
        start_ns: start,
        duration_ns: duration,
        depth,
        location: (depth == 1).then(|| format!("crates/engine/src/{}.rs:42", lane.name.len())),
        metadata: None,
        track_name: (lane.thread_id == GPU_THREAD).then(|| "GPU".to_owned()),
    });
    id
}

/// Generate `config.frames` frames into `sink`. Returns the number of scopes.
pub fn generate(config: &Config, sink: &mut dyn Sink) -> u64 {
    let mut rng = Rng(config.seed.max(1));
    let mut next_id = 1u64;
    let base: u64 = 1_800_000_000_000_000_000;

    let headset = LaneDef {
        thread_id: 101,
        name: "Headset thread",
        names: HEADSET,
    };
    let render = LaneDef {
        thread_id: 102,
        name: "Helio Runtimes",
        names: RENDER,
    };
    let ui = LaneDef {
        thread_id: 103,
        name: "UI thread",
        names: UI,
    };
    let gpu = LaneDef {
        thread_id: GPU_THREAD,
        name: "GPU",
        names: PASSES,
    };
    const WORKER_NAMES: [&str; 8] = [
        "Task worker 1",
        "Task worker 2",
        "Task worker 3",
        "Task worker 4",
        "Task worker 5",
        "Task worker 6",
        "Task worker 7",
        "Task worker 8",
    ];
    let workers: Vec<LaneDef> = (0..config.workers.min(8))
        .map(|i| LaneDef {
            thread_id: 200 + u64::from(i),
            name: WORKER_NAMES[i as usize],
            names: WORK,
        })
        .collect();

    sink.record(&Record::Process(ProcessRecord {
        process_id: PID,
        name: "This editor".into(),
    }));
    let mut live: Vec<(u64, u64, usize)> = Vec::new();
    let mut next_alloc = 1u64;
    let mut owner_bytes = [0u64; 8];
    if config.memory {
        for (o, &(owner, mb)) in OWNERS.iter().enumerate() {
            for part in 0..40 {
                let size = (mb << 20) / 40;
                owner_bytes[o] += size;
                live.push((next_alloc, size, o));
                sink.record(&Record::Alloc(AllocRecord {
                    t_ns: base,
                    process_id: PID,
                    kind: AllocKind::Baseline,
                    id: next_alloc,
                    size,
                    owner: owner.into(),
                    label: format!("{owner} buffer {part}"),
                }));
                next_alloc += 1;
            }
        }
    }
    let total = u64::from(config.spans_per_frame.max(16));
    // How the frame's scopes divide between lanes.
    let share = |percent: u64| (total * percent / 100).max(1) as u32;
    let first_id = next_id;
    let mut heap = 3_600u64 << 20;

    // A frame that misses its refresh delays the next one: threads never
    // run two frames at once.
    let mut next_start = base;
    for frame in 0..config.frames {
        let spike = frame % 397 == 199;
        let start = next_start;
        next_start = start + if spike { FRAME_NS * 3 } else { FRAME_NS };
        let jitter = rng.below(200_000);
        let busy = if spike {
            FRAME_NS * 2 + FRAME_NS / 2
        } else {
            FRAME_NS * 7 / 10 + rng.below(FRAME_NS / 10)
        };
        let ui_at = start + 400_000 + rng.below(900_000);
        let ui_len = 2_400_000 + rng.below(800_000);
        let hmd_root = tree(
            &mut rng,
            sink,
            &mut next_id,
            &headset,
            None,
            "headset frame",
            start + jitter,
            busy,
            0,
            share(30),
        );
        let render_root = tree(
            &mut rng,
            sink,
            &mut next_id,
            &render,
            None,
            "draw: Level viewport",
            start + 900_000 + jitter,
            busy * 3 / 4,
            0,
            share(25),
        );
        let ui_root = tree(
            &mut rng,
            sink,
            &mut next_id,
            &ui,
            None,
            "UI frame",
            ui_at,
            ui_len,
            0,
            share(15),
        );
        // The same long wait appears on the UI thread when a frame spikes.
        let per_worker = share(25) / workers.len().max(1) as u32;
        for w in &workers {
            if per_worker > 0 && rng.below(3) != 0 {
                let name = WORK[rng.below(WORK.len() as u64) as usize];
                let at = start + rng.below(2_000_000);
                let length = 1_000_000 + rng.below(4_000_000);
                tree(
                    &mut rng,
                    sink,
                    &mut next_id,
                    w,
                    None,
                    name,
                    at,
                    length,
                    0,
                    per_worker,
                );
            }
        }
        let gpu_start = start + 1_500_000 + jitter;
        let gpu_root = tree(
            &mut rng,
            sink,
            &mut next_id,
            &gpu,
            None,
            "helio_frame",
            gpu_start,
            busy * 4 / 5,
            0,
            share(5),
        );
        for (from, to, label) in [
            (hmd_root, gpu_root, "submit eyes"),
            (render_root, ui_root, "frame ready"),
        ] {
            sink.record(&Record::Link(LinkRecord {
                t_ns: gpu_start,
                process_id: PID,
                from_scope: from,
                to_scope: to,
                label: label.into(),
            }));
        }
        for (stream, thread_id, duration) in [
            // A spike's mark spans the same time as its frame scope.
            (
                "Headset",
                headset.thread_id,
                if spike { busy } else { FRAME_NS - 20_000 },
            ),
            ("Viewport", render.thread_id, busy * 3 / 4 + 300_000),
            ("Editor UI", ui.thread_id, 3_400_000),
        ] {
            sink.record(&Record::Frame(FrameMark {
                stream: stream.into(),
                start_ns: start + jitter,
                duration_ns: duration,
                thread_id,
                process_id: PID,
            }));
        }
        sink.record(&Record::Headset(HeadsetFrame {
            t_ns: start,
            process_id: PID,
            predicted_display_ns: start + FRAME_NS * 2 + if spike { FRAME_NS } else { 0 },
            predicted_period_ns: FRAME_NS,
            should_render: true,
        }));
        if config.memory {
            if frame % 3 == 1 {
                let size = (8 << 20) + rng.below(8 << 20);
                owner_bytes[7] += size;
                live.push((next_alloc, size, 7));
                sink.record(&Record::Alloc(AllocRecord {
                    t_ns: start + 100_000,
                    process_id: PID,
                    kind: AllocKind::Alloc,
                    id: next_alloc,
                    size,
                    owner: "Unscoped".into(),
                    label: "staging buffer".into(),
                }));
                next_alloc += 1;
            } else if frame % 3 == 2 {
                if let Some(at) = live.iter().rposition(|l| l.2 == 7 && l.1 < (20 << 20)) {
                    let (id, size, owner) = live.swap_remove(at);
                    owner_bytes[owner] -= size;
                    sink.record(&Record::Alloc(AllocRecord {
                        t_ns: start + 100_000,
                        process_id: PID,
                        kind: AllocKind::Free,
                        id,
                        size,
                        owner: OWNERS[owner].0.into(),
                        label: "staging buffer".into(),
                    }));
                }
            }
            let allocated: u64 = owner_bytes.iter().sum();
            heap += if frame % 61 == 0 { 4 << 20 } else { 0 };
            sink.record(&Record::Memory(MemorySample {
                t_ns: start + FRAME_NS - 1,
                process_id: PID,
                video_allocated: Some(allocated),
                video_reserved: Some(allocated + (900 << 20)),
                process_private: Some(heap),
                owners: if frame % 16 == 0 {
                    OWNERS
                        .iter()
                        .zip(owner_bytes)
                        .map(|(o, b)| (o.0.to_owned(), b))
                        .collect()
                } else {
                    Vec::new()
                },
            }));
        }
        if frame % 4_999 == 2_500 {
            sink.record(&Record::Gap(GapRecord {
                start_ns: start,
                end_ns: start + FRAME_NS / 2,
                process_id: PID,
                lost: 128,
                what: "scopes: shared-memory ring full".into(),
            }));
        }
    }
    next_id - first_id
}
