//! WinFsp 可用性检测。
//!
//! 盘符挂载依赖 WinFsp 的内核驱动 + 用户态 DLL。这里只做**只读检测**，
//! 不做安装（安装要管理员，走 `ShellExecuteW("runas")` 由 CLI 侧触发）。
#![allow(unsafe_code)]

use std::mem::size_of_val;

/// WinFsp 的安装状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WinFspState {
    /// DLL 与 Launcher 服务都在：可以直接挂载。
    Ready,
    /// 文件在但服务没起来（多半是安装未完成或驱动被停用）。
    NotRunning,
    /// 没装。
    NotInstalled,
}

impl WinFspState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "就绪",
            Self::NotRunning => "已安装但未就绪",
            Self::NotInstalled => "未安装",
        }
    }

    pub fn usable(self) -> bool {
        matches!(self, Self::Ready)
    }
}

#[cfg(windows)]
pub fn detect() -> WinFspState {
    use windows_sys::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_HANDLE,
        SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS,
    };

    let Some(dll) = dll_path() else {
        return WinFspState::NotInstalled;
    };
    if !dll.is_file() {
        return WinFspState::NotInstalled;
    }

    // Launcher 服务是 WinFsp 2.x 的用户态入口，DLL 在、这个服务也在才算真正可用。
    let name = wide("winfsp.Launcher");
    let mut state = WinFspState::NotRunning;
    unsafe {
        let manager: SC_HANDLE =
            OpenSCManagerW(std::ptr::null(), std::ptr::null(), SERVICE_QUERY_STATUS);
        if !manager.is_null() {
            let service = OpenServiceW(manager, name.as_ptr(), SERVICE_QUERY_STATUS);
            if !service.is_null() {
                let mut status: SERVICE_STATUS = std::mem::zeroed();
                if QueryServiceStatus(service, &mut status) != 0
                    && status.dwCurrentState == SERVICE_RUNNING
                {
                    state = WinFspState::Ready;
                }
                CloseServiceHandle(service);
            }
            CloseServiceHandle(manager);
        }
    }
    state
}

#[cfg(not(windows))]
pub fn detect() -> WinFspState {
    WinFspState::NotInstalled
}

/// 注册表里记录的安装目录下的 `winfsp-x64.dll`。
#[cfg(windows)]
pub fn dll_path() -> Option<std::path::PathBuf> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };

    let path = wide("SOFTWARE\\WOW6432Node\\WinFsp");
    let mut key: HKEY = std::ptr::null_mut();
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &mut key) } != 0 {
        return None;
    }
    let value = wide("InstallDir");
    let mut buf = [0u16; 512];
    let mut len = size_of_val(&buf) as u32;
    let mut kind = 0u32;
    let ok = unsafe {
        RegQueryValueExW(
            key,
            value.as_ptr(),
            std::ptr::null(),
            &mut kind,
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    } == 0;
    unsafe { RegCloseKey(key) };
    if !ok {
        return None;
    }
    let text = String::from_utf16_lossy(&buf[..(len as usize / 2).saturating_sub(1)]);
    if text.is_empty() {
        return None;
    }
    Some(
        std::path::Path::new(text.trim())
            .join("bin")
            .join("winfsp-x64.dll"),
    )
}

#[cfg(not(windows))]
pub fn dll_path() -> Option<std::path::PathBuf> {
    None
}

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// 检测本身必须自洽：报告"就绪"时 DLL 路径必须真实存在。
    #[test]
    fn ready_implies_dll_exists() {
        if detect().usable() {
            let Some(dll) = dll_path() else {
                panic!("报告就绪但拿不到 DLL 路径");
            };
            assert!(dll.is_file(), "报告就绪但 {} 不存在", dll.display());
        }
    }
}
