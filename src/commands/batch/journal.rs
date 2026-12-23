use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::summary::RunStatus;
use crate::error::CliError;

/// Bumped when a field is added that a resume must not drop: older binaries ignore unknown
/// fields, so [`JournalStore::load`] refuses a journal newer than this.
pub const JOURNAL_VERSION: u32 = 2;
/// NetSuite's documented per-request batch limit.
pub const CHUNK_SIZE: usize = 100;
/// Journals of runs untouched for this long are pruned when a new run starts.
const PRUNE_AFTER: Duration = Duration::from_hours(30 * 24);
/// Extra tries, `LOCK_RETRY_DELAY` apart, before a held run lock is reported as taken.
const LOCK_ATTEMPTS: u32 = 5;
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(50);

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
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
    /// Comma-separated sublists sent as `?replace=` on every chunk (update/upsert only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace: Option<String>,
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
    pub replace: Option<String>,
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
            replace: spec.replace,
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

/// What a run's lock says about its driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriverState {
    /// A process holds the lock and is driving the run.
    Alive,
    /// Nobody holds the lock: no process is driving the run.
    Gone,
    /// No lock file (a run started by an older version) or it can't be read.
    Unknown,
}

/// Holds a run's driver lock (see [`JournalStore::lock`]); dropping it releases the lock.
#[derive(Debug)]
pub struct RunLock {
    _file: std::fs::File,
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
        let journal: Journal = serde_json::from_str(&text).map_err(|parse_error| {
            CliError::Usage(format!(
                "batch journal {} is unreadable: {parse_error}",
                path.display()
            ))
        })?;
        if journal.version > JOURNAL_VERSION {
            return Err(CliError::Usage(format!(
                "batch run '{run_id}' was started by a newer netsuite-cli (journal version {}); \
                 run `netsuite-cli update` and resume it again",
                journal.version
            )));
        }
        Ok(journal)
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

    #[must_use]
    pub fn lock_path(&self, run_id: &str) -> PathBuf {
        self.dir.join(format!("{run_id}.lock"))
    }

    /// Takes the run's exclusive driver lock, held until the returned guard drops. Each driver
    /// keeps its own copy of the journal, so a second one would resubmit chunks the first already
    /// submitted; this refuses it instead. The OS releases the lock when the process dies.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if `run_id` is malformed, has no journal, the lock file cannot
    /// be opened, or another process holds the lock.
    pub fn lock(&self, run_id: &str) -> Result<RunLock, CliError> {
        validate_run_id(run_id)?;
        if !self.journal_path(run_id).exists() {
            return Err(CliError::Usage(format!("no batch run '{run_id}'")));
        }
        let path = self.lock_path(run_id);
        let file = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|io_error| {
                CliError::Usage(format!("cannot open {}: {io_error}", path.display()))
            })?;
        // `batch watch` holds a shared lock for an instant while probing (see `driver_state`);
        // a few short retries keep that from ever refusing a real driver.
        let mut attempts = 0;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(RunLock { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) if attempts < LOCK_ATTEMPTS => {
                    attempts += 1;
                    std::thread::sleep(LOCK_RETRY_DELAY);
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(CliError::Usage(format!(
                        "batch run {run_id} is already being driven by another process; follow it with: {}",
                        super::summary::watch_command(run_id)
                    )));
                }
                Err(std::fs::TryLockError::Error(io_error)) => {
                    return Err(CliError::Usage(format!(
                        "cannot lock {}: {io_error}",
                        path.display()
                    )));
                }
            }
        }
    }

    /// Whether a process is driving the run right now, read from its lock without disturbing a
    /// driver for more than an instant.
    #[must_use]
    pub fn driver_state(&self, run_id: &str) -> DriverState {
        if validate_run_id(run_id).is_err() {
            return DriverState::Unknown;
        }
        let Ok(file) = std::fs::File::open(self.lock_path(run_id)) else {
            return DriverState::Unknown;
        };
        match file.try_lock_shared() {
            Ok(()) => DriverState::Gone,
            Err(std::fs::TryLockError::WouldBlock) => DriverState::Alive,
            Err(std::fs::TryLockError::Error(_)) => DriverState::Unknown,
        }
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
        // Per-process temp name: the driver lock keeps journal writers to one per run, but a
        // stray temp file from another process must never be renamed away under this one.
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
            replace: None,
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
    fn replace_survives_the_store_and_old_journals_load_without_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().to_path_buf());
        let mut run_spec = spec();
        run_spec.op = BatchOp::Update;
        run_spec.replace = Some("assignee".into());
        let journal = Journal::new(run_spec, ChunkInput::Records(vec![json!({"id": 1})]));
        store.save(&journal).unwrap();
        assert_eq!(
            store.load(&journal.run_id).unwrap().replace.as_deref(),
            Some("assignee")
        );

        let mut version_one =
            serde_json::to_value(Journal::new(spec(), ChunkInput::Ids(vec!["1".into()]))).unwrap();
        version_one["version"] = json!(1);
        assert!(version_one.get("replace").is_none());
        let run_id = version_one["runId"].as_str().unwrap().to_string();
        std::fs::write(store.journal_path(&run_id), version_one.to_string()).unwrap();
        assert_eq!(store.load(&run_id).unwrap().replace, None);
    }

    #[test]
    fn refuses_a_journal_from_a_newer_version() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().to_path_buf());
        let mut journal = Journal::new(spec(), ChunkInput::Ids(vec!["1".into()]));
        journal.version = JOURNAL_VERSION + 1;
        store.save(&journal).unwrap();
        let error = store.load(&journal.run_id).unwrap_err();
        assert!(error.to_string().contains("newer netsuite-cli"), "{error}");
    }

    #[test]
    fn only_one_driver_holds_a_run_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().to_path_buf());
        let journal = Journal::new(spec(), ChunkInput::Ids(vec!["1".into()]));
        store.save(&journal).unwrap();
        let held = store.lock(&journal.run_id).unwrap();
        let refused = store.lock(&journal.run_id).unwrap_err();
        assert!(
            matches!(&refused, CliError::Usage(message) if message.contains("already being driven")),
            "{refused:?}"
        );
        drop(held);
        store.lock(&journal.run_id).unwrap();
    }

    #[test]
    fn driver_state_follows_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().to_path_buf());
        let journal = Journal::new(spec(), ChunkInput::Ids(vec!["1".into()]));
        store.save(&journal).unwrap();
        assert_eq!(store.driver_state(&journal.run_id), DriverState::Unknown);
        let held = store.lock(&journal.run_id).unwrap();
        assert_eq!(store.driver_state(&journal.run_id), DriverState::Alive);
        drop(held);
        assert_eq!(store.driver_state(&journal.run_id), DriverState::Gone);
    }

    #[test]
    fn lock_refuses_an_unknown_run_without_creating_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().to_path_buf());
        assert!(matches!(store.lock("b00000000"), Err(CliError::Usage(_))));
        assert!(!store.lock_path("b00000000").exists());
    }

    #[test]
    fn refuses_path_like_run_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::new(dir.path().to_path_buf());
        assert!(matches!(store.load("../etc"), Err(CliError::Usage(_))));
    }
}
