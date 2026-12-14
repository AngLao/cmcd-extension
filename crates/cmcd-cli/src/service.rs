//! Windows 侧的提权动作：主要是「安装 WinFsp」。
//!
//! 盘符挂载只走 WinFsp（用户态文件系统），它需要一次管理员安装。
//! 安装包**不随程序分发**：优先用程序目录里用户自己放好的 `winfsp-*.msi`（离线兜底），
//! 否则在用户同意后从 WinFsp 官方 Release 下载并校验钉死的那个版本。
#![allow(unsafe_code)]

use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 程序目录里手工放置的安装包（给离线机器用）。
pub fn installer_beside_exe() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    std::fs::read_dir(&dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("msi"))
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("winfsp-"))
        })
        .max()
}

/// 拿到可安装的 msi：先用程序目录里的，没有就按需下载并校验。
///
/// # Errors
/// 下载失败、哈希不符，或在异步运行时线程里调用时返回可读错误。
pub fn winfsp_msi() -> Result<PathBuf, String> {
    if let Some(local) = installer_beside_exe() {
        return Ok(local);
    }
    let dest = cmcd_core::installer::cache_path();
    cmcd_core::installer::fetch_blocking(&dest).map_err(|err| err.to_string())
}

/// 静默安装 WinFsp，等它真正可用（`winfsp.Launcher` 起来）。
///
/// # Errors
/// `msiexec` 启动失败、或安装后仍不可用时返回可读错误。
pub fn install_winfsp(msi: &Path) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb = wide("runas");
    let file = wide("msiexec.exe");
    let params = wide(&format!("/i \"{}\" /qn /norestart", msi.display()));
    // SAFETY: 参数都是以 NUL 结尾的宽字符串；UAC 由系统处理。
    let code = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if code <= 32 {
        return Err(format!("启动安装程序失败（ShellExecuteW={code}）"));
    }
    wait_ready(Duration::from_secs(180))
}

/// 等 WinFsp 变成可用状态。
fn wait_ready(timeout: Duration) -> Result<(), String> {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if cmcd_server::winfsp::detect().usable() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err("安装后 WinFsp 仍不可用（可能需要重启，或安装包被策略拦下）".to_string())
}

/// 前台问一句「要不要装 WinFsp」，同意就下载、校验、提权安装。
///
/// 用系统自己的消息框（归属托盘窗口、置顶、并闪一下任务栏按钮），避免被忽略。
pub fn ask_install_winfsp() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FLASHW_ALL, FLASHW_TIMERNOFG, FLASHWINFO, FlashWindowEx, IDYES, MB_DEFBUTTON2,
        MB_ICONERROR, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MessageBoxW,
    };

    let owner = crate::serve::tray::window();
    let text = "盘符挂载需要 WinFsp（Windows 的用户态文件系统框架），但它现在没有安装。\n\n\
                点「是」会从 WinFsp 官网下载官方安装包（约 2 MB），校验无误后请求一次管理员权限完成安装；\n\
                装好不需要重启，程序会自动把盘挂上。\n\n\
                WinFsp 版权归 Bill Zissimopoulos，许可见 NOTICE。";
    let caption = "cmcd-extension · 需要安装 WinFsp";
    let text_w = wide(text);
    let caption_w = wide(caption);

    if !owner.is_null() {
        let flash = FLASHWINFO {
            cbSize: size_of::<FLASHWINFO>() as u32,
            hwnd: owner,
            dwFlags: FLASHW_ALL | FLASHW_TIMERNOFG,
            uCount: 5,
            dwTimeout: 0,
        };
        // SAFETY: `flash` 是栈上的合法结构体，句柄有效。
        unsafe { FlashWindowEx(&flash) };
    }

    // SAFETY: 文本与标题都是以 NUL 结尾的宽字符串。
    let answer = unsafe {
        MessageBoxW(
            owner,
            text_w.as_ptr(),
            caption_w.as_ptr(),
            MB_YESNO | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST | MB_DEFBUTTON2,
        )
    };
    if answer != IDYES {
        return false;
    }

    let msi = match winfsp_msi() {
        Ok(path) => path,
        Err(err) => {
            tracing::warn!(target: "cmcd::service", "获取 WinFsp 安装包失败：{err}");
            let hint = format!(
                "没能拿到 WinFsp 安装包：\n{err}\n\n可以到 {url} 手动下载安装后重新启动本程序。",
                url = cmcd_core::installer::HOME_PAGE
            );
            let hint_w = wide(&hint);
            // SAFETY: 文本与标题都是以 NUL 结尾的宽字符串。
            unsafe {
                MessageBoxW(
                    owner,
                    hint_w.as_ptr(),
                    caption_w.as_ptr(),
                    MB_OK | MB_ICONERROR | MB_SETFOREGROUND | MB_TOPMOST,
                )
            };
            return false;
        }
    };

    match install_winfsp(&msi) {
        Ok(()) => {
            tracing::info!(target: "cmcd::service", "WinFsp 安装完成");
            true
        }
        Err(err) => {
            tracing::warn!(target: "cmcd::service", "安装 WinFsp 失败：{err}");
            false
        }
    }
}
