//! 扫码登录：本地生成二维码会话，轮询 `/user/thirdlogin`，成功后把会话写入密钥库。

use serde_json::{Value, json};

use crate::crypto::{aes_ecb_decrypt_hex, md5_upper, sha1_upper};
use crate::error::{AppError, Result};
use crate::http::Client;
use crate::session::Session;

const CLIENT_TYPE: &str = "656";
const CPID: &str = "277";
const HASH_PREFIX: &str = "fetion.com.cn:";

/// 二维码会话：`session_id` 同时是轮询用的 `dycpwd`。
#[derive(Debug, Clone)]
pub struct QrSession {
    pub session_id: String,
    pub url: String,
}

/// 生成二维码内容（纯本地，不联网）。`cType=11` 为 PC 桌面端。
pub fn create_qr_session(machine: &str, app_version: &str) -> QrSession {
    use rand::Rng;

    let mut rng = rand::rng();
    let random: [u8; 16] = rng.random();
    let session_id = md5_upper(&hex::encode(random));
    let url = format!(
        "https://yun.139.com/w/#/qrcLogin?dID={machine}&sID={session_id}&cType=11&ver={app_version}"
    );
    QrSession { session_id, url }
}

#[derive(Debug)]
pub enum QrPoll {
    /// 还没扫（200059541）
    Waiting,
    /// 已扫码，等手机确认（200059548）
    Scanned,
    /// 登录成功，会话已带回
    Success(Box<Session>),
}

fn data_of(json: &Value) -> Option<&Value> {
    json.get("data")
}

/// 把 `thirdlogin` 的 `data`（AES-128-ECB 十六进制密文）解成会话。
pub fn session_from_login_data(data: &Value, fallback_account: &str) -> Result<Session> {
    let plain = match data {
        Value::String(hex) => aes_ecb_decrypt_hex(hex, crate::crypto::LOGIN_AES_KEY)?,
        other => other.to_string(),
    };
    let info: Value = serde_json::from_str(&plain)
        .map_err(|e| AppError::Config(format!("登录响应解密后不是 JSON：{e}")))?;

    let account = info
        .get("account")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_account)
        .to_string();

    let auth_token = info
        .get("authToken")
        .or_else(|| info.get("token"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();

    if auth_token.is_empty() {
        return Err(AppError::api("NO_TOKEN", "登录成功但响应里没有 authToken"));
    }

    Ok(Session {
        account,
        auth_token,
        router: info.get("routerInfo").cloned().unwrap_or(Value::Null),
        user_domain_id: info
            .get("userDomainId")
            .and_then(|v| v.as_u64())
            .map(|v| v.to_string())
            .or_else(|| {
                info.get("userDomainId")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            }),
        cutover_status: info.get("cutoverStatus").and_then(|v| v.as_i64()),
    })
}

/// 轮询一次扫码状态。`client` 必须是不带登录态的客户端。
pub async fn poll_qr(client: &Client, session_id: &str) -> Result<QrPoll> {
    let body = json!({
        "clientType": CLIENT_TYPE,
        "cpid": CPID,
        "dycpwd": session_id,
        "extInfo": { "ifOpenAccount": 1 },
        "loginMode": "0",
        "msisdn": "",
        "pintype": "21",
        "secinfo": sha1_upper(&format!("{HASH_PREFIX}{session_id}")),
        "verType": "2",
        "version": crate::UPSTREAM_CLIENT_VERSION,
    });

    let response = client.post("/user/thirdlogin", &body).await?;
    let Some(json) = response.json.as_ref() else {
        return Err(AppError::api("BAD_LOGIN_RESPONSE", "登录响应不是 JSON"));
    };

    let code = json
        .get("code")
        .or_else(|| json.get("resultcode"))
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default();

    match code.as_str() {
        "0000" | "200" => {
            let data = data_of(json)
                .ok_or_else(|| AppError::api("NO_LOGIN_DATA", "登录成功但响应里没有 data"))?;
            Ok(QrPoll::Success(Box::new(session_from_login_data(
                data, "",
            )?)))
        }
        // 未扫码 / 已扫码待确认
        "200059541" => Ok(QrPoll::Waiting),
        "200059548" => Ok(QrPoll::Scanned),
        other => {
            let message = json
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("登录失败");
            Err(AppError::api(other.to_string(), message.to_string()))
        }
    }
}
