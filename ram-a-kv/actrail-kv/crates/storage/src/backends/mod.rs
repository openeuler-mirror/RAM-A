//! Select a compiled backend; each backend owns initialization and maintenance.
#[cfg(feature = "ndjson")]
mod ndjson;
#[cfg(feature = "sqlite")]
pub(crate) mod sqlite;

use crate::{config::ResolvedStorageConfig, CaptureStore, StorageConfig, StorageError};
use std::{path::PathBuf, sync::Arc};

#[cfg(feature = "ndjson")]
pub use ndjson::{AppendError, NdjsonAppender};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreAccess {
    ReadOnly,
    ReadWrite,
}

pub async fn open_store(
    config: StorageConfig,
    access: StoreAccess,
) -> Result<Arc<dyn CaptureStore>, StorageError> {
    #[cfg(not(any(feature = "ndjson", feature = "sqlite")))]
    let _ = access;
    match config.into_backend()? {
        #[cfg(feature = "sqlite")]
        ResolvedStorageConfig::Sqlite(config) => sqlite::open(config, access).await,
        #[cfg(not(feature = "sqlite"))]
        ResolvedStorageConfig::Sqlite(_) => Err(disabled("sqlite")),
        #[cfg(feature = "ndjson")]
        ResolvedStorageConfig::Ndjson(config) => ndjson::open(config, access).await,
        #[cfg(not(feature = "ndjson"))]
        ResolvedStorageConfig::Ndjson(_) => Err(disabled("ndjson")),
    }
}

pub async fn open_legacy_ndjson(path: PathBuf) -> Result<Arc<dyn CaptureStore>, StorageError> {
    #[cfg(feature = "ndjson")]
    {
        ndjson::open_legacy(path).await
    }
    #[cfg(not(feature = "ndjson"))]
    {
        let _ = path;
        Err(disabled("ndjson"))
    }
}

#[cfg(not(all(feature = "ndjson", feature = "sqlite")))]
fn disabled(backend: &str) -> StorageError {
    StorageError::InvalidConfig(format!(
        "{backend} backend was not compiled; enable the '{backend}' Cargo feature"
    ))
}
