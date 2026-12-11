//! 本 crate 提供通道无关的持久采集服务与 HTTP 适配入口。

mod channels;
pub mod config;
pub mod contracts;
mod service;

#[cfg(feature = "ndjson")]
pub use actrail_kv_storage::{AppendError, NdjsonAppender};
pub use channels::http::router_with_storage;
#[cfg(feature = "ndjson")]
pub use channels::http::{router, router_with_limit};
pub use config::ReceiverConfig;
