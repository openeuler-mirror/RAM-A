//! SQLite plugin entry points own connections and buffers behind a versioned C ABI.
#![cfg(feature = "sqlite")]
mod error;
mod store;

use actrail_kv_storage::{sqlite_plugin::*, CaptureFilter, StorageError, StoreAccess};
use error::Error;
use std::{
    ffi::c_void,
    panic::{catch_unwind, AssertUnwindSafe},
};
use store::SqliteStore;

/// The callback and context are borrowed only for one synchronous scan call.
struct ScanSink {
    callback: Callback,
    context: *mut c_void,
}
impl ScanSink {
    fn start(&mut self) -> bool {
        // SAFETY: caller supplies a valid callback/context for the duration of scan.
        unsafe { (self.callback)(self.context, READY, Input::new(&[])) }
    }
    fn send(&self, bytes: &[u8]) -> bool {
        // SAFETY: row bytes remain borrowed until the synchronous callback returns.
        unsafe { (self.callback)(self.context, ROW, Input::new(bytes)) }
    }
}

#[no_mangle]
pub extern "C" fn actrail_kv_storage_sqlite_abi_version() -> u32 {
    ABI_VERSION
}

/// # Safety
/// Input and output pointers must be valid for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn actrail_kv_storage_sqlite_open(
    input: Input,
    handle: *mut Handle,
    output: *mut Output,
) -> i32 {
    boundary(output, || {
        // SAFETY: input is borrowed and handle is a writable output supplied by the caller.
        let request: OpenRequest = serde_json::from_slice(unsafe { bytes(input) })?;
        let access = if request.writable {
            StoreAccess::ReadWrite
        } else {
            StoreAccess::ReadOnly
        };
        let store = SqliteStore::open(request.config, access)?;
        unsafe {
            *handle = Box::into_raw(Box::new(store)).cast();
        }
        Ok(())
    })
}

/// # Safety
/// Handle must remain live; buffers and callback context are borrowed until return.
#[no_mangle]
pub unsafe extern "C" fn actrail_kv_storage_sqlite_call(
    handle: Handle,
    operation: u32,
    input: Input,
    callback: Option<Callback>,
    context: *mut c_void,
    output: *mut Output,
) -> i32 {
    boundary(output, || {
        // SAFETY: the host retains the handle and does not close it during calls.
        let store = unsafe { &*handle.cast::<SqliteStore>() };
        match operation {
            APPEND => store.append(serde_json::from_slice(unsafe { bytes(input) })?),
            PRUNE => store.prune(),
            SCAN => {
                let request: ScanRequest = serde_json::from_slice(unsafe { bytes(input) })?;
                let filter = CaptureFilter::new(request.session, request.from, request.until)?;
                let callback = callback
                    .ok_or_else(|| StorageError::InvalidConfig("missing scan callback".into()))?;
                store.scan(filter, ScanSink { callback, context })
            }
            _ => Err(StorageError::InvalidConfig("unknown SQLite plugin operation".into()).into()),
        }
    })
}

/// # Safety
/// Handle must be an unclosed handle from this library, with no calls in progress.
#[no_mangle]
pub unsafe extern "C" fn actrail_kv_storage_sqlite_close(handle: Handle) {
    // No panic may cross the C ABI, including connection destruction.
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        drop(Box::from_raw(handle.cast::<SqliteStore>()));
    }));
}

/// # Safety
/// Output must be an unfreed allocation returned by this library.
#[no_mangle]
pub unsafe extern "C" fn actrail_kv_storage_sqlite_free(output: Output) {
    if !output.ptr.is_null() {
        unsafe {
            drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                output.ptr, output.len,
            )));
        }
    }
}

unsafe fn bytes<'a>(input: Input) -> &'a [u8] {
    if input.len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(input.ptr, input.len) }
    }
}

fn boundary(output: *mut Output, run: impl FnOnce() -> Result<(), Error>) -> i32 {
    let result = catch_unwind(AssertUnwindSafe(run))
        .map_err(|_| Failure::Backend("SQLite plugin panicked".into()))
        .and_then(|result| result.map_err(Failure::from));
    let status = if result.is_ok() { 0 } else { 1 };
    if let Err(error) = result {
        // Failure contains only JSON-safe primitives; the allocating library also frees it.
        let data = serde_json::to_vec(&error)
            .expect("serialize plugin failure")
            .into_boxed_slice();
        let len = data.len();
        unsafe {
            *output = Output {
                ptr: Box::into_raw(data).cast(),
                len,
            };
        }
    }
    status
}
