//! The file layout, shared by the writer and the reader.
//!
//! ```text
//! header   MAGIC (8) version (u32) reserved (u32)
//! blocks   each: BlockHeader (40 bytes) + payload, appended while recording
//! index    one `Index` block, written when the recording is finished
//! trailer  index offset (u64) END_MAGIC (8)
//! ```
//!
//! Scope events are stored per **track**: one lane (a process's thread, or a
//! logical track such as the GPU queue) at one nesting depth. The spans of one
//! track follow each other in time, so a chunk of a track covers a tight time
//! range and a visible window needs only the chunks that overlap it. Each
//! chunk has an aggregate block (per name: calls, total, self, longest) so a
//! range aggregation reads whole chunks' totals instead of their rows. Beside
//! the raw rows, each track has levels of detail: runs of neighbouring spans
//! merged into blocks no longer than the level's width ([`LOD_WIDTHS_NS`]).
//!
//! Every block header carries its kind, track, time range and length, so a
//! recording that was never finished (a crash) is indexed again by walking the
//! blocks; only what was not yet flushed is lost.

use crate::codec::{Corrupt, Dec, DecResult, Enc};

pub(crate) const MAGIC: [u8; 8] = *b"PPREC\0\0\x01";
pub(crate) const END_MAGIC: [u8; 8] = *b"PPRECEND";
pub(crate) const VERSION: u32 = 1;
pub(crate) const FILE_HEADER_LEN: u64 = 16;
pub(crate) const BLOCK_MAGIC: u32 = u32::from_le_bytes(*b"PBLK");
pub(crate) const BLOCK_HEADER_LEN: usize = 40;
pub(crate) const TRAILER_LEN: u64 = 16;
/// No single block is larger than this; a header claiming more is corrupt.
pub(crate) const MAX_BLOCK_LEN: u32 = 1 << 30;

/// The extension of a recording in this format.
pub const EXTENSION: &str = "pprec";

/// Rows in a full raw chunk.
pub const CHUNK_ROWS: usize = 2048;
/// Blocks in a full level-of-detail chunk.
pub const LOD_ROWS: usize = 1024;
/// The longest a merged block of each level of detail may be, in nanoseconds
/// (a single span longer than that is its own block).
pub const LOD_WIDTHS_NS: [u64; 8] = [
    8_000,          // 8 us
    64_000,         // 64 us
    512_000,        // 0.5 ms
    4_096_000,      // 4 ms
    32_768_000,     // 33 ms
    262_144_000,    // 0.26 s
    2_097_152_000,  // 2.1 s
    16_777_216_000, // 17 s
];
pub const LOD_LEVELS: usize = LOD_WIDTHS_NS.len();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Kind {
    Raw = 1,
    Aggregate = 2,
    Lod = 3,
    Strings = 4,
    Lanes = 5,
    Frames = 6,
    Memory = 7,
    Allocs = 8,
    Checkpoint = 9,
    Links = 10,
    Misc = 11,
    Index = 12,
}

impl Kind {
    pub fn of(v: u8) -> DecResult<Self> {
        Ok(match v {
            1 => Self::Raw,
            2 => Self::Aggregate,
            3 => Self::Lod,
            4 => Self::Strings,
            5 => Self::Lanes,
            6 => Self::Frames,
            7 => Self::Memory,
            8 => Self::Allocs,
            9 => Self::Checkpoint,
            10 => Self::Links,
            11 => Self::Misc,
            12 => Self::Index,
            _ => return Err(Corrupt),
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct BlockHeader {
    pub kind: Kind,
    /// The level of detail, for [`Kind::Lod`].
    pub level: u8,
    /// The track (raw, aggregate and level-of-detail blocks) or stream.
    pub track: u32,
    /// Items in the payload.
    pub count: u32,
    pub len: u32,
    pub t_min: u64,
    pub t_max: u64,
}

impl BlockHeader {
    pub fn encode(&self) -> [u8; BLOCK_HEADER_LEN] {
        let mut e = Enc(Vec::with_capacity(BLOCK_HEADER_LEN));
        e.u32(BLOCK_MAGIC);
        e.u8(self.kind as u8);
        e.u8(self.level);
        e.u8(0);
        e.u8(0);
        e.u32(self.track);
        // `count` is bounded by the chunk sizes, `len` by `MAX_BLOCK_LEN`.
        e.u32(self.count);
        e.u32(self.len);
        e.u64(self.t_min);
        e.u64(self.t_max);
        let mut out = [0u8; BLOCK_HEADER_LEN];
        out[..e.0.len()].copy_from_slice(&e.0);
        out
    }

    pub fn decode(bytes: &[u8]) -> DecResult<Self> {
        let mut d = Dec::new(bytes);
        if d.u32()? != BLOCK_MAGIC {
            return Err(Corrupt);
        }
        let kind = Kind::of(d.u8()?)?;
        let level = d.u8()?;
        d.take(2)?;
        let track = d.u32()?;
        let count = d.u32()?;
        let len = d.u32()?;
        if len > MAX_BLOCK_LEN {
            return Err(Corrupt);
        }
        Ok(Self {
            kind,
            level,
            track,
            count,
            len,
            t_min: d.u64()?,
            t_max: d.u64()?,
        })
    }
}

/// Where a block is and what time it covers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChunkRef {
    /// Offset of the payload in the file.
    pub offset: u64,
    pub len: u32,
    pub count: u32,
    pub t_min: u64,
    pub t_max: u64,
}

impl ChunkRef {
    pub(crate) fn encode(&self, previous_offset: u64, e: &mut Enc) {
        e.delta(previous_offset, self.offset);
        e.var(u64::from(self.len));
        e.var(u64::from(self.count));
        e.var(self.t_min);
        e.var(self.t_max.saturating_sub(self.t_min));
    }

    pub(crate) fn decode(previous_offset: u64, d: &mut Dec) -> DecResult<Self> {
        let offset = d.delta(previous_offset)?;
        let len = d.var32()?;
        let count = d.var32()?;
        let t_min = d.var()?;
        let t_max = t_min.saturating_add(d.var()?);
        Ok(Self {
            offset,
            len,
            count,
            t_min,
            t_max,
        })
    }
}

pub(crate) fn encode_chunks(chunks: &[ChunkRef], e: &mut Enc) {
    e.var(chunks.len() as u64);
    let mut offset = 0;
    for c in chunks {
        c.encode(offset, e);
        offset = c.offset;
    }
}

pub(crate) fn decode_chunks(d: &mut Dec) -> DecResult<Vec<ChunkRef>> {
    let n = d.count()?;
    let mut out = Vec::with_capacity(n);
    let mut offset = 0;
    for _ in 0..n {
        let c = ChunkRef::decode(offset, d)?;
        offset = c.offset;
        out.push(c);
    }
    Ok(out)
}
