//! The Docker tests of the platform: they run the archive, recovery and tenant paths against a
//! real Docker Engine, so every test is `#[ignore]` and runs only on request. They live in
//! their own test binary, apart from the fast unit tests of the crate.
//!
//! The binary needs the `test-util` feature of the crate, which the crate enables for itself in
//! its dev-dependencies. The modules below give the test files the same paths that the internals
//! had inside the crate, so a test reads the same in both places.

mod binlog;
mod mongo;
mod redis;
mod tenant;
mod volume;
mod wal;

pub use r3v3rs3_platform::platform::Platform;
pub use r3v3rs3_platform::platform::docker_runtime;
pub use r3v3rs3_platform::platform::test_util::PlatformInternals;
pub use r3v3rs3_platform::{clock, runtime};

pub mod aof {
    pub use r3v3rs3_platform::platform::test_util::WRITES_BEFORE_STOP;
}

pub mod backup {
    pub use r3v3rs3_platform::platform::test_util::{
        dump_for_test, gzip, mongodb_uri, restore_for_test,
    };
}

pub mod bounded_runtime {
    pub use r3v3rs3_platform::platform::test_util::{BoundedRuntime, SMALL_PIECES};
}

pub mod database_env {
    pub use r3v3rs3_platform::platform::database_env::initial_db_env_entries;
}

pub mod deploy {
    pub use r3v3rs3_platform::platform::deploy::database_command;
}

pub mod tests {
    pub use r3v3rs3_platform::platform::test_util::{TempDir, platform_with, request};
}
