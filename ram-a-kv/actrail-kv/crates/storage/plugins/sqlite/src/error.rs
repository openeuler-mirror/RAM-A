//! Preserve storage error kinds while adapting SQLite failures inside the plugin.
use actrail_kv_storage::{sqlite_plugin::Failure, StorageError};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Config(#[from] storage_contract::StorageConfigError),
}
impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        match error {
            Error::Storage(error) => error.into(),
            Error::Config(error) => StorageError::from(error).into(),
            other => Self::Backend(other.to_string()),
        }
    }
}
