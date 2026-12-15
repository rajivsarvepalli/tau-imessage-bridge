//! The error every fallible bridge call returns.

use std::fmt;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// config.json is missing, unparseable, or nonsense.
    Config(String),
    /// chat.db is missing or unreadable (usually: no Full Disk Access).
    Database(String),
    /// Messages refused, stalled, or is not there.
    Send(String),
    /// A helper binary could not be run.
    Exec(String),
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    Json(serde_json::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Config(text) | Error::Database(text) | Error::Send(text) | Error::Exec(text) => {
                f.write_str(text)
            }
            Error::Io(exc) => write!(f, "{exc}"),
            Error::Sqlite(exc) => write!(f, "sqlite: {exc}"),
            Error::Json(exc) => write!(f, "json: {exc}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(exc: std::io::Error) -> Self {
        Error::Io(exc)
    }
}

impl From<rusqlite::Error> for Error {
    fn from(exc: rusqlite::Error) -> Self {
        Error::Sqlite(exc)
    }
}

impl From<serde_json::Error> for Error {
    fn from(exc: serde_json::Error) -> Self {
        Error::Json(exc)
    }
}
