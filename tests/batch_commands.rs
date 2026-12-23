//! Batch engine against a mock NetSuite whose responses mirror shapes captured live on
//! 2026-12-11 (see the module docs of `commands::batch`).

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::client_for;
use netsuite_cli::commands::batch::journal::{
    BatchOp, ChunkInput, ChunkState, Journal, JournalStore, RunSpec,
};
use netsuite_cli::commands::batch::{self, DriveOptions};
use netsuite_cli::error::{CliError, IncompleteKind};
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, header, headers, method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const RECORD_PATH: &str = "/services/rest/record/v1/customer";

fn spec(op: BatchOp, fail_fast: bool, concurrency: usize) -> RunSpec {
    RunSpec {
        alias: "dev".into(),
        account_id: "TSTDRV1".into(),
        op,
        record_type: "customer".into(),
        parallel: false,
        fail_fast,
        concurrency,
        detailed_progress: false,
        replace: None,
    }
}

fn options(concurrency: usize, deadline: Option<Instant>) -> DriveOptions<'static> {
    DriveOptions {
        concurrency,
        deadline,
        poll_initial: Duration::from_millis(5),
        poll_max: Duration::from_millis(20),
        on_progress: None,
    }
}

fn records(count: usize) -> ChunkInput {
    ChunkInput::Records(
        (0..count)
            .map(|index| json!({"externalId": format!("E{index}"), "companyName": format!("Co {index}")}))
            .collect(),
    )
}

fn accepted(server: &MockServer, job_id: &str) -> ResponseTemplate {
    ResponseTemplate::new(202).insert_header(
        "Location",
        format!("{}/services/rest/async/v1/job/{job_id}", server.uri()).as_str(),
    )
}

/// Answers successive submits with job ids `first`, `first + 1`, ….
struct SequentialJobs {
    base: String,
    next: AtomicUsize,
}

impl Respond for SequentialJobs {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let job_id = self.next.fetch_add(1, Ordering::SeqCst);
        ResponseTemplate::new(202).insert_header(
            "Location",
            format!("{}/services/rest/async/v1/job/{job_id}", self.base).as_str(),
        )
    }
}

/// Mounts a completed job whose tasks `task_ids` answer with `results` (status, body, location).
async fn mount_completed_job(
    server: &MockServer,
    job_id: &str,
    results: &[(u16, Value, Option<String>)],
) {
    let job_path = format!("/services/rest/async/v1/job/{job_id}");
    Mock::given(method("GET"))
        .and(path(job_path.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "completed": true, "id": job_id, "progress": "succeeded"
        })))
        .mount(server)
        .await;
    let task_base: usize = job_id.parse::<usize>().unwrap_or(0) * 1000;
    let items: Vec<Value> = (0..results.len())
        .map(|offset| {
            let task_id = task_base + offset;
            json!({"links": [
                {"rel": "request", "href": format!("{}{job_path}/task/{task_id}/request", server.uri())},
                {"rel": "self", "href": format!("{}{job_path}/task/{task_id}", server.uri())}
            ]})
        })
        .collect();
    Mock::given(method("GET"))
        .and(path(format!("{job_path}/task/")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"count": items.len(), "items": items})),
        )
        .mount(server)
        .await;
    for (offset, (status, body, location)) in results.iter().enumerate() {
        let task_id = task_base + offset;
        let mut response = ResponseTemplate::new(*status);
        if !body.is_null() {
            response = response.set_body_json(body.clone());
        }
        if let Some(location) = location {
            response = response.insert_header("Location", location.as_str());
        }
        Mock::given(method("GET"))
            .and(path(format!("{job_path}/task/{task_id}/result")))
            .respond_with(response)
            .mount(server)
            .await;
    }
}

fn created(server: &MockServer, id: u32) -> (u16, Value, Option<String>) {
    (
        204,
        Value::Null,
        Some(format!("{}{RECORD_PATH}/{id}", server.uri())),
    )
}

fn invalid_value() -> (u16, Value, Option<String>) {
    (
        400,
        json!({"title": "Bad Request", "status": 400, "o:errorDetails": [{
            "detail": "Unable to parse value 'x' (String) from the Number field (custrecord_amount).",
            "o:errorCode": "INVALID_VALUE"
        }]}),
        None,
    )
}

fn store() -> (tempfile::TempDir, JournalStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = JournalStore::new(dir.path().to_path_buf());
    (dir, store)
}

fn incomplete(error: CliError) -> (IncompleteKind, Value) {
    match error {
        CliError::Incomplete { kind, summary, .. } => (kind, summary),
        other => panic!("expected Incomplete, got {other:?}"),
    }
}

#[tokio::test]
async fn create_reports_ids_in_input_order_and_per_record_failures() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(RECORD_PATH))
        .and(header("prefer", "respond-async"))
        .and(header(
            "content-type",
            "application/vnd.oracle.resource+json; type=collection",
        ))
        .and(body_partial_json(
            json!({"items": [{"externalId": "E0"}, {"externalId": "E1"}, {"externalId": "E2"}]}),
        ))
        .respond_with(accepted(&server, "77"))
        .expect(1)
        .mount(&server)
        .await;
    mount_completed_job(
        &server,
        "77",
        &[created(&server, 11), invalid_value(), created(&server, 13)],
    )
    .await;

    let (_dir, store) = store();
    let mut journal = Journal::new(spec(BatchOp::Create, false, 2), records(3));
    let error = batch::drive_to_summary(
        &client_for(&server),
        &mut journal,
        &store,
        &options(2, None),
        None,
    )
    .await
    .unwrap_err();
    let (kind, summary) = incomplete(error);
    assert_eq!(kind, IncompleteKind::Partial);
    assert_eq!(summary["state"], "completed");
    assert_eq!(summary["succeeded"], 2);
    assert_eq!(summary["failed"], 1);
    assert_eq!(summary["ids"], json!(["11", null, "13"]));
    assert_eq!(
        summary["failures"],
        json!([{
            "index": 1, "ref": "eid:E1", "status": 400, "code": "INVALID_VALUE",
            "detail": "Unable to parse value 'x' (String) from the Number field (custrecord_amount)."
        }])
    );
    // The journal and the watch status file are both on disk.
    let reloaded = store.load(&journal.run_id).unwrap();
    assert!(
        reloaded
            .chunks
            .iter()
            .all(|chunk| chunk.state == ChunkState::Completed)
    );
    let status = store.load_status(&journal.run_id).unwrap();
    assert!(!status.driver_active);
    assert_eq!(status.counts.failed, 1);
}

#[tokio::test]
async fn splits_into_chunks_of_one_hundred_and_all_success_returns_ok() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(RECORD_PATH))
        .respond_with(SequentialJobs {
            base: server.uri(),
            next: AtomicUsize::new(1),
        })
        .expect(2)
        .mount(&server)
        .await;
    let first: Vec<_> = (0..100)
        .map(|index| created(&server, 1000 + index))
        .collect();
    let second: Vec<_> = (0..50)
        .map(|index| created(&server, 2000 + index))
        .collect();
    mount_completed_job(&server, "1", &first).await;
    mount_completed_job(&server, "2", &second).await;

    let (_dir, store) = store();
    let mut journal = Journal::new(spec(BatchOp::Create, false, 2), records(150));
    let summary = batch::drive_to_summary(
        &client_for(&server),
        &mut journal,
        &store,
        &options(2, None),
        None,
    )
    .await
    .unwrap();
    assert_eq!(summary["succeeded"], 150);
    assert_eq!(summary["ids"][0], "1000");
    assert_eq!(summary["ids"][100], "2000");
    assert_eq!(summary["ids"][149], "2049");
    assert_eq!(summary["failures"], json!([]));
}

#[tokio::test]
async fn idempotency_conflict_adopts_the_original_job() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(RECORD_PATH))
        .respond_with(
            ResponseTemplate::new(409)
                .insert_header(
                    "Location",
                    format!("{}/services/rest/async/v1/job/55", server.uri()).as_str(),
                )
                .set_body_json(
                    json!({"title": "Conflict", "status": 409, "o:errorDetails": [{
                        "detail": "A request with the same idempotency key is already submitted.",
                        "o:errorCode": "IDEMPOTENCY_ERROR"
                    }]}),
                ),
        )
        .mount(&server)
        .await;
    mount_completed_job(&server, "55", &[created(&server, 9)]).await;

    let (_dir, store) = store();
    let mut journal = Journal::new(spec(BatchOp::Create, false, 2), records(1));
    let summary = batch::drive_to_summary(
        &client_for(&server),
        &mut journal,
        &store,
        &options(2, None),
        None,
    )
    .await
    .unwrap();
    assert_eq!(summary["ids"], json!(["9"]));
    assert_eq!(journal.chunks[0].job_id.as_deref(), Some("55"));
}

#[tokio::test]
async fn no_wait_leaves_the_run_pending_and_a_later_drive_resumes_it() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(RECORD_PATH))
        .respond_with(accepted(&server, "31"))
        .expect(1)
        .mount(&server)
        .await;

    let (_dir, store) = store();
    let mut journal = Journal::new(spec(BatchOp::Create, false, 2), records(2));
    let error = batch::drive_to_summary(
        &client_for(&server),
        &mut journal,
        &store,
        &options(2, Some(Instant::now())),
        None,
    )
    .await
    .unwrap_err();
    let (kind, summary) = incomplete(error);
    assert_eq!(kind, IncompleteKind::Pending);
    assert_eq!(summary["state"], "pending");
    assert_eq!(summary["pending"], 2);
    assert_eq!(summary["runningJobs"], json!(["31"]));
    assert_eq!(
        summary["next"],
        format!("netsuite-cli batch wait {}", journal.run_id)
    );
    assert_eq!(
        summary["watch"],
        format!("netsuite-cli batch watch {}", journal.run_id)
    );

    // Resume from the saved journal, as `batch wait` does.
    mount_completed_job(&server, "31", &[created(&server, 1), created(&server, 2)]).await;
    let mut resumed = store.load(&journal.run_id).unwrap();
    let summary = batch::drive_to_summary(
        &client_for(&server),
        &mut resumed,
        &store,
        &options(2, None),
        None,
    )
    .await
    .unwrap();
    assert_eq!(summary["ids"], json!(["1", "2"]));
}

fn task_list(server: &MockServer, job_id: &str, task_ids: &[&str]) -> ResponseTemplate {
    let items: Vec<Value> = task_ids
        .iter()
        .map(|task_id| {
            json!({"links": [{"rel": "self", "href": format!(
                "{}/services/rest/async/v1/job/{job_id}/task/{task_id}", server.uri()
            )}]})
        })
        .collect();
    ResponseTemplate::new(200).set_body_json(json!({"count": items.len(), "items": items}))
}

fn not_finished() -> ResponseTemplate {
    ResponseTemplate::new(404).set_body_json(json!({
        "title": "Not Found", "status": 404,
        "o:errorDetails": [{"detail": "Unable to load task result.", "o:errorCode": "OPERATION_NOT_FINISHED"}]
    }))
}

fn created_at(server: &MockServer, id: u32) -> ResponseTemplate {
    ResponseTemplate::new(204).insert_header(
        "Location",
        format!("{}{RECORD_PATH}/{id}", server.uri()).as_str(),
    )
}

#[tokio::test]
async fn detailed_progress_collects_finished_records_while_the_job_runs() {
    let server = MockServer::start().await;
    let job = "/services/rest/async/v1/job/41";
    Mock::given(method("POST"))
        .and(path(RECORD_PATH))
        .respond_with(accepted(&server, "41"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(job))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "completed": false, "id": "41", "progress": "processing"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{job}/task/")))
        .respond_with(task_list(&server, "41", &["900", "901", "902"]))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{job}/task/900/result")))
        .respond_with(created_at(&server, 1))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{job}/task/901/result")))
        .respond_with(not_finished())
        .mount(&server)
        .await;

    let (_dir, store) = store();
    let mut run_spec = spec(BatchOp::Create, false, 2);
    run_spec.detailed_progress = true;
    let mut journal = Journal::new(run_spec, records(3));
    let deadline = Instant::now() + Duration::from_millis(150);
    let error = batch::drive_to_summary(
        &client_for(&server),
        &mut journal,
        &store,
        &options(2, Some(deadline)),
        None,
    )
    .await
    .unwrap_err();
    let (kind, summary) = incomplete(error);
    assert_eq!(kind, IncompleteKind::Pending);
    assert_eq!(summary["succeeded"], 1);
    assert_eq!(summary["pending"], 2);
    assert_eq!(summary["ids"], json!(["1", null, null]));
    let status = store.load_status(&journal.run_id).unwrap();
    assert!(status.detailed);
    assert_eq!(status.counts.succeeded, 1);
    server.verify().await;

    // The job finishes: resuming fetches only the results not collected yet.
    server.reset().await;
    Mock::given(method("GET"))
        .and(path(job))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "completed": true, "id": "41", "progress": "succeeded"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{job}/task/")))
        .respond_with(task_list(&server, "41", &["900", "901", "902"]))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{job}/task/900/result")))
        .respond_with(created_at(&server, 1))
        .expect(0)
        .mount(&server)
        .await;
    for (task_id, record_id) in [("901", 2), ("902", 3)] {
        Mock::given(method("GET"))
            .and(path(format!("{job}/task/{task_id}/result")))
            .respond_with(created_at(&server, record_id))
            .expect(1)
            .mount(&server)
            .await;
    }
    let mut resumed = store.load(&journal.run_id).unwrap();
    let summary = batch::drive_to_summary(
        &client_for(&server),
        &mut resumed,
        &store,
        &options(2, None),
        None,
    )
    .await
    .unwrap();
    assert_eq!(summary["ids"], json!(["1", "2", "3"]));
    server.verify().await;
}

#[tokio::test]
async fn the_status_file_exists_while_the_first_submit_is_in_flight() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(RECORD_PATH))
        .respond_with(accepted(&server, "51").set_delay(Duration::from_millis(400)))
        .mount(&server)
        .await;

    let (_dir, store) = store();
    let mut journal = Journal::new(spec(BatchOp::Create, false, 2), records(2));
    let run_id = journal.run_id.clone();
    let client = client_for(&server);
    let drive_options = options(2, Some(Instant::now()));
    let drive = batch::drive_to_summary(&client, &mut journal, &store, &drive_options, None);
    let check = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        store
            .load_status(&run_id)
            .map(|status| status.counts.pending)
    };
    let (_, early) = tokio::join!(drive, check);
    assert_eq!(early.unwrap(), 2);
}

#[tokio::test]
async fn a_synchronously_rejected_chunk_fails_all_its_records_without_polling() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path(RECORD_PATH))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "title": "Bad Request", "status": 400,
            "o:errorDetails": [{"detail": "Invalid content in the request body.", "o:errorCode": "INVALID_CONTENT"}]
        })))
        .mount(&server)
        .await;

    let (_dir, store) = store();
    let mut journal = Journal::new(spec(BatchOp::Upsert, false, 2), records(2));
    let error = batch::drive_to_summary(
        &client_for(&server),
        &mut journal,
        &store,
        &options(2, None),
        None,
    )
    .await
    .unwrap_err();
    let (kind, summary) = incomplete(error);
    assert_eq!(kind, IncompleteKind::Partial);
    assert_eq!(summary["failed"], 2);
    assert_eq!(summary["failures"][1]["code"], "INVALID_CONTENT");
}

#[tokio::test]
async fn fail_fast_stops_submitting_after_a_failed_chunk() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(RECORD_PATH))
        .respond_with(accepted(&server, "41"))
        .expect(1)
        .mount(&server)
        .await;
    let mut first: Vec<_> = (0..99).map(|index| created(&server, index)).collect();
    first.push(invalid_value());
    mount_completed_job(&server, "41", &first).await;

    let (_dir, store) = store();
    let mut journal = Journal::new(spec(BatchOp::Create, true, 1), records(150));
    let error = batch::drive_to_summary(
        &client_for(&server),
        &mut journal,
        &store,
        &options(1, None),
        None,
    )
    .await
    .unwrap_err();
    let (kind, summary) = incomplete(error);
    assert_eq!(kind, IncompleteKind::Partial);
    assert_eq!(summary["state"], "stopped");
    assert_eq!(summary["failed"], 1);
    assert_eq!(summary["pending"], 50);
}

#[tokio::test]
async fn delete_sends_ids_as_query_and_omits_inline_ids() {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path(RECORD_PATH))
        .and(query_param("ids", "1,eid:X,999"))
        .and(header("prefer", "respond-async"))
        .respond_with(accepted(&server, "61"))
        .expect(1)
        .mount(&server)
        .await;
    mount_completed_job(
        &server,
        "61",
        &[
            (204, Value::Null, None),
            (204, Value::Null, None),
            (
                404,
                json!({"title": "Not Found", "o:errorDetails": [{
                    "detail": "The record instance does not exist.", "o:errorCode": "NONEXISTENT_ID"
                }]}),
                None,
            ),
        ],
    )
    .await;

    let (dir, store) = store();
    let ids = ChunkInput::Ids(vec!["1".into(), "eid:X".into(), "999".into()]);
    let mut journal = Journal::new(spec(BatchOp::Delete, false, 2), ids);
    let output_file = dir.path().join("out.jsonl");
    let error = batch::drive_to_summary(
        &client_for(&server),
        &mut journal,
        &store,
        &options(2, None),
        Some(&output_file),
    )
    .await
    .unwrap_err();
    let (_, summary) = incomplete(error);
    assert!(summary.get("ids").is_none());
    assert_eq!(summary["failures"][0]["ref"], "999");
    let lines: Vec<Value> = std::fs::read_to_string(&output_file)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines[0], json!({"index": 0, "ref": "1", "result": "ok"}));
    assert_eq!(lines[2]["result"], "failed");
    assert_eq!(lines[2]["code"], "NONEXISTENT_ID");
}

#[tokio::test]
async fn parallel_runs_send_the_batch_processing_preference() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(RECORD_PATH))
        .and(headers(
            "prefer",
            vec!["respond-async", "batch-processing=\"parallel\""],
        ))
        .respond_with(accepted(&server, "71"))
        .expect(1)
        .mount(&server)
        .await;
    mount_completed_job(&server, "71", &[created(&server, 5)]).await;

    let (_dir, store) = store();
    let mut run_spec = spec(BatchOp::Create, false, 2);
    run_spec.parallel = true;
    let mut journal = Journal::new(run_spec, records(1));
    batch::drive_to_summary(
        &client_for(&server),
        &mut journal,
        &store,
        &options(2, None),
        None,
    )
    .await
    .unwrap();
}

#[cfg(feature = "cli")]
#[test]
fn dry_run_prints_the_plan_without_an_account() {
    let output = assert_cmd::Command::cargo_bin("netsuite-cli")
        .unwrap()
        .env("NETSUITE_ACCOUNT", "no-such-alias")
        .args(["batch", "create", "customer", "--dry-run", "--data"])
        .arg(
            (0..250)
                .map(|index| format!("{{\"companyName\":\"Co {index}\"}}"))
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        plan,
        json!({
            "dryRun": true, "op": "create", "recordType": "customer", "method": "POST",
            "path": "/services/rest/record/v1/customer", "total": 250, "chunks": 3, "chunkSize": 100
        })
    );
}

#[cfg(feature = "cli")]
#[test]
fn upsert_without_external_ids_is_a_usage_error_before_any_request() {
    let output = assert_cmd::Command::cargo_bin("netsuite-cli")
        .unwrap()
        .args(["batch", "upsert", "customer", "--dry-run", "--data"])
        .arg(r#"[{"externalId":"A"},{"companyName":"no key"}]"#)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["kind"], "usage");
    assert!(error["message"].as_str().unwrap().contains("index 1"));
}

#[cfg(feature = "cli")]
#[test]
fn record_types_that_would_change_the_url_are_refused() {
    let output = assert_cmd::Command::cargo_bin("netsuite-cli")
        .unwrap()
        .args(["batch", "delete", "customer/1", "--ids", "1", "--dry-run"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
}

#[tokio::test]
async fn update_replace_is_sent_on_every_chunk_including_after_a_resume() {
    let server = MockServer::start().await;
    // A PATCH without ?replace= matches nothing, answers 404, and would fail its records.
    Mock::given(method("PATCH"))
        .and(path(RECORD_PATH))
        .and(query_param("replace", "assignee,predecessor"))
        .respond_with(SequentialJobs {
            base: server.uri(),
            next: AtomicUsize::new(81),
        })
        .expect(2)
        .mount(&server)
        .await;
    let created_all = |count: usize| -> Vec<(u16, Value, Option<String>)> {
        (0..count).map(|_| (204, Value::Null, None)).collect()
    };
    mount_completed_job(&server, "81", &created_all(100)).await;
    mount_completed_job(&server, "82", &created_all(50)).await;

    let (_dir, store) = store();
    let mut run_spec = spec(BatchOp::Update, false, 1);
    run_spec.replace = Some("assignee,predecessor".into());
    let mut journal = Journal::new(run_spec, records(150));
    let error = batch::drive_to_summary(
        &client_for(&server),
        &mut journal,
        &store,
        &options(1, Some(Instant::now())),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(incomplete(error).0, IncompleteKind::Pending);

    // `batch wait` drives the journal it loads; the second chunk must still replace.
    let mut resumed = store.load(&journal.run_id).unwrap();
    assert_eq!(resumed.replace.as_deref(), Some("assignee,predecessor"));
    let summary = batch::drive_to_summary(
        &client_for(&server),
        &mut resumed,
        &store,
        &options(1, None),
        None,
    )
    .await
    .unwrap();
    assert_eq!(summary["succeeded"], 150);
}

#[tokio::test]
async fn upsert_replace_is_sent_as_a_collection_query_parameter() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path(RECORD_PATH))
        .and(query_param("replace", "item"))
        .and(body_partial_json(json!({"items": [{"externalId": "E0"}]})))
        .respond_with(accepted(&server, "91"))
        .expect(1)
        .mount(&server)
        .await;
    mount_completed_job(&server, "91", &[created(&server, 7)]).await;

    let (_dir, store) = store();
    let mut run_spec = spec(BatchOp::Upsert, false, 2);
    run_spec.replace = Some("item".into());
    let mut journal = Journal::new(run_spec, records(1));
    let summary = batch::drive_to_summary(
        &client_for(&server),
        &mut journal,
        &store,
        &options(2, None),
        None,
    )
    .await
    .unwrap();
    assert_eq!(summary["ids"], json!(["7"]));
}

#[cfg(feature = "cli")]
#[test]
fn dry_run_shows_the_replace_query() {
    let output = assert_cmd::Command::cargo_bin("netsuite-cli")
        .unwrap()
        .env("NETSUITE_ACCOUNT", "no-such-alias")
        .args([
            "batch",
            "update",
            "projectTask",
            "--replace",
            "assignee",
            "--dry-run",
            "--data",
        ])
        .arg(r#"[{"id":1,"assignee":{"items":[]}}]"#)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(plan["method"], "PATCH");
    assert_eq!(plan["query"], json!({"replace": "assignee"}));
}

#[cfg(feature = "cli")]
#[test]
fn replace_is_only_offered_on_update_and_upsert() {
    for op in ["create", "delete"] {
        let output = assert_cmd::Command::cargo_bin("netsuite-cli")
            .unwrap()
            .args(["batch", op, "customer", "--replace", "item", "--dry-run"])
            .args(if op == "delete" {
                ["--ids", "1"]
            } else {
                ["--data", "{}"]
            })
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{op}: {output:?}");
    }
}
