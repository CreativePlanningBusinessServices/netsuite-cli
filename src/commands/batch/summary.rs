use serde::{Deserialize, Serialize};

use super::journal::{BatchOp, ChunkState, ItemOutcome, Journal, unix_now};

/// Up to this many records, the final summary lists every record id inline.
pub const INLINE_IDS_MAX: usize = 500;
/// The final summary lists at most this many failures; `--output` has them all.
pub const INLINE_FAILURES_MAX: usize = 50;
/// The status file keeps this many of the latest failures for `batch watch`.
const RECENT_FAILURES_MAX: usize = 5;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    /// A process is driving the run right now.
    Running,
    /// Every item has an outcome.
    Completed,
    /// `--fail-fast` stopped submitting after a failure; unsubmitted items stay pending.
    Stopped,
    /// Jobs are queued or running but nothing is driving the run; `batch wait` resumes it.
    Pending,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Failure {
    pub index: usize,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub item_ref: Option<String>,
    pub status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub detail: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub pending: usize,
}

/// The small snapshot written every poll cycle for `batch watch`.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RunStatus {
    pub run_id: String,
    pub op: BatchOp,
    pub record_type: String,
    pub alias: String,
    pub state: RunState,
    #[serde(flatten)]
    pub counts: Counts,
    pub chunks_total: usize,
    pub chunks_done: usize,
    pub running_jobs: Vec<String>,
    /// Unix seconds.
    pub started_at: u64,
    /// Unix seconds; a heartbeat while `driver_active`.
    pub updated_at: u64,
    pub driver_active: bool,
    pub recent_failures: Vec<Failure>,
    /// Record counts are live (`--detailed-progress`); otherwise they move a chunk at a time,
    /// so progress is shown in chunks.
    #[serde(default)]
    pub detailed: bool,
}

/// The command's stdout result.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub run_id: String,
    pub op: BatchOp,
    pub record_type: String,
    pub state: RunState,
    #[serde(flatten)]
    pub counts: Counts,
    /// Record ids in input order (`null` = failed or pending). Omitted for delete and for runs
    /// over [`INLINE_IDS_MAX`] records.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ids: Option<Vec<Option<String>>>,
    pub failures: Vec<Failure>,
    #[serde(skip_serializing_if = "is_zero")]
    pub failures_omitted: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub running_jobs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// One record's outcome, in input order, for `--output` JSON Lines.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ItemLine {
    pub index: usize,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub item_ref: Option<String>,
    #[serde(flatten)]
    pub outcome: LineOutcome,
}

#[derive(Serialize, Debug)]
#[serde(untagged)]
pub enum LineOutcome {
    Done(ItemOutcome),
    Pending { result: &'static str },
}

/// Every item's outcome (or pending) in input order.
#[must_use]
pub fn item_lines(journal: &Journal) -> Vec<ItemLine> {
    let mut lines = Vec::with_capacity(journal.total());
    for chunk in &journal.chunks {
        for offset in 0..chunk.input.len() {
            // Outcomes exist only for a completed chunk or, with --detailed-progress, the
            // leading records of a running one.
            let outcome = match chunk.outcomes.get(offset) {
                Some(outcome) => LineOutcome::Done(outcome.clone()),
                None => LineOutcome::Pending { result: "pending" },
            };
            lines.push(ItemLine {
                index: chunk.first + offset,
                item_ref: chunk.input.item_ref(offset),
                outcome,
            });
        }
    }
    lines
}

/// Derives the run state from the journal. `driving` says whether a process is still working on
/// it (only the final summary and status written on exit pass `false`).
#[must_use]
pub fn run_state(journal: &Journal, driving: bool) -> RunState {
    let in_flight = journal.in_flight();
    if in_flight == 0 && !journal.has_unsubmitted() {
        RunState::Completed
    } else if in_flight == 0 && journal.halted {
        RunState::Stopped
    } else if driving {
        RunState::Running
    } else {
        RunState::Pending
    }
}

struct Tally {
    counts: Counts,
    failures: Vec<Failure>,
    ids: Vec<Option<String>>,
    running_jobs: Vec<String>,
    chunks_done: usize,
}

fn tally(journal: &Journal) -> Tally {
    let mut counts = Counts {
        total: journal.total(),
        ..Counts::default()
    };
    let mut failures = vec![];
    let mut ids = Vec::with_capacity(counts.total);
    let mut running_jobs = vec![];
    let mut chunks_done = 0;
    for chunk in &journal.chunks {
        match chunk.state {
            ChunkState::Completed => chunks_done += 1,
            ChunkState::Submitted => running_jobs.extend(chunk.job_id.clone()),
            ChunkState::Pending => {}
        }
        for offset in 0..chunk.input.len() {
            match chunk.outcomes.get(offset) {
                Some(ItemOutcome::Ok { id }) => {
                    counts.succeeded += 1;
                    ids.push(id.clone());
                }
                Some(ItemOutcome::Failed {
                    status,
                    code,
                    detail,
                }) => {
                    counts.failed += 1;
                    ids.push(None);
                    failures.push(Failure {
                        index: chunk.first + offset,
                        item_ref: chunk.input.item_ref(offset),
                        status: *status,
                        code: code.clone(),
                        detail: detail.clone(),
                    });
                }
                None => {
                    counts.pending += 1;
                    ids.push(None);
                }
            }
        }
    }
    Tally {
        counts,
        failures,
        ids,
        running_jobs,
        chunks_done,
    }
}

#[must_use]
pub fn status(journal: &Journal, driving: bool) -> RunStatus {
    let tally = tally(journal);
    let recent_start = tally.failures.len().saturating_sub(RECENT_FAILURES_MAX);
    RunStatus {
        run_id: journal.run_id.clone(),
        op: journal.op,
        record_type: journal.record_type.clone(),
        alias: journal.alias.clone(),
        state: run_state(journal, driving),
        counts: tally.counts,
        chunks_total: journal.chunks.len(),
        chunks_done: tally.chunks_done,
        running_jobs: tally.running_jobs,
        started_at: journal.created_at,
        updated_at: unix_now(),
        driver_active: driving,
        recent_failures: tally.failures[recent_start..].to_vec(),
        detailed: journal.detailed_progress,
    }
}

#[must_use]
pub fn watch_command(run_id: &str) -> String {
    format!("netsuite-cli batch watch {run_id}")
}

#[must_use]
pub fn summary(journal: &Journal, has_output_file: bool) -> Summary {
    let tally = tally(journal);
    let state = run_state(journal, false);
    let inline_ids = journal.op != BatchOp::Delete && tally.counts.total <= INLINE_IDS_MAX;
    let note = (journal.op != BatchOp::Delete && !inline_ids && !has_output_file).then(|| {
        format!(
            "ids omitted for runs over {INLINE_IDS_MAX} records; rerun `netsuite-cli batch wait {} --output <file>` for per-record results",
            journal.run_id
        )
    });
    let next = match state {
        RunState::Pending => Some(format!("netsuite-cli batch wait {}", journal.run_id)),
        RunState::Running | RunState::Completed | RunState::Stopped => None,
    };
    let failures_omitted = tally.failures.len().saturating_sub(INLINE_FAILURES_MAX);
    let mut failures = tally.failures;
    failures.truncate(INLINE_FAILURES_MAX);
    Summary {
        run_id: journal.run_id.clone(),
        op: journal.op,
        record_type: journal.record_type.clone(),
        state,
        counts: tally.counts,
        ids: inline_ids.then_some(tally.ids),
        failures,
        failures_omitted,
        running_jobs: tally.running_jobs,
        watch: next.as_ref().map(|_| watch_command(&journal.run_id)),
        next,
        note,
    }
}
