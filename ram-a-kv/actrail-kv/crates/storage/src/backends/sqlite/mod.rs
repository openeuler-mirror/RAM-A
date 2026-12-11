//! Adapt the optional SQLite plugin to the common async storage interface.
pub(crate) mod abi;
#[allow(unsafe_code)]
mod loader;

use super::StoreAccess;
use crate::{
    runtime::{scan_blocking, schedule_retention},
    CaptureFilter, CaptureStore, CaptureStream, SqliteConfig, StorageError,
};
use abi::{OpenRequest, ScanRequest, APPEND, PRUNE};
use actrail_kv_artifacts::CapturedRequest;
use futures_util::future::BoxFuture;
use loader::Instance;
use std::sync::Arc;

/// Load and initialize this backend before starting its periodic maintenance.
pub(super) async fn open(
    config: SqliteConfig,
    access: StoreAccess,
) -> Result<Arc<dyn CaptureStore>, StorageError> {
    let retention = config.retention_policy();
    let store =
        Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(config, access)).await??);
    if let (StoreAccess::ReadWrite, Some(config)) = (access, retention) {
        schedule_retention(&store, config, SqliteStore::prune);
    }
    Ok(store)
}

struct SqliteStore {
    instance: Arc<Instance>,
}
impl SqliteStore {
    fn open(config: SqliteConfig, access: StoreAccess) -> Result<Self, StorageError> {
        Ok(Self {
            instance: Arc::new(Instance::open(OpenRequest {
                config,
                writable: access == StoreAccess::ReadWrite,
            })?),
        })
    }
    fn prune(&self) -> Result<(), StorageError> {
        self.instance.call(PRUNE, &[])
    }
}
impl CaptureStore for SqliteStore {
    fn append(&self, record: CapturedRequest) -> BoxFuture<'_, Result<(), StorageError>> {
        let instance = self.instance.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                instance.call(APPEND, &serde_json::to_vec(&record)?)
            })
            .await?
        })
    }
    fn scan(&self, filter: CaptureFilter) -> BoxFuture<'_, Result<CaptureStream, StorageError>> {
        let instance = self.instance.clone();
        Box::pin(scan_blocking(move |writer| {
            instance.scan(&serde_json::to_vec(&ScanRequest::from(filter))?, writer)
        }))
    }
}
