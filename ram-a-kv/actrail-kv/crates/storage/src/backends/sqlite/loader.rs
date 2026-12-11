//! Load SQLite only when selected and retain the library through all handles and scans.
use super::abi::*;
use crate::{runtime::ScanWriter, StorageError};
use libloading::Library;
use std::{
    ffi::c_void,
    panic::{catch_unwind, AssertUnwindSafe},
    path::PathBuf,
};

pub(super) struct Instance {
    handle: Handle,
    call: Call,
    close: Close,
    free: Free,
    _library: Library,
}
// SAFETY: the plugin serializes writer access and opens independent scan connections.
// Arc ownership prevents close/unload until every blocking operation has finished.
unsafe impl Send for Instance {}
unsafe impl Sync for Instance {}

impl Instance {
    pub(super) fn open(request: OpenRequest) -> Result<Self, StorageError> {
        let library = Self::load()?;
        // SAFETY: only a trusted, ABI-compatible plugin may be supplied by deployment.
        unsafe {
            let version = library
                .get::<Version>(b"actrail_kv_storage_sqlite_abi_version\0")
                .map_err(load_error)?;
            if version() != ABI_VERSION {
                return Err(load_error("unsupported SQLite plugin ABI version"));
            }
            // Resolve all symbols before allocating a handle, so lookup failure cannot leak it.
            let open = *library
                .get::<Open>(b"actrail_kv_storage_sqlite_open\0")
                .map_err(load_error)?;
            let call = *library
                .get::<Call>(b"actrail_kv_storage_sqlite_call\0")
                .map_err(load_error)?;
            let close = *library
                .get::<Close>(b"actrail_kv_storage_sqlite_close\0")
                .map_err(load_error)?;
            let free = *library
                .get::<Free>(b"actrail_kv_storage_sqlite_free\0")
                .map_err(load_error)?;
            let input = serde_json::to_vec(&request)?;
            let mut handle = std::ptr::null_mut();
            let mut output = Output::default();
            let status = open(Input::new(&input), &mut handle, &mut output);
            Self::result(status, output, free)?;
            Ok(Self {
                handle,
                call,
                close,
                free,
                _library: library,
            })
        }
    }

    fn load() -> Result<Library, StorageError> {
        if let Some(path) = std::env::var_os("ACTRAIL_SQLITE_PLUGIN") {
            // Explicit deployment override is authoritative, including load failures.
            return unsafe { Library::new(path) }.map_err(load_error);
        }
        let name = libloading::library_filename("actrail_kv_storage_sqlite");
        let mut candidates = Vec::new();
        if let Some(directory) = module_directory() {
            candidates.push(directory.join(&name));
        }
        if let Ok(executable) = std::env::current_exe() {
            if let Some(directory) = executable.parent() {
                candidates.push(directory.join(&name));
            }
        }
        candidates.push(PathBuf::from(name));
        let mut failures = Vec::new();
        for path in candidates {
            // SAFETY: candidates are deployment-owned module/executable directories or loader paths.
            match unsafe { Library::new(&path) } {
                Ok(library) => return Ok(library),
                Err(error) => failures.push(format!("{}: {error}", path.display())),
            }
        }
        Err(load_error(failures.join("; ")))
    }

    pub(super) fn call(&self, operation: u32, bytes: &[u8]) -> Result<(), StorageError> {
        let mut output = Output::default();
        // SAFETY: self owns the live handle and input remains borrowed through the call.
        let status = unsafe {
            (self.call)(
                self.handle,
                operation,
                Input::new(bytes),
                None,
                std::ptr::null_mut(),
                &mut output,
            )
        };
        Self::result(status, output, self.free)
    }

    pub(super) fn scan(&self, bytes: &[u8], writer: ScanWriter) -> Result<(), StorageError> {
        let mut sink = ScanSink {
            writer,
            error: None,
        };
        let mut output = Output::default();
        // SAFETY: callback context and self remain live until synchronous scan returns.
        let status = unsafe {
            (self.call)(
                self.handle,
                SCAN,
                Input::new(bytes),
                Some(ScanSink::receive),
                (&mut sink as *mut ScanSink).cast(),
                &mut output,
            )
        };
        let result = Self::result(status, output, self.free);
        if let Some(error) = sink.error {
            return Err(error);
        }
        result
    }

    fn result(status: i32, output: Output, free: Free) -> Result<(), StorageError> {
        let result = if status == 0 {
            Ok(())
        } else if output.ptr.is_null() {
            Err(load_error("plugin returned no error details"))
        } else {
            // SAFETY: plugin owns this buffer until free is called below.
            let bytes = unsafe { std::slice::from_raw_parts(output.ptr, output.len) };
            match serde_json::from_slice::<Failure>(bytes) {
                Ok(error) => Err(error.into()),
                Err(error) => Err(load_error(error)),
            }
        };
        unsafe {
            free(output);
        }
        result
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: the last Arc is gone and the library field is still alive.
        unsafe {
            (self.close)(self.handle);
        }
    }
}

struct ScanSink {
    writer: ScanWriter,
    error: Option<StorageError>,
}
impl ScanSink {
    unsafe extern "C" fn receive(context: *mut c_void, event: u32, input: Input) -> bool {
        // SAFETY: context is exclusive to this synchronous callback invocation.
        let sink = unsafe { &mut *context.cast::<Self>() };
        let result = catch_unwind(AssertUnwindSafe(|| {
            if event == READY {
                return Ok(sink.writer.start());
            }
            let bytes = unsafe { std::slice::from_raw_parts(input.ptr, input.len) };
            Ok(sink.writer.send(serde_json::from_slice(bytes)?))
        }));
        match result {
            Ok(Ok(proceed)) => proceed,
            Ok(Err(error)) => {
                sink.error = Some(error);
                false
            }
            Err(_) => {
                sink.error = Some(load_error("scan callback panicked"));
                false
            }
        }
    }
}

fn load_error(error: impl std::fmt::Display) -> StorageError {
    StorageError::Backend { backend: "SQLite plugin", source: std::io::Error::other(format!("{error}; install the SQLite storage plugin and shared SQLite library, or select storage.backend = ndjson")).into() }
}

#[cfg(unix)]
fn module_directory() -> Option<PathBuf> {
    // dladdr locates the actual SDK module, even when the host executable is elsewhere.
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(module_directory as *const () as *const c_void, &mut info) == 0
            || info.dli_fname.is_null()
        {
            return None;
        }
        use std::os::unix::ffi::OsStrExt;
        let bytes = std::ffi::CStr::from_ptr(info.dli_fname).to_bytes();
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
            .parent()
            .map(PathBuf::from)
    }
}
#[cfg(not(unix))]
fn module_directory() -> Option<PathBuf> {
    None
}
