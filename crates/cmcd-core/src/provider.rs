//! 存储侧的统一契约。WebDAV 层只认这个 trait，不知道背后是哪家云盘。
//!
//! 用 `BoxFuture` 而不是 `async fn`，是为了保持 trait 对象安全（`Arc<dyn StorageProvider>`），
//! 将来接第二家网盘时不需要改调用方。

use std::path::Path;
use std::sync::Arc;

use futures_util::future::BoxFuture;

use crate::api::{download, file, upload};
use crate::error::{AppError, Result};
use crate::vfs::{Vfs, VfsEntry};

pub trait StorageProvider: Send + Sync {
    /// 取条目；不存在返回 `Ok(None)`。
    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Option<VfsEntry>>>;
    /// 列目录（含全部页）。
    fn list<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Vec<VfsEntry>>>;
    /// 新建目录。
    fn mkdir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<()>>;
    /// 用本地文件上传到指定路径（覆盖语义由调用方决定）。
    fn upload<'a>(&'a self, path: &'a str, local: &'a Path) -> BoxFuture<'a, Result<()>>;
    /// 用本地文件覆盖云端同名文件。
    ///
    /// 云盘的创建接口是 auto_rename：同名时**会改名**而不是覆盖。所以这里先删旧的再上传，
    /// 并在上传后校验目标名是否存在；被改名就在父目录里认出新条目挪回来，挪不回来就报错，
    /// 绝不让调用方以为写成功了。
    fn replace<'a>(&'a self, path: &'a str, local: &'a Path) -> BoxFuture<'a, Result<()>>;

    /// 打开文件用于读取（可带 `Range`），返回**上游响应本体**。
    ///
    /// 本程序是云盘的代理：字节必须经过本进程转发，不再把云盘直链交给客户端
    /// （直链会过期、可被外传，而且随机的 `Range` 读取只能靠代理才稳）。
    fn open<'a>(
        &'a self,
        path: &'a str,
        range: Option<(u64, Option<u64>)>,
    ) -> BoxFuture<'a, Result<reqwest::Response>>;
    /// 移动/改名。
    fn move_to<'a>(&'a self, from: &'a str, to: &'a str) -> BoxFuture<'a, Result<()>>;
    /// 复制。
    fn copy<'a>(&'a self, from: &'a str, to: &'a str) -> BoxFuture<'a, Result<()>>;
    /// 删除（进回收站）；`purge` 为真时再从回收站彻底删除。
    fn remove<'a>(&'a self, path: &'a str, purge: bool) -> BoxFuture<'a, Result<()>>;
    /// 容量（字节）。
    fn quota<'a>(&'a self) -> BoxFuture<'a, Result<(u64, u64)>>;

    /// 单文件大小上限；`None` 表示还不知道（协议上限靠上传试出来）。
    ///
    /// 盘符层在 `create` 里用它提前拒绝过大的文件：剪切/移动场景下，如果等到收尾
    /// 上传才失败，来源文件已经被资源管理器删掉了。
    fn max_file_bytes(&self) -> Option<u64> {
        None
    }
}

/// 中国移动云盘的实现。
#[derive(Debug)]
pub struct McloudProvider {
    vfs: Arc<Vfs>,
    /// 上传指纹索引：内容没变就跳过重传（可选，未挂载时按老路子走）。
    index: Option<Arc<crate::upload_index::UploadIndex>>,
    /// `fileId` → 下载直链。每次读都要先换一次直链，而同一文件连着读很多块时
    /// 这一步纯属重复往返；缓存一小段时间，过期或 403 时再换。
    urls: std::sync::Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>,
}

/// 直链缓存有效期：取保守值，签名实际能活更久也没关系，过期就重取。
const URL_TTL: std::time::Duration = std::time::Duration::from_secs(120);
/// 直链缓存条目上限，防止长时间运行后无限增长。
const URL_CACHE_LIMIT: usize = 4096;

/// 不超过这个大小的文件一次性读进内存：同一份字节既算哈希又直接上传，省掉第二次读盘。
const SMALL_FILE_BYTES: u64 = 8 * 1024 * 1024;

impl McloudProvider {
    pub fn new(vfs: Arc<Vfs>) -> Self {
        Self {
            vfs,
            index: None,
            urls: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// 挂上上传指纹索引（内容没变就跳过四步上传）。
    pub fn with_index(mut self, index: Arc<crate::upload_index::UploadIndex>) -> Self {
        self.index = Some(index);
        self
    }

    pub fn vfs(&self) -> &Arc<Vfs> {
        &self.vfs
    }
}

fn parent_path(path: &str) -> String {
    Vfs::parent_of(path).unwrap_or_else(|| "/".to_string())
}

/// 记录目录下当前所有 fileId，用于操作后识别"新出现的那个条目"。
/// 云盘的 copy/move 会沿用源名（冲突时加时间戳后缀），必须事后改名才能满足 WebDAV 的 Destination 语义。
async fn snapshot_ids(
    provider: &McloudProvider,
    dir: &str,
) -> Result<std::collections::HashSet<String>> {
    let entries = provider.vfs.list_dir(dir).await.unwrap_or_default();
    Ok(entries.into_iter().map(|entry| entry.file_id).collect())
}

/// 移动后确认目标可见：按 fileId 对目标路径求值，云端列表延迟时重试。
///
/// 不再用"列目录快照比对"：刚写完的条目云端列表常常还看不到（实测会漏），
/// 快照法会把已经成功的移动报成失败。
async fn ensure_landed(
    provider: &McloudProvider,
    dir: &str,
    file_id: &str,
    wanted_name: &str,
) -> Result<()> {
    let target = format!("{}/{}", dir.trim_end_matches('/'), wanted_name);
    for attempt in 0..4u64 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(250 * attempt)).await;
        }
        provider.vfs.invalidate(dir).await;
        if let Some(entry) = provider.vfs.try_resolve(&target).await
            && entry.file_id == file_id
        {
            return Ok(());
        }
        // 云端可能给换了名字：按 fileId 找回来再改回用户要的名字。
        let found = provider
            .vfs
            .list_dir(dir)
            .await
            .ok()
            .and_then(|entries| entries.into_iter().find(|entry| entry.file_id == file_id));
        if let Some(entry) = found {
            if entry.name != wanted_name {
                file::rename(provider.vfs.client(), file_id, wanted_name).await?;
            }
            provider.vfs.invalidate(dir).await;
            return Ok(());
        }
    }
    Err(AppError::api(
        "COPY_NOT_VISIBLE",
        "移动后在目标目录看不到新条目",
    ))
}

async fn rename_newcomer(
    provider: &McloudProvider,
    dir: &str,
    before: &std::collections::HashSet<String>,
    wanted_name: &str,
) -> Result<()> {
    // 复制会产生新的 fileId，没法按 id 校验，只能比对快照；列表延迟时重试几次。
    for attempt in 0..4u64 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(250 * attempt)).await;
        }
        provider.vfs.invalidate(dir).await;
        let Ok(after) = provider.vfs.list_dir(dir).await else {
            continue;
        };
        let Some(newcomer) = after.iter().find(|entry| !before.contains(&entry.file_id)) else {
            continue;
        };
        if newcomer.name != wanted_name {
            file::rename(provider.vfs.client(), &newcomer.file_id, wanted_name).await?;
            provider.vfs.invalidate(dir).await;
        }
        return Ok(());
    }
    Err(AppError::api(
        "COPY_NOT_VISIBLE",
        "复制后在目标目录看不到新条目",
    ))
}

impl StorageProvider for McloudProvider {
    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Option<VfsEntry>>> {
        Box::pin(async move { Ok(self.vfs.try_resolve(path).await) })
    }

    fn list<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<Vec<VfsEntry>>> {
        Box::pin(async move {
            let entry = self.vfs.resolve(path).await?;
            if !entry.is_dir {
                return Ok(Vec::new());
            }
            self.vfs.list_dir(&entry.path).await
        })
    }

    fn mkdir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.vfs.try_resolve(path).await.is_some() {
                return Err(AppError::api("ALREADY_EXISTS", format!("已存在：{path}")));
            }
            let parent = parent_path(path);
            let name = Vfs::base_name(path);
            let parent_entry = self.vfs.resolve(&parent).await?;
            file::create_folder(self.vfs.client(), Some(&parent_entry.file_id), &name).await?;
            self.vfs.invalidate_parent(path).await;
            Ok(())
        })
    }

    fn upload<'a>(&'a self, path: &'a str, local: &'a Path) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let parent = parent_path(path);
            let name = Vfs::base_name(path);

            // 单遍读盘：小文件一次读入，同一份字节既算哈希又上传。
            let (sha256, size, buffer) = Self::fingerprint(local).await?;
            if self.unchanged(path, &sha256, size).await {
                tracing::debug!(target: "cmcd::upload", "内容未变，跳过上传 {path}");
                return Ok(());
            }

            let parent_entry = self.vfs.resolve(&parent).await?;
            let outcome = upload::upload_file(
                self.vfs.client(),
                upload::UploadOptions {
                    local_path: local.to_path_buf(),
                    parent_file_id: Some(parent_entry.file_id.clone()),
                    name: Some(name.clone()),
                    sha256: Some(sha256.clone()),
                    buffer,
                },
            )
            .await?;
            if outcome.name != name {
                file::rename(self.vfs.client(), &outcome.file_id, &name).await?;
            }
            if let Some(index) = &self.index {
                index.record(
                    path,
                    crate::upload_index::UploadRecord {
                        sha256,
                        size,
                        file_id: outcome.file_id.clone(),
                    },
                );
            }
            self.vfs
                .note_child(&parent_entry.path, &name, Some(entry_of(path, &outcome)))
                .await;
            Ok(())
        })
    }

    fn replace<'a>(&'a self, path: &'a str, local: &'a Path) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let parent = parent_path(path);
            let name = Vfs::base_name(path);

            // 单遍读盘：小文件一次读入（哈希 + 上传同一份字节）。
            let (sha256, size, buffer) = Self::fingerprint(local).await?;
            // 内容没变、云端还是上次那个对象：四步上传直接省掉（0 次云端调用）。
            if self.unchanged(path, &sha256, size).await {
                tracing::debug!(target: "cmcd::upload", "内容未变，跳过上传 {path}");
                return Ok(());
            }

            // 云端不覆盖同名文件（会改名成 name_20260101_...），所以先删旧的。
            // 「是否已存在」优先查目录缓存：批量写入大目录时每文件重列一次是平方级开销。
            if self
                .existing(path)
                .await?
                .is_some_and(|entry| !entry.is_dir)
            {
                self.remove(path, false).await?;
            }

            let parent_entry = self.vfs.resolve(&parent).await?;
            let outcome = upload::upload_file(
                self.vfs.client(),
                upload::UploadOptions {
                    local_path: local.to_path_buf(),
                    parent_file_id: Some(parent_entry.file_id.clone()),
                    name: Some(name.clone()),
                    sha256: Some(sha256.clone()),
                    buffer,
                },
            )
            .await?;

            // 万一云端仍然自行改名，用返回的 fileId 直接改回来（不再逐个比对目录）。
            if outcome.name != name {
                file::rename(self.vfs.client(), &outcome.file_id, &name).await?;
            }
            if let Some(index) = &self.index {
                index.record(
                    path,
                    crate::upload_index::UploadRecord {
                        sha256,
                        size,
                        file_id: outcome.file_id.clone(),
                    },
                );
            }
            self.vfs
                .note_child(&parent_entry.path, &name, Some(entry_of(path, &outcome)))
                .await;
            Ok(())
        })
    }

    fn open<'a>(
        &'a self,
        path: &'a str,
        range: Option<(u64, Option<u64>)>,
    ) -> BoxFuture<'a, Result<reqwest::Response>> {
        Box::pin(async move {
            let entry = self.vfs.resolve(path).await?;
            if entry.is_dir {
                return Err(AppError::api("IS_DIR", format!("目录不支持下载：{path}")));
            }
            // 直链过期只表现为 403，重取一次就够——所以先按缓存来，失败了再退。
            let mut refreshed = false;
            loop {
                let url = self.download_url(&entry.file_id).await?;
                let mut request = self.vfs.client().raw().get(&url);
                if let Some((start, end)) = range {
                    let spec = match end {
                        Some(end) => format!("bytes={start}-{end}"),
                        None => format!("bytes={start}-"),
                    };
                    request = request.header(reqwest::header::RANGE, spec);
                }
                let response = request
                    .send()
                    .await
                    .map_err(|err| AppError::Network(err.to_string()))?;
                let status = response.status();
                if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
                    // 读越过文件末尾：给上层一个可识别的错误码，让它回 EOF 而不是报磁盘错误。
                    return Err(AppError::api(
                        "RANGE_NOT_SATISFIABLE",
                        format!("请求范围超出文件末尾：{path}"),
                    ));
                }
                if (status == reqwest::StatusCode::FORBIDDEN
                    || status == reqwest::StatusCode::UNAUTHORIZED)
                    && !refreshed
                {
                    // 缓存的直链过期了：作废后重取一次。
                    self.forget_url(&entry.file_id);
                    refreshed = true;
                    continue;
                }
                if !status.is_success() {
                    return Err(AppError::api(
                        "DOWNLOAD_FAILED",
                        format!("上游返回 {status}：{path}"),
                    ));
                }
                return Ok(response);
            }
        })
    }

    fn move_to<'a>(&'a self, from: &'a str, to: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let source = self.vfs.resolve(from).await?;
            let target_parent_path = parent_path(to);
            let target_parent = self.vfs.resolve(&target_parent_path).await?;
            let target_name = Vfs::base_name(to);
            // 按 fileId 判同目录：`/软件/windows工具` 与 `/软件/WINDOWS工具` 是同一个目录，
            // 直接比字符串会误判成跨目录移动。
            let source_parent = self.vfs.resolve(&parent_path(from)).await?;
            let same_dir = source_parent.file_id == target_parent.file_id;

            if same_dir {
                file::rename(self.vfs.client(), &source.file_id, &target_name).await?;
            } else {
                let ids = vec![source.file_id.clone()];
                file::batch_move(self.vfs.client(), &ids, &target_parent.file_id).await?;
                self.vfs.invalidate(&target_parent.path).await;
                ensure_landed(self, &target_parent.path, &source.file_id, &target_name).await?;
            }

            if let Some(index) = &self.index {
                index.rename(from, to);
            }
            self.vfs.invalidate_parent(from).await;
            self.vfs.invalidate_parent(to).await;
            // 用云端的规范路径再作废一次：请求的大小写可能和云端不一致。
            self.vfs.invalidate_parent(&source_parent.path).await;
            self.vfs.invalidate_parent(&target_parent.path).await;
            Ok(())
        })
    }

    fn copy<'a>(&'a self, from: &'a str, to: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let source = self.vfs.resolve(from).await?;
            let target_parent_path = parent_path(to);
            let target_parent = self.vfs.resolve(&target_parent_path).await?;
            let target_name = Vfs::base_name(to);

            let before = snapshot_ids(self, &target_parent.path).await?;
            let ids = vec![source.file_id];
            file::batch_copy(self.vfs.client(), &ids, &target_parent.file_id).await?;
            self.vfs.invalidate(&target_parent.path).await;
            rename_newcomer(self, &target_parent.path, &before, &target_name).await?;
            self.vfs.invalidate_parent(to).await;
            Ok(())
        })
    }

    fn remove<'a>(&'a self, path: &'a str, purge: bool) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let entry = self.vfs.resolve(path).await?;
            self.forget_url(&entry.file_id);
            let ids = vec![entry.file_id];
            file::trash(self.vfs.client(), &ids).await?;
            if purge {
                file::purge(self.vfs.client(), &ids).await?;
            }
            // 只更新这一条，不作废整个目录：批量删除/覆盖时不至于每次重翻页。
            let parent = parent_path(path);
            let name = Vfs::base_name(path);
            if let Some(index) = &self.index {
                index.forget(path);
            }
            self.vfs.note_child(&parent, &name, None).await;
            Ok(())
        })
    }

    fn quota<'a>(&'a self) -> BoxFuture<'a, Result<(u64, u64)>> {
        Box::pin(async move {
            let data = file::quota(self.vfs.client()).await?;
            // 云端 `diskSize` / `freeDiskSize` 的单位是 MB（4235264 → 4136 GB，与旧实现日志一致）。
            const MB: f64 = 1024.0 * 1024.0;
            let total = data.get("diskSize").and_then(|v| v.as_f64()).unwrap_or(0.0) * MB;
            let free = data
                .get("freeDiskSize")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
                * MB;
            Ok((total as u64, free as u64))
        })
    }

    fn max_file_bytes(&self) -> Option<u64> {
        upload::max_file_bytes()
    }
}

impl McloudProvider {
    /// 取下载直链：命中缓存就不打云端接口。
    async fn download_url(&self, file_id: &str) -> Result<String> {
        if let Ok(guard) = self.urls.lock()
            && let Some((url, at)) = guard.get(file_id)
            && at.elapsed() < URL_TTL
        {
            return Ok(url.clone());
        }
        let url = download::download_url(self.vfs.client(), file_id).await?;
        if let Ok(mut guard) = self.urls.lock() {
            if guard.len() >= URL_CACHE_LIMIT {
                guard.clear();
            }
            guard.insert(
                file_id.to_string(),
                (url.clone(), std::time::Instant::now()),
            );
        }
        Ok(url)
    }

    fn forget_url(&self, file_id: &str) {
        if let Ok(mut guard) = self.urls.lock() {
            guard.remove(file_id);
        }
    }

    /// 单遍读盘：小文件一次读入（哈希 + 上传用同一份字节），大文件只算哈希。
    ///
    /// 整段放在阻塞线程池：读盘是阻塞系统调用，哈希是纯 CPU，都不该占 tokio worker。
    async fn fingerprint(local: &Path) -> Result<(String, u64, Option<Vec<u8>>)> {
        let path = local.to_path_buf();
        tokio::task::spawn_blocking(move || -> Result<(String, u64, Option<Vec<u8>>)> {
            let size = std::fs::metadata(&path)?.len();
            if size <= SMALL_FILE_BYTES {
                let bytes = std::fs::read(&path)?;
                let sha = crate::crypto::sha256_bytes(&bytes);
                Ok((sha, size, Some(bytes)))
            } else {
                let sha = crate::crypto::sha256_file_blocking(&path)?;
                Ok((sha, size, None))
            }
        })
        .await
        .map_err(|err| AppError::Config(format!("哈希线程异常：{err}")))?
    }

    /// 本地内容与上次上传一致、且云端还是那次返回的 fileId → 不必重传。
    async fn unchanged(&self, path: &str, sha256: &str, size: u64) -> bool {
        let Some(index) = &self.index else {
            return false;
        };
        let Some(known) = index.lookup(path) else {
            return false;
        };
        if known.size != size || known.sha256 != sha256 {
            return false;
        }
        matches!(
            self.existing(path).await,
            Ok(Some(entry)) if !entry.is_dir && entry.file_id == known.file_id
        )
    }

    /// 目标是否已存在：优先用目录缓存（连续写入不再翻页），缓存未知时才真去解析。
    async fn existing(&self, path: &str) -> Result<Option<VfsEntry>> {
        let parent = parent_path(path);
        let name = Vfs::base_name(path);
        let parent_entry = self.vfs.resolve(&parent).await?;
        if let Some(known) = self.vfs.known_child(&parent_entry.path, &name).await {
            return Ok(known);
        }
        Ok(self.vfs.try_resolve(path).await)
    }
}

/// 上传结果 → 目录缓存里的一条记录（时间用上传时刻，etag 与云端格式保持一致）。
fn entry_of(path: &str, outcome: &upload::UploadOutcome) -> VfsEntry {
    VfsEntry {
        path: path.to_string(),
        name: outcome.name.clone(),
        file_id: outcome.file_id.clone(),
        is_dir: false,
        size: outcome.size,
        mtime: String::new(),
        etag: format!("\"{}-{}\"", outcome.file_id, "local"),
    }
}
