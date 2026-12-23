use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{AccountSecrets, CachedToken, SecretStore, TbaSecrets};
use crate::error::CliError;

/// [`SecretStore`] for hosts without an OS credential store, such as headless Linux.
///
/// Entries are **not encrypted**; only file permissions (0600 on Unix) protect them. Each entry
/// has its own file because refresh tokens can rotate: if parallel runs rewrote one shared file,
/// one run could put back a refresh token that another had already used up.
pub struct FileStore {
    directory: PathBuf,
}

impl FileStore {
    #[must_use]
    pub fn new(directory: PathBuf) -> FileStore {
        FileStore { directory }
    }

    fn read<Stored: for<'de> Deserialize<'de>>(
        &self,
        user: &str,
    ) -> Result<Option<Stored>, CliError> {
        let path = self.entry_path(user);
        match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str(&raw).map(Some).map_err(|parse_error| {
                CliError::Auth(format!(
                    "corrupt credentials file {}: {parse_error}",
                    path.display()
                ))
            }),
            Err(io_error) if io_error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(io_error) => Err(CliError::Auth(format!(
                "cannot read {}: {io_error}",
                path.display()
            ))),
        }
    }

    fn write<Stored: Serialize>(&self, user: &str, value: &Stored) -> Result<(), CliError> {
        let payload = serde_json::to_string(value).map_err(|serialize_error| {
            CliError::Auth(format!("cannot serialize credentials: {serialize_error}"))
        })?;
        let path = self.entry_path(user);
        create_private_directory(&self.directory)
            .and_then(|()| replace_file(&path, &payload))
            .map_err(|io_error| {
                CliError::Auth(format!("cannot write {}: {io_error}", path.display()))
            })
    }

    fn remove(&self, user: &str) -> Result<(), CliError> {
        let path = self.entry_path(user);
        match std::fs::remove_file(&path) {
            Err(io_error) if io_error.kind() != std::io::ErrorKind::NotFound => Err(
                CliError::Auth(format!("cannot delete {}: {io_error}", path.display())),
            ),
            _ => Ok(()),
        }
    }

    fn entry_path(&self, user: &str) -> PathBuf {
        self.directory.join(format!("{}.json", file_stem(user)))
    }
}

impl SecretStore for FileStore {
    fn get(&self, alias: &str) -> Result<Option<AccountSecrets>, CliError> {
        self.read(alias)
    }
    fn set(&self, alias: &str, secrets: &AccountSecrets) -> Result<(), CliError> {
        self.write(alias, secrets)
    }
    fn delete(&self, alias: &str) -> Result<(), CliError> {
        self.remove(alias)?;
        self.remove(&format!("{alias}#token"))?;
        self.remove(&format!("{alias}#tba"))
    }
    fn get_token(&self, alias: &str) -> Result<Option<CachedToken>, CliError> {
        self.read(&format!("{alias}#token"))
    }
    fn set_token(&self, alias: &str, token: &CachedToken) -> Result<(), CliError> {
        self.write(&format!("{alias}#token"), token)
    }
    fn delete_token(&self, alias: &str) -> Result<(), CliError> {
        self.remove(&format!("{alias}#token"))
    }
    fn get_tba(&self, alias: &str) -> Result<Option<TbaSecrets>, CliError> {
        self.read(&format!("{alias}#tba"))
    }
    fn set_tba(&self, alias: &str, secrets: &TbaSecrets) -> Result<(), CliError> {
        self.write(&format!("{alias}#tba"), secrets)
    }
    fn delete_tba(&self, alias: &str) -> Result<(), CliError> {
        self.remove(&format!("{alias}#tba"))
    }
}

/// Escapes everything but lowercase letters, digits, `-` and `_`, so that no alias can leave the
/// directory and aliases differing only in case stay apart on case-insensitive filesystems.
fn file_stem(user: &str) -> String {
    user.bytes()
        .map(|byte| match byte {
            b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => char::from(byte).to_string(),
            _ => format!("%{byte:02x}"),
        })
        .collect()
}

/// Writes a new file and renames it over `path`, so a reader never sees a partial entry. The
/// random name keeps parallel runs apart; process ids repeat across containers sharing a volume.
fn replace_file(path: &Path, contents: &str) -> std::io::Result<()> {
    let temp_path = path.with_extension(format!("{:016x}.tmp", rand::random::<u64>()));
    let written = create_private_file(&temp_path)
        .and_then(|mut file| {
            file.write_all(contents.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temp_path, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    written
}

fn create_private_directory(directory: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(directory)
}

fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_in(directory: &tempfile::TempDir) -> FileStore {
        FileStore::new(directory.path().join("secrets"))
    }

    #[test]
    fn entries_outlive_the_store_that_wrote_them() {
        let directory = tempfile::tempdir().unwrap();
        store_in(&directory).write("prod", &"first").unwrap();
        store_in(&directory).write("prod", &"second").unwrap();
        let stored: Option<String> = store_in(&directory).read("prod").unwrap();
        assert_eq!(stored.as_deref(), Some("second"));
        let file_count = std::fs::read_dir(directory.path().join("secrets"))
            .unwrap()
            .count();
        assert_eq!(file_count, 1, "a temporary file was left behind");
    }

    #[test]
    fn a_missing_entry_reads_as_none_and_deletes_cleanly() {
        let directory = tempfile::tempdir().unwrap();
        let store = store_in(&directory);
        assert!(store.get("absent").unwrap().is_none());
        store.delete("absent").unwrap();
    }

    #[test]
    fn deleting_an_alias_removes_all_its_entries_and_no_others() {
        let directory = tempfile::tempdir().unwrap();
        let store = store_in(&directory);
        for user in ["prod", "prod#token", "prod#tba", "prod2"] {
            store.write(user, &"value").unwrap();
        }
        store.delete("prod").unwrap();
        let left: Vec<_> = std::fs::read_dir(directory.path().join("secrets"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["prod2.json"]);
    }

    #[test]
    fn aliases_cannot_escape_the_directory_or_collide_by_case() {
        assert_eq!(file_stem("../a/b"), "%2e%2e%2fa%2fb");
        assert_eq!(file_stem("Prod#token"), "%50rod%23token");
        assert_ne!(file_stem("Prod"), file_stem("prod"));
    }

    #[test]
    fn a_corrupt_entry_is_an_auth_error() {
        let directory = tempfile::tempdir().unwrap();
        let store = store_in(&directory);
        store.write("prod", &"value").unwrap();
        std::fs::write(store.entry_path("prod"), "{").unwrap();
        assert!(matches!(store.get("prod"), Err(CliError::Auth(_))));
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_can_read_entries() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let store = store_in(&directory);
        store.write("prod", &"value").unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&store.directory), 0o700);
        assert_eq!(mode(&store.entry_path("prod")), 0o600);
    }
}
