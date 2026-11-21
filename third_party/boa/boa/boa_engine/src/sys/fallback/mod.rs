// Reexports `std::time` for all other platforms. This could cause panics on
// platforms that don't support `Instant::now()`.
pub(crate) use std::time;

/// Random `f64` in `[0, 1)` supplied by the FerrumOS platform hook.
pub(crate) fn random_f64() -> f64 {
    std::platform::random_f64()
}

pub(crate) fn floor(x: f64) -> f64 {
    x.floor()
}
pub(crate) fn trunc(x: f64) -> f64 {
    x.trunc()
}
