//! 单进程：起网关（WebDAV + 管理台）、单实例互斥、托盘图标、自动开浏览器。
//!
//! unsafe 只用于 Win32 调用（单实例互斥、打开浏览器），集中在本文件与 tray.rs。
#![allow(unsafe_code)]

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use cmcd_server::{ServeOptions, serve};

/// 托盘菜单动作。
#[derive(Debug, Clone, Copy)]
pub enum TrayEvent {
    OpenUi,
    OpenLogs,
    Mount,
    Unmount,

    Autostart,
    Quit,
}

/// `cmcd-extension` 不带子命令时的行为，等价于 `cmcd-extension serve`。
#[derive(clap::Args, Debug, Default)]
pub struct ServeArgs {
    /// 数据目录（config.json / spool / logs）；默认 %APPDATA%\cmcd-extension
    #[arg(long, env = "CMCD_DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// 登录态文件；默认 <数据目录>\state.json
    #[arg(long, env = "CMCD_STATE")]
    pub state: Option<PathBuf>,

    /// 绑定地址，默认取 config.json（127.0.0.1）
    #[arg(long)]
    pub bind: Option<String>,

    /// 端口，默认取 config.json（34852）
    #[arg(long)]
    pub port: Option<u16>,

    /// 打印调试日志
    #[arg(long)]
    pub verbose: bool,

    /// 启动后不打开浏览器
    #[arg(long)]
    pub no_browser: bool,

    /// 不显示托盘图标
    #[arg(long)]
    pub no_tray: bool,
}

pub fn data_dir_default() -> PathBuf {
    match std::env::var_os("APPDATA") {
        Some(appdata) => PathBuf::from(appdata).join("cmcd-extension"),
        None => PathBuf::from("."),
    }
}

/// 旧版（程序名 `yunbridge`）留下的 `%APPDATA%\yunbridge` 与密钥库条目，首次启动时并到新名下。
///
/// 只搬一次；失败不阻断启动（最坏是重新扫一次码）。
pub fn adopt_legacy_profile(target: &Path) -> Vec<String> {
    let Some(appdata) = std::env::var_os("APPDATA") else {
        return Vec::new();
    };
    cmcd_core::migrate::from_legacy(Path::new(&appdata), target)
}

/// 旧版便携包把配置放在 exe 同目录的 `data\`。现在统一用 `%APPDATA%\cmcd-extension`，
/// 所以首次启动时把旧位置的文件搬过来一次，避免用户"升级后突然变成未登录、配置全丢"。
/// 只在目标位置还没有 config.json 时做，做完不再看旧目录。
fn migrate_legacy_data_dir(target: &Path) -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let legacy = exe.parent()?.join("data");
    if !legacy.join("config.json").is_file() || target.join("config.json").is_file() {
        return None;
    }
    std::fs::create_dir_all(target).ok()?;
    let mut moved = Vec::new();
    for name in ["config.json", "state.json"] {
        let from = legacy.join(name);
        if from.is_file() && std::fs::copy(&from, target.join(name)).is_ok() {
            moved.push(name);
        }
    }
    (!moved.is_empty()).then(|| {
        format!(
            "已把旧便携目录 {} 的 {} 迁到 {}",
            legacy.display(),
            moved.join("、"),
            target.display()
        )
    })
}

/// 单实例：已有进程在跑时返回 `None`，调用方应打开已有实例的页面然后退出。
#[cfg(windows)]
fn acquire_single_instance() -> Option<*mut std::ffi::c_void> {
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, SetLastError};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = "Global\\cmcd-extension-single-instance"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // CreateMutexW 只在出错/已存在时设置 last error，必须先清零，否则会读到上一个 API 的残留值。
    unsafe { SetLastError(0) };
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        return None;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        None
    } else {
        Some(handle)
    }
}

#[cfg(not(windows))]
fn acquire_single_instance() -> Option<*mut std::ffi::c_void> {
    Some(std::ptr::null_mut())
}

fn open_url(url: &str) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        let op: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        let target: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = url;
    }
}

fn open_dir(dir: &Path) {
    open_url(&dir.to_string_lossy());
}

/// 降权重启的守卫文件：写在数据目录里，表明「刚才为降权重启过一次」。
const RELAUNCH_GUARD: &str = ".relaunch";
/// 守卫有效期：资源管理器拉起子进程一般不到 2 秒，超出这个窗口的守卫当残留忽略。
const RELAUNCH_GUARD_TTL_MS: u64 = 20_000;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// 读出并删掉守卫，返回原进程 PID —— 有值说明**本进程就是那次降权重启的产物**。
/// 这个判断是防死循环的关键：没有它，提权启动 → 重启 → 仍是提权 → 再重启……
fn take_relaunch_guard(data_dir: &Path) -> Option<u32> {
    let path = data_dir.join(RELAUNCH_GUARD);
    let text = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let at = value
        .get("at")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if now_ms().saturating_sub(at) > RELAUNCH_GUARD_TTL_MS {
        return None;
    }
    value
        .get("pid")
        .and_then(serde_json::Value::as_u64)
        .map(|pid| pid as u32)
}

/// 让资源管理器代劳启动自己，把身份降回「当前用户同级」。
///
/// 提权进程直接 CreateProcess 出来的子进程仍是提权的；只有让跑在用户会话里的
/// explorer.exe 去拉起脚本/程序，新进程才拿得到那个普通令牌。这也意味着
/// 启动方式（右键以管理员运行、从管理员终端启动、快捷方式勾了「以管理员身份运行」、
/// 计划任务勾了「使用最高权限」）都不再影响结果。
fn relaunch_unelevated(data_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(data_dir).map_err(|err| format!("建数据目录失败：{err}"))?;
    let guard = format!("{{\"at\":{},\"pid\":{}}}", now_ms(), std::process::id());
    std::fs::write(data_dir.join(RELAUNCH_GUARD), guard)
        .map_err(|err| format!("写降权标志失败：{err}"))?;
    let exe = std::env::current_exe().map_err(|err| format!("取自身路径失败：{err}"))?;
    std::process::Command::new("explorer.exe")
        .arg(&exe)
        .spawn()
        .map(|_| ())
        .map_err(|err| {
            let _ = std::fs::remove_file(data_dir.join(RELAUNCH_GUARD));
            format!("调用资源管理器失败：{err}")
        })
}

pub async fn run(args: ServeArgs) -> anyhow::Result<()> {
    // 数据目录固定是用户默认配置位置（%APPDATA%\cmcd-extension）：配置、日志、设备指纹都在那里，
    // exe 旁边不再需要 data\ 目录。只有显式给 --data-dir / CMCD_DATA_DIR 才换地方。
    // 上次下载的新版本：先换上并重启自己，避免"更新了却一直跑旧进程"。
    if let Some(note) = cmcd_server::update::apply_pending() {
        println!("{note}");
        return Ok(());
    }

    let data_dir = args.data_dir.clone().unwrap_or_else(data_dir_default);
    let migration = migrate_legacy_data_dir(&data_dir);
    let adopted = adopt_legacy_profile(&data_dir);
    let state_path = args
        .state
        .clone()
        .unwrap_or_else(|| data_dir.join("state.json"));
    let state_explicit = args.state.is_some();

    // 打开浏览器用的端口必须与网关实际监听的一致：配置文件里改过端口时，命令行默认值会指错地址。
    let port = args.port.unwrap_or_else(|| {
        cmcd_core::config::Config::load(&data_dir)
            .map(|config| config.webdav.port)
            .unwrap_or(cmcd_core::config::DEFAULT_PORT)
    });
    // 给人看的地址一律用 `localhost`：Windows 把 `localhost` 默认划进「本地 Intranet」区域，
    // 挂载盘因此不会弹安全提醒；监听仍然绑 127.0.0.1（见 server 侧），避免 localhost
    // 解析到 ::1 时"有时连不上"。
    let url = format!("http://localhost:{port}/");

    // 盘符映射属于登录会话：提权进程挂出来的盘，资源管理器里根本不存在。所以发现自己
    // 被提权时不跟用户解释怎么启动，直接换成当前用户同级身份重起一份，自己退出。
    // 只对「无参数双击」这么做：带参数意味着调用方在控制命令行，重启会把参数丢掉。
    let relaunched_from = take_relaunch_guard(&data_dir);
    let elevated = cmcd_server::mount::is_elevated();
    let bare_launch = std::env::args_os().count() == 1;
    let mut relaunch_error: Option<String> = None;
    if elevated && relaunched_from.is_none() && bare_launch {
        match relaunch_unelevated(&data_dir) {
            Ok(()) => return Ok(()),
            Err(err) => relaunch_error = Some(err),
        }
    }

    if acquire_single_instance().is_none() {
        // 已有实例：直接把界面打开，自己不重复启动。
        if !args.no_browser {
            open_url(&url);
        }
        return Ok(());
    }

    let configured_level = cmcd_core::config::Config::load(&data_dir)
        .map(|config| config.log.level)
        .unwrap_or_default();
    let log_path = match cmcd_server::observability::init(&cmcd_server::observability::LogSetup {
        data_dir: &data_dir,
        verbose: args.verbose,
        configured_level: &configured_level,
    }) {
        Ok(path) => path,
        Err(err) => {
            eprintln!("日志初始化失败（不影响运行）：{err}");
            data_dir.join("logs")
        }
    };
    // 启动横幅：排查用户反馈时，第一行就要能看出"哪个版本、哪个目录、WinFsp 什么状态"。
    tracing::info!(
        target: "cmcd::serve",
        version = env!("CARGO_PKG_VERSION"),
        arch = std::env::consts::ARCH,
        data_dir = %data_dir.display(),
        log_file = %log_path.display(),
        winfsp = cmcd_server::winfsp::detect().label(),
        "启动"
    );

    if let Some(note) = &migration {
        tracing::info!(target: "cmcd::serve", "{note}");
        println!("{note}（旧 data\\ 目录已不再使用，可以删掉）");
    }
    for note in &adopted {
        tracing::info!(target: "cmcd::serve", "{note}");
        println!("{note}");
    }

    if let Some(pid) = relaunched_from {
        if elevated {
            let hint = "降权重启后仍是管理员身份：多半是快捷方式或兼容性设置里勾了「以管理员身份运行」。取消它再双击，否则盘符映射对资源管理器不可见。";
            tracing::warn!(target: "cmcd::serve", "原进程 pid={pid} 已按普通身份重启，但当前仍是提权状态。{hint}");
            println!("{hint}");
        } else {
            tracing::info!(
                target: "cmcd::serve",
                "已从管理员身份降权重启（原进程 pid={pid}），当前为普通用户身份"
            );
        }
    }
    if let Some(err) = &relaunch_error {
        tracing::warn!(
            target: "cmcd::serve",
            "当前以管理员身份运行，自动降权重启失败：{err}；盘符映射对资源管理器不可见"
        );
        println!("{}", cmcd_server::ELEVATED_HINT);
    }
    if elevated && relaunched_from.is_none() && !bare_launch {
        tracing::warn!(
            target: "cmcd::serve",
            "以管理员身份带参数启动：跳过自动降权（重启会丢掉参数），盘符映射对资源管理器不可见"
        );
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<TrayEvent>();
    // 托盘是无窗口进程唯一看得见的入口：加不上图标时由 tray::spawn 自己写警告日志。
    #[cfg(windows)]
    if !args.no_tray {
        tray::spawn("cmcd-extension", tx.clone());
    }
    #[cfg(not(windows))]
    let _ = &tx;

    let logs_dir = data_dir.join("logs");

    // 只有"没有可用凭证"时才去打扰用户：弹出管理台的扫码页。
    // 有凭证就安静地自动挂载，不打开浏览器。
    let on_need_login: Option<std::sync::Arc<dyn Fn() + Send + Sync>> = if args.no_browser {
        None
    } else {
        let target = url.clone();
        Some(std::sync::Arc::new(move || open_url(&target)))
    };

    // 挂载失败时只处理一种"必然失败"：WinFsp 没装。前台问一句要不要装，装完由 lib 侧重试。
    // `--no-tray`（脚本/无界面）下不弹窗，避免卡住自动化。
    let on_mount_failed: Option<cmcd_server::MountFailureHook> = if args.no_tray {
        None
    } else {
        Some(std::sync::Arc::new(|_message: &str| {
            if cmcd_server::winfsp::detect().usable() {
                return false;
            }
            let installed = crate::service::ask_install_winfsp();
            tracing::info!(target: "cmcd::serve", "已询问用户是否安装 WinFsp：installed={installed}");
            installed
        }))
    };

    let options = ServeOptions {
        data_dir: data_dir.clone(),
        state_path,
        state_explicit,
        bind: args.bind,
        port: args.port,
        on_need_login,
        on_mount_failed,
    };

    let quit = {
        let url = url.clone();
        let logs_dir = logs_dir.clone();
        async move {
            while let Some(event) = rx.recv().await {
                match event {
                    TrayEvent::OpenUi => open_url(&url),
                    TrayEvent::OpenLogs => open_dir(&logs_dir),
                    TrayEvent::Mount => {
                        // 挂载要等 WinFsp 起文件系统，别占着异步运行时的线程。
                        std::thread::spawn(tray_mount);
                    }
                    TrayEvent::Unmount => {
                        std::thread::spawn(|| {
                            let message = match cmcd_server::fsmount::control() {
                                Some(control) => match control.unmount() {
                                    Ok(Some(drive)) => format!("已断开网盘 {drive}:"),
                                    Ok(None) => "当前没有挂载中的盘符".to_string(),
                                    Err(err) => format!("断开网盘失败：{err}"),
                                },
                                None => "网关还没启动完，稍后再试".to_string(),
                            };
                            println!("{message}");
                        });
                    }

                    TrayEvent::Autostart => match crate::autostart::toggle() {
                        Ok(true) => {
                            tracing::info!(target: "cmcd::serve", "已加入开机自启");
                            println!("已加入开机自启：登录 Windows 后自动启动cmcd-extension");
                        }
                        Ok(false) => {
                            tracing::info!(target: "cmcd::serve", "已取消开机自启");
                            println!("已取消开机自启");
                        }
                        Err(err) => {
                            tracing::warn!(target: "cmcd::serve", "开机自启设置失败：{err}");
                            println!("开机自启设置失败：{err}");
                        }
                    },
                    TrayEvent::Quit => return,
                }
            }
        }
    };

    let result = tokio::select! {
        result = serve(options) => result,
        _ = quit => Ok(()),
    };
    // 写是"落本地暂存 + 后台上传"，直接退出会把还没传完的文件留在本地。
    // 退出前等队列排空；超时的那部分会被标记保留，下次挂载时接着传。
    if let Some(control) = cmcd_server::fsmount::control() {
        let stats = control.upload_stats();
        if stats.0 + stats.1 > 0 {
            println!("正在等待 {} 个文件上传完成…", stats.0 + stats.1);
        }
        control.drain().await;
    }
    // 挂载句柄随 `WebdavState` 释放，卷会随之卸载，这里不需要额外清理。
    result
}

/// 托盘菜单里的「挂载网盘」：和启动时自动挂载走同一个函数，只是由用户触发。
fn tray_mount() {
    let Some(control) = cmcd_server::fsmount::control() else {
        println!("网关还没启动完，稍后再试");
        return;
    };
    match control.mount() {
        Ok(drive) => {
            tracing::info!(target: "cmcd::serve", "托盘挂载 {drive}:");
            println!("已挂载：{drive}:（中国移动云盘）");
        }
        Err(err) => {
            tracing::warn!(target: "cmcd::serve", "托盘挂载失败：{err}");
            println!("挂载失败：{err}");
        }
    }
}
#[cfg(windows)]
#[path = "tray.rs"]
pub mod tray;
