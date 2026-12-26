use crate::models::{
    InputMethodInfo, InputMethodReadOptions, InputMethodSnapshot, SwitchHotkey, SwitchHotkeys,
};
use crate::planner::InputMethodPlatform;
use crate::tip::{ParsedTipString, TipKind};
use std::collections::HashSet;

pub const COMMON_KEYBOARD_LAYOUTS: &[u32] = &[
    0x0000_0409,
    0x0000_0804,
    0x0000_0404,
    0x0000_0411,
    0x0000_0412,
    0x0000_0407,
    0x0000_040C,
    0x0000_0419,
    0x0000_0809,
    0x0000_040A,
    0x0000_0410,
];

pub fn is_non_keyboard_service(display_name: &str) -> bool {
    display_name.contains("语音识别") || display_name.contains("触摸输入")
}

pub fn should_offer(
    item: &InputMethodInfo,
    enabled_language_ids: &HashSet<u16>,
    include_all_keyboard_layouts: bool,
) -> bool {
    if item.kind == TipKind::TextService {
        return true;
    }
    include_all_keyboard_layouts
        || COMMON_KEYBOARD_LAYOUTS.contains(&item.keyboard_layout_id)
        || enabled_language_ids.contains(&item.language_id)
}

/// Merges authoritative UserProfile/SortOrder entries ahead of legacy Preload entries,
/// ignoring Preload placeholders for languages already represented authoritatively.
pub fn merge_enabled_order<'a>(
    authoritative_tips: impl IntoIterator<Item = &'a str>,
    legacy_preload_tips: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let mut ordered = Vec::new();
    let mut seen = HashSet::new();
    let mut authoritative_languages = HashSet::new();

    for tip in authoritative_tips {
        let Some(parsed) = ParsedTipString::try_parse(tip) else {
            continue;
        };
        authoritative_languages.insert(parsed.language_id);
        if seen.insert(parsed.canonical.to_ascii_uppercase()) {
            ordered.push(parsed.canonical);
        }
    }

    for tip in legacy_preload_tips {
        let Some(parsed) = ParsedTipString::try_parse(tip) else {
            continue;
        };
        if authoritative_languages.contains(&parsed.language_id) {
            continue;
        }
        if seen.insert(parsed.canonical.to_ascii_uppercase()) {
            ordered.push(parsed.canonical);
        }
    }

    ordered
}

pub fn parse_hotkey(raw: Option<&str>, fallback: SwitchHotkey) -> SwitchHotkey {
    let Some(text) = raw else {
        return fallback;
    };
    let Ok(code) = text.trim().parse::<i32>() else {
        return fallback;
    };
    SwitchHotkey::from_code(code).unwrap_or(fallback)
}

pub fn language_tag_fallback(language_id: u16) -> String {
    format!("und-x-{language_id:04x}")
}

pub fn language_name_fallback(language_id: u16) -> String {
    if language_id == 0 {
        "未知语言".to_owned()
    } else {
        format!("语言 0x{language_id:04X}")
    }
}

pub struct UnsupportedPlatform;

impl InputMethodPlatform for UnsupportedPlatform {
    fn is_supported(&self) -> bool {
        false
    }

    fn read_snapshot(
        &self,
        _options: InputMethodReadOptions,
    ) -> anyhow::Result<InputMethodSnapshot> {
        Ok(InputMethodSnapshot::unsupported())
    }

    fn enable(&self, _tip_string: &str) -> anyhow::Result<()> {
        anyhow::bail!("输入法管理器仅支持 Windows。")
    }

    fn disable(&self, _tip_string: &str) -> anyhow::Result<()> {
        anyhow::bail!("输入法管理器仅支持 Windows。")
    }

    fn write_enabled_order(&self, _enabled_tip_strings: &[String]) -> anyhow::Result<()> {
        anyhow::bail!("输入法管理器仅支持 Windows。")
    }

    fn set_default(&self, _tip_string: &str) -> anyhow::Result<()> {
        anyhow::bail!("输入法管理器仅支持 Windows。")
    }

    fn set_hotkeys(&self, _hotkeys: SwitchHotkeys) -> anyhow::Result<()> {
        anyhow::bail!("输入法管理器仅支持 Windows。")
    }

    fn notify_changed(&self) -> anyhow::Result<()> {
        anyhow::bail!("输入法管理器仅支持 Windows。")
    }
}

#[cfg(windows)]
pub mod windows {
    use super::*;
    use crate::tip::Guid;
    use std::collections::HashMap;
    use std::ffi::c_void;

    type Hkey = isize;

    const HKEY_CURRENT_USER: Hkey = -2_147_483_647;
    const HKEY_LOCAL_MACHINE: Hkey = -2_147_483_646;

    const KEY_READ: u32 = 0x0002_0019;
    const KEY_WRITE: u32 = 0x0002_0006;
    const KEY_WOW64_64KEY: u32 = 0x0100;
    const KEY_WOW64_32KEY: u32 = 0x0200;

    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    const REG_DWORD: u32 = 4;
    const REG_MULTI_SZ: u32 = 7;

    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_MORE_DATA: i32 = 234;
    const ERROR_NO_MORE_ITEMS: i32 = 259;

    const ILOT_DISABLED: u32 = 0x0000_0080;
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
    const SPI_SETLANGTOGGLE: u32 = 0x005B;
    const SPIF_UPDATEINIFILE: u32 = 0x0001;
    const WM_SETTINGCHANGE: u32 = 0x001A;
    const SMTO_ABORTIFHUNG: u32 = 0x0002;
    const HWND_BROADCAST: *mut c_void = 0xFFFF_usize as *mut c_void;

    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_ABANDONED: u32 = 0x0000_0080;

    const LOCALE_SLOCALIZEDDISPLAYNAME: u32 = 0x0000_0002;
    const LOCALE_NAME_MAX_LENGTH: usize = 85;
    const MAX_PATH_CHARS: usize = 260;

    const KEYBOARD_CATEGORY: Guid = Guid {
        d1: 0x337B_5AB2,
        d2: 0xEFBB,
        d3: 0x4C8A,
        d4: [0x9D, 0x35, 0x62, 0x10, 0x4D, 0x90, 0xC2, 0x67],
    };
    const SPEECH_CATEGORY: Guid = Guid {
        d1: 0x337B_5AB4,
        d2: 0xEFBB,
        d3: 0x4C8A,
        d4: [0x9D, 0x35, 0x62, 0x10, 0x4D, 0x90, 0xC2, 0x67],
    };
    const HANDWRITING_CATEGORY: Guid = Guid {
        d1: 0x337B_5AB5,
        d2: 0xEFBB,
        d3: 0x4C8A,
        d4: [0x9D, 0x35, 0x62, 0x10, 0x4D, 0x90, 0xC2, 0x67],
    };

    const APPLY_MUTEX_NAME: &str = r"Local\MyPowerTools.ImeManager.Apply";

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            options: u32,
            sam_desired: u32,
            result: *mut Hkey,
        ) -> i32;
        fn RegCreateKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            reserved: u32,
            class: *mut u16,
            options: u32,
            sam_desired: u32,
            security_attributes: *const c_void,
            result: *mut Hkey,
            disposition: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: Hkey) -> i32;
        fn RegEnumKeyExW(
            hkey: Hkey,
            index: u32,
            name: *mut u16,
            name_len: *mut u32,
            reserved: *mut u32,
            class: *mut u16,
            class_len: *mut u32,
            last_write_time: *mut c_void,
        ) -> i32;
        fn RegEnumValueW(
            hkey: Hkey,
            index: u32,
            value_name: *mut u16,
            value_name_len: *mut u32,
            reserved: *mut u32,
            value_type: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: *mut u32,
            value_type: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: u32,
            value_type: u32,
            data: *const u8,
            data_len: u32,
        ) -> i32;
        fn RegDeleteValueW(hkey: Hkey, value_name: *const u16) -> i32;
        fn RegDeleteTreeW(hkey: Hkey, sub_key: *const u16) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(file_name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, proc_name: *const u8) -> *mut c_void;
        fn FreeLibrary(module: *mut c_void) -> i32;
        fn GetLastError() -> u32;
        fn CreateMutexW(
            attrs: *const c_void,
            initial_owner: i32,
            name: *const u16,
        ) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn ReleaseMutex(handle: *mut c_void) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn LCIDToLocaleName(locale: u32, name: *mut u16, name_len: i32, flags: u32) -> i32;
        fn GetLocaleInfoEx(
            locale_name: *const u16,
            lc_type: u32,
            data: *mut u16,
            data_len: i32,
        ) -> i32;
    }

    #[link(name = "shlwapi")]
    unsafe extern "system" {
        fn SHLoadIndirectString(
            source: *const u16,
            out_buf: *mut u16,
            out_buf_len: u32,
            reserved: *mut *mut c_void,
        ) -> i32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SystemParametersInfoW(
            ui_action: u32,
            ui_param: u32,
            pv_param: *mut c_void,
            win_ini: u32,
        ) -> i32;
        fn SendMessageTimeoutW(
            hwnd: *mut c_void,
            msg: u32,
            wparam: usize,
            lparam: *const u16,
            flags: u32,
            timeout: u32,
            result: *mut usize,
        ) -> isize;
    }

    fn wide_str(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn wide_multi_str(items: &[String]) -> Vec<u16> {
        if items.is_empty() {
            return vec![0, 0];
        }
        let mut out = Vec::new();
        for item in items {
            out.extend(item.encode_utf16());
            out.push(0);
        }
        out.push(0);
        out
    }

    fn decode_utf16_bytes(bytes: &[u8]) -> String {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
        String::from_utf16_lossy(&units[..end])
    }

    fn decode_multi_sz_bytes(bytes: &[u8]) -> Vec<String> {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let mut result = Vec::new();
        for part in units.split(|&c| c == 0) {
            if !part.is_empty() {
                result.push(String::from_utf16_lossy(part));
            }
        }
        result
    }

    struct RegKey(Hkey);

    impl RegKey {
        fn open(root: Hkey, path: &str, access: u32) -> Option<Self> {
            let wide = wide_str(path);
            let mut key: Hkey = 0;
            let status = unsafe { RegOpenKeyExW(root, wide.as_ptr(), 0, access, &mut key) };
            (status == ERROR_SUCCESS).then_some(Self(key))
        }

        fn create(root: Hkey, path: &str) -> anyhow::Result<Self> {
            let wide = wide_str(path);
            let mut key: Hkey = 0;
            let mut disposition: u32 = 0;
            let status = unsafe {
                RegCreateKeyExW(
                    root,
                    wide.as_ptr(),
                    0,
                    std::ptr::null_mut(),
                    0,
                    KEY_READ | KEY_WRITE,
                    std::ptr::null(),
                    &mut key,
                    &mut disposition,
                )
            };
            if status != ERROR_SUCCESS {
                anyhow::bail!("无法创建注册表项 {path} (错误码 {status})。");
            }
            Ok(Self(key))
        }

        fn subkey_names(&self) -> Vec<String> {
            let mut names = Vec::new();
            let mut index = 0u32;
            let mut buf = vec![0u16; 256];
            loop {
                let mut len = buf.len() as u32;
                let status = unsafe {
                    RegEnumKeyExW(
                        self.0,
                        index,
                        buf.as_mut_ptr(),
                        &mut len,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                };
                if status == ERROR_MORE_DATA {
                    if buf.len() >= 16_384 {
                        break;
                    }
                    buf.resize(buf.len() * 2, 0);
                    continue;
                }
                if status == ERROR_NO_MORE_ITEMS || status != ERROR_SUCCESS {
                    break;
                }
                names.push(String::from_utf16_lossy(&buf[..len as usize]));
                index += 1;
            }
            names
        }

        fn value_names(&self) -> Vec<String> {
            let mut names = Vec::new();
            let mut index = 0u32;
            let mut buf = vec![0u16; 256];
            loop {
                let mut len = buf.len() as u32;
                let status = unsafe {
                    RegEnumValueW(
                        self.0,
                        index,
                        buf.as_mut_ptr(),
                        &mut len,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                };
                if status == ERROR_MORE_DATA {
                    if buf.len() >= 16_384 {
                        break;
                    }
                    buf.resize(buf.len() * 2, 0);
                    continue;
                }
                if status == ERROR_NO_MORE_ITEMS || status != ERROR_SUCCESS {
                    break;
                }
                names.push(String::from_utf16_lossy(&buf[..len as usize]));
                index += 1;
            }
            names
        }

        fn get_raw(&self, name: &str) -> Option<(u32, Vec<u8>)> {
            let wide = wide_str(name);
            let mut value_type: u32 = 0;
            let mut len: u32 = 0;
            let status = unsafe {
                RegQueryValueExW(
                    self.0,
                    wide.as_ptr(),
                    std::ptr::null_mut(),
                    &mut value_type,
                    std::ptr::null_mut(),
                    &mut len,
                )
            };
            if status != ERROR_SUCCESS {
                return None;
            }
            let mut data = vec![0u8; len as usize];
            if len > 0 {
                let status = unsafe {
                    RegQueryValueExW(
                        self.0,
                        wide.as_ptr(),
                        std::ptr::null_mut(),
                        &mut value_type,
                        data.as_mut_ptr(),
                        &mut len,
                    )
                };
                if status != ERROR_SUCCESS {
                    return None;
                }
                data.truncate(len as usize);
            }
            Some((value_type, data))
        }

        fn get_string(&self, name: &str) -> Option<String> {
            let (ty, data) = self.get_raw(name)?;
            if ty == REG_SZ || ty == REG_EXPAND_SZ {
                Some(decode_utf16_bytes(&data))
            } else if ty == REG_DWORD && data.len() >= 4 {
                let val = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                Some(val.to_string())
            } else {
                None
            }
        }

        fn get_multi_string(&self, name: &str) -> Vec<String> {
            let Some((ty, data)) = self.get_raw(name) else {
                return Vec::new();
            };
            if ty != REG_MULTI_SZ {
                return Vec::new();
            }
            decode_multi_sz_bytes(&data)
        }

        fn set_string(&self, name: &str, value: &str) -> anyhow::Result<()> {
            let wide_name = wide_str(name);
            let wide_val = wide_str(value);
            let bytes_len = (wide_val.len() * 2) as u32;
            let status = unsafe {
                RegSetValueExW(
                    self.0,
                    wide_name.as_ptr(),
                    0,
                    REG_SZ,
                    wide_val.as_ptr().cast(),
                    bytes_len,
                )
            };
            if status != ERROR_SUCCESS {
                anyhow::bail!("写入注册表字符串 {name} 失败 (错误码 {status})。");
            }
            Ok(())
        }

        fn set_multi_string(&self, name: &str, values: &[String]) -> anyhow::Result<()> {
            let wide_name = wide_str(name);
            let wide_val = wide_multi_str(values);
            let bytes_len = (wide_val.len() * 2) as u32;
            let status = unsafe {
                RegSetValueExW(
                    self.0,
                    wide_name.as_ptr(),
                    0,
                    REG_MULTI_SZ,
                    wide_val.as_ptr().cast(),
                    bytes_len,
                )
            };
            if status != ERROR_SUCCESS {
                anyhow::bail!("写入注册表多字符串 {name} 失败 (错误码 {status})。");
            }
            Ok(())
        }

        fn set_dword(&self, name: &str, value: u32) -> anyhow::Result<()> {
            let wide_name = wide_str(name);
            let bytes = value.to_le_bytes();
            let status = unsafe {
                RegSetValueExW(self.0, wide_name.as_ptr(), 0, REG_DWORD, bytes.as_ptr(), 4)
            };
            if status != ERROR_SUCCESS {
                anyhow::bail!("写入注册表数值 {name} 失败 (错误码 {status})。");
            }
            Ok(())
        }

        fn delete_value(&self, name: &str) {
            let wide_name = wide_str(name);
            let status = unsafe { RegDeleteValueW(self.0, wide_name.as_ptr()) };
            let _ = status == ERROR_FILE_NOT_FOUND;
        }

        fn clear_values(&self) {
            for name in self.value_names() {
                self.delete_value(&name);
            }
        }

        fn delete_tree(&self, sub_key: &str) {
            let wide = wide_str(sub_key);
            unsafe {
                let _ = RegDeleteTreeW(self.0, wide.as_ptr());
            }
        }
    }

    impl Drop for RegKey {
        fn drop(&mut self) {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }

    struct SafeLibrary(*mut c_void);

    impl SafeLibrary {
        fn load_input_dll() -> anyhow::Result<Self> {
            let wide = wide_str("input.dll");
            let handle = unsafe {
                LoadLibraryExW(
                    wide.as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            };
            if handle.is_null() {
                let code = unsafe { GetLastError() };
                anyhow::bail!("无法加载 System32\\input.dll (Win32 错误 {code})。");
            }
            Ok(Self(handle))
        }

        fn get_tip_fn(
            &self,
            name: &[u8],
            label: &str,
        ) -> anyhow::Result<unsafe extern "system" fn(*const u16, u32) -> i32> {
            let ptr = unsafe { GetProcAddress(self.0, name.as_ptr()) };
            if ptr.is_null() {
                let code = unsafe { GetLastError() };
                anyhow::bail!("input.dll 缺少 {label} (Win32 错误 {code})。");
            }
            Ok(unsafe {
                std::mem::transmute::<*mut c_void, unsafe extern "system" fn(*const u16, u32) -> i32>(
                    ptr,
                )
            })
        }
    }

    impl Drop for SafeLibrary {
        fn drop(&mut self) {
            unsafe {
                let _ = FreeLibrary(self.0);
            }
        }
    }

    /// Cross-process Windows mutex guarding live IME mutations, matching legacy runtime.
    pub struct NamedMutexGuard {
        handle: *mut c_void,
        owned: bool,
    }

    impl NamedMutexGuard {
        pub fn try_acquire() -> anyhow::Result<Self> {
            let wide = wide_str(APPLY_MUTEX_NAME);
            let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
            if handle.is_null() {
                let code = unsafe { GetLastError() };
                anyhow::bail!("无法创建互斥锁 (Win32 错误 {code})。");
            }
            let wait = unsafe { WaitForSingleObject(handle, 0) };
            if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
                Ok(Self {
                    handle,
                    owned: true,
                })
            } else {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                anyhow::bail!("另一个输入法设置操作正在运行。");
            }
        }
    }

    impl Drop for NamedMutexGuard {
        fn drop(&mut self) {
            unsafe {
                if self.owned {
                    let _ = ReleaseMutex(self.handle);
                }
                let _ = CloseHandle(self.handle);
            }
        }
    }

    pub struct WindowsInputMethodPlatform;

    impl WindowsInputMethodPlatform {
        fn invoke_install(tip_string: &str, flags: u32) -> anyhow::Result<()> {
            let lib = SafeLibrary::load_input_dll()?;
            let func = lib.get_tip_fn(b"InstallLayoutOrTip\0", "InstallLayoutOrTip")?;
            let wide = wide_str(tip_string);
            let ok = unsafe { func(wide.as_ptr(), flags) };
            if ok == 0 {
                let code = unsafe { GetLastError() };
                anyhow::bail!("InstallLayoutOrTip 失败：{tip_string} (Win32 错误 {code})。");
            }
            Ok(())
        }

        fn invoke_set_default(tip_string: &str) -> anyhow::Result<()> {
            let lib = SafeLibrary::load_input_dll()?;
            let func = lib.get_tip_fn(b"SetDefaultLayoutOrTip\0", "SetDefaultLayoutOrTip")?;
            let wide = wide_str(tip_string);
            let ok = unsafe { func(wide.as_ptr(), 0) };
            if ok == 0 {
                let code = unsafe { GetLastError() };
                anyhow::bail!("SetDefaultLayoutOrTip 失败：{tip_string} (Win32 错误 {code})。");
            }
            Ok(())
        }

        fn load_indirect_string(source: &str) -> Option<String> {
            let wide = wide_str(source);
            let mut buf = vec![0u16; MAX_PATH_CHARS];
            let hr = unsafe {
                SHLoadIndirectString(
                    wide.as_ptr(),
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    std::ptr::null_mut(),
                )
            };
            if hr != 0 {
                return None;
            }
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            if end == 0 {
                None
            } else {
                Some(String::from_utf16_lossy(&buf[..end]))
            }
        }

        fn read_display_name(
            indirect: Option<&str>,
            fallback: Option<&str>,
            last_resort: String,
        ) -> String {
            if let Some(ind) = indirect
                && !ind.trim().is_empty()
                && let Some(resolved) = Self::load_indirect_string(ind)
            {
                return resolved;
            }
            if let Some(fb) = fallback
                && !fb.trim().is_empty()
            {
                return fb.to_owned();
            }
            last_resort
        }

        fn lcid_to_locale_name(language_id: u16) -> Option<String> {
            if language_id == 0 {
                return None;
            }
            let mut buf = [0u16; LOCALE_NAME_MAX_LENGTH];
            let written = unsafe {
                LCIDToLocaleName(u32::from(language_id), buf.as_mut_ptr(), buf.len() as i32, 0)
            };
            if written <= 1 {
                return None;
            }
            Some(String::from_utf16_lossy(&buf[..(written as usize - 1)]))
        }

        fn language_name(language_id: u16) -> String {
            let Some(tag) = Self::lcid_to_locale_name(language_id) else {
                return language_name_fallback(language_id);
            };
            let wide_tag = wide_str(&tag);
            let mut buf = [0u16; 128];
            let written = unsafe {
                GetLocaleInfoEx(
                    wide_tag.as_ptr(),
                    LOCALE_SLOCALIZEDDISPLAYNAME,
                    buf.as_mut_ptr(),
                    buf.len() as i32,
                )
            };
            if written <= 1 {
                return language_name_fallback(language_id);
            }
            String::from_utf16_lossy(&buf[..(written as usize - 1)])
        }

        fn language_tag(language_id: u16) -> String {
            Self::lcid_to_locale_name(language_id)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| language_tag_fallback(language_id))
        }

        fn read_keyboard_layouts() -> Vec<InputMethodInfo> {
            let mut items = Vec::new();
            let Some(root) = RegKey::open(
                HKEY_LOCAL_MACHINE,
                r"SYSTEM\CurrentControlSet\Control\Keyboard Layouts",
                KEY_READ,
            ) else {
                return items;
            };
            for name in root.subkey_names() {
                let Ok(klid) = u32::from_str_radix(name.trim(), 16) else {
                    continue;
                };
                let path = format!(r"SYSTEM\CurrentControlSet\Control\Keyboard Layouts\{name}");
                let Some(layout) = RegKey::open(HKEY_LOCAL_MACHINE, &path, KEY_READ) else {
                    continue;
                };
                let display_name = Self::read_display_name(
                    layout.get_string("Layout Display Name").as_deref(),
                    layout.get_string("Layout Text").as_deref(),
                    format!("键盘布局 {}", name.to_ascii_uppercase()),
                );
                let language_id = (klid & 0xFFFF) as u16;
                items.push(InputMethodInfo {
                    tip_string: ParsedTipString::canonical_keyboard(language_id, klid),
                    language_id,
                    language_name: Self::language_name(language_id),
                    display_name,
                    kind: TipKind::KeyboardLayout,
                    is_enabled: false,
                    is_default: false,
                    processor_clsid: Guid::EMPTY,
                    profile_guid: Guid::EMPTY,
                    keyboard_layout_id: klid,
                });
            }
            items
        }

        fn read_text_services() -> Vec<InputMethodInfo> {
            let mut items = Vec::new();
            for view in [KEY_WOW64_64KEY, KEY_WOW64_32KEY] {
                let Some(tip_root) = RegKey::open(
                    HKEY_LOCAL_MACHINE,
                    r"SOFTWARE\Microsoft\CTF\TIP",
                    KEY_READ | view,
                ) else {
                    continue;
                };
                for clsid_name in tip_root.subkey_names() {
                    let Some(clsid) = Guid::parse_flex(&clsid_name) else {
                        continue;
                    };
                    let tip_path = format!(r"SOFTWARE\Microsoft\CTF\TIP\{clsid_name}");
                    let Some(tip_key) = RegKey::open(HKEY_LOCAL_MACHINE, &tip_path, KEY_READ | view)
                    else {
                        continue;
                    };
                    let category = tip_key
                        .get_string("Category")
                        .and_then(|s| Guid::parse_flex(&s))
                        .unwrap_or(Guid::EMPTY);
                    if category == SPEECH_CATEGORY || category == HANDWRITING_CATEGORY {
                        continue;
                    }
                    if !category.is_empty() && category != KEYBOARD_CATEGORY {
                        continue;
                    }
                    let lang_root_path = format!(r"{tip_path}\LanguageProfile");
                    let Some(lang_root) =
                        RegKey::open(HKEY_LOCAL_MACHINE, &lang_root_path, KEY_READ | view)
                    else {
                        continue;
                    };
                    for lang_name in lang_root.subkey_names() {
                        let Some(language_id) = ParsedTipString::try_parse_language_key(&lang_name)
                        else {
                            continue;
                        };
                        if language_id == 0 || language_id == 0xFFFF {
                            continue;
                        }
                        let lang_path = format!(r"{lang_root_path}\{lang_name}");
                        let Some(lang_key) =
                            RegKey::open(HKEY_LOCAL_MACHINE, &lang_path, KEY_READ | view)
                        else {
                            continue;
                        };
                        for profile_name in lang_key.subkey_names() {
                            let Some(profile) = Guid::parse_flex(&profile_name) else {
                                continue;
                            };
                            let profile_path = format!(r"{lang_path}\{profile_name}");
                            let profile_key =
                                RegKey::open(HKEY_LOCAL_MACHINE, &profile_path, KEY_READ | view);
                            let indirect = profile_key
                                .as_ref()
                                .and_then(|k| k.get_string("Display Description"));
                            let fallback = profile_key
                                .as_ref()
                                .and_then(|k| k.get_string("Description"));
                            let description = Self::read_display_name(
                                indirect.as_deref(),
                                fallback.as_deref(),
                                format!("文字服务 {}", clsid.to_braced_upper()),
                            );
                            if is_non_keyboard_service(&description) {
                                continue;
                            }
                            items.push(InputMethodInfo {
                                tip_string: ParsedTipString::canonical_text_service(
                                    language_id,
                                    clsid,
                                    profile,
                                ),
                                language_id,
                                language_name: Self::language_name(language_id),
                                display_name: description,
                                kind: TipKind::TextService,
                                is_enabled: false,
                                is_default: false,
                                processor_clsid: clsid,
                                profile_guid: profile,
                                keyboard_layout_id: 0,
                            });
                        }
                    }
                }
            }
            items
        }

        fn read_installed_catalog() -> HashMap<String, InputMethodInfo> {
            let mut catalog = HashMap::new();
            for item in Self::read_keyboard_layouts()
                .into_iter()
                .chain(Self::read_text_services())
            {
                catalog.insert(item.tip_string.to_ascii_uppercase(), item);
            }
            catalog
        }

        fn read_sort_order_tips() -> Vec<String> {
            let mut result = Vec::new();
            let Some(lang_root) = RegKey::open(
                HKEY_CURRENT_USER,
                r"Software\Microsoft\CTF\SortOrder\Language",
                KEY_READ,
            ) else {
                return result;
            };
            let mut index_names = lang_root.value_names();
            index_names.sort();
            for index_name in index_names {
                let lang_val = lang_root.get_string(&index_name);
                let Some(language_id) = lang_val
                    .as_deref()
                    .and_then(ParsedTipString::try_parse_language_key)
                else {
                    continue;
                };
                let asm_path =
                    format!(r"Software\Microsoft\CTF\SortOrder\AssemblyItem\0x{language_id:08X}");
                let Some(assembly) = RegKey::open(HKEY_CURRENT_USER, &asm_path, KEY_READ) else {
                    continue;
                };
                let mut item_names = assembly.value_names();
                item_names.sort();
                for item_name in item_names {
                    if let Some(raw) = assembly.get_string(&item_name)
                        && let Some(parsed) =
                            ParsedTipString::try_parse_assembly_item(language_id, &raw)
                    {
                        result.push(parsed.canonical);
                    }
                }
            }
            result
        }

        fn read_user_profile_tips(sort_order_tips: &[String]) -> Vec<String> {
            let mut result = Vec::new();
            let Some(profile) = RegKey::open(
                HKEY_CURRENT_USER,
                r"Control Panel\International\User Profile",
                KEY_READ,
            ) else {
                return result;
            };
            for language_tag in profile.get_multi_string("Languages") {
                let lang_path = format!(r"Control Panel\International\User Profile\{language_tag}");
                let Some(lang_key) = RegKey::open(HKEY_CURRENT_USER, &lang_path, KEY_READ) else {
                    continue;
                };
                let mut tips = Vec::new();
                for value_name in lang_key.value_names() {
                    if let Some(parsed) = ParsedTipString::try_parse(&value_name) {
                        tips.push(parsed.canonical);
                    }
                }
                result.extend(Self::order_by_sort_order(tips, sort_order_tips));
            }
            result
        }

        fn order_by_sort_order(tips: Vec<String>, sort_order_tips: &[String]) -> Vec<String> {
            if tips.len() <= 1 {
                return tips;
            }
            let language_id = ParsedTipString::try_parse(&tips[0])
                .map(|p| p.language_id)
                .unwrap_or(0);
            let sort: Vec<&str> = sort_order_tips
                .iter()
                .filter(|tip| {
                    ParsedTipString::try_parse(tip)
                        .is_some_and(|p| p.language_id == language_id)
                })
                .map(String::as_str)
                .collect();
            if sort.is_empty() {
                return tips;
            }
            let mut remaining: HashSet<String> =
                tips.iter().map(|t| t.to_ascii_uppercase()).collect();
            let mut ordered = Vec::new();
            for tip in sort {
                if remaining.remove(&tip.to_ascii_uppercase()) {
                    ordered.push(tip.to_owned());
                }
            }
            for tip in tips {
                if remaining.contains(&tip.to_ascii_uppercase()) {
                    ordered.push(tip);
                }
            }
            ordered
        }

        fn read_preload_tips() -> Vec<String> {
            let mut result = Vec::new();
            let Some(preload) =
                RegKey::open(HKEY_CURRENT_USER, r"Keyboard Layout\Preload", KEY_READ)
            else {
                return result;
            };
            let mut names = preload.value_names();
            names.sort_by(|a, b| match (a.parse::<u32>(), b.parse::<u32>()) {
                (Ok(la), Ok(lb)) => la.cmp(&lb).then_with(|| a.cmp(b)),
                _ => a.cmp(b),
            });
            for name in names {
                if let Some(raw) = preload.get_string(&name)
                    && let Some(canonical) = ParsedTipString::try_parse_preload_value(&raw)
                {
                    result.push(canonical);
                }
            }
            result
        }

        fn read_enabled_order() -> Vec<String> {
            let sort_order = Self::read_sort_order_tips();
            let user_profile = Self::read_user_profile_tips(&sort_order);
            let preload = Self::read_preload_tips();
            let authoritative: Vec<&str> = user_profile
                .iter()
                .chain(sort_order.iter())
                .map(String::as_str)
                .collect();
            let legacy: Vec<&str> = preload.iter().map(String::as_str).collect();
            merge_enabled_order(authoritative, legacy)
        }

        fn read_default_tip(enabled: &[String]) -> Option<String> {
            let profile = RegKey::open(
                HKEY_CURRENT_USER,
                r"Control Panel\International\User Profile",
                KEY_READ,
            );
            if let Some(override_raw) = profile.and_then(|k| k.get_string("InputMethodOverride"))
                && let Some(parsed) = ParsedTipString::try_parse(&override_raw)
                && enabled
                    .iter()
                    .any(|e| e.eq_ignore_ascii_case(&parsed.canonical))
            {
                return Some(parsed.canonical);
            }
            enabled.first().cloned()
        }

        fn read_hotkeys() -> SwitchHotkeys {
            let key = RegKey::open(HKEY_CURRENT_USER, r"Keyboard Layout\Toggle", KEY_READ);
            let language_raw = key
                .as_ref()
                .and_then(|k| k.get_string("Language Hotkey").or_else(|| k.get_string("Hotkey")));
            let layout_raw = key.as_ref().and_then(|k| k.get_string("Layout Hotkey"));
            SwitchHotkeys {
                language_hotkey: parse_hotkey(language_raw.as_deref(), SwitchHotkey::LeftAltShift),
                layout_hotkey: parse_hotkey(layout_raw.as_deref(), SwitchHotkey::CtrlShift),
            }
        }

        fn resolve_info(
            tip_string: &str,
            catalog: &HashMap<String, InputMethodInfo>,
            is_enabled: bool,
            is_default: bool,
        ) -> InputMethodInfo {
            if let Some(known) = catalog.get(&tip_string.to_ascii_uppercase()) {
                let mut info = known.clone();
                info.is_enabled = is_enabled;
                info.is_default = is_default;
                return info;
            }
            let parsed = match ParsedTipString::try_parse(tip_string) {
                Some(parsed) => parsed,
                None => {
                    return InputMethodInfo {
                        tip_string: tip_string.to_owned(),
                        language_id: 0,
                        language_name: language_name_fallback(0),
                        display_name: "未知输入法".to_owned(),
                        kind: TipKind::TextService,
                        is_enabled,
                        is_default,
                        processor_clsid: Guid::EMPTY,
                        profile_guid: Guid::EMPTY,
                        keyboard_layout_id: 0,
                    };
                }
            };
            let display_name = if parsed.kind == TipKind::TextService {
                "未知输入法"
            } else {
                "未知键盘布局"
            };
            InputMethodInfo {
                tip_string: parsed.canonical,
                language_id: parsed.language_id,
                language_name: Self::language_name(parsed.language_id),
                display_name: display_name.to_owned(),
                kind: parsed.kind,
                is_enabled,
                is_default,
                processor_clsid: parsed.processor_clsid,
                profile_guid: parsed.profile_guid,
                keyboard_layout_id: parsed.keyboard_layout_id,
            }
        }

        fn write_sort_order(enabled: &[ParsedTipString]) -> anyhow::Result<()> {
            let lang_key =
                RegKey::create(HKEY_CURRENT_USER, r"Software\Microsoft\CTF\SortOrder\Language")?;
            lang_key.clear_values();

            let mut languages = Vec::new();
            for item in enabled {
                if !languages.contains(&item.language_id) {
                    languages.push(item.language_id);
                }
            }
            for (index, &lang_id) in languages.iter().enumerate() {
                lang_key.set_string(
                    &format!("{index:08}"),
                    &ParsedTipString::sort_order_language_value(lang_id),
                )?;
            }

            let assembly_root = RegKey::create(
                HKEY_CURRENT_USER,
                r"Software\Microsoft\CTF\SortOrder\AssemblyItem",
            )?;
            for leftover in assembly_root.subkey_names() {
                assembly_root.delete_tree(&leftover);
            }

            for lang_id in languages {
                let path =
                    format!(r"Software\Microsoft\CTF\SortOrder\AssemblyItem\0x{lang_id:08X}");
                let assembly = RegKey::create(HKEY_CURRENT_USER, &path)?;
                assembly.clear_values();
                let mut index = 0usize;
                for item in enabled.iter().filter(|item| item.language_id == lang_id) {
                    assembly.set_string(&format!("{index:08}"), &item.to_assembly_item_value())?;
                    index += 1;
                }
            }
            Ok(())
        }

        fn write_user_profile(enabled: &[ParsedTipString]) -> anyhow::Result<()> {
            let profile =
                RegKey::create(HKEY_CURRENT_USER, r"Control Panel\International\User Profile")?;
            let mut existing_tags: HashMap<u16, String> = HashMap::new();
            for name in profile.subkey_names() {
                let path = format!(r"Control Panel\International\User Profile\{name}");
                let Some(existing) = RegKey::open(HKEY_CURRENT_USER, &path, KEY_READ) else {
                    continue;
                };
                for value_name in existing.value_names() {
                    if let Some(parsed) = ParsedTipString::try_parse(&value_name) {
                        existing_tags
                            .entry(parsed.language_id)
                            .or_insert_with(|| name.clone());
                    }
                }
            }

            let mut language_tags = Vec::new();
            let mut seen_languages = HashSet::new();
            let mut ordered_languages = Vec::new();
            for item in enabled {
                if seen_languages.insert(item.language_id) {
                    let tag = existing_tags
                        .get(&item.language_id)
                        .cloned()
                        .unwrap_or_else(|| Self::language_tag(item.language_id));
                    language_tags.push(tag);
                    ordered_languages.push(item.language_id);
                }
            }
            profile.set_multi_string("Languages", &language_tags)?;

            for lang_id in ordered_languages {
                let tag = existing_tags
                    .get(&lang_id)
                    .cloned()
                    .unwrap_or_else(|| Self::language_tag(lang_id));
                let path = format!(r"Control Panel\International\User Profile\{tag}");
                let lang_key = RegKey::create(HKEY_CURRENT_USER, &path)?;
                for value_name in lang_key.value_names() {
                    if ParsedTipString::try_parse(&value_name).is_some() {
                        lang_key.delete_value(&value_name);
                    }
                }
                lang_key.set_string("CachedLanguageName", &Self::language_name(lang_id))?;
                for item in enabled.iter().filter(|item| item.language_id == lang_id) {
                    lang_key.set_dword(&item.canonical, 1)?;
                }
            }
            Ok(())
        }

        fn write_preload(enabled: &[ParsedTipString]) -> anyhow::Result<()> {
            let preload = RegKey::create(HKEY_CURRENT_USER, r"Keyboard Layout\Preload")?;
            preload.clear_values();
            for (index, item) in enabled.iter().enumerate() {
                preload.set_string(&(index + 1).to_string(), &item.preload_value())?;
            }
            Ok(())
        }
    }

    impl InputMethodPlatform for WindowsInputMethodPlatform {
        fn is_supported(&self) -> bool {
            true
        }

        fn read_snapshot(
            &self,
            options: InputMethodReadOptions,
        ) -> anyhow::Result<InputMethodSnapshot> {
            let catalog = Self::read_installed_catalog();
            let enabled_order = Self::read_enabled_order();
            let mut default_tip = Self::read_default_tip(&enabled_order);
            let enabled_language_ids: HashSet<u16> = enabled_order
                .iter()
                .filter_map(|tip| ParsedTipString::try_parse(tip).map(|p| p.language_id))
                .filter(|&lang| lang != 0)
                .collect();

            let mut enabled = Vec::new();
            let mut seen = HashSet::new();
            for tip in &enabled_order {
                if !seen.insert(tip.to_ascii_uppercase()) {
                    continue;
                }
                enabled.push(Self::resolve_info(tip, &catalog, true, false));
            }

            if !enabled.is_empty()
                && default_tip
                    .as_deref()
                    .is_none_or(|d| !seen.contains(&d.to_ascii_uppercase()))
            {
                default_tip = Some(enabled[0].tip_string.clone());
            }

            if let Some(ref def) = default_tip {
                for item in &mut enabled {
                    item.is_default = item.tip_string.eq_ignore_ascii_case(def);
                }
            }

            let mut available: Vec<InputMethodInfo> = catalog
                .values()
                .filter(|item| !seen.contains(&item.tip_string.to_ascii_uppercase()))
                .filter(|item| {
                    should_offer(
                        item,
                        &enabled_language_ids,
                        options.include_all_keyboard_layouts,
                    )
                })
                .cloned()
                .map(|mut item| {
                    item.is_enabled = false;
                    item.is_default = false;
                    item
                })
                .collect();
            available.sort_by(|a, b| {
                a.language_name
                    .to_lowercase()
                    .cmp(&b.language_name.to_lowercase())
                    .then_with(|| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()))
            });

            Ok(InputMethodSnapshot {
                platform: "windows".to_owned(),
                enabled,
                available,
                default_tip_string: default_tip,
                hotkeys: Self::read_hotkeys(),
                win_space_maps_to_shift: false,
            })
        }

        fn enable(&self, tip_string: &str) -> anyhow::Result<()> {
            let canonical =
                ParsedTipString::require_canonical(tip_string).map_err(|m| anyhow::anyhow!(m))?;
            Self::invoke_install(&canonical, 0)
        }

        fn disable(&self, tip_string: &str) -> anyhow::Result<()> {
            let canonical =
                ParsedTipString::require_canonical(tip_string).map_err(|m| anyhow::anyhow!(m))?;
            Self::invoke_install(&canonical, ILOT_DISABLED)
        }

        fn write_enabled_order(&self, enabled_tip_strings: &[String]) -> anyhow::Result<()> {
            let mut parsed = Vec::with_capacity(enabled_tip_strings.len());
            for tip in enabled_tip_strings {
                let value = ParsedTipString::try_parse(tip)
                    .ok_or_else(|| anyhow::anyhow!("不是有效的输入法标识：{tip}"))?;
                parsed.push(value);
            }
            Self::write_sort_order(&parsed)?;
            Self::write_user_profile(&parsed)?;
            Self::write_preload(&parsed)?;
            Ok(())
        }

        fn set_default(&self, tip_string: &str) -> anyhow::Result<()> {
            let canonical =
                ParsedTipString::require_canonical(tip_string).map_err(|m| anyhow::anyhow!(m))?;
            Self::invoke_set_default(&canonical)?;
            let profile =
                RegKey::create(HKEY_CURRENT_USER, r"Control Panel\International\User Profile")?;
            profile.set_string("InputMethodOverride", &canonical)?;
            Ok(())
        }

        fn set_hotkeys(&self, hotkeys: SwitchHotkeys) -> anyhow::Result<()> {
            let key = RegKey::create(HKEY_CURRENT_USER, r"Keyboard Layout\Toggle")?;
            key.set_string("Language Hotkey", &hotkeys.language_hotkey.as_code().to_string())?;
            key.set_string("Layout Hotkey", &hotkeys.layout_hotkey.as_code().to_string())?;
            key.set_string("Hotkey", &hotkeys.language_hotkey.as_code().to_string())?;
            Ok(())
        }

        fn notify_changed(&self) -> anyhow::Result<()> {
            let ok = unsafe {
                SystemParametersInfoW(SPI_SETLANGTOGGLE, 0, std::ptr::null_mut(), SPIF_UPDATEINIFILE)
            };
            if ok == 0 {
                let code = unsafe { GetLastError() };
                anyhow::bail!("无法重新加载 Windows 输入法切换设置 (Win32 错误 {code})。");
            }
            let intl = wide_str("intl");
            let mut result: usize = 0;
            unsafe {
                let _ = SendMessageTimeoutW(
                    HWND_BROADCAST,
                    WM_SETTINGCHANGE,
                    0,
                    intl.as_ptr(),
                    SMTO_ABORTIFHUNG,
                    100,
                    &mut result,
                );
            }
            Ok(())
        }
    }
}
