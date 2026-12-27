//! COM `ITaskService` logon-triggered Scheduled Task registration and removal
//! for `FastFilesEngine.exe`.

use std::mem::ManuallyDrop;

use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, RPC_E_CHANGED_MODE, S_FALSE, VARIANT_FALSE,
    VARIANT_TRUE, WIN32_ERROR,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::TaskScheduler::{
    IExecAction, ITaskFolder, ITaskService, TASK_ACTION_EXEC, TASK_CREATE_OR_UPDATE,
    TASK_INSTANCES_IGNORE_NEW, TASK_LOGON_GROUP, TASK_RUNLEVEL_LUA, TASK_TRIGGER_LOGON,
    TaskScheduler,
};
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BSTR, VariantClear,
};
use windows_core::{BSTR, HRESULT, Interface};

use crate::identifiers::{ENGINE_TASK_FOLDER, ENGINE_TASK_NAME};
use crate::setup_result::SetupResult;

/// RAII guard for `CoInitializeEx` / `CoUninitialize`.
struct ComScope {
    owns_init: bool,
    init_hr: HRESULT,
}

impl ComScope {
    fn enter() -> Self {
        // SAFETY: Initializing COM STA on the current thread; `CoUninitialize` runs on `Drop`
        // only when this call succeeded (not on `RPC_E_CHANGED_MODE`).
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let owns_init = hr.is_ok();
        Self {
            owns_init,
            init_hr: hr,
        }
    }

    fn is_valid(&self) -> bool {
        self.init_hr.is_ok() || self.init_hr == RPC_E_CHANGED_MODE || self.init_hr == S_FALSE
    }

    fn init_hr(&self) -> HRESULT {
        self.init_hr
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.owns_init {
            // SAFETY: Paired with a successful `CoInitializeEx` on this thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// RAII wrapper around a `VT_BSTR` `VARIANT` cleared via `VariantClear`.
struct BstrVariant(VARIANT);

impl BstrVariant {
    fn new(value: &str) -> Self {
        let bstr = BSTR::from(value);
        let variant = VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                    vt: VT_BSTR,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: VARIANT_0_0_0 {
                        bstrVal: ManuallyDrop::new(bstr),
                    },
                }),
            },
        };
        Self(variant)
    }

    fn as_variant(&self) -> &VARIANT {
        &self.0
    }
}

impl Drop for BstrVariant {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an initialized `VT_BSTR` `VARIANT` owned by this guard.
        unsafe {
            let _ = VariantClear(&mut self.0);
        }
    }
}

fn from_hr(err: &windows_core::Error) -> SetupResult {
    SetupResult::failure(err.code().0 as u32)
}

fn hresult_from_win32(win32: u32) -> HRESULT {
    WIN32_ERROR(win32).to_hresult()
}

fn engine_task_folder_name() -> String {
    ENGINE_TASK_FOLDER.trim_matches('\\').to_owned()
}

fn get_or_create_fastfiles_folder(service: &ITaskService) -> Result<ITaskFolder, SetupResult> {
    // SAFETY: `service` is a connected `ITaskService`.
    let root_folder = unsafe { service.GetFolder(&BSTR::from(r"\")) }.map_err(|e| from_hr(&e))?;

    let folder_name = BSTR::from(engine_task_folder_name());
    // SAFETY: Checking if `\FastFiles` task folder already exists.
    if let Ok(existing) = unsafe { root_folder.GetFolder(&folder_name) } {
        return Ok(existing);
    }

    let empty_sddl = BstrVariant::new("");
    // SAFETY: Creating `\FastFiles` folder with default/inherited SDDL.
    match unsafe { root_folder.CreateFolder(&folder_name, empty_sddl.as_variant()) } {
        Ok(created) => Ok(created),
        Err(e) if e.code() == hresult_from_win32(ERROR_ALREADY_EXISTS.0) => {
            // SAFETY: Folder was created concurrently; fetch it.
            unsafe { root_folder.GetFolder(&folder_name) }.map_err(|e2| from_hr(&e2))
        }
        Err(e) => Err(from_hr(&e)),
    }
}

/// Registers the per-user `FastFilesEngine` Scheduled Task (logon trigger for
/// `BUILTIN\Users` (`S-1-5-32-545`), `TASK_RUNLEVEL_LUA`, `TASK_CREATE_OR_UPDATE`).
pub fn register_engine_scheduled_task(engine_path: &str) -> SetupResult {
    let com_scope = ComScope::enter();
    if !com_scope.is_valid() {
        return SetupResult::failure(com_scope.init_hr().0 as u32);
    }

    // SAFETY: COM is initialized on this thread; `TaskScheduler` is an in-proc COM class.
    let service: ITaskService =
        match unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER) } {
            Ok(svc) => svc,
            Err(e) => return from_hr(&e),
        };

    let empty = VARIANT::default();
    // SAFETY: Connecting to local Task Scheduler with `VT_EMPTY` arguments.
    if let Err(e) = unsafe { service.Connect(&empty, &empty, &empty, &empty) } {
        return from_hr(&e);
    }

    let folder = match get_or_create_fastfiles_folder(&service) {
        Ok(f) => f,
        Err(res) => return res,
    };

    // SAFETY: Creating a new blank task definition.
    let task_def = match unsafe { service.NewTask(0) } {
        Ok(d) => d,
        Err(e) => return from_hr(&e),
    };

    // Principal: least-privilege RunLevel, triggered for BUILTIN\Users (S-1-5-32-545).
    // SAFETY: `task_def` is valid.
    let principal = match unsafe { task_def.Principal() } {
        Ok(p) => p,
        Err(e) => return from_hr(&e),
    };
    // SAFETY: Configuring task principal fields.
    unsafe {
        if let Err(e) = principal.SetGroupId(&BSTR::from("S-1-5-32-545")) {
            return from_hr(&e);
        }
        if let Err(e) = principal.SetLogonType(TASK_LOGON_GROUP) {
            return from_hr(&e);
        }
        if let Err(e) = principal.SetRunLevel(TASK_RUNLEVEL_LUA) {
            return from_hr(&e);
        }
    }

    // Settings: allow on battery, no execution time limit, ignore new instances.
    // SAFETY: `task_def` is valid.
    let settings = match unsafe { task_def.Settings() } {
        Ok(s) => s,
        Err(e) => return from_hr(&e),
    };
    // SAFETY: Configuring task settings.
    unsafe {
        if let Err(e) = settings.SetStartWhenAvailable(VARIANT_TRUE) {
            return from_hr(&e);
        }
        if let Err(e) = settings.SetDisallowStartIfOnBatteries(VARIANT_FALSE) {
            return from_hr(&e);
        }
        if let Err(e) = settings.SetStopIfGoingOnBatteries(VARIANT_FALSE) {
            return from_hr(&e);
        }
        if let Err(e) = settings.SetExecutionTimeLimit(&BSTR::from("PT0S")) {
            return from_hr(&e);
        }
        if let Err(e) = settings.SetMultipleInstances(TASK_INSTANCES_IGNORE_NEW) {
            return from_hr(&e);
        }
    }

    // Trigger: logon.
    // SAFETY: `task_def` is valid.
    let triggers = match unsafe { task_def.Triggers() } {
        Ok(t) => t,
        Err(e) => return from_hr(&e),
    };
    // SAFETY: Creating logon trigger.
    if let Err(e) = unsafe { triggers.Create(TASK_TRIGGER_LOGON) } {
        return from_hr(&e);
    }

    // Action: exec `engine_path`.
    // SAFETY: `task_def` is valid.
    let actions = match unsafe { task_def.Actions() } {
        Ok(a) => a,
        Err(e) => return from_hr(&e),
    };
    // SAFETY: Creating exec action.
    let action = match unsafe { actions.Create(TASK_ACTION_EXEC) } {
        Ok(a) => a,
        Err(e) => return from_hr(&e),
    };
    let exec_action: IExecAction = match action.cast() {
        Ok(ea) => ea,
        Err(e) => return from_hr(&e),
    };
    // SAFETY: Setting executable path on `IExecAction`.
    if let Err(e) = unsafe { exec_action.SetPath(&BSTR::from(engine_path)) } {
        return from_hr(&e);
    }

    // SAFETY: Registering task definition under `\FastFiles\FastFilesEngine`.
    if let Err(e) = unsafe {
        folder.RegisterTaskDefinition(
            &BSTR::from(ENGINE_TASK_NAME),
            &task_def,
            TASK_CREATE_OR_UPDATE.0,
            &empty,
            &empty,
            TASK_LOGON_GROUP,
            &empty,
        )
    } {
        return from_hr(&e);
    }

    SetupResult::ok()
}

/// Removes the `FastFilesEngine` Scheduled Task and its `\FastFiles\` folder.
/// Not-found is treated as success.
pub fn unregister_engine_scheduled_task() -> SetupResult {
    let com_scope = ComScope::enter();
    if !com_scope.is_valid() {
        return SetupResult::failure(com_scope.init_hr().0 as u32);
    }

    // SAFETY: COM is initialized on this thread.
    let service: ITaskService =
        match unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER) } {
            Ok(svc) => svc,
            Err(e) => return from_hr(&e),
        };

    let empty = VARIANT::default();
    // SAFETY: Connecting to local Task Scheduler.
    if let Err(e) = unsafe { service.Connect(&empty, &empty, &empty, &empty) } {
        return from_hr(&e);
    }

    // SAFETY: Retrieving root folder `\`.
    let root_folder = match unsafe { service.GetFolder(&BSTR::from(r"\")) } {
        Ok(f) => f,
        Err(e) => return from_hr(&e),
    };

    let folder_name = BSTR::from(engine_task_folder_name());
    // SAFETY: Opening `\FastFiles` folder; if missing, nothing to uninstall.
    let Ok(folder) = (unsafe { root_folder.GetFolder(&folder_name) }) else {
        return SetupResult::ok();
    };

    // SAFETY: Deleting task `FastFilesEngine`.
    if let Err(e) = unsafe { folder.DeleteTask(&BSTR::from(ENGINE_TASK_NAME), 0) }
        && e.code() != hresult_from_win32(ERROR_FILE_NOT_FOUND.0)
    {
        return from_hr(&e);
    }

    // Best-effort folder cleanup.
    // SAFETY: Deleting `\FastFiles` folder if empty.
    let _ = unsafe { root_folder.DeleteFolder(&folder_name, 0) };
    SetupResult::ok()
}
