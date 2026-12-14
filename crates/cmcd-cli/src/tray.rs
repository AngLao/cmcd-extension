//! 托盘图标（Windows）：打开管理台 / 挂载网盘 / 断开网盘 / 日志目录 / 退出。
//!
//! 这里直接调用 Win32 的 Shell_NotifyIcon，不引入 GUI 框架：
//! 托盘是本项目唯一的系统级 UI，用几百行 FFI 换掉 winit/tao 这类大依赖是值得的。
//!
//! 创建窗口、加图标这两步在调用线程上同步等待结果：拿不到图标就必须让上层知道，
//! 否则进程会安静地藏起来——没有窗口、没有图标，用户只会以为它没启动。
#![allow(unsafe_code)]

use std::mem::size_of;
use std::sync::OnceLock;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use tracing::{info, warn};

use crate::serve::TrayEvent;
use windows_sys::Win32::Foundation::{
    GetLastError, HWND, LPARAM, LRESULT, POINT, SetLastError, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
use windows_sys::Win32::UI::Shell::{
    ExtractIconExW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, HICON, IDI_APPLICATION, LoadIconW, MF_CHECKED,
    MF_SEPARATOR, MF_STRING, MSG, PostQuitMessage, RegisterClassW, SetForegroundWindow,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_APP,
    WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};

const TRAY_ID: u32 = 1;
const MENU_OPEN: usize = 1001;
const MENU_LOGS: usize = 1002;
const MENU_QUIT: usize = 1003;
const MENU_MOUNT: usize = 1004;
const MENU_UNMOUNT: usize = 1005;
const MENU_AUTOSTART: usize = 1006;
const CALLBACK_MESSAGE: u32 = WM_APP + 1;

const ERROR_CLASS_ALREADY_EXISTS: u32 = 1410;

static SENDER: OnceLock<tokio::sync::mpsc::UnboundedSender<TrayEvent>> = OnceLock::new();
static TOOLTIP: OnceLock<Vec<u16>> = OnceLock::new();
/// 托盘窗口句柄：气泡通知要用它定位图标（HWND 不是 Send，按整数存）。
static HWND_SLOT: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn notify(tx: tokio::sync::mpsc::UnboundedSender<TrayEvent>, event: TrayEvent) {
    let _ = tx.send(event);
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        CALLBACK_MESSAGE => {
            let action = lparam as u32;
            if action == WM_RBUTTONUP {
                unsafe { show_menu(hwnd) };
            } else if action == WM_LBUTTONDBLCLK
                && let Some(tx) = SENDER.get()
            {
                notify(tx.clone(), TrayEvent::OpenUi);
            }
            0
        }
        WM_COMMAND => {
            let id = wparam & 0xFFFF;
            if let Some(tx) = SENDER.get() {
                match id {
                    MENU_OPEN => notify(tx.clone(), TrayEvent::OpenUi),
                    MENU_MOUNT => notify(tx.clone(), TrayEvent::Mount),
                    MENU_UNMOUNT => notify(tx.clone(), TrayEvent::Unmount),
                    MENU_AUTOSTART => notify(tx.clone(), TrayEvent::Autostart),
                    MENU_LOGS => notify(tx.clone(), TrayEvent::OpenLogs),
                    MENU_QUIT => notify(tx.clone(), TrayEvent::Quit),
                    _ => {}
                }
            }
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn show_menu(hwnd: HWND) {
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return;
    }
    let open = wide("打开管理台");
    let mount = wide("挂载网盘");
    let unmount = wide("断开网盘");
    let autostart = wide("开机自启");
    let logs = wide("打开日志目录");
    let quit = wide("退出");
    // 勾选状态每次弹菜单现读注册表：在别处（任务管理器 → 启动）改过也能立刻反映。
    let autostart_flag = if crate::autostart::enabled() {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    unsafe {
        AppendMenuW(menu, MF_STRING, MENU_OPEN, open.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        AppendMenuW(menu, MF_STRING, MENU_MOUNT, mount.as_ptr());
        AppendMenuW(menu, MF_STRING, MENU_UNMOUNT, unmount.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        AppendMenuW(menu, autostart_flag, MENU_AUTOSTART, autostart.as_ptr());
        AppendMenuW(menu, MF_STRING, MENU_LOGS, logs.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        AppendMenuW(menu, MF_STRING, MENU_QUIT, quit.as_ptr());
    }

    let mut point = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut point) };
    // 不先抢焦点，点菜单外面时菜单不会消失（TrackPopupMenu 的老毛病）。
    unsafe { SetForegroundWindow(hwnd) };
    unsafe {
        TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            point.x,
            point.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        DestroyMenu(menu);
    }
}

/// 取 exe 自带的图标（由 build.rs 经 rc.exe 嵌入），拿不到才退回系统默认图标。
/// 用 ExtractIconExW 而不是按资源 ID 取，这样与资源编号解耦。
unsafe fn app_icon() -> HICON {
    let mut path = [0u16; 260];
    let len =
        unsafe { GetModuleFileNameW(std::ptr::null_mut(), path.as_mut_ptr(), path.len() as u32) };
    if len == 0 || len as usize >= path.len() {
        return unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) };
    }

    let mut large: HICON = std::ptr::null_mut();
    let mut small: HICON = std::ptr::null_mut();
    let extracted = unsafe { ExtractIconExW(path.as_ptr(), 0, &mut large, &mut small, 1) };
    if extracted == 0 {
        return unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) };
    }
    if !small.is_null() { small } else { large }
}

unsafe fn add_icon(hwnd: HWND, icon: HICON) -> Result<(), u32> {
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = TRAY_ID;
    data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    data.uCallbackMessage = CALLBACK_MESSAGE;
    data.hIcon = icon;
    if let Some(tip) = TOOLTIP.get() {
        for (slot, value) in data.szTip.iter_mut().zip(tip.iter()) {
            *slot = *value;
        }
    }
    // 失败时必须看 GetLastError：Shell_NotifyIcon 的返回值只有 true/false，
    // 而调用前一个 API 的错误码会残留下来，所以先清零再取。
    unsafe { SetLastError(0) };
    if unsafe { Shell_NotifyIconW(NIM_ADD, &data) } != 0 {
        Ok(())
    } else {
        Err(unsafe { GetLastError() })
    }
}

/// 托盘窗口句柄（托盘没起来时为空）。弹窗拿它当 owner，保证窗口归属本程序、能置顶。
pub fn window() -> HWND {
    HWND_SLOT.load(std::sync::atomic::Ordering::Relaxed) as HWND
}

/// 加图标可能要重试：开机自启时资源管理器（任务栏）有时比我们的进程起得晚。
unsafe fn add_icon_with_retry(hwnd: HWND) -> Result<(), String> {
    const ATTEMPTS: usize = 5;
    let icon = unsafe { app_icon() };
    let mut last_error = 0u32;
    for attempt in 0..ATTEMPTS {
        match unsafe { add_icon(hwnd, icon) } {
            Ok(()) => return Ok(()),
            Err(code) => last_error = code,
        }
        if attempt + 1 < ATTEMPTS {
            std::thread::sleep(Duration::from_millis(300));
        }
    }
    Err(format!(
        "Shell_NotifyIconW(NIM_ADD) 连续 {ATTEMPTS} 次失败（代码 {last_error}，图标句柄是否为空={}）",
        icon.is_null()
    ))
}

unsafe fn remove_icon(hwnd: HWND) {
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = TRAY_ID;
    unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
}

/// 建窗口但不显示：托盘图标只需要一个能收消息的窗口，本身不该出现在屏幕上。
unsafe fn create_window() -> Result<HWND, String> {
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let class_name = wide("CmcdExtensionTrayWindow");
    let window_name = wide("cmcd-extension");

    let mut class: WNDCLASSW = unsafe { std::mem::zeroed() };
    class.lpfnWndProc = Some(wnd_proc);
    class.hInstance = instance;
    class.hIcon = unsafe { app_icon() };
    class.lpszClassName = class_name.as_ptr();
    unsafe { SetLastError(0) };
    if unsafe { RegisterClassW(&class) } == 0 {
        let code = unsafe { GetLastError() };
        if code != ERROR_CLASS_ALREADY_EXISTS {
            return Err(format!("RegisterClassW 失败（代码 {code}）"));
        }
    }

    unsafe { SetLastError(0) };
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_name.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null_mut(),
        )
    };
    if hwnd.is_null() {
        let code = unsafe { GetLastError() };
        return Err(format!("CreateWindowExW 失败（代码 {code}）"));
    }
    Ok(hwnd)
}

/// 在独立线程里跑托盘的消息循环；事件通过 `tx` 回传。
///
/// 返回 `false` 表示图标没加上（消息循环也起不来）。调用方据此决定要不要把控制台留下，
/// 免得进程完全没有可见入口。
pub fn spawn(tooltip: &str, tx: tokio::sync::mpsc::UnboundedSender<TrayEvent>) -> bool {
    let _ = SENDER.set(tx);
    let _ = TOOLTIP.set(wide(tooltip));

    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    std::thread::spawn(move || unsafe {
        let hwnd = match create_window() {
            Ok(hwnd) => hwnd,
            Err(err) => {
                let _ = ready_tx.send(Err(err));
                return;
            }
        };
        if let Err(err) = add_icon_with_retry(hwnd) {
            let _ = ready_tx.send(Err(err));
            DestroyWindow(hwnd);
            return;
        }
        HWND_SLOT.store(hwnd as isize, std::sync::atomic::Ordering::Relaxed);
        let _ = ready_tx.send(Ok(()));

        let mut message: MSG = std::mem::zeroed();
        while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        remove_icon(hwnd);
        DestroyWindow(hwnd);
    });

    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => {
            info!(target: "cmcd::tray", "托盘图标已就绪");
            cmcd_server::runtime::note_tray(Ok(()));
            true
        }
        Ok(Err(err)) => {
            warn!(target: "cmcd::tray", "托盘创建失败：{err}");
            cmcd_server::runtime::note_tray(Err(&err));
            false
        }
        Err(RecvTimeoutError::Timeout) => {
            let err = "托盘创建超时（5 秒）";
            warn!(target: "cmcd::tray", "{err}");
            cmcd_server::runtime::note_tray(Err(err));
            false
        }
        Err(RecvTimeoutError::Disconnected) => {
            let err = "托盘线程提前退出";
            warn!(target: "cmcd::tray", "{err}");
            cmcd_server::runtime::note_tray(Err(err));
            false
        }
    }
}
