//! 一次性迁移：旧版（程序名 yunbridge）留下的数据目录与系统密钥库条目。
//!
//! 只在目标位置还没有 `config.json` 时搬文件；凭据一项一项搬，任何一项失败都不影响其它项，
//! 也不阻断启动——最坏情况是用户重新扫一次码。

use std::path::Path;

use crate::secret;

/// 旧版的密钥库服务名与 `%APPDATA%` 目录名。
pub const LEGACY_NAME: &str = "yunbridge";
/// 旧版默认的 WebDAV 账号。
const LEGACY_DEFAULT_USER: &str = "anglao";

/// 把旧位置的数据搬到新位置，并把密钥库条目换成当前服务名。
///
/// 返回可读的结果摘要；没做事时返回空表。
pub fn from_legacy(appdata: &Path, target: &Path) -> Vec<String> {
    let mut done = Vec::new();
    let legacy = appdata.join(LEGACY_NAME);
    if legacy.is_dir()
        && !target.join("config.json").is_file()
        && std::fs::create_dir_all(target).is_ok()
    {
        let mut moved = Vec::new();
        for name in ["config.json", "state.json", "upload-index.json"] {
            let from = legacy.join(name);
            if from.is_file() && std::fs::copy(&from, target.join(name)).is_ok() {
                moved.push(name);
            }
        }
        if !moved.is_empty() {
            done.push(format!(
                "已迁移旧数据目录 {} → {}（{}）",
                legacy.display(),
                target.display(),
                moved.join("、")
            ));
        }
    }

    if let Some(account) = account_of(target)
        && secret::adopt_from(LEGACY_NAME, &secret::token_key(&account))
    {
        done.push(format!("已迁移账号 {account} 的登录 token"));
    }
    // 旧默认 WebDAV 账号换成新默认：配置文件里的用户名先改，密码再从旧用户名搬到新用户名下。
    if let Some(old_user) = rename_default_user(target) {
        let old_key = secret::webdav_password_key(&old_user);
        let new_key = secret::webdav_password_key(crate::config::DEFAULT_WEBDAV_USER);
        if secret::remap(LEGACY_NAME, &old_key, &new_key) {
            done.push(format!(
                "已把 WebDAV 应用密码从旧账号 {old_user} 搬到 {}",
                crate::config::DEFAULT_WEBDAV_USER
            ));
        } else {
            done.push(format!(
                "WebDAV 账号已改为 {}，密码沿用默认值",
                crate::config::DEFAULT_WEBDAV_USER
            ));
        }
    } else if let Some(user) = webdav_user_of(target)
        && secret::adopt_from(LEGACY_NAME, &secret::webdav_password_key(&user))
    {
        done.push(format!("已迁移 WebDAV 用户 {user} 的应用密码"));
    }
    if rename_default_port(target) {
        done.push(format!(
            "端口已从旧默认 8099 改为 {}",
            crate::config::DEFAULT_PORT
        ));
    }
    done
}

/// 旧版默认端口 `8099` 换成新默认（只改还在用旧默认值的情况）。
fn rename_default_port(target: &Path) -> bool {
    const LEGACY_PORT: u64 = 8099;
    let path = target.join("config.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    let Ok(mut value) =
        serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))
    else {
        return false;
    };
    let Some(webdav) = value.get_mut("webdav").and_then(|v| v.as_object_mut()) else {
        return false;
    };
    if webdav.get("port").and_then(|v| v.as_u64()) != Some(LEGACY_PORT) {
        return false;
    }
    webdav.insert(
        "port".to_string(),
        serde_json::Value::from(crate::config::DEFAULT_PORT),
    );
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&value).unwrap_or_default(),
    )
    .is_ok()
}

/// 旧版的默认账号 `anglao` 改名为 `cmcd`（只改"还是默认值"的情况，用户自己改过的不动）。
fn rename_default_user(target: &Path) -> Option<String> {
    let path = target.join("config.json");
    let text = std::fs::read_to_string(&path).ok()?;
    let mut value: serde_json::Value =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let user = value.get("webdav")?.get("user")?.as_str()?.to_string();
    if user != LEGACY_DEFAULT_USER {
        return None;
    }
    *value.get_mut("webdav")?.get_mut("user")? =
        serde_json::Value::String(crate::config::DEFAULT_WEBDAV_USER.to_string());
    std::fs::write(&path, serde_json::to_string_pretty(&value).ok()?).ok()?;
    Some(user)
}

fn account_of(target: &Path) -> Option<String> {
    let text = std::fs::read_to_string(target.join("state.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value
        .get("account")?
        .as_str()
        .filter(|account| !account.is_empty())
        .map(str::to_string)
}

fn webdav_user_of(target: &Path) -> Option<String> {
    let text = std::fs::read_to_string(target.join("config.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value
        .get("webdav")?
        .get("user")?
        .as_str()
        .filter(|user| !user.is_empty())
        .map(str::to_string)
}
