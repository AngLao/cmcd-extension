//! 客户端登记：谁在挂载、谁在访问。
//!
//! 按「IP + User-Agent」归并，只保留最近活跃的有限条数——这是运维视图，不是审计日志，
//! 进程重启即清空，不落盘。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

/// 一次请求的认证结果。
#[derive(Debug, Clone, Copy)]
pub enum AuthOutcome<'a> {
    /// 认证通过。
    Ok,
    /// 没带凭据：这是 Basic 认证的正常第一轮（先 401 索取，再重发）。
    /// 每一次正常挂载都会经过它，所以不能算成"被拒"。
    Challenged,
    /// 带了凭据但对不上，这里记下当时用的用户名。
    Denied(&'a str),
}

/// 最多记这么多客户端，超出后淘汰最久未活动的。
const MAX_ENTRIES: usize = 64;

#[derive(Debug, Clone)]
pub struct ClientEntry {
    pub ip: String,
    pub agent: String,
    pub kind: String,
    pub first_seen: Instant,
    pub last_seen: Instant,
    pub requests: u64,
    /// 凭据缺失或错误而被拒的次数，用来发现陌生探测。
    pub denied: u64,
    /// 最后一次被拒时用的用户名。改过用户名/密码后，旧挂载盘会一直拿旧凭据重试，
    /// 有这个字段就能一眼看出"是谁在用错的账号敲门"。
    pub denied_user: Option<String>,
    pub last_method: String,
    pub last_path: String,
}

#[derive(Debug, Default)]
struct Inner {
    entries: HashMap<(String, String), ClientEntry>,
}

#[derive(Debug, Default)]
pub struct ClientRegistry {
    inner: Mutex<Inner>,
}

/// 从 User-Agent 猜客户端类型，认不出就原样截断显示。
pub fn classify(agent: &str) -> String {
    let lower = agent.to_ascii_lowercase();
    if lower.is_empty() {
        return "未知（无 User-Agent）".to_string();
    }
    if lower.contains("microsoft-webdav-miniredir") {
        return "Windows 挂载盘".to_string();
    }
    if lower.contains("arke") {
        return "Arke".to_string();
    }
    if lower.contains("rclone") {
        return "rclone".to_string();
    }
    if lower.contains("davfs") || lower.contains("cadaver") {
        return "davfs/cadaver".to_string();
    }
    if lower.contains("curl") {
        return "curl".to_string();
    }
    if lower.contains("windows-webdav") || lower.contains("webdav") {
        return "WebDAV 客户端".to_string();
    }
    if lower.contains("mozilla") || lower.contains("chrome") || lower.contains("safari") {
        return "浏览器".to_string();
    }
    if lower.starts_with("cmcd-extension") {
        return "cmcd-extension CLI".to_string();
    }
    agent.chars().take(48).collect()
}

impl ClientRegistry {
    pub fn record(
        &self,
        ip: &str,
        agent: &str,
        method: &str,
        path: &str,
        outcome: AuthOutcome<'_>,
    ) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let now = Instant::now();
        let key = (ip.to_string(), agent.to_string());

        if !inner.entries.contains_key(&key) && inner.entries.len() >= MAX_ENTRIES {
            // 淘汰最久未活动的那个，保持表有界。
            if let Some(oldest) = inner
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_seen)
                .map(|(k, _)| k.clone())
            {
                inner.entries.remove(&oldest);
            }
        }

        let entry = inner.entries.entry(key).or_insert_with(|| ClientEntry {
            ip: ip.to_string(),
            agent: agent.to_string(),
            kind: classify(agent),
            first_seen: now,
            last_seen: now,
            requests: 0,
            denied: 0,
            denied_user: None,
            last_method: String::new(),
            last_path: String::new(),
        });
        entry.last_seen = now;
        entry.requests += 1;
        if let AuthOutcome::Denied(user) = outcome {
            entry.denied += 1;
            entry.denied_user = Some(user.to_string());
        }
        entry.last_method = method.to_string();
        entry.last_path = path.to_string();
    }

    /// 清空全部记录：换过凭据之后，旧的被拒计数只会误导人。
    pub fn clear(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.entries.clear();
        }
    }

    /// 按最近活动倒序返回快照。
    pub fn snapshot(&self) -> Vec<ClientEntry> {
        let Ok(inner) = self.inner.lock() else {
            return Vec::new();
        };
        let mut list: Vec<ClientEntry> = inner.entries.values().cloned().collect();
        list.sort_by_key(|entry| std::cmp::Reverse(entry.last_seen));
        list
    }

    pub fn count(&self) -> usize {
        self.inner
            .lock()
            .map(|inner| inner.entries.len())
            .unwrap_or(0)
    }
}
