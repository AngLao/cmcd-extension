//! 四步上传：`create → getUploadUrl → PUT 分片 → complete`，含 sha256 摘要与秒传命中。

use std::path::PathBuf;

use serde_json::{Value, json};
use tracing::info;

use crate::crypto::sha256_file;
use crate::error::{AppError, Result};
use crate::http::{Client, Response};

/// 分片大小：8 MB，与官方客户端一致。
/// 分片大小：8 MB，与官方客户端一致。
const PART_SIZE: u64 = 8 * 1024 * 1024;
/// 单片上限（阶梯最后一档）。
const PART_SIZE_MAX: u64 = 100 * 1024 * 1024;
/// 小于等于该阈值走单分片（官方客户端同样不分片）。
const SINGLE_PART_LIMIT: u64 = 100 * 1024 * 1024;
/// 云端的分片数上限：**实测 100**。
///
/// 边界实验（唯一内容，只改分片大小）：
/// - 838,860,800 字节按 8 MB 切 = 100 片 → create 接受，且完整上传成功；
/// - 847,249,408 字节按 8 MB 切 = 101 片 → [04000002] 分片信息列表数量不符合标准；
/// - 8,589,934,592 字节按 100 MB 切 = 82 片 → 接受（阶梯顶格可用）。
const MAX_PARTS: u64 = 100;

/// 云端对"分片信息列表数量"不满意时回的业务码。
const PART_COUNT_REJECTED: &str = "04000002";

/// 本次进程里验证过可用的分片大小。
static LEARNED_PART_SIZE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 单个文件的大小上限 = 分片数上限 × 单片上限 = 10,485,760,000 字节（约 9.77 GiB）。
///
/// 超过它的文件无论怎么切都超片数，一定传不上去。盘符层在 create 里据此提前拒绝，
/// 免得写完 10 GB 才报错——剪切场景下来源文件那时已经被资源管理器删了。
pub fn max_file_bytes() -> Option<u64> {
    Some(PART_SIZE_MAX.saturating_mul(MAX_PARTS))
}

/// 本次进程里已验证可用的分片大小（没验证过就是 `None`）。
fn learned_part_size() -> Option<u64> {
    let learned = LEARNED_PART_SIZE.load(std::sync::atomic::Ordering::Relaxed);
    (learned != 0).then_some(learned)
}

/// 起手用多大的分片：直接按"最多 100 片"反算，取整到 1 MiB。
///
/// 不再靠"8 MB 起、被拒再翻倍"试错——那样每个大文件都要先吃几次拒绝才找到答案。
/// 反算值对 100 MB 以下的文件没有影响（clamp 到 8 MB）。
fn initial_part_size(size: u64) -> u64 {
    if let Some(learned) = learned_part_size() {
        return learned;
    }
    const MIB: u64 = 1024 * 1024;
    let needed = size.div_ceil(MAX_PARTS).div_ceil(MIB) * MIB;
    needed.clamp(PART_SIZE, PART_SIZE_MAX)
}

#[derive(Debug)]
pub struct UploadOptions {
    pub local_path: PathBuf,
    pub parent_file_id: Option<String>,
    pub name: Option<String>,
    /// 调用方已经算好的 sha256：省掉一次整文件重读。
    pub sha256: Option<String>,
    /// 小文件的一次性读入：同一份字节既用于算哈希也用于 PUT，省掉第二次读盘。
    pub buffer: Option<Vec<u8>>,
}

#[derive(Debug)]
pub struct UploadOutcome {
    pub file_id: String,
    pub name: String,
    pub size: u64,
    pub sha256: String,
    pub rapid: bool,
}

fn data_of(res: &Response) -> Value {
    res.json
        .as_ref()
        .and_then(|j| j.get("data"))
        .cloned()
        .unwrap_or(Value::Null)
}

fn str_of(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(|v| v.as_str()).map(str::to_string)
}

pub(crate) fn build_parts(size: u64) -> Vec<Value> {
    build_parts_with(size, PART_SIZE)
}

/// 按指定分片大小切分；单片能装下就只给一片。
fn build_parts_with(size: u64, part_size: u64) -> Vec<Value> {
    if size == 0 {
        return vec![json!({
            "parallelHashCtx": { "partOffset": 0 },
            "partNumber": 1,
            "partSize": 0,
        })];
    }
    if size <= SINGLE_PART_LIMIT {
        return vec![json!({
            "parallelHashCtx": { "partOffset": 0 },
            "partNumber": 1,
            "partSize": size,
        })];
    }

    let part_size = part_size.clamp(1024 * 1024, PART_SIZE_MAX);
    let mut parts = Vec::new();
    let mut offset = 0u64;
    let mut number = 1u64;
    while offset < size {
        let this = std::cmp::min(part_size, size - offset);
        parts.push(json!({
            "parallelHashCtx": { "partOffset": offset },
            "partNumber": number,
            "partSize": this,
        }));
        offset += this;
        number += 1;
    }
    parts
}

pub(crate) async fn read_slice(
    path: &std::path::Path,
    offset: u64,
    length: u64,
) -> Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    let mut file = tokio::fs::File::open(path).await?;
    file.seek(std::io::SeekFrom::Start(offset)).await?;
    let mut buf = vec![0u8; length as usize];

    // 允许短读：零字节文件（Windows WebDAV 重定向器常见的"先建空占位"）第一次读取就 EOF。
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..]).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(buf)
}

/// 取分片直传地址，按 `partNumber` 升序返回。
pub(crate) fn pick_part_urls(data: &Value) -> Vec<(u64, String)> {
    let mut out: Vec<(u64, String)> = data
        .get("partInfos")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|p| {
                    let number = p.get("partNumber")?.as_u64()?;
                    let url = p
                        .get("uploadUrl")
                        .or_else(|| p.get("url"))
                        .and_then(|v| v.as_str())?;
                    Some((number, url.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by_key(|(number, _)| *number);
    out
}

/// 上传一个真实文件。调用方负责清理测试产生的云端文件。
pub async fn upload_file(client: &Client, opts: UploadOptions) -> Result<UploadOutcome> {
    let size = tokio::fs::metadata(&opts.local_path).await?.len();
    let name = opts.name.clone().unwrap_or_else(|| {
        opts.local_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("upload.bin")
            .to_string()
    });
    // 单分片文件且调用方已把内容读进内存：直接复用这份字节，省掉第二次读盘。
    let mut single_buffer = opts.buffer;
    let sha256 = match &opts.sha256 {
        Some(value) => value.clone(),
        None => sha256_file(&opts.local_path).await?,
    };
    info!(target: "cmcd::upload", "摘要 {name} size={size} sha256={sha256}");

    // 分片大小阶梯：8 MB 起，被云端以"分片数量不符合标准"拒绝就翻倍重试。
    // 大文件（如 5.28 GB）按 8 MB 切是 676 片，云端不接受；翻倍到能通过为止。
    let mut part_size = initial_part_size(size);
    let (parts, created) = loop {
        let parts = build_parts_with(size, part_size);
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
        match client.call("/hcy/file/create", &create_body).await {
            Ok((_, created)) => {
                if learned_part_size() != Some(part_size) {
                    LEARNED_PART_SIZE.store(part_size, std::sync::atomic::Ordering::Relaxed);
                    info!(
                        target: "cmcd::upload",
                        "分片大小定为 {} MB（{} 片），后续大文件直接用它",
                        part_size / (1024 * 1024),
                        parts.len()
                    );
                }
                break (parts, created);
            }
            Err(err)
                if err.code() == Some(PART_COUNT_REJECTED)
                    && part_size < PART_SIZE_MAX
                    && size > SINGLE_PART_LIMIT =>
            {
                let next = (part_size * 2).min(PART_SIZE_MAX);
                tracing::warn!(
                    target: "cmcd::upload",
                    "云端拒绝 {} 片的 {name}（{} 字节），改用 {} MB 分片重试",
                    parts.len(),
                    size,
                    next / (1024 * 1024)
                );
                part_size = next;
            }
            Err(err) => return Err(err),
        }
    };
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

    // 实测：create 的响应里已经带齐每个分片的预签名 uploadUrl（单分片和多分片都全），
    // 所以 getUploadUrl 这一步通常能省掉——每文件少一次往返（约 +33% 吞吐）。
    let mut urls = pick_part_urls(&info);
    if urls.len() < parts.len() {
        let part_desc: Vec<Value> = parts
            .iter()
            .map(|p| {
                json!({
                    "partNumber": p.get("partNumber"),
                    "partSize": p.get("partSize"),
                })
            })
            .collect();

        let (_, url_res) = client
            .call(
                "/hcy/file/getUploadUrl",
                &json!({
                    "fileId": file_id,
                    "uploadId": upload_id,
                    "partInfos": part_desc,
                }),
            )
            .await?;

        urls = pick_part_urls(&data_of(&url_res));
    }
    if urls.is_empty() {
        return Err(AppError::api("NO_PART_URL", "没有拿到分片上传地址"));
    }

    // 分片必须**严格按顺序**上传：云端按 `parallelHashCtx` 做链式哈希，
    // 乱序会返回 `InvalidPartOrder: fail to get previous part hash context`（实测）。
    // 所以单文件内的并发上不去，提升只能靠跨文件并发。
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
            .unwrap_or(PART_SIZE);

        let buf = match single_buffer.take() {
            Some(bytes) => bytes,
            None => read_slice(&opts.local_path, offset, part_size).await?,
        };
        match client.put_bytes(&url, buf).await {
            Ok(_) => {
                info!(
                    target: "cmcd::upload",
                    "分片 {part_number} 完成 offset={offset} size={part_size}"
                );
            }
            Err(err) => {
                // 偶发 5xx 重试一次（并发上传实测出现 502，顺序上传也有抖动）。
                info!(
                    target: "cmcd::upload",
                    "分片 {part_number} 失败，重试一次：{err}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                let buf = match single_buffer.take() {
                    Some(bytes) => bytes,
                    None => read_slice(&opts.local_path, offset, part_size).await?,
                };
                client.put_bytes(&url, buf).await?;
                info!(
                    target: "cmcd::upload",
                    "分片 {part_number} 重试成功 offset={offset} size={part_size}"
                );
            }
        }
    }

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

    info!(target: "cmcd::upload", "上传完成 {name} fileId={file_id}");
    Ok(UploadOutcome {
        file_id,
        name,
        size,
        sha256,
        rapid: false,
    })
}
