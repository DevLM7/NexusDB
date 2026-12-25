use std::io;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("corrupt database: {0}")]
    Corrupt(String),
    #[error("invalid input: {0}")]
    Invalid(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("SQL error: {0}")]
    Sql(String),
    #[error("object already exists: {0}")]
    Exists(String),
    #[error("object not found: {0}")]
    NotFound(String),
    #[error("constraint violation: {0}")]
    Constraint(String),
    #[error("another writer committed after this transaction's snapshot")]
    Conflict,
    #[error("database file is already open")]
    Locked,
    #[error("storage needs to be reopened after a failed write; commit outcome may be unknown")]
    Unavailable,
    #[error("configured resource limit exceeded: {0}")]
    Limit(&'static str),
}

impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io(_) => "58030",
            Self::Corrupt(_) => "XX001",
            Self::Invalid(_) => "22023",
            Self::Unsupported(_) => "0A000",
            Self::Sql(_) => "42601",
            Self::Exists(_) => "42710",
            Self::NotFound(_) => "42704",
            Self::Constraint(_) => "23000",
            Self::Conflict => "40001",
            Self::Locked => "55P03",
            Self::Unavailable => "57P03",
            Self::Limit(_) => "54000",
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn corrupt(message: impl Into<String>) -> Error {
    Error::Corrupt(message.into())
}
