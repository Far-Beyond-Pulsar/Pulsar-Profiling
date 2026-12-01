//! Pulsar-Profiling's recording format (`.pprec`).
//!
//! - [`Writer`] streams a recording to disk while it is made, with memory that
//!   does not grow with its length.
//! - [`Recording`] opens one by reading only its index and small series, then
//!   reads the spans a view needs into a budgeted cache ([`query`]).
//! - [`import`] converts a recording of the earlier SQLite form, and
//!   [`sql`] presents one as that form's `profile_events` table.
//!
//! See [`format`] for the layout.

mod codec;
pub mod format;
pub mod import;
pub mod interpret;
pub mod model;
pub mod query;
mod reader;
pub mod sql;
pub mod synth;
mod writer;

pub use format::{ChunkRef, EXTENSION, LOD_LEVELS, LOD_WIDTHS_NS};
pub use model::*;
pub use query::{coalesce, level_for, Fetch, Found, Item, LaneAgg, Progress, Request};
pub use reader::{
    CacheStats, ChunkList, MemoryPoint, MemorySeries, Recording, Stream, Totals, TrackIndex,
    DEFAULT_CACHE_BYTES,
};
pub use writer::{Writer, WriterStats, STALE_AFTER};
