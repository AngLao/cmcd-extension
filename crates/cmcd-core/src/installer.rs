//! WinFsp 安装包的按需获取：版本与哈希钉死，下载后先校验再交给安装程序。
//!
//! 程序本身不随包分发 WinFsp。用户同意安装时，只从 WinFsp 官方 Release 下载这一个文件，
//! 校验通过才落盘——下载到的任何字节都不会被直接执行。

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{AppError, Result};

/// 钉死的 WinFsp 版本与官方 Release 资产（哈希取自 WinFsp 2.2 发布页公布的 BUILD HASHES）。
pub const WINFSP_VERSION: &str = "2.2.26323";
pub const MSI_NAME: &str = "winfsp-2.2.26323.msi";
pub const MSI_SHA256: &str = "36CE01F9EEDBBE6842B7FB4BEDC79D7D4F71983E8ACEB6877B46A07B331C7E19";
pub const DOWNLOAD_URL: &str =
    "https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi";
pub const HOME_PAGE: &str = "https://winfsp.dev/";

/// 允许跟随重定向的主机：GitHub 的 Release 资产会跳到这些域名。
const ALLOWED_HOSTS: [&str; 3] = [
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// 安装包缓存位置：`%TEMP%\cmcd-extension\winfsp-*.msi`。
pub fn cache_path() -> PathBuf {
    std::env::temp_dir().join("cmcd-extension").join(MSI_NAME)
}

/// 下载并校验安装包；已经有正确文件就直接复用。
///
/// # Errors
/// 在异步运行时线程内调用、网络失败、状态码非 2xx、哈希不符时返回可读错误；
/// 哈希不符的文件会被丢弃，调用方不应继续安装。
pub fn fetch_blocking(dest: &Path) -> Result<PathBuf> {
    if dest.is_file() && verify(dest)? {
        return Ok(dest.to_path_buf());
    }
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err(AppError::Config(
            "下载 WinFsp 安装包不能在异步运行时线程内进行（请放到阻塞线程里）".into(),
        ));
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| AppError::Config(format!("建下载运行时失败：{err}")))?;
    runtime.block_on(fetch(dest))?;
    Ok(dest.to_path_buf())
}

/// 校验一个已有的 msi 是否是钉死的那个版本。
pub fn verify(path: &Path) -> Result<bool> {
    let digest = crate::crypto::sha256_file_blocking(path).map_err(AppError::Io)?;
    Ok(digest.eq_ignore_ascii_case(MSI_SHA256))
}

async fn fetch(dest: &Path) -> Result<()> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            match attempt.url().host_str() {
                Some(host) if ALLOWED_HOSTS.iter().any(|a| a.eq_ignore_ascii_case(host)) => {
                    attempt.follow()
                }
                _ => attempt.stop(),
            }
        }))
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|err| AppError::Config(format!("建下载客户端失败：{err}")))?;

    let response = client
        .get(DOWNLOAD_URL)
        .send()
        .await
        .map_err(|err| AppError::Config(format!("下载 WinFsp 安装包失败：{err}")))?
        .error_for_status()
        .map_err(|err| AppError::Config(format!("下载 WinFsp 安装包失败：{err}")))?;
    let bytes = response
        .bytes()
        .await
        .map_err(|err| AppError::Config(format!("读取 WinFsp 安装包失败：{err}")))?;

    let digest = crate::crypto::sha256_bytes(&bytes);
    if !digest.eq_ignore_ascii_case(MSI_SHA256) {
        return Err(AppError::Config(format!(
            "WinFsp 安装包校验失败（sha256={digest}），已丢弃；请到 {HOME_PAGE} 手动下载"
        )));
    }

    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).map_err(AppError::Io)?;
    }
    let tmp = dest.with_extension("msi.part");
    std::fs::write(&tmp, &bytes).map_err(AppError::Io)?;
    std::fs::rename(&tmp, dest).map_err(AppError::Io)?;
    Ok(())
}
