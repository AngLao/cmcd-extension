//! 可续传的上传：把 `uploadId` 与已完成分片记进日志，进程被杀后能接着传剩余的片。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::info;

use crate::api::upload::{UploadOptions, UploadOutcome, build_parts, pick_part_urls, read_slice};
use crate::crypto::sha256_file;
use crate::error::{AppError, Result};
use crate::http::Client;

/// 落盘的续传状态。文件名用 `<sha256>.json`，同一文件天然合并。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadJournal {
    pub target_name: String,
    pub size: u64,
    pub sha256: String,
    pub file_id: String,
    pub upload_id: String,
    #[serde(default)]
    pub done_parts: Vec<u64>,
}

impl UploadJournal {
    fn matches(&self, target_name: &str, size: u64, sha256: &str) -> bool {
        self.target_name == target_name && self.size == size && self.sha256 == sha256
    }
}

fn journal_path(dir: &Path, sha256: &str) -> PathBuf {
    dir.join(format!("{sha256}.json"))
}

fn load_journal(path: &Path) -> Option<UploadJournal> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_journal(path: &Path, journal: &UploadJournal) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(journal)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn data_of(res: &crate::http::Response) -> Value {
    res.json
        .as_ref()
        .and_then(|j| j.get("data"))
        .cloned()
        .unwrap_or(Value::Null)
}

fn str_of(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

/// 上传并在 `journal_dir` 里维护续传状态；`.json` 存在且匹配时会自动续传。
pub async fn upload_resumable(
    client: &Client,
    opts: UploadOptions,
    journal_dir: &Path,
) -> Result<UploadOutcome> {
    let size = tokio::fs::metadata(&opts.local_path).await?.len();
    let name = opts.name.clone().unwrap_or_else(|| {
        opts.local_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("upload.bin")
            .to_string()
    });
    let sha256 = sha256_file(&opts.local_path).await?;
    let journal_path = journal_path(journal_dir, &sha256);

    let parts = build_parts(size);
    let total_parts = parts.len();

    // 1) 尝试续传
    let mut resumed = false;
    let (file_id, upload_id, mut done_parts) = match load_journal(&journal_path) {
        Some(journal) if journal.matches(&name, size, &sha256) => {
            info!(
                target: "cmcd::upload",
                "续传 {}：已完成 {}/{} 片", name, journal.done_parts.len(), total_parts
            );
            resumed = true;
            (journal.file_id, journal.upload_id, journal.done_parts)
        }
        _ => {
            // 2) 全新上传：create
            let create_body = json!({
                "parentFileId": opts.parent_file_id.clone().unwrap_or_else(|| "/".to_string()),
                "name": name,
                "type": "file",
                "size": size,
                "fileRenameMode": "auto_rename",
                "contentType": "application/oct-stream",
                "contentHash": sha256,
                "contentHashAlgorithm": "sha256",
                "parallelUpload": false,
                "partInfos": parts,
            });
            let (_, created) = client.call("/hcy/file/create", &create_body).await?;
            let info = data_of(&created);
            let file_id = str_of(&info, "fileId")
                .ok_or_else(|| AppError::api("NO_FILE_ID", "创建上传任务未返回 fileId"))?;

            let rapid = info
                .get("rapidUpload")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || info.get("exist").and_then(|v| v.as_bool()).unwrap_or(false);
            if rapid {
                info!(target: "cmcd::upload", "秒传命中 {name} fileId={file_id}");
                return Ok(UploadOutcome {
                    file_id,
                    name,
                    size,
                    sha256,
                    rapid: true,
                });
            }

            let upload_id = str_of(&info, "uploadId")
                .ok_or_else(|| AppError::api("NO_UPLOAD_ID", "创建上传任务未返回 uploadId"))?;
            let journal = UploadJournal {
                target_name: name.clone(),
                size,
                sha256: sha256.clone(),
                file_id: file_id.clone(),
                upload_id: upload_id.clone(),
                done_parts: Vec::new(),
            };
            save_journal(&journal_path, &journal)?;
            (file_id, upload_id, Vec::new())
        }
    };

    // 3) 只签缺失分片的地址
    let missing: Vec<Value> = parts
        .iter()
        .filter(|p| {
            let number = p.get("partNumber").and_then(|v| v.as_u64()).unwrap_or(0);
            !done_parts.contains(&number)
        })
        .map(|p| json!({ "partNumber": p.get("partNumber"), "partSize": p.get("partSize") }))
        .collect();

    if !missing.is_empty() {
        let (_, url_res) = client
            .call(
                "/hcy/file/getUploadUrl",
                &json!({
                    "fileId": file_id,
                    "uploadId": upload_id,
                    "partInfos": missing,
                }),
            )
            .await?;
        let urls = pick_part_urls(&data_of(&url_res));
        if urls.is_empty() {
            return Err(AppError::api("NO_PART_URL", "没有拿到分片上传地址"));
        }

        for (part_number, url) in urls {
            let desc = parts
                .iter()
                .find(|p| p.get("partNumber").and_then(|v| v.as_u64()) == Some(part_number))
                .ok_or_else(|| {
                    AppError::api("PART_MISMATCH", format!("分片 {part_number} 没有对应描述"))
                })?;
            let offset = desc
                .pointer("/parallelHashCtx/partOffset")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let part_size = desc
                .get("partSize")
                .and_then(|v| v.as_u64())
                .unwrap_or(8 * 1024 * 1024);

            let buf = read_slice(&opts.local_path, offset, part_size).await?;
            client.put_bytes(&url, buf).await?;

            done_parts.push(part_number);
            done_parts.sort_unstable();
            let journal = UploadJournal {
                target_name: name.clone(),
                size,
                sha256: sha256.clone(),
                file_id: file_id.clone(),
                upload_id: upload_id.clone(),
                done_parts: done_parts.clone(),
            };
            save_journal(&journal_path, &journal)?;
            info!(
                target: "cmcd::upload",
                "分片 {part_number} 完成（{}/{}）", done_parts.len(), total_parts
            );
        }
    }

    // 4) 收尾
    client
        .call(
            "/hcy/file/complete",
            &json!({
                "fileId": file_id,
                "uploadId": upload_id,
                "contentHash": sha256,
                "contentHashAlgorithm": "sha256",
            }),
        )
        .await?;

    let _ = std::fs::remove_file(&journal_path);
    info!(target: "cmcd::upload", "上传完成 {name} fileId={file_id} 续传={resumed}");

    Ok(UploadOutcome {
        file_id,
        name,
        size,
        sha256,
        rapid: false,
    })
}
