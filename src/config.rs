use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::CliError;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Config {
    pub default_account: Option<String>,
    #[serde(default)]
    pub accounts: BTreeMap<String, AccountEntry>,
    #[serde(default)]
    pub cache_ttl_hours: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AccountEntry {
    pub account_id: String,
    pub flow: AuthFlow,
    /// Internal ID of the user who completed the auth-code login (from NetSuite's OAuth
    /// callback). Not a secret; kept so `account cert upload` can default its required
    /// entity/role mapping without asking the user to look the IDs up in the NetSuite UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<String>,
    /// Internal ID of the role used for that login (same provenance and purpose as `entity_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthFlow {
    M2m,
    AuthCode,
}

impl Config {
    /// Loads the config at `path`, or an empty default config if the file does not exist.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if the file cannot be read or is not valid config TOML.
    pub fn load(path: &Path) -> Result<Config, CliError> {
        if !path.exists() {
            return Ok(Config::default());
        }
        let raw = std::fs::read_to_string(path).map_err(|read_error| {
            CliError::Usage(format!(
                "cannot read config {}: {read_error}",
                path.display()
            ))
        })?;
        toml::from_str(&raw).map_err(|parse_error| {
            CliError::Usage(format!("invalid config {}: {parse_error}", path.display()))
        })
    }

    /// Writes the config to `path`, creating parent directories as needed.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if a directory cannot be created, the config cannot be
    /// serialized, or the file cannot be written.
    pub fn save(&self, path: &Path) -> Result<(), CliError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|io_error| {
                CliError::Usage(format!("cannot create {}: {io_error}", parent.display()))
            })?;
        }
        let raw = toml::to_string_pretty(self).map_err(|serialize_error| {
            CliError::Usage(format!("cannot serialize config: {serialize_error}"))
        })?;
        std::fs::write(path, raw).map_err(|io_error| {
            CliError::Usage(format!("cannot write {}: {io_error}", path.display()))
        })
    }

    /// Picks the account alias to use: `flag`, else `env`, else the configured default.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Usage`] if no alias is selected by any of those, or if the selected
    /// alias is not a registered account.
    pub fn resolve_alias(&self, flag: Option<&str>, env: Option<&str>) -> Result<String, CliError> {
        let alias = flag
            .map(str::to_string)
            .or_else(|| env.map(str::to_string))
            .or_else(|| self.default_account.clone())
            .ok_or_else(|| CliError::Usage(
                "no account selected: pass --account, set NETSUITE_ACCOUNT, or run `netsuite-cli account set-default`".into()))?;
        if !self.accounts.contains_key(&alias) {
            return Err(CliError::Usage(format!(
                "unknown account alias '{alias}'; run `netsuite-cli account list`"
            )));
        }
        Ok(alias)
    }
}

fn project_dirs() -> Result<directories::ProjectDirs, CliError> {
    directories::ProjectDirs::from("com", "CreativePlanning", "netsuite-cli").ok_or_else(|| {
        CliError::Usage("cannot determine the home directory for config and cache files".into())
    })
}

/// Path of the config file in the platform's per-user config directory.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if the user's home directory cannot be determined.
pub fn default_config_path() -> Result<PathBuf, CliError> {
    Ok(project_dirs()?.config_dir().join("config.toml"))
}

/// Directory for batch-run journals and status files, in the platform's per-user local data
/// location.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if the user's home directory cannot be determined.
pub fn default_batch_dir() -> Result<PathBuf, CliError> {
    Ok(project_dirs()?.data_local_dir().join("batch"))
}

/// Path of the cache directory in the platform's per-user cache location.
///
/// # Errors
///
/// Returns [`CliError::Usage`] if the user's home directory cannot be determined.
pub fn default_cache_dir() -> Result<PathBuf, CliError> {
    Ok(project_dirs()?.cache_dir().to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> Config {
        let mut config = Config::default();
        config.accounts.insert(
            "prod".into(),
            AccountEntry {
                account_id: "1234567".into(),
                flow: AuthFlow::M2m,
                entity_id: None,
                role_id: None,
            },
        );
        config.accounts.insert(
            "sb1".into(),
            AccountEntry {
                account_id: "1234567_SB1".into(),
                flow: AuthFlow::AuthCode,
                entity_id: Some("9".into()),
                role_id: Some("3".into()),
            },
        );
        config.default_account = Some("prod".into());
        config
    }

    #[test]
    fn config_round_trips_through_toml_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        sample_config().save(&path).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.default_account.as_deref(), Some("prod"));
        assert_eq!(loaded.accounts["sb1"].account_id, "1234567_SB1");
        assert!(matches!(loaded.accounts["sb1"].flow, AuthFlow::AuthCode));
        assert_eq!(loaded.accounts["sb1"].entity_id.as_deref(), Some("9"));
        assert_eq!(loaded.accounts["sb1"].role_id.as_deref(), Some("3"));
        assert!(loaded.accounts["prod"].entity_id.is_none());
    }

    #[test]
    fn config_written_without_entity_and_role_fields_still_loads() {
        // Configs saved by pre-cert-support versions have no entity_id/role_id keys.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "default_account = \"prod\"\n\n[accounts.prod]\naccount_id = \"1234567\"\nflow = \"m2m\"\n",
        )
        .unwrap();
        let loaded = Config::load(&path).unwrap();
        assert!(loaded.accounts["prod"].entity_id.is_none());
        assert!(loaded.accounts["prod"].role_id.is_none());
    }

    #[test]
    fn missing_config_file_loads_as_default() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = Config::load(&dir.path().join("nope.toml")).unwrap();
        assert!(loaded.accounts.is_empty());
    }

    #[test]
    fn alias_resolution_prefers_flag_then_env_then_default() {
        let config = sample_config();
        assert_eq!(
            config.resolve_alias(Some("sb1"), Some("ignored")).unwrap(),
            "sb1"
        );
        assert_eq!(config.resolve_alias(None, Some("sb1")).unwrap(), "sb1");
        assert_eq!(config.resolve_alias(None, None).unwrap(), "prod");
        assert!(matches!(
            config.resolve_alias(Some("nope"), None),
            Err(crate::error::CliError::Usage(_))
        ));
        let empty = Config::default();
        assert!(matches!(
            empty.resolve_alias(None, None),
            Err(crate::error::CliError::Usage(_))
        ));
    }
}
