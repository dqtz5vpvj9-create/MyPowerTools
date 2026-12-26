//! Platform discovery, process enumeration, launch, and URL opening.

use crate::locator::Installation;

pub(crate) trait SystemOps {
    fn platform_name(&self) -> &'static str;
    fn launch_supported(&self) -> bool;
    fn local_settings_supported(&self) -> bool {
        self.platform_name() == "windows"
    }
    fn find_installation(&self) -> Option<Installation>;
    fn classify_install_source(&self, _executable_path: &str) -> Option<&'static str> {
        None
    }
    fn running_process_ids(&self) -> Vec<u32>;
    fn launch_executable(&self, executable_path: &str) -> anyhow::Result<()>;
    fn open_url(&self, url: &str) -> anyhow::Result<()>;
}

pub(crate) struct NativeOps;

#[cfg(windows)]
impl SystemOps for NativeOps {
    fn platform_name(&self) -> &'static str {
        "windows"
    }

    fn launch_supported(&self) -> bool {
        true
    }

    fn find_installation(&self) -> Option<Installation> {
        let registrations = windows_impl::read_registrations();
        let roots = windows_impl::search_roots();
        let known_paths = crate::locator::windows_known_paths(&roots);
        crate::locator::find_installation(
            &registrations,
            &known_paths,
            windows_impl::is_verified_executable,
            windows_impl::read_file_product_version,
        )
    }

    fn classify_install_source(&self, executable_path: &str) -> Option<&'static str> {
        let roots = windows_impl::search_roots();
        Some(crate::locator::classify_install_source(
            executable_path,
            &roots,
        ))
    }

    fn running_process_ids(&self) -> Vec<u32> {
        let mut names = vec!["AudioRelay".to_string()];
        if let Some(inst) = self.find_installation()
            && let Some(stem) = std::path::Path::new(&inst.executable_path)
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("AudioRelay"))
        {
            names.push(stem.to_string());
        }
        windows_impl::running_process_ids_any(&names)
    }

    fn launch_executable(&self, executable_path: &str) -> anyhow::Result<()> {
        if !windows_impl::is_verified_executable(executable_path) {
            anyhow::bail!("AudioRelay 可执行文件路径未通过安全校验。");
        }
        windows_impl::shell_execute(executable_path)
    }

    fn open_url(&self, url: &str) -> anyhow::Result<()> {
        if !crate::is_allowed_external_or_settings_uri(url) {
            anyhow::bail!("不允许打开未登记的链接。");
        }
        windows_impl::shell_execute(url)
    }
}

#[cfg(target_os = "macos")]
impl SystemOps for NativeOps {
    fn platform_name(&self) -> &'static str {
        "macos"
    }

    fn launch_supported(&self) -> bool {
        true
    }

    fn find_installation(&self) -> Option<Installation> {
        let known_paths = macos_impl::known_paths();
        crate::locator::find_installation(
            &[],
            &known_paths,
            |path| std::path::Path::new(path).is_file(),
            macos_impl::read_bundle_version,
        )
    }

    fn running_process_ids(&self) -> Vec<u32> {
        macos_impl::running_process_ids("AudioRelay")
    }

    fn launch_executable(&self, executable_path: &str) -> anyhow::Result<()> {
        macos_impl::launch_app(executable_path)
    }

    fn open_url(&self, url: &str) -> anyhow::Result<()> {
        macos_impl::open_url(url)
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
impl SystemOps for NativeOps {
    fn platform_name(&self) -> &'static str {
        "unsupported"
    }

    fn launch_supported(&self) -> bool {
        false
    }

    fn find_installation(&self) -> Option<Installation> {
        None
    }

    fn running_process_ids(&self) -> Vec<u32> {
        Vec::new()
    }

    fn launch_executable(&self, _executable_path: &str) -> anyhow::Result<()> {
        anyhow::bail!("AudioRelay 桌面启动当前只支持 Windows 和 macOS。")
    }

    fn open_url(&self, url: &str) -> anyhow::Result<()> {
        let status = std::process::Command::new("xdg-open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|err| anyhow::anyhow!("无法打开默认浏览器：{err}"))?;
        if !status.success() {
            anyhow::bail!("默认浏览器返回退出码 {status}。");
        }
        Ok(())
    }
}

#[cfg(windows)]
mod windows_impl {
    use crate::locator::ProductRegistration;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::ptr;

    type Handle = *mut core::ffi::c_void;
    type Hkey = isize;

    const HKEY_CURRENT_USER: Hkey = -2147483647;
    const HKEY_LOCAL_MACHINE: Hkey = -2147483646;
    const KEY_READ: u32 = 0x0002_0019;
    const KEY_WOW64_64KEY: u32 = 0x0100;
    const KEY_WOW64_32KEY: u32 = 0x0200;
    const ERROR_SUCCESS: u32 = 0;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
    const SW_SHOWNORMAL: i32 = 1;
    const UNINSTALL_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

    #[repr(C)]
    struct VsFixedFileInfo {
        dw_signature: u32,
        dw_struc_version: u32,
        dw_file_version_ms: u32,
        dw_file_version_ls: u32,
        dw_product_version_ms: u32,
        dw_product_version_ls: u32,
        dw_file_flags_mask: u32,
        dw_file_flags: u32,
        dw_file_os: u32,
        dw_file_type: u32,
        dw_file_subtype: u32,
        dw_file_date_ms: u32,
        dw_file_date_ls: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct LangCodePage {
        language: u16,
        code_page: u16,
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            options: u32,
            sam_desired: u32,
            result: *mut Hkey,
        ) -> u32;
        fn RegEnumKeyExW(
            hkey: Hkey,
            index: u32,
            name: *mut u16,
            name_len: *mut u32,
            reserved: *mut u32,
            class: *mut u16,
            class_len: *mut u32,
            last_write_time: *mut core::ffi::c_void,
        ) -> u32;
        fn RegQueryValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: *mut u32,
            value_type: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> u32;
        fn RegCloseKey(hkey: Hkey) -> u32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> Handle;
        fn Process32FirstW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: Handle, entry: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    #[link(name = "version")]
    unsafe extern "system" {
        fn GetFileVersionInfoSizeW(file_name: *const u16, handle: *mut u32) -> u32;
        fn GetFileVersionInfoW(
            file_name: *const u16,
            handle: u32,
            len: u32,
            data: *mut core::ffi::c_void,
        ) -> i32;
        fn VerQueryValueW(
            block: *const core::ffi::c_void,
            sub_block: *const u16,
            buffer: *mut *mut core::ffi::c_void,
            len: *mut u32,
        ) -> i32;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: Handle,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show_cmd: i32,
        ) -> isize;
    }

    struct KeyGuard(Hkey);

    impl Drop for KeyGuard {
        fn drop(&mut self) {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    struct HandleGuard(Handle);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn to_wide(value: &str) -> Vec<u16> {
        OsStr::new(value)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn wide_slice_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    fn query_reg_string(key: Hkey, value_name: &str) -> Option<String> {
        let name_w = to_wide(value_name);
        let mut kind = 0u32;
        let mut byte_len = 0u32;
        let status = unsafe {
            RegQueryValueExW(
                key,
                name_w.as_ptr(),
                ptr::null_mut(),
                &mut kind,
                ptr::null_mut(),
                &mut byte_len,
            )
        };
        if status != ERROR_SUCCESS || (kind != REG_SZ && kind != REG_EXPAND_SZ) || byte_len == 0 {
            return None;
        }
        let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
        let status = unsafe {
            RegQueryValueExW(
                key,
                name_w.as_ptr(),
                ptr::null_mut(),
                &mut kind,
                buf.as_mut_ptr().cast::<u8>(),
                &mut byte_len,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let value = wide_slice_to_string(&buf);
        if value.is_empty() { None } else { Some(value) }
    }

    pub(super) fn read_registrations() -> Vec<ProductRegistration> {
        let mut out = Vec::new();
        let subkey_w = to_wide(UNINSTALL_SUBKEY);
        for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            for view in [KEY_WOW64_64KEY, KEY_WOW64_32KEY] {
                let mut uninstall_key = 0isize;
                let status = unsafe {
                    RegOpenKeyExW(hive, subkey_w.as_ptr(), 0, KEY_READ | view, &mut uninstall_key)
                };
                if status != ERROR_SUCCESS {
                    continue;
                }
                let _uninstall_guard = KeyGuard(uninstall_key);

                let mut index = 0u32;
                let mut name_buf = vec![0u16; 256];
                loop {
                    let mut name_len = name_buf.len() as u32;
                    let status = unsafe {
                        RegEnumKeyExW(
                            uninstall_key,
                            index,
                            name_buf.as_mut_ptr(),
                            &mut name_len,
                            ptr::null_mut(),
                            ptr::null_mut(),
                            ptr::null_mut(),
                            ptr::null_mut(),
                        )
                    };
                    if status != ERROR_SUCCESS {
                        break;
                    }
                    index += 1;

                    let child_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
                    let child_w = to_wide(&child_name);
                    let mut product_key = 0isize;
                    let open_status = unsafe {
                        RegOpenKeyExW(
                            uninstall_key,
                            child_w.as_ptr(),
                            0,
                            KEY_READ | view,
                            &mut product_key,
                        )
                    };
                    if open_status != ERROR_SUCCESS {
                        continue;
                    }
                    let _product_guard = KeyGuard(product_key);

                    let Some(display_name) = query_reg_string(product_key, "DisplayName") else {
                        continue;
                    };
                    if !display_name.to_ascii_lowercase().contains("audiorelay") {
                        continue;
                    }
                    out.push(ProductRegistration {
                        install_location: query_reg_string(product_key, "InstallLocation"),
                        display_icon: query_reg_string(product_key, "DisplayIcon"),
                        display_version: query_reg_string(product_key, "DisplayVersion"),
                    });
                }
            }
        }
        out
    }

    pub(super) fn search_roots() -> crate::locator::WindowsSearchRoots {
        fn env_dir(name: &str) -> Option<PathBuf> {
            let value = std::env::var_os(name)?;
            if value.is_empty() {
                return None;
            }
            Some(PathBuf::from(value))
        }

        crate::locator::WindowsSearchRoots {
            exe_dir: std::env::current_exe()
                .ok()
                .and_then(|path| path.parent().map(PathBuf::from)),
            program_files: env_dir("ProgramFiles"),
            program_files_x86: env_dir("ProgramFiles(x86)"),
            local_app_data: env_dir("LOCALAPPDATA"),
            app_data: env_dir("APPDATA"),
            user_profile: env_dir("USERPROFILE"),
            scoop_dir: env_dir("SCOOP"),
        }
    }

    pub(super) fn is_verified_executable(path: &str) -> bool {
        crate::locator::is_safe_windows_audiorelay_exe(path)
            && std::path::Path::new(path).is_file()
    }

    pub(super) fn read_file_product_version(path: &str) -> Option<String> {
        let path_w = to_wide(path);
        let mut handle = 0u32;
        let size = unsafe { GetFileVersionInfoSizeW(path_w.as_ptr(), &mut handle) };
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        let ok = unsafe {
            GetFileVersionInfoW(path_w.as_ptr(), 0, size, data.as_mut_ptr().cast())
        };
        if ok == 0 {
            return None;
        }

        // First try StringFileInfo\ProductVersion via translation table.
        let trans_sub = to_wide(r"\VarFileInfo\Translation");
        let mut trans_ptr = ptr::null_mut();
        let mut trans_len = 0u32;
        let has_trans = unsafe {
            VerQueryValueW(
                data.as_ptr().cast(),
                trans_sub.as_ptr(),
                &mut trans_ptr,
                &mut trans_len,
            )
        };
        if has_trans != 0
            && !trans_ptr.is_null()
            && trans_len as usize >= core::mem::size_of::<LangCodePage>()
        {
            let pair = unsafe { ptr::read_unaligned(trans_ptr.cast::<LangCodePage>()) };
            let query = format!(
                r"\StringFileInfo\{:04x}{:04x}\ProductVersion",
                pair.language, pair.code_page
            );
            let query_w = to_wide(&query);
            let mut val_ptr = ptr::null_mut();
            let mut val_len = 0u32;
            let has_val = unsafe {
                VerQueryValueW(
                    data.as_ptr().cast(),
                    query_w.as_ptr(),
                    &mut val_ptr,
                    &mut val_len,
                )
            };
            if has_val != 0 && !val_ptr.is_null() && val_len > 0 {
                let slice =
                    unsafe { core::slice::from_raw_parts(val_ptr.cast::<u16>(), val_len as usize) };
                let text = wide_slice_to_string(slice).trim().to_string();
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }

        // Fall back to VS_FIXEDFILEINFO ProductVersion.
        let root_sub = to_wide(r"\");
        let mut fixed_ptr = ptr::null_mut();
        let mut fixed_len = 0u32;
        let has_fixed = unsafe {
            VerQueryValueW(
                data.as_ptr().cast(),
                root_sub.as_ptr(),
                &mut fixed_ptr,
                &mut fixed_len,
            )
        };
        if has_fixed != 0
            && !fixed_ptr.is_null()
            && fixed_len as usize >= core::mem::size_of::<VsFixedFileInfo>()
        {
            let info = unsafe { ptr::read_unaligned(fixed_ptr.cast::<VsFixedFileInfo>()) };
            if info.dw_signature == 0xFEEF_04BD {
                let major = (info.dw_product_version_ms >> 16) & 0xffff;
                let minor = info.dw_product_version_ms & 0xffff;
                let build = (info.dw_product_version_ls >> 16) & 0xffff;
                let rev = info.dw_product_version_ls & 0xffff;
                if rev == 0 {
                    return Some(format!("{major}.{minor}.{build}"));
                }
                return Some(format!("{major}.{minor}.{build}.{rev}"));
            }
        }

        None
    }

    pub(super) fn running_process_ids_any(process_names: &[String]) -> Vec<u32> {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Vec::new();
        }
        let _guard = HandleGuard(snapshot);

        let mut entry = ProcessEntry32W {
            dw_size: core::mem::size_of::<ProcessEntry32W>() as u32,
            cnt_usage: 0,
            th32_process_id: 0,
            th32_default_heap_id: 0,
            th32_module_id: 0,
            cnt_threads: 0,
            th32_parent_process_id: 0,
            pc_pri_class_base: 0,
            dw_flags: 0,
            sz_exe_file: [0; 260],
        };

        let mut ids = Vec::new();
        let mut ok = unsafe { Process32FirstW(snapshot, &mut entry) };
        while ok != 0 {
            let exe = wide_slice_to_string(&entry.sz_exe_file);
            let stem = exe
                .strip_suffix(".exe")
                .or_else(|| exe.strip_suffix(".EXE"))
                .unwrap_or(&exe);
            if process_names
                .iter()
                .any(|expected| stem.eq_ignore_ascii_case(expected))
            {
                ids.push(entry.th32_process_id);
            }
            ok = unsafe { Process32NextW(snapshot, &mut entry) };
        }
        ids
    }

    pub(super) fn shell_execute(target: &str) -> anyhow::Result<()> {
        let op_w = to_wide("open");
        let target_w = to_wide(target);
        let result = unsafe {
            ShellExecuteW(
                ptr::null_mut(),
                op_w.as_ptr(),
                target_w.as_ptr(),
                ptr::null(),
                ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if result <= 32 {
            anyhow::bail!("无法打开目标 '{target}'（ShellExecuteW 返回 {result}）。");
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    pub(super) fn known_paths() -> Vec<String> {
        let mut out = vec!["/Applications/AudioRelay.app/Contents/MacOS/AudioRelay".to_string()];
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            out.push(
                PathBuf::from(home)
                    .join("Applications")
                    .join("AudioRelay.app")
                    .join("Contents")
                    .join("MacOS")
                    .join("AudioRelay")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        out
    }

    pub(super) fn read_bundle_version(executable_path: &str) -> Option<String> {
        let exe = Path::new(executable_path);
        let contents = exe.parent()?.parent()?;
        let plist_path = contents.join("Info.plist");
        let xml = std::fs::read_to_string(plist_path).ok()?;
        crate::locator::parse_info_plist_version(&xml)
    }

    pub(super) fn running_process_ids(process_name: &str) -> Vec<u32> {
        const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;

        #[link(name = "proc")]
        unsafe extern "C" {
            fn proc_listallpids(buffer: *mut core::ffi::c_void, buffersize: i32) -> i32;
            fn proc_pidpath(pid: i32, buffer: *mut core::ffi::c_void, buffersize: u32) -> i32;
        }

        let estimated = unsafe { proc_listallpids(core::ptr::null_mut(), 0) };
        if estimated <= 0 {
            return Vec::new();
        }
        let capacity = (estimated as usize).saturating_add(64);
        let mut pids = vec![0i32; capacity];
        let byte_capacity = match i32::try_from(pids.len().saturating_mul(core::mem::size_of::<i32>()))
        {
            Ok(bytes) => bytes,
            Err(_) => return Vec::new(),
        };
        let actual = unsafe { proc_listallpids(pids.as_mut_ptr().cast(), byte_capacity) };
        if actual <= 0 {
            return Vec::new();
        }
        let count = (actual as usize).min(pids.len());
        let mut path_buf = vec![0u8; PROC_PIDPATHINFO_MAXSIZE];
        let mut matches = Vec::new();
        for &pid in &pids[..count] {
            if pid <= 0 {
                continue;
            }
            let len = unsafe {
                proc_pidpath(
                    pid,
                    path_buf.as_mut_ptr().cast(),
                    path_buf.len() as u32,
                )
            };
            if len <= 0 {
                continue;
            }
            let path = String::from_utf8_lossy(&path_buf[..(len as usize).min(path_buf.len())]);
            if crate::locator::matches_process_name(&path, process_name) {
                matches.push(pid as u32);
            }
        }
        matches
    }

    pub(super) fn launch_app(executable_path: &str) -> anyhow::Result<()> {
        let exe = Path::new(executable_path);
        if let Some(app_bundle) = exe
            .ancestors()
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("app"))
        {
            let status = Command::new("/usr/bin/open")
                .args(["-a"])
                .arg(app_bundle)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|err| anyhow::anyhow!("启动 AudioRelay 失败：{err}"))?;
            if !status.success() {
                anyhow::bail!("open 命令返回退出码 {status}。");
            }
            return Ok(());
        }

        Command::new(exe)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| anyhow::anyhow!("启动 AudioRelay 失败：{err}"))?;
        Ok(())
    }

    pub(super) fn open_url(url: &str) -> anyhow::Result<()> {
        let status = Command::new("/usr/bin/open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|err| anyhow::anyhow!("无法打开默认浏览器：{err}"))?;
        if !status.success() {
            anyhow::bail!("open 命令返回退出码 {status}。");
        }
        Ok(())
    }
}
