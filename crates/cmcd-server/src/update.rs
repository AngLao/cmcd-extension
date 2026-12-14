//! 从 GitHub Releases 检查并应用更新（Windows 便携版）。
//!
//! 只认公开仓库的 HTTPS 地址与固定资产命名；下载后必须通过 `SHA256SUMS.txt` 校验。
//! 替换不发生在下载瞬间：新 exe 先落到程序目录的 `cmcd-extension.exe.new`，
//! 下次启动时由 [`apply_pending`] 换上去并重启自己——避免在 HTTP 响应还没发完时把 exe 换掉。

use std::path::{Path, PathBuf};
use std::time::Duration;

use cmcd_core::config::UpdateConfig;

/// 下载允许访问/跟随的主机（GitHub 会 302 到这些域名）。
const ALLOWED_HOSTS: [&str; 3] = [
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// 一次可用的更新。
#[derive(Debug, Clone)]
pub struct Release {
    pub version: String,
    pub tag: String,
    pub notes_url: String,
    pub asset_url: String,
}

/// 解析配置里的更新仓库；未启用返回 `None`，留空回落到默认仓库。
///
/// # Errors
/// 仓库配置既不是 `owner/name` 也不是可识别的 GitHub 仓库 URL 时返回可读错误。
pub fn resolve_repo(config: &UpdateConfig) -> Result<Option<String>, String> {
    let Some(raw) = config.effective_repo() else {
        return Ok(None);
    };
    normalize_repo(raw)
        .map(Some)
        .ok_or_else(|| format!("更新仓库配置不合法：{raw}"))
}

/// 当前 exe 的路径。
pub fn current_exe() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

/// 新版本下载后的存放位置（`<exe>.new`）。
pub fn pending_path(exe: &Path) -> PathBuf {
    let name = exe
        .file_name()
        .map(|name| {
            let mut name = name.to_os_string();
            name.push(".new");
            name
        })
        .unwrap_or_else(|| "cmcd-extension.exe.new".into());
    exe.with_file_name(name)
}

/// 检查 GitHub 上的最新版本；不比当前新就返回 `None`。
///
/// 使用 `/releases/latest` 的重定向结果拿 tag，不依赖 GitHub API 的匿名配额。
pub async fn check(repo: &str, current: &str) -> Result<Option<Release>, String> {
    let client = client()?;
    let url = format!("https://github.com/{repo}/releases/latest");
    let response = client
        .get(&url)
        .header("Accept", "text/html")
        .send()
        .await
        .map_err(|err| format!("无法访问 GitHub：{}", describe(&err)))?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(format!("仓库 {repo} 不存在或没有发布版本"));
    }
    if !status.is_success() {
        return Err(format!("GitHub 返回 HTTP {status}"));
    }
    let final_url = response.url().clone();
    let Some((_, tag)) = final_url.path().rsplit_once("/releases/tag/") else {
        return Err(format!("仓库 {repo} 没有发布版本"));
    };
    let tag = tag.trim_end_matches('/').to_string();
    let version = normalize(&tag);
    if version.is_empty() {
        return Err(format!("发布 tag 不合法：{tag}"));
    }
    if !is_newer(&version, current) {
        return Ok(None);
    }
    let asset_name = asset_name(&version);
    let asset_url = format!("https://github.com/{repo}/releases/download/{tag}/{asset_name}");
    Ok(Some(Release {
        version,
        tag,
        notes_url: final_url.to_string(),
        asset_url,
    }))
}

/// 下载并校验新版本，落到 `<exe>.new`；不替换正在运行的程序。
pub async fn download(repo: &str, release: &Release) -> Result<PathBuf, String> {
    let exe = current_exe().ok_or("取不到当前程序路径")?;
    let dest = pending_path(&exe);
    let client = client()?;

    let sums = fetch_text(&client, &sums_url(repo, &release.tag)).await;
    let expected = sums
        .as_deref()
        .and_then(|text| sha256_for(text, &asset_name(&release.version)))
        .ok_or("发布里没有可用的 SHA256SUMS.txt（拒绝安装无法校验的程序）")?;

    if !allowed_download_url(&release.asset_url) {
        return Err("下载地址不在允许的 GitHub 域名内".to_string());
    }
    let response = client
        .get(&release.asset_url)
        .send()
        .await
        .map_err(|err| format!("无法连接下载地址：{}", describe(&err)))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|err| format!("读取更新包失败：{}", describe(&err)))?;

    let digest = cmcd_core::crypto::sha256_bytes(&bytes);
    if !digest.eq_ignore_ascii_case(&expected) {
        return Err(format!(
            "新版本校验失败（期望 {expected}，实际 {digest}），已丢弃"
        ));
    }

    let temp = temp_path(&dest);
    std::fs::write(&temp, &bytes).map_err(|err| format!("写入更新包失败：{err}"))?;
    match std::fs::remove_file(&dest) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            let _ = std::fs::remove_file(&temp);
            return Err(format!("清理旧更新包失败：{err}"));
        }
    }
    std::fs::rename(&temp, &dest).map_err(|err| {
        let _ = std::fs::remove_file(&temp);
        format!("保存更新包失败：{err}")
    })?;
    Ok(dest)
}

/// 启动时调用：若存在已下载的新版本，替换当前 exe 并重启自己。
///
/// 返回是否已经发起重启（调用方应立刻退出）。
pub fn apply_pending() -> Option<String> {
    let exe = current_exe()?;
    let pending = pending_path(&exe);
    if !pending.is_file() {
        return None;
    }
    let old = exe.with_extension("old");
    // 上次替换后旧文件可能仍被占用，启动时先尝试清掉。
    let _ = std::fs::remove_file(&old);
    // 换名：运行中的 exe 允许改名，不允许覆盖。
    if std::fs::rename(&exe, &old).is_err() {
        return None;
    }
    if std::fs::rename(&pending, &exe).is_err() {
        let _ = std::fs::rename(&old, &exe);
        return None;
    }
    let _ = std::fs::remove_file(&old);
    let mut command = std::process::Command::new(&exe);
    command.args(std::env::args_os().skip(1));
    match command.spawn() {
        Ok(_) => Some("已替换为新版本，正在重启".to_string()),
        Err(err) => Some(format!("新版本已就位，但重启失败（{err}），请手动启动一次")),
    }
}

fn temp_path(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|name| {
            let mut name = name.to_os_string();
            name.push(".tmp");
            name
        })
        .unwrap_or_else(|| "cmcd-extension.exe.new.tmp".into());
    dest.with_file_name(name)
}

fn describe(err: &reqwest::Error) -> String {
    let mut text = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        let detail = cause.to_string();
        if !text.contains(&detail) {
            text.push('：');
            text.push_str(&detail);
        }
        source = cause.source();
    }
    text
}

fn allowed_download_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| ALLOWED_HOSTS.iter().any(|a| a.eq_ignore_ascii_case(host)))
}

fn normalize_repo(input: &str) -> Option<String> {
    let text = input.trim().trim_end_matches('/');
    let text = text
        .strip_prefix("https://github.com/")
        .or_else(|| text.strip_prefix("http://github.com/"))
        .or_else(|| text.strip_prefix("github.com/"))
        .or_else(|| text.strip_prefix("git@github.com:"))
        .unwrap_or(text);
    let text = text.strip_suffix(".git").unwrap_or(text);
    let mut parts = text.split('/').filter(|part| !part.is_empty());
    let owner = parts.next()?;
    let repo = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let valid = |value: &str| {
        !value.is_empty()
            && value
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    };
    if !valid(owner) || !valid(repo) {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(concat!("cmcd-extension/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                return attempt.stop();
            }
            match attempt.url().host_str() {
                Some(host) if ALLOWED_HOSTS.iter().any(|a| a.eq_ignore_ascii_case(host)) => {
                    attempt.follow()
                }
                _ => attempt.stop(),
            }
        }))
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|err| format!("建下载客户端失败：{err}"))
}

async fn fetch_text(client: &reqwest::Client, url: &str) -> Option<String> {
    let response = client.get(url).send().await.ok()?.error_for_status().ok()?;
    response.text().await.ok()
}

fn sums_url(repo: &str, tag: &str) -> String {
    format!("https://github.com/{repo}/releases/download/{tag}/SHA256SUMS.txt")
}

/// 发布资产名：约定成固定格式，检查与下载两处共用。
pub fn asset_name(version: &str) -> String {
    format!("cmcd-extension-{version}-windows-x64.exe")
}

/// 从 `SHA256SUMS.txt` 里取指定文件的哈希（`<hash>  <name>` 或 `<hash> *<name>`）。
fn sha256_for(text: &str, name: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let file = parts.next()?.trim_start_matches('*');
        (file == name).then(|| hash.to_string())
    })
}

/// `v1.2.3` → `1.2.3`。
fn normalize(tag: &str) -> String {
    tag.trim_start_matches(['v', 'V']).to_string()
}

/// 三段数字比较；解析不了的按"不比当前新"处理，避免提示假更新。
fn is_newer(candidate: &str, current: &str) -> bool {
    let parse = |text: &str| -> Option<(u64, u64, u64)> {
        let mut parts = text.trim().split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts
            .next()
            .unwrap_or("0")
            .trim_end_matches(|c: char| !c.is_ascii_digit())
            .parse()
            .ok()?;
        Some((major, minor, patch))
    };
    match (parse(candidate), parse(current)) {
        (Some(new), Some(old)) => new > old,
        _ => false,
    }
}
