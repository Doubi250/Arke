//! One service per process. SCM callbacks never perform I/O or wait for workers.
use adp::engine::Engine;
use anyhow::{Context, Result, ensure};
use std::{
    ffi::c_void,
    path::PathBuf,
    ptr::null_mut,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicPtr, Ordering},
    },
};
use windows_sys::Win32::System::Services::*;

static ENGINE: OnceLock<Weak<Engine>> = OnceLock::new();
static HANDLE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static NAME: OnceLock<String> = OnceLock::new();

pub fn attach(pool: &Arc<Engine>) {
    let _ = ENGINE.set(Arc::downgrade(pool));
}

fn report(state: u32, error: u32) -> Result<()> {
    let pending = matches!(state, SERVICE_START_PENDING | SERVICE_STOP_PENDING);
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: error,
        dwWaitHint: if pending { 90000 } else { 0 },
        dwCheckPoint: u32::from(pending),
        ..Default::default()
    };
    // SAFETY: registration is complete and status lives throughout the synchronous update.
    ensure!(
        unsafe { SetServiceStatus(HANDLE.load(Ordering::Acquire), &status) } != 0,
        std::io::Error::last_os_error()
    );
    Ok(())
}
pub fn running() -> Result<()> {
    report(SERVICE_RUNNING, 0)
}

unsafe extern "system" fn control(
    action: u32,
    _kind: u32,
    _data: *mut c_void,
    _ctx: *mut c_void,
) -> u32 {
    match action {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            let _ = report(SERVICE_STOP_PENDING, 0);
            if let Some(pool) = ENGINE.get().and_then(Weak::upgrade) {
                pool.stop.store(true, Ordering::Release)
            }
        }
        SERVICE_CONTROL_INTERROGATE => {}
        _ => return 120,
    }
    0
}
unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
    let Some(name) = NAME.get() else { return };
    let wide: Vec<_> = name.encode_utf16().chain([0]).collect();
    // SAFETY: static callback, null context; wide is NUL-terminated.
    let handle =
        unsafe { RegisterServiceCtrlHandlerExW(wide.as_ptr(), Some(control), std::ptr::null()) };
    if handle.is_null() {
        return;
    }
    HANDLE.store(handle, Ordering::Release);
    let _ = report(SERVICE_START_PENDING, 0);
    let result = std::panic::catch_unwind(|| -> Result<()> {
        let home = PathBuf::from(std::env::var_os("ProgramData").context("missing ProgramData")?)
            .join(name);
        if let Err(e) = super::run(home.clone(), false, true) {
            std::fs::write(home.join("service-error.log"), format!("{e:#}"))?;
            return Err(e);
        }
        Ok(())
    });
    let _ = report(
        SERVICE_STOPPED,
        if matches!(result, Ok(Ok(()))) {
            0
        } else {
            1064
        },
    );
}

pub fn dispatch(name: &str) -> Result<()> {
    let _ = NAME.set(name.to_string());
    let mut wide: Vec<_> = name.encode_utf16().chain([0]).collect();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: wide.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the terminated table and service name live until the dispatcher returns.
    ensure!(
        unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } != 0,
        std::io::Error::last_os_error()
    );
    Ok(())
}
