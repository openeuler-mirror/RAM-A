//! Versioned C ABI and JSON messages shared by the SQLite plugin and its caller.
use crate::{CaptureFilter, SqliteConfig, StorageError};
use serde::{Deserialize, Serialize};
use std::ffi::c_void;
use time::OffsetDateTime;

pub const ABI_VERSION: u32 = 1;
pub const APPEND: u32 = 1;
pub const PRUNE: u32 = 2;
pub const SCAN: u32 = 3;
pub const READY: u32 = 0;
pub const ROW: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Input {
    pub ptr: *const u8,
    pub len: usize,
}
impl Input {
    pub fn new(bytes: &[u8]) -> Self {
        Self {
            ptr: bytes.as_ptr(),
            len: bytes.len(),
        }
    }
}
#[repr(C)]
pub struct Output {
    pub ptr: *mut u8,
    pub len: usize,
}
impl Default for Output {
    fn default() -> Self {
        Self {
            ptr: std::ptr::null_mut(),
            len: 0,
        }
    }
}
pub type Handle = *mut c_void;
pub type Callback = unsafe extern "C" fn(*mut c_void, u32, Input) -> bool;
pub type Version = unsafe extern "C" fn() -> u32;
pub type Open = unsafe extern "C" fn(Input, *mut Handle, *mut Output) -> i32;
pub type Call =
    unsafe extern "C" fn(Handle, u32, Input, Option<Callback>, *mut c_void, *mut Output) -> i32;
pub type Close = unsafe extern "C" fn(Handle);
pub type Free = unsafe extern "C" fn(Output);

#[derive(Serialize, Deserialize)]
pub struct OpenRequest {
    pub config: SqliteConfig,
    pub writable: bool,
}
#[derive(Serialize, Deserialize)]
pub struct ScanRequest {
    pub session: Option<String>,
    pub from: Option<OffsetDateTime>,
    pub until: Option<OffsetDateTime>,
}
impl From<CaptureFilter> for ScanRequest {
    fn from(filter: CaptureFilter) -> Self {
        Self {
            session: filter.session_key().map(str::to_owned),
            from: filter.from(),
            until: filter.until(),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub enum Failure {
    InvalidConfig(String),
    InvalidFilter(String),
    InvalidTime(String),
    ReadOnly,
    ExpiredCapture,
    RecordTooLarge { size_bytes: u64, max_bytes: u64 },
    SnapshotExpired,
    Backend(String),
}
impl From<StorageError> for Failure {
    fn from(error: StorageError) -> Self {
        match error {
            StorageError::InvalidConfig(s) => Self::InvalidConfig(s),
            StorageError::InvalidFilter(s) => Self::InvalidFilter(s),
            StorageError::InvalidTime(s) => Self::InvalidTime(s),
            StorageError::ReadOnly => Self::ReadOnly,
            StorageError::ExpiredCapture => Self::ExpiredCapture,
            StorageError::RecordTooLarge {
                size_bytes,
                max_bytes,
            } => Self::RecordTooLarge {
                size_bytes,
                max_bytes,
            },
            StorageError::SnapshotExpired => Self::SnapshotExpired,
            other => Self::Backend(other.to_string()),
        }
    }
}
impl From<Failure> for StorageError {
    fn from(error: Failure) -> Self {
        match error {
            Failure::InvalidConfig(s) => Self::InvalidConfig(s),
            Failure::InvalidFilter(s) => Self::InvalidFilter(s),
            Failure::InvalidTime(s) => Self::InvalidTime(s),
            Failure::ReadOnly => Self::ReadOnly,
            Failure::ExpiredCapture => Self::ExpiredCapture,
            Failure::RecordTooLarge {
                size_bytes,
                max_bytes,
            } => Self::RecordTooLarge {
                size_bytes,
                max_bytes,
            },
            Failure::SnapshotExpired => Self::SnapshotExpired,
            Failure::Backend(s) => Self::Backend {
                backend: "SQLite",
                source: std::io::Error::other(s).into(),
            },
        }
    }
}
