//! Tests that only measure.

/// Whether the tests that only measure shall run. They check nothing and take long, and some
/// need an optimized build, so `--ignored` alone does not start them.
///
/// ```text
/// TIVISOR_MEASURE=1 cargo test --release --test <file> -- --ignored --nocapture --test-threads=1 <name>
/// ```
pub fn wanted() -> bool {
    let wanted = std::env::var_os("TIVISOR_MEASURE").is_some();
    if !wanted {
        println!("NOT MEASURED, because TIVISOR_MEASURE is not set");
    }
    wanted
}
