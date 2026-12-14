//! Human-readable progress for `batch watch` and for a batch run in an interactive terminal.
//! Everything here reads local files only, so watching costs no NetSuite concurrency.

use std::fmt::Write as _;
use std::io::Write as _;
use std::time::Duration;

use super::journal::{DriverState, JournalStore, unix_now};
use super::summary::{self, RunState, RunStatus};
use crate::error::CliError;

const BAR_WIDTH: usize = 30;
/// For runs without a lock file (started by an older version), the only sign of a dead driver is
/// a status file this old.
const STALE_AFTER_SECS: u64 = 60;
const WATCH_INTERVAL: Duration = Duration::from_secs(1);

/// What the bar measures: records when their outcomes arrive one by one
/// (`--detailed-progress`), otherwise chunks, since record counts then jump a chunk at a time.
struct Progress {
    done: usize,
    total: usize,
    unit: &'static str,
}

fn progress(status: &RunStatus) -> Progress {
    if status.detailed {
        Progress {
            done: status.counts.succeeded + status.counts.failed,
            total: status.counts.total,
            unit: "records",
        }
    } else {
        Progress {
            done: status.chunks_done,
            total: status.chunks_total,
            unit: "chunks",
        }
    }
}

fn percent(progress: &Progress) -> usize {
    (progress.done * 100)
        .checked_div(progress.total)
        .unwrap_or(100)
}

fn bar(progress: &Progress) -> String {
    let filled = (progress.done * BAR_WIDTH)
        .checked_div(progress.total)
        .unwrap_or(BAR_WIDTH)
        .min(BAR_WIDTH);
    format!("[{}{}]", "#".repeat(filled), "-".repeat(BAR_WIDTH - filled))
}

#[must_use]
pub fn format_duration(seconds: u64) -> String {
    if seconds >= 3600 {
        format!("{}h{:02}m", seconds / 3600, (seconds % 3600) / 60)
    } else if seconds >= 60 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

fn eta(status: &RunStatus, progress: &Progress, now: u64) -> Option<String> {
    let done = progress.done as u64;
    let remaining = progress.total.saturating_sub(progress.done) as u64;
    let elapsed = now.saturating_sub(status.started_at);
    if done == 0 || remaining == 0 || status.state != RunState::Running {
        return None;
    }
    Some(format_duration(elapsed * remaining / done))
}

/// One line for the stderr of an interactive `batch` run, redrawn in place with `\r`.
#[must_use]
pub fn progress_line(status: &RunStatus) -> String {
    let now = unix_now();
    let progress = progress(status);
    let mut line = format!(
        "{} {} {:>3}%  {}/{} {}  ok {}  failed {}  jobs {}  {}",
        status.run_id,
        bar(&progress),
        percent(&progress),
        progress.done,
        progress.total,
        progress.unit,
        status.counts.succeeded,
        status.counts.failed,
        status.running_jobs.len(),
        format_duration(now.saturating_sub(status.started_at)),
    );
    if let Some(eta) = eta(status, &progress, now) {
        let _ = write!(line, "  eta ~{eta}");
    }
    line
}

/// The multi-line `batch watch` view. `driver` is only consulted while the status says running.
#[must_use]
pub fn dashboard(status: &RunStatus, now: u64, driver: DriverState) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "batch {}  {} {}  (account {})",
        status.run_id,
        status.op.as_str(),
        status.record_type,
        status.alias
    );
    let progress = progress(status);
    let _ = writeln!(
        out,
        "{} {:>3}%  {}/{} {} processed",
        bar(&progress),
        percent(&progress),
        progress.done,
        progress.total,
        progress.unit
    );
    let _ = write!(
        out,
        "ok {}   failed {}   pending {}   elapsed {}",
        status.counts.succeeded,
        status.counts.failed,
        status.counts.pending,
        format_duration(now.saturating_sub(status.started_at))
    );
    if let Some(eta) = eta(status, &progress, now) {
        let _ = write!(out, "   eta ~{eta}");
    }
    out.push('\n');
    let queued = status
        .chunks_total
        .saturating_sub(status.chunks_done + status.running_jobs.len());
    let _ = write!(
        out,
        "chunks: {} done, {} running",
        status.chunks_done,
        status.running_jobs.len()
    );
    if !status.running_jobs.is_empty() {
        let _ = write!(out, " (jobs {})", status.running_jobs.join(", "));
    }
    let _ = writeln!(out, ", {queued} queued");
    if !status.recent_failures.is_empty() {
        out.push_str("recent failures:\n");
        let column = |text: Option<&str>| text.unwrap_or("-").chars().count();
        let ref_width = status
            .recent_failures
            .iter()
            .map(|failure| column(failure.item_ref.as_deref()))
            .max()
            .unwrap_or(1);
        let code_width = status
            .recent_failures
            .iter()
            .map(|failure| column(failure.code.as_deref()))
            .max()
            .unwrap_or(1);
        for failure in &status.recent_failures {
            let _ = writeln!(
                out,
                "  #{:<6} {:<ref_width$}  {:<code_width$}  {}",
                failure.index,
                failure.item_ref.as_deref().unwrap_or("-"),
                failure.code.as_deref().unwrap_or("-"),
                truncate(&failure.detail, 80)
            );
        }
    }
    let _ = writeln!(out, "{}", state_line(status, now, driver));
    out
}

fn state_line(status: &RunStatus, now: u64, driver: DriverState) -> String {
    let age = now.saturating_sub(status.updated_at);
    match status.state {
        RunState::Completed => format!(
            "completed: {} ok, {} failed",
            status.counts.succeeded, status.counts.failed
        ),
        RunState::Stopped => format!(
            "stopped by --fail-fast: {} failed, {} not submitted",
            status.counts.failed, status.counts.pending
        ),
        RunState::Running if driver == DriverState::Gone => format!(
            "the driving process has exited. Resume: netsuite-cli batch wait {}",
            status.run_id
        ),
        RunState::Running if driver == DriverState::Unknown && age > STALE_AFTER_SECS => format!(
            "no update for {}; the driving process may have died. Resume: netsuite-cli batch wait {}",
            format_duration(age),
            status.run_id
        ),
        RunState::Running => format!("running (updated {age}s ago)"),
        RunState::Pending => format!(
            "paused: jobs continue in NetSuite but nothing is collecting results. Resume: netsuite-cli batch wait {}",
            status.run_id
        ),
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let kept: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{kept}…")
    }
}

/// Redraws the run's status until it completes or stops. A paused run (between `batch wait`
/// calls) keeps being watched, since an agent usually resumes it shortly. On a terminal the
/// screen is redrawn in place; otherwise a new view is printed only when something changes.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if the run has no status file.
pub async fn watch(store: &JournalStore, run_id: &str, interactive: bool) -> Result<(), CliError> {
    let mut last_view = String::new();
    loop {
        let (status, driver) = load_with_driver(store, run_id)?;
        let now = unix_now();
        let view = dashboard(&status, now, driver);
        // Compare without the clock-driven parts so a piped watch prints only real changes.
        let changed = strip_clock(&view) != strip_clock(&last_view);
        let mut stdout = std::io::stdout().lock();
        if interactive {
            let _ = write!(stdout, "\x1b[H\x1b[2J{view}");
        } else if changed {
            let _ = writeln!(stdout, "{view}");
        }
        let _ = stdout.flush();
        drop(stdout);
        last_view = view;
        if matches!(status.state, RunState::Completed | RunState::Stopped) {
            return Ok(());
        }
        tokio::time::sleep(WATCH_INTERVAL).await;
    }
}

/// The status and, while it says running, whether a driver still holds the run's lock. A driver
/// writes its final status before releasing the lock, so after finding the lock free the status
/// is read again: a run that finished in between then shows as finished, not as a dead driver.
fn load_with_driver(
    store: &JournalStore,
    run_id: &str,
) -> Result<(RunStatus, DriverState), CliError> {
    let status = load_status_or_journal(store, run_id)?;
    if status.state != RunState::Running {
        return Ok((status, DriverState::Unknown));
    }
    match store.driver_state(run_id) {
        DriverState::Gone => Ok((load_status_or_journal(store, run_id)?, DriverState::Gone)),
        driver => Ok((status, driver)),
    }
}

/// The status file, or, if it isn't there yet (a run written by an older version, or one whose
/// driver died before its first status write), a status derived from the journal. Its
/// `updated_at` is the run's start, so a run nobody is driving shows as stale.
fn load_status_or_journal(store: &JournalStore, run_id: &str) -> Result<RunStatus, CliError> {
    store.load_status(run_id).or_else(|status_error| {
        let journal = store.load(run_id).map_err(|_| status_error)?;
        let mut status = summary::status(&journal, true);
        status.updated_at = journal.created_at;
        Ok(status)
    })
}

fn strip_clock(view: &str) -> String {
    view.lines()
        .filter(|line| {
            !line.starts_with("ok ")
                && !line.starts_with("running (updated")
                && !line.starts_with("no update for")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::super::journal::BatchOp;
    use super::super::summary::{Counts, Failure};
    use super::*;

    fn status(state: RunState, succeeded: usize, failed: usize, total: usize) -> RunStatus {
        RunStatus {
            detailed: true,
            ..chunked(state, succeeded, failed, total)
        }
    }

    fn chunked(state: RunState, succeeded: usize, failed: usize, total: usize) -> RunStatus {
        RunStatus {
            run_id: "b1234abcd".into(),
            op: BatchOp::Create,
            record_type: "customer".into(),
            alias: "dev".into(),
            state,
            counts: Counts {
                total,
                succeeded,
                failed,
                pending: total - succeeded - failed,
            },
            chunks_total: 3,
            chunks_done: 1,
            running_jobs: vec!["5101".into()],
            started_at: 1_000,
            updated_at: 1_100,
            driver_active: state == RunState::Running,
            recent_failures: vec![Failure {
                index: 17,
                item_ref: Some("eid:ACME-17".into()),
                status: 400,
                code: Some("INVALID_VALUE".into()),
                detail: "Unable to parse value".into(),
            }],
            detailed: false,
        }
    }

    #[test]
    fn dashboard_shows_counts_jobs_failures_and_eta() {
        let view = dashboard(
            &status(RunState::Running, 90, 10, 250),
            1_100,
            DriverState::Alive,
        );
        assert!(view.contains(" 40%  100/250 records processed"), "{view}");
        assert!(
            view.contains("ok 90   failed 10   pending 150   elapsed 1m40s   eta ~2m30s"),
            "{view}"
        );
        assert!(
            view.contains("chunks: 1 done, 1 running (jobs 5101), 1 queued"),
            "{view}"
        );
        assert!(
            view.contains("#17     eid:ACME-17  INVALID_VALUE"),
            "{view}"
        );
        assert!(view.contains("running (updated 0s ago)"), "{view}");
    }

    #[test]
    fn without_detailed_progress_the_bar_counts_chunks() {
        let view = dashboard(
            &chunked(RunState::Running, 90, 10, 250),
            1_100,
            DriverState::Alive,
        );
        assert!(view.contains(" 33%  1/3 chunks processed"), "{view}");
        assert!(view.contains("elapsed 1m40s   eta ~3m20s"), "{view}");
        let line = progress_line(&chunked(RunState::Running, 90, 10, 250));
        assert!(
            line.contains(" 33%  1/3 chunks  ok 90  failed 10  jobs 1"),
            "{line}"
        );
    }

    #[test]
    fn dashboard_flags_a_dead_driver_and_a_paused_run() {
        let running = status(RunState::Running, 0, 0, 10);
        // A held lock means the driver is alive, however long since its last status write.
        let slow = dashboard(&running, 1_100 + 600, DriverState::Alive);
        assert!(slow.contains("running (updated 600s ago)"), "{slow}");
        // A free lock means the driver is gone, right away.
        let gone = dashboard(&running, 1_100, DriverState::Gone);
        assert!(
            gone.contains("has exited. Resume: netsuite-cli batch wait b1234abcd"),
            "{gone}"
        );
        // No lock file (an older run): fall back to the status file's age.
        let fresh = dashboard(&running, 1_100 + 30, DriverState::Unknown);
        assert!(fresh.contains("running (updated 30s ago)"), "{fresh}");
        let stale = dashboard(&running, 1_100 + 120, DriverState::Unknown);
        assert!(
            stale.contains("may have died. Resume: netsuite-cli batch wait b1234abcd"),
            "{stale}"
        );
        let paused = dashboard(
            &status(RunState::Pending, 0, 0, 10),
            1_100,
            DriverState::Unknown,
        );
        assert!(paused.contains("paused"), "{paused}");
    }

    #[test]
    fn watch_falls_back_to_the_journal_until_the_status_file_exists() {
        use super::super::journal::{ChunkInput, Journal, RunSpec};
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().to_path_buf());
        let journal = Journal::new(
            RunSpec {
                alias: "dev".into(),
                account_id: "TSTDRV1".into(),
                op: BatchOp::Delete,
                record_type: "customer".into(),
                parallel: false,
                fail_fast: false,
                concurrency: 2,
                detailed_progress: false,
                replace: None,
            },
            ChunkInput::Ids((0..150).map(|id| id.to_string()).collect()),
        );
        store.save(&journal).unwrap();
        let status = load_status_or_journal(&store, &journal.run_id).unwrap();
        assert_eq!(status.state, RunState::Running);
        assert_eq!(status.counts.pending, 150);
        assert_eq!(status.chunks_total, 2);
        assert_eq!(status.updated_at, journal.created_at);

        let (_, unlocked) = load_with_driver(&store, &journal.run_id).unwrap();
        assert_eq!(unlocked, DriverState::Unknown);
        let held = store.lock(&journal.run_id).unwrap();
        let (_, driving) = load_with_driver(&store, &journal.run_id).unwrap();
        assert_eq!(driving, DriverState::Alive);
        drop(held);
        let (_, gone) = load_with_driver(&store, &journal.run_id).unwrap();
        assert_eq!(gone, DriverState::Gone);

        let missing = load_status_or_journal(&store, "b00000000").unwrap_err();
        assert!(
            missing.to_string().contains("no batch run 'b00000000'"),
            "{missing}"
        );
    }

    #[test]
    fn durations_render_compactly() {
        assert_eq!(format_duration(5), "5s");
        assert_eq!(format_duration(125), "2m05s");
        assert_eq!(format_duration(3_725), "1h02m");
    }
}
