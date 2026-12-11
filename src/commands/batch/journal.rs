use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::summary::RunStatus;
use crate::error::CliError;

pub const JOURNAL_VERSION: u32 = 1;
/// NetSuite's documented per-request batch limit.
pub const CHUNK_SIZE: usize = 100;
/// Journals of runs untouched for this long are pruned when a new run starts.
const PRUNE_AFTER: Duration = Duration::from_hours(30 * 24);

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum BatchOp {
    Create,
    Update,
    Upsert,
    Delete,
}

impl BatchOp {
    #[must_use]
    pub fn method(self) -> reqwest::Method {
        match self {
            BatchOp::Create => reqwest::Method::POST,
            BatchOp::Update => reqwest::Method::PATCH,
            BatchOp::Upsert => reqwest::Method::PUT,
            BatchOp::Delete => reqwest::Method::DELETE,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            BatchOp::Create => "create",
            BatchOp::Update => "update",
            BatchOp::Upsert => "upsert",
            BatchOp::Delete => "delete",
        }
    }
}

/// One chunk's slice of the input: record bodies for create/update/upsert, ids for delete.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", content = "values", rename_all = "lowercase")]
pub enum ChunkInput {
    Records(Vec<Value>),
    Ids(Vec<String>),
}

impl ChunkInput {
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            ChunkInput::Records(records) => records.len(),
            ChunkInput::Ids(ids) => ids.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// A short handle for item `offset` to echo in failures: the record's `id` or `externalId`
    /// (as `eid:<value>`), or the delete id itself. Never the whole record body.
    #[must_use]
    pub fn item_ref(&self, offset: usize) -> Option<String> {
        match self {
            ChunkInput::Ids(ids) => ids.get(offset).cloned(),
            ChunkInput::Records(records) => {
                let record = records.get(offset)?;
                if let Some(id) = record.get("id") {
                    return Some(scalar_text(id));
                }
                record
                    .get("externalId")
                    .map(|external_id| format!("eid:{}", scalar_text(external_id)))
            }
        }
    }
}

fn scalar_text(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_string)
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ChunkState {
    /// Not yet accepted by NetSuite (or the accept was never recorded).
    Pending,
    /// Accepted as an async job; results not yet collected.
    Submitted,
    /// Every item has an outcome.
    Completed,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "result", rename_all = "lowercase")]
pub enum ItemOutcome {
    Ok {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    Failed {
        status: u16,
        #[serde(skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        detail: String,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Chunk {
    /// Input index of this chunk's first item.
    pub first: usize,
    pub input: ChunkInput,
    /// Sent with every submit of this chunk, so a resubmit after a crash is deduplicated by
    /// NetSuite (409 `IDEMPOTENCY_ERROR` pointing at the original job) instead of doubling writes.
    pub idempotency_key: String,
    pub state: ChunkState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// Outcomes in input order. Complete once the chunk is `Completed`; with
    /// `--detailed-progress` a `Submitted` chunk holds the leading outcomes collected so far.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outcomes: Vec<ItemOutcome>,
    /// The job's task ids in input order, kept once listed so detailed progress and the final
    /// collection don't list them again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_ids: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent saved run settings"
)]
pub struct Journal {
    pub version: u32,
    pub run_id: String,
    pub alias: String,
    pub account_id: String,
    pub op: BatchOp,
    pub record_type: String,
    pub parallel: bool,
    pub fail_fast: bool,
    pub concurrency: usize,
    /// Unix seconds.
    pub created_at: u64,
    /// Set by `--fail-fast` once an item fails: no further chunks are submitted.
    #[serde(default)]
    pub halted: bool,
    /// Collect each record's result as soon as its task finishes, instead of once per chunk.
    #[serde(default)]
    pub detailed_progress: bool,
    pub chunks: Vec<Chunk>,
}

/// Settings fixed when a run is created.
pub struct RunSpec {
    pub alias: String,
    pub account_id: String,
    pub op: BatchOp,
    pub record_type: String,
    pub parallel: bool,
    pub fail_fast: bool,
    pub concurrency: usize,
    pub detailed_progress: bool,
}

impl Journal {
    /// Splits `input` into chunks of at most [`CHUNK_SIZE`], each with its own idempotency key.
    #[must_use]
    pub fn new(spec: RunSpec, input: ChunkInput) -> Journal {
        let chunks = match input {
            ChunkInput::Records(records) => records
                .chunks(CHUNK_SIZE)
                .map(|slice| ChunkInput::Records(slice.to_vec()))
                .collect::<Vec<_>>(),
            ChunkInput::Ids(ids) => ids
                .chunks(CHUNK_SIZE)
                .map(|slice| ChunkInput::Ids(slice.to_vec()))
                .collect(),
        };
        let mut first = 0;
        let chunks = chunks
            .into_iter()
            .map(|chunk_input| {
                let chunk = Chunk {
                    first,
                    idempotency_key: uuid::Uuid::new_v4().to_string(),
                    state: ChunkState::Pending,
                    job_id: None,
                    outcomes: vec![],
                    task_ids: vec![],
                    input: chunk_input,
                };
                first += chunk.input.len();
                chunk
            })
            .collect();
        let run_id = format!("b{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        Journal {
            version: JOURNAL_VERSION,
            run_id,
            alias: spec.alias,
            account_id: spec.account_id,
            op: spec.op,
            record_type: spec.record_type,
            parallel: spec.parallel,
            fail_fast: spec.fail_fast,
            concurrency: spec.concurrency,
            created_at: unix_now(),
            halted: false,
            detailed_progress: spec.detailed_progress,
            chunks,
        }
    }

    #[must_use]
    pub fn total(&self) -> usize {
        self.chunks.iter().map(|chunk| chunk.input.len()).sum()
    }

    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.chunks
            .iter()
            .filter(|chunk| chunk.state == ChunkState::Submitted)
            .count()
    }

    #[must_use]
    pub fn has_unsubmitted(&self) -> bool {
        self.chunks
            .iter()
            .any(|chunk| chunk.state == ChunkState::Pending)
    }
}

#[must_use]
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Reads and writes `<run_id>.json` (the journal) and `<run_id>.status.json` (the small snapshot
/// `batch watch` polls) under one directory.
pub struct JournalStore {
    dir: PathBuf,
}

impl JournalStore {
    #[must_use]
    pub fn new(dir: PathBuf) -> JournalStore {
        JournalStore { dir }
    }

    /// The store in the platform's per-user data directory.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if the home directory cannot be determined.
    pub fn default_store() -> Result<JournalStore, CliError> {
        Ok(JournalStore::new(crate::config::default_batch_dir()?))
    }

    #[must_use]
    pub fn journal_path(&self, run_id: &str) -> PathBuf {
        self.dir.join(format!("{run_id}.json"))
    }

    #[must_use]
    pub fn status_path(&self, run_id: &str) -> PathBuf {
        self.dir.join(format!("{run_id}.status.json"))
    }

    /// Writes the journal atomically (temp file + rename), so a kill mid-write never leaves a
    /// truncated journal behind.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if the directory or file cannot be written.
    pub fn save(&self, journal: &Journal) -> Result<(), CliError> {
        let text = serde_json::to_string(journal).map_err(|serialize_error| {
            CliError::Usage(format!("cannot serialize batch journal: {serialize_error}"))
        })?;
        self.write_atomic(&self.journal_path(&journal.run_id), &text)
    }

    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if `run_id` is malformed, has no journal, or the journal
    /// cannot be read or parsed.
    pub fn load(&self, run_id: &str) -> Result<Journal, CliError> {
        validate_run_id(run_id)?;
        let path = self.journal_path(run_id);
        let text = std::fs::read_to_string(&path).map_err(|io_error| {
            CliError::Usage(format!(
                "no batch run '{run_id}' ({}: {io_error})",
                path.display()
            ))
        })?;
        serde_json::from_str(&text).map_err(|parse_error| {
            CliError::Usage(format!(
                "batch journal {} is unreadable: {parse_error}",
                path.display()
            ))
        })
    }

    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if the status file cannot be written.
    pub fn save_status(&self, status: &RunStatus) -> Result<(), CliError> {
        let text = serde_json::to_string(status).map_err(|serialize_error| {
            CliError::Usage(format!("cannot serialize batch status: {serialize_error}"))
        })?;
        self.write_atomic(&self.status_path(&status.run_id), &text)
    }

    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if `run_id` is malformed or has no readable status file.
    pub fn load_status(&self, run_id: &str) -> Result<RunStatus, CliError> {
        validate_run_id(run_id)?;
        let path = self.status_path(run_id);
        let text = std::fs::read_to_string(&path).map_err(|io_error| {
            CliError::Usage(format!(
                "no batch run '{run_id}' ({}: {io_error})",
                path.display()
            ))
        })?;
        serde_json::from_str(&text).map_err(|parse_error| {
            CliError::Usage(format!(
                "batch status {} is unreadable: {parse_error}",
                path.display()
            ))
        })
    }

    /// Removes journal and status files not modified in 30 days. Best effort: errors are ignored.
    pub fn prune(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let is_stale = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > PRUNE_AFTER);
            if is_stale {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    fn write_atomic(&self, path: &Path, text: &str) -> Result<(), CliError> {
        std::fs::create_dir_all(&self.dir).map_err(|io_error| {
            CliError::Usage(format!("cannot create {}: {io_error}", self.dir.display()))
        })?;
        // Per-process temp name: two drivers of one run (a `batch wait` beside the original)
        // must not rename each other's temp file away and fail with ENOENT.
        let temp_path = path.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&temp_path, text)
            .and_then(|()| std::fs::rename(&temp_path, path))
            .map_err(|io_error| {
                CliError::Usage(format!("cannot write {}: {io_error}", path.display()))
            })
    }
}

/// Run ids are generated as `b` + 8 hex chars; anything else (notably path separators) is refused
/// before it reaches the filesystem.
fn validate_run_id(run_id: &str) -> Result<(), CliError> {
    let valid = run_id.len() <= 64
        && !run_id.is_empty()
        && run_id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-');
    if valid {
        Ok(())
    } else {
        Err(CliError::Usage(format!("'{run_id}' is not a batch run id")))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn spec() -> RunSpec {
        RunSpec {
            alias: "dev".into(),
            account_id: "TSTDRV1".into(),
            op: BatchOp::Create,
            record_type: "customer".into(),
            parallel: false,
            fail_fast: false,
            concurrency: 2,
            detailed_progress: false,
        }
    }

    #[test]
    fn chunks_at_one_hundred_with_running_offsets_and_unique_keys() {
        let records: Vec<Value> = (0..250).map(|index| json!({"n": index})).collect();
        let journal = Journal::new(spec(), ChunkInput::Records(records));
        let shape: Vec<(usize, usize)> = journal
            .chunks
            .iter()
            .map(|chunk| (chunk.first, chunk.input.len()))
            .collect();
        assert_eq!(shape, vec![(0, 100), (100, 100), (200, 50)]);
        assert_eq!(journal.total(), 250);
        assert_ne!(
            journal.chunks[0].idempotency_key,
            journal.chunks[1].idempotency_key
        );
        assert!(journal.run_id.starts_with('b') && journal.run_id.len() == 9);
    }

    #[test]
    fn item_ref_prefers_id_then_external_id() {
        let input = ChunkInput::Records(vec![
            json!({"id": 5, "externalId": "X"}),
            json!({"externalId": "Y"}),
            json!({"name": "neither"}),
        ]);
        assert_eq!(input.item_ref(0).as_deref(), Some("5"));
        assert_eq!(input.item_ref(1).as_deref(), Some("eid:Y"));
        assert_eq!(input.item_ref(2), None);
    }

    #[test]
    fn journal_round_trips_through_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().to_path_buf());
        let journal = Journal::new(spec(), ChunkInput::Ids(vec!["1".into(), "2".into()]));
        store.save(&journal).unwrap();
        let loaded = store.load(&journal.run_id).unwrap();
        assert_eq!(loaded.chunks[0].input, journal.chunks[0].input);
        assert_eq!(loaded.op, BatchOp::Create);
    }

    #[test]
    fn refuses_path_like_run_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().to_path_buf());
        assert!(matches!(store.load("../etc"), Err(CliError::Usage(_))));
    }
}
