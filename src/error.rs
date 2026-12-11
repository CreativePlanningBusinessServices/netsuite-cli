use serde_json::{Value, json};

#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error("{message}")]
    Api {
        status: u16,
        message: String,
        details: Vec<Value>,
    },
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Auth(String),
    #[error("{0}")]
    Network(String),
    /// A long-running command (a batch run, `job wait`) stopped before everything succeeded.
    /// Unlike the other kinds, `summary` is the command's normal result and goes to stdout; the
    /// stderr envelope only names the kind.
    #[error("{message}")]
    Incomplete {
        kind: IncompleteKind,
        message: String,
        summary: Value,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncompleteKind {
    /// Every item was processed (or the run was stopped by `--fail-fast`) and some failed.
    Partial,
    /// Work is still queued or running server-side; resume with `batch wait` / `job wait`.
    Pending,
}

impl IncompleteKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            IncompleteKind::Partial => "partial",
            IncompleteKind::Pending => "pending",
        }
    }
}

impl CliError {
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            CliError::Api { .. } => 1,
            CliError::Usage(_) => 2,
            CliError::Auth(_) => 3,
            CliError::Network(_) => 4,
            CliError::Incomplete {
                kind: IncompleteKind::Partial,
                ..
            } => 5,
            CliError::Incomplete {
                kind: IncompleteKind::Pending,
                ..
            } => 6,
        }
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            CliError::Api {
                status,
                message,
                details,
            } => json!({"kind": "api", "status": status, "message": message, "details": details}),
            CliError::Usage(message) => json!({"kind": "usage", "message": message}),
            CliError::Auth(message) => json!({"kind": "auth", "message": message}),
            CliError::Network(message) => json!({"kind": "network", "message": message}),
            CliError::Incomplete { kind, message, .. } => {
                json!({"kind": kind.as_str(), "message": message})
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_match_error_kinds() {
        assert_eq!(
            CliError::Api {
                status: 400,
                message: "bad".into(),
                details: vec![]
            }
            .exit_code(),
            1
        );
        assert_eq!(CliError::Usage("no account".into()).exit_code(), 2);
        assert_eq!(CliError::Auth("expired".into()).exit_code(), 3);
        assert_eq!(CliError::Network("timeout".into()).exit_code(), 4);
        let partial = CliError::Incomplete {
            kind: IncompleteKind::Partial,
            message: "3 failed".into(),
            summary: json!({}),
        };
        assert_eq!(partial.exit_code(), 5);
        assert_eq!(
            partial.to_json(),
            json!({"kind": "partial", "message": "3 failed"})
        );
        let pending = CliError::Incomplete {
            kind: IncompleteKind::Pending,
            message: "still running".into(),
            summary: json!({}),
        };
        assert_eq!(pending.exit_code(), 6);
    }

    #[test]
    fn api_error_serializes_full_envelope() {
        let error = CliError::Api {
            status: 400,
            message: "Invalid record".into(),
            details: vec![json!({"detail": "field x", "o:errorCode": "USER_ERROR"})],
        };
        assert_eq!(
            error.to_json(),
            json!({
                "kind": "api", "status": 400, "message": "Invalid record",
                "details": [{"detail": "field x", "o:errorCode": "USER_ERROR"}],
            })
        );
    }

    #[test]
    fn auth_error_serializes_without_status() {
        assert_eq!(
            CliError::Auth("refresh expired".into()).to_json(),
            json!({"kind": "auth", "message": "refresh expired"})
        );
    }
}
