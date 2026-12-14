//! HTTP Digest 认证（RFC 2617，`qop=auth`）。
//!
//! 存在的理由：给第三方 WebDAV 客户端（rclone、手机文件管理器等）一个不用明文口令的选项；`BasicAuthLevel`
//! 这条策略只约束 **Basic 走明文连接** —— 实测把它设成默认值 `1`，重定向器仍然
//! 正常发 Digest 请求，`Authorization: Digest …` 能直接通过。于是"挂载需要改注册表"
//! 这件事被彻底绕开了。
//!
//! 安全性边界（别把它当加密）：Digest 不让密码明文上线，但不加密内容、不防中间人，
//! MD5 也已偏弱；对回环地址够用，对外暴露不得只靠它。

use md5::{Digest as _, Md5};
use std::time::{SystemTime, UNIX_EPOCH};

/// 认证域。改它就等于让所有已缓存的客户端凭据失效，不要随版本变。
pub const REALM: &str = "cmcd-extension";

/// nonce 有效期。过期后回 `401 + stale=true`，客户端会无提示地重试一次。
const NONCE_TTL_SECS: u64 = 300;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn md5_hex(data: &[u8]) -> String {
    let mut hasher = Md5::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// `MD5(user ":" realm ":" password)`，十六进制。
fn ha1_hex(user: &str, realm: &str, password: &str) -> String {
    md5_hex(format!("{user}:{realm}:{password}").as_bytes())
}

/// `MD5(HA1 ":" nonce ":" nc ":" cnonce ":" qop ":" HA2)`；`qop` 为空时按 RFC 2069 老式算法。
#[allow(clippy::too_many_arguments)]
fn response_hex(
    ha1: &str,
    method: &str,
    uri: &str,
    nonce: &str,
    nc: &str,
    cnonce: &str,
    qop: &str,
) -> String {
    let ha2 = md5_hex(format!("{method}:{uri}").as_bytes());
    if qop.is_empty() {
        return md5_hex(format!("{ha1}:{nonce}:{ha2}").as_bytes());
    }
    md5_hex(format!("{ha1}:{nonce}:{nc}:{cnonce}:{qop}:{ha2}").as_bytes())
}

/// `Authorization: Digest` 里的键值对。值可能带引号，也可能不带（`nc=00000001`）。
fn parse_params(header: &str) -> Vec<(String, String)> {
    let Some(rest) = header.trim().strip_prefix_ignore_case("digest") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut key = String::new();
    let mut value = String::new();
    let mut in_quotes = false;
    let mut storing_key = true;
    for ch in rest.chars().chain(std::iter::once(',')) {
        match ch {
            '"' => in_quotes = !in_quotes,
            '=' if storing_key => storing_key = false,
            ',' if !in_quotes => {
                let k = key.trim().to_ascii_lowercase();
                if !k.is_empty() {
                    out.push((k, value.trim().to_string()));
                }
                key.clear();
                value.clear();
                storing_key = true;
            }
            _ => {
                if storing_key {
                    key.push(ch);
                } else {
                    value.push(ch);
                }
            }
        }
    }
    out
}

trait StripPrefixIgnoreCase {
    fn strip_prefix_ignore_case<'a>(&'a self, prefix: &str) -> Option<&'a str>;
}

impl StripPrefixIgnoreCase for str {
    fn strip_prefix_ignore_case<'a>(&'a self, prefix: &str) -> Option<&'a str> {
        let head = self.get(..prefix.len())?;
        if head.eq_ignore_ascii_case(prefix) {
            let rest = &self[prefix.len()..];
            Some(rest.strip_prefix(' ').unwrap_or(rest))
        } else {
            None
        }
    }
}

/// 一次 Digest 校验的结果。区分"过期"和"凭据错"很重要：前者不该算认证失败，
/// 也不该刷警告日志 —— 它是正常往返。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    /// nonce 过期/不认识：回 401 + `stale=true`，客户端会自动重试。
    Stale,
    /// 用户名或应答对不上；带上客户端声称的用户名，便于日志排查。
    Denied(String),
}

/// 服务器侧校验器：只保存 HA1（不是密码明文）与 nonce 签名密钥。
#[derive(Debug)]
pub struct Verifier {
    user: String,
    ha1: String,
    secret: [u8; 16],
}

impl Verifier {
    pub fn new(user: &str, password: &str) -> Self {
        use rand::Rng as _;
        let secret: [u8; 16] = rand::rng().random();
        Self {
            user: user.to_string(),
            ha1: ha1_hex(user, REALM, password),
            secret,
        }
    }

    /// 用户名或密码变了必须重建：HA1 与用户名、密码都绑定。
    pub fn update(&mut self, user: &str, password: &str) {
        self.user = user.to_string();
        self.ha1 = ha1_hex(user, REALM, password);
    }

    /// `WWW-Authenticate` 的值。`algorithm=MD5` 显式写出，`qop="auth"` 是重定向器发的那种。
    pub fn challenge(&self) -> String {
        format!(
            "Digest realm=\"{REALM}\", qop=\"auth\", algorithm=MD5, nonce=\"{}\"",
            self.nonce(now_secs())
        )
    }

    fn nonce(&self, issued: u64) -> String {
        use rand::Rng as _;
        let salt: [u8; 8] = rand::rng().random();
        let payload = format!("{}-{}", hex::encode(salt), issued);
        format!("{payload}-{}", self.sign(&payload))
    }

    fn sign(&self, payload: &str) -> String {
        let mut hasher = Md5::new();
        hasher.update(self.secret);
        hasher.update(payload.as_bytes());
        hex::encode(hasher.finalize())
    }

    /// nonce 分三段：随机盐、签发时间、签名。
    fn nonce_fresh(&self, nonce: &str) -> bool {
        let mut parts = nonce.rsplitn(3, '-');
        let (Some(signature), Some(issued), Some(payload_head)) =
            (parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        let payload = format!("{payload_head}-{issued}");
        if self.sign(&payload) != signature {
            return false;
        }
        let Ok(issued) = issued.parse::<u64>() else {
            return false;
        };
        now_secs().saturating_sub(issued) <= NONCE_TTL_SECS
    }

    /// `request_target` 是客户端发出去的**原始请求目标**：可能是 `/cmcc_bridge`（重定向器），
    /// 也可能是 `/api/list?path=%2F`（浏览器）。客户端算 HA2 用的是它自己那条 URI，
    /// 所以这里必须按它给的 `uri` 参数重算，并确认它确实是本次请求的目标
    /// （否则同一份应答可以被挪到别的路径上重放）。
    pub fn verify(&self, header: &str, method: &str, request_target: &str, body: &[u8]) -> Outcome {
        let params = parse_params(header);
        let get = |key: &str| {
            params
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
                .unwrap_or_default()
        };

        let user = get("username");
        let nonce = get("nonce");
        let claimed = get("response");
        if nonce.is_empty() || claimed.is_empty() {
            return Outcome::Denied(user.to_string());
        }
        if !self.nonce_fresh(nonce) {
            return Outcome::Stale;
        }
        if !constant_time_eq(user, &self.user) {
            return Outcome::Denied(user.to_string());
        }
        if !get("realm").is_empty() && get("realm") != REALM {
            return Outcome::Denied(user.to_string());
        }

        // 浏览器把查询串一起算进 Digest，重定向器只发路径：两种都要认。
        let client_uri = get("uri");
        let path_only = request_target.split('?').next().unwrap_or(request_target);
        if client_uri != request_target && client_uri != path_only {
            return Outcome::Denied(user.to_string());
        }

        let qop = get("qop");
        let expected = response_hex(
            &self.ha1,
            method,
            client_uri,
            nonce,
            get("nc"),
            get("cnonce"),
            qop,
        );
        let _ = body;
        if constant_time_eq(&expected, claimed) {
            Outcome::Ok
        } else {
            Outcome::Denied(user.to_string())
        }
    }
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    let (a, b) = (left.as_bytes(), right.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 这两组值来自本机抓到的真实握手（`Microsoft-WebDAV-MiniRedir/10.0.26300`）：
    /// 用户名 probe、密码 whatever、realm probe、方法 PROPFIND、URI /cmcc_bridge。
    /// 能对上就说明我们的算法与 Windows 客户端完全一致。
    #[test]
    fn matches_captured_windows_handshake() {
        let ha1 = ha1_hex("probe", "probe", "whatever");
        assert_eq!(ha1, "3afe41b0570403cf0b6b9f36ddd2716b");

        let first = response_hex(
            &ha1,
            "PROPFIND",
            "/cmcc_bridge",
            "abcdef0123456789",
            "00000001",
            "6983f017de0d26aff79461169dd84db2",
            "auth",
        );
        assert_eq!(first, "1e0bd4fe8e7c5094f8dea8a9a2833446");

        let second = response_hex(
            &ha1,
            "PROPFIND",
            "/cmcc_bridge",
            "abcdef0123456789",
            "00000001",
            "895249a04f23e56e34d1bca23a4ad389",
            "auth",
        );
        assert_eq!(second, "0d7b3fa71af2796172cf776b02c023cd");
    }

    #[test]
    fn parses_real_authorization_header() {
        let header = r#"Digest username="probe",realm="probe",nonce="abcdef0123456789",uri="/cmcc_bridge",cnonce="6983f017de0d26aff79461169dd84db2",nc=00000001,response="1e0bd4fe8e7c5094f8dea8a9a2833446",qop="auth""#;
        let params = parse_params(header);
        let get = |key: &str| {
            params
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
                .unwrap_or_default()
        };
        assert_eq!(get("username"), "probe");
        assert_eq!(get("nc"), "00000001");
        assert_eq!(get("qop"), "auth");
        assert_eq!(get("uri"), "/cmcc_bridge");
    }

    #[test]
    fn accepts_valid_and_rejects_tampered() {
        let verifier = Verifier::new("anglao", "anglao666");
        let challenge = verifier.challenge();
        let nonce = challenge
            .split("nonce=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_default()
            .to_string();
        let ha1 = ha1_hex("anglao", REALM, "anglao666");
        let response = response_hex(
            &ha1,
            "PROPFIND",
            "/cmcc_bridge",
            &nonce,
            "00000001",
            "c1",
            "auth",
        );
        let header = format!(
            r#"Digest username="anglao", realm="{REALM}", nonce="{nonce}", uri="/cmcc_bridge", cnonce="c1", nc=00000001, qop=auth, response="{response}""#
        );
        assert_eq!(
            verifier.verify(&header, "PROPFIND", "/cmcc_bridge", b""),
            Outcome::Ok
        );

        let tampered = header.replace(&response, "00000000000000000000000000000000");
        assert_eq!(
            verifier.verify(&tampered, "PROPFIND", "/cmcc_bridge", b""),
            Outcome::Denied("anglao".to_string())
        );

        // 换一个方法就算不出同样的应答（防重放到别的请求上）。
        assert_eq!(
            verifier.verify(&header, "PUT", "/cmcc_bridge", b""),
            Outcome::Denied("anglao".to_string())
        );
    }

    /// 浏览器会把查询串算进 HA2（`uri="/api/list?path=%2F"`），重定向器只发路径。
    /// 早先的实现在这里少算了查询串，导致"网页端账号密码正确却用不了"。
    #[test]
    fn accepts_query_string_uri() {
        let verifier = Verifier::new("anglao", "anglao666");
        let challenge = verifier.challenge();
        let nonce = challenge
            .split("nonce=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_default()
            .to_string();
        let ha1 = ha1_hex("anglao", REALM, "anglao666");
        let target = "/api/list?path=%2F";
        let response = response_hex(&ha1, "GET", target, &nonce, "00000001", "c1", "auth");
        let header = format!(
            r#"Digest username="anglao", realm="{REALM}", nonce="{nonce}", uri="{target}", cnonce="c1", nc=00000001, qop=auth, response="{response}""#
        );
        assert_eq!(verifier.verify(&header, "GET", target, b""), Outcome::Ok);
        // 同一份应答挪到别的查询串上必须被拒（防重放）。
        assert!(matches!(
            verifier.verify(&header, "GET", "/api/list?path=%2Fother", b""),
            Outcome::Denied(_)
        ));
    }

    #[test]
    fn rejects_foreign_nonce_as_stale() {
        let verifier = Verifier::new("anglao", "anglao666");
        let ha1 = ha1_hex("anglao", REALM, "anglao666");
        let response = response_hex(
            &ha1,
            "PROPFIND",
            "/",
            "deadbeef-1-0",
            "00000001",
            "c1",
            "auth",
        );
        let header = format!(
            r#"Digest username="anglao", realm="{REALM}", nonce="deadbeef-1-0", uri="/", cnonce="c1", nc=00000001, qop=auth, response="{response}""#
        );
        assert_eq!(
            verifier.verify(&header, "PROPFIND", "/", b""),
            Outcome::Stale
        );
    }
}
