//! `FastFilesSetup.exe`: package-verified installer, upgrader, uninstaller, and status CLI.

use std::mem::size_of;
use std::path::{Path, PathBuf};

use ff_installer::install_steps::{
    approved_signers_for_payload, get_current_user_sam_name, query_install_status, run_install,
    run_uninstall,
};
use ff_setup::authenticode::verify_authenticode_and_get_thumbprint_at_path;
use ff_setup::group_setup::is_current_token_in_authorized_client_group;
use ff_setup::identifiers::SETUP_EXE_NAME;
use ff_setup::package_trust::{
    approved_package_signers, find_package_manifest_entry, read_authenticated_package_manifest,
    verify_package_file_at_path,
};
use ff_setup::pinned_signatures::{constant_time_thumbprint_equal, is_placeholder_thumbprint};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, DELETE, FILE_ATTRIBUTE_NORMAL, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    FILE_DISPOSITION_INFO_EX, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FileDispositionInfoEx, MOVEFILE_DELAY_UNTIL_REBOOT,
    MOVEFILE_REPLACE_EXISTING, MoveFileExW, OPEN_EXISTING, SetFileInformationByHandle,
};
use windows_sys::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcessToken, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_ProgramFiles, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, SHGetKnownFolderPath,
    ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallerCommand {
    Install,
    Upgrade,
    Uninstall,
    Status,
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn path_to_wide_null(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    p.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn get_own_path() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    let mut buf = vec![0u16; 32768];
    // SAFETY: `GetModuleFileNameW` writes up to `buf.len()` UTF-16 code units.
    let len =
        unsafe { GetModuleFileNameW(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 || (len as usize) >= buf.len() {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
}

fn is_running_elevated() -> bool {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: Opening current process token with `TOKEN_QUERY`.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0
        || token.is_null()
    {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let mut size = size_of::<TOKEN_ELEVATION>() as u32;
    // SAFETY: `token` is open with `TOKEN_QUERY` and `elevation` is writable.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&raw mut elevation) as *mut core::ffi::c_void,
            size,
            &mut size,
        )
    };
    // SAFETY: Closing token handle.
    unsafe {
        let _ = CloseHandle(token);
    }
    ok != 0 && elevation.TokenIsElevated != 0
}

fn relaunch_elevated(own_path: &Path, arguments: &str) -> i32 {
    let wide_verb = to_wide_null("runas");
    let wide_file = path_to_wide_null(own_path);
    let wide_params = to_wide_null(arguments);

    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: wide_verb.as_ptr(),
        lpFile: wide_file.as_ptr(),
        lpParameters: wide_params.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };

    // SAFETY: `info` fields point to NUL-terminated UTF-16 strings that outlive `ShellExecuteExW`.
    if unsafe { ShellExecuteExW(&mut info) } == 0 || info.hProcess.is_null() {
        return 1;
    }

    // SAFETY: `info.hProcess` is a valid process handle returned by `ShellExecuteExW`.
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
    }
    let mut exit_code = 1u32;
    // SAFETY: `info.hProcess` has exited and `exit_code` is writable.
    unsafe {
        let _ = GetExitCodeProcess(info.hProcess, &mut exit_code);
        let _ = CloseHandle(info.hProcess);
    }
    exit_code as i32
}

fn is_installed_uninstaller(own_path: &Path) -> bool {
    let mut raw_ptr: *mut u16 = std::ptr::null_mut();
    // SAFETY: `FOLDERID_ProgramFiles` is a valid GUID and `raw_ptr` is freed via `CoTaskMemFree`.
    let hr = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_ProgramFiles,
            0,
            std::ptr::null_mut(),
            &mut raw_ptr,
        )
    };
    if hr < 0 || raw_ptr.is_null() {
        return false;
    }
    let mut len = 0usize;
    // SAFETY: `SHGetKnownFolderPath` succeeded and returned a NUL-terminated UTF-16 string.
    unsafe {
        while *raw_ptr.add(len) != 0 {
            len += 1;
        }
    }
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    // SAFETY: `raw_ptr` points to `len` valid UTF-16 units.
    let program_files = unsafe {
        PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(
            raw_ptr, len,
        )))
    };
    // SAFETY: `raw_ptr` was allocated by `SHGetKnownFolderPath`.
    unsafe {
        CoTaskMemFree(raw_ptr as *mut core::ffi::c_void);
    }
    let expected = program_files.join("FastFiles").join(SETUP_EXE_NAME);
    own_path
        .to_string_lossy()
        .eq_ignore_ascii_case(&expected.to_string_lossy())
}

/// Deletes the running image, now or at the next restart through `delete_at_restart`.
fn schedule_self_deletion(own_path: &Path, delete_at_restart: &dyn Fn(&Path) -> bool) -> bool {
    let wide = path_to_wide_null(own_path);
    // SAFETY: Opening own image with `DELETE` and `FILE_FLAG_OPEN_REPARSE_POINT`.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            DELETE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if !handle.is_null() && handle != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
        let disp = FILE_DISPOSITION_INFO_EX {
            Flags: FILE_DISPOSITION_FLAG_DELETE
                | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
                | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
        };
        // SAFETY: `handle` is open with `DELETE`.
        let ok = unsafe {
            SetFileInformationByHandle(
                handle,
                FileDispositionInfoEx,
                (&raw const disp) as *const core::ffi::c_void,
                size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
            )
        } != 0;
        // SAFETY: Closing file handle.
        unsafe {
            let _ = CloseHandle(handle);
        }
        if ok {
            return true;
        }
    }

    // Windows deletes by name at the restart. Give up the name first, or a setup that is installed
    // again before then would be deleted in place of this one.
    let aside = PathBuf::from(format!(
        "{}{}",
        own_path.to_string_lossy(),
        ff_setup::package_trust::RETIRED_PROGRAM_SUFFIX
    ));
    let wide_aside = path_to_wide_null(&aside);
    // SAFETY: Both paths are NUL-terminated. A running image can be renamed.
    let renamed = unsafe {
        MoveFileExW(
            wide.as_ptr(),
            wide_aside.as_ptr(),
            MOVEFILE_REPLACE_EXISTING,
        )
    } != 0;
    delete_at_restart(if renamed { &aside } else { own_path })
}

fn delete_at_restart(path: &Path) -> bool {
    let wide = path_to_wide_null(path);
    // SAFETY: `wide` is NUL-terminated; a null target asks for deletion at the next restart.
    unsafe { MoveFileExW(wide.as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) != 0 }
}

fn verify_approved_signature_only(path: &Path) -> bool {
    let Some(actual) = verify_authenticode_and_get_thumbprint_at_path(path) else {
        return false;
    };
    let approved = approved_package_signers();
    approved.iter().any(|expected| {
        !is_placeholder_thumbprint(expected) && constant_time_thumbprint_equal(&actual, expected)
    })
}

fn verify_installer_before_elevation(own_path: &Path, require_package_manifest: bool) -> bool {
    let Some(package_root) = own_path.parent() else {
        return false;
    };
    if let Some(manifest) =
        read_authenticated_package_manifest(package_root, &approved_package_signers(), None)
    {
        if let Some(expected) = find_package_manifest_entry(&manifest, SETUP_EXE_NAME)
            && verify_package_file_at_path(
                own_path,
                expected,
                &approved_signers_for_payload(SETUP_EXE_NAME),
                None,
            )
        {
            return true;
        }
        if require_package_manifest {
            return false;
        }
    } else if require_package_manifest {
        return false;
    }

    !require_package_manifest && verify_approved_signature_only(own_path)
}

/// Tells the elevated process who started Setup; see `elevated_arguments`.
const CLIENT_USER_ARGUMENT: &str = "/user:";

/// The command, and for an install the user named by `elevated_arguments`.
fn parse_command(args: &[String]) -> Option<(InstallerCommand, Option<&str>)> {
    if args.len() <= 1 {
        return Some((InstallerCommand::Install, None));
    }
    let command = match args[1].as_str() {
        "/install" | "install" => InstallerCommand::Install,
        "/upgrade" | "upgrade" => InstallerCommand::Upgrade,
        "/uninstall" | "/uninstall-final" | "uninstall" => InstallerCommand::Uninstall,
        "/status" | "status" => InstallerCommand::Status,
        _ => return None,
    };
    match &args[2..] {
        [] => Some((command, None)),
        [user]
            if matches!(
                command,
                InstallerCommand::Install | InstallerCommand::Upgrade
            ) =>
        {
            Some((command, Some(user.strip_prefix(CLIENT_USER_ARGUMENT)?)))
        }
        _ => None,
    }
}

/// Command line of the elevated process. `client_user` is quoted because names may hold spaces;
/// account names cannot contain a quote or end in a backslash.
fn elevated_arguments(command: InstallerCommand, client_user: &str) -> String {
    match command {
        InstallerCommand::Install => format!("/install \"{CLIENT_USER_ARGUMENT}{client_user}\""),
        InstallerCommand::Upgrade => format!("/upgrade \"{CLIENT_USER_ARGUMENT}{client_user}\""),
        InstallerCommand::Uninstall => "/uninstall".to_owned(),
        InstallerCommand::Status => "/status".to_owned(),
    }
}

/// The service admits members of `FastFilesUsers`, and Windows notices a new membership only when
/// the user signs in.
fn print_sign_in_hint() {
    if !is_current_token_in_authorized_client_group() {
        println!(
            "FastFiles is installed. Sign out of Windows and in again to use the indexing service."
        );
    }
}

fn main() {
    // First statement in main(): DLL search-order hardening before any COM/shell call.
    // SAFETY: `SetDefaultDllDirectories` takes only bitmask flags.
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }

    let args: Vec<String> = std::env::args().collect();
    let Some((command, client_user)) = parse_command(&args) else {
        eprintln!(
            "usage: FastFilesSetup [install|/install|upgrade|/upgrade|uninstall|/uninstall|/uninstall-final|status|/status]"
        );
        std::process::exit(2);
    };

    if command == InstallerCommand::Status {
        let status = query_install_status();
        println!(
            "{{\"installDir\":\"{}\",\"installDirExists\":{},\"serviceRegistered\":{},\"serviceRunning\":{},\"groupPresent\":{},\"installedVersion\":{}}}",
            status.install_dir.replace('\\', "\\\\"),
            status.install_dir_exists,
            status.service_registered,
            status.service_running,
            status.group_present,
            status
                .installed_version
                .as_deref()
                .map_or_else(|| "null".to_owned(), |v| format!("\"{v}\"")),
        );
        return;
    }

    let Some(own_path) = get_own_path() else {
        std::process::exit(1);
    };

    let require_manifest = matches!(
        command,
        InstallerCommand::Install | InstallerCommand::Upgrade
    );
    if !is_running_elevated() {
        if !verify_installer_before_elevation(&own_path, require_manifest) {
            std::process::exit(1);
        }
        let own_user = get_current_user_sam_name();
        let client_user = client_user.or(own_user.as_deref());
        if require_manifest && client_user.is_none() {
            eprintln!("FastFilesSetup: could not determine the current user -- aborting");
            std::process::exit(1);
        }
        let relaunch_args = elevated_arguments(command, client_user.unwrap_or_default());
        // Initialize COM for ShellExecuteExW if needed.
        // SAFETY: Best-effort STA COM init for `ShellExecuteExW("runas")`.
        let com_hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
        let code = relaunch_elevated(&own_path, &relaunch_args);
        if com_hr >= 0 {
            // SAFETY: Paired with `CoInitializeEx` on this thread.
            unsafe {
                CoUninitialize();
            }
        }
        if code == 0 && require_manifest {
            print_sign_in_hint();
        }
        std::process::exit(code);
    }

    if !verify_installer_before_elevation(&own_path, require_manifest) {
        std::process::exit(1);
    }

    let exit_code = match command {
        InstallerCommand::Install | InstallerCommand::Upgrade => {
            let result = run_install(client_user);
            // With a client user, the process that started this one tells them.
            if result == 0 && client_user.is_none() {
                print_sign_in_hint();
            }
            result
        }
        InstallerCommand::Uninstall => {
            let result = run_uninstall(Some(&own_path));
            if result == 0
                && is_installed_uninstaller(&own_path)
                && !schedule_self_deletion(&own_path, &delete_at_restart)
            {
                1
            } else {
                result
            }
        }
        InstallerCommand::Status => 0,
    };
    std::process::exit(exit_code);
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::process::{Command, Stdio};

    use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

    use super::*;

    fn split_command_line(command_line: &str) -> Vec<String> {
        let wide = to_wide_null(command_line);
        let mut count = 0;
        // SAFETY: `wide` is NUL-terminated and `count` is writable.
        let argv = unsafe { CommandLineToArgvW(wide.as_ptr(), &mut count) };
        assert!(!argv.is_null());
        // SAFETY: `argv` holds `count` pointers to NUL-terminated strings. It is never freed.
        let argv = unsafe { std::slice::from_raw_parts(argv, count as usize) };
        argv.iter()
            .map(|&arg| {
                let mut len = 0;
                // SAFETY: Each argument is NUL-terminated.
                while unsafe { *arg.add(len) } != 0 {
                    len += 1;
                }
                // SAFETY: `len` units precede the terminator.
                String::from_utf16(unsafe { std::slice::from_raw_parts(arg, len) }).unwrap()
            })
            .collect()
    }

    #[test]
    fn the_elevated_setup_learns_who_started_it() {
        let user = "PC-1\\Zo\u{eb} van Dam";
        for command in [InstallerCommand::Install, InstallerCommand::Upgrade] {
            let line = format!("Setup.exe {}", elevated_arguments(command, user));
            assert_eq!(
                parse_command(&split_command_line(&line)),
                Some((command, Some(user)))
            );
        }
        let line = format!(
            "Setup.exe {}",
            elevated_arguments(InstallerCommand::Uninstall, user)
        );
        assert_eq!(
            parse_command(&split_command_line(&line)),
            Some((InstallerCommand::Uninstall, None))
        );

        let parse = |line: &str| parse_command(&split_command_line(line)).is_some();
        assert!(parse("Setup.exe") && parse("Setup.exe upgrade"));
        for refused in [
            "/install Jane",
            "/uninstall /user:Jane",
            "/install /user:Jane Doe",
        ] {
            assert!(!parse(&format!("Setup.exe {refused}")), "{refused}");
        }
    }

    #[test]
    fn a_setup_installed_again_before_the_restart_is_not_deleted_by_it() {
        let dir = tempfile::tempdir().unwrap();
        let setup = dir.path().join(SETUP_EXE_NAME);
        // Any program that runs for a while: a running image cannot simply be deleted.
        std::fs::copy(
            Path::new(&std::env::var("SystemRoot").unwrap()).join(r"System32\ping.exe"),
            &setup,
        )
        .unwrap();
        let mut running = Command::new(&setup)
            .args(["-n", "60", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();

        let at_restart = RefCell::new(Vec::new());
        let scheduled = schedule_self_deletion(&setup, &|path| {
            at_restart.borrow_mut().push(path.to_path_buf());
            true
        });
        let name_is_free = !setup.exists();
        running.kill().unwrap();
        running.wait().unwrap();

        assert!(scheduled);
        assert!(name_is_free);
        let at_restart = at_restart.into_inner();
        assert!(!at_restart.contains(&setup), "{at_restart:?}");
        assert!(at_restart.iter().all(|path| path.exists()));
    }
}
