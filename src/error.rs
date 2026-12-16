use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("{0}")]
    Validation(String),

    #[error("{0}")]
    SourceUnavailable(String),

    #[error("{message}")]
    Provider {
        message: String,
        status: u16,
        retry_after: Option<u64>,
    },

    #[error("{0}")]
    Archive(String),

    #[error("Evidence database unavailable")]
    Database(#[from] rusqlite::Error),

    #[error("{0}")]
    Runtime(String),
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

    pub fn retry_after(&self) -> Option<u64> {
        match self {
            Self::Provider { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    pub fn http_status(&self) -> u16 {
        match self {
            Self::Provider { status, .. } => *status,
            Self::SourceUnavailable(_) => 404,
            Self::Validation(_) | Self::Archive(_) => 422,
            Self::Database(_) => 503,
            Self::Runtime(_) => 500,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
