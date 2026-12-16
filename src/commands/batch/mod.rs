//! `batch`: chunked record-collection writes over NetSuite's async REST jobs.
//!
//! Behaviour verified against a live account (2026-12-11), which the code below relies on:
//! - Job and task `progress` read `succeeded` even when the item failed; only the task's
//!   `/result` tells: a 2xx (204, `Location` = the record) or a 4xx with `o:errorDetails`.
//! - A sequential job keeps going past a failed item, so `--fail-fast` can only stop between
//!   chunks.
//! - The task list comes back in input order (sequential and parallel), and its task ids are
//!   unrelated to the job id, so ids are always read from links.
//! - `X-NetSuite-Idempotency-Key` must be a UUID; a reused key answers 409 `IDEMPOTENCY_ERROR`
//!   with `Location` pointing at the original job.
//! - Batch DELETE is async-only (400 without `Prefer: respond-async`).
//! - While a job runs, each task's `/result` is readable as soon as that task finishes; an
//!   unfinished one answers 404 `OPERATION_NOT_FINISHED`. Sequential tasks finish in input order.
//! - PUT rejects the whole batch synchronously if any item lacks `externalId`.
//! - Query parameters on the collection URL are copied to every item's request (the task's
//!   `/request` shows them under `parameters`), so `?replace=<sublists>` replaces those
//!   sublists on each PATCH and PUT item, including a PUT that creates the record.

pub mod input;
pub mod journal;
pub mod render;
pub mod summary;

use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::client::{NsClient, NsResponse};
use crate::commands::job;
use crate::error::{CliError, IncompleteKind};
use journal::{BatchOp, Chunk, ChunkInput, ChunkState, ItemOutcome, Journal, JournalStore};
use summary::{RunState, RunStatus};

const COLLECTION_CONTENT_TYPE: &str = "application/vnd.oracle.resource+json; type=collection";
pub const DEFAULT_POLL_INITIAL: Duration = Duration::from_secs(1);
pub const DEFAULT_POLL_MAX: Duration = Duration::from_secs(10);

/// How a run is driven; none of it is persisted.
pub struct DriveOptions<'callback> {
    /// Cap on in-flight async jobs and on parallel result fetches.
    pub concurrency: usize,
    /// Stop driving (state `pending`) once this passes. The first wave of submissions always
    /// goes out, so a deadline of "now" is `--no-wait`.
    pub deadline: Option<Instant>,
    pub poll_initial: Duration,
    pub poll_max: Duration,
    /// Called with a fresh snapshot each cycle (the TTY progress line).
    pub on_progress: Option<&'callback (dyn Fn(&RunStatus) + Sync)>,
}

/// Refuses record types that would change the request path (`/`, `?`, …) before they reach a URL.
///
/// # Errors
///
/// Returns [`CliError::Usage`] for anything but ASCII letters, digits, and `_`.
pub fn validate_record_type(record_type: &str) -> Result<(), CliError> {
    let valid = !record_type.is_empty()
        && record_type
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_');
    if valid {
        Ok(())
    } else {
        Err(CliError::Usage(format!(
            "'{record_type}' is not a record type (letters, digits, and _ only)"
        )))
    }
}

/// Parses `--timeout`: bare seconds or a number with an `s`, `m`, or `h` suffix (`90`, `90s`,
/// `5m`, `1h`).
///
/// # Errors
///
/// Returns [`CliError::Usage`] for anything else.
pub fn parse_duration(text: &str) -> Result<Duration, CliError> {
    let trimmed = text.trim();
    let (number, multiplier) = match trimmed.char_indices().last() {
        Some((index, 's')) => (&trimmed[..index], 1),
        Some((index, 'm')) => (&trimmed[..index], 60),
        Some((index, 'h')) => (&trimmed[..index], 3600),
        _ => (trimmed, 1),
    };
    number
        .parse::<u64>()
        .ok()
        .and_then(|count| count.checked_mul(multiplier))
        .map(Duration::from_secs)
        .ok_or_else(|| {
            CliError::Usage(format!(
                "--timeout must be seconds or a number with s/m/h (e.g. 90s, 5m), got '{text}'"
            ))
        })
}

/// What `--dry-run` reports: the requests a run would send, without sending them.
#[must_use]
pub fn plan(op: BatchOp, record_type: &str, input: &ChunkInput, replace: Option<&str>) -> Value {
    let total = input.len();
    let mut plan = json!({
        "dryRun": true,
        "op": op.as_str(),
        "recordType": record_type,
        "method": op.method().as_str(),
        "path": format!("/services/rest/record/v1/{record_type}"),
        "total": total,
        "chunks": total.div_ceil(journal::CHUNK_SIZE),
        "chunkSize": journal::CHUNK_SIZE,
    });
    if let Some(sublists) = replace {
        plan["query"] = json!({ "replace": sublists });
    }
    plan
}

/// Drives `journal` until it completes, is stopped by `--fail-fast`, or passes the deadline,
/// saving the journal after every state change and the status file every cycle. Returns the
/// final summary, or [`CliError::Incomplete`] carrying it when items failed or remain pending.
///
/// # Errors
///
/// Returns auth, network, and server (5xx/429 after retries) errors as-is: the journal is saved,
/// so `batch wait` can resume. Returns [`CliError::Incomplete`] as described above.
pub async fn drive_to_summary(
    client: &NsClient,
    journal: &mut Journal,
    store: &JournalStore,
    options: &DriveOptions<'_>,
    output_file: Option<&std::path::Path>,
) -> Result<Value, CliError> {
    let drive_result = drive(client, journal, store, options).await;
    // Whatever happened, tell `batch watch` nobody is driving the run any more.
    let final_status = summary::status(journal, false);
    store.save_status(&final_status)?;
    if let Some(callback) = options.on_progress {
        callback(&final_status);
    }
    drive_result?;
    finish(journal, output_file)
}

/// Builds the summary for a journal as it stands (also used by `batch wait` on a finished run).
///
/// # Errors
///
/// Returns [`CliError::Usage`] if `output_file` cannot be written, and [`CliError::Incomplete`]
/// carrying the summary when items failed or remain pending.
pub fn finish(journal: &Journal, output_file: Option<&std::path::Path>) -> Result<Value, CliError> {
    if let Some(path) = output_file {
        write_item_lines(journal, path)?;
    }
    let run_summary = summary::summary(journal, output_file.is_some());
    let message = match run_summary.state {
        RunState::Pending => Some((
            IncompleteKind::Pending,
            format!(
                "{} of {} records still pending; resume with `netsuite-cli batch wait {}`",
                run_summary.counts.pending, run_summary.counts.total, run_summary.run_id
            ),
        )),
        RunState::Stopped => Some((
            IncompleteKind::Partial,
            format!(
                "stopped by --fail-fast: {} failed, {} not submitted",
                run_summary.counts.failed, run_summary.counts.pending
            ),
        )),
        RunState::Completed | RunState::Running if run_summary.counts.failed > 0 => Some((
            IncompleteKind::Partial,
            format!(
                "{} of {} records failed; see failures on stdout",
                run_summary.counts.failed, run_summary.counts.total
            ),
        )),
        RunState::Completed | RunState::Running => None,
    };
    let summary_value = serde_json::to_value(&run_summary).map_err(|serialize_error| {
        CliError::Usage(format!("cannot serialize batch summary: {serialize_error}"))
    })?;
    match message {
        Some((kind, message)) => Err(CliError::Incomplete {
            kind,
            message,
            summary: summary_value,
        }),
        None => Ok(summary_value),
    }
}

fn write_item_lines(journal: &Journal, path: &std::path::Path) -> Result<(), CliError> {
    let mut text = String::new();
    for line in summary::item_lines(journal) {
        let serialized = serde_json::to_string(&line).map_err(|serialize_error| {
            CliError::Usage(format!("cannot serialize batch result: {serialize_error}"))
        })?;
        text.push_str(&serialized);
        text.push('\n');
    }
    std::fs::write(path, text)
        .map_err(|io_error| CliError::Usage(format!("cannot write {}: {io_error}", path.display())))
}

async fn drive(
    client: &NsClient,
    journal: &mut Journal,
    store: &JournalStore,
    options: &DriveOptions<'_>,
) -> Result<(), CliError> {
    let concurrency = options.concurrency.max(1);
    let mut interval = options.poll_initial;
    let mut first_wave = true;
    let deadline_passed = || {
        options
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    };
    // A status file before the first (possibly slow) submit, so `batch watch` has something to read.
    report(journal, store, options)?;
    loop {
        let past_deadline = deadline_passed();
        if first_wave || !past_deadline {
            while journal.in_flight() < concurrency && !journal.halted {
                // Submits and collects take time too; re-check so --timeout bounds the run.
                if !first_wave && deadline_passed() {
                    break;
                }
                let Some(index) = journal
                    .chunks
                    .iter()
                    .position(|chunk| chunk.state == ChunkState::Pending)
                else {
                    break;
                };
                submit_chunk(client, journal, index).await?;
                halt_on_failure(journal, index);
                store.save(journal)?;
                report(journal, store, options)?;
            }
        }
        first_wave = false;
        report(journal, store, options)?;

        if journal.in_flight() == 0 && (journal.halted || !journal.has_unsubmitted()) {
            return Ok(());
        }
        if past_deadline {
            return Ok(());
        }
        let nap = options.deadline.map_or(interval, |deadline| {
            interval.min(deadline.saturating_duration_since(Instant::now()))
        });
        tokio::time::sleep(nap).await;
        interval = (interval * 3 / 2).min(options.poll_max);

        let submitted: Vec<usize> = journal
            .chunks
            .iter()
            .enumerate()
            .filter(|(_, chunk)| chunk.state == ChunkState::Submitted)
            .map(|(index, _)| index)
            .collect();
        // Always poll at least one job (the nap may end exactly at the deadline), then stop
        // between chunks once the deadline passes; the next loop pass returns pending.
        for (polled, index) in submitted.into_iter().enumerate() {
            if polled > 0 && deadline_passed() {
                break;
            }
            let Some(job_id) = journal.chunks[index].job_id.clone() else {
                continue;
            };
            match job::status(client, &job_id).await {
                Ok(job_status) if job_status["completed"] != Value::Bool(true) => {
                    if journal.detailed_progress {
                        advance_chunk(client, journal, index, store, options, &deadline_passed)
                            .await?;
                    }
                    continue;
                }
                Ok(_) => {
                    collect_chunk(client, &job_id, &mut journal.chunks[index], concurrency).await?;
                }
                // NetSuite no longer knows the job (purged, or a bad id): retrying never helps,
                // so fail the chunk's items rather than blocking the whole run forever.
                Err(CliError::Api { status: 404, .. }) => {
                    // Outcomes already collected by --detailed-progress are real; keep them.
                    let chunk = &mut journal.chunks[index];
                    chunk.outcomes.resize(
                        chunk.input.len(),
                        ItemOutcome::Failed {
                            status: 404,
                            code: Some("CLI_JOB_GONE".into()),
                            detail: format!(
                                "job {job_id} no longer exists in NetSuite; outcome unknown, check the records"
                            ),
                        },
                    );
                    chunk.state = ChunkState::Completed;
                }
                Err(error) => return Err(error),
            }
            halt_on_failure(journal, index);
            store.save(journal)?;
            report(journal, store, options)?;
            interval = options.poll_initial;
        }
    }
}

fn report(
    journal: &Journal,
    store: &JournalStore,
    options: &DriveOptions<'_>,
) -> Result<(), CliError> {
    let status = summary::status(journal, true);
    store.save_status(&status)?;
    if let Some(callback) = options.on_progress {
        callback(&status);
    }
    Ok(())
}

fn halt_on_failure(journal: &mut Journal, index: usize) {
    // Outcomes exist only for a completed chunk or, with --detailed-progress, a running one.
    let failed = journal.chunks[index]
        .outcomes
        .iter()
        .any(|outcome| matches!(outcome, ItemOutcome::Failed { .. }));
    if journal.fail_fast && failed {
        journal.halted = true;
    }
}

/// A status that says the request never got a real answer, as opposed to NetSuite judging the
/// request itself: these abort the run (resumable) instead of failing the chunk's items. A 403
/// is a permission rejection, which resubmitting never fixes, so it fails the items instead.
fn is_transport_failure(status: u16) -> bool {
    status == 401 || status == 429 || status >= 500
}

async fn submit_chunk(
    client: &NsClient,
    journal: &mut Journal,
    index: usize,
) -> Result<(), CliError> {
    let op = journal.op;
    let parallel = journal.parallel;
    let path = format!("/services/rest/record/v1/{}", journal.record_type);
    let idempotency_key = journal.chunks[index].idempotency_key.clone();
    let replace = journal.replace.clone();
    let chunk = &mut journal.chunks[index];
    let mut headers: Vec<(&str, &str)> = vec![
        ("Prefer", "respond-async"),
        ("X-NetSuite-Idempotency-Key", idempotency_key.as_str()),
    ];
    if parallel {
        headers.push(("Prefer", "batch-processing=\"parallel\""));
    }
    let (query, body) = match &chunk.input {
        ChunkInput::Records(records) => {
            headers.push(("Content-Type", COLLECTION_CONTENT_TYPE));
            let query = replace
                .into_iter()
                .map(|sublists| ("replace", sublists))
                .collect();
            (query, Some(json!({ "items": records })))
        }
        ChunkInput::Ids(ids) => (vec![("ids", ids.join(","))], None),
    };
    let response = client
        .send(op.method(), &path, &query, &headers, body.as_ref())
        .await?;
    if response.is_success() || is_idempotency_conflict(&response) {
        let Some(location) = response.location.as_deref() else {
            return Err(CliError::Api {
                status: response.status,
                message:
                    "batch submit succeeded but no Location header was returned; job id unknown"
                        .into(),
                details: vec![],
            });
        };
        chunk.job_id = Some(last_path_segment(location));
        chunk.state = ChunkState::Submitted;
        return Ok(());
    }
    if is_transport_failure(response.status) {
        return Err(response.into_api_error());
    }
    // NetSuite rejected the request as a whole (e.g. 422 missing items, 400 INVALID_CONTENT):
    // every item in the chunk fails with that error.
    let outcome = failed_outcome(response);
    chunk.outcomes = vec![outcome; chunk.input.len()];
    chunk.state = ChunkState::Completed;
    Ok(())
}

fn is_idempotency_conflict(response: &NsResponse) -> bool {
    (response.status == 409 || response.status == 400)
        && response.body.as_ref().is_some_and(|body| {
            body["o:errorDetails"].as_array().is_some_and(|details| {
                details
                    .iter()
                    .any(|detail| detail["o:errorCode"] == "IDEMPOTENCY_ERROR")
            })
        })
}

fn failed_outcome(response: NsResponse) -> ItemOutcome {
    let status = response.status;
    match response.into_api_error() {
        CliError::Api {
            message, details, ..
        } => {
            let first = details.first();
            ItemOutcome::Failed {
                status,
                code: first
                    .and_then(|detail| detail["o:errorCode"].as_str())
                    .map(str::to_string),
                detail: first
                    .and_then(|detail| detail["detail"].as_str())
                    .map_or(message, |detail| detail.trim().to_string()),
            }
        }
        other => ItemOutcome::Failed {
            status,
            code: None,
            detail: other.to_string(),
        },
    }
}

fn last_path_segment(url: &str) -> String {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    without_query
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string()
}

/// Collects the results of a running job's tasks that have finished since the last poll, in
/// input order, a window of `--concurrency` requests at a time (the same cap as the final
/// collection), saving and reporting after each window. Tasks finish about as fast as their
/// results can be fetched, so it stops at the first unfinished task, once the deadline passes,
/// or after one `poll_max`, so other running jobs still get polled.
async fn advance_chunk(
    client: &NsClient,
    journal: &mut Journal,
    index: usize,
    store: &JournalStore,
    options: &DriveOptions<'_>,
    deadline_passed: &impl Fn() -> bool,
) -> Result<(), CliError> {
    let started = Instant::now();
    let concurrency = options.concurrency.max(1);
    let Some(job_id) = journal.chunks[index].job_id.clone() else {
        return Ok(());
    };
    // A running job may not have created every task yet: list again until the list is complete.
    let chunk = &journal.chunks[index];
    if chunk.task_ids.len() != chunk.input.len() {
        journal.chunks[index].task_ids = list_task_ids(client, &job_id).await?;
    }
    loop {
        let chunk = &journal.chunks[index];
        let window: Vec<&String> = chunk
            .task_ids
            .iter()
            .skip(chunk.outcomes.len())
            .take(concurrency)
            .collect();
        if window.is_empty() {
            return Ok(());
        }
        let responses: Vec<Result<NsResponse, CliError>> = futures_util::stream::iter(window)
            .map(|task_id| get_task_result(client, &job_id, task_id))
            .buffered(concurrency)
            .collect()
            .await;
        let mut outcomes = vec![];
        let mut reached_unfinished = false;
        for response in responses {
            let response = response?;
            // A later task may already be done in a parallel job; it is fetched again next time.
            // Anything that isn't clearly the record's final outcome is retried later too.
            if !is_final_while_running(&response) {
                reached_unfinished = true;
                break;
            }
            outcomes.push(outcome_from(response)?);
        }
        if !outcomes.is_empty() {
            journal.chunks[index].outcomes.extend(outcomes);
            halt_on_failure(journal, index);
            store.save(journal)?;
            report(journal, store, options)?;
        }
        if reached_unfinished || deadline_passed() || started.elapsed() >= options.poll_max {
            return Ok(());
        }
    }
}

async fn collect_chunk(
    client: &NsClient,
    job_id: &str,
    chunk: &mut Chunk,
    concurrency: usize,
) -> Result<(), CliError> {
    // A list saved while the job ran may be short; the finished job's list is authoritative.
    if chunk.task_ids.len() != chunk.input.len() {
        chunk.task_ids = list_task_ids(client, job_id).await?;
    }
    // Outcomes already collected by --detailed-progress are kept; only the rest are fetched.
    let remaining = chunk
        .task_ids
        .get(chunk.outcomes.len()..)
        .unwrap_or_default();
    let fetched: Vec<Result<ItemOutcome, CliError>> = futures_util::stream::iter(remaining)
        .map(|task_id| fetch_outcome(client, job_id, task_id))
        .buffered(concurrency)
        .collect()
        .await;
    // Fail before touching the chunk, so an error leaves its collected outcomes in place.
    let fetched = fetched.into_iter().collect::<Result<Vec<_>, _>>()?;
    let mut outcomes = std::mem::take(&mut chunk.outcomes);
    outcomes.extend(fetched);
    let expected = chunk.input.len();
    if outcomes.len() != expected {
        let detail = format!(
            "job {job_id} returned {} task(s) for {expected} record(s); outcome unknown",
            outcomes.len()
        );
        outcomes.truncate(expected);
        outcomes.resize(
            expected,
            ItemOutcome::Failed {
                status: 0,
                code: Some("CLI_TASK_MISSING".into()),
                detail,
            },
        );
    }
    chunk.outcomes = outcomes;
    chunk.state = ChunkState::Completed;
    Ok(())
}

/// Task ids in list order (= input order), following `next` links if the list is paged.
async fn list_task_ids(client: &NsClient, job_id: &str) -> Result<Vec<String>, CliError> {
    let mut page = job::tasks(client, job_id).await?;
    let mut task_ids = job::extract_task_ids(&page);
    while let Some(next) = next_link(&page) {
        page = client
            .request(reqwest::Method::GET, &next, &[], &[], None)
            .await?
            .body
            .unwrap_or(Value::Null);
        task_ids.extend(job::extract_task_ids(&page));
    }
    Ok(task_ids)
}

fn next_link(page: &Value) -> Option<String> {
    page["links"]
        .as_array()?
        .iter()
        .find(|link| link["rel"] == "next")?["href"]
        .as_str()
        .map(str::to_string)
}

async fn fetch_outcome(
    client: &NsClient,
    job_id: &str,
    task_id: &str,
) -> Result<ItemOutcome, CliError> {
    outcome_from(get_task_result(client, job_id, task_id).await?)
}

async fn get_task_result(
    client: &NsClient,
    job_id: &str,
    task_id: &str,
) -> Result<NsResponse, CliError> {
    client
        .send(
            reqwest::Method::GET,
            &format!("/services/rest/async/v1/job/{job_id}/task/{task_id}/result"),
            &[],
            &[],
            None,
        )
        .await
}

/// While a job runs, a task result is saved for good only if it is a 2xx or a 4xx carrying
/// NetSuite's own error details for the record. A not-finished 404, a bare 404 from a gateway,
/// a non-JSON body, or a 5xx/401/429 is not an outcome yet; the final collection settles it.
fn is_final_while_running(response: &NsResponse) -> bool {
    if response.is_success() {
        return true;
    }
    let has_error_details = response.body.as_ref().is_some_and(|body| {
        body["o:errorDetails"]
            .as_array()
            .is_some_and(|details| !details.is_empty())
    });
    (400..500).contains(&response.status)
        && ![401, 429].contains(&response.status)
        && has_error_details
        && !is_not_finished(response)
}

/// A task that hasn't run yet: 404 with `OPERATION_NOT_FINISHED`, not a record outcome.
fn is_not_finished(response: &NsResponse) -> bool {
    response.status == 404
        && response.body.as_ref().is_some_and(|body| {
            body["o:errorDetails"].as_array().is_some_and(|details| {
                details
                    .iter()
                    .any(|detail| detail["o:errorCode"] == "OPERATION_NOT_FINISHED")
            })
        })
}

fn outcome_from(response: NsResponse) -> Result<ItemOutcome, CliError> {
    if response.is_success() {
        return Ok(ItemOutcome::Ok {
            id: response.location.as_deref().map(last_path_segment),
        });
    }
    // A task result's status is the record's own stored outcome: re-fetching returns the same
    // 500 or 403 forever, so those fail the item. Only auth, throttling, and a 5xx without a
    // NetSuite error body (a gateway, not the record) mean the fetch itself never got an answer.
    let fetch_failed = response.status == 401
        || response.status == 429
        || (response.status >= 500 && response.body.is_none());
    if fetch_failed {
        return Err(response.into_api_error());
    }
    Ok(failed_outcome(response))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_timeout_units() {
        assert_eq!(parse_duration("90").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("5m").unwrap(), Duration::from_secs(300));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
        assert!(parse_duration("soon").is_err());
        assert!(parse_duration("").is_err());
        assert!(parse_duration("18446744073709551615h").is_err());
    }

    #[test]
    fn last_segment_ignores_trailing_slash_and_query() {
        assert_eq!(
            last_path_segment("https://x/services/rest/record/v1/customer/402"),
            "402"
        );
        assert_eq!(last_path_segment("/async/v1/job/5101/?a=b"), "5101");
    }

    #[test]
    fn plan_shows_the_replace_query_only_when_set() {
        let input = ChunkInput::Records(vec![json!({"id": 1})]);
        let with_replace = plan(BatchOp::Update, "projectTask", &input, Some("assignee"));
        assert_eq!(with_replace["query"], json!({"replace": "assignee"}));
        assert_eq!(with_replace["method"], "PATCH");
        let without = plan(BatchOp::Update, "projectTask", &input, None);
        assert!(without.get("query").is_none());
    }

    #[test]
    fn record_type_must_not_alter_the_path() {
        assert!(validate_record_type("customrecord_ndk_test").is_ok());
        assert!(validate_record_type("customer/1").is_err());
        assert!(validate_record_type("customer?x=1").is_err());
        assert!(validate_record_type("").is_err());
    }

    #[test]
    fn only_clear_record_outcomes_are_final_while_the_job_runs() {
        let response = |status: u16, body: Option<Value>| NsResponse {
            status,
            body,
            location: None,
            text: None,
        };
        let details = |code: &str| Some(json!({"o:errorDetails": [{"o:errorCode": code}]}));
        assert!(is_final_while_running(&response(204, None)));
        assert!(is_final_while_running(&response(
            400,
            details("INVALID_VALUE")
        )));
        assert!(!is_final_while_running(&response(
            404,
            details("OPERATION_NOT_FINISHED")
        )));
        assert!(!is_final_while_running(&response(404, None)));
        assert!(!is_final_while_running(&response(
            500,
            details("UNEXPECTED_ERROR")
        )));
        assert!(!is_final_while_running(&response(
            429,
            details("RATE_LIMIT")
        )));
    }

    #[test]
    fn failed_outcome_takes_code_and_detail_from_first_error_detail() {
        let response = NsResponse {
            status: 404,
            body: Some(json!({
                "title": "Not Found",
                "o:errorDetails": [{"detail": " gone ", "o:errorCode": "NONEXISTENT_ID"}]
            })),
            location: None,
            text: None,
        };
        assert_eq!(
            failed_outcome(response),
            ItemOutcome::Failed {
                status: 404,
                code: Some("NONEXISTENT_ID".into()),
                detail: "gone".into()
            }
        );
    }
}
