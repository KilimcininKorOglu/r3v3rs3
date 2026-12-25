//! General scheduled commands scheduler for platform apps. Runs commands inside the container
//! of a running deployment according to cron, time-of-day or interval schedules.

use super::{Platform, proxy};
use crate::clock::unix_ms;
use anyhow::Context as _;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{
    AppScheduledCommand, ScheduledCommandRequest, ScheduledCommandRunResult,
};
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;

/// How often the scheduler wakes up to check for due commands.
const SCHEDULER_INTERVAL: Duration = Duration::from_secs(30);

/// Maximum output bytes recorded for a command execution.
const MAX_OUTPUT_CHARS: usize = 4096;

/// Holds an executing scheduled command so that only one instance runs at a time.
pub struct ScheduledCommandLock {
    pub(super) platform: Arc<Platform>,
    pub(super) cmd_id: ShortId,
}

impl Drop for ScheduledCommandLock {
    fn drop(&mut self) {
        self.platform
            .running_scheduled_commands()
            .remove(&self.cmd_id);
    }
}

/// Spawns the background scheduler loop.
pub fn spawn_command_scheduler(platform: &Arc<Platform>) {
    let weak = Arc::downgrade(platform);
    let cancel = platform.shutdown_token().clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(SCHEDULER_INTERVAL) => {}
            }
            let Some(platform) = weak.upgrade() else {
                break;
            };
            platform.run_due_commands().await;
            platform.check_window_deployments().await;
        }
    });
}

impl Platform {
    /// Checks pending deployments whose maintenance window has opened and approves them.
    pub async fn check_window_deployments(self: &Arc<Self>) {
        let Ok(pending) = self.store.pending_deployments().await else {
            return;
        };
        let now = OffsetDateTime::now_utc();
        let hour = now.hour() as u32;
        let minute = now.minute() as u32;
        for dep in pending {
            let Ok(app) = self.app(dep.app).await else {
                continue;
            };
            if app.spec.require_approval
                || self.skips_stopped(&app, &format!("window deployment {}", dep.id))
            {
                continue;
            }
            let Some(window) = app.spec.deploy_window.as_deref() else {
                continue;
            };
            if r3v3rs3_api::platform::is_within_deploy_window(window, hour, minute) {
                let this = self.clone();
                let dep_id = dep.id;
                tokio::spawn(async move {
                    if let Err(err) = this.approve_window_deployment(dep_id).await {
                        tracing::warn!(err = format!("{err:#}"), %dep_id, "window deployment auto-approval failed");
                    }
                });
            }
        }
    }
    /// Checks all enabled scheduled commands and triggers those that are due.
    pub async fn run_due_commands(self: &Arc<Self>) {
        let Ok(commands) = self.store.list_all_enabled_scheduled_commands().await else {
            return;
        };
        let now = unix_ms() as i64;
        for cmd in commands {
            if is_schedule_due(&cmd.schedule, cmd.last_run_at, now)
                && !self.command_app_stopped(cmd.app_id, cmd.id).await
            {
                let Some(lock) = self.lock_scheduled_command(cmd.id) else {
                    continue;
                };
                // The other due commands wait for the next platform.
                let Ok(job) = self.begin_job() else {
                    return;
                };
                let this = self.clone();
                let cmd_id = cmd.id;
                tokio::spawn(async move {
                    let _held = (lock, job);
                    if let Err(err) = this.execute_scheduled_command_impl(cmd_id).await {
                        tracing::warn!(err = format!("{err:#}"), %cmd_id, "scheduled command failed");
                    }
                });
            }
        }
    }

    /// Whether the app of a due scheduled command is stopped, so the command waits. An app that
    /// cannot be read lets the command run, which reports the failure.
    async fn command_app_stopped(&self, app_id: ShortId, cmd_id: ShortId) -> bool {
        let Ok(app) = self.app(app_id).await else {
            return false;
        };
        self.skips_stopped(&app, &format!("scheduled command {cmd_id}"))
    }

    /// Executes a single scheduled command inside the container of its app.
    pub async fn execute_scheduled_command(
        self: &Arc<Self>,
        app_id: ShortId,
        cmd_id: ShortId,
    ) -> anyhow::Result<ScheduledCommandRunResult> {
        self.app(app_id).await?;
        let Some(cmd) = self.store.scheduled_command(cmd_id).await? else {
            return Err(r3v3rs3_api::error::Error::ScheduledCommandNotFound { id: cmd_id }.into());
        };
        if cmd.app_id != app_id {
            return Err(r3v3rs3_api::error::Error::ScheduledCommandNotFound { id: cmd_id }.into());
        }
        let Some(lock) = self.lock_scheduled_command(cmd_id) else {
            return Err(r3v3rs3_api::error::Error::ScheduledCommandRunning { id: cmd_id }.into());
        };
        // The run is its own task: a caller that goes away must not release the lock while the
        // command still runs in the container.
        let this = self.clone();
        let run = tokio::spawn(async move {
            let _lock = lock;
            this.execute_scheduled_command_impl(cmd_id).await
        });
        run.await.context("the scheduled command stopped")?
    }

    async fn execute_scheduled_command_impl(
        &self,
        cmd_id: ShortId,
    ) -> anyhow::Result<ScheduledCommandRunResult> {
        let _guard = self.track_job();
        let Some(cmd) = self.store.scheduled_command(cmd_id).await? else {
            return Err(r3v3rs3_api::error::Error::ScheduledCommandNotFound { id: cmd_id }.into());
        };
        let app = self.app(cmd.app_id).await?;
        let Some(deployment) = self.store.running_deployment(cmd.app_id).await? else {
            let name = app.name.to_string();
            return Err(r3v3rs3_api::error::Error::AppNotRunning { name }.into());
        };
        let container = proxy::container_name(cmd.app_id, deployment)?;
        let runtime = self.runtime(app.target);

        let start = std::time::Instant::now();
        let exec_cmd = vec!["sh".into(), "-c".into(), cmd.command.clone()];
        let run_at = unix_ms() as i64;

        // The runtime keeps the limit: it kills the processes of a command that runs past it
        // before it answers, so the lock of the command is free only once they are gone.
        let limit = self.timing.command_timeout;
        let result = runtime
            .exec_capture_within(&container, exec_cmd, Vec::new(), limit)
            .await;
        let duration_ms = start.elapsed().as_millis() as u64;

        let (success, status, output) = format_command_result(result);

        self.store
            .record_scheduled_command_run(cmd_id, run_at, &status, &output)
            .await?;

        Ok(ScheduledCommandRunResult {
            success,
            status,
            output,
            duration_ms,
        })
    }

    /// Lists all scheduled commands of an app.
    pub async fn scheduled_commands(
        &self,
        app_id: ShortId,
    ) -> anyhow::Result<Vec<AppScheduledCommand>> {
        self.app(app_id).await?;
        self.store.list_scheduled_commands(app_id).await
    }

    /// Adds a new scheduled command for an app.
    pub async fn add_scheduled_command(
        &self,
        app_id: ShortId,
        req: ScheduledCommandRequest,
    ) -> anyhow::Result<AppScheduledCommand> {
        req.validate()?;
        self.app(app_id).await?;
        let now = unix_ms() as i64;
        let cmd = AppScheduledCommand {
            id: ShortId::new(),
            app_id,
            name: req.name.trim().to_string(),
            schedule: req.schedule.trim().to_string(),
            command: req.command.trim().to_string(),
            enabled: req.enabled,
            last_run_at: None,
            last_status: None,
            last_output: None,
            created_at: now,
            updated_at: now,
        };
        self.store.insert_scheduled_command(&cmd).await?;
        Ok(cmd)
    }

    /// Updates an existing scheduled command of an app.
    pub async fn update_scheduled_command(
        &self,
        app_id: ShortId,
        cmd_id: ShortId,
        req: ScheduledCommandRequest,
    ) -> anyhow::Result<AppScheduledCommand> {
        req.validate()?;
        self.app(app_id).await?;
        let Some(mut cmd) = self.store.scheduled_command(cmd_id).await? else {
            return Err(r3v3rs3_api::error::Error::ScheduledCommandNotFound { id: cmd_id }.into());
        };
        if cmd.app_id != app_id {
            return Err(r3v3rs3_api::error::Error::ScheduledCommandNotFound { id: cmd_id }.into());
        }
        cmd.name = req.name.trim().to_string();
        cmd.schedule = req.schedule.trim().to_string();
        cmd.command = req.command.trim().to_string();
        cmd.enabled = req.enabled;
        cmd.updated_at = unix_ms() as i64;
        self.store.update_scheduled_command(&cmd).await?;
        Ok(cmd)
    }

    /// Deletes a scheduled command of an app.
    pub async fn delete_scheduled_command(
        &self,
        app_id: ShortId,
        cmd_id: ShortId,
    ) -> anyhow::Result<()> {
        self.app(app_id).await?;
        let Some(cmd) = self.store.scheduled_command(cmd_id).await? else {
            return Err(r3v3rs3_api::error::Error::ScheduledCommandNotFound { id: cmd_id }.into());
        };
        if cmd.app_id != app_id {
            return Err(r3v3rs3_api::error::Error::ScheduledCommandNotFound { id: cmd_id }.into());
        }
        self.store.delete_scheduled_command(cmd_id).await
    }
}

fn format_command_result(result: anyhow::Result<Vec<u8>>) -> (bool, String, String) {
    match result {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let truncated = if text.len() > MAX_OUTPUT_CHARS {
                // The limit counts bytes, and a cut inside a character would panic.
                let end = text.floor_char_boundary(MAX_OUTPUT_CHARS);
                format!("{}... [truncated]", &text[..end])
            } else {
                text.into_owned()
            };
            (true, "ok".to_string(), truncated)
        }
        Err(err) => {
            let err_msg = format!("{err:#}");
            (false, format!("failed: {err_msg}"), err_msg)
        }
    }
}

/// Checks whether a given schedule expression is due at `now_ms` based on `last_run_at`.
pub fn is_schedule_due(schedule: &str, last_run_at: Option<i64>, now_ms: i64) -> bool {
    let trimmed = schedule.trim();
    if let Some(slot) = daily_slot_ms(trimmed, now_ms) {
        return now_ms >= slot && last_run_at.is_none_or(|last| last < slot);
    }
    if let Some(interval) = parse_interval_ms(trimmed) {
        return last_run_at.is_none_or(|last| now_ms.saturating_sub(last) >= interval);
    }
    let Ok(dt) = OffsetDateTime::from_unix_timestamp(now_ms / 1000) else {
        return false;
    };
    if match_cron_5(trimmed, &dt) {
        let current_minute = (now_ms / 60_000) * 60_000;
        return last_run_at.is_none_or(|last| last < current_minute);
    }
    false
}

/// Computes the UTC millisecond timestamp of today's `HH:MM` time.
fn daily_slot_ms(schedule: &str, now_ms: i64) -> Option<i64> {
    let (hour, minute) = schedule.split_once(':')?;
    let hour: i64 = hour.parse().ok()?;
    let minute: i64 = minute.parse().ok()?;
    if !(0..24).contains(&hour) || !(0..60).contains(&minute) {
        return None;
    }
    let day = now_ms.div_euclid(86_400_000);
    Some(day * 86_400_000 + hour * 3_600_000 + minute * 60_000)
}

/// Minimum interval allowed for scheduled command execution (10 seconds).
const MIN_INTERVAL_MS: i64 = 10_000;

/// Parses intervals such as `@hourly`, `@daily`, `30m`, `1h`, `@every 15m`.
/// Rejects non-positive intervals and durations shorter than 10 seconds.
fn parse_interval_ms(expr: &str) -> Option<i64> {
    let clean = expr.trim().strip_prefix("@every ").unwrap_or(expr).trim();
    match clean {
        "@hourly" | "hourly" => return Some(3_600_000),
        "@daily" | "daily" => return Some(86_400_000),
        _ => {}
    }
    let (num, multiplier) = if let Some(num) = clean.strip_suffix('m') {
        (num, 60_000)
    } else if let Some(num) = clean.strip_suffix('h') {
        (num, 3_600_000)
    } else if let Some(num) = clean.strip_suffix('s') {
        (num, 1_000)
    } else {
        let num = clean.strip_suffix('d')?;
        (num, 86_400_000)
    };
    let val: i64 = num.parse().ok()?;
    let ms = val.checked_mul(multiplier)?;
    (ms >= MIN_INTERVAL_MS).then_some(ms)
}

/// Evaluates a 5-field cron expression: `minute hour dom month dow`.
fn match_cron_5(schedule: &str, dt: &OffsetDateTime) -> bool {
    let fields: Vec<&str> = schedule.split_whitespace().collect();
    if fields.len() != 5 {
        return false;
    }
    let min = dt.minute() as u32;
    let hour = dt.hour() as u32;
    let dom = dt.day() as u32;
    let month = dt.month() as u32;
    let dow = dt.weekday().number_days_from_sunday() as u32;

    match_cron_field(fields[0], min, 0)
        && match_cron_field(fields[1], hour, 0)
        && match_cron_field(fields[2], dom, 1)
        && match_cron_field(fields[3], month, 1)
        && match_cron_weekday(fields[4], dow)
}

/// Matches the day-of-week field. Sunday is 0 and also 7, as in crontab(5).
fn match_cron_weekday(expr: &str, days_from_sunday: u32) -> bool {
    match_cron_field(expr, days_from_sunday, 0)
        || (days_from_sunday == 0 && match_cron_field(expr, 7, 0))
}

/// Matches a single cron field against an integer value. `first` is the lowest value of the
/// field: a step counts from it, so `*/2` of the day of the month is 1, 3, 5 and so on.
fn match_cron_field(expr: &str, val: u32, first: u32) -> bool {
    if expr == "*" {
        return true;
    }
    if let Some(step_str) = expr.strip_prefix("*/")
        && let Ok(step) = step_str.parse::<u32>()
    {
        return step > 0 && val >= first && (val - first).is_multiple_of(step);
    }
    for part in expr.split(',') {
        if let Some((start, end)) = part.split_once('-')
            && let (Ok(s), Ok(e)) = (start.parse::<u32>(), end.parse::<u32>())
        {
            if (s..=e).contains(&val) {
                return true;
            }
        } else if let Ok(n) = part.parse::<u32>()
            && n == val
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Source: the output of a command is outside data, and a run must always be recorded. A
    /// character that crosses the size limit must shorten the output, not stop the run.
    #[test]
    fn long_output_is_cut_before_a_character_that_crosses_the_limit() {
        let ascii = "a".repeat(MAX_OUTPUT_CHARS - 1);
        for tail in ["é".as_bytes(), &[0xff, 0xff][..]] {
            let mut output = ascii.clone().into_bytes();
            output.extend_from_slice(tail);
            let (ok, status, text) = format_command_result(Ok(output));
            assert!(ok);
            assert_eq!(status, "ok");
            assert_eq!(text, format!("{ascii}... [truncated]"));
        }
    }

    #[test]
    fn daily_schedule_due_check() {
        let schedule = "04:30";
        let slot = daily_slot_ms(schedule, 100_000_000).unwrap();
        assert!(!is_schedule_due(schedule, None, slot - 1000));
        assert!(is_schedule_due(schedule, None, slot + 1000));
        assert!(!is_schedule_due(schedule, Some(slot + 500), slot + 1000));
    }

    #[test]
    fn interval_schedule_due_check() {
        let now = 1_000_000_000;
        assert!(is_schedule_due("15m", None, now));
        assert!(is_schedule_due("15m", Some(now - 15 * 60_000), now));
        assert!(!is_schedule_due("15m", Some(now - 10 * 60_000), now));
        assert!(is_schedule_due("@hourly", Some(now - 3_600_000), now));
        assert!(is_schedule_due("1d", Some(now - 86_400_000), now));
    }

    #[test]
    fn non_positive_and_sub_minimum_intervals_are_rejected() {
        let now = 1_000_000_000;
        assert!(!is_schedule_due("0s", None, now));
        assert!(!is_schedule_due("0s", Some(now), now));
        assert!(!is_schedule_due("-1s", Some(now), now));
        assert!(!is_schedule_due("-10m", Some(now), now));
        assert!(!is_schedule_due("5s", Some(now), now));
        assert!(is_schedule_due("10s", None, now));
        assert!(is_schedule_due("10s", Some(now - 10_000), now));
    }

    #[test]
    fn cron_5_field_matching() {
        let dt = OffsetDateTime::from_unix_timestamp(1700000000).unwrap();
        assert!(match_cron_field("*", 5, 0));
        assert!(match_cron_field("*/5", 15, 0));
        assert!(!match_cron_field("*/5", 16, 0));
        assert!(match_cron_field("1,2,5", 5, 0));
        assert!(!match_cron_field("1,2,5", 3, 0));
        assert!(match_cron_field("1-5", 3, 0));
        assert!(!match_cron_field("1-5", 6, 0));
        assert!(match_cron_5("* * * * *", &dt));
    }

    /// Midnight UTC of a day of the calendar.
    fn midnight(year: i32, month: time::Month, day: u8) -> OffsetDateTime {
        time::Date::from_calendar_date(year, month, day)
            .unwrap()
            .midnight()
            .assume_utc()
    }

    /// crontab(5): in the day-of-week field "0 or 7 is Sunday". The validation accepts 7, so a
    /// schedule with it must run on Sunday. 27 December 2026 is a Sunday.
    #[test]
    fn day_of_week_seven_is_sunday() {
        use time::Month::December;
        let sunday = midnight(2026, December, 27);
        let saturday = midnight(2026, December, 26);
        let monday = midnight(2026, December, 28);
        for schedule in ["0 0 * * 7", "0 0 * * 0", "0 0 * * 5-7", "0 0 * * 1,7"] {
            assert!(match_cron_5(schedule, &sunday), "{schedule}");
        }
        assert!(!match_cron_5("0 0 * * 7", &saturday));
        assert!(!match_cron_5("0 0 * * 7", &monday));
        assert!(match_cron_5("0 0 * * 5-7", &saturday));
        assert!(!match_cron_5("0 0 * * 5-7", &monday));
    }

    /// crontab(5): a step after `*` walks the whole range of the field, and the range of the
    /// day of the month and of the month starts at 1. So `*/2` is 1, 3, 5 and so on there.
    #[test]
    fn a_step_counts_from_the_first_value_of_its_field() {
        use time::Month::{December, February, January, November};
        let every_other_day = "0 0 */2 * *";
        assert!(match_cron_5(every_other_day, &midnight(2026, December, 1)));
        assert!(!match_cron_5(every_other_day, &midnight(2026, December, 2)));
        assert!(match_cron_5(every_other_day, &midnight(2026, December, 31)));

        let every_other_month = "0 0 1 */2 *";
        assert!(match_cron_5(every_other_month, &midnight(2027, January, 1)));
        assert!(!match_cron_5(
            every_other_month,
            &midnight(2027, February, 1)
        ));
        assert!(match_cron_5(
            every_other_month,
            &midnight(2026, November, 1)
        ));
        assert!(!match_cron_5(
            every_other_month,
            &midnight(2026, December, 1)
        ));

        // Minutes and hours start at 0, so their steps stay where they were.
        let noon = midnight(2026, December, 1) + Duration::from_secs(12 * 3600);
        assert!(match_cron_5("0 */6 * * *", &noon));
        assert!(!match_cron_5("0 */5 * * *", &noon));
    }

    #[test]
    fn format_command_result_success_and_errors() {
        let ok_res = Ok(b"hello world".to_vec());
        let (success, status, output) = format_command_result(ok_res);
        assert!(success);
        assert_eq!(status, "ok");
        assert_eq!(output, "hello world");

        let err_res = Err(anyhow::anyhow!("exec failed"));
        let (success, status, output) = format_command_result(err_res);
        assert!(!success);
        assert!(status.contains("failed: exec failed"));
        assert_eq!(output, "exec failed");
    }
}
