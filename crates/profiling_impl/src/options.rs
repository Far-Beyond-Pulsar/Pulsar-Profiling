//! Process-wide options a profiling recording can switch on.

use std::sync::atomic::{AtomicBool, Ordering};

use profiling_api::options::OptionsApi;

pub(crate) const API: OptionsApi = OptionsApi {
    set_uncap_frame_rate,
    uncap_frame_rate,
};

static UNCAP_FRAME_RATE: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_uncap_frame_rate(uncapped: bool) {
    UNCAP_FRAME_RATE.store(uncapped, Ordering::Relaxed);
}

fn uncap_frame_rate() -> bool {
    UNCAP_FRAME_RATE.load(Ordering::Relaxed)
}
