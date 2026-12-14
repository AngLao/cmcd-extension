use std::time::Duration;

use base64::Engine as _;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, StatusCode};
use serde_json::Value;
use tracing::{debug, warn};

use crate::UPSTREAM_CLIENT_VERSION;
use crate::error::{AppError, Result};
use crate::session::{Session, Store};

/// 接口前缀 → 模块域名。正常由登录响应的 `routerInfo` 动态下发，这里只是兜底与引导。
struct Rule {
    prefix: &'static str,
    mod_name: Option<&'static str>,
    fallback: Option<&'static str>,
    strip_suffix: &'static [&'static str],
}

const RULES: &[Rule] = &[
    Rule {
        prefix: "/user/querySpecTokenV2",
        mod_name: Some("user"),
        fallback: None,
        strip_suffix: &["user"],
    },
    Rule {
        prefix: "/user/disk",
        mod_name: Some("user"),
        fallback: None,
        strip_suffix: &["user"],
    },
    Rule {
        prefix: "/user/version/check",
        mod_name: None,
        fallback: Some("https://user.yun.139.com"),
        strip_suffix: &[],
    },
    Rule {
        prefix: "/user",
        mod_name: None,
        fallback: Some("https://user-njs.yun.139.com"),
        strip_suffix: &[],
    },
    Rule {
        prefix: "/hcy/file/online",
        mod_name: Some("file-online"),
        fallback: None,
        strip_suffix: &[],
    },
    Rule {
        prefix: "/hcy/family",
        mod_name: Some("family"),
        fallback: None,
        strip_suffix: &[],
    },
    Rule {
        prefix: "/hcy/group",
        mod_name: Some("group"),
        fallback: None,
        strip_suffix: &[],
    },
    Rule {
        prefix: "/hcy/mutual/adapter",
        mod_name: Some("shareGroup"),
        fallback: None,
        strip_suffix: &[],
    },
    Rule {
        prefix: "/hcy",
        mod_name: Some("personal"),
        fallback: None,
        strip_suffix: &["hcy"],
    },
    Rule {
        prefix: "/yun-share",
        mod_name: Some("shared"),
        fallback: None,
        strip_suffix: &["yun-share"],
    },
    Rule {
        prefix: "/search",
        mod_name: Some("search"),
        fallback: None,
        strip_suffix: &["search"],
    },
    Rule {
        prefix: "/mount",
        mod_name: Some("mount"),
        fallback: None,
        strip_suffix: &["mount"],
    },
    Rule {
        prefix: "/orchestration",
        mod_name: None,
        fallback: Some("https://orches.yun.139.com"),
        strip_suffix: &[],
    },
    Rule {
        prefix: "/caiyun/openapi",
        mod_name: None,
        fallback: Some("https://yun.139.com"),
        strip_suffix: &[],
    },
];

fn rule_for(api_path: &str) -> Option<&'static Rule> {
    RULES
        .iter()
        .filter(|r| api_path.starts_with(r.prefix))
        .max_by_key(|r| r.prefix.len())
}

fn strip_trailing(url: &str) -> &str {
    url.trim_end_matches('/')
}

fn strip_suffix_segments<'a>(url: &'a str, segments: &[&str]) -> &'a str {
    let mut url = strip_trailing(url);
    for seg in segments {
        if let Some(stripped) = url.strip_suffix(seg) {
            url = stripped.trim_end_matches('/');
        }
    }
    url
}

/// 由接口路径 + 登录态算出完整 URL。
pub fn resolve_url(api_path: &str, session: &Session) -> Result<String> {
    let rule = rule_for(api_path).ok_or_else(|| AppError::NoRoute(api_path.to_string()))?;

    let mut base = rule
        .mod_name
        .and_then(|m| session.router_base(m))
        .unwrap_or_default();

    if base.is_empty() {
        base = rule.fallback.unwrap_or_default().to_string();
    }
    if base.is_empty() {
        return Err(AppError::MissingRoute(
            rule.mod_name.unwrap_or("unknown").to_string(),
        ));
    }

    let base = strip_suffix_segments(&base, rule.strip_suffix);
    Ok(format!("{base}{api_path}"))
}

fn basic_token(session: &Session) -> String {
    let raw = format!("pc:{}:{}", session.account, session.auth_token);
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(raw)
    )
}

/// 构造请求头。两代接口（割接前后）头契约不同，按 `cutoverStatus` 分支。
pub fn build_headers(session: &Session, store: &Store) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    let insert = |headers: &mut HeaderMap, key: &str, value: String| {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(key.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            headers.insert(name, val);
        }
    };

    insert(
        &mut headers,
        "Content-Type",
        "application/json;charset=utf-8".into(),
    );

    if !session.auth_token.is_empty() {
        let basic = basic_token(session);
        insert(&mut headers, "Authorization", basic.clone());
        insert(&mut headers, "APP_AUTH", basic);
        insert(&mut headers, "APP_CP", "pc".into());
        insert(&mut headers, "CP_VERSION", UPSTREAM_CLIENT_VERSION.into());
    }

    let device_info = store.device_info();
    insert(&mut headers, "x-yun-client-info", device_info.clone());
    insert(&mut headers, "x-DeviceInfo", device_info);

    if session.cutover_status == Some(1) {
        insert(&mut headers, "x-yun-app-channel", "10200153".into());
        insert(&mut headers, "x-yun-device-id", store.machine());
        insert(
            &mut headers,
            "x-yun-uni",
            session.user_domain_id.clone().unwrap_or_default(),
        );
        insert(&mut headers, "x-yun-market-source", "000".into());
        insert(&mut headers, "x-yun-module-type", "100".into());
        insert(&mut headers, "x-yun-svc-type", "1".into());
        insert(
            &mut headers,
            "x-ExpRoute-Code",
            format!("routeCode={},type=2", session.account),
        );
        insert(&mut headers, "x-yun-api-version", "v1".into());
    } else {
        insert(&mut headers, "x-MM-Source", "000".into());
        insert(&mut headers, "x-huawei-channelSrc", "10200153".into());
        insert(&mut headers, "x-UserAgent", "PC".into());
    }

    Ok(headers)
}

/// 一次 HTTP 往返的结果，保留原始报文以便排错。
#[derive(Debug)]
pub struct Response {
    pub http_status: u16,
    pub json: Option<Value>,
    pub text: String,
    pub tid: String,
}

/// 业务层判定：`code` 在不同代际里位置不同，统一成"成功/失败 + 错误码 + 人话消息"。
#[derive(Debug)]
pub struct Outcome {
    pub ok: bool,
    pub code: String,
    pub message: String,
    pub data: Option<Value>,
}

pub fn is_ok(json: &Value) -> bool {
    let code = json.get("code");
    let resultcode = json.get("resultcode");
    let is_zeroish = |v: Option<&Value>| {
        matches!(
            v,
            Some(Value::String(s)) if s == "0000" || s == "200" || s == "0"
        ) || matches!(v, Some(Value::Number(n)) if n.as_i64() == Some(0) || n.as_i64() == Some(200))
    };

    if is_zeroish(code) || is_zeroish(resultcode) {
        return true;
    }
    if matches!(json.get("return"), Some(Value::String(s)) if s == "0") {
        return true;
    }
    matches!(
        json.get("result").and_then(|r| r.get("resultCode")),
        Some(Value::String(s)) if s == "0"
    ) || matches!(
        json.get("result").and_then(|r| r.get("resultCode")),
        Some(Value::Number(n)) if n.as_i64() == Some(0)
    )
}

pub fn describe(res: &Response) -> Outcome {
    let Some(json) = res.json.as_ref() else {
        return Outcome {
            ok: false,
            code: "S_FAIL_HTTP".into(),
            message: format!("HTTP {}，响应不是 JSON", res.http_status),
            data: None,
        };
    };

    if is_ok(json) {
        return Outcome {
            ok: true,
            code: "S_OK".into(),
            message: String::new(),
            data: json.get("data").cloned(),
        };
    }

    let code = ["code", "resultcode", "return"]
        .iter()
        .find_map(|k| json.get(*k))
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .or_else(|| {
            json.get("result")
                .and_then(|r| r.get("resultCode"))
                .map(|v| v.to_string())
        })
        .unwrap_or_else(|| "S_FAIL".into());

    let message = ["message", "resultMsg", "desc", "summary"]
        .iter()
        .find_map(|k| json.get(*k).and_then(|v| v.as_str()))
        .map(|s| s.to_string())
        .unwrap_or_else(|| "请求失败".into());

    Outcome {
        ok: false,
        code,
        message,
        data: json.get("data").cloned(),
    }
}

/// 云盘用业务码表达"登录态失效"，HTTP 仍是 200。实测：
/// - `04000005` 认证失败
/// - `05050006` 暂无权限
pub fn is_auth_failure(code: &str) -> bool {
    matches!(code, "04000005" | "05050006" | "401" | "403")
}

/// 带登录态的云盘客户端。会话可在运行期热替换（Web 管理台扫码登录后立即生效）。
#[derive(Debug)]
pub struct Client {
    http: reqwest::Client,
    session: std::sync::RwLock<Session>,
    store: std::sync::Mutex<Store>,
    /// 云端明确回过"认证失败"后置位，用于把状态页切成"需要重新登录"。
    auth_failed: std::sync::atomic::AtomicBool,
}

impl Client {
    pub fn new(session: Session, store: Store) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            // 高并发上传时复用连接：默认空闲池太小，会频繁重连、把 TLS 握手算进每次往返。
            .pool_max_idle_per_host(256)
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_nodelay(true)
            .user_agent(UPSTREAM_CLIENT_VERSION)
            .build()
            .map_err(|e| AppError::Network(e.to_string()))?;
        Ok(Self {
            http,
            session: std::sync::RwLock::new(session),
            store: std::sync::Mutex::new(store),
            auth_failed: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub fn session(&self) -> Session {
        self.session
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub fn is_logged_in(&self) -> bool {
        !self.session().auth_token.is_empty() && !self.auth_failed()
    }

    /// 云端是否已明确回绝过当前登录态。
    pub fn auth_failed(&self) -> bool {
        self.auth_failed.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn mark_auth_failure(&self, failed: bool) {
        self.auth_failed
            .store(failed, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn account(&self) -> String {
        self.session().account
    }

    /// 设备指纹（二维码 `dID` 与 `x-yun-device-id` 用）。
    pub fn machine(&self) -> String {
        self.store
            .lock()
            .map(|store| store.machine())
            .unwrap_or_default()
    }

    /// 替换登录态并写入密钥库（token 只进系统凭据管理器）。
    pub fn set_session(&self, session: Session) -> Result<()> {
        self.mark_auth_failure(false);
        if let Ok(mut guard) = self.session.write() {
            *guard = session.clone();
        }
        let mut store = self
            .store
            .lock()
            .map_err(|_| AppError::Config("登录态存储锁已损坏".into()))?;
        store.set_session(session)
    }

    pub fn clear_session(&self) -> Result<()> {
        if let Ok(mut guard) = self.session.write() {
            *guard = Session::default();
        }
        let mut store = self
            .store
            .lock()
            .map_err(|_| AppError::Config("登录态存储锁已损坏".into()))?;
        store.clear_session()
    }

    pub async fn post(&self, api_path: &str, body: &Value) -> Result<Response> {
        let session = self.session();
        let url = resolve_url(api_path, &session)?;
        let headers = {
            let store = self
                .store
                .lock()
                .map_err(|_| AppError::Config("登录态存储锁已损坏".into()))?;
            build_headers(&session, &store)?
        };

        debug!(target: "cmcd::http", "REQ POST {api_path} body={}", truncate(&body.to_string()));

        let started = std::time::Instant::now();
        let resp = self
            .http
            .request(Method::POST, &url)
            .headers(headers)
            .body(body.to_string())
            .send()
            .await
            .map_err(|e| {
                warn!(target: "cmcd::http", "ERR POST {api_path}: {e}");
                if e.is_timeout() {
                    AppError::Network("请求超时".into())
                } else {
                    AppError::Network(e.to_string())
                }
            })?;

        let status = resp.status();
        let tid = resp
            .headers()
            .get("x-yun-tid")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let text = resp
            .text()
            .await
            .map_err(|e| AppError::Network(e.to_string()))?;
        let json = serde_json::from_str::<Value>(&text).ok();

        debug!(
            target: "cmcd::http",
            "RSP {api_path} status={} {}ms body={}",
            status.as_u16(),
            started.elapsed().as_millis(),
            truncate(&text)
        );

        Ok(Response {
            http_status: status.as_u16(),
            json,
            text,
            tid,
        })
    }

    /// 调用并归一化结果；失败时返回带错误码的 `AppError`。
    /// 云端回"认证失败/暂无权限"时统一转成 `NoSession`，让上层能提示重新登录。
    pub async fn call(&self, api_path: &str, body: &Value) -> Result<(Outcome, Response)> {
        let res = self.post(api_path, body).await?;
        let outcome = describe(&res);

        if outcome.ok {
            self.mark_auth_failure(false);
            return Ok((outcome, res));
        }

        let http_auth = matches!(res.http_status, 401 | 403);
        if http_auth || is_auth_failure(&outcome.code) {
            self.mark_auth_failure(true);
            return Err(AppError::NoSession);
        }

        Err(AppError::api(outcome.code.clone(), outcome.message.clone()))
    }

    /// 向预签名地址直传字节（EOS/OSS）。这类 URL 自带签名，不能再带云盘鉴权头。
    pub async fn put_bytes(&self, url: &str, body: Vec<u8>) -> Result<u16> {
        let resp = self
            .http
            .put(url)
            .header("Content-Type", "application/octet-stream")
            .body(body)
            .send()
            .await
            .map_err(|e| AppError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(AppError::api(
                "PART_PUT_FAILED",
                format!("分片上传失败：{}", truncate(&text)),
            ));
        }
        Ok(status)
    }

    /// 流式下载到本地文件，返回写入字节数。
    /// 暴露底层 HTTP 客户端，供 WebDAV 读中继直接流式转发。
    pub fn raw(&self) -> &reqwest::Client {
        &self.http
    }

    pub async fn download_to(&self, url: &str, dest: &std::path::Path) -> Result<u64> {
        use futures_util::StreamExt;
        use tokio::io::AsyncWriteExt;

        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| AppError::Network(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(AppError::api(
                "DOWNLOAD_FAILED",
                status_hint(resp.status()).to_string(),
            ));
        }

        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut file = tokio::fs::File::create(dest).await?;
        let mut written = 0u64;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| AppError::Network(e.to_string()))?;
            file.write_all(&chunk).await?;
            written += chunk.len() as u64;
        }
        file.flush().await?;
        Ok(written)
    }
}

/// 日志脱敏：预签名直链的签名参数不能进日志（旧实现踩过这个坑）。
pub fn sanitize_url(url: &str) -> String {
    match url.split_once('?') {
        Some((base, _query)) => format!("{base}?<masked>"),
        None => url.to_string(),
    }
}

fn truncate(text: &str) -> String {
    const LIMIT: usize = 1200;
    if text.chars().count() <= LIMIT {
        text.to_string()
    } else {
        let head: String = text.chars().take(LIMIT).collect();
        format!("{head}…({})", text.chars().count())
    }
}

/// 供地址解析与调试用：把 HTTP 状态码映射成人话。
pub fn status_hint(status: StatusCode) -> &'static str {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => "登录态可能已失效，需要重新登录",
        StatusCode::TOO_MANY_REQUESTS => "触发频控，稍后重试",
        s if s.is_server_error() => "服务端错误，可重试",
        _ => "请求失败",
    }
}
