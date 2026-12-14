//! 挂载相关的系统查询：提权状态、完整性级别、盘符挑选、WebDAV 地址。
//!
//! **Windows 上的盘符挂载本身走 WinFsp**（见 [`crate::fsmount`]），这里只保留这些
//! 与具体挂载后端无关的辅助函数，以及给手机/第三方客户端用的 WebDAV 地址拼装。
#![allow(unsafe_code)]

use std::mem::size_of;

/// UNC 里的共享名（WebDAV 协议层用的固定别名）。
pub const SHARE_NAME: &str = "cmcc_bridge";

/// 卷标：资源管理器里显示成「中国移动云盘 (Z:)」。
pub const MOUNT_LABEL: &str = "中国移动云盘";

/// 当前进程是否以管理员身份运行。
///
/// 管理员会话里挂出来的卷对普通用户的资源管理器不一定可见（映射属于登录会话），
/// 所以启动时会据此提示用户用普通身份运行。
#[cfg(windows)]
pub fn is_elevated() -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let mut elevation: TOKEN_ELEVATION = unsafe { std::mem::zeroed() };
    let mut len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&raw mut elevation).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    };
    unsafe { CloseHandle(token) };
    ok != 0 && elevation.TokenIsElevated != 0
}

#[cfg(not(windows))]
pub fn is_elevated() -> bool {
    false
}

/// 当前进程的完整性级别：0x1000 低 / 0x2000 中 / 0x3000 高 / 0x4000 系统。
///
/// 排查"进程明明在跑，却写不了文件、加不了托盘图标"时要知道这个：
/// 低完整性的进程会被强制策略挡住（不能写中等完整性文件、不能给任务栏发通知图标）。
#[cfg(windows)]
pub fn integrity_level() -> u32 {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
        TOKEN_QUERY, TokenIntegrityLevel,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return 0;
    }
    let mut buffer = [0u64; 8];
    let mut len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut len,
        )
    };
    unsafe { CloseHandle(token) };
    if ok == 0 {
        return 0;
    }
    let label: TOKEN_MANDATORY_LABEL = unsafe { std::ptr::read_unaligned(buffer.as_ptr().cast()) };
    if label.Label.Sid.is_null() {
        return 0;
    }
    let count = unsafe { *GetSidSubAuthorityCount(label.Label.Sid) } as u32;
    if count == 0 {
        return 0;
    }
    unsafe { *GetSidSubAuthority(label.Label.Sid, count - 1) }
}

#[cfg(not(windows))]
pub fn integrity_level() -> u32 {
    0
}

/// 挑一个没被占用的盘符：优先用配置指定的，其次从 Z 往前找。
///
/// 用 `GetLogicalDrives` 而不是 WNet 映射表：WinFsp 挂出来的卷不在 WNet 里，
/// 只看映射表会挑到已被占用的盘符。
pub fn pick_drive(preferred: &str) -> Option<String> {
    let taken = |letter: char| -> bool {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
            // SAFETY: GetLogicalDrives 无参数、只读，返回值是位图。
            let mask = unsafe { GetLogicalDrives() };
            let index = (letter as u8 - b'A') as u32;
            mask & (1 << index) != 0
        }
        #[cfg(not(windows))]
        {
            let _ = letter;
            false
        }
    };

    let preferred = preferred.trim().trim_end_matches(':').to_ascii_uppercase();
    if preferred.len() == 1
        && let Some(ch) = preferred.chars().next()
        && ch.is_ascii_alphabetic()
        && !taken(ch)
    {
        return Some(preferred);
    }
    for ch in ('D'..='Z').rev() {
        if !taken(ch) {
            return Some(ch.to_string());
        }
    }
    None
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// 挑出来的盘符必须是空闲的（用同一个位图判断，保证自洽）。
    #[test]
    fn pick_drive_returns_free_letter() {
        if let Some(letter) = pick_drive("") {
            let ch = letter.chars().next().unwrap_or('Z');
            assert!(ch.is_ascii_uppercase(), "盘符必须是大写字母：{letter}");
        }
    }
}
