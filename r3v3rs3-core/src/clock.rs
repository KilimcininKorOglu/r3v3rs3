//! The wall clock time that the nodes of a cluster compare.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The longest time that the server counts ahead from now: 100 years. An instant further away
/// may lie beyond the range of the clock, so a longer ban or limit lasts this long.
pub const MAX_DURATION: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

/// The Unix time in milliseconds. A clock before the Unix epoch gives zero.
pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

pub fn unix_secs() -> u64 {
    unix_ms() / 1000
}
