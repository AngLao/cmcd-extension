//! 内存锁表。云盘没有 LOCK 语义，网关侧按 RFC 4918 在本地实现。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::xml::esc;

#[derive(Debug, Clone)]
pub struct Lock {
    pub token: String,
    pub path: String,
    pub depth_infinity: bool,
    pub exclusive: bool,
    pub owner: String,
    pub timeout_sec: u64,
    expires_at: Instant,
}

#[derive(Debug, Default)]
struct Inner {
    locks: HashMap<String, Lock>,
    seq: u64,
}

#[derive(Debug, Default)]
pub struct LockTable {
    inner: Mutex<Inner>,
}

fn is_under(child: &str, ancestor: &str) -> bool {
    if ancestor == "/" {
        return true;
    }
    child == ancestor || child.starts_with(&format!("{ancestor}/"))
}

impl LockTable {
    fn prune(inner: &mut Inner) {
        let now = Instant::now();
        inner.locks.retain(|_, lock| lock.expires_at > now);
    }

    fn next_token(inner: &mut Inner) -> String {
        inner.seq += 1;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("opaquelocktoken:{:x}-{:x}", nanos, inner.seq)
    }

    fn overlapping(inner: &Inner, path: &str, depth_infinity: bool) -> Vec<Lock> {
        inner
            .locks
            .values()
            .filter(|lock| {
                lock.path == path
                    || (lock.depth_infinity && is_under(path, &lock.path))
                    || (depth_infinity && is_under(&lock.path, path))
            })
            .cloned()
            .collect()
    }

    pub fn active_for(&self, path: &str) -> Vec<Lock> {
        let mut inner = match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        Self::prune(&mut inner);
        Self::overlapping(&inner, path, false)
    }

    /// 申请锁；与现有锁冲突返回 `None`。
    pub fn acquire(
        &self,
        path: &str,
        depth_infinity: bool,
        exclusive: bool,
        owner: &str,
        timeout_sec: u64,
    ) -> Option<Lock> {
        let mut inner = match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        Self::prune(&mut inner);

        let conflicts = Self::overlapping(&inner, path, depth_infinity);
        if !conflicts.is_empty() && (exclusive || conflicts.iter().any(|l| l.exclusive)) {
            return None;
        }

        let token = Self::next_token(&mut inner);
        let lock = Lock {
            token: token.clone(),
            path: path.to_string(),
            depth_infinity,
            exclusive,
            owner: owner.to_string(),
            timeout_sec,
            expires_at: Instant::now() + Duration::from_secs(timeout_sec),
        };
        inner.locks.insert(token, lock.clone());
        Some(lock)
    }

    pub fn by_token(&self, token: &str) -> Option<Lock> {
        let mut inner = match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        Self::prune(&mut inner);
        inner.locks.get(token.trim()).cloned()
    }

    pub fn release(&self, token: &str) -> bool {
        let mut inner = match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner.locks.remove(token.trim()).is_some()
    }

    /// `<D:lockdiscovery>` 片段。
    pub fn discovery_xml(&self, path: &str) -> String {
        let active = self.active_for(path);
        if active.is_empty() {
            return "<D:lockdiscovery/>".to_string();
        }
        let entries: String = active
            .iter()
            .map(|lock| {
                let remaining = lock.expires_at.saturating_duration_since(Instant::now());
                let scope = if lock.exclusive {
                    "exclusive"
                } else {
                    "shared"
                };
                let owner = if lock.owner.is_empty() {
                    "<D:owner/>".to_string()
                } else {
                    format!("<D:owner>{}</D:owner>", esc(&lock.owner))
                };
                format!(
                    "<D:activelock><D:locktype><D:write/></D:locktype>\
                     <D:lockscope><D:{scope}/></D:lockscope>\
                     <D:depth>infinity</D:depth>{owner}\
                     <D:timeout>Second-{}</D:timeout>\
                     <D:locktoken><D:href>{}</D:href></D:locktoken>\
                     <D:lockroot><D:href>{}</D:href></D:lockroot></D:activelock>",
                    remaining.as_secs(),
                    esc(&lock.token),
                    esc(&lock.path)
                )
            })
            .collect();
        format!("<D:lockdiscovery>{entries}</D:lockdiscovery>")
    }

    /// 路径是否被其它令牌锁定；返回冲突锁。
    pub fn conflict_for(&self, path: &str, provided: &[String]) -> Option<Lock> {
        self.active_for(path)
            .into_iter()
            .find(|lock| !provided.iter().any(|token| token == &lock.token))
    }
}
