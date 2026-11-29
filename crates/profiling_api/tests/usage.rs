//! The crate documentation's usage example. It was a doctest; rustdoc runs none for a
//! crate that is only a dylib.

use profiling_api::profile_scope;

fn expensive_function() {
    profile_scope!("expensive_function");
    // Your code here - timing is automatically captured
}

#[test]
fn the_usage_example_runs() {
    expensive_function();
}
