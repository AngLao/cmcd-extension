// 双击启动时不该闪一个控制台窗口：exe 走窗口子系统，进程从一开始就没有控制台。
// 从终端启动时标准输出照旧从父进程继承，命令行子命令（quota / get / login 的二维码）输出不受影响。
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::PathBuf;
use std::time::Instant;

use clap::{Parser, Subcommand};

mod autostart;
mod serve;
mod service;
use cmcd_core::api::download;
use cmcd_core::api::file::{self, ListOptions};
use cmcd_core::api::upload::{self as upload_api, UploadOptions};
use cmcd_core::crypto::sha256_file;
use cmcd_core::http::{Client, sanitize_url};
use cmcd_core::session::{Session, Store};

#[derive(Parser, Debug)]
#[command(
    name = "cmcd-extension",
    version,
    about = "cmcd-extension · 命令行工具",
    display_name = "cmcd-extension"
)]
#[command(args_conflicts_with_subcommands = true)]
struct Cli {
    /// 登录态文件（默认用 %APPDATA%\cmcd-extension\state.json；指定后走文件存储，不写密钥库）
    #[arg(long, global = true, env = "CMCD_STATE")]
    state: Option<PathBuf>,

    /// 打印调试日志
    #[arg(long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// 查询账号容量
    Quota,
    /// 列目录（默认根目录）
    Ls {
        /// 父目录 fileId，省略为根目录
        #[arg(long)]
        parent: Option<String>,
        /// 单页条数
        #[arg(long, default_value_t = 100)]
        size: u32,
        /// 游标（翻页用）
        #[arg(long, default_value = "")]
        cursor: String,
    },
    /// 显示解析后的接口 URL（不发请求，用于核对路由）
    Route {
        /// 接口路径，例如 /hcy/file/list
        api_path: String,
    },
    /// 安装随包分发的 WinFsp（盘符挂载依赖）；需要管理员权限
    InstallWinfsp,
    /// 启动网关（WebDAV + 管理台）；不带子命令时等同于此命令
    Serve(serve::ServeArgs),
    /// 直接调用云端接口并打印原始响应（协议探针，便于核对参数）
    Api {
        /// 接口路径，例如 /hcy/file/statsDir
        api_path: String,
        /// 请求体 JSON，缺省为 {}
        #[arg(default_value = "{}")]
        body: String,
    },
    /// 真机探针：用真实账号与真实文件验证链路
    Probe {
        #[command(subcommand)]
        action: ProbeCmd,
    },
    /// 路径索引（路径 ↔ fileId）
    Vfs {
        #[command(subcommand)]
        action: VfsCmd,
    },
    /// 登录态文件与迁移
    Session {
        #[command(subcommand)]
        action: SessionCmd,
    },
    /// 扫码登录：终端打印二维码，手机扫码确认后把会话存入密钥库
    Login {
        /// 只打印二维码与 URL，不轮询（调试用）
        #[arg(long)]
        no_wait: bool,
        /// 轮询超时秒数
        #[arg(long, default_value_t = 180)]
        timeout: u64,
    },
    /// 删除路径（默认进回收站，--purge 彻底删除）
    Rm {
        /// 云端路径
        path: String,
        /// 从回收站彻底删除
        #[arg(long)]
        purge: bool,
    },
    /// 上传本地文件到云端
    Put {
        /// 本地文件路径
        local: PathBuf,
        /// 云端目标路径（默认根目录下同名文件）
        #[arg(long)]
        to: Option<String>,
        /// 已存在时先删除再上传
        #[arg(long)]
        force: bool,
    },
    /// 下载云端文件到本地
    Get {
        /// 云端路径，例如 /webdav/koodo/book/a.epub
        path: String,
        /// 本地保存路径（默认为当前目录下同名文件）
        #[arg(short, long)]
        out: Option<PathBuf>,
    },
    /// 回收站
    Trash {
        #[command(subcommand)]
        action: TrashCmd,
    },
}

#[derive(Subcommand, Debug)]
enum TrashCmd {
    /// 列出回收站条目
    Ls {
        #[arg(long, default_value_t = 100)]
        size: u32,
    },
    /// 按名称前缀或指定 fileId 彻底删除（探针清场用）
    Purge {
        /// 名称前缀，例如 yb-
        #[arg(long)]
        prefix: Option<String>,
        /// 直接指定要删除的 fileId（可多个）
        ids: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
enum SessionCmd {
    /// 显示当前使用的登录态文件
    Path,
    /// 把密钥库里的 token 写回旧客户端 state.json（保持旧客户端继续可用）
    RestoreLegacy {
        /// 旧客户端 state.json 路径
        path: PathBuf,
    },
}

#[derive(Subcommand, Debug)]
enum VfsCmd {
    /// 按路径列目录
    Ls {
        /// 云端路径，默认根目录
        #[arg(default_value = "/")]
        path: String,
    },
    /// 按路径查条目（fileId / etag / 大小）
    Stat {
        /// 云端路径
        path: String,
    },
}

#[derive(Subcommand, Debug)]
enum ProbeCmd {
    /// 上传 → 列目录核对 → 下载 → sha256 比对 → 清场
    Roundtrip {
        /// 本地真实文件路径
        local: PathBuf,
        /// 云端父目录 fileId（默认根目录）
        #[arg(long)]
        parent: Option<String>,
        /// 保留云端文件，不清理（默认清理）
        #[arg(long)]
        keep: bool,
    },
}

/// 登录态文件：cmcd-extension 用自己的目录，首次运行时从旧客户端导入一份。
fn default_state_path() -> PathBuf {
    let Some(appdata) = std::env::var_os("APPDATA") else {
        return PathBuf::from("state.json");
    };
    let own = PathBuf::from(&appdata)
        .join("cmcd-extension")
        .join("state.json");
    if !own.exists() {
        let legacy = PathBuf::from(&appdata).join("zy_nas").join("state.json");
        if legacy.exists() {
            if let Some(parent) = own.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            // 只读取旧文件做一次性导入，之后旧文件归旧客户端所有。
            let _ = std::fs::copy(&legacy, &own);
        }
    }
    own
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // 不带子命令（双击 exe）等同于 `serve`：把顶层的 --state/--verbose 一并带过去。
    let cmd = cli.cmd.unwrap_or_else(|| {
        Cmd::Serve(serve::ServeArgs {
            state: cli.state.clone(),
            verbose: cli.verbose,
            ..Default::default()
        })
    });

    // 子命令默认用 %APPDATA%\cmcd-extension；旧版（yunbridge）的数据目录与凭据只在首次运行时并入一次。
    if cli.state.is_none() && !matches!(cmd, Cmd::Serve(_)) {
        for note in serve::adopt_legacy_profile(&serve::data_dir_default()) {
            println!("{note}");
        }
    }

    // install-winfsp 不需要登录态，也不该把网关拉起来：先处理掉。
    // 下载与安装都在阻塞线程里做：本函数跑在 tokio 运行时上，不能就地建下载运行时。
    if matches!(cmd, Cmd::InstallWinfsp) {
        let installed = tokio::task::spawn_blocking(|| -> Result<(), String> {
            let msi = service::winfsp_msi()?;
            service::install_winfsp(&msi)
        })
        .await
        .map_err(|err| anyhow::anyhow!("安装线程异常：{err}"))?;
        return match installed {
            Ok(()) => {
                println!("WinFsp 已安装并可用");
                Ok(())
            }
            Err(err) => Err(anyhow::anyhow!(err)),
        };
    }

    // 网关模式最先处理：它自己管理日志订阅，也不需要预先加载登录态。
    if let Cmd::Serve(args) = cmd {
        return serve::run(args).await;
    }

    let data_dir = serve::data_dir_default();
    let configured_level = cmcd_core::config::Config::load(&data_dir)
        .map(|config| config.log.level)
        .unwrap_or_default();
    if let Err(err) = cmcd_server::observability::init(&cmcd_server::observability::LogSetup {
        data_dir: &data_dir,
        verbose: cli.verbose,
        configured_level: &configured_level,
    }) {
        eprintln!("日志初始化失败（不影响运行）：{err}");
    }

    let state_path = cli.state.clone().unwrap_or_else(default_state_path);
    // 显式 --state 指向的是临时/测试登录态：token 留在文件里，绝不写系统密钥库。
    let mut store = if cli.state.is_some() {
        Store::open_file_backed(&state_path)?
    } else {
        Store::open(&state_path)?
    };

    // route 不需要登录态，只做地址解析。

    if let Cmd::Route { ref api_path } = cmd {
        let session = store.session().cloned().unwrap_or_default();
        let url = cmcd_core::http::resolve_url(api_path, &session)?;
        println!("{}", sanitize_url(&url));
        return Ok(());
    }

    if let Cmd::Login { no_wait, timeout } = cmd {
        run_login(&mut store, &state_path, no_wait, timeout).await?;
        return Ok(());
    }

    if let Cmd::Session { ref action } = cmd {
        match action {
            SessionCmd::Path => println!("{}", store.path().display()),
            SessionCmd::RestoreLegacy { path } => {
                let session = store
                    .session()
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("密钥库里没有可用 token"))?;
                restore_legacy(path, &session.auth_token)?;
                println!("已把 token 写回 {}", path.display());
            }
        }
        return Ok(());
    }

    let Some(session) = store.session().cloned() else {
        anyhow::bail!(
            "{} 里没有可用登录态，请先用桌面版扫码登录或导入会话",
            store.path().display()
        );
    };

    println!(
        "登录态：账号={} token长度={} 路由模块={} 割接={:?}",
        session.account,
        session.auth_token.len(),
        session.router_entries().len(),
        session.cutover_status
    );

    let client = Client::new(session, store)?;

    match cmd {
        // install-winfsp 与网关模式都在上面提前处理并返回，这里只是满足穷尽性。
        Cmd::InstallWinfsp => {}

        Cmd::Serve(args) => {
            serve::run(args).await?;
        }

        Cmd::Api {
            ref api_path,
            ref body,
        } => {
            let payload: serde_json::Value = serde_json::from_str(body)
                .map_err(|err| anyhow::anyhow!("请求体不是合法 JSON：{err}"))?;
            let (outcome, res) = client.call(api_path, &payload).await?;
            println!("code={} message={}", outcome.code, outcome.message);
            println!("{}", serde_json::to_string_pretty(&res.json)?);
        }
        Cmd::Quota => {
            let data = file::quota(&client).await?;
            let total = data.get("diskSize").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let free = data
                .get("freeDiskSize")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            println!(
                "总容量 {:.1} GB / 剩余 {:.1} GB / 已用 {:.1} GB",
                total / 1024.0,
                free / 1024.0,
                (total - free) / 1024.0
            );
            if let Some(list) = data.get("quotaList").and_then(|v| v.as_array()) {
                for q in list {
                    let name = q.get("driveName").and_then(|v| v.as_str()).unwrap_or("?");
                    let used = q.get("usedSize").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let total = ["diskSize", "totalSize", "quotaSize"]
                        .iter()
                        .find_map(|k| q.get(*k).and_then(|v| v.as_f64()))
                        .unwrap_or(0.0);
                    if total > 0.0 {
                        println!(
                            "  - {name} 已用 {:.1} GB / 共 {:.1} GB",
                            used / 1024.0,
                            total / 1024.0
                        );
                    } else {
                        println!("  - {name} 已用 {:.1} GB", used / 1024.0);
                    }
                }
            }
        }
        Cmd::Ls {
            parent,
            size,
            cursor,
        } => {
            let page = file::list(
                &client,
                ListOptions {
                    parent_file_id: parent.clone(),
                    page_size: size,
                    page_cursor: cursor,
                    ..Default::default()
                },
            )
            .await?;

            println!(
                "目录 {} 共 {} 项",
                parent.as_deref().unwrap_or("/"),
                page.items.len()
            );
            for item in &page.items {
                let kind = if item.is_dir() { "DIR " } else { "FILE" };
                let size_text = match item.size {
                    Some(0) | None if item.is_dir() => "-".to_string(),
                    Some(n) => human_size(n as f64),
                    None => "-".to_string(),
                };
                println!(
                    "{kind} {size:>10}  {updated:<20}  {name}",
                    size = size_text,
                    updated = item.updated_at.as_deref().unwrap_or("-"),
                    name = item.name
                );
            }
            if !page.next_cursor.is_empty() {
                println!("下一页游标：{}", page.next_cursor);
            }
        }

        Cmd::Probe { action } => match action {
            ProbeCmd::Roundtrip {
                local,
                parent,
                keep,
            } => run_roundtrip(&client, local, parent, keep).await?,
        },
        Cmd::Vfs { action } => {
            let vfs = std::sync::Arc::new(cmcd_core::vfs::Vfs::new(std::sync::Arc::new(client)));
            match action {
                VfsCmd::Ls { path } => {
                    let started = Instant::now();
                    let items = vfs.list_dir(&path).await?;
                    println!(
                        "{} 共 {} 项（{}ms）",
                        path,
                        items.len(),
                        started.elapsed().as_millis()
                    );
                    for item in &items {
                        println!(
                            "{} {:>10}  {:<36}  {}",
                            if item.is_dir { "DIR " } else { "FILE" },
                            if item.is_dir {
                                "-".to_string()
                            } else {
                                human_size(item.size as f64)
                            },
                            item.file_id,
                            item.name
                        );
                    }
                }
                VfsCmd::Stat { path } => {
                    let entry = vfs.resolve(&path).await?;
                    println!("path   = {}", entry.path);
                    println!("name   = {}", entry.name);
                    println!("fileId = {}", entry.file_id);
                    println!("isDir  = {}", entry.is_dir);
                    println!("size   = {}", entry.size);
                    println!("mtime  = {}", entry.mtime);
                    println!("etag   = {}", entry.etag);
                }
            }
        }
        Cmd::Rm { path, purge } => {
            use cmcd_core::provider::StorageProvider;
            let vfs = std::sync::Arc::new(cmcd_core::vfs::Vfs::new(std::sync::Arc::new(client)));
            let provider = cmcd_core::provider::McloudProvider::new(vfs);
            provider.remove(&path, purge).await?;
            println!(
                "已删除 {path}{}",
                if purge {
                    "（已从回收站彻底删除）"
                } else {
                    "（已进回收站）"
                }
            );
        }
        Cmd::Put { local, to, force } => {
            use cmcd_core::provider::StorageProvider;
            let target = to.unwrap_or_else(|| {
                let name = local
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("upload.bin");
                format!("/{name}")
            });
            let vfs = std::sync::Arc::new(cmcd_core::vfs::Vfs::new(std::sync::Arc::new(client)));
            let provider = cmcd_core::provider::McloudProvider::new(vfs);
            ensure_dir(&provider, &target).await?;
            // 续传时目标可能已由上次中断留下占位，不能再走"已存在需 --force"的逻辑。
            let local_sha = sha256_file(&local).await?;
            let resuming = journal_dir().join(format!("{local_sha}.json")).exists();
            if !resuming && provider.stat(&target).await?.is_some() {
                if !force {
                    anyhow::bail!("{target} 已存在；加 --force 覆盖，或用 --to 换路径");
                }
                provider.remove(&target, false).await?;
            }
            if resuming {
                println!("检测到续传日志，继续上次未完成的分片");
            }
            let started = Instant::now();
            // 可续传实现：中断后重跑同一条命令会接着传剩余分片。
            let parent_path =
                cmcd_core::vfs::Vfs::parent_of(&target).unwrap_or_else(|| "/".to_string());
            let parent_entry = provider
                .stat(&parent_path)
                .await?
                .ok_or_else(|| anyhow::anyhow!("父目录不存在：{parent_path}"))?;
            let target_name = cmcd_core::vfs::Vfs::base_name(&target);
            let outcome = cmcd_core::api::upload_resume::upload_resumable(
                provider.vfs().client(),
                UploadOptions {
                    local_path: local.clone(),
                    parent_file_id: Some(parent_entry.file_id),
                    name: Some(target_name),
                    sha256: None,
                    buffer: None,
                },
                &journal_dir(),
            )
            .await?;
            let size = std::fs::metadata(&local)?.len();
            println!(
                "已上传 {target}  {size} 字节  fileId={}  sha256={}  {}ms",
                outcome.file_id,
                &outcome.sha256[..16.min(outcome.sha256.len())],
                started.elapsed().as_millis()
            );
        }
        Cmd::Get { path, out } => {
            use cmcd_core::provider::StorageProvider;
            let client = std::sync::Arc::new(client);
            let vfs = std::sync::Arc::new(cmcd_core::vfs::Vfs::new(std::sync::Arc::clone(&client)));
            let provider = cmcd_core::provider::McloudProvider::new(vfs);
            let entry = provider
                .stat(&path)
                .await?
                .ok_or_else(|| anyhow::anyhow!("路径不存在：{path}"))?;
            if entry.is_dir {
                anyhow::bail!("{path} 是目录；CLI 目前只支持单文件下载");
            }
            let dest = out.unwrap_or_else(|| PathBuf::from(&entry.name));
            let started = Instant::now();
            // 探针直连云盘取直链（不经网关），用于核对代理转发的字节是否一致。
            let url = download::download_url(&client, &entry.file_id).await?;
            client.download_to(&url, &dest).await?;
            let sha = sha256_file(&dest).await?;
            println!(
                "已下载 {path} -> {}  {} 字节  sha256={}  {}ms",
                dest.display(),
                entry.size,
                &sha[..16.min(sha.len())],
                started.elapsed().as_millis()
            );
        }
        Cmd::Trash { action } => match action {
            TrashCmd::Ls { size } => {
                let items = file::recycle_list(&client, size).await?;
                println!("回收站 {} 项：", items.len());
                for item in &items {
                    println!(
                        "{:>10}  {:<36}  {}",
                        item.size
                            .map(|s| human_size(s as f64))
                            .unwrap_or_else(|| "-".into()),
                        item.file_id,
                        item.name
                    );
                }
            }
            TrashCmd::Purge { prefix, ids } => {
                // 回收站单页上限 100，超出会被服务端拒绝（04000002）。
                let items = file::recycle_list(&client, 100).await?;
                let hits: Vec<String> = items
                    .iter()
                    .filter(|item| {
                        ids.iter().any(|id| id == &item.file_id)
                            || prefix.as_deref().is_some_and(|p| item.name.starts_with(p))
                    })
                    .map(|item| item.file_id.clone())
                    .collect();
                if hits.is_empty() {
                    println!("没有命中的回收站条目");
                } else {
                    let names: Vec<&str> = items
                        .iter()
                        .filter(|i| hits.iter().any(|id| id == &i.file_id))
                        .map(|i| i.name.as_str())
                        .collect();
                    println!("命中 {} 项：{names:?}", hits.len());
                    file::purge(&client, &hits).await?;
                    println!("已彻底删除 {} 项", hits.len());
                }
            }
        },
        Cmd::Route { .. } => unreachable!("route 已提前返回"),
        Cmd::Session { .. } => unreachable!("session 已提前处理"),
        Cmd::Login { .. } => unreachable!("login 已提前处理"),
    }

    Ok(())
}

/// 把密钥库里的 token 写回旧客户端的 state.json，让它继续可用。
fn restore_legacy(path: &std::path::Path, token: &str) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let mut json: serde_json::Value = serde_json::from_str(&text)?;
    let session = json
        .get_mut("session")
        .ok_or_else(|| anyhow::anyhow!("{} 里没有 session 字段", path.display()))?;
    session["authToken"] = serde_json::Value::String(token.to_string());
    std::fs::write(path, serde_json::to_string_pretty(&json)?)?;
    Ok(())
}

/// 终端里画二维码：用 ANSI 背景色画黑白模块，避免深色主题把图反色导致扫不出来。
/// 返回 (边长, 深色模块数)，用于自检"二维码不是空白"。
fn print_qr(text: &str) -> anyhow::Result<(usize, usize)> {
    let code = qrcode::QrCode::new(text.as_bytes())?;
    let width = code.width();
    let colors = code.to_colors();
    let quiet = 2;
    let full = width + quiet * 2;

    let dark = |x: usize, y: usize| -> bool {
        if x < quiet || y < quiet || x >= width + quiet || y >= width + quiet {
            return false;
        }
        colors[(y - quiet) * width + (x - quiet)] == qrcode::Color::Dark
    };

    let mut dark_count = 0;
    for y in 0..full {
        let mut line = String::from("\x1b[47m");
        for x in 0..full {
            if dark(x, y) {
                dark_count += 1;
                line.push_str("\x1b[40m  ");
            } else {
                line.push_str("\x1b[47m  ");
            }
        }
        line.push_str("\x1b[0m");
        println!("{line}");
    }
    Ok((width, dark_count))
}

/// 扫码登录：打印二维码 → 轮询 → 成功写入密钥库。
async fn run_login(
    store: &mut Store,
    state_path: &std::path::Path,
    no_wait: bool,
    timeout: u64,
) -> anyhow::Result<()> {
    let qr = cmcd_core::api::auth::create_qr_session(
        &store.machine(),
        cmcd_core::UPSTREAM_CLIENT_VERSION,
    );
    println!("用「中国移动云盘」App 扫码登录：\n");
    let (side, dark) = print_qr(&qr.url)?;
    println!(
        "\n二维码 {side}×{side}，深色模块 {dark} 个；内容：{}",
        qr.url
    );
    if no_wait {
        return Ok(());
    }

    // 轮询必须用「不带登录态」的客户端。
    let anon_store = Store::open_file_backed(state_path)?;
    let anon = Client::new(Session::default(), anon_store)?;
    let started = Instant::now();
    let mut announced_scan = false;

    loop {
        if started.elapsed().as_secs() > timeout {
            anyhow::bail!("等待扫码超时（{timeout} 秒）");
        }
        match cmcd_core::api::auth::poll_qr(&anon, &qr.session_id).await? {
            cmcd_core::api::auth::QrPoll::Waiting => {}
            cmcd_core::api::auth::QrPoll::Scanned => {
                if !announced_scan {
                    println!("已扫码，请在手机上确认登录…");
                    announced_scan = true;
                }
            }
            cmcd_core::api::auth::QrPoll::Success(session) => {
                println!(
                    "登录成功：账号={} 路由模块={} 割接={:?}",
                    session.account,
                    session.router_entries().len(),
                    session.cutover_status
                );
                store.set_session(*session)?;
                println!("会话已写入密钥库，可直接运行 cmcd-server");
                return Ok(());
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    }
}

/// 续传日志目录：与登录态同处一个 app 目录，便于统一清理。
fn journal_dir() -> PathBuf {
    match std::env::var_os("APPDATA") {
        Some(appdata) => PathBuf::from(appdata)
            .join("cmcd-extension")
            .join("uploads"),
        None => PathBuf::from("uploads"),
    }
}

/// 逐段创建缺失的父目录（`mkdir -p` 语义），目标若是目录本身则直接返回。
async fn ensure_dir(
    provider: &cmcd_core::provider::McloudProvider,
    target: &str,
) -> anyhow::Result<()> {
    use cmcd_core::provider::StorageProvider;

    let dir = cmcd_core::vfs::Vfs::parent_of(target).unwrap_or_else(|| "/".to_string());
    if provider.stat(&dir).await?.is_some() {
        return Ok(());
    }
    let mut acc = String::new();
    for segment in dir.trim_matches('/').split('/') {
        if segment.is_empty() {
            continue;
        }
        acc.push('/');
        acc.push_str(segment);
        if provider.stat(&acc).await?.is_none() {
            println!("创建目录 {acc}");
            provider.mkdir(&acc).await?;
        }
    }
    Ok(())
}

fn human_size(bytes: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1}{}", UNITS[unit])
}

/// 保留给后续 `login` 子命令使用的会话写入辅助。
#[allow(dead_code)]
fn save_session(store: &mut Store, session: Session) -> anyhow::Result<()> {
    store.set_session(session)?;
    Ok(())
}

/// 真机往返探针：真实文件上传 → 云端列目录核对 → 下载 → sha256 比对 → 清场。
async fn run_roundtrip(
    client: &Client,
    local: PathBuf,
    parent: Option<String>,
    keep: bool,
) -> anyhow::Result<()> {
    let local_size = std::fs::metadata(&local)?.len();
    let local_sha = sha256_file(&local).await?;
    println!(
        "[1/5] 本地文件 {} {} 字节 sha256={}",
        local.display(),
        local_size,
        local_sha
    );

    let started = Instant::now();
    let up = upload_api::upload_file(
        client,
        UploadOptions {
            local_path: local.clone(),
            parent_file_id: parent.clone(),
            name: None,
            sha256: None,
            buffer: None,
        },
    )
    .await?;
    println!(
        "[2/5] 上传完成 {}ms fileId={} 秒传={}",
        started.elapsed().as_millis(),
        up.file_id,
        up.rapid
    );

    let page = file::list(
        client,
        ListOptions {
            parent_file_id: parent.clone(),
            ..Default::default()
        },
    )
    .await?;
    match page.items.iter().find(|item| item.name == up.name) {
        Some(entry) => println!(
            "[3/5] 列目录命中 {} size={:?} 云端sha256={:?}",
            entry.name, entry.size, entry.content_hash
        ),
        None => println!("[3/5] 列目录未命中 {}（请检查父目录）", up.name),
    }

    let dest = std::env::temp_dir().join(format!("cmcd-extension_get_{}.bin", std::process::id()));
    let dl_started = Instant::now();
    let written = download::download_to_file(client, &up.file_id, &dest).await?;
    let got_sha = sha256_file(&dest).await?;
    println!(
        "[4/5] 下载完成 {} 字节 / {}ms -> {} sha256={}",
        written,
        dl_started.elapsed().as_millis(),
        dest.display(),
        got_sha
    );

    if keep {
        println!("[5/5] 按 --keep 保留云端文件 {}", up.file_id);
    } else {
        file::trash(client, std::slice::from_ref(&up.file_id)).await?;
        match file::purge(client, std::slice::from_ref(&up.file_id)).await {
            Ok(()) => println!("[5/5] 已送回收站并彻底删除 {}", up.file_id),
            Err(err) => println!("[5/5] 送回收站成功但彻底删除失败（不影响结论）：{err}"),
        }
    }
    let _ = tokio::fs::remove_file(&dest).await;

    if written != local_size {
        anyhow::bail!("回读大小不一致：本地 {local_size} / 下载 {written}");
    }
    if got_sha != local_sha {
        anyhow::bail!("回读 sha256 不一致：本地 {local_sha} / 下载 {got_sha}");
    }
    println!("结论：上传 → 列目录 → 下载 往返一致（大小与 sha256 均相同）");
    Ok(())
}
