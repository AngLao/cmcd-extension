//! WebDAV 方法实现（RFC 4918 class 1/2）。只有一个模式：GET 回 302 直链，字节不经过本机。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use bytes::Bytes;
use cmcd_core::provider::StorageProvider;
use cmcd_core::vfs::{Vfs, VfsEntry};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use tracing::{debug, info, warn};

use crate::locks::LockTable;
use crate::time;
use crate::xml;

const ALLOW: &str =
    "OPTIONS, GET, HEAD, PROPFIND, PROPPATCH, MKCOL, PUT, DELETE, COPY, MOVE, LOCK, UNLOCK";
const DAV_LEVEL: &str = "1, 2";
/// 单次请求体上限（PUT 之外的方法，例如 PROPFIND 的 XML）。
const SMALL_BODY_LIMIT: usize = 1024 * 1024;

#[derive(Debug, Default)]
pub struct Stats {
    pub requests: AtomicU64,
    pub errors: AtomicU64,
}

pub struct WebdavState {
    pub provider: Arc<dyn StorageProvider>,
    pub vfs: Arc<Vfs>,
    pub locks: LockTable,
    /// 用户名与密码可以在管理台实时改，所以用锁而不是不可变字段。
    pub user: std::sync::RwLock<String>,
    pub password: std::sync::RwLock<String>,
    /// Digest 校验器。只保存 HA1 与 nonce 密钥，同时在内存里的 `password` 是
    /// 给 Basic 客户端（浏览器 / curl / rclone）比对的。
    pub verifier: std::sync::RwLock<crate::digest::Verifier>,
    pub clients: crate::clients::ClientRegistry,
    pub data_dir: PathBuf,
    pub state_path: PathBuf,
    pub state_explicit: bool,
    pub spool_dir: PathBuf,
    pub max_upload_bytes: u64,
    pub bind: String,
    pub port: u16,
    pub started_at: std::time::Instant,
    pub stats: Stats,
    /// 本机自动挂载：首选盘符、是否开启、退出时是否断开。
    pub mount_drive: std::sync::RwLock<String>,
    pub auto_mount: std::sync::atomic::AtomicBool,
    pub disconnect_on_exit: bool,
    /// 以管理员身份运行时，映射出来的盘只有管理员进程看得见（映射属于登录会话）。
    pub elevated: bool,
    /// 盘符挂载槽位（WinFsp 后端，句柄存活期间保持挂载）。
    pub fs: crate::fsmount::MountSlot,
    /// 挂载盘里不显示的顶层目录（云盘自带的特殊目录）。
    pub hidden: Vec<String>,
    /// 写后异步上传的并发度。
    pub upload_concurrency: usize,
    /// 跨文件下载预取的并发度（0 = 关闭）。
    pub download_concurrency: usize,
    /// 挂载回调要跑在 tokio 运行时上，这里存一份句柄给同步线程用。
    pub runtime: tokio::runtime::Handle,
}

/// 响应体既可能是内存里的 XML/JSON，也可能是中继模式下的上游字节流，统一装箱。
pub(crate) type Resp = Response<UnsyncBoxBody<Bytes, std::io::Error>>;

/// 服务是否只对本机开放：只有这种情形下控制台才免认证。
fn is_loopback(bind: &str) -> bool {
    matches!(
        bind.trim(),
        "127.0.0.1" | "::1" | "[::1]" | "localhost" | "127.0.0.1:0"
    )
}

fn body_from(bytes: Vec<u8>) -> UnsyncBoxBody<Bytes, std::io::Error> {
    Full::new(Bytes::from(bytes))
        .map_err(|never| match never {})
        .boxed_unsync()
}

impl std::fmt::Debug for WebdavState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebdavState")
            .field("user", &self.user)
            .field("spool_dir", &self.spool_dir)
            .field("max_upload_bytes", &self.max_upload_bytes)
            .finish_non_exhaustive()
    }
}

impl WebdavState {
    pub fn user(&self) -> String {
        self.user
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub fn password(&self) -> String {
        self.password
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

fn build(status: StatusCode, body: Vec<u8>, headers: &[(&str, &str)]) -> Resp {
    let mut builder = Response::builder().status(status);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder
        .body(body_from(body))
        .unwrap_or_else(|_| Response::new(body_from(b"internal error".to_vec())))
}

fn empty(status: StatusCode) -> Resp {
    build(status, Vec::new(), &[])
}

fn text(status: StatusCode, message: &str) -> Resp {
    build(
        status,
        message.as_bytes().to_vec(),
        &[("Content-Type", "text/plain; charset=utf-8")],
    )
}

fn dav_error(status: StatusCode, condition: &str, message: &str) -> Resp {
    if condition.is_empty() {
        return text(status, message);
    }
    build(
        status,
        xml::error_xml(condition).into_bytes(),
        &[("Content-Type", "application/xml; charset=\"utf-8\"")],
    )
}

fn xml_body(status: StatusCode, body: String) -> Resp {
    build(
        status,
        body.into_bytes(),
        &[("Content-Type", "application/xml; charset=\"utf-8\"")],
    )
}

fn decode_basic(header: &str) -> Option<(String, String)> {
    let raw = header.trim();
    let encoded = raw
        .split_once(' ')
        .map(|(scheme, rest)| {
            if scheme.eq_ignore_ascii_case("basic") {
                rest.trim()
            } else {
                ""
            }
        })
        .unwrap_or("");
    if encoded.is_empty() {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (user, pass) = text.split_once(':')?;
    Some((user.to_string(), pass.to_string()))
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    let a = left.as_bytes();
    let b = right.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn header<'a>(req: &'a Request<Incoming>, name: &str) -> Option<&'a str> {
    req.headers().get(name).and_then(|v| v.to_str().ok())
}

/// 资源管理器给网络盘取的名字来自 UNC 里的"共享名"，所以 `\DavWWWRoot` 显示成
/// `DavWWWRoot (\\host@port)`。挂一个固定的共享名并把这一段当成根的别名剥掉，
/// 客户端不论从哪条路径进来，看到的都是云盘根。
const MOUNT_ALIAS: &str = "cmcc_bridge";

fn strip_alias(path: &str) -> String {
    let trimmed = path.trim_start_matches('/');
    let rest = match trimmed.strip_prefix(MOUNT_ALIAS) {
        Some(rest) => rest,
        None => return path.to_string(),
    };
    // 只有"整段就是 cmcc_bridge"才剥，`cmcc_bridgefoo` 这种真实目录名不能动。
    if rest.is_empty() {
        return "/".to_string();
    }
    if let Some(tail) = rest.strip_prefix('/') {
        return format!("/{tail}");
    }
    path.to_string()
}

fn path_of(req: &Request<Incoming>) -> String {
    strip_alias(req.uri().path())
}

/// Destination 头可能是绝对 URL 也可能是路径。
fn destination_of(req: &Request<Incoming>) -> Option<String> {
    let raw = header(req, "destination")?;
    let path = match raw.find("://") {
        Some(idx) => match raw[idx + 3..].find('/') {
            Some(slash) => &raw[idx + 3 + slash..],
            None => "/",
        },
        None => raw,
    };
    let path = path.split('?').next().unwrap_or(path);
    Some(strip_alias(path))
}

fn lock_tokens(req: &Request<Incoming>) -> Vec<String> {
    let mut tokens = Vec::new();
    if let Some(if_header) = header(req, "if") {
        let mut rest = if_header;
        while let Some(start) = rest.find('<') {
            let Some(end) = rest[start..].find('>') else {
                break;
            };
            tokens.push(rest[start + 1..start + end].to_string());
            rest = &rest[start + end + 1..];
        }
    }
    if let Some(token) = header(req, "lock-token") {
        tokens.push(
            token
                .trim()
                .trim_matches(|c| c == '<' || c == '>')
                .to_string(),
        );
    }
    tokens
}

async fn read_small_body(req: Request<Incoming>) -> Result<String, StatusCode> {
    let collected = req
        .into_body()
        .collect()
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .to_bytes();
    if collected.len() > SMALL_BODY_LIMIT {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    Ok(String::from_utf8_lossy(&collected).to_string())
}

/// 读请求的前置条件：命中时返回 `304`，让客户端（索引器、同步器）不必重传正文。
fn read_precondition(
    req: &Request<Incoming>,
    etag: Option<&str>,
    mtime: &str,
) -> Option<StatusCode> {
    if let Some(if_none_match) = header(req, "if-none-match") {
        let list: Vec<&str> = if_none_match.split(',').map(str::trim).collect();
        let matched = match etag {
            Some(current) => list.contains(&"*") || list.contains(&current),
            None => false,
        };
        if matched {
            return Some(StatusCode::NOT_MODIFIED);
        }
    }
    if let Some(since) = header(req, "if-modified-since") {
        // 客户端通常原样回传我们给的 Last-Modified，字符串相等即视为未修改。
        if !mtime.is_empty() && since.trim().eq_ignore_ascii_case(&time::rfc1123(mtime)) {
            return Some(StatusCode::NOT_MODIFIED);
        }
    }
    if let Some(if_match) = header(req, "if-match") {
        let list: Vec<&str> = if_match.split(',').map(str::trim).collect();
        let ok = match etag {
            Some(current) => list.contains(&"*") || list.contains(&current),
            None => false,
        };
        if !ok {
            return Some(StatusCode::PRECONDITION_FAILED);
        }
    }
    None
}

fn precondition_status(req: &Request<Incoming>, etag: Option<&str>) -> Option<StatusCode> {
    if let Some(if_none_match) = header(req, "if-none-match") {
        let list: Vec<&str> = if_none_match.split(',').map(str::trim).collect();
        if list.contains(&"*") {
            if etag.is_some() {
                return Some(StatusCode::PRECONDITION_FAILED);
            }
        } else if let Some(current) = etag {
            if list.contains(&current) {
                return Some(StatusCode::PRECONDITION_FAILED);
            }
        }
    }
    if let Some(if_match) = header(req, "if-match") {
        let list: Vec<&str> = if_match.split(',').map(str::trim).collect();
        if list.contains(&"*") {
            if etag.is_none() {
                return Some(StatusCode::PRECONDITION_FAILED);
            }
        } else if let Some(current) = etag {
            if !list.contains(&current) {
                return Some(StatusCode::PRECONDITION_FAILED);
            }
        }
    }
    None
}

/* ---------------- 各方法 ---------------- */

async fn handle_options() -> Resp {
    build(
        StatusCode::OK,
        Vec::new(),
        &[
            ("DAV", DAV_LEVEL),
            ("Allow", ALLOW),
            ("MS-Author-Via", "DAV"),
            ("Accept-Ranges", "bytes"),
        ],
    )
}

async fn handle_propfind(state: &WebdavState, req: Request<Incoming>) -> Resp {
    let path = Vfs::normalize(&path_of(&req)).unwrap_or_else(|_| "/".to_string());
    let depth = header(&req, "depth")
        .unwrap_or("infinity")
        .to_ascii_lowercase();
    if depth == "infinity" {
        return dav_error(
            StatusCode::FORBIDDEN,
            "propfind-finite-depth",
            "不支持 Depth: infinity",
        );
    }

    let Some(entry) = state.provider.stat(&path).await.ok().flatten() else {
        return empty(StatusCode::NOT_FOUND);
    };

    let body = read_small_body(req).await.unwrap_or_default();
    let request = xml::parse_propfind(&body);

    let quota = if entry.path == "/" {
        state.provider.quota().await.ok()
    } else {
        None
    };

    let mut responses = vec![xml::build_response(&entry, &request, quota, &state.locks)];
    if depth == "1" && entry.is_dir {
        if let Ok(children) = state.provider.list(&path).await {
            for child in children {
                responses.push(xml::build_response(&child, &request, None, &state.locks));
            }
        }
    }

    xml_body(StatusCode::MULTI_STATUS, xml::multistatus(&responses))
}

async fn handle_proppatch(state: &WebdavState, req: Request<Incoming>) -> Resp {
    let path = Vfs::normalize(&path_of(&req)).unwrap_or_else(|_| "/".to_string());
    let Some(entry) = state.provider.stat(&path).await.ok().flatten() else {
        return empty(StatusCode::NOT_FOUND);
    };
    if state
        .locks
        .conflict_for(&path, &lock_tokens(&req))
        .is_some()
    {
        return dav_error(
            StatusCode::LOCKED,
            "lock-token-submitted",
            "路径被锁定，需提供锁令牌",
        );
    }

    let body = read_small_body(req).await.unwrap_or_default();
    let new_name = extract_displayname(&body);
    let mut ok_props = Vec::new();
    let mut failed_props = Vec::new();

    match new_name {
        Some(name) if path != "/" && !name.is_empty() && !name.contains('/') => {
            let parent = Vfs::parent_of(&path).unwrap_or_else(|| "/".to_string());
            let target = Vfs::join(&parent, &name);
            match state.provider.move_to(&path, &target).await {
                Ok(()) => {
                    let _ = entry;
                    ok_props.push("displayname");
                }
                Err(err) => {
                    warn!(target: "cmcd::webdav", "PROPPATCH 改名失败 {path} -> {target}: {err}");
                    failed_props.push("displayname");
                }
            }
        }
        _ => failed_props.push("displayname"),
    }

    let href = xml::encode_href(&path);
    let mut response = format!("<D:response><D:href>{}</D:href>", xml::esc(&href));
    if !ok_props.is_empty() {
        let props: String = ok_props.iter().map(|n| format!("<D:{n}/>")).collect();
        response.push_str(&format!(
            "<D:propstat><D:prop>{props}</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>"
        ));
    }
    if !failed_props.is_empty() {
        let props: String = failed_props.iter().map(|n| format!("<D:{n}/>")).collect();
        response.push_str(&format!(
            "<D:propstat><D:prop>{props}</D:prop><D:status>HTTP/1.1 403 Forbidden</D:status></D:propstat>"
        ));
    }
    response.push_str("</D:response>");

    xml_body(StatusCode::MULTI_STATUS, xml::multistatus(&[response]))
}

fn extract_displayname(body: &str) -> Option<String> {
    let lower = body.to_ascii_lowercase();
    let start = lower.find("<d:displayname")?;
    let open_end = lower[start..].find('>')? + start + 1;
    let close = lower[open_end..].find("</d:displayname")? + open_end;
    Some(body[open_end..close].trim().to_string())
}

async fn handle_mkcol(state: &WebdavState, req: Request<Incoming>) -> Resp {
    let path = Vfs::normalize(&path_of(&req)).unwrap_or_else(|_| "/".to_string());
    if path == "/" {
        return empty(StatusCode::METHOD_NOT_ALLOWED);
    }
    let body = read_small_body(req).await.unwrap_or_default();
    if !body.trim().is_empty() {
        return empty(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    if state.provider.stat(&path).await.ok().flatten().is_some() {
        return empty(StatusCode::METHOD_NOT_ALLOWED);
    }
    let parent = Vfs::parent_of(&path).unwrap_or_else(|| "/".to_string());
    match state.provider.stat(&parent).await {
        Ok(Some(entry)) if entry.is_dir => {}
        _ => return empty(StatusCode::CONFLICT),
    }

    match state.provider.mkdir(&path).await {
        Ok(()) => {
            info!(target: "cmcd::webdav", "MKCOL {path}");
            empty(StatusCode::CREATED)
        }
        Err(err) => {
            warn!(target: "cmcd::webdav", "MKCOL 失败 {path}: {err}");
            text(StatusCode::BAD_GATEWAY, &err.to_string())
        }
    }
}

async fn handle_head(state: &WebdavState, req: Request<Incoming>) -> Resp {
    let path = Vfs::normalize(&path_of(&req)).unwrap_or_else(|_| "/".to_string());
    let Some(entry) = state.provider.stat(&path).await.ok().flatten() else {
        return empty(StatusCode::NOT_FOUND);
    };
    if entry.is_dir {
        return empty(StatusCode::METHOD_NOT_ALLOWED);
    }
    let mtime = if entry.mtime.is_empty() {
        time::now_iso_utc()
    } else {
        entry.mtime.clone()
    };
    let len = entry.size.to_string();
    let ctype = xml::content_type(&entry.name, false);
    let last_modified = time::rfc1123(&mtime);
    build(
        StatusCode::OK,
        Vec::new(),
        &[
            ("Content-Type", &ctype),
            ("Content-Length", &len),
            ("ETag", &entry.etag),
            ("Last-Modified", &last_modified),
            ("Accept-Ranges", "bytes"),
        ],
    )
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// 集合的 GET 返回一个最小 HTML 列表：浏览器能直接浏览，客户端也不会再拿到 405。
fn html_listing(path: &str, items: &[VfsEntry]) -> String {
    let mut body = String::from(
        "<!doctype html><meta charset=\"utf-8\"><title>cmcd-extension · 目录</title>\
         <style>body{font-family:system-ui;margin:24px}li{line-height:1.8}a{color:#1a73e8;text-decoration:none}</style>\
         <h3>目录列表</h3><ul>",
    );
    if path != "/" {
        let parent = Vfs::parent_of(path).unwrap_or_else(|| "/".to_string());
        body.push_str(&format!(
            "<li><a href=\"{}\">..</a></li>",
            html_escape(&parent)
        ));
    }
    for item in items {
        let name = html_escape(&item.name);
        let href = html_escape(&item.path);
        if item.is_dir {
            body.push_str(&format!("<li>📁 <a href=\"{href}/\">{name}/</a></li>"));
        } else {
            body.push_str(&format!(
                "<li>📄 <a href=\"{href}\">{name}</a> <small>{}</small></li>",
                item.size
            ));
        }
    }
    body.push_str("</ul>");
    body
}

async fn handle_get(state: &WebdavState, req: Request<Incoming>) -> Resp {
    let path = Vfs::normalize(&path_of(&req)).unwrap_or_else(|_| "/".to_string());
    let Some(entry) = state.provider.stat(&path).await.ok().flatten() else {
        return empty(StatusCode::NOT_FOUND);
    };
    if entry.is_dir {
        // 资源管理器某些视图和浏览器会直接 GET 一个集合；回 405 会被显示成"磁盘错误"。
        return match state.vfs.list_dir(&path).await {
            Ok(items) => build(
                StatusCode::OK,
                html_listing(&path, &items).into_bytes(),
                &[("Content-Type", "text/html; charset=utf-8")],
            ),
            Err(err) => text(StatusCode::BAD_GATEWAY, &err.to_string()),
        };
    }
    if let Some(status) = read_precondition(&req, Some(&entry.etag), &entry.mtime) {
        return empty(status);
    }

    // 全流量代理：字节从云盘经本进程转发（不再 302 到直链）。
    // 直链会过期、可能被外传，而且随机 `Range` 读取只有代理转发才稳。
    let range = parse_range(
        req.headers()
            .get(hyper::header::RANGE)
            .and_then(|v| v.to_str().ok()),
    );

    match state.provider.open(&path, range).await {
        Ok(upstream) => stream_from_upstream(upstream, Some(&entry.etag)),
        Err(err) => {
            warn!(target: "cmcd::webdav", "GET {path} 打开上游失败: {err}");
            text(StatusCode::BAD_GATEWAY, &err.to_string())
        }
    }
}

/// 只认单段 `bytes=start-end` / `bytes=start-`；多段或语法不对就退回整文件。
pub(crate) fn parse_range(raw: Option<&str>) -> Option<(u64, Option<u64>)> {
    let spec = raw?.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start, end) = spec.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end = match end.trim() {
        "" => None,
        text => Some(text.parse::<u64>().ok()?),
    };
    Some((start, end))
}

fn build_stream(
    status: StatusCode,
    body: UnsyncBoxBody<Bytes, std::io::Error>,
    headers: &[(String, String)],
) -> Resp {
    let mut builder = Response::builder().status(status);
    for (name, value) in headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    builder
        .body(body)
        .unwrap_or_else(|_| Response::new(body_from(b"internal error".to_vec())))
}

/// 把上游响应原样转发给客户端：206 + `Content-Range` 也一并透传。
pub(crate) fn stream_from_upstream(upstream: reqwest::Response, etag: Option<&str>) -> Resp {
    use futures_util::TryStreamExt as _;
    use http_body_util::StreamBody;
    use hyper::body::Frame;

    let status = if upstream.status() == StatusCode::PARTIAL_CONTENT {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let mut headers: Vec<(String, String)> =
        vec![("Accept-Ranges".to_string(), "bytes".to_string())];
    if let Some(etag) = etag {
        headers.push(("ETag".to_string(), etag.to_string()));
    }
    for name in [
        hyper::header::CONTENT_LENGTH,
        hyper::header::CONTENT_RANGE,
        hyper::header::CONTENT_TYPE,
    ] {
        if let Some(value) = upstream.headers().get(&name).and_then(|v| v.to_str().ok()) {
            headers.push((name.as_str().to_string(), value.to_string()));
        }
    }
    let body = UnsyncBoxBody::new(StreamBody::new(
        upstream
            .bytes_stream()
            .map_ok(Frame::data)
            .map_err(std::io::Error::other),
    ));
    build_stream(status, body, &headers)
}

async fn handle_put(state: &WebdavState, req: Request<Incoming>) -> Resp {
    let path = Vfs::normalize(&path_of(&req)).unwrap_or_else(|_| "/".to_string());
    if path == "/" {
        return empty(StatusCode::METHOD_NOT_ALLOWED);
    }
    let parent = Vfs::parent_of(&path).unwrap_or_else(|| "/".to_string());
    match state.provider.stat(&parent).await {
        Ok(Some(entry)) if entry.is_dir => {}
        _ => return empty(StatusCode::CONFLICT),
    }
    if state
        .locks
        .conflict_for(&path, &lock_tokens(&req))
        .is_some()
    {
        return dav_error(
            StatusCode::LOCKED,
            "lock-token-submitted",
            "路径被锁定，需提供锁令牌",
        );
    }

    let existing = state.provider.stat(&path).await.ok().flatten();
    let existing_etag = existing.as_ref().map(|e| e.etag.clone());
    if let Some(status) = precondition_status(&req, existing_etag.as_deref()) {
        return empty(status);
    }

    // 请求体先落临时文件：四步上传需要先知道大小与 sha256。
    let spool = state.spool_dir.join(crate::upload::spool_name("put"));
    if let Err(err) = crate::upload::spool(req, &spool, state.max_upload_bytes).await {
        let _ = tokio::fs::remove_file(&spool).await;
        return spool_failure(&err);
    }

    let result = upload_spooled(state, &path, &spool, existing.is_some()).await;
    let _ = tokio::fs::remove_file(&spool).await;

    match result {
        Ok(()) => {
            info!(target: "cmcd::webdav", "PUT {path} 完成");
            let created = state.provider.stat(&path).await.ok().flatten();
            match created {
                Some(entry) if existing.is_some() => {
                    build(StatusCode::NO_CONTENT, Vec::new(), &[("ETag", &entry.etag)])
                }
                Some(entry) => build(StatusCode::CREATED, Vec::new(), &[("ETag", &entry.etag)]),
                None => empty(if existing.is_some() {
                    StatusCode::NO_CONTENT
                } else {
                    StatusCode::CREATED
                }),
            }
        }
        Err(err) => text(StatusCode::BAD_GATEWAY, &err.to_string()),
    }
}

fn spool_failure(err: &crate::upload::SpoolError) -> Resp {
    use crate::upload::SpoolError;

    match err {
        SpoolError::TooLarge => text(StatusCode::PAYLOAD_TOO_LARGE, &err.to_string()),
        SpoolError::Body(_) => text(StatusCode::BAD_REQUEST, &err.to_string()),
        SpoolError::Io(_) => text(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn upload_spooled(
    state: &WebdavState,
    path: &str,
    spool: &Path,
    _existed: bool,
) -> Result<(), cmcd_core::AppError> {
    // 覆盖语义统一由 provider 处理（先删后传 + 云端改名回正）。
    state.provider.replace(path, spool).await
}
async fn handle_delete(state: &WebdavState, req: Request<Incoming>) -> Resp {
    let path = Vfs::normalize(&path_of(&req)).unwrap_or_else(|_| "/".to_string());
    if path == "/" {
        return empty(StatusCode::FORBIDDEN);
    }
    let Some(entry) = state.provider.stat(&path).await.ok().flatten() else {
        return empty(StatusCode::NOT_FOUND);
    };
    if state
        .locks
        .conflict_for(&path, &lock_tokens(&req))
        .is_some()
    {
        return dav_error(
            StatusCode::LOCKED,
            "lock-token-submitted",
            "路径被锁定，需提供锁令牌",
        );
    }
    if let Some(status) = precondition_status(&req, Some(&entry.etag)) {
        return empty(status);
    }

    match state.provider.remove(&path, false).await {
        Ok(()) => {
            info!(target: "cmcd::webdav", "DELETE {path}");
            empty(StatusCode::NO_CONTENT)
        }
        Err(err) => text(StatusCode::BAD_GATEWAY, &err.to_string()),
    }
}

async fn handle_copy_move(state: &WebdavState, req: Request<Incoming>, is_move: bool) -> Resp {
    let src = Vfs::normalize(&path_of(&req)).unwrap_or_else(|_| "/".to_string());
    let Some(dest) = destination_of(&req).map(|d| Vfs::normalize(&d).unwrap_or(d)) else {
        return dav_error(
            StatusCode::BAD_REQUEST,
            "missing-destination",
            "缺少 Destination 头",
        );
    };
    if src == "/" {
        return empty(StatusCode::FORBIDDEN);
    }
    if dest == "/" {
        return empty(StatusCode::CONFLICT);
    }
    let Some(source) = state.provider.stat(&src).await.ok().flatten() else {
        return empty(StatusCode::NOT_FOUND);
    };
    if state.locks.conflict_for(&src, &lock_tokens(&req)).is_some() {
        return dav_error(StatusCode::LOCKED, "lock-token-submitted", "源路径被锁定");
    }
    let depth = header(&req, "depth")
        .unwrap_or("infinity")
        .to_ascii_lowercase();
    if (is_move && depth == "0") || (!is_move && depth == "0" && source.is_dir) {
        return dav_error(StatusCode::FORBIDDEN, "invalid-depth", "Depth 不允许为 0");
    }

    let dest_parent = Vfs::parent_of(&dest).unwrap_or_else(|| "/".to_string());
    match state.provider.stat(&dest_parent).await {
        Ok(Some(entry)) if entry.is_dir => {}
        _ => return empty(StatusCode::CONFLICT),
    }
    if state
        .locks
        .conflict_for(&dest, &lock_tokens(&req))
        .is_some()
    {
        return dav_error(StatusCode::LOCKED, "lock-token-submitted", "目标路径被锁定");
    }

    let dest_existing = state.provider.stat(&dest).await.ok().flatten().is_some();
    let overwrite = header(&req, "overwrite")
        .map(|v| !v.eq_ignore_ascii_case("F"))
        .unwrap_or(true);
    if dest_existing && !overwrite {
        return empty(StatusCode::PRECONDITION_FAILED);
    }
    if dest_existing {
        if let Err(err) = state.provider.remove(&dest, false).await {
            return text(StatusCode::BAD_GATEWAY, &err.to_string());
        }
    }

    let result = if is_move {
        state.provider.move_to(&src, &dest).await
    } else {
        state.provider.copy(&src, &dest).await
    };

    match result {
        Ok(()) => {
            info!(target: "cmcd::webdav", "{} {src} -> {dest}", if is_move { "MOVE" } else { "COPY" });
            empty(if dest_existing {
                StatusCode::NO_CONTENT
            } else {
                StatusCode::CREATED
            })
        }
        Err(err) => text(StatusCode::BAD_GATEWAY, &err.to_string()),
    }
}

async fn handle_lock(state: &WebdavState, req: Request<Incoming>) -> Resp {
    let path = Vfs::normalize(&path_of(&req)).unwrap_or_else(|_| "/".to_string());
    if state.provider.stat(&path).await.ok().flatten().is_none() {
        return empty(StatusCode::NOT_FOUND);
    }

    // 头要先读完再消费 body。
    let depth_infinity = !matches!(header(&req, "depth"), Some(d) if d == "0");
    let timeout_sec = header(&req, "timeout")
        .and_then(|raw| {
            let lower = raw.to_ascii_lowercase();
            let idx = lower.find("second-")? + "second-".len();
            raw[idx..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(1800)
        .min(86_400);

    let body = read_small_body(req).await.unwrap_or_default();
    let owner = extract_displayname(&body)
        .or_else(|| {
            let lower = body.to_ascii_lowercase();
            let start = lower.find("<d:owner")?;
            let open_end = lower[start..].find('>')? + start + 1;
            let close = lower[open_end..].find("</d:owner")? + open_end;
            Some(body[open_end..close].trim().to_string())
        })
        .unwrap_or_default();
    let shared = body.to_ascii_lowercase().contains("shared");

    let Some(lock) = state
        .locks
        .acquire(&path, depth_infinity, !shared, &owner, timeout_sec)
    else {
        return dav_error(
            StatusCode::LOCKED,
            "no-conflicting-lock",
            "路径已被其它客户端加锁",
        );
    };

    let discovery = state.locks.discovery_xml(&path);
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:prop xmlns:D=\"DAV:\">{discovery}</D:prop>"
    );
    let lock_token = format!("<{}>", lock.token);
    build(
        StatusCode::OK,
        body.into_bytes(),
        &[
            ("Content-Type", "application/xml; charset=\"utf-8\""),
            ("Lock-Token", &lock_token),
        ],
    )
}

async fn handle_unlock(state: &WebdavState, req: Request<Incoming>) -> Resp {
    let path = Vfs::normalize(&path_of(&req)).unwrap_or_else(|_| "/".to_string());
    let Some(raw) = header(&req, "lock-token") else {
        return dav_error(
            StatusCode::BAD_REQUEST,
            "lock-token-matches-request-uri",
            "缺少 Lock-Token 头",
        );
    };
    let token = raw
        .trim()
        .trim_matches(|c| c == '<' || c == '>')
        .to_string();
    match state.locks.by_token(&token) {
        Some(lock) if lock.path == path => {
            state.locks.release(&token);
            empty(StatusCode::NO_CONTENT)
        }
        _ => dav_error(
            StatusCode::CONFLICT,
            "lock-token-matches-request-uri",
            "锁令牌与路径不匹配",
        ),
    }
}

/* ---------------- 分发 ---------------- */

/// 所有 WebDAV 请求的统一入口：先记账，出问题时一行日志就能定位。
pub async fn handle(
    state: Arc<WebdavState>,
    req: Request<Incoming>,
    peer: std::net::SocketAddr,
) -> Resp {
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let resp = handle_inner(state, req, peer).await;
    let status = resp.status().as_u16();
    // 401 是 Basic 认证的正常第一次往返（客户端总是先不带凭据问一次，拿到挑战再重发）；
    // 真正的认证失败另有「认证失败」那条 WARN，不用把挑战也报成警告。
    if status >= 400 && status != 401 {
        warn!(target: "cmcd::webdav", "{method} {path} -> {status}");
    } else {
        debug!(target: "cmcd::webdav", "{method} {path} -> {status}");
    }
    resp
}

/// 把请求体读干净再回应。
///
/// Windows 的 WebDAV 重定向器给 PUT 带正文时**不带凭据**（正文在新连接上），
/// 我们若在没读正文的情况下直接回 401 并关掉连接，它就没法把正文重放一遍，
/// 只会报"指定的服务器无法运行请求的操作"，写入因此全部失败。
/// 先把正文收下来（丢弃），连接保持可用，它的重试才能带上凭据、内容完整送达。
async fn drain_body(body: Incoming) {
    use http_body_util::BodyExt as _;

    let mut body = body;
    let mut total: u64 = 0;
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else { break };
        if let Some(data) = frame.data_ref() {
            total += data.len() as u64;
        }
        // 上限只是防止流氓客户端把内存/时间吃光，正常 PUT 不会到这里。
        if total > 512 * 1024 * 1024 {
            break;
        }
    }
}

async fn handle_inner(
    state: Arc<WebdavState>,
    req: Request<Incoming>,
    peer: std::net::SocketAddr,
) -> Resp {
    state.stats.requests.fetch_add(1, Ordering::Relaxed);

    // 健康检查不需要认证：给监控/脚本用，只暴露最少信息。
    if req.method().as_str().eq_ignore_ascii_case("GET") && req.uri().path() == "/healthz" {
        let body = serde_json::json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "loggedIn": state.vfs.client().is_logged_in(),
            "uptimeSec": state.started_at.elapsed().as_secs(),
        })
        .to_string();
        return build(
            StatusCode::OK,
            body.into_bytes(),
            &[("Content-Type", "application/json; charset=utf-8")],
        );
    }

    // 控制台与本地控制面（`/`、`/api/*`）不再走账户认证：它们只服务于本机浏览器，
    // 认证只会变成多余的登录弹窗。WebDAV 数据面（第三方客户端用的那条）仍然要认证。
    // 一旦绑到非回环地址，控制面也跟着要认证——否则同一局域网里谁都能调删除接口。
    let local_only = is_loopback(&state.bind);
    if local_only {
        let api_path = req.uri().path().to_string();
        if api_path.starts_with("/api/") {
            return crate::api::handle(state, req).await;
        }
        if matches!(req.method().as_str(), "GET" | "HEAD") {
            if let Some((body, content_type)) = crate::ui::resource(&api_path) {
                // 前端是编进 exe 的：换了版本必须让浏览器重新取，不能吃本地缓存。
                return build(
                    StatusCode::OK,
                    body.as_bytes().to_vec(),
                    &[
                        ("Content-Type", content_type),
                        ("Cache-Control", "no-store, must-revalidate"),
                    ],
                );
            }
            if let Some((bytes, content_type)) = crate::ui::icon(&api_path) {
                return build(
                    StatusCode::OK,
                    bytes.to_vec(),
                    &[
                        ("Content-Type", content_type),
                        ("Cache-Control", "max-age=86400"),
                    ],
                );
            }
        }
    }

    let unauthorized = |reason: &str, stale: bool| -> Resp {
        let challenge = state
            .verifier
            .read()
            .map(|verifier| {
                let base = verifier.challenge();
                if stale {
                    format!("{base}, stale=true")
                } else {
                    base
                }
            })
            .unwrap_or_else(|_| format!("Digest realm=\"{}\"", crate::digest::REALM));
        build(
            StatusCode::UNAUTHORIZED,
            reason.as_bytes().to_vec(),
            &[
                ("WWW-Authenticate", challenge.as_str()),
                (
                    "WWW-Authenticate",
                    "Basic realm=\"cmcd-extension\", charset=\"UTF-8\"",
                ),
                ("Content-Type", "text/plain; charset=utf-8"),
            ],
        )
    };

    let client_ip = match peer.ip() {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => v6.to_string(),
    };
    let agent = header(&req, "user-agent").unwrap_or("").to_string();
    let req_method = req.method().as_str().to_ascii_uppercase();
    let req_path = req.uri().path().to_string();
    let authorization = header(&req, "authorization")
        .unwrap_or_default()
        .to_string();
    let authorization = authorization.trim();

    // 两种认证同时提供：Digest 给 Windows 重定向器（实测它在两种挑战里优先选 Digest，
    // 且不受 BasicAuthLevel 限制），Basic 留给浏览器管理台、curl、rclone。
    if authorization
        .get(..7)
        .is_some_and(|head| head.eq_ignore_ascii_case("digest "))
    {
        // Digest 的 uri 字段必须是客户端发出去的**原始路径**（例如 `/cmcc_bridge`），
        // 不能用剥掉挂载别名之后的路径，否则应答永远对不上。
        // 必须传「path?query」的原始请求目标：浏览器会把查询串算进 Digest 的 HA2。
        let request_target = req
            .uri()
            .path_and_query()
            .map(|value| value.as_str().to_string())
            .unwrap_or_else(|| req_path.clone());
        let outcome = match state.verifier.read() {
            Ok(verifier) => verifier.verify(authorization, &req_method, &request_target, &[]),
            Err(_) => crate::digest::Outcome::Denied(String::new()),
        };
        match outcome {
            crate::digest::Outcome::Ok => {}
            crate::digest::Outcome::Stale => {
                // nonce 过期是正常往返：回 stale=true，客户端会无提示重试。
                state.clients.record(
                    &client_ip,
                    &agent,
                    &req_method,
                    &req_path,
                    crate::clients::AuthOutcome::Challenged,
                );
                drain_body(req.into_body()).await;
                return unauthorized("凭据已过期", true);
            }
            crate::digest::Outcome::Denied(user) => {
                state.clients.record(
                    &client_ip,
                    &agent,
                    &req_method,
                    &req_path,
                    crate::clients::AuthOutcome::Denied(&user),
                );
                warn!(
                    target: "cmcd::webdav",
                    "Digest 认证失败 user={user} from={client_ip}（客户端用的密码与应用密码不一致：若是手工映射，请改用管理台的挂载按钮，或先 cmdkey /delete:127.0.0.1:端口 再试）"
                );
                state.stats.errors.fetch_add(1, Ordering::Relaxed);
                return unauthorized("认证失败", false);
            }
        }
    } else if let Some((user, pass)) = decode_basic(authorization) {
        if !constant_time_eq(&user, &state.user()) || !constant_time_eq(&pass, &state.password()) {
            state.clients.record(
                &client_ip,
                &agent,
                &req_method,
                &req_path,
                crate::clients::AuthOutcome::Denied(&user),
            );
            // Windows 重定向器会先发一次「带空 Basic 头的预检」拿 401 挑战，那是正常往返，
            // 不是凭据错；只有真送了用户名才算认证失败，否则日志里会淹掉真正的问题。
            if user.is_empty() {
                tracing::debug!(target: "cmcd::webdav", "无凭据预检 from={client_ip}");
            } else {
                warn!(target: "cmcd::webdav", "认证失败 user={user} from={client_ip}");
            }
            state.stats.errors.fetch_add(1, Ordering::Relaxed);
            drain_body(req.into_body()).await;
            return unauthorized("认证失败", false);
        }
    } else {
        state.clients.record(
            &client_ip,
            &agent,
            &req_method,
            &req_path,
            crate::clients::AuthOutcome::Challenged,
        );
        drain_body(req.into_body()).await;
        return unauthorized("需要认证", false);
    }
    state.clients.record(
        &client_ip,
        &agent,
        &req_method,
        &req_path,
        crate::clients::AuthOutcome::Ok,
    );

    // 绑到非回环地址时控制台要认证，认证通过后同样给图标，别让请求落到云盘路径上。
    if matches!(req_method.as_str(), "GET" | "HEAD")
        && let Some((bytes, content_type)) = crate::ui::icon(&req_path)
    {
        return build(
            StatusCode::OK,
            bytes.to_vec(),
            &[
                ("Content-Type", content_type),
                ("Cache-Control", "max-age=86400"),
            ],
        );
    }

    // 未登录时 WebDAV 一律 503，客户端会明确知道"服务在，但后端没登录"。
    if !state.vfs.client().is_logged_in() {
        return text(
            StatusCode::SERVICE_UNAVAILABLE,
            "未登录：请打开 http://<host>:<port>/ 扫码登录后再挂载",
        );
    }

    let response = match req_method.as_str() {
        "OPTIONS" => handle_options().await,
        "PROPFIND" => handle_propfind(&state, req).await,
        "PROPPATCH" => handle_proppatch(&state, req).await,
        "MKCOL" => handle_mkcol(&state, req).await,
        "HEAD" => handle_head(&state, req).await,
        "GET" => handle_get(&state, req).await,
        "PUT" => handle_put(&state, req).await,
        "DELETE" => handle_delete(&state, req).await,
        "COPY" => handle_copy_move(&state, req, false).await,
        "MOVE" => handle_copy_move(&state, req, true).await,
        "LOCK" => handle_lock(&state, req).await,
        "UNLOCK" => handle_unlock(&state, req).await,
        _ => build(
            StatusCode::METHOD_NOT_ALLOWED,
            Vec::new(),
            &[("Allow", ALLOW)],
        ),
    };

    if response.status().is_server_error() {
        state.stats.errors.fetch_add(1, Ordering::Relaxed);
    }
    response
}
