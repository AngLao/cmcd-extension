//! cmcd-extension常驻服务：把云盘以 WebDAV 暴露出去，并内置浏览器管理台。
//!
//! 只有一个模式：下载回 `302` 直链（字节不经过本机），上传落盘后走四步上传递交云端。
//! 上传无法甩给客户端——云端在 `complete` 时会用真实字节重算 sha256 与声明值比对。

pub mod api;
pub mod clients;
pub mod digest;
pub mod fsmount;
pub mod locks;
pub mod mount;
pub mod observability;
pub mod runtime;
pub mod time;
pub mod ui;
pub mod update;
pub mod upload;
pub mod webdav;
pub mod winfsp;
pub mod xml;
pub mod zip;

use std::path::PathBuf;
use std::sync::Arc;

use cmcd_core::config::{Config, ensure_webdav_password};
use cmcd_core::provider::{McloudProvider, StorageProvider};
use cmcd_core::vfs::Vfs;
use cmcd_core::{Client, Store};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tracing::{info, warn};

/// 挂载失败时的回调：返回 `true` 表示"问题已修好，可以重试一次"。
pub type MountFailureHook = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// 退出前等后台上传队列排空的上限。写完就关机的场景要给够时间，
/// 但也不能让"点了退出却半天不关"发生——超时的那部分留给下次启动接着传。
pub const UPLOAD_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

pub struct ServeOptions {
    pub data_dir: PathBuf,
    pub state_path: PathBuf,
    /// 用户是否显式指定了 --state（显式则 token 留在文件里，不写密钥库）。
    pub state_explicit: bool,
    /// 覆盖配置里的绑定地址；`None` 时用 `config.json`。
    pub bind: Option<String>,
    /// 端口；`None` 时用 `config.json`。
    pub port: Option<u16>,
    /// 没有可用凭证时调用：由调用方去弹扫码页（CLI 侧是打开浏览器）。
    pub on_need_login: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 自动挂载失败时调用；返回 `true` 表示"问题已修好，可以重试一次"。
    /// CLI 侧用它弹"要不要安装 WinFsp"，服务化使用时不提供即可。
    pub on_mount_failed: Option<MountFailureHook>,
}

impl std::fmt::Debug for ServeOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeOptions")
            .field("data_dir", &self.data_dir)
            .field("state_path", &self.state_path)
            .field("state_explicit", &self.state_explicit)
            .field("bind", &self.bind)
            .field("port", &self.port)
            .field("on_need_login", &self.on_need_login.is_some())
            .field("on_mount_failed", &self.on_mount_failed.is_some())
            .finish()
    }
}

/// 以管理员身份运行时给用户的话：映射属于登录会话，管理员会话挂出来的盘资源管理器看不到。
pub const ELEVATED_HINT: &str = "当前以管理员身份运行：Windows 的盘符映射属于登录会话，管理员会话挂出来的盘在资源管理器里看不到。请以普通身份启动cmcd-extension（直接双击 exe）再挂载。";

/// 低完整性运行时给用户的话：托盘图标和日志写入都会被系统策略挡掉。
pub const LOW_INTEGRITY_HINT: &str = "当前以低完整性（Low）运行：Windows 会禁止加托盘图标、禁止写日志。常见原因是 exe 放在带低完整性标签的目录里（例如某些沙箱工具的工作目录）。把 exe 复制到普通目录（如 %LOCALAPPDATA%\\cmcd-extension\\）再运行即可。";

/// 绑定地址是不是回环：本程序按本机自用设计，非回环只告警不阻止（留一个显式退路）。
fn is_loopback_bind(bind: &str) -> bool {
    matches!(bind, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

/// 有凭证就挂载。启动时（已登录）与扫码成功后（刚拿到会话）走的是同一条路径，
/// 挂载只取决于"有没有凭证"，不取决于"哪个事件把它叫起来的"。
pub fn auto_mount(state: &webdav::WebdavState) -> Option<Result<String, String>> {
    use std::sync::atomic::Ordering;

    if !state.auto_mount.load(Ordering::Relaxed) {
        return None;
    }
    // 管理员会话里挂出来的盘对本机用户没用（资源管理器看不见），直接说清楚，别挂个假盘。
    if state.elevated {
        return Some(Err(ELEVATED_HINT.to_string()));
    }
    let preferred = state
        .mount_drive
        .read()
        .map(|guard| guard.clone())
        .unwrap_or_default();
    Some(state.fs.mount(
        Arc::clone(&state.provider),
        state.runtime.clone(),
        &preferred,
        state.hidden.clone(),
        state.upload_concurrency,
        state.download_concurrency,
    ))
}

/// 启动 WebDAV + 管理台，直到进程退出。
pub async fn serve(options: ServeOptions) -> anyhow::Result<()> {
    // 显式 --state 的临时登录态不写密钥库，避免覆盖真实凭据。
    let store = if options.state_explicit {
        Store::open_file_backed(&options.state_path)?
    } else {
        Store::open(&options.state_path)?
    };
    // 允许无会话启动：管理台里可以直接扫码登录，WebDAV 在此之前返回 503。
    let session = store.session().cloned().unwrap_or_default();
    let mut logged_in = !session.auth_token.is_empty();

    let (spool_removed, journals_removed) = runtime::cleanup_runtime_dirs(&options.data_dir);
    if spool_removed > 0 || journals_removed > 0 {
        info!(
            target: "cmcd::server",
            "启动清理：spool 删除 {} 个、过期续传日志删除 {} 个",
            spool_removed,
            journals_removed
        );
    }

    let mut config = Config::load(&options.data_dir)?;
    if let Some(bind) = options.bind {
        config.webdav.bind = bind;
    }
    if let Some(port) = options.port {
        config.webdav.port = port;
    }
    // CLI 覆盖只作用于本次运行，不回写 config.json：配置文件只由管理台显式修改。

    let password = ensure_webdav_password(&config.webdav.user)?;

    let client = Arc::new(Client::new(session, store)?);
    let vfs = Arc::new(Vfs::new(Arc::clone(&client)));
    // 上传指纹索引：内容没变就跳过四步上传（0 次云端调用）。
    let upload_index = Arc::new(cmcd_core::upload_index::UploadIndex::load(
        options.data_dir.join("upload-index.json"),
    ));
    {
        let index = Arc::clone(&upload_index);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                if let Err(err) = index.flush() {
                    tracing::warn!(target: "cmcd::server", "上传指纹索引落盘失败：{err}");
                }
            }
        });
    }
    let provider: Arc<dyn StorageProvider> =
        Arc::new(McloudProvider::new(Arc::clone(&vfs)).with_index(Arc::clone(&upload_index)));

    // 这套程序按"本机自用"设计：绑到非回环地址会把云盘暴露给局域网，明确告警而不是静默允许。
    if !is_loopback_bind(&config.webdav.bind) {
        warn!(
            target: "cmcd::server",
            "绑定地址 {} 不是回环地址：云盘会对局域网可见。本程序按本机使用设计，建议保持 127.0.0.1",
            config.webdav.bind
        );
    }
    let bind = format!("{}:{}", config.webdav.bind, config.webdav.port);
    let listener = TcpListener::bind(&bind).await?;
    let bound = listener.local_addr()?;
    // 对外展示的地址一律用 localhost：Windows 默认按「本地 Intranet」对待它，
    // 从映射盘读文件不会弹安全提醒；真实监听地址在 `bound` 里（日志诊断用）。
    let local = format!("localhost:{}", config.webdav.port);

    let state = Arc::new(webdav::WebdavState {
        provider,
        vfs,
        locks: locks::LockTable::default(),
        user: std::sync::RwLock::new(config.webdav.user.clone()),
        password: std::sync::RwLock::new(password.clone()),
        verifier: std::sync::RwLock::new(digest::Verifier::new(&config.webdav.user, &password)),
        clients: clients::ClientRegistry::default(),
        data_dir: options.data_dir.clone(),
        state_path: options.state_path.clone(),
        state_explicit: options.state_explicit,
        spool_dir: options.data_dir.join("spool"),
        max_upload_bytes: 4 * 1024 * 1024 * 1024,
        bind: config.webdav.bind.clone(),
        port: bound.port(),
        started_at: std::time::Instant::now(),
        stats: webdav::Stats::default(),

        mount_drive: std::sync::RwLock::new(config.mount.drive.clone()),
        auto_mount: std::sync::atomic::AtomicBool::new(config.mount.auto),
        disconnect_on_exit: config.mount.disconnect_on_exit,
        elevated: mount::is_elevated(),
        fs: fsmount::MountSlot::new(),
        hidden: config.mount.hide.clone(),
        upload_concurrency: config.mount.upload_concurrency,
        download_concurrency: config.mount.download_concurrency,
        runtime: tokio::runtime::Handle::current(),
    });

    // 把挂载控制句柄交给上层（托盘菜单「挂载/断开网盘」用）。
    {
        let mount_state = Arc::clone(&state);
        let unmount_state = Arc::clone(&state);
        let drain_state = Arc::clone(&state);
        let stats_state = Arc::clone(&state);
        fsmount::install_control(fsmount::MountControl {
            mount: Arc::new(move || {
                let preferred = mount_state
                    .mount_drive
                    .read()
                    .map(|guard| guard.clone())
                    .unwrap_or_default();
                mount_state.fs.mount(
                    Arc::clone(&mount_state.provider),
                    mount_state.runtime.clone(),
                    &preferred,
                    mount_state.hidden.clone(),
                    mount_state.upload_concurrency,
                    mount_state.download_concurrency,
                )
            }),
            unmount: Arc::new(move || unmount_state.fs.unmount()),
            drain: Arc::new(move || {
                let state = Arc::clone(&drain_state);
                Box::pin(async move { state.fs.drain(UPLOAD_DRAIN_TIMEOUT).await })
            }),
            stats: Arc::new(move || stats_state.fs.upload_stats()),
        });
    }

    if state.elevated {
        warn!(target: "cmcd::server", "{ELEVATED_HINT}");
        println!("{ELEVATED_HINT}");
    } else if mount::integrity_level() < 0x2000 {
        warn!(target: "cmcd::server", "{LOW_INTEGRITY_HINT}");
        println!("{LOW_INTEGRITY_HINT}");
    }

    // 有凭证就校验一次再决定：token 存在但已失效时，应当回到"弹扫码"这条路径，
    // 而不是挂一个读一次就 503 的盘。网络类错误不算失效，避免断网时把人挡在外面。
    if logged_in {
        if let Err(cmcd_core::AppError::NoSession) = state.provider.quota().await {
            logged_in = false;
            println!("登录态已失效，需要重新扫码。");
        }
    }

    if !logged_in {
        println!("尚未登录：打开管理台扫码登录后才能使用 WebDAV。");
        if let Some(cb) = &options.on_need_login {
            cb();
        }
    }

    info!(
        target: "cmcd::server",
        "服务已启动 http://{local}/ 用户={} 数据目录={} 日志={}",
        config.webdav.user,
        options.data_dir.display(),
        observability::current_log_path(&options.data_dir).display()
    );
    println!(
        "cmcd-extension已启动\n  管理台 / WebDAV：http://{local}/\n  用户：{}\n  应用密码：{password}",
        config.webdav.user
    );

    // 已登录就在后台挂上本机盘符：net use 可能耗时一两秒，不能挡住接受连接。
    if logged_in && !state.elevated {
        let state = Arc::clone(&state);
        let on_failure = options.on_mount_failed.clone();
        std::thread::spawn(move || {
            let mut retried = false;
            loop {
                match auto_mount(&state) {
                    Some(Ok(drive)) => {
                        info!(target: "cmcd::server", "已自动挂载 {drive}:（WinFsp，卷标={}）", mount::MOUNT_LABEL);
                        println!("已自动挂载：{drive}:（中国移动云盘）");
                        return;
                    }
                    Some(Err(err)) => {
                        warn!(target: "cmcd::server", "自动挂载失败: {err}");
                        println!("自动挂载失败（不影响管理台）：{err}");
                        // 只给一次机会：回调里可能弹窗、提权、安装 WinFsp。
                        if !retried {
                            if let Some(callback) = &on_failure {
                                if callback(&err) {
                                    retried = true;
                                    continue;
                                }
                            }
                        }
                        return;
                    }
                    None => return,
                }
            }
        });
    }

    loop {
        let (stream, peer) = listener.accept().await?;
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let io = TokioIo::new(stream);
            let service = service_fn(move |req| {
                let state = Arc::clone(&state);
                async move { Ok::<_, std::convert::Infallible>(webdav::handle(state, req, peer).await) }
            });
            if let Err(err) = http1::Builder::new()
                .keep_alive(true)
                .serve_connection(io, service)
                .await
            {
                tracing::debug!(target: "cmcd::server", "连接结束 {peer}: {err}");
            }
        });
    }
}
