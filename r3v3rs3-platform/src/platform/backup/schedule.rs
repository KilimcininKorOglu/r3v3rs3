//! The scheduled backups.

use super::*;

/// How often the scheduler checks whether a backup is due.
const SCHEDULER_ROUND: std::time::Duration = std::time::Duration::from_secs(30);

/// Runs the backup scheduler until the server stops: every round it reads the settings and
/// takes the backups that their daily time has passed since the last backup.
pub fn spawn_scheduler(platform: &Arc<Platform>) {
    let weak = Arc::downgrade(platform);
    let cancel = platform.shutdown_token().clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(SCHEDULER_ROUND) => {}
            }
            let Some(platform) = weak.upgrade() else {
                return;
            };
            if let Err(err) = platform.run_scheduled_backups().await {
                tracing::error!(err = format!("{err:#}"), "the backup scheduler failed");
            }
        }
    });
}

fn ping_heartbeat(url_opt: &Option<String>) {
    if let Some(url) = url_opt
        && !url.trim().is_empty()
    {
        let url = url.clone();
        tokio::spawn(async move {
            // The URL often carries the token of the monitor, so the log leaves it out.
            if let Err(err) = send_heartbeat(&url).await {
                tracing::warn!("the backup heartbeat failed: {err:#}");
            }
        });
    }
}

async fn send_heartbeat(url: &str) -> anyhow::Result<()> {
    let client = crate::cdn::fetch::build_client().await?;
    let request = hyper::Request::builder()
        .method(hyper::Method::GET)
        .uri(url)
        .header(
            hyper::header::USER_AGENT,
            crate::release::user_agent("r3v3rs3-heartbeat")?,
        )
        .body(http_body_util::Full::new(hyper::body::Bytes::new()))?;
    tokio::time::timeout(std::time::Duration::from_secs(10), client.request(request))
        .await
        .map_err(|_| anyhow::anyhow!("the heartbeat timed out"))??;
    Ok(())
}

/// Maximum consecutive retry attempts for a scheduled backup in the same window.
pub const MAX_BACKUP_RETRIES: u32 = 3;

fn calculate_backoff_ms(attempts: u32) -> i64 {
    match attempts {
        1 => 60_000,
        2 => 300_000,
        _ => 900_000,
    }
}

impl Platform {
    async fn dispatch_backup_failure(&self, app_name: &str, app_id: ShortId, err: &anyhow::Error) {
        let summary = format!("Scheduled backup failed for database '{app_name}'");
        let data = serde_json::json!({
            "db_id": app_id.to_string(),
            "db_name": app_name,
            "error": err.to_string(),
        });
        self.dispatch_webhook_event(
            r3v3rs3_api::webhook::WebhookEvent::BackupFailure,
            summary,
            data,
        )
        .await;
    }

    pub fn is_backup_due(&self, app_id: ShortId, slot: i64, now: i64) -> bool {
        let guard = match self.backup_attempts.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(&(attempt_slot, count, next_at)) = guard.get(&app_id) else {
            return true;
        };
        if attempt_slot != slot {
            return true;
        }
        count < MAX_BACKUP_RETRIES && now >= next_at
    }

    pub fn record_backup_failure(&self, app_id: ShortId, slot: i64, now: i64) {
        let mut guard = match self.backup_attempts.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let count = match guard.get(&app_id) {
            Some(&(s, c, _)) if s == slot => c + 1,
            _ => 1,
        };
        let backoff_ms = calculate_backoff_ms(count);
        guard.insert(app_id, (slot, count, now + backoff_ms));
    }

    pub fn record_backup_success(&self, app_id: ShortId) {
        let mut guard = match self.backup_attempts.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.remove(&app_id);
    }

    /// Takes the backup of every managed database that the schedule is due for.
    async fn run_scheduled_backups(&self) -> anyhow::Result<()> {
        let config = self.backup_config().await?;
        let now = unix_ms() as i64;
        let Some(slot) = scheduled_slot_ms(&config.schedule, now) else {
            return Ok(());
        };
        self.check_database_backups(slot, now, &config).await
    }

    /// Checks every managed database for its due backup of `slot`. A database whose check
    /// fails does not stop the check of the other ones.
    pub(in crate::platform) async fn check_database_backups(
        &self,
        slot: i64,
        now: i64,
        config: &BackupConfig,
    ) -> anyhow::Result<()> {
        for app in self.apps().await? {
            if self.shutdown_token().is_cancelled() {
                return Ok(());
            }
            if app.spec.database.is_none() {
                continue;
            }
            if let Err(err) = self.check_app_backup(&app, slot, now, config).await {
                self.backup_check_failed(&app, slot, now, &err).await;
            }
        }
        Ok(())
    }

    /// Records a failed backup check of a database like a failed backup, so the same error is
    /// logged again only when the next try is due and not at every round.
    async fn backup_check_failed(&self, app: &AppEntry, slot: i64, now: i64, err: &anyhow::Error) {
        // A database that was deleted during the round has no backup to take.
        if !self.is_backup_due(app.id, slot, now)
            || matches!(self.store.app(app.id).await, Ok(None))
        {
            return;
        }
        tracing::error!(database = %app.name, err = format!("{err:#}"), "the scheduled backup check failed");
        self.record_backup_failure(app.id, slot, unix_ms() as i64);
    }

    pub(super) async fn check_app_backup(
        &self,
        app: &AppEntry,
        slot: i64,
        now: i64,
        config: &BackupConfig,
    ) -> anyhow::Result<()> {
        let last = self
            .list_backups(app.id)
            .await?
            .first()
            .map(|entry| entry.created_at);
        if now >= slot && last.is_none_or(|created_at| created_at < slot) {
            // A stopped database changes nothing, and its container cannot run the dump.
            if self.is_backup_due(app.id, slot, now)
                && !self.skips_stopped(app, &format!("scheduled backup {slot}"))
            {
                self.execute_scheduled_backup(app, slot, config).await;
            }
        } else if config.restore_test_enabled {
            self.verify_untested_backup(app.id).await;
        }
        Ok(())
    }

    async fn execute_scheduled_backup(&self, app: &AppEntry, slot: i64, config: &BackupConfig) {
        // The shutdown waits until a stopped backup removed what it left in the container.
        let _guard = self.track_job();
        match self.run_backup(app.id).await {
            Ok(_) => {
                self.record_backup_success(app.id);
                ping_heartbeat(&config.heartbeat_url);
                self.renew_base_backup(app).await;
            }
            // The database stays due, so the next platform takes the backup at once.
            Err(err) if is_stopped(&err) => {
                tracing::info!(database = %app.name, "the shutdown stopped the scheduled backup");
            }
            Err(err) => {
                // The wait starts when the backup fails, not when its round started: a dump
                // that fails after minutes would otherwise be due again at once.
                self.record_backup_failure(app.id, slot, unix_ms() as i64);
                tracing::error!(
                    err = format!("{err:#}"),
                    database = %app.name,
                    "the scheduled backup failed"
                );
                self.dispatch_backup_failure(app.name.as_str(), app.id, &err)
                    .await;
            }
        }
    }

    /// Takes a new base backup of a database that archives its log. It shortens the WAL that a
    /// recovery replays, and lets the retention drop the older WAL.
    async fn renew_base_backup(&self, app: &AppEntry) {
        if !super::super::wal::archives(app.spec.database.as_deref(), app.target) {
            return;
        }
        match self.take_base_backup(app.id, self.shutdown_token()).await {
            Ok(_) => {}
            Err(err) if is_stopped(&err) => {
                tracing::info!(database = %app.name, "the shutdown stopped the base backup");
            }
            Err(err) => {
                tracing::error!(err = format!("{err:#}"), database = %app.name, "the base backup failed");
            }
        }
    }

    async fn verify_untested_backup(&self, db_id: ShortId) {
        let backups = match self.list_backups(db_id).await {
            Ok(backups) => backups,
            Err(err) => return log_unverified_backup(db_id, &err),
        };
        if let Some(entry) = backups.into_iter().find(|b| b.verified_at.is_none()) {
            self.verify_stored_backup(db_id, &entry.id).await;
        }
    }
}

pub(super) fn log_unverified_backup(db_id: ShortId, err: &anyhow::Error) {
    tracing::error!(
        err = format!("{err:#}"),
        database = %db_id,
        "the automatic verification of a database backup did not run"
    );
}

/// The UTC milliseconds of today's scheduled time, when `schedule` is a valid `HH:MM`.
pub(super) fn scheduled_slot_ms(schedule: &str, now_ms: i64) -> Option<i64> {
    let (hour, minute) = schedule.split_once(':')?;
    let hour: i64 = hour.parse().ok()?;
    let minute: i64 = minute.parse().ok()?;
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) {
        return None;
    }
    let day = now_ms.div_euclid(86_400_000);
    Some(day * 86_400_000 + hour * 3_600_000 + minute * 60_000)
}
