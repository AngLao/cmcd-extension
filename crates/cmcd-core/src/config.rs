//! 客户端配置：纯结构化参数，**不放任何密钥**（密钥在 `crate::secret`）。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{AppError, Result};

/// 并发度硬上限：单文件内分片被云端链式哈希锁死，能并发的只有跨文件/跨连接。
pub const MAX_CONCURRENCY: usize = 512;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebdavConfig {
    /// 默认只绑回环，绑其它地址需显式改配置。
    #[serde(default = "default_bind")]
    pub bind: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_user")]
    pub user: String,
}

fn default_bind() -> String {
    "127.0.0.1".to_string()
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

fn default_user() -> String {
    DEFAULT_WEBDAV_USER.to_string()
}

impl Default for WebdavConfig {
    fn default() -> Self {
        Self {
            bind: default_bind(),
            port: default_port(),
            user: default_user(),
        }
    }
}

/// 登录成功后自动把网关映射成本地盘符。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountConfig {
    /// 扫码登录成功、或启动时已登录，就自动挂载。
    #[serde(default = "default_true")]
    pub auto: bool,
    /// 指定盘符（如 "Z"）；留空则自动挑一个空闲的。
    #[serde(default)]
    pub drive: String,
    /// 退出时断开自动挂上的盘（用户自己映射的不动）。
    #[serde(default = "default_true")]
    pub disconnect_on_exit: bool,
    /// 挂载盘里**不显示**的顶层目录（云盘自带的特殊目录：手机图片、我的应用收藏、AI空间…）。
    ///
    /// 只影响盘符；管理台/WebDAV 仍然能看到全部内容。清空这个数组就全部显示。
    #[serde(default = "default_hidden")]
    pub hide: Vec<String>,
    /// 写后异步上传的并发度（同时上传多少个文件）。默认 32。
    ///
    /// 实测：100 个 10 KB 文件，并发 1 → 1.5 文件/秒，32 → 29.6 文件/秒，64 → 41.9 文件/秒。
    /// 每个任务会并发 4 次云端调用，开得过大会更容易撞上云端限流。
    #[serde(default = "default_upload_concurrency")]
    pub upload_concurrency: usize,
    /// 下载侧并发（跨文件预取同时取多少个文件）。默认 64，0 表示关闭预取。
    ///
    /// 单文件分段并发实测没有收益（同一链路下分段 28.4 MB/s vs 单流 29.1 MB/s），
    /// 所以下载的并发做在"相邻文件"上：读一个文件时后台把这个目录后面几个文件取进内存。
    #[serde(default = "default_download_concurrency")]
    pub download_concurrency: usize,
}

fn default_upload_concurrency() -> usize {
    64
}

fn default_download_concurrency() -> usize {
    64
}

fn default_hidden() -> Vec<String> {
    ["手机图片", "我的应用收藏", "AI空间"]
        .iter()
        .map(|name| (*name).to_string())
        .collect()
}

fn default_true() -> bool {
    true
}

impl Default for MountConfig {
    fn default() -> Self {
        Self {
            auto: true,
            drive: String::new(),
            disconnect_on_exit: true,
            hide: default_hidden(),
            upload_concurrency: default_upload_concurrency(),
            download_concurrency: default_download_concurrency(),
        }
    }
}

/// 运行日志：级别可在控制台/配置里调，热路径不受影响。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LogConfig {
    /// `error` / `warn` / `info` / `debug`；留空时由命令行 `--verbose` 决定。
    #[serde(default)]
    pub level: String,
}

/// 默认的 GitHub 更新仓库。
pub const DEFAULT_UPDATE_REPO: &str = "AngLao/cmcd-extension";

fn default_update_repo() -> String {
    DEFAULT_UPDATE_REPO.to_string()
}

/// 从 GitHub Releases 检查更新。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// `owner/name` 或仓库 URL；留空时使用默认仓库 [`DEFAULT_UPDATE_REPO`]。
    #[serde(default = "default_update_repo")]
    pub repo: String,
}

impl UpdateConfig {
    /// 是否启用更新以及生效的仓库配置；`repo` 留空时回落到默认仓库。
    pub fn effective_repo(&self) -> Option<&str> {
        if !self.enabled {
            return None;
        }
        let repo = self.repo.trim();
        Some(if repo.is_empty() {
            DEFAULT_UPDATE_REPO
        } else {
            repo
        })
    }
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            repo: default_update_repo(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub webdav: WebdavConfig,
    #[serde(default)]
    pub mount: MountConfig,
    #[serde(default)]
    pub log: LogConfig,
    #[serde(default)]
    pub update: UpdateConfig,
}

impl Config {
    pub fn file_in(data_dir: &Path) -> PathBuf {
        data_dir.join("config.json")
    }

    pub fn load(data_dir: &Path) -> Result<Self> {
        let path = Self::file_in(data_dir);
        match std::fs::read_to_string(&path) {
            // 别人用记事本/PowerShell 存出来的 config.json 常常带 UTF-8 BOM，serde_json 不认，先剥掉。
            Ok(text) => serde_json::from_str(text.trim_start_matches('\u{feff}'))
                .map_err(|e| AppError::Config(format!("{} 解析失败：{e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // 首次运行把默认配置落盘：用户想改端口/盘符/隐藏目录时有个可编辑的文件，
                // 而不是要去翻文档猜字段名。写失败不影响启动。
                let config = Self::default();
                let _ = config.save(data_dir);
                Ok(config)
            }
            Err(e) => Err(AppError::Io(e)),
        }
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(data_dir)?;
        let path = Self::file_in(data_dir);
        let text = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }
}

/// 首次使用的应用密码。只有密钥库里没有条目时才会写进去；
/// 之后可以在管理台的 WebDAV 面板直接改，改完以密钥库为准。
/// 控制台与 WebDAV 的默认端口。
pub const DEFAULT_PORT: u16 = 34852;
pub const DEFAULT_WEBDAV_USER: &str = "cmcd";
pub const DEFAULT_WEBDAV_PASSWORD: &str = "cmcd";

/// 应用密码：首次调用写默认值进密钥库，之后原样取回。
/// WebDAV 客户端（资源管理器 / Arke / rclone）用它做 Basic 认证。
pub fn ensure_webdav_password(user: &str) -> Result<String> {
    let key = crate::secret::webdav_password_key(user);
    if let Some(existing) = crate::secret::load(&key)? {
        return Ok(existing);
    }
    crate::secret::save(&key, DEFAULT_WEBDAV_PASSWORD)?;
    Ok(DEFAULT_WEBDAV_PASSWORD.to_string())
}

/// 改用户名/密码：先校验，再写密钥库，最后删掉旧用户名下的条目。
/// 返回新密码在密钥库里的键所属的用户名。
pub fn set_webdav_password(user: &str, password: &str, previous_user: &str) -> Result<()> {
    if user.is_empty() {
        return Err(AppError::Config("用户名不能为空".into()));
    }
    if user.contains(':') {
        return Err(AppError::Config(
            "用户名不能包含冒号（会破坏 Basic 认证）".into(),
        ));
    }
    if password.is_empty() {
        return Err(AppError::Config("密码不能为空".into()));
    }
    if password.contains('\n') || password.contains('\r') {
        return Err(AppError::Config("密码不能包含换行".into()));
    }
    crate::secret::save(&crate::secret::webdav_password_key(user), password)?;
    if user != previous_user {
        // 旧条目留着只会让人以为还能用，直接删掉。
        crate::secret::delete(&crate::secret::webdav_password_key(previous_user))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 记事本 / PowerShell 存出来的配置常带 UTF-8 BOM，serde_json 不认，加载时必须先剥掉。
    #[test]
    fn load_tolerates_utf8_bom() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("cmcd-extension-bom-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            Config::file_in(&dir),
            "\u{feff}{\"webdav\":{\"port\":9001}}",
        )?;
        let config = Config::load(&dir)?;
        assert_eq!(config.webdav.port, 9001);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
