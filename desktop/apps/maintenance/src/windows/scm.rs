//! Demand-start service. The caller can only start a fixed check and query
//! progress. No command line, path, script, URL or user token crosses the SCM.
use super::security::{Descriptor, ok, wide, wide_string};
use crate::policy::{EXE, SERVICE, valid_owner};
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::c_void,
    io, mem,
    path::Path,
    ptr,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_CALL_NOT_IMPLEMENTED, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST,
        ERROR_SERVICE_SPECIFIC_ERROR,
    },
    Security::DACL_SECURITY_INFORMATION,
    System::Services::*,
};

pub(super) struct Handle(SC_HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseServiceHandle(self.0);
        }
    }
}

fn manager(access: u32) -> Result<Handle> {
    let h = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), access) };
    if h.is_null() {
        return Err(io::Error::last_os_error()).context("打开 Windows 服务管理器");
    }
    Ok(Handle(h))
}

fn image_command(dir: &Path) -> String {
    format!(r#""{}" --service"#, dir.join(EXE).display())
}
const ACCOUNT: &str = r"NT AUTHORITY\LocalService";

pub(super) fn open(dir: &Path) -> Result<Option<Handle>> {
    let manager = manager(SC_MANAGER_CONNECT)?;
    let service = unsafe {
        OpenServiceW(
            manager.0,
            wide(SERVICE).as_ptr(),
            SERVICE_START | SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG,
        )
    };
    if service.is_null() {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) {
            return Ok(None);
        }
        return Err(err).context("读取维护状态");
    }
    let service = Handle(service);
    let mut buf = [0usize; 1024];
    let mut required = 0;
    unsafe {
        let config = buf.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
        ok(QueryServiceConfigW(
            service.0,
            config,
            mem::size_of_val(&buf) as u32,
            &mut required,
        ))?;
        let command = wide_string((*config).lpBinaryPathName)?;
        let account = wide_string((*config).lpServiceStartName)?;
        ensure!(
            command
                .to_string_lossy()
                .eq_ignore_ascii_case(&image_command(dir))
                && account.to_string_lossy().eq_ignore_ascii_case(ACCOUNT)
                && (*config).dwServiceType == SERVICE_WIN32_OWN_PROCESS
                && (*config).dwStartType == SERVICE_DEMAND_START,
            "维护服务登记信息不匹配"
        );
    }
    Ok(Some(service))
}

pub(super) fn register(dir: &Path, owner: &str) -> Result<Handle> {
    ensure!(valid_owner(owner), "无效的安装记录");
    let manager = manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    let handle = unsafe {
        CreateServiceW(
            manager.0,
            wide(SERVICE).as_ptr(),
            wide("MyPowerTools Maintenance").as_ptr(),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_DEMAND_START,
            SERVICE_ERROR_NORMAL,
            wide(image_command(dir)).as_ptr(),
            ptr::null(),
            ptr::null_mut(),
            ptr::null(),
            wide(ACCOUNT).as_ptr(),
            ptr::null(),
        )
    };
    if handle.is_null() {
        return Err(io::Error::last_os_error()).context("登记维护服务");
    }
    let service = Handle(handle);
    let setup = (|| -> Result<()> {
        // Unique SID in the LocalService process token. Never grant the shared
        // LocalService account write access to the maintenance directory.
        let sid = SERVICE_SID_INFO {
            dwServiceSidType: SERVICE_SID_TYPE_UNRESTRICTED,
        };
        unsafe {
            ok(ChangeServiceConfig2W(
                service.0,
                SERVICE_CONFIG_SERVICE_SID_INFO,
                (&sid as *const SERVICE_SID_INFO).cast(),
            ))?;
        }
        // The enrolled user is allowed to query (1|4) and request a run (16).
        // SERVICE_CHANGE_CONFIG, WRITE_DAC and DELETE stay admin-only.
        let sd = Descriptor::parse(&format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x15;;;{owner})"))?;
        unsafe {
            ok(SetServiceObjectSecurity(
                service.0,
                DACL_SECURITY_INFORMATION,
                sd.0,
            ))?;
        }
        Ok(())
    })();
    if let Err(e) = setup {
        service.undo_new();
        return Err(e);
    }
    Ok(service)
}

impl Handle {
    pub(super) fn undo_new(&self) {
        unsafe {
            DeleteService(self.0);
        }
    }
    fn status(&self) -> Result<SERVICE_STATUS> {
        let mut status = SERVICE_STATUS::default();
        unsafe {
            ok(QueryServiceStatus(self.0, &mut status))?;
        }
        Ok(status)
    }
    pub(super) fn check(&self) -> Result<()> {
        let start = Instant::now();
        loop {
            if self.status()?.dwCurrentState == SERVICE_STOPPED {
                if unsafe { StartServiceW(self.0, 0, ptr::null()) } != 0 {
                    break;
                }
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(ERROR_SERVICE_ALREADY_RUNNING as i32) {
                    return Err(err).context("启动维护检查");
                }
            }
            ensure!(start.elapsed() < Duration::from_secs(25), "维护服务繁忙");
            std::thread::sleep(Duration::from_millis(120));
        }
        loop {
            let s = self.status()?;
            if s.dwCurrentState == SERVICE_STOPPED {
                ensure!(
                    s.dwWin32ExitCode == 0 && s.dwServiceSpecificExitCode == 0,
                    "维护自检未完成 ({}/{})",
                    s.dwWin32ExitCode,
                    s.dwServiceSpecificExitCode
                );
                return Ok(());
            }
            ensure!(start.elapsed() < Duration::from_secs(60), "维护检查超时");
            std::thread::sleep(Duration::from_millis(120));
        }
    }
}

pub(super) fn dispatch() -> Result<()> {
    let mut name = wide(SERVICE);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(run),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe {
        ok(StartServiceCtrlDispatcherW(table.as_ptr()))?;
    }
    Ok(())
}

unsafe extern "system" fn control(
    code: u32,
    _kind: u32,
    _data: *mut c_void,
    _ctx: *mut c_void,
) -> u32 {
    if code == SERVICE_CONTROL_INTERROGATE {
        0
    } else {
        ERROR_CALL_NOT_IMPLEMENTED
    }
}
unsafe extern "system" fn run(argc: u32, _argv: *mut *mut u16) {
    let h = unsafe {
        RegisterServiceCtrlHandlerExW(wide(SERVICE).as_ptr(), Some(control), ptr::null_mut())
    };
    if h.is_null() {
        return;
    }
    let mut state = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: SERVICE_START_PENDING,
        dwCheckPoint: 1,
        dwWaitHint: 30000,
        ..Default::default()
    };
    unsafe {
        SetServiceStatus(h, &state);
    }
    state.dwCurrentState = SERVICE_RUNNING;
    state.dwWaitHint = 0;
    state.dwCheckPoint = 0;
    unsafe {
        SetServiceStatus(h, &state);
    }
    let result = std::panic::catch_unwind(|| -> Result<()> {
        if argc > 1 {
            bail!("本服务不接受启动参数");
        }
        super::check_and_apply()
    });
    state.dwCurrentState = SERVICE_STOPPED;
    if !matches!(result, Ok(Ok(()))) {
        state.dwWin32ExitCode = ERROR_SERVICE_SPECIFIC_ERROR;
        state.dwServiceSpecificExitCode = 1;
    }
    unsafe {
        SetServiceStatus(h, &state);
    }
}
