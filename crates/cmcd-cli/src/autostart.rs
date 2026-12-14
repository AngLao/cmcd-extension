//! 开机自启：`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下的一条值。
//!
//! 用注册表而不是启动目录的 `.lnk`：写在 HKCU 不需要管理员权限，任务管理器「启动」里
//! 能直接看到并再次禁用，也不依赖 Shell 的链接解析。
//!
//! 写入的是**本次进程的完整命令行**，不是光一个 exe 路径：便携用法（`--data-dir` /
//! `--state`）把目录挪到哪，自启就跟着用哪套数据，不会退回 `%APPDATA%` 下的默认数据。
#![allow(unsafe_code)]

#[cfg(windows)]
pub use imp::{enabled, toggle};

#[cfg(not(windows))]
pub fn enabled() -> bool {
    false
}

#[cfg(not(windows))]
pub fn toggle() -> Result<bool, String> {
    Err("仅 Windows 支持开机自启".to_string())
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Environment::GetCommandLineW;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RegCloseKey,
        RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "cmcd-extension";

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn open_key(access: u32) -> Result<HKEY, String> {
        let path = wide(RUN_KEY);
        let mut key: HKEY = std::ptr::null_mut();
        let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, access, &mut key) };
        if rc != ERROR_SUCCESS {
            return Err(format!("打开注册表 Run 键失败（代码 {rc}）"));
        }
        Ok(key)
    }

    /// 当前进程的完整命令行（含 exe 路径与所有参数）。
    fn current_command() -> Result<String, String> {
        let raw = unsafe { GetCommandLineW() };
        if raw.is_null() {
            return Err("取当前命令行失败".to_string());
        }
        let mut len = 0usize;
        while unsafe { *raw.add(len) } != 0 {
            len += 1;
        }
        Ok(String::from_utf16_lossy(unsafe {
            std::slice::from_raw_parts(raw, len)
        }))
    }

    /// 注册表里的自启命令；没有这条值返回 `None`。
    fn stored_command() -> Result<Option<String>, String> {
        let key = open_key(KEY_QUERY_VALUE)?;
        let name = wide(VALUE_NAME);
        let mut kind = 0u32;
        let mut size = 0u32;
        let rc = unsafe {
            RegQueryValueExW(
                key,
                name.as_ptr(),
                std::ptr::null(),
                &mut kind,
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if rc == ERROR_FILE_NOT_FOUND {
            unsafe { RegCloseKey(key) };
            return Ok(None);
        }
        if rc != ERROR_SUCCESS {
            unsafe { RegCloseKey(key) };
            return Err(format!("读取自启项失败（代码 {rc}）"));
        }
        let mut data = vec![0u8; size as usize];
        let rc = unsafe {
            RegQueryValueExW(
                key,
                name.as_ptr(),
                std::ptr::null(),
                &mut kind,
                data.as_mut_ptr(),
                &mut size,
            )
        };
        unsafe { RegCloseKey(key) };
        if rc != ERROR_SUCCESS {
            return Err(format!("读取自启项失败（代码 {rc}）"));
        }
        let units: Vec<u16> = data[..size as usize]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        // REG_SZ 的结尾 NUL 也在这段字节里，读回来要去掉。
        let text = String::from_utf16_lossy(&units);
        Ok(Some(text.trim_end_matches('\0').to_string()))
    }

    fn write(command: &str) -> Result<(), String> {
        let key = open_key(KEY_SET_VALUE)?;
        let name = wide(VALUE_NAME);
        let data = wide(command);
        let bytes: Vec<u8> = data.iter().flat_map(|unit| unit.to_le_bytes()).collect();
        let rc = unsafe {
            RegSetValueExW(
                key,
                name.as_ptr(),
                0,
                REG_SZ,
                bytes.as_ptr(),
                bytes.len() as u32,
            )
        };
        unsafe { RegCloseKey(key) };
        if rc != ERROR_SUCCESS {
            return Err(format!("写入自启项失败（代码 {rc}）"));
        }
        Ok(())
    }

    fn remove() -> Result<(), String> {
        let key = open_key(KEY_SET_VALUE)?;
        let name = wide(VALUE_NAME);
        let rc = unsafe { RegDeleteValueW(key, name.as_ptr()) };
        unsafe { RegCloseKey(key) };
        if rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        Err(format!("删除自启项失败（代码 {rc}）"))
    }

    /// 只有「注册表里的命令 == 本次启动命令」才算开着：
    /// exe 挪过位置、或换了数据目录，菜单就不打勾，点一下会按现在的命令重写。
    pub fn enabled() -> bool {
        match (stored_command(), current_command()) {
            (Ok(Some(stored)), Ok(current)) => stored == current,
            _ => false,
        }
    }

    /// 开关一次，返回切换后的状态。
    pub fn toggle() -> Result<bool, String> {
        if enabled() {
            remove()?;
            Ok(false)
        } else {
            write(&current_command()?)?;
            Ok(true)
        }
    }
}
