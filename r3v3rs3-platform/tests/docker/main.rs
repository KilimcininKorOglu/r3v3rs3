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

use r3v3rs3_api::container::VolumeName;
use std::sync::Arc;

/// Deletes every app of the platform together with its named volumes: the volumes of its spec
/// and the archive volume `r3v3rs3-wal-<id>` of a PostgreSQL database. The platform keeps the
/// named volumes of a deleted app, so without this every run leaves its volumes on the engine.
pub async fn remove_apps(platform: &Arc<Platform>) -> anyhow::Result<()> {
    let host = std::env::var("DOCKER_HOST").unwrap_or("unix:///var/run/docker.sock".into());
    let docker = docker_runtime(&host)?;
    for app in platform.apps().await? {
        let mut volumes: Vec<VolumeName> =
            app.spec.volumes.iter().map(|m| m.volume.clone()).collect();
        volumes.push(format!("r3v3rs3-wal-{}", app.id).parse()?);
        platform.delete_app(app.id).await?;
        for volume in &volumes {
            docker.remove_volume(volume).await?;
        }
    }
    Ok(())
}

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
