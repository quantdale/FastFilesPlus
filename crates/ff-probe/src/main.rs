//! `fftest.exe`: read-only diagnostic and certification CLI with 9 JSON probes.

mod ntfs_observe;

use std::ffi::OsString;
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::AsHandle;
use std::path::Path;
use std::thread;

use ff_indexstore::store::Store;
use ff_indexsvc::client_authentication::verify_client_at_handshake;
use ff_indexsvc::privilege_verification::probe_backup_privilege_sufficiency;
use ff_ipc::handle::OwnedHandle;
use ff_protocol::commands::HandshakeRejectReason;
use serde::Serialize;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_CONNECTED, ERROR_SUCCESS,
    GetLastError, HANDLE, INVALID_HANDLE_VALUE, LUID, LocalFree,
};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, LookupPrivilegeNameW,
    SE_PRIVILEGE_ENABLED, TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL, TOKEN_PRIVILEGES, TOKEN_QUERY,
    TokenElevation, TokenIntegrityLevel, TokenPrivileges,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FindClose, FindExInfoBasic,
    FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, GetFileInformationByHandle,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX, WIN32_FIND_DATAW,
};
use windows_sys::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, OpenProcessToken, Sleep,
};

#[link(name = "advapi32")]
unsafe extern "system" {
    fn GetNamedSecurityInfoW(
        p_object_name: *const u16,
        object_type: u32,
        security_info: u32,
        ppsid_owner: *mut *mut core::ffi::c_void,
        ppsid_group: *mut *mut core::ffi::c_void,
        pp_dacl: *mut *mut core::ffi::c_void,
        pp_sacl: *mut *mut core::ffi::c_void,
        pp_security_descriptor: *mut *mut core::ffi::c_void,
    ) -> u32;
    fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
        security_descriptor: *mut core::ffi::c_void,
        requested_string_sd_revision: u32,
        security_information: u32,
        string_security_descriptor: *mut *mut u16,
        string_security_descriptor_len: *mut u32,
    ) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenFileMappingW(
        dw_desired_access: u32,
        b_inherit_handle: i32,
        lp_name: *const u16,
    ) -> HANDLE;
    fn FindFirstStreamW(
        lp_file_name: *const u16,
        info_level: u32,
        lp_find_stream_data: *mut Win32FindStreamData,
        dw_flags: u32,
    ) -> HANDLE;
    fn FindNextStreamW(h_find_stream: HANDLE, lp_find_stream_data: *mut Win32FindStreamData)
    -> i32;
}

#[repr(C)]
struct Win32FindStreamData {
    stream_size: i64,
    stream_name: [u16; 296],
}

impl Default for Win32FindStreamData {
    fn default() -> Self {
        Self {
            stream_size: 0,
            stream_name: [0u16; 296],
        }
    }
}

const K_PROBE_PASS: i32 = 0;
const K_PROBE_FAIL: i32 = 1;
const K_USAGE_ERROR: i32 = 2;
const K_MAX_LISTED_STREAM_PROBE: usize = 64;

const SE_FILE_OBJECT: u32 = 1;
const OWNER_SECURITY_INFORMATION: u32 = 1;
const GROUP_SECURITY_INFORMATION: u32 = 2;
const DACL_SECURITY_INFORMATION: u32 = 4;
const SDDL_REVISION_1: u32 = 1;
const FILE_MAP_READ: u32 = 4;

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_null_to_string(slice: &[u16]) -> String {
    let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    OsString::from_wide(&slice[..len])
        .to_string_lossy()
        .into_owned()
}

fn run_privilege_probe() -> i32 {
    let result = probe_backup_privilege_sufficiency();
    let passed = result.privilege_enabled && result.volume_found && result.volume_opened;
    let out = serde_json::json!({
        "tool": "fftest",
        "probe": "backup-privilege",
        "status": if passed { "PASS" } else { "FAIL" },
        "privilegeEnabled": result.privilege_enabled,
        "volumeFound": result.volume_found,
        "volumeOpened": result.volume_opened,
        "journalQueried": result.journal_queried,
        "driveLetter": result.drive_letter.map_or_else(|| " ".to_owned(), |c| c.to_string()),
        "volumeOpenError": result.volume_open_error,
        "journalQueryError": result.journal_query_error,
    });
    println!("{out}");
    if passed { K_PROBE_PASS } else { K_PROBE_FAIL }
}

#[derive(Serialize)]
struct TokenPrivilegeJson {
    name: String,
    enabled: bool,
}

fn run_token_probe() -> i32 {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: Opening current process token with `TOKEN_QUERY`.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0
        || token.is_null()
    {
        // SAFETY: Thread-local `GetLastError` read.
        let err = unsafe { GetLastError() };
        let out = serde_json::json!({
            "tool": "fftest",
            "probe": "token",
            "status": "FAIL",
            "error": err,
        });
        println!("{out}");
        return K_PROBE_FAIL;
    }

    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    // SAFETY: `token` is open with `TOKEN_QUERY` and `elevation` is writable.
    unsafe {
        let _ = GetTokenInformation(
            token,
            TokenElevation,
            (&raw mut elevation) as *mut core::ffi::c_void,
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        );
    }

    let mut integrity_size = 0u32;
    // SAFETY: Probing `TokenIntegrityLevel` buffer size.
    unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            std::ptr::null_mut(),
            0,
            &mut integrity_size,
        );
    }
    let mut integrity_rid = 0u32;
    if integrity_size >= size_of::<TOKEN_MANDATORY_LABEL>() as u32 {
        let words_len = (integrity_size as usize).div_ceil(size_of::<u64>());
        let mut words = vec![0u64; words_len];
        // SAFETY: `words` is 8-byte aligned and sized `integrity_size` bytes.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenIntegrityLevel,
                words.as_mut_ptr() as *mut core::ffi::c_void,
                integrity_size,
                &mut integrity_size,
            )
        };
        if ok != 0 {
            // SAFETY: `GetTokenInformation` wrote `TOKEN_MANDATORY_LABEL` into `words`.
            unsafe {
                let label = &*(words.as_ptr() as *const TOKEN_MANDATORY_LABEL);
                let count = *GetSidSubAuthorityCount(label.Label.Sid);
                if count > 0 {
                    integrity_rid = *GetSidSubAuthority(label.Label.Sid, u32::from(count - 1));
                }
            }
        }
    }

    let mut privilege_size = 0u32;
    // SAFETY: Probing `TokenPrivileges` buffer size.
    unsafe {
        GetTokenInformation(
            token,
            TokenPrivileges,
            std::ptr::null_mut(),
            0,
            &mut privilege_size,
        );
    }
    let mut privileges = Vec::new();
    if privilege_size >= size_of::<u32>() as u32 {
        let words_len = (privilege_size as usize).div_ceil(size_of::<u64>());
        let mut words = vec![0u64; words_len];
        // SAFETY: `words` is 8-byte aligned and sized `privilege_size` bytes.
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenPrivileges,
                words.as_mut_ptr() as *mut core::ffi::c_void,
                privilege_size,
                &mut privilege_size,
            )
        };
        if ok != 0 {
            // SAFETY: `GetTokenInformation` wrote `TOKEN_PRIVILEGES` into `words`.
            let tp = unsafe { &*(words.as_ptr() as *const TOKEN_PRIVILEGES) };
            // SAFETY: `tp.Privileges` holds `tp.PrivilegeCount` entries inside `words`.
            let entries = unsafe {
                std::slice::from_raw_parts(tp.Privileges.as_ptr(), tp.PrivilegeCount as usize)
            };
            let mut name_buf = [0u16; 256];
            for entry in entries {
                let mut name_len = name_buf.len() as u32;
                let luid: LUID = entry.Luid;
                // SAFETY: `luid` and `name_buf` are valid pointers.
                if unsafe {
                    LookupPrivilegeNameW(
                        std::ptr::null(),
                        &luid,
                        name_buf.as_mut_ptr(),
                        &mut name_len,
                    )
                } != 0
                {
                    privileges.push(TokenPrivilegeJson {
                        name: String::from_utf16_lossy(&name_buf[..name_len as usize]),
                        enabled: (entry.Attributes & SE_PRIVILEGE_ENABLED) != 0,
                    });
                }
            }
        }
    }

    // SAFETY: Closing process token handle.
    unsafe {
        let _ = CloseHandle(token);
    }

    let out = serde_json::json!({
        "tool": "fftest",
        "probe": "token",
        "status": "PASS",
        "elevated": elevation.TokenIsElevated != 0,
        "integrityRid": integrity_rid,
        "privileges": privileges,
    });
    println!("{out}");
    K_PROBE_PASS
}

fn run_acl_probe(path: &str) -> i32 {
    let wide = to_wide_null(path);
    let mut descriptor: *mut core::ffi::c_void = std::ptr::null_mut();
    let sec_info =
        OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    // SAFETY: `wide` is NUL-terminated and `descriptor` is freed via `LocalFree`.
    let err = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            sec_info,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if err != ERROR_SUCCESS {
        let out = serde_json::json!({
            "tool": "fftest",
            "probe": "acl",
            "status": "FAIL",
            "error": err,
        });
        println!("{out}");
        return K_PROBE_FAIL;
    }

    let mut sddl_ptr: *mut u16 = std::ptr::null_mut();
    // SAFETY: `descriptor` is a valid security descriptor returned by `GetNamedSecurityInfoW`.
    let converted = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            sec_info,
            &mut sddl_ptr,
            std::ptr::null_mut(),
        )
    } != 0;
    let conv_err = if converted {
        ERROR_SUCCESS
    } else {
        // SAFETY: Thread-local `GetLastError` read.
        unsafe { GetLastError() }
    };

    let sddl = if converted && !sddl_ptr.is_null() {
        let mut len = 0usize;
        // SAFETY: `sddl_ptr` is NUL-terminated UTF-16 allocated by Win32.
        unsafe {
            while *sddl_ptr.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(sddl_ptr, len))
        }
    } else {
        String::new()
    };

    if !sddl_ptr.is_null() {
        // SAFETY: `sddl_ptr` was allocated by `ConvertSecurityDescriptorToStringSecurityDescriptorW`.
        unsafe {
            LocalFree(sddl_ptr as *mut core::ffi::c_void);
        }
    }
    if !descriptor.is_null() {
        // SAFETY: `descriptor` was allocated by `GetNamedSecurityInfoW`.
        unsafe {
            LocalFree(descriptor);
        }
    }

    let out = serde_json::json!({
        "tool": "fftest",
        "probe": "acl",
        "status": if converted { "PASS" } else { "FAIL" },
        "path": path,
        "sddl": sddl,
        "error": conv_err,
    });
    println!("{out}");
    if converted {
        K_PROBE_PASS
    } else {
        K_PROBE_FAIL
    }
}

fn run_mapping_probe(mapping_name: &str) -> i32 {
    let wide = to_wide_null(mapping_name);
    // SAFETY: `wide` is NUL-terminated.
    let mapping = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, wide.as_ptr()) };
    let readable = !mapping.is_null();
    let error = if readable {
        // SAFETY: `mapping` is a valid section handle.
        unsafe {
            let _ = CloseHandle(mapping);
        }
        ERROR_SUCCESS
    } else {
        // SAFETY: Thread-local `GetLastError` read.
        unsafe { GetLastError() }
    };
    let out = serde_json::json!({
        "tool": "fftest",
        "probe": "shared-memory",
        "status": if readable { "PASS" } else { "FAIL" },
        "name": mapping_name,
        "readable": readable,
        "error": error,
    });
    println!("{out}");
    if readable { K_PROBE_PASS } else { K_PROBE_FAIL }
}

fn run_index_aggregate_probe(
    database_path: &str,
    folder_name: &str,
    expected_items: u64,
    expected_bytes: u64,
) -> i32 {
    let mut store = Store::new();
    let open_res = store.open(database_path);
    if !open_res.opened {
        let out = serde_json::json!({
            "tool": "fftest",
            "probe": "index-aggregate",
            "status": "FAIL",
            "integrityFailed": open_res.integrity_failed,
        });
        println!("{out}");
        return K_PROBE_FAIL;
    }

    let target: Vec<u16> = folder_name.encode_utf16().collect();
    let mut matches: u64 = 0;
    let mut passed = false;
    let mut matching_volume: i64 = 0;
    let mut observed_items: u64 = 0;
    let mut observed_bytes: u64 = 0;

    for volume in store.get_all_volumes() {
        let _ = store.for_each_entry(volume.row_id, |record| {
            if record.name != target || (record.attributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
                return;
            }
            matches += 1;
            let aggregate = store.get_folder_aggregate(volume.row_id, record.id);
            observed_items = aggregate.item_count;
            observed_bytes = aggregate.total_size_bytes;
            if aggregate.item_count == expected_items
                && aggregate.total_size_bytes == expected_bytes
            {
                passed = true;
                matching_volume = volume.row_id.get();
            }
        });
    }
    store.close(true);

    let out = serde_json::json!({
        "tool": "fftest",
        "probe": "index-aggregate",
        "status": if passed { "PASS" } else { "FAIL" },
        "folder": folder_name,
        "matches": matches,
        "expectedItems": expected_items,
        "expectedBytes": expected_bytes,
        "observedItems": observed_items,
        "observedBytes": observed_bytes,
        "matchingVolume": matching_volume,
    });
    println!("{out}");
    if passed { K_PROBE_PASS } else { K_PROBE_FAIL }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    volume_serial: u32,
    index_high: u32,
    index_low: u32,
}

struct WalkFrame {
    path: String,
    depth: u32,
    ancestors: Vec<FileIdentity>,
}

fn run_walk_probe(root_path: &str) -> i32 {
    const K_MAX_DEPTH: u32 = 32;
    const K_MAX_LISTED: usize = 512;

    let mut entries = 0u64;
    let mut directories = 0u64;
    let mut reparse_points = 0u64;
    let mut loop_guards = 0u64;
    let mut access_denied = 0u64;
    let mut max_depth_seen = 0u32;
    let mut root_read = false;
    let mut listed: Vec<String> = Vec::new();

    let mut work = vec![WalkFrame {
        path: root_path.to_owned(),
        depth: 0,
        ancestors: Vec::new(),
    }];

    while let Some(frame) = work.pop() {
        if frame.depth > max_depth_seen {
            max_depth_seen = frame.depth;
        }
        let mut search_path = frame.path.clone();
        if !search_path.is_empty() && !search_path.ends_with(['\\', '/']) {
            search_path.push('\\');
        }
        search_path.push('*');

        let wide_search = to_wide_null(&search_path);
        let mut find_data = WIN32_FIND_DATAW::default();
        // SAFETY: `wide_search` is NUL-terminated and `find_data` is writable.
        let handle = unsafe {
            FindFirstFileExW(
                wide_search.as_ptr(),
                FindExInfoBasic,
                (&raw mut find_data) as *mut core::ffi::c_void,
                FindExSearchNameMatch,
                std::ptr::null(),
                0,
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            // SAFETY: Thread-local `GetLastError` read.
            let error = unsafe { GetLastError() };
            if error == ERROR_ACCESS_DENIED {
                access_denied += 1;
            }
            // Only the root of an empty drive has no entries at all.
            root_read |= frame.depth == 0 && error == ERROR_FILE_NOT_FOUND;
            continue;
        }
        root_read = true;

        loop {
            let name = wide_null_to_string(&find_data.cFileName);
            if name != "." && name != ".." {
                entries += 1;
                let attrs = find_data.dwFileAttributes;
                let is_directory = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
                let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
                if is_directory {
                    directories += 1;
                }
                if is_reparse {
                    reparse_points += 1;
                }
                if listed.len() < K_MAX_LISTED {
                    let mut marker = String::with_capacity(name.len() + 2);
                    marker.push(if is_directory { 'D' } else { 'F' });
                    if is_reparse {
                        marker.push('R');
                    }
                    marker.push_str(&name);
                    listed.push(marker);
                }

                let mut child_path = frame.path.clone();
                if !child_path.is_empty() && !child_path.ends_with(['\\', '/']) {
                    child_path.push('\\');
                }
                child_path.push_str(&name);

                if is_directory && frame.depth < K_MAX_DEPTH {
                    if is_reparse {
                        let wide_child = to_wide_null(&child_path);
                        // SAFETY: Opening directory handle to inspect file ID for reparse-cycle guard.
                        let dir_handle = unsafe {
                            CreateFileW(
                                wide_child.as_ptr(),
                                FILE_READ_ATTRIBUTES,
                                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                                std::ptr::null(),
                                OPEN_EXISTING,
                                FILE_FLAG_BACKUP_SEMANTICS,
                                std::ptr::null_mut(),
                            )
                        };
                        if !dir_handle.is_null() && dir_handle != INVALID_HANDLE_VALUE {
                            let mut info = BY_HANDLE_FILE_INFORMATION::default();
                            // SAFETY: `dir_handle` is valid.
                            let got_info =
                                unsafe { GetFileInformationByHandle(dir_handle, &mut info) != 0 };
                            // SAFETY: Closing `dir_handle`.
                            unsafe {
                                let _ = CloseHandle(dir_handle);
                            }
                            if got_info {
                                let file_id = FileIdentity {
                                    volume_serial: info.dwVolumeSerialNumber,
                                    index_high: info.nFileIndexHigh,
                                    index_low: info.nFileIndexLow,
                                };
                                if frame.ancestors.contains(&file_id) {
                                    loop_guards += 1;
                                } else if frame.depth < K_MAX_DEPTH {
                                    let mut ancestors = frame.ancestors.clone();
                                    ancestors.push(file_id);
                                    work.push(WalkFrame {
                                        path: child_path,
                                        depth: frame.depth + 1,
                                        ancestors,
                                    });
                                }
                            } else {
                                loop_guards += 1;
                            }
                        }
                    } else if frame.depth < K_MAX_DEPTH {
                        work.push(WalkFrame {
                            path: child_path,
                            depth: frame.depth + 1,
                            ancestors: frame.ancestors.clone(),
                        });
                    }
                }
            }

            // SAFETY: `handle` is valid and `find_data` is writable.
            if unsafe { FindNextFileW(handle, &mut find_data) } == 0 {
                break;
            }
        }
        // SAFETY: Closing `FindFirstFileExW` handle.
        unsafe {
            FindClose(handle);
        }
    }

    let out = serde_json::json!({
        "tool": "fftest",
        "probe": "walk",
        "status": if root_read { "PASS" } else { "FAIL" },
        "root": root_path,
        "entries": entries,
        "directories": directories,
        "reparsePoints": reparse_points,
        "loopGuards": loop_guards,
        "accessDenied": access_denied,
        "maxDepth": max_depth_seen,
        "list": listed,
    });
    println!("{out}");
    if root_read {
        K_PROBE_PASS
    } else {
        K_PROBE_FAIL
    }
}

fn run_streams_probe(file_path: &str) -> i32 {
    let wide = to_wide_null(file_path);
    let mut data = Win32FindStreamData::default();
    // SAFETY: `wide` is NUL-terminated and `data` matches `WIN32_FIND_STREAM_DATA`.
    let handle = unsafe { FindFirstStreamW(wide.as_ptr(), 0, &mut data, 0) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        // SAFETY: Thread-local `GetLastError` read.
        let err = unsafe { GetLastError() };
        let out = serde_json::json!({
            "tool": "fftest",
            "probe": "streams",
            "status": "FAIL",
            "path": file_path,
            "error": err,
        });
        println!("{out}");
        return K_PROBE_FAIL;
    }

    let mut streams = Vec::new();
    loop {
        if streams.len() < K_MAX_LISTED_STREAM_PROBE {
            streams.push(wide_null_to_string(&data.stream_name));
        }
        // SAFETY: `handle` is valid and `data` is writable.
        if unsafe { FindNextStreamW(handle, &mut data) } == 0 {
            break;
        }
    }
    // SAFETY: Closing stream search handle.
    unsafe {
        FindClose(handle);
    }

    let out = serde_json::json!({
        "tool": "fftest",
        "probe": "streams",
        "status": "PASS",
        "path": file_path,
        "streams": streams,
    });
    println!("{out}");
    K_PROBE_PASS
}

fn run_handshake_impostor_probe(install_directory: &str) -> i32 {
    // SAFETY: `GetCurrentProcessId` has no preconditions.
    let pid = unsafe { GetCurrentProcessId() };
    let pipe_name = format!(r"\\.\pipe\FastFiles.Verify.Handshake.{pid}");
    let wide_pipe = to_wide_null(&pipe_name);
    // SAFETY: `wide_pipe` is NUL-terminated.
    let raw_server = unsafe {
        CreateNamedPipeW(
            wide_pipe.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            4096,
            4096,
            5000,
            std::ptr::null(),
        )
    };
    // SAFETY: `raw_server` is newly created and exclusively owned by `server`.
    let Some(server) = (unsafe { OwnedHandle::from_raw(raw_server) }) else {
        // SAFETY: Thread-local `GetLastError` read.
        let err = unsafe { GetLastError() };
        let out = serde_json::json!({
            "tool": "fftest",
            "probe": "handshake-impostor",
            "status": "FAIL",
            "error": err,
        });
        println!("{out}");
        return K_PROBE_FAIL;
    };

    let pipe_name_client = pipe_name.clone();
    let client = thread::spawn(move || {
        let wide = to_wide_null(&pipe_name_client);
        // SAFETY: `wide` is NUL-terminated.
        if unsafe { WaitNamedPipeW(wide.as_ptr(), 5000) } != 0 {
            // SAFETY: Connecting local client to test pipe.
            let raw = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    windows_sys::Win32::Foundation::GENERIC_READ
                        | windows_sys::Win32::Foundation::GENERIC_WRITE,
                    0,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                )
            };
            if !raw.is_null() && raw != INVALID_HANDLE_VALUE {
                // SAFETY: Keeping client handle alive briefly during handshake check, then closing.
                unsafe {
                    Sleep(1000);
                    let _ = CloseHandle(raw);
                }
            }
        }
    });

    let server_raw = server.as_raw();
    // SAFETY: `server_raw` is a valid synchronous named-pipe server handle.
    let connected = unsafe { ConnectNamedPipe(server_raw, std::ptr::null_mut()) } != 0;
    let connect_error = if connected {
        ERROR_SUCCESS
    } else {
        // SAFETY: Thread-local `GetLastError` read after `ConnectNamedPipe`.
        unsafe { GetLastError() }
    };
    let is_connected = connected || connect_error == ERROR_PIPE_CONNECTED;

    let mut accepted = false;
    let mut reject_reason = HandshakeRejectReason::NotAuthorizedGroup;
    if is_connected {
        match verify_client_at_handshake(server.as_handle(), Path::new(install_directory)) {
            Ok(_identity) => {
                accepted = true;
            }
            Err(reason) => {
                reject_reason = reason;
            }
        }
    }

    // SAFETY: Disconnecting server end of test pipe before dropping `server`.
    unsafe {
        let _ = DisconnectNamedPipe(server_raw);
    }
    drop(server);
    let _ = client.join();

    let rejected_as_impostor =
        is_connected && !accepted && reject_reason == HandshakeRejectReason::UnverifiedImagePath;
    let out = serde_json::json!({
        "tool": "fftest",
        "probe": "handshake-impostor",
        "status": if rejected_as_impostor { "PASS" } else { "FAIL" },
        "accepted": accepted,
        "rejectReason": reject_reason as u16,
    });
    println!("{out}");
    if rejected_as_impostor {
        K_PROBE_PASS
    } else {
        K_PROBE_FAIL
    }
}

fn print_usage() {
    eprintln!(
        "usage: fftest <privilege|token|acl <path>|mapping <name>|walk <root>|streams <file>|handshake-impostor <install-dir>|index-aggregate <db> <folder> <items> <bytes>|ntfs-observe <L> <semantics|find|usn> [...] >"
    );
}

fn main() {
    // First statement in main(): DLL search-order hardening.
    // SAFETY: `SetDefaultDllDirectories` takes only bitmask flags.
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
    ff_protocol::user_profile::enable();

    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        print_usage();
        std::process::exit(K_USAGE_ERROR);
    }

    let verb = &args[1];
    let code = if verb.eq_ignore_ascii_case("privilege") && args.len() == 2 {
        run_privilege_probe()
    } else if verb.eq_ignore_ascii_case("ntfs-observe") && args.len() >= 3 {
        ntfs_observe::run_ntfs_observe_probe(&args[2..])
    } else if verb.eq_ignore_ascii_case("token") && args.len() == 2 {
        run_token_probe()
    } else if verb.eq_ignore_ascii_case("acl") && args.len() == 3 {
        run_acl_probe(&args[2])
    } else if verb.eq_ignore_ascii_case("mapping") && args.len() == 3 {
        run_mapping_probe(&args[2])
    } else if verb.eq_ignore_ascii_case("walk") && args.len() == 3 {
        run_walk_probe(&args[2])
    } else if verb.eq_ignore_ascii_case("streams") && args.len() == 3 {
        run_streams_probe(&args[2])
    } else if verb.eq_ignore_ascii_case("handshake-impostor") && args.len() == 3 {
        run_handshake_impostor_probe(&args[2])
    } else if verb.eq_ignore_ascii_case("index-aggregate") && args.len() == 6 {
        let (Ok(expected_items), Ok(expected_bytes)) =
            (args[4].parse::<u64>(), args[5].parse::<u64>())
        else {
            print_usage();
            std::process::exit(K_USAGE_ERROR);
        };
        run_index_aggregate_probe(&args[2], &args[3], expected_items, expected_bytes)
    } else {
        print_usage();
        K_USAGE_ERROR
    };

    std::process::exit(code);
}
