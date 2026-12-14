//! 下载：先取直链，再流式落盘。

use std::path::Path;

use serde_json::json;
use tracing::info;

use crate::error::{AppError, Result};
use crate::http::Client;

/// 从 `getDownloadUrl` 的返回里挖出真正的直链（字段名各代不同）。
pub fn extract_url(data: &serde_json::Value) -> Option<String> {
    const KEYS: [&str; 5] = ["downloadUrl", "url", "cdnUrl", "contentUrl", "fileUrl"];

    for key in KEYS {
        if let Some(url) = data.get(key).and_then(|v| v.as_str()) {
            if !url.is_empty() {
                return Some(url.to_string());
            }
        }
    }

    // contentList[0].downloadUrl 形态
    data.get("contentList")
        .and_then(|v| v.as_array())
        .and_then(|list| list.first())
        .and_then(|first| {
            KEYS.iter()
                .find_map(|k| first.get(*k).and_then(|v| v.as_str()))
        })
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub async fn download_url(client: &Client, file_id: &str) -> Result<String> {
    let (outcome, _) = client
        .call("/hcy/file/getDownloadUrl", &json!({ "fileId": file_id }))
        .await?;
    let data = outcome.data.unwrap_or(serde_json::Value::Null);
    extract_url(&data).ok_or_else(|| AppError::api("NO_DOWNLOAD_URL", "响应里没有下载直链"))
}

/// 下载到本地路径，返回写入字节数。
pub async fn download_to_file(client: &Client, file_id: &str, dest: &Path) -> Result<u64> {
    let url = download_url(client, file_id).await?;
    info!(target: "cmcd::download", "直链就绪 {}", crate::http::sanitize_url(&url));
    let written = client.download_to(&url, dest).await?;
    info!(target: "cmcd::download", "落盘 {} bytes -> {}", written, dest.display());
    Ok(written)
}
