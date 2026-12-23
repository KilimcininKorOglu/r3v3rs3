//! The start of a server whose stored ACME entries do not open. The requirement is safe reverse
//! proxy behavior: a damaged secret of one entry must not take the proxies of every domain down.

use crate::common;
use crate::config_backup_test::acme_entry;
use common::alloc_tcp_port;
use common::process::{ServerDir, ServerProcess, panel_proxy, wait_for_panel};
use r3v3rs3::config::KEY_FILE;
use r3v3rs3::config::sqlite::SqliteStorage;
use r3v3rs3::config::storage::Storage as _;
use r3v3rs3::keys::key_file::write_new_key_file;
use r3v3rs3_api::app::AppConfig;

/// Stores an entry and replaces the key file with one of another installation, which cannot open
/// the entry.
async fn save_closed_entry(dir: &ServerDir) -> anyhow::Result<()> {
    let storage = SqliteStorage::open(&dir.0).await?;
    storage.save_acme(&acme_entry()?).await?;
    storage.pool().close().await;
    let key_file = dir.0.join(KEY_FILE);
    std::fs::remove_file(&key_file)?;
    write_new_key_file(&key_file).await?;
    Ok(())
}

#[tokio::test]
async fn the_proxies_serve_while_an_acme_entry_does_not_open() -> anyhow::Result<()> {
    let panel = alloc_tcp_port().await?.socket_addr();
    let port = alloc_tcp_port().await?;
    let dir = ServerDir::new("acme-key", &AppConfig::default()).await?;
    dir.save_http_proxy(&port, panel_proxy("http", panel))
        .await?;
    save_closed_entry(&dir).await?;

    let _server = ServerProcess::start(&dir.0, panel, false)?;
    wait_for_panel(&port).await
}
