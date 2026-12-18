use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("{0}")]
    Validation(String),

    #[error("{0}")]
    SourceUnavailable(String),

    #[error("Daily provider budget exhausted. Retry after midnight Pacific time")]
    DailyBudget { retry_after: u64 },

    #[error("{message}")]
    Provider {
        message: String,
        status: u16,
        retry_after: Option<u64>,
    },

    #[error("{0}")]
    Archive(String),

    #[error("Evidence database unavailable")]
    Database(#[source] rusqlite::Error),

    #[error("{0}")]
    Runtime(String),
}

/// Shown when a read is stopped at `READ_TIMEOUT`.
pub const READ_LIMIT: &str =
    "Query exceeded the read time limit; narrow it by source_id, video, language or a more specific query";

impl From<rusqlite::Error> for Error {
    fn from(err: rusqlite::Error) -> Self {
        if err.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) {
            return Self::Validation(READ_LIMIT.to_string());
        }
        Self::Database(err)
    }
}

impl Error {
    pub fn validation(msg: impl Into<String>) -> Self {
        Self::Validation(msg.into())
    }

    pub fn source_unavailable(msg: impl Into<String>) -> Self {
        Self::SourceUnavailable(msg.into())
    }

    pub fn provider(msg: impl Into<String>, status: u16, retry_after: Option<u64>) -> Self {
        Self::Provider {
            message: msg.into(),
            status,
            retry_after,
        }
    }

    pub fn archive(msg: impl Into<String>) -> Self {
        Self::Archive(msg.into())
    }

    pub fn runtime(msg: impl Into<String>) -> Self {
        Self::Runtime(msg.into())
    }

    /// Name the field and its inclusive bounds, e.g. "steps must be between 1 and 20".
    pub fn out_of_range(field: &str, lo: impl std::fmt::Display, hi: impl std::fmt::Display) -> Self {
        Self::Validation(format!("{field} must be between {lo} and {hi}"))
    }

    /// State the expected shape of a generated 32-hex identifier without echoing the input.
    pub fn invalid_hex_id(field: &str) -> Self {
        Self::Validation(format!(
            "Invalid {field}: expected 32 lowercase hex characters (a-f, 0-9)"
        ))
    }

    pub fn retry_after(&self) -> Option<u64> {
        match self {
            Self::Provider { retry_after, .. } => *retry_after,
            Self::DailyBudget { retry_after } => Some(*retry_after),
            _ => None,
        }
    }

    pub fn http_status(&self) -> u16 {
        match self {
            Self::Provider { status, .. } => *status,
            Self::DailyBudget { .. } => 429,
            Self::SourceUnavailable(_) => 404,
            Self::Validation(_) | Self::Archive(_) => 422,
            Self::Database(_) => 503,
            Self::Runtime(_) => 500,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Shared message for a malformed `source_id:ordinal` evidence ID.
pub const EVIDENCE_ID_ERROR: &str =
    "Invalid evidence_id: expected source_id:ordinal (64 hex characters, a colon, then the passage number)";

/// The same for tools that take a frame as well as a passage.
pub const CITATION_ERROR: &str = "Invalid evidence_id: expected source_id:ordinal for a passage or \
     source_id:fN for a frame (64 hex characters, a colon, then the number)";

/// Deserialize a JSON argument, naming the nested field on failure
/// (e.g. `request.operation: unknown variant ...`, `segments[3].end: ...`).
/// Errors at the root (missing fields, whole-object checks) keep their own message.
pub fn parse_json<T: serde::de::DeserializeOwned>(value: serde_json::Value, root: &str) -> Result<T> {
    serde_path_to_error::deserialize(value).map_err(|e| {
        let path = e.path().to_string();
        let message = e.into_inner().to_string();
        if path == "." {
            Error::validation(message)
        } else if path.starts_with('[') {
            Error::validation(format!("{root}{path}: {message}"))
        } else {
            Error::validation(format!("{root}.{path}: {message}"))
        }
    })
}

/// Check an inclusive range and report the field name and bounds on failure.
pub fn check_range<T: PartialOrd + std::fmt::Display>(field: &str, value: T, lo: T, hi: T) -> Result<()> {
    if value < lo || value > hi {
        return Err(Error::out_of_range(field, lo, hi));
    }
    Ok(())
}
