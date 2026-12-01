//! The one place that knows scope names: which scopes delimit a frame when no
//! producer says so. A recording marks what was derived from them as
//! inferred. Producers say it themselves by marking frames
//! ([`profiling_api::record_frame`]) or declaring a frame scope
//! ([`profiling_api::Declaration::FrameScope`]).

/// Scopes known to be one frame each, used only for a thread that marks no
/// frames of its own.
pub const KNOWN_FRAME_SCOPES: &[&str] = &[
    "Game::Frame",
    "VR::frame",
    "TickLoop::tick",
    "PIE::pie_tick",
];
