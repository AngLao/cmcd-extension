use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::{AppError, Result};
use crate::http::Client;

/// 老版根目录 ID 兼容值，出现时一律归一化成 `/`。
const ROOT_LEGACY_ID: &str = "00019700101000000001";

fn to_parent_id(id: Option<&str>) -> String {
    match id {
        None | Some("") | Some("root") | Some(ROOT_LEGACY_ID) => "/".to_string(),
        Some(other) => other.to_string(),
    }
}

/// 列表项。字段名与云盘返回体一致，`type` 为 `file` / `folder`。
#[derive(Debug, Clone, Deserialize)]
pub struct FileEntry {
    #[serde(rename = "fileId", default)]
    pub file_id: String,
    #[serde(rename = "parentFileId", default)]
    pub parent_file_id: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(rename = "updatedAt", default)]
    pub updated_at: Option<String>,
    #[serde(rename = "createdAt", default)]
    pub created_at: Option<String>,
    #[serde(rename = "contentHash", default)]
    pub content_hash: Option<String>,
    #[serde(rename = "contentHashAlgorithm", default)]
    pub content_hash_algorithm: Option<String>,
    #[serde(rename = "fileExtension", default)]
    pub file_extension: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
}

impl FileEntry {
    pub fn is_dir(&self) -> bool {
        self.kind == "folder"
    }
}

/// 一页列表结果。
#[derive(Debug, Default)]
pub struct ListPage {
    pub items: Vec<FileEntry>,
    pub next_cursor: String,
    pub raw: Option<Value>,
}

#[derive(Debug)]
pub struct ListOptions {
    pub parent_file_id: Option<String>,
    pub page_size: u32,
    pub page_cursor: String,
    pub order_by: String,
    pub order_direction: String,
}

impl Default for ListOptions {
    fn default() -> Self {
        Self {
            parent_file_id: None,
            page_size: 100,
            page_cursor: String::new(),
            order_by: "name".to_string(),
            order_direction: "ASC".to_string(),
        }
    }
}

pub async fn list(client: &Client, opts: ListOptions) -> Result<ListPage> {
    let body = json!({
        "parentFileId": to_parent_id(opts.parent_file_id.as_deref()),
        "pageInfo": { "pageSize": opts.page_size, "pageCursor": opts.page_cursor },
        "orderBy": opts.order_by,
        "orderDirection": opts.order_direction,
        "imageThumbnailStyleList": ["Small", "Middle", "Big", "Large"],
    });

    let (_, res) = client.call("/hcy/file/list", &body).await?;
    let data = res
        .json
        .as_ref()
        .and_then(|j| j.get("data"))
        .cloned()
        .unwrap_or(Value::Null);

    // 后端两代字段不同：items / fileList / list / contents / files，取第一个数组。
    let items_value = ["items", "fileList", "list", "contents", "files"]
        .iter()
        .find_map(|k| data.get(*k).filter(|v| v.is_array()))
        .cloned()
        .unwrap_or_else(|| {
            if data.is_array() {
                data.clone()
            } else {
                Value::Array(vec![])
            }
        });

    let items: Vec<FileEntry> = serde_json::from_value(items_value).unwrap_or_default();

    let next_cursor = ["nextPageCursor", "pageCursor"]
        .iter()
        .find_map(|k| data.get(*k).and_then(|v| v.as_str()))
        .map(|s| s.to_string())
        .or_else(|| {
            data.get("pageInfo")
                .and_then(|p| p.get("nextPageCursor"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_default();

    Ok(ListPage {
        items,
        next_cursor,
        raw: Some(data),
    })
}

/// 回收站列表项（只取定位与显示需要的字段）。
#[derive(Debug, Clone, Deserialize)]
pub struct RecycleItem {
    #[serde(rename = "fileId", default)]
    pub file_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size: Option<u64>,
}

pub async fn recycle_list(client: &Client, page_size: u32) -> Result<Vec<RecycleItem>> {
    let (_, res) = client
        .call(
            "/hcy/recyclebin/list",
            &json!({ "pageInfo": { "pageCursor": "", "pageSize": page_size } }),
        )
        .await?;
    let items = res
        .json
        .as_ref()
        .and_then(|j| j.get("data"))
        .and_then(|d| d.get("items").or_else(|| d.get("fileList")))
        .cloned()
        .unwrap_or(Value::Null);
    Ok(serde_json::from_value(items).unwrap_or_default())
}

/// 容量：`diskSize` / `freeDiskSize` / `quotaList`。
pub async fn quota(client: &Client) -> Result<Value> {
    let (outcome, _) = client.call("/user/disk/quota/detail", &json!({})).await?;
    Ok(outcome.data.unwrap_or(Value::Null))
}

/// 送回收站（可还原）。
pub async fn trash(client: &Client, file_ids: &[String]) -> Result<()> {
    client
        .call(
            "/hcy/recyclebin/batchTrash",
            &json!({ "fileIds": file_ids }),
        )
        .await?;
    Ok(())
}

/// 彻底删除（回收站里的条目）。探针清场用。
pub async fn purge(client: &Client, file_ids: &[String]) -> Result<()> {
    client
        .call("/hcy/file/batchDelete", &json!({ "fileIds": file_ids }))
        .await?;
    Ok(())
}

/// 新建文件夹，返回云端返回的 data（含 fileId）。
pub async fn create_folder(client: &Client, parent: Option<&str>, name: &str) -> Result<Value> {
    let (outcome, _) = client
        .call(
            "/hcy/file/create",
            &json!({
                "parentFileId": to_parent_id(parent),
                "name": name,
                "type": "folder",
            }),
        )
        .await?;
    Ok(outcome.data.unwrap_or(Value::Null))
}

/// 同目录改名。
pub async fn rename(client: &Client, file_id: &str, name: &str) -> Result<()> {
    client
        .call(
            "/hcy/file/update",
            &json!({ "fileId": file_id, "name": name }),
        )
        .await?;
    Ok(())
}

fn task_id_of(data: &Value) -> Option<String> {
    ["taskId", "taskID", "id"]
        .iter()
        .find_map(|k| data.get(*k).and_then(|v| v.as_str()).map(str::to_string))
}

pub async fn batch_move(client: &Client, file_ids: &[String], to_parent: &str) -> Result<()> {
    let (_, res) = client
        .call(
            "/hcy/file/batchMove",
            &json!({ "fileIds": file_ids, "toParentFileId": to_parent }),
        )
        .await?;
    let task = res
        .json
        .as_ref()
        .and_then(|j| j.get("data"))
        .and_then(task_id_of);
    match task {
        Some(id) => await_task(client, &id).await,
        None => Ok(()),
    }
}

pub async fn batch_copy(client: &Client, file_ids: &[String], to_parent: &str) -> Result<()> {
    let (_, res) = client
        .call(
            "/hcy/file/batchCopy",
            &json!({ "fileIds": file_ids, "toParentFileId": to_parent }),
        )
        .await?;
    let task = res
        .json
        .as_ref()
        .and_then(|j| j.get("data"))
        .and_then(task_id_of);
    match task {
        Some(id) => await_task(client, &id).await,
        None => Ok(()),
    }
}

/// 等待异步任务到终态。移动/复制/删除都是异步的，不等待就返回会让客户端以为已完成。
pub async fn await_task(client: &Client, task_id: &str) -> Result<()> {
    use std::time::{Duration, Instant};

    const TERMINAL: [&str; 5] = ["Failed", "Cancel", "Canceled", "Timeout", "Fail"];
    let started = Instant::now();

    while started.elapsed() < Duration::from_secs(60) {
        let (_, res) = client
            .call("/hcy/task/get", &json!({ "taskId": task_id }))
            .await?;
        let info = res
            .json
            .as_ref()
            .and_then(|j| j.get("data"))
            .and_then(|d| d.get("taskInfo"))
            .cloned()
            .unwrap_or(Value::Null);
        let status = info
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or_default();

        if status == "Succeed" {
            return Ok(());
        }
        if TERMINAL.contains(&status) {
            let code = info.get("code").map(|v| v.to_string()).unwrap_or_default();
            let message = info
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("任务失败");
            return Err(AppError::api(
                code,
                format!("异步任务失败（{status}）：{message}"),
            ));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    Err(AppError::api(
        "TASK_TIMEOUT",
        format!("异步任务超时：{task_id}"),
    ))
}

/// 目录统计：子目录数、文件数、总字节数（云端按需聚合）。
#[derive(Debug, Clone, Default)]
pub struct DirStats {
    pub sub_dirs: u64,
    pub sub_files: u64,
    pub total_size: u64,
}

pub async fn stats_dir(client: &Client, file_id: &str) -> Result<DirStats> {
    let (_, res) = client
        .call("/hcy/file/statsDir", &json!({ "fileId": file_id }))
        .await?;
    let data = res
        .json
        .as_ref()
        .and_then(|j| j.get("data"))
        .cloned()
        .unwrap_or(Value::Null);
    Ok(DirStats {
        sub_dirs: data.get("subDirCount").and_then(Value::as_u64).unwrap_or(0),
        sub_files: data
            .get("subFileCount")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        total_size: data.get("totalSize").and_then(Value::as_u64).unwrap_or(0),
    })
}

/// 从回收站还原。
pub async fn restore(client: &Client, file_ids: &[String]) -> Result<()> {
    client
        .call(
            "/hcy/recyclebin/batchRestore",
            &json!({ "fileIds": file_ids }),
        )
        .await?;
    Ok(())
}

/// 清空回收站。
pub async fn clear_recycle(client: &Client) -> Result<()> {
    client.call("/hcy/recyclebin/clear", &json!({})).await?;
    Ok(())
}
