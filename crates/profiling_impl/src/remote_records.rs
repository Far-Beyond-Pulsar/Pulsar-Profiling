//! The wire form of [`Record`] in the shared-memory ring: one tag byte, then
//! little-endian fields (strings length-prefixed). Scope events keep their own
//! encoding; the ring's records are told apart by their first byte.

use profiling_api::records::{
    AllocKind, AllocRecord, CounterRecord, Declaration, FrameGpuWork, FrameMark, GapRecord, HeadsetFrame,
    LinkRecord, MemorySample, ProcessRecord, Record, ScopeCategory,
};

/// The first byte of a ring record that is a scope event.
pub(crate) const TAG_EVENT: u8 = 0;

fn u32_(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn u64_(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
fn str_(out: &mut Vec<u8>, v: &str) {
    u32_(out, v.len() as u32);
    out.extend_from_slice(v.as_bytes());
}
fn opt_u64(out: &mut Vec<u8>, v: Option<u64>) {
    match v {
        Some(v) => {
            out.push(1);
            u64_(out, v);
        }
        None => out.push(0),
    }
}

pub(crate) fn encode(record: &Record, out: &mut Vec<u8>) {
    match record {
        Record::Frame(f) => {
            out.push(1);
            str_(out, &f.stream);
            u64_(out, f.start_ns);
            u64_(out, f.duration_ns);
            u64_(out, f.thread_id);
            u32_(out, f.process_id);
        }
        Record::Memory(m) => {
            out.push(2);
            u64_(out, m.t_ns);
            u32_(out, m.process_id);
            opt_u64(out, m.video_allocated);
            opt_u64(out, m.video_reserved);
            opt_u64(out, m.process_private);
            u32_(out, m.owners.len() as u32);
            for (owner, bytes) in &m.owners {
                str_(out, owner);
                u64_(out, *bytes);
            }
        }
        Record::Alloc(a) => {
            out.push(3);
            u64_(out, a.t_ns);
            u32_(out, a.process_id);
            out.push(match a.kind {
                AllocKind::Baseline => 0,
                AllocKind::Alloc => 1,
                AllocKind::Free => 2,
            });
            u64_(out, a.id);
            u64_(out, a.size);
            str_(out, &a.owner);
            str_(out, &a.label);
        }
        Record::Link(l) => {
            out.push(4);
            u64_(out, l.t_ns);
            u32_(out, l.process_id);
            u64_(out, l.from_scope);
            u64_(out, l.to_scope);
            str_(out, &l.label);
        }
        Record::Headset(h) => {
            out.push(5);
            u64_(out, h.t_ns);
            u32_(out, h.process_id);
            u64_(out, h.predicted_display_ns);
            u64_(out, h.predicted_period_ns);
            out.push(u8::from(h.should_render));
        }
        Record::Counter(c) => {
            out.push(6);
            u64_(out, c.t_ns);
            u32_(out, c.process_id);
            str_(out, &c.name);
            u64_(out, c.value.to_bits());
            str_(out, &c.unit);
        }
        Record::Gap(g) => {
            out.push(7);
            u64_(out, g.start_ns);
            u64_(out, g.end_ns);
            u32_(out, g.process_id);
            u64_(out, g.lost);
            str_(out, &g.what);
        }
        Record::Process(p) => {
            out.push(8);
            u32_(out, p.process_id);
            str_(out, &p.name);
        }
        Record::FrameGpu(g) => {
            out.push(10);
            str_(out, &g.stream);
            u32_(out, g.process_id);
            u64_(out, g.submitted_ns);
            u64_(out, g.start_ns);
            u64_(out, g.end_ns);
        }
        Record::Declare(d) => {
            out.push(9);
            match d {
                Declaration::Scope { name, category } => {
                    out.push(0);
                    str_(out, name);
                    out.push(category_byte(*category));
                }
                Declaration::Stream { stream, budget_ns } => {
                    out.push(1);
                    str_(out, stream);
                    u64_(out, *budget_ns);
                }
                Declaration::FrameScope { scope, stream } => {
                    out.push(2);
                    str_(out, scope);
                    str_(out, stream);
                }
            }
        }
    }
}

const CATEGORIES: [ScopeCategory; 6] = [
    ScopeCategory::Work,
    ScopeCategory::IdleWait,
    ScopeCategory::LockWait,
    ScopeCategory::Runtime,
    ScopeCategory::Rendering,
    ScopeCategory::Interface,
];

fn category_byte(c: ScopeCategory) -> u8 {
    CATEGORIES.iter().position(|x| *x == c).unwrap_or(0) as u8
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn str(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        Some(String::from_utf8_lossy(self.take(len)?).into_owned())
    }
    fn opt_u64(&mut self) -> Option<Option<u64>> {
        match self.u8()? {
            0 => Some(None),
            _ => Some(Some(self.u64()?)),
        }
    }
}

/// Decode one record including its tag. `None` if malformed or unknown.
pub(crate) fn decode(bytes: &[u8]) -> Option<Record> {
    let mut r = Reader(bytes);
    Some(match r.u8()? {
        1 => Record::Frame(FrameMark {
            stream: r.str()?,
            start_ns: r.u64()?,
            duration_ns: r.u64()?,
            thread_id: r.u64()?,
            process_id: r.u32()?,
        }),
        2 => {
            let t_ns = r.u64()?;
            let process_id = r.u32()?;
            let video_allocated = r.opt_u64()?;
            let video_reserved = r.opt_u64()?;
            let process_private = r.opt_u64()?;
            let count = r.u32()? as usize;
            // A corrupt count must not allocate gigabytes.
            let mut owners = Vec::with_capacity(count.min(1024));
            for _ in 0..count {
                owners.push((r.str()?, r.u64()?));
            }
            Record::Memory(MemorySample {
                t_ns,
                process_id,
                video_allocated,
                video_reserved,
                process_private,
                owners,
            })
        }
        3 => {
            let t_ns = r.u64()?;
            let process_id = r.u32()?;
            let kind = match r.u8()? {
                0 => AllocKind::Baseline,
                1 => AllocKind::Alloc,
                2 => AllocKind::Free,
                _ => return None,
            };
            Record::Alloc(AllocRecord {
                t_ns,
                process_id,
                kind,
                id: r.u64()?,
                size: r.u64()?,
                owner: r.str()?,
                label: r.str()?,
            })
        }
        4 => Record::Link(LinkRecord {
            t_ns: r.u64()?,
            process_id: r.u32()?,
            from_scope: r.u64()?,
            to_scope: r.u64()?,
            label: r.str()?,
        }),
        5 => Record::Headset(HeadsetFrame {
            t_ns: r.u64()?,
            process_id: r.u32()?,
            predicted_display_ns: r.u64()?,
            predicted_period_ns: r.u64()?,
            should_render: r.u8()? != 0,
        }),
        6 => Record::Counter(CounterRecord {
            t_ns: r.u64()?,
            process_id: r.u32()?,
            name: r.str()?,
            value: f64::from_bits(r.u64()?),
            unit: r.str()?,
        }),
        7 => Record::Gap(GapRecord {
            start_ns: r.u64()?,
            end_ns: r.u64()?,
            process_id: r.u32()?,
            lost: r.u64()?,
            what: r.str()?,
        }),
        8 => Record::Process(ProcessRecord {
            process_id: r.u32()?,
            name: r.str()?,
        }),
        10 => Record::FrameGpu(FrameGpuWork {
            stream: r.str()?,
            process_id: r.u32()?,
            submitted_ns: r.u64()?,
            start_ns: r.u64()?,
            end_ns: r.u64()?,
        }),
        9 => Record::Declare(match r.u8()? {
            0 => Declaration::Scope {
                name: r.str()?,
                category: *CATEGORIES.get(r.u8()? as usize)?,
            },
            1 => Declaration::Stream {
                stream: r.str()?,
                budget_ns: r.u64()?,
            },
            2 => Declaration::FrameScope {
                scope: r.str()?,
                stream: r.str()?,
            },
            _ => return None,
        }),
        _ => return None,
    })
}
