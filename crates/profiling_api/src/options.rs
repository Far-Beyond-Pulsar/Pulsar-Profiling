//! Process-wide options a profiling recording can switch on.

use crate::boundary::api;

pulsar_boundary::boundary! {
    /// The implementation's functions of this module.
    pub struct OptionsApi via (api().options);
    free {
        /// Ask the engine to drop its target frame rate while a recording runs, so the
        /// renderer goes as fast as it can instead of pacing to the display refresh.
        ///
        /// This only records the request; the render thread and the presentation layer
        /// read it. The recording UI sets it when a capture starts and clears it when the
        /// capture stops.
        pub fn set_uncap_frame_rate(uncapped: bool);
        /// Whether the frame-rate cap is currently lifted for a recording.
        pub fn uncap_frame_rate() -> bool;
    }
}
