//! Exclusive new-file writer (`CREATE_NEW` + `FileDispositionInfo` unlink on error)
//! (`NewFileWriter.*`).

use std::ffi::c_void;
use std::io::Read;

use ff_ui_win32::extended_path::extended_length_path_wide;
use ff_ui_win32::guards::OwnedHandle;
use windows::Win32::Foundation::{E_POINTER, GENERIC_WRITE, GetLastError, HANDLE, S_FALSE, S_OK};
use windows::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, DELETE, FILE_ATTRIBUTE_NORMAL, FILE_DISPOSITION_INFO, FILE_SHARE_NONE,
    FileDispositionInfo, SetFileInformationByHandle,
};
use windows::Win32::System::Com::{IStream, STREAM_SEEK_SET};
use windows_core::PCWSTR;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn WriteFile(
        hfile: HANDLE,
        lpbuffer: *const u8,
        nnumberofbytestowrite: u32,
        lpnumberofbyteswritten: *mut u32,
        lpoverlapped: *mut c_void,
    ) -> i32;
}

const K_STG_E_READFAULT: i32 = 0x8003_001Eu32 as i32;
const K_STG_E_WRITEFAULT: i32 = 0x8003_001Du32 as i32;

const fn hresult_from_win32(err: u32) -> i32 {
    if err == 0 {
        0
    } else {
        ((err & 0x0000_FFFF) | (7 << 16) | 0x8000_0000) as i32
    }
}

/// Result of writing a new file with `CREATE_NEW` and transactional cleanup on failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NewFileWriteResult {
    pub error: i32,
    pub cleanup_error: i32,
}

impl NewFileWriteResult {
    #[must_use]
    pub const fn is_ok(&self) -> bool {
        self.error >= 0
    }
}

/// Facade struct exported as `NewFileWriter`.
#[derive(Debug, Clone, Copy, Default)]
pub struct NewFileWriter;

impl NewFileWriter {
    pub fn write_stream(path: &str, stream: Option<&IStream>) -> NewFileWriteResult {
        write_new_file_stream(path, stream)
    }

    pub fn write_reader<R: Read>(path: &str, reader: &mut R) -> NewFileWriteResult {
        write_new_file_reader(path, reader)
    }

    pub fn write_bytes(path: &str, bytes: &[u8]) -> NewFileWriteResult {
        let mut cursor = std::io::Cursor::new(bytes);
        write_new_file_reader(path, &mut cursor)
    }
}

fn create_exclusive_new_file(path: &str) -> Result<OwnedHandle, i32> {
    let ext_wide = extended_length_path_wide(path);
    // SAFETY: `ext_wide` is NUL-terminated UTF-16; `CREATE_NEW` ensures we never open an existing file,
    // and `DELETE` permits `FileDispositionInfo` unlink on failure without racing paths.
    let raw = unsafe {
        CreateFileW(
            PCWSTR(ext_wide.as_ptr()),
            GENERIC_WRITE.0 | DELETE.0,
            FILE_SHARE_NONE,
            None,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    };
    match raw {
        Ok(h) => OwnedHandle::from_raw(h).ok_or_else(|| {
            // SAFETY: Retrieving thread Win32 last error after invalid handle.
            hresult_from_win32(unsafe { GetLastError().0 })
        }),
        Err(err) => Err(err.code().0),
    }
}

fn finalize_handle(handle: OwnedHandle, mut error: i32) -> NewFileWriteResult {
    let mut cleanup_error = S_OK.0;
    if error < 0 {
        let disposition = FILE_DISPOSITION_INFO {
            DeleteFile: true.into(),
        };
        // SAFETY: `handle` was opened with `DELETE` access and `disposition` is valid stack storage.
        let ok = unsafe {
            SetFileInformationByHandle(
                handle.as_raw(),
                FileDispositionInfo,
                (&raw const disposition).cast::<c_void>(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
            .is_ok()
        };
        if !ok {
            // SAFETY: Capturing `GetLastError` immediately after failed `SetFileInformationByHandle`.
            cleanup_error = hresult_from_win32(unsafe { GetLastError().0 });
        }
    }
    let raw = handle.into_raw();
    // SAFETY: Closing the owned handle after `SetFileInformationByHandle` (if any).
    let close_res = unsafe { windows::Win32::Foundation::CloseHandle(raw) };
    if let Err(err) = close_res {
        let close_hr = err.code().0;
        if error >= 0 {
            error = close_hr;
        } else if cleanup_error >= 0 {
            cleanup_error = close_hr;
        }
    }
    NewFileWriteResult {
        error,
        cleanup_error,
    }
}

fn write_all_to_handle(handle: &OwnedHandle, buf: &[u8]) -> i32 {
    let mut offset = 0usize;
    while offset < buf.len() {
        let mut written: u32 = 0;
        let slice = &buf[offset..];
        let chunk = slice.len().min(u32::MAX as usize) as u32;
        // SAFETY: `handle` is open for `GENERIC_WRITE`; pointer and byte count match `slice`.
        let ok = unsafe {
            WriteFile(
                handle.as_raw(),
                slice.as_ptr(),
                chunk,
                &raw mut written,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            // SAFETY: Capturing immediate Win32 error.
            return hresult_from_win32(unsafe { GetLastError().0 });
        }
        if written == 0 {
            return K_STG_E_WRITEFAULT;
        }
        offset += written as usize;
    }
    S_OK.0
}

/// Writes `stream` from offset `0` into a brand-new file at `path` (`CREATE_NEW`).
/// Unlinks partial output via `FileDispositionInfo` if any read or write fails.
pub fn write_new_file_stream(path: &str, stream: Option<&IStream>) -> NewFileWriteResult {
    let Some(stream) = stream else {
        return NewFileWriteResult {
            error: E_POINTER.0,
            cleanup_error: S_OK.0,
        };
    };
    // SAFETY: Rewinding caller-supplied `IStream` to offset 0 before reading.
    if let Err(err) = unsafe { stream.Seek(0, STREAM_SEEK_SET, None) } {
        return NewFileWriteResult {
            error: err.code().0,
            cleanup_error: S_OK.0,
        };
    }

    let handle = match create_exclusive_new_file(path) {
        Ok(h) => h,
        Err(hr) => {
            return NewFileWriteResult {
                error: hr,
                cleanup_error: S_OK.0,
            };
        }
    };

    let mut bytes = [0u8; 4096];
    let mut result_hr = S_OK.0;
    loop {
        let mut read: u32 = 0;
        // SAFETY: `bytes` has 4096 bytes capacity matching the requested byte count.
        let read_hr = unsafe {
            stream.Read(
                bytes.as_mut_ptr().cast::<c_void>(),
                bytes.len() as u32,
                Some(&raw mut read),
            )
        };
        if read_hr.is_err() {
            result_hr = read_hr.0;
            break;
        }
        if (read as usize) > bytes.len() {
            result_hr = K_STG_E_READFAULT;
            break;
        }
        let write_hr = write_all_to_handle(&handle, &bytes[..read as usize]);
        if write_hr < 0 {
            result_hr = write_hr;
            break;
        }
        if read == 0 || read_hr == S_FALSE {
            break;
        }
    }

    finalize_handle(handle, result_hr)
}

/// Writes `reader` into a brand-new file at `path` (`CREATE_NEW`), unlinking on error.
pub fn write_new_file_reader<R: Read>(path: &str, reader: &mut R) -> NewFileWriteResult {
    let handle = match create_exclusive_new_file(path) {
        Ok(h) => h,
        Err(hr) => {
            return NewFileWriteResult {
                error: hr,
                cleanup_error: S_OK.0,
            };
        }
    };

    let mut bytes = [0u8; 4096];
    let mut result_hr = S_OK.0;
    loop {
        match reader.read(&mut bytes) {
            Ok(0) => break,
            Ok(n) => {
                let write_hr = write_all_to_handle(&handle, &bytes[..n]);
                if write_hr < 0 {
                    result_hr = write_hr;
                    break;
                }
            }
            Err(err) => {
                let code = err.raw_os_error().unwrap_or(0x0000_001D) as u32;
                result_hr = hresult_from_win32(code);
                break;
            }
        }
    }

    finalize_handle(handle, result_hr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Read};

    struct FailingReader {
        sent_first: bool,
    }

    impl Read for FailingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.sent_first {
                self.sent_first = true;
                let msg = b"partial";
                buf[..msg.len()].copy_from_slice(msg);
                Ok(msg.len())
            } else {
                Err(io::Error::other("simulated read fault"))
            }
        }
    }

    #[test]
    fn creates_new_file_rejects_existing_and_unlinks_on_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("fresh.bin");
        let path_str = path.to_string_lossy().into_owned();

        let res = NewFileWriter::write_bytes(&path_str, b"hello fastfiles");
        assert!(res.is_ok());
        assert_eq!(std::fs::read(&path).expect("read"), b"hello fastfiles");

        // Second CREATE_NEW must fail without overwriting.
        let dup = NewFileWriter::write_bytes(&path_str, b"overwrite");
        assert!(!dup.is_ok());
        assert_eq!(
            std::fs::read(&path).expect("still original"),
            b"hello fastfiles"
        );

        // Failing reader must unlink partial output cleanly.
        let fail_path = dir.path().join("broken.bin");
        let fail_str = fail_path.to_string_lossy().into_owned();
        let mut reader = FailingReader { sent_first: false };
        let fail_res = NewFileWriter::write_reader(&fail_str, &mut reader);
        assert!(!fail_res.is_ok());
        assert_eq!(fail_res.cleanup_error, S_OK.0);
        assert!(!fail_path.exists());
    }
}
