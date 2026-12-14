//! 系统密钥库（Windows 凭据管理器）：token 与 WebDAV 应用密码只进密钥库，不进任何文件。

use crate::error::{AppError, Result};

const SERVICE: &str = "cmcd-extension";

fn wrap(err: keyring::Error) -> AppError {
    AppError::Config(format!("系统密钥库操作失败：{err}"))
}

fn entry_in(service: &str, key: &str) -> Result<keyring::Entry> {
    keyring::Entry::new(service, key).map_err(wrap)
}

/// 写入或覆盖一条密钥。
pub fn save(key: &str, secret: &str) -> Result<()> {
    save_in(SERVICE, key, secret)
}

/// 读取密钥；不存在返回 `None`（不是错误）。
pub fn load(key: &str) -> Result<Option<String>> {
    load_in(SERVICE, key)
}

/// 删除密钥；不存在时视为成功。
pub fn delete(key: &str) -> Result<()> {
    delete_in(SERVICE, key)
}

fn save_in(service: &str, key: &str, secret: &str) -> Result<()> {
    entry_in(service, key)?.set_password(secret).map_err(wrap)
}

fn load_in(service: &str, key: &str) -> Result<Option<String>> {
    match entry_in(service, key)?.get_password() {
        Ok(value) => Ok(Some(value)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(err) => Err(wrap(err)),
    }
}

fn delete_in(service: &str, key: &str) -> Result<()> {
    match entry_in(service, key)?.delete_credential() {
        Ok(()) => Ok(()),
        Err(keyring::Error::NoEntry) => Ok(()),
        Err(err) => Err(wrap(err)),
    }
}

/// 把一个条目从旧服务名搬到当前服务名（读到才搬，搬成功才删旧的）。
///
/// 返回是否真的搬动过——迁移只做一次，重复调用是安全的（旧条目已删则返回 `false`）。
pub fn adopt_from(legacy_service: &str, key: &str) -> bool {
    remap(legacy_service, key, key)
}

/// 把旧服务名下的某条凭据搬到当前服务名的另一个键上（改名场景：旧用户名 → 新用户名）。
pub fn remap(legacy_service: &str, legacy_key: &str, key: &str) -> bool {
    let Ok(Some(value)) = load_in(legacy_service, legacy_key) else {
        return false;
    };
    if save(key, &value).is_err() {
        return false;
    }
    let _ = delete_in(legacy_service, legacy_key);
    true
}

pub fn token_key(account: &str) -> String {
    format!("token:{account}")
}

pub fn webdav_password_key(user: &str) -> String {
    format!("webdav-password:{user}")
}
