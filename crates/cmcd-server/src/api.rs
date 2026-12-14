//! 控制面：给内嵌 Web 管理台用的 JSON 接口。与 WebDAV 共用同一套 Basic 认证。

use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::webdav::WebdavState;
use crate::xml;

type Resp = Response<UnsyncBoxBody<Bytes, std::io::Error>>;

fn body_from(bytes: Vec<u8>) -> UnsyncBoxBody<Bytes, std::io::Error> {
    Full::new(Bytes::from(bytes))
        .map_err(|never| match never {})
        .boxed_unsync()
}

fn json_response(status: StatusCode, body: Value) -> Resp {
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json; charset=utf-8")
        .body(body_from(body.to_string().into_bytes()))
        .unwrap_or_else(|_| Response::new(body_from(b"{}".to_vec())))
}

fn ok(body: Value) -> Resp {
    json_response(StatusCode::OK, json!({ "ok": true, "data": body }))
}

fn fail(status: StatusCode, code: &str, message: &str) -> Resp {
    json_response(
        status,
        json!({ "ok": false, "code": code, "message": message }),
    )
}

fn error_response(err: &cmcd_core::AppError) -> Resp {
    json_response(
        StatusCode::BAD_GATEWAY,
        json!({ "ok": false, "code": err.to_string(), "message": err.to_string() }),
    )
}

fn query_param(req: &Request<Incoming>, name: &str) -> Option<String> {
    let query = req.uri().query()?;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=')?;
        if key == name {
            return Some(percent_decode(value));
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(value) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

async fn json_body(req: Request<Incoming>) -> Result<Value, Resp> {
    let collected = req
        .into_body()
        .collect()
        .await
        .map_err(|e| fail(StatusCode::BAD_REQUEST, "BAD_BODY", &e.to_string()))?
        .to_bytes();
    if collected.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&collected)
        .map_err(|e| fail(StatusCode::BAD_REQUEST, "BAD_JSON", &e.to_string()))
}

/// 把二维码渲染成内联 SVG（浏览器直接 innerHTML，前端不需要二维码库）。
fn qr_svg(text: &str) -> String {
    let Ok(code) = qrcode::QrCode::new(text.as_bytes()) else {
        return String::new();
    };
    let width = code.width();
    let colors = code.to_colors();
    let quiet = 2usize;
    let full = width + quiet * 2;

    let mut path = String::new();
    for y in 0..width {
        for x in 0..width {
            if colors[y * width + x] == qrcode::Color::Dark {
                path.push_str(&format!("M{},{}h1v1h-1z", x + quiet, y + quiet));
            }
        }
    }
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="240" height="240" viewBox="0 0 {full} {full}" shape-rendering="crispEdges"><rect width="{full}" height="{full}" fill="#ffffff"/><path d="{path}" fill="#000000"/></svg>"##
    )
}

fn entry_json(entry: &cmcd_core::vfs::VfsEntry) -> Value {
    json!({
        "path": entry.path,
        "name": entry.name,
        "fileId": entry.file_id,
        "isDir": entry.is_dir,
        "size": entry.size,
        "mtime": entry.mtime,
        "etag": entry.etag,
        "href": xml::encode_href(&entry.path),
    })
}

/// 控制台免认证以后，任何网页都能向本机监听的 `/api/*` 发跨站请求。
/// 读接口无害，改数据的接口必须挡住：只接受同源请求。
///
/// 判断依据是浏览器一定会带的 `Sec-Fetch-Site` / `Origin`；两者都没有的请求
/// （curl、脚本、本机客户端）放行——它们不来自"别的网站"。
fn cross_site(req: &Request<Incoming>) -> bool {
    if let Some(site) = req
        .headers()
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        && site.eq_ignore_ascii_case("cross-site")
    {
        return true;
    }
    let Some(origin) = req.headers().get("origin").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let host = req
        .headers()
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    // 同源时 Origin 是 `scheme://host[:port]`，其中 host 与 Host 头一致。
    origin
        .split("://")
        .nth(1)
        .is_none_or(|authority| !authority.eq_ignore_ascii_case(host))
}

pub async fn handle(state: Arc<WebdavState>, req: Request<Incoming>) -> Resp {
    let path = req.uri().path().to_string();
    let method = req.method().as_str().to_ascii_uppercase();

    // 读接口随便看，改数据的接口拒绝跨站调用。
    if method != "GET" && method != "HEAD" && cross_site(&req) {
        return fail(
            StatusCode::FORBIDDEN,
            "CROSS_SITE",
            "拒绝来自其它网站的请求：请在本机打开控制台操作",
        );
    }

    match (method.as_str(), path.as_str()) {
        ("GET", "/api/status") => {
            let client = state.vfs.client();
            let winfsp = crate::winfsp::detect();
            let uploads = state.fs.upload_stats();
            let prefetch = state.fs.prefetch_stats();
            let update_repo = cmcd_core::config::Config::load(&state.data_dir)
                .ok()
                .and_then(|config| crate::update::resolve_repo(&config.update).ok().flatten());
            let update_enabled = update_repo.is_some();
            let update_repo = update_repo.unwrap_or_default();
            ok(json!({
                "loggedIn": client.is_logged_in(),
                "account": client.account(),
                "webdav": {
                    "port": state.port,
                    "user": state.user(),
                    "password": state.password(),
                    "bind": state.bind,
                    "uploadConcurrency": cmcd_core::config::Config::load(&state.data_dir).map(|c| c.mount.upload_concurrency).unwrap_or(64),
                    "downloadConcurrency": cmcd_core::config::Config::load(&state.data_dir).map(|c| c.mount.download_concurrency).unwrap_or(64),
                    "clients": state.clients.count(),
                },
                "mount": {                    "auto": state.auto_mount.load(Ordering::Relaxed),
                    "preferred": state.mount_drive.read().map(|g| g.clone()).unwrap_or_default(),

                    "drive": state.fs.drive(),
                    "error": state.fs.last_error(),
                    // WinFsp 的 cleanup 不返回错误：收尾上传失败时复制方看不出来，
                    // 只能在这里把失败的写入摆出来。
                    "failedWrites": state.fs.failed_writes(),
                    // 写后异步上传队列：pending/active 表示还没落云端的文件数。
                    // 跨文件下载预取：命中的读不再走云端往返。
                    "prefetch": {
                        "hits": prefetch.0,
                        "fetched": prefetch.1,
                    },
                    "uploads": {
                        "pending": uploads.0,
                        "active": uploads.1,
                        "done": uploads.2,
                        "failed": uploads.3,
                    },
                    // Windows 上盘符挂载只走 WinFsp：自检只报告它是否就绪。
                    "client": {
                        "winfsp": winfsp.label(),
                        "winfspUsable": winfsp.usable(),
                        "problem": if winfsp.usable() {
                            None
                        } else {
                            Some("WinFsp 未就绪：盘符挂载需要它（安装包随程序分发，可在托盘/管理台一键安装）")
                        },
                    },
                },
                "elevated": state.elevated,
                "integrity": crate::mount::integrity_level(),
                "dataDir": state.data_dir.display().to_string(),
                "logFile": crate::observability::current_log_path(&state.data_dir).display().to_string(),
                "diagnostics": {
                    "logError": crate::runtime::diagnostics().log_error,
                    "trayOk": crate::runtime::diagnostics().tray_ok,
                    "trayError": crate::runtime::diagnostics().tray_error,
                },
                "requests": state.stats.requests.load(Ordering::Relaxed),
                "errors": state.stats.errors.load(Ordering::Relaxed),
                "uptimeSec": state.started_at.elapsed().as_secs(),
                "version": env!("CARGO_PKG_VERSION"),
                "update": {
                    "enabled": update_enabled,
                    "repo": update_repo,
                },
            }))
        }
        ("GET", "/api/login/qr") => {
            let qr = cmcd_core::api::auth::create_qr_session(
                &state.vfs.client().machine(),
                cmcd_core::UPSTREAM_CLIENT_VERSION,
            );
            ok(json!({
                "sessionId": qr.session_id,
                "url": qr.url,
                "svg": qr_svg(&qr.url),
            }))
        }
        ("GET", "/api/login/qr/poll") => {
            let Some(session_id) = query_param(&req, "sessionId") else {
                return fail(StatusCode::BAD_REQUEST, "NO_SESSION_ID", "缺少 sessionId");
            };
            let store = match cmcd_core::Store::open_file_backed(&state.state_path) {
                Ok(store) => store,
                Err(err) => return error_response(&err),
            };
            let anon = match cmcd_core::Client::new(Default::default(), store) {
                Ok(client) => client,
                Err(err) => return error_response(&err),
            };
            match cmcd_core::api::auth::poll_qr(&anon, &session_id).await {
                Ok(cmcd_core::api::auth::QrPoll::Waiting) => ok(json!({ "status": "waiting" })),
                Ok(cmcd_core::api::auth::QrPoll::Scanned) => ok(json!({ "status": "scanned" })),
                Ok(cmcd_core::api::auth::QrPoll::Success(session)) => {
                    let account = session.account.clone();
                    let modules = session.router_entries().len();
                    if let Err(err) = state.vfs.client().set_session(*session) {
                        return error_response(&err);
                    }
                    // 会话已经落地，"有凭证就挂载"和启动时走同一段逻辑。
                    // 映射是阻塞调用（重定向器卡住时能阻塞几十秒），放到阻塞线程池里做，
                    // 别把异步工作线程占住 —— 否则扫码轮询和上传进度会一起卡住。
                    let blocking_state = Arc::clone(&state);
                    let mounted = match tokio::task::spawn_blocking(move || {
                        crate::auto_mount(&blocking_state)
                    })
                    .await
                    {
                        Ok(Some(Ok(drive))) => {
                            info!(target: "cmcd::api", "登录后自动挂载 {drive}:");
                            Some(json!({ "drive": drive, "ok": true }))
                        }
                        Ok(Some(Err(err))) => {
                            warn!(target: "cmcd::api", "登录后自动挂载失败: {err}");
                            Some(json!({ "ok": false, "error": err }))
                        }
                        Ok(None) => None,
                        Err(err) => {
                            warn!(target: "cmcd::api", "挂载任务异常结束: {err}");
                            Some(json!({ "ok": false, "error": err.to_string() }))
                        }
                    };
                    ok(json!({
                        "status": "ok",
                        "account": account,
                        "routerModules": modules,
                        "mount": mounted,
                    }))
                }
                Err(err) => error_response(&err),
            }
        }
        // 映射是阻塞调用（重定向器卡住时能阻塞几十秒），交给阻塞线程池，
        // 别把异步工作线程占住 —— 实测挂载卡住时 `/api/status` 也会跟着超时。
        ("POST", "/api/mount") => {
            let blocking_state = Arc::clone(&state);
            match tokio::task::spawn_blocking(move || crate::auto_mount(&blocking_state)).await {
                Ok(Some(Ok(drive))) => ok(json!({ "drive": drive })),
                Ok(Some(Err(err))) => fail(StatusCode::BAD_GATEWAY, "MOUNT_FAILED", &err),
                Ok(None) => fail(
                    StatusCode::BAD_REQUEST,
                    "MOUNT_DISABLED",
                    "自动挂载已关闭，请在设置里打开",
                ),
                Err(err) => fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "MOUNT_JOIN_FAILED",
                    &format!("挂载任务异常结束：{err}"),
                ),
            }
        }
        ("POST", "/api/unmount") => match state.fs.unmount() {
            Ok(Some(drive)) => ok(json!({ "drive": drive })),
            Ok(None) => ok(json!({ "drive": null, "note": "没有挂载中的盘符" })),
            Err(err) => fail(StatusCode::BAD_GATEWAY, "UNMOUNT_FAILED", &err),
        },
        ("POST", "/api/logout") => match state.vfs.client().clear_session() {
            Ok(()) => {
                // 退出登录后挂载盘也没法用了，顺手断开我们自己的卷。
                let _ = state.fs.unmount();
                ok(json!({ "loggedIn": false }))
            }
            Err(err) => error_response(&err),
        },
        ("GET", "/api/quota") => match state.provider.quota().await {
            Ok((total, free)) => {
                ok(json!({ "total": total, "free": free, "used": total.saturating_sub(free) }))
            }
            Err(err) => error_response(&err),
        },
        ("GET", "/api/list") => {
            let target = query_param(&req, "path").unwrap_or_else(|| "/".to_string());
            let offset = query_param(&req, "offset").and_then(|v| v.parse::<usize>().ok());
            let limit = query_param(&req, "limit").and_then(|v| v.parse::<usize>().ok());
            if let (Some(offset), Some(limit)) = (offset, limit) {
                // 分页窗口：管理台先渲染首页，再继续拉后面的。
                return match state.vfs.list_dir_window(&target, offset, limit).await {
                    Ok((items, has_more)) => ok(json!({
                        "path": target,
                        "offset": offset,
                        "limit": limit,
                        "hasMore": has_more,
                        "items": items.iter().map(entry_json).collect::<Vec<_>>(),
                    })),
                    Err(err) => error_response(&err),
                };
            }
            match state.provider.list(&target).await {
                Ok(items) => {
                    let mut entries: Vec<Value> = items.iter().map(entry_json).collect();
                    entries.sort_by(|a, b| {
                        let a_dir = a["isDir"].as_bool().unwrap_or(false);
                        let b_dir = b["isDir"].as_bool().unwrap_or(false);
                        b_dir.cmp(&a_dir).then_with(|| {
                            a["name"]
                                .as_str()
                                .unwrap_or("")
                                .cmp(b["name"].as_str().unwrap_or(""))
                        })
                    });
                    ok(json!({ "path": target, "items": entries }))
                }
                Err(err) => error_response(&err),
            }
        }
        ("POST", "/api/mkdir") => {
            let body = match json_body(req).await {
                Ok(value) => value,
                Err(resp) => return resp,
            };
            let Some(target) = body.get("path").and_then(|v| v.as_str()) else {
                return fail(StatusCode::BAD_REQUEST, "NO_PATH", "缺少 path");
            };
            match state.provider.mkdir(target).await {
                Ok(()) => ok(json!({ "path": target })),
                Err(err) => error_response(&err),
            }
        }
        ("POST", "/api/rename") => {
            let body = match json_body(req).await {
                Ok(value) => value,
                Err(resp) => return resp,
            };
            let (Some(from), Some(to)) = (
                body.get("from").and_then(|v| v.as_str()),
                body.get("to").and_then(|v| v.as_str()),
            ) else {
                return fail(StatusCode::BAD_REQUEST, "NO_PATH", "缺少 from/to");
            };
            match state.provider.move_to(from, to).await {
                Ok(()) => ok(json!({ "from": from, "to": to })),
                Err(err) => error_response(&err),
            }
        }
        ("POST", "/api/move") => {
            let body = match json_body(req).await {
                Ok(value) => value,
                Err(resp) => return resp,
            };
            let (Some(from), Some(to)) = (
                body.get("from").and_then(|v| v.as_str()),
                body.get("to").and_then(|v| v.as_str()),
            ) else {
                return fail(StatusCode::BAD_REQUEST, "NO_PATH", "缺少 from/to");
            };
            match state.provider.move_to(from, to).await {
                Ok(()) => ok(json!({ "from": from, "to": to })),
                Err(err) => error_response(&err),
            }
        }
        ("POST", "/api/delete") => {
            let body = match json_body(req).await {
                Ok(value) => value,
                Err(resp) => return resp,
            };
            let Some(target) = body.get("path").and_then(|v| v.as_str()) else {
                return fail(StatusCode::BAD_REQUEST, "NO_PATH", "缺少 path");
            };
            let purge = body.get("purge").and_then(|v| v.as_bool()).unwrap_or(false);
            match state.provider.remove(target, purge).await {
                Ok(()) => ok(json!({ "path": target, "purge": purge })),
                Err(err) => error_response(&err),
            }
        }
        ("GET", "/api/download") => {
            let Some(target) = query_param(&req, "path") else {
                return fail(StatusCode::BAD_REQUEST, "NO_PATH", "缺少 path");
            };
            let entry = match state.provider.stat(&target).await {
                Ok(Some(entry)) => entry,
                Ok(None) => {
                    return fail(
                        StatusCode::NOT_FOUND,
                        "NOT_FOUND",
                        &format!("路径不存在：{target}"),
                    );
                }
                Err(err) => return error_response(&err),
            };
            if entry.is_dir {
                return match crate::zip::folder_archive(
                    Arc::clone(&state.provider),
                    &entry.path,
                    &entry.name,
                )
                .await
                {
                    Ok(response) => response,
                    Err(message) => {
                        fail(StatusCode::BAD_REQUEST, "FOLDER_DOWNLOAD_FAILED", &message)
                    }
                };
            }
            // 全流量代理：直接回文件字节（支持 Range），不再返回直链。
            let range = crate::webdav::parse_range(
                req.headers()
                    .get(hyper::header::RANGE)
                    .and_then(|v| v.to_str().ok()),
            );
            match state.provider.open(&entry.path, range).await {
                Ok(upstream) => crate::webdav::stream_from_upstream(upstream, None),
                Err(err) => error_response(&err),
            }
        }
        ("PUT", "/api/upload") => {
            let Some(target) = query_param(&req, "path") else {
                return fail(StatusCode::BAD_REQUEST, "NO_PATH", "缺少 path");
            };
            let spool = state.spool_dir.join(crate::upload::spool_name("ui"));
            if let Err(err) = crate::upload::spool(req, &spool, state.max_upload_bytes).await {
                let _ = tokio::fs::remove_file(&spool).await;
                return fail(StatusCode::BAD_REQUEST, "SPOOL_FAILED", &err.to_string());
            }
            let existed = state.provider.stat(&target).await.ok().flatten().is_some();
            let result = if existed {
                match state.provider.remove(&target, false).await {
                    Ok(()) => state.provider.upload(&target, &spool).await,
                    Err(err) => Err(err),
                }
            } else {
                state.provider.upload(&target, &spool).await
            };
            let _ = tokio::fs::remove_file(&spool).await;
            match result {
                Ok(()) => ok(json!({ "path": target, "overwritten": existed })),
                Err(err) => error_response(&err),
            }
        }
        ("GET", "/api/trash") => {
            match cmcd_core::api::file::recycle_list(state.vfs.client(), 100).await {
                Ok(items) => ok(json!({
                    "items": items.iter().map(|item| json!({
                        "fileId": item.file_id,
                        "name": item.name,
                        "size": item.size,
                    })).collect::<Vec<_>>()
                })),
                Err(err) => error_response(&err),
            }
        }
        ("GET", "/api/stats") => {
            // 界面上自动统计大小：列表里已经有 fileId，直接用 id，省掉一次路径解析。
            let target = query_param(&req, "path").unwrap_or_else(|| "/".to_string());
            let file_id = match query_param(&req, "id") {
                Some(id) => id,
                None => match state.vfs.resolve(&target).await {
                    Ok(entry) => entry.file_id,
                    Err(err) => return error_response(&err),
                },
            };
            match cmcd_core::api::file::stats_dir(state.vfs.client(), &file_id).await {
                Ok(stats) => ok(json!({
                    "path": target,
                    "dirs": stats.sub_dirs,
                    "files": stats.sub_files,
                    "size": stats.total_size,
                })),
                Err(err) => error_response(&err),
            }
        }
        ("POST", "/api/trash/restore") => {
            let body = match json_body(req).await {
                Ok(value) => value,
                Err(resp) => return resp,
            };
            let ids: Vec<String> = body
                .get("ids")
                .and_then(|v| v.as_array())
                .map(|list| {
                    list.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if ids.is_empty() {
                return fail(StatusCode::BAD_REQUEST, "NO_IDS", "缺少 ids");
            }
            match cmcd_core::api::file::restore(state.vfs.client(), &ids).await {
                Ok(()) => {
                    state.vfs.invalidate("/").await;
                    ok(json!({ "restored": ids.len() }))
                }
                Err(err) => error_response(&err),
            }
        }
        ("POST", "/api/trash/clear") => {
            match cmcd_core::api::file::clear_recycle(state.vfs.client()).await {
                Ok(()) => ok(json!({ "cleared": true })),
                Err(err) => error_response(&err),
            }
        }
        ("POST", "/api/trash/purge") => {
            let body = match json_body(req).await {
                Ok(value) => value,
                Err(resp) => return resp,
            };
            let ids: Vec<String> = body
                .get("ids")
                .and_then(|v| v.as_array())
                .map(|list| {
                    list.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if ids.is_empty() {
                return fail(StatusCode::BAD_REQUEST, "NO_IDS", "缺少 ids");
            }
            match cmcd_core::api::file::purge(state.vfs.client(), &ids).await {
                Ok(()) => ok(json!({ "purged": ids.len() })),
                Err(err) => error_response(&err),
            }
        }
        ("GET", "/api/clients") => {
            let now = std::time::Instant::now();
            let items: Vec<Value> = state
                .clients
                .snapshot()
                .into_iter()
                .map(|entry| {
                    json!({
                        "ip": entry.ip,
                        "kind": entry.kind,
                        "agent": entry.agent,
                        "requests": entry.requests,
                        "denied": entry.denied,
                        "deniedUser": entry.denied_user,
                        "onlineSec": now.duration_since(entry.last_seen).as_secs(),
                        "seenForSec": entry.last_seen.duration_since(entry.first_seen).as_secs(),
                        "lastMethod": entry.last_method,
                        "lastPath": entry.last_path,
                    })
                })
                .collect();
            ok(json!({ "items": items, "currentUser": state.user() }))
        }
        ("POST", "/api/clients/clear") => {
            state.clients.clear();
            ok(json!({ "cleared": true }))
        }
        ("GET", "/api/logs") => {
            let lines = query_param(&req, "lines")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(400)
                .clamp(20, 5000);
            let file = query_param(&req, "file")
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty());
            match crate::observability::tail(&state.data_dir, file.as_deref(), lines) {
                Ok(tail) => {
                    let files: Vec<Value> = crate::observability::list_files(&state.data_dir)
                        .into_iter()
                        .map(|item| {
                            json!({
                                "name": item.name,
                                "size": item.size,
                                "modified": item.modified,
                            })
                        })
                        .collect();
                    ok(json!({
                        "path": tail.path.display().to_string(),
                        "file": tail.file,
                        "lines": tail.lines,
                        "truncated": tail.truncated,
                        "files": files,
                    }))
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    fail(StatusCode::NOT_FOUND, "LOG_NOT_FOUND", &err.to_string())
                }
                Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => {
                    fail(StatusCode::BAD_REQUEST, "BAD_LOG_FILE", &err.to_string())
                }
                Err(err) => fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "LOG_READ_FAILED",
                    &err.to_string(),
                ),
            }
        }
        ("POST", "/api/update/check") => {
            let config = match cmcd_core::config::Config::load(&state.data_dir) {
                Ok(config) => config,
                Err(err) => return error_response(&err),
            };
            let repo = match crate::update::resolve_repo(&config.update) {
                Ok(Some(repo)) => repo,
                Ok(None) => {
                    return ok(json!({ "enabled": false, "current": env!("CARGO_PKG_VERSION") }));
                }
                Err(err) => return fail(StatusCode::BAD_REQUEST, "BAD_UPDATE_REPO", &err),
            };
            match crate::update::check(&repo, env!("CARGO_PKG_VERSION")).await {
                Ok(Some(release)) => ok(json!({
                    "enabled": true,
                    "current": env!("CARGO_PKG_VERSION"),
                    "latest": release.version,
                    "notesUrl": release.notes_url,
                })),
                Ok(None) => ok(json!({
                    "enabled": true,
                    "current": env!("CARGO_PKG_VERSION"),
                    "latest": env!("CARGO_PKG_VERSION"),
                })),
                Err(err) => fail(StatusCode::BAD_GATEWAY, "UPDATE_CHECK_FAILED", &err),
            }
        }
        ("POST", "/api/update/apply") => {
            let config = match cmcd_core::config::Config::load(&state.data_dir) {
                Ok(config) => config,
                Err(err) => return error_response(&err),
            };
            let repo = match crate::update::resolve_repo(&config.update) {
                Ok(Some(repo)) => repo,
                Ok(None) => return fail(StatusCode::BAD_REQUEST, "UPDATE_DISABLED", "更新未启用"),
                Err(err) => return fail(StatusCode::BAD_REQUEST, "BAD_UPDATE_REPO", &err),
            };
            let release = match crate::update::check(&repo, env!("CARGO_PKG_VERSION")).await {
                Ok(Some(release)) => release,
                Ok(None) => {
                    return fail(StatusCode::CONFLICT, "ALREADY_LATEST", "当前已是最新版本");
                }
                Err(err) => return fail(StatusCode::BAD_GATEWAY, "UPDATE_CHECK_FAILED", &err),
            };
            let version = release.version.clone();
            match crate::update::download(&repo, &release).await {
                Ok(path) => {
                    info!(target: "cmcd::update", version = %version, path = %path.display(), "新版本已下载");
                    ok(json!({ "version": version, "restartRequired": true }))
                }
                Err(err) => fail(StatusCode::BAD_GATEWAY, "UPDATE_DOWNLOAD_FAILED", &err),
            }
        }
        ("POST", "/api/settings") => {
            let body = match json_body(req).await {
                Ok(value) => value,
                Err(resp) => return resp,
            };
            let previous_user = state.user();
            let new_user = body
                .get("user")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or(&previous_user)
                .to_string();
            let new_password = body
                .get("password")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| state.password());

            let mut config = match cmcd_core::config::Config::load(&state.data_dir) {
                Ok(config) => config,
                Err(err) => return error_response(&err),
            };

            if new_user != previous_user || new_password != state.password() {
                if let Err(err) =
                    cmcd_core::config::set_webdav_password(&new_user, &new_password, &previous_user)
                {
                    return error_response(&err);
                }
                if let Ok(mut guard) = state.user.write() {
                    *guard = new_user.clone();
                }
                if let Ok(mut guard) = state.password.write() {
                    *guard = new_password.clone();
                }
                // HA1 与用户名、密码绑定：不重建的话 Digest 会一直按旧密码算。
                if let Ok(mut verifier) = state.verifier.write() {
                    verifier.update(&new_user, &new_password);
                }
                config.webdav.user = new_user.clone();
            }

            // 绑定地址与端口改了要重启才生效：监听器已经绑好了。
            let mut restart_required = false;
            if let Some(bind) = body.get("bind").and_then(|v| v.as_str()) {
                let bind = bind.trim();
                if !bind.is_empty() && bind != config.webdav.bind {
                    config.webdav.bind = bind.to_string();
                    restart_required = true;
                }
            }
            if let Some(port) = body.get("port").and_then(|v| v.as_u64()) {
                let port = port as u16;
                if port > 0 && port != config.webdav.port {
                    config.webdav.port = port;
                    restart_required = true;
                }
            }

            // 自动挂载：开关立即生效，盘符下次挂载时用上。
            if let Some(auto) = body.get("autoMount").and_then(|v| v.as_bool()) {
                config.mount.auto = auto;
                state.auto_mount.store(auto, Ordering::Relaxed);
            }
            if let Some(drive) = body.get("mountDrive").and_then(|v| v.as_str()) {
                let drive = drive.trim().trim_end_matches(':').to_ascii_uppercase();
                if drive.len() <= 1 {
                    config.mount.drive = drive.clone();
                    if let Ok(mut guard) = state.mount_drive.write() {
                        *guard = drive;
                    }
                }
            }

            // 并发度：队列与预取池在挂载时创建，所以改完要重启/重挂才生效。
            if let Some(value) = body.get("uploadConcurrency").and_then(|v| v.as_u64()) {
                let value = (value as usize).clamp(1, cmcd_core::config::MAX_CONCURRENCY);
                if value != config.mount.upload_concurrency {
                    config.mount.upload_concurrency = value;
                    restart_required = true;
                }
            }
            if let Some(value) = body.get("downloadConcurrency").and_then(|v| v.as_u64()) {
                let value = (value as usize).clamp(0, cmcd_core::config::MAX_CONCURRENCY);
                if value != config.mount.download_concurrency {
                    config.mount.download_concurrency = value;
                    restart_required = true;
                }
            }

            if let Err(err) = config.save(&state.data_dir) {
                return error_response(&err);
            }
            ok(json!({
                "user": new_user,
                "restartRequired": restart_required,
            }))
        }
        _ => fail(StatusCode::NOT_FOUND, "NO_ROUTE", "未知接口"),
    }
}
