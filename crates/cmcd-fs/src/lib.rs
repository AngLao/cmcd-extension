//! cmcd-extension的 WinFsp 用户态文件系统后端。
//!
//! Windows 上只走这一条挂载路径（WebDAV 只作为服务端给手机/第三方客户端）。
//! 相比 WebDAV 挂载，WinFsp 能直接回答「卷有多大/还剩多少」——这是资源管理器
//! 容量显示唯一可信的来源，也顺带免掉了 50 MB 单文件限制与 `WebClient` 服务依赖。
//!
//! 写入模型：**Flush 即上传**。写落在本地暂存文件（[`staging`]），`Flush` 时整文件上传；
//! 这样"看起来像本地盘"，代价是同一个文件多次小改会重复上传。
#![allow(unsafe_code)]

mod prefetch;
mod staging;
mod uploader;

use prefetch::{MAX_PREFETCH_FILE, PrefetchStats, Prefetcher};

use uploader::{UploadStats, Uploader};

/// 路径 → 暂存的镜像表（文件系统与上传队列共享）。
type Mirror = Arc<Mutex<std::collections::HashMap<String, Arc<Mutex<Staging>>>>>;

use std::ffi::c_void;
use std::future::Future;
use std::mem::size_of_val;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cmcd_core::provider::StorageProvider;
use cmcd_core::vfs::VfsEntry;
use staging::Staging;
use winfsp::filesystem::{
    AsyncFileSystemContext, DirBuffer, DirInfo, FileInfo, FileSecurity, FileSystemContext,
    OpenFileInfo, VolumeInfo, WideNameInfo,
};
use winfsp::host::{FileSystemHost, VolumeParams};
use winfsp::{FspError, U16CStr, winfsp_init};

/// 卷标：资源管理器里显示成「中国移动云盘 (Z:)」。
pub const VOLUME_LABEL: &str = "中国移动云盘";
/// 卷序列号固定，避免每次挂载被当成"新插的盘"。
const VOLUME_SERIAL: u32 = 0x5942_5247;
/// 元数据缓存：让资源管理器连续读属性时不至于每次都打云盘。
const FILE_INFO_TIMEOUT_MS: u32 = 1_000;
/// 容量缓存：配额接口不必每次刷新都问。
const QUOTA_TTL: Duration = Duration::from_secs(30);
/// 镜像表条目上限：只当安全阀用，正常情况由上传完成/句柄关闭自动退场。
const MIRROR_LIMIT: usize = 256;
/// 刚写完的路径在目录列举里保留多久。///
/// 上传完成不等于"下一次列目录就能看到"：云端列表有延迟，本地的目录缓存还有 20 秒
/// 有效期，两者叠起来会让刚写完的文件短暂消失（实测：100 个文件传完 8 秒后列目录
/// 少了一个）。这段时间内由本地记录补位。
const RECENT_TTL: Duration = Duration::from_secs(60);
const RECENT_LIMIT: usize = 4096;
/// 超过这个大小的文件在 `cleanup` 里**同步**上传，不进后台队列。
///
/// 后台队列的意义是让小文件批量复制不必逐个等云端（每文件约 286 ms）。但大文件不一样：
/// 后台上传会让资源管理器在"一个字节都没进云端"的时候就报复制完成、速度显示成
/// 本地磁盘速度（实测几百 MB/s 甚至 GB/s），用户以为传完了；如果随后上传失败，
/// 剪切/移动的来源文件已经被删掉，数据就找不回来了。
/// 同步上传让"复制完成"这个时刻等于"已经在云端"，代价是这段时间里复制进度停在 100%。
const SYNC_UPLOAD_MIN: u64 = 32 * 1024 * 1024;

fn status(code: i32) -> FspError {
    FspError::NTSTATUS(code)
}

fn nope() -> FspError {
    status(windows_sys::Win32::Foundation::STATUS_UNEXPECTED_IO_ERROR)
}

/// 把 provider 的错误翻成对应的 NTSTATUS。
///
/// 全是"功能无效"的后果很实际：资源管理器把目标目录已存在当成"这个盘坏掉了"，
/// 直接中止整个文件夹复制（`ERROR_INVALID_FUNCTION` / MS-DOS 功能无效）。
fn fs_error(err: &cmcd_core::AppError) -> FspError {
    use windows_sys::Win32::Foundation as F;

    match err.code() {
        // 复制到已有同名目录时，Explorer 靠这个码判断"已知情况，继续合并"。
        Some("ALREADY_EXISTS") => status(F::STATUS_OBJECT_NAME_COLLISION),
        Some("NOT_FOUND") => status(F::STATUS_OBJECT_NAME_NOT_FOUND),
        Some("NOT_DIR") | Some("NOT_A_DIR") => status(F::STATUS_NOT_A_DIRECTORY),
        Some("IS_DIR") => status(F::STATUS_FILE_IS_A_DIRECTORY),
        Some("NO_SESSION") | Some("UNAUTHORIZED") | Some("FORBIDDEN") => {
            status(F::STATUS_ACCESS_DENIED)
        }
        _ => match err {
            cmcd_core::AppError::Network(_) => status(F::STATUS_IO_TIMEOUT),
            _ => status(F::STATUS_UNEXPECTED_IO_ERROR),
        },
    }
}

/// 顺序读前探窗口。
///
/// 应用读大文件是按块来的（复制 1 MB 缓冲区就产生一串 1 MB 读），而云端每个 `Range`
/// 都要先换一次直链再 GET 一次。把一次读放大成一窗，后续落在窗内的读直接内存命中，
/// 网络请求数按窗口大小成比例下降。
struct ReadWindow {
    start: u64,
    data: Vec<u8>,
    /// 下一次前探的字节数：连着命中就翻倍，跳读就退回起点。
    next: usize,
}

/// 前探窗口起点与上限。
const WINDOW_MIN: usize = 2 * 1024 * 1024;
const WINDOW_MAX: usize = 8 * 1024 * 1024;

/// 一个打开的句柄。
pub struct FileContext {
    /// 云盘里的绝对路径（`/foo/bar.txt`）。
    path: Mutex<String>,
    /// 当前元数据（写入后更新）。
    info: Mutex<FileInfo>,
    is_dir: bool,
    /// 写入暂存（只有写过/新建的文件才有）。
    staging: Mutex<Option<Staging>>,
    /// 暂存初始化的串行闸：随机写要先下载基线，两个并发写不能各下一遍。
    /// 用 async 锁是因为下载要 `.await`，期间不能持有 `staging` 的同步锁。
    staging_init: tokio::sync::Mutex<()>,
    /// 顺序读前探窗口（只对云端读生效，镜像/暂存/预取都排在它前面）。
    read_window: Mutex<Option<ReadWindow>>,
    /// 取数闸：同一个句柄同时只放一个云端请求出去。
    ///
    /// 应用做顺序读时常会一次挂好几个重叠的读（CopyFileEx、.NET FileStream 都会），
    /// 每个读各自看不到窗口，就会各自发一次 GET——12 MB 的文件实测因此从 1.5 秒
    /// 劣化到 11.5 秒。让它们排队、由第一个把窗口填好，其余直接内存命中。
    fetch_gate: tokio::sync::Mutex<()>,
    /// `SetDelete` 打了标记，`Cleanup` 时真正删除。
    delete_pending: AtomicBool,
}

impl std::fmt::Debug for FileContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileContext")
            .field(
                "path",
                &self.path.lock().map(|p| p.clone()).unwrap_or_default(),
            )
            .field("is_dir", &self.is_dir)
            .field(
                "delete_pending",
                &self.delete_pending.load(Ordering::Relaxed),
            )
            .finish()
    }
}

impl FileContext {
    fn new(path: String, info: FileInfo, is_dir: bool) -> Self {
        Self {
            path: Mutex::new(path),
            info: Mutex::new(info),
            is_dir,
            staging: Mutex::new(None),
            staging_init: tokio::sync::Mutex::new(()),
            read_window: Mutex::new(None),
            fetch_gate: tokio::sync::Mutex::new(()),
            delete_pending: AtomicBool::new(false),
        }
    }

    fn path(&self) -> String {
        self.path.lock().map(|p| p.clone()).unwrap_or_default()
    }

    fn info_copy(&self) -> FileInfo {
        self.info
            .lock()
            .map(|info| info.clone())
            .unwrap_or_default()
    }

    fn set_size(&self, size: u64) {
        if let Ok(mut info) = self.info.lock() {
            info.file_size = size;
            info.allocation_size = size;
        }
    }
}

/// 写入失败的记录（进程内共享，管理台读它显示"有文件没写进网盘"）。
///
/// 需要它是因为 WinFsp 的 `cleanup` 不返回错误：收尾上传失败时，复制方已经以为成功了，
/// 只有这条记录能把失败摆到用户眼前。
#[derive(Debug, Clone, Default)]
pub struct WriteFailures(Arc<Mutex<Vec<String>>>);

impl WriteFailures {
    pub fn record(&self, message: impl Into<String>) {
        if let Ok(mut list) = self.0.lock() {
            list.push(message.into());
            if list.len() > 20 {
                list.remove(0);
            }
        }
    }

    pub fn snapshot(&self) -> Vec<String> {
        self.0.lock().map(|list| list.clone()).unwrap_or_default()
    }
}

/// 文件系统实例：把 WinFsp 回调转给云盘 provider。
pub struct CmcdFs {
    provider: Arc<dyn StorageProvider>,
    runtime: tokio::runtime::Handle,
    quota: Mutex<Option<(u64, u64, Instant)>>,
    dir_buffer: DirBuffer,
    staging_dir: PathBuf,
    /// 挂载盘里不显示的顶层目录（云盘自带的特殊目录）。
    hidden: Vec<String>,
    /// 本次会话里刚写完的文件镜像：路径 → 暂存文件。
    /// 上传还没结束时读取优先命中它，避免"刚写完立刻读"读到云端旧版本。
    mirror: Mirror,
    failures: WriteFailures,
    /// 写后异步上传队列。
    uploader: Uploader,
    /// 跨文件下载预取。
    prefetcher: Prefetcher,
    /// 最近写过的路径 → 条目，用于目录列举补位。
    recent: Mutex<std::collections::VecDeque<(String, VfsEntry, Instant)>>,
}

impl std::fmt::Debug for CmcdFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CmcdFs").finish_non_exhaustive()
    }
}

impl CmcdFs {
    pub fn new(
        provider: Arc<dyn StorageProvider>,
        runtime: tokio::runtime::Handle,
        staging_dir: PathBuf,
        hidden: Vec<String>,
        failures: WriteFailures,
        uploader: Uploader,
        prefetcher: Prefetcher,
    ) -> Self {
        let mirror = Arc::clone(uploader.mirror());
        Self {
            provider,
            runtime,
            quota: Mutex::new(None),
            dir_buffer: DirBuffer::new(),
            staging_dir,
            hidden,
            mirror,
            failures,
            uploader,
            prefetcher,
            recent: Mutex::new(std::collections::VecDeque::new()),
        }
    }

    fn block<F: Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }

    /// 卷容量：`(总字节, 可用字节)`。30 秒缓存，失败时退化成 0（不阻断挂载）。
    fn quota_pair(&self) -> (u64, u64) {
        if let Ok(guard) = self.quota.lock()
            && let Some((total, free, at)) = *guard
            && at.elapsed() < QUOTA_TTL
        {
            return (total, free);
        }
        let pair = match self.block(self.provider.quota()) {
            Ok((total, free)) => (total, free),
            Err(err) => {
                tracing::warn!(target: "cmcd::fs", "读取配额失败：{err}");
                (0, 0)
            }
        };
        if let Ok(mut guard) = self.quota.lock() {
            *guard = Some((pair.0, pair.1, Instant::now()));
        }
        pair
    }

    /// 这个路径是不是落在"被隐藏的顶层目录"里（`/手机图片` 及其子路径）。
    fn is_hidden(&self, path: &str) -> bool {
        let Some(first) = path.trim_start_matches('/').split('/').next() else {
            return false;
        };
        !first.is_empty() && self.hidden.iter().any(|name| name == first)
    }

    fn stat(&self, path: &str) -> Option<VfsEntry> {
        self.block(self.stat_async(path))
    }

    async fn stat_async(&self, path: &str) -> Option<VfsEntry> {
        match self.provider.stat(path).await {
            Ok(Some(entry)) => Some(entry),
            // 写后异步：云端还没落地（后台还在传）时，用本地暂存顶上。
            // 否则「刚写完立刻打开」会拿到"文件不存在"，比读到旧内容更糟。
            Ok(None) => self.local_entry(path),
            Err(err) => {
                tracing::warn!(target: "cmcd::fs", "stat {path} 失败：{err}");
                self.local_entry(path)
            }
        }
    }

    /// 目录下"本地已经写过、云端列表可能还没反映"的条目。
    ///
    /// 两个来源：还没传完的（镜像表），以及最近传完的（`recent`）。
    /// 后者不能省——上传成功到"列目录能看到"之间有延迟，用户会以为文件没写进去。
    fn pending_children(&self, dir: &str) -> Vec<VfsEntry> {
        let mut out: Vec<VfsEntry> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

        if let Ok(mirror) = self.mirror.lock() {
            for (mirror_path, staged) in mirror.iter() {
                let Some((parent, name)) = split_parent(mirror_path) else {
                    continue;
                };
                if parent != dir {
                    continue;
                }
                let size = staged.lock().map(|mut s| s.len().unwrap_or(0)).unwrap_or(0);
                seen.insert(name.to_string());
                out.push(local_entry_of(mirror_path, name, size));
            }
        }

        if let Ok(mut recent) = self.recent.lock() {
            recent.retain(|(_, _, at)| at.elapsed() < RECENT_TTL);
            for (path, entry, _) in recent.iter() {
                let Some((parent, _)) = split_parent(path) else {
                    continue;
                };
                if parent != dir || !seen.insert(entry.name.clone()) {
                    continue;
                }
                out.push(entry.clone());
            }
        }
        out
    }
    /// 用镜像/暂存里的本地副本构造一条条目（云端暂时看不到时用）。
    fn local_entry(&self, path: &str) -> Option<VfsEntry> {
        let entry = self
            .mirror
            .lock()
            .ok()
            .and_then(|mirror| mirror.get(path).cloned())?;
        let size = entry
            .lock()
            .map(|mut staged| staged.len().unwrap_or(0))
            .ok()?;
        Some(local_entry_of(
            path,
            path.rsplit('/').next().unwrap_or_default(),
            size,
        ))
    }

    /// 取（必要时建立）暂存；已有云端内容时先把内容拉下来，保证随机写不会丢前面部分。
    fn ensure_staging(&self, context: &FileContext) -> Result<(), FspError> {
        self.block(self.ensure_staging_async(context))
    }

    async fn ensure_staging_async(&self, context: &FileContext) -> Result<(), FspError> {
        if context
            .staging
            .lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false)
        {
            return Ok(());
        }
        // 基线下载要 `.await`，期间既不能持有 `staging` 的同步锁（Future 会不 Send），
        // 也不能让第二个并发写各下一遍——所以用一把 async 闸把初始化串起来。
        let _init = context.staging_init.lock().await;
        if context
            .staging
            .lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false)
        {
            return Ok(());
        }

        let path = context.path();
        let mut staged = Staging::create(&self.staging_dir, &path).map_err(|err| {
            tracing::warn!(target: "cmcd::fs", "建立暂存失败：{err}");
            nope()
        })?;

        // 已存在的文件：先下载当前内容作为基线。
        if let Some(entry) = self.stat_async(&path).await
            && !entry.is_dir
            && entry.size > 0
        {
            let mut response = self.provider.open(&path, None).await.map_err(|err| {
                tracing::warn!(target: "cmcd::fs", "写入前拉取 {path} 失败：{err}");
                fs_error(&err)
            })?;
            loop {
                let chunk = response.chunk().await.map_err(|err| {
                    tracing::warn!(target: "cmcd::fs", "写入前读正文失败：{err}");
                    nope()
                })?;
                let Some(chunk) = chunk else { break };
                staged.write_at(&chunk, None).map_err(|err| {
                    tracing::warn!(target: "cmcd::fs", "写暂存失败：{err}");
                    nope()
                })?;
            }
            staged.dirty = false;
        }
        if let Ok(mut guard) = context.staging.lock() {
            *guard = Some(staged);
        }
        Ok(())
    }

    /// 把暂存交给后台上传队列（不等待云端），并放进镜像表。
    fn enqueue_staged(&self, context: &FileContext) {
        let path = context.path();
        let Ok(mut guard) = context.staging.lock() else {
            return;
        };
        let Some(staged) = guard.take() else {
            return;
        };
        drop(guard);

        let mut staged = staged;
        let size = staged.len().unwrap_or(0);
        context.set_size(size);
        let staged = Arc::new(Mutex::new(staged));

        // 内容变了：预取缓存里那份是旧的，留着会让"改完再读"读到旧字节。
        self.prefetcher.forget(&path);
        if let Ok(mut guard) = context.read_window.lock() {
            *guard = None;
        }

        // 镜像表：句柄/队列还拿着这份暂存时，读到的都是本地副本。
        if let Ok(mut mirror) = self.mirror.lock() {
            // 渐进淘汰，不整表清空：整表清空会让"还在传的文件"在目录里突然消失、
            // 并且读到云端旧内容。只淘汰没在上传的条目，一次腾出够用的量。
            // 只有真的到上限才算"谁在上传"——批量写入时每文件算一遍是平方级开销。
            if mirror.len() >= MIRROR_LIMIT {
                let in_flight: std::collections::HashSet<String> = mirror
                    .keys()
                    .filter(|candidate| self.uploader.is_in_flight(candidate))
                    .cloned()
                    .collect();
                let excess = mirror.len() + 1 - MIRROR_LIMIT;
                let victims: Vec<String> = mirror
                    .keys()
                    .filter(|candidate| !in_flight.contains(*candidate))
                    .take(excess)
                    .cloned()
                    .collect();
                for victim in victims {
                    mirror.remove(&victim);
                }
            }
            mirror.insert(path.clone(), Arc::clone(&staged));
        }

        if staged.lock().map(|s| s.dirty).unwrap_or(false) {
            self.uploader.enqueue(path.clone(), staged);
        }
        self.note_recent(&path, size);
        tracing::debug!(target: "cmcd::fs", "{path} 已入后台上传队列（{size} 字节）");
    }

    /// 大文件同步上传：`cleanup` 在这里等云端确认，失败则把暂存留在磁盘上。
    ///
    /// 为什么不能走后台队列：资源管理器在 `cleanup` 返回后就会认为复制成功，
    /// 剪切/移动随即删掉来源文件。后台队列此时才刚开始传，一旦失败数据就没了。
    fn upload_sync(&self, context: &FileContext) {
        let path = context.path();
        let Ok(mut guard) = context.staging.lock() else {
            return;
        };
        let Some(mut staged) = guard.take() else {
            return;
        };
        drop(guard);

        let size = staged.len().unwrap_or(0);
        context.set_size(size);
        self.prefetcher.forget(&path);
        if let Ok(mut window) = context.read_window.lock() {
            *window = None;
        }
        self.note_recent(&path, size);
        if !staged.dirty {
            return;
        }

        let local = staged.path().to_path_buf();
        tracing::info!(
            target: "cmcd::fs",
            "{path} 大文件（{size} 字节）同步上传，复制进度会停在 100% 直到云端确认"
        );
        for attempt in 1..=3u32 {
            match self.block(self.provider.replace(&path, &local)) {
                Ok(()) => {
                    tracing::info!(target: "cmcd::fs", "{path} 已上传（{size} 字节）");
                    return;
                }
                Err(err) if attempt < 3 => {
                    tracing::warn!(
                        target: "cmcd::fs",
                        "上传 {path} 第 {attempt} 次失败，退避重试：{err}"
                    );
                    std::thread::sleep(Duration::from_millis(300 * u64::from(attempt)));
                }
                Err(err) => {
                    // 关键：暂存不能删。这是用户文件唯一剩下的副本（剪切场景下来源已被删除）。
                    staged.keep();
                    let hint = format!(
                        "{}：上传失败（已重试 3 次）：{err}。原文件已保留在 {}",
                        path,
                        local.display()
                    );
                    self.failures.record(hint.clone());
                    tracing::error!(target: "cmcd::fs", "{hint}");
                    return;
                }
            }
        }
    }

    /// 记一笔"刚写过"：上传完成到列目录能看到之间有延迟，这段时间靠它补位。
    fn note_recent(&self, path: &str, size: u64) {
        if let Ok(mut recent) = self.recent.lock() {
            let name = path.rsplit('/').next().unwrap_or_default();
            recent.retain(|(existing, _, _)| existing != path);
            recent.push_back((
                path.to_string(),
                local_entry_of(path, name, size),
                Instant::now(),
            ));
            while recent.len() > RECENT_LIMIT {
                recent.pop_front();
            }
        }
    }

    async fn read_impl(
        &self,
        context: &Arc<FileContext>,
        buffer: &mut [u8],
        offset: u64,
    ) -> winfsp::Result<u32> {
        if context.is_dir {
            return Err(status(
                windows_sys::Win32::Foundation::STATUS_NOT_A_DIRECTORY,
            ));
        }
        if buffer.is_empty() {
            return Ok(0);
        }

        // 镜像优先：刚上传完的版本就在这里，避免读到云端旧内容。
        let path_key = context.path();
        let mirrored = self
            .mirror
            .lock()
            .ok()
            .and_then(|mirror| mirror.get(&path_key).cloned());
        if let Some(entry) = mirrored
            && let Ok(mut staged) = entry.lock()
        {
            let read = staged.read_at(buffer, offset).map_err(|err| {
                tracing::warn!(target: "cmcd::fs", "读镜像失败：{err}");
                nope()
            })?;
            if read > 0 {
                return Ok(read as u32);
            }
            return Err(status(windows_sys::Win32::Foundation::STATUS_END_OF_FILE));
        }

        // 有暂存（写过的文件）时先读暂存：它是"云端基线 + 本地改动"的权威副本，
        // 排在预取缓存前面——缓存里那份是改动之前的。
        if let Ok(mut guard) = context.staging.lock()
            && let Some(staged) = guard.as_mut()
        {
            let read = staged.read_at(buffer, offset).map_err(|err| {
                tracing::warn!(target: "cmcd::fs", "读暂存失败：{err}");
                nope()
            })?;
            if read > 0 {
                return Ok(read as u32);
            }
            return Err(status(windows_sys::Win32::Foundation::STATUS_END_OF_FILE));
        }

        // 预取命中：内容已经在内存里，省掉一次云端往返。
        if let Some(bytes) = self.prefetcher.get(&path_key) {
            let start = offset as usize;
            if start >= bytes.len() {
                return Err(status(windows_sys::Win32::Foundation::STATUS_END_OF_FILE));
            }
            let take = (bytes.len() - start).min(buffer.len());
            buffer[..take].copy_from_slice(&bytes[start..start + take]);
            return Ok(take as u32);
        }

        let path = context.path();
        let file_size = context.info_copy().file_size;

        // 窗口命中就直接出，不必排队。
        if let Some(read) = window_take(context, buffer, offset) {
            return Ok(read as u32);
        }

        // 取数闸：同一句柄只放一个请求出去。后面的读等它把窗口填好，
        // 再走一遍窗口检查就能命中——这就是"在途请求去重"。
        let _gate = context.fetch_gate.lock().await;
        if let Some(read) = window_take(context, buffer, offset) {
            return Ok(read as u32);
        }

        let grown = context
            .read_window
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|window| window.next))
            .unwrap_or(WINDOW_MIN);
        let remaining = file_size.saturating_sub(offset);
        let want = if file_size == 0 {
            buffer.len() as u64
        } else if remaining <= WINDOW_MAX as u64 {
            // 剩下的不够一个上限窗口：一次取完，省掉最后那次往返。
            remaining.max(buffer.len() as u64)
        } else {
            (buffer.len().max(grown) as u64).min(remaining)
        };
        let end = offset + want - 1;
        let bytes = match self.fetch_range(&path, offset, end, want).await {
            Ok(bytes) => bytes,
            // 读越过末尾（例如资源管理器探测尾部）：回 EOF，别当成磁盘错误。
            Err(err) if err == "RANGE_NOT_SATISFIABLE" => {
                return Err(status(windows_sys::Win32::Foundation::STATUS_END_OF_FILE));
            }
            Err(err) => {
                tracing::warn!(target: "cmcd::fs", "read {path} 失败：{err}");
                return Err(nope());
            }
        };
        if bytes.is_empty() {
            return Err(status(windows_sys::Win32::Foundation::STATUS_END_OF_FILE));
        }
        let take = bytes.len().min(buffer.len());
        buffer[..take].copy_from_slice(&bytes[..take]);
        // 小文件整份读完就顺手进预取缓存：同一文件被反复打开时不必再走网络。
        if offset == 0 && bytes.len() as u64 == file_size && file_size <= MAX_PREFETCH_FILE {
            self.prefetcher.put(&path, bytes.to_vec());
        }
        if let Ok(mut guard) = context.read_window.lock() {
            // 下一次按"这次实际拉到的窗口"翻倍：连续顺序读会很快涨到上限，
            // 只拉到一个尾巴（快读到文件末尾）时自然回落。
            let next = (bytes.len() * 2).clamp(WINDOW_MIN, WINDOW_MAX);
            *guard = Some(ReadWindow {
                start: offset,
                data: bytes.to_vec(),
                next,
            });
        }
        Ok(take as u32)
    }

    /// 取 `[start, end]` 这一段。
    ///
    /// 单文件内的并行 Range 实测没有意义：单条连接 12.9 MB/s，拆成 4 条是 13.6 MB/s
    /// （32 MB 文件、6 次中位数 2473 vs 2348 ms），差在噪声里却要多占 4 倍连接。
    /// 所以这里就是一条 Range，下载的并发只做在"不同文件"上（见 [`prefetch`]）。
    async fn fetch_range(
        &self,
        path: &str,
        start: u64,
        end: u64,
        _want: u64,
    ) -> Result<Vec<u8>, String> {
        let response = self
            .provider
            .open(path, Some((start, Some(end))))
            .await
            .map_err(|err| err.to_string())?;
        response
            .bytes()
            .await
            .map(|bytes| bytes.to_vec())
            .map_err(|err| err.to_string())
    }

    async fn write_impl(
        &self,
        context: &Arc<FileContext>,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        _constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<u32> {
        if context.is_dir {
            return Err(status(
                windows_sys::Win32::Foundation::STATUS_NOT_A_DIRECTORY,
            ));
        }
        self.ensure_staging_async(context).await?;

        let mut guard = context.staging.lock().map_err(|_| nope())?;
        let Some(staged) = guard.as_mut() else {
            return Err(nope());
        };
        let written = staged
            .write_at(buffer, if write_to_eof { None } else { Some(offset) })
            .map_err(|err| {
                tracing::warn!(target: "cmcd::fs", "写暂存失败：{err}");
                if err.kind() == std::io::ErrorKind::NotFound {
                    // 暂存被外部删除（杀毒软件隔离）：明确告诉调用者"文件已删除"，
                    // 而不是含糊的"函数不正确"，否则用户只看到一句看不懂的复制失败。
                    self.failures.record(format!("{}：{err}", context.path()));
                    return status(windows_sys::Win32::Foundation::STATUS_FILE_DELETED);
                }
                nope()
            })?;
        let size = staged.len().map_err(|_| nope())?;
        drop(guard);
        context.set_size(size);
        *file_info = context.info_copy();
        Ok(written as u32)
    }

    async fn read_directory_impl(
        &self,
        context: &Arc<FileContext>,
        _pattern: Option<&U16CStr>,
        marker: winfsp::filesystem::DirMarker<'_>,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        if !context.is_dir {
            return Err(status(
                windows_sys::Win32::Foundation::STATUS_NOT_A_DIRECTORY,
            ));
        }
        let path = context.path();
        let mut entries = self.provider.list(&path).await.map_err(|err| {
            tracing::warn!(target: "cmcd::fs", "list {path} 失败：{err}");
            fs_error(&err)
        })?;
        // 写后异步：刚写完、后台还没传完的文件不在云端列表里，但它在镜像里——
        // 不并进来的话，用户会看到"文件夹里没有刚写的文件"。
        // 已经出现在云端列表里的同名条目要跳过，否则同一个文件会列两次。
        let listed: std::collections::HashSet<String> =
            entries.iter().map(|entry| entry.name.clone()).collect();
        entries.extend(
            self.pending_children(&path)
                .into_iter()
                .filter(|entry| !listed.contains(&entry.name)),
        );
        {
            let at_root = path == "/";
            let lock = self.dir_buffer.acquire(true, Some(entries.len() as u32))?;
            for entry in &entries {
                if at_root && self.hidden.iter().any(|name| name == &entry.name) {
                    continue;
                }
                let mut dir_info = DirInfo::<255>::new();
                *dir_info.file_info_mut() = file_info_of(entry);
                if dir_info.set_name(&entry.name).is_err() {
                    continue;
                }
                lock.write(&mut dir_info)?;
            }
        }
        Ok(self.dir_buffer.read(marker, buffer))
    }
}

/// 云盘条目 → WinFsp 文件信息。
fn file_info_of(entry: &VfsEntry) -> FileInfo {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    };

    let now = filetime_now();
    FileInfo {
        file_attributes: if entry.is_dir {
            FILE_ATTRIBUTE_DIRECTORY
        } else {
            FILE_ATTRIBUTE_NORMAL
        },
        file_size: if entry.is_dir { 0 } else { entry.size },
        allocation_size: if entry.is_dir { 0 } else { entry.size },
        creation_time: now,
        last_access_time: now,
        last_write_time: now,
        change_time: now,
        ..Default::default()
    }
}

/// WinFsp 的 100ns 时间戳（1601-01-01 起算）。
fn filetime_now() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    const EPOCH_DIFF: u64 = 116_444_736_000_000_000;
    EPOCH_DIFF + since.as_nanos() as u64 / 100
}

impl FileSystemContext for CmcdFs {
    type FileContext = Arc<FileContext>;

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> winfsp::Result<()> {
        let (total, free) = self.quota_pair();
        out_volume_info.total_size = total;
        out_volume_info.free_size = free;
        out_volume_info.set_volume_label(VOLUME_LABEL);
        Ok(())
    }

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _security_descriptor: Option<&mut [c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> winfsp::Result<FileSecurity> {
        let path = normalize(&file_name.to_string_lossy());
        // 被隐藏的顶层目录（手机图片/AI空间…）对外表现为"不存在"。
        if self.is_hidden(&path) {
            return Err(status(
                windows_sys::Win32::Foundation::STATUS_OBJECT_NAME_NOT_FOUND,
            ));
        }
        let Some(entry) = self.stat(&path) else {
            return Err(status(
                windows_sys::Win32::Foundation::STATUS_OBJECT_NAME_NOT_FOUND,
            ));
        };
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes: file_info_of(&entry).file_attributes,
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        _create_options: u32,
        _granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Arc<FileContext>> {
        let path = normalize(&file_name.to_string_lossy());
        // 被隐藏的顶层目录（手机图片/AI空间…）对外表现为"不存在"。
        if self.is_hidden(&path) {
            return Err(status(
                windows_sys::Win32::Foundation::STATUS_OBJECT_NAME_NOT_FOUND,
            ));
        }
        let Some(entry) = self.stat(&path) else {
            return Err(status(
                windows_sys::Win32::Foundation::STATUS_OBJECT_NAME_NOT_FOUND,
            ));
        };
        let info = file_info_of(&entry);
        *file_info.as_mut() = info.clone();
        // 打开一个小文件时顺手把同目录后面几个文件预取进来（Cross-file 并发）。
        if !entry.is_dir && entry.size <= MAX_PREFETCH_FILE {
            self.prefetcher
                .kick(Arc::clone(&self.provider), &self.runtime, path.clone());
        }
        Ok(Arc::new(FileContext::new(path, info, entry.is_dir)))
    }

    #[allow(clippy::too_many_arguments)]
    fn create(
        &self,
        file_name: &U16CStr,
        _create_options: u32,
        _granted_access: u32,
        file_attributes: u32,
        _security_descriptor: Option<&[c_void]>,
        allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Arc<FileContext>> {
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;

        let path = normalize(&file_name.to_string_lossy());
        let is_dir = file_attributes & FILE_ATTRIBUTE_DIRECTORY != 0;

        if is_dir {
            self.block(self.provider.mkdir(&path)).map_err(|err| {
                tracing::warn!(target: "cmcd::fs", "建目录 {path} 失败：{err}");
                fs_error(&err)
            })?;
            let info = FileInfo {
                file_attributes: FILE_ATTRIBUTE_DIRECTORY,
                ..Default::default()
            };
            *file_info.as_mut() = info.clone();
            return Ok(Arc::new(FileContext::new(path, info, true)));
        }

        // 超过协议上限的文件在建立暂存之前就拒绝：剪切/移动时资源管理器要等复制成功
        // 才删来源，这里早点报"文件太大"，来源就还在。
        if let Some(limit) = self.provider.max_file_bytes()
            && allocation_size > limit
        {
            tracing::warn!(
                target: "cmcd::fs",
                "拒绝创建 {path}：{allocation_size} 字节超过单文件上限 {limit} 字节"
            );
            return Err(status(
                windows_sys::Win32::Foundation::STATUS_FILE_TOO_LARGE,
            ));
        }

        let staged = Staging::create(&self.staging_dir, &path).map_err(|err| {
            tracing::warn!(target: "cmcd::fs", "建立暂存失败：{err}");
            nope()
        })?;
        self.prefetcher.forget(&path);
        let info = FileInfo::default();
        *file_info.as_mut() = info.clone();
        let context = FileContext::new(path, info, false);
        if let Ok(mut guard) = context.staging.lock() {
            *guard = Some(staged);
        }
        Ok(Arc::new(context))
    }

    fn overwrite(
        &self,
        context: &Arc<FileContext>,
        _file_attributes: u32,
        _replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        let path = context.path();
        let staged = Staging::create(&self.staging_dir, &path).map_err(|err| {
            tracing::warn!(target: "cmcd::fs", "覆盖时建立暂存失败：{err}");
            nope()
        })?;
        self.prefetcher.forget(&path);
        if let Ok(mut guard) = context.read_window.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = context.staging.lock() {
            *guard = Some(staged);
        }
        context.set_size(0);
        *file_info = context.info_copy();
        Ok(())
    }

    fn close(&self, context: Arc<FileContext>) {
        // 前探窗口是句柄级缓存，句柄没了就没用了。
        if let Ok(mut guard) = context.read_window.lock() {
            *guard = None;
        }
        // 暂存只在"句柄存活 + 上传没结束"期间有用。上传完成后云端已是新内容，
        // 镜像条目就该退场：否则大文件副本会一直占磁盘，还会被杀毒软件反复扫。
        let path = context.path();
        if self.uploader.is_in_flight(&path) {
            // 队列还在传：条目由队列在完成后移除。
            return;
        }
        if let Ok(mut mirror) = self.mirror.lock() {
            mirror.remove(&path);
        }
    }

    fn cleanup(&self, context: &Arc<FileContext>, _file_name: Option<&U16CStr>, flags: u32) {
        let path = context.path();
        // 删除信号有两个来源：`SetDelete` 打的标记（DeleteFile 走这条），
        // 以及 cleanup 自己的 `FspCleanupDelete` 标志（资源管理器的 IFileOperation 走这条）。
        // 只认前者会导致"资源管理器里删不掉文件"。
        let delete = context.delete_pending.load(Ordering::Relaxed)
            || flags & winfsp::constants::FspCleanupFlags::FspCleanupDelete as u32 != 0;
        tracing::debug!(
            target: "cmcd::fs",
            "cleanup {path} flags=0x{flags:04X} delete={delete}"
        );
        if delete {
            // 先把暂存丢掉，避免 Drop 时又去上传。
            if let Ok(mut guard) = context.staging.lock() {
                *guard = None;
            }
            self.prefetcher.forget(&path);
            if let Ok(mut guard) = context.read_window.lock() {
                *guard = None;
            }
            if let Ok(mut recent) = self.recent.lock() {
                recent.retain(|(existing, _, _)| existing != &path);
            }
            if let Err(err) = self.block(self.provider.remove(&path, false)) {
                tracing::warn!(target: "cmcd::fs", "删除 {path} 失败：{err}");
            } else {
                tracing::info!(target: "cmcd::fs", "已删除 {path}");
            }
            return;
        }
        // 大文件同步传：让"复制完成"等于"已经进了云端"。小文件仍走后台队列
        // （批量复制时每文件 286 ms 的串行等待才是要避免的）。
        if context.info_copy().file_size >= SYNC_UPLOAD_MIN {
            self.upload_sync(context);
            return;
        }
        // 写后异步：把暂存交给后台队列，cleanup 不等待云端（否则串行 286 ms/文件）。
        self.enqueue_staged(context);
    }

    fn flush(
        &self,
        context: Option<&Arc<FileContext>>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        // 写后异步：Flush 只保证本地暂存已写好；上传在 cleanup（句柄关闭）时入队。
        if let Some(context) = context {
            *file_info = context.info_copy();
        }
        Ok(())
    }

    fn get_file_info(
        &self,
        context: &Arc<FileContext>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        *file_info = context.info_copy();
        Ok(())
    }

    fn read(
        &self,
        context: &Arc<FileContext>,
        buffer: &mut [u8],
        offset: u64,
    ) -> winfsp::Result<u32> {
        self.block(self.read_impl(context, buffer, offset))
    }

    #[allow(clippy::too_many_arguments)]
    fn write(
        &self,
        context: &Arc<FileContext>,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<u32> {
        self.block(self.write_impl(
            context,
            buffer,
            offset,
            write_to_eof,
            constrained_io,
            file_info,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn set_basic_info(
        &self,
        context: &Arc<FileContext>,
        _file_attributes: u32,
        _creation_time: u64,
        _last_access_time: u64,
        _last_write_time: u64,
        _last_change_time: u64,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        // 云盘不支持改时间戳；接受请求但不假装成功（信息里仍是服务端的值）。
        *file_info = context.info_copy();
        Ok(())
    }

    fn set_file_size(
        &self,
        context: &Arc<FileContext>,
        new_size: u64,
        _set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        self.ensure_staging(context)?;
        let mut guard = context.staging.lock().map_err(|_| nope())?;
        let Some(staged) = guard.as_mut() else {
            return Err(nope());
        };
        staged.set_len(new_size).map_err(|err| {
            tracing::warn!(target: "cmcd::fs", "调整大小失败：{err}");
            nope()
        })?;
        context.set_size(new_size);
        *file_info = context.info_copy();
        Ok(())
    }

    fn set_delete(
        &self,
        context: &Arc<FileContext>,
        _file_name: &U16CStr,
        delete_file: bool,
    ) -> winfsp::Result<()> {
        tracing::debug!(target: "cmcd::fs", "set_delete {} -> {delete_file}", context.path());
        context.delete_pending.store(delete_file, Ordering::Relaxed);
        Ok(())
    }

    fn rename(
        &self,
        context: &Arc<FileContext>,
        _file_name: &U16CStr,
        new_file_name: &U16CStr,
        _replace_if_exists: bool,
    ) -> winfsp::Result<()> {
        let from = context.path();
        let to = normalize(&new_file_name.to_string_lossy());
        self.block(self.provider.move_to(&from, &to))
            .map_err(|err| {
                tracing::warn!(target: "cmcd::fs", "改名 {from} -> {to} 失败：{err}");
                fs_error(&err)
            })?;
        if let Ok(mut path) = context.path.lock() {
            *path = to.clone();
        }
        // 改名后两条路径上的缓存都不再可信。
        self.prefetcher.forget(&from);
        self.prefetcher.forget(&to);
        if let Ok(mut guard) = context.read_window.lock() {
            *guard = None;
        }
        if let Ok(mut recent) = self.recent.lock() {
            recent.retain(|(existing, _, _)| existing != &from);
        }
        tracing::info!(target: "cmcd::fs", "已改名 {from} -> {to}");
        Ok(())
    }

    fn read_directory(
        &self,
        context: &Arc<FileContext>,
        pattern: Option<&U16CStr>,
        marker: winfsp::filesystem::DirMarker,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        self.block(self.read_directory_impl(context, pattern, marker, buffer))
    }
}

/// 三个最重的回调走 WinFsp 异步接口。
///
/// 同步回调里 `runtime.block_on(网络)` 会把 WinFsp 的 dispatcher 线程按住整个往返时间
/// （实测一次云端往返约 190 ms），dispatcher 线程数就是并发上限。改成异步以后回调
/// 立刻返回 `STATUS_PENDING`，等待交给 tokio，dispatcher 线程可以去处理别的请求。
/// 其余回调（open/create/rename/cleanup…）WinFsp 没有异步接口，仍是同步阻塞。
impl AsyncFileSystemContext for CmcdFs {
    fn spawn_task(&self, future: impl Future<Output = ()> + Send + 'static) {
        self.runtime.spawn(future);
    }

    fn read_async(
        &self,
        context: &Arc<FileContext>,
        buffer: &mut [u8],
        offset: u64,
    ) -> impl Future<Output = winfsp::Result<u32>> + Send {
        self.read_impl(context, buffer, offset)
    }

    fn write_async(
        &self,
        context: &Arc<FileContext>,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> impl Future<Output = winfsp::Result<u32>> + Send {
        self.write_impl(
            context,
            buffer,
            offset,
            write_to_eof,
            constrained_io,
            file_info,
        )
    }

    fn read_directory_async(
        &self,
        context: &Arc<FileContext>,
        pattern: Option<&U16CStr>,
        marker: winfsp::filesystem::DirMarker<'_>,
        buffer: &mut [u8],
    ) -> impl Future<Output = winfsp::Result<u32>> + Send {
        self.read_directory_impl(context, pattern, marker, buffer)
    }
}

/// 从顺序读窗口里拷出这一段；不在窗口内返回 `None`（调用方去云端取）。
fn window_take(context: &FileContext, buffer: &mut [u8], offset: u64) -> Option<usize> {
    let guard = context.read_window.lock().ok()?;
    let window = guard.as_ref()?;
    let from = offset.checked_sub(window.start)?;
    if from + buffer.len() as u64 > window.data.len() as u64 {
        return None;
    }
    let from = from as usize;
    let take = buffer.len();
    buffer.copy_from_slice(&window.data[from..from + take]);
    Some(take)
}

/// `/a/b.txt` → (`/a`, `b.txt`)。
fn split_parent(path: &str) -> Option<(&str, &str)> {
    let (parent, name) = path.rsplit_once('/')?;
    if name.is_empty() {
        return None;
    }
    Some((if parent.is_empty() { "/" } else { parent }, name))
}

/// 本地条目的统一构造（云端还没有它时用）。
fn local_entry_of(path: &str, name: &str, size: u64) -> VfsEntry {
    VfsEntry {
        path: path.to_string(),
        name: name.to_string(),
        file_id: "local".to_string(),
        is_dir: false,
        size,
        mtime: String::new(),
        etag: "\"local\"".to_string(),
    }
}

/// 云盘路径一律用 `/` 开头；WinFsp 给的是 `\foo\bar` 形式（根是 `\`）。
fn normalize(raw: &str) -> String {
    let trimmed = raw.trim_start_matches('\\').replace('\\', "/");
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        format!("/{trimmed}")
    }
}

/// 已挂载的文件系统：析构即卸载。
pub struct Mounter {
    host: Option<FileSystemHost<CmcdFs>>,
    drive: String,
    failures: WriteFailures,
    uploader: Uploader,
    prefetcher: Prefetcher,
}

impl Mounter {
    pub fn drive(&self) -> &str {
        &self.drive
    }

    /// 本次挂载期间写入/上传失败的记录（管理台显示用）。
    pub fn failures(&self) -> WriteFailures {
        self.failures.clone()
    }

    /// 后台上传队列的状态（积压 / 进行中 / 完成 / 失败）。
    pub fn upload_stats(&self) -> UploadStats {
        self.uploader.stats()
    }

    /// 后台上传队列句柄（退出前排空用）。
    pub fn uploader(&self) -> Uploader {
        self.uploader.clone()
    }

    /// 下载预取命中/取回统计。
    pub fn prefetch_stats(&self) -> PrefetchStats {
        self.prefetcher.stats()
    }
}

impl std::fmt::Debug for Mounter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mounter")
            .field("drive", &self.drive)
            .field("mounted", &self.host.is_some())
            .finish()
    }
}

impl Drop for Mounter {
    fn drop(&mut self) {
        if let Some(mut host) = self.host.take() {
            host.stop();
        }
    }
}

/// 把云盘挂成一个盘符。
///
/// # Errors
/// WinFsp 初始化失败、盘符非法、或文件系统启动失败时返回可读错误。
pub fn mount(
    provider: Arc<dyn StorageProvider>,
    runtime: tokio::runtime::Handle,
    drive: &str,
    staging_dir: PathBuf,
    hidden: Vec<String>,
    upload_concurrency: usize,
    download_concurrency: usize,
) -> Result<Mounter, String> {
    // `winfsp_init()` 默认只按裸文件名找 `winfsp-x64.dll`（读注册表是 `system` 特性的行为，
    // 那个特性还要求开发机装 Developer 文件）。这里把 WinFsp 的 bin 目录加进 DLL 搜索路径，
    // 裸名加载就能命中——既不用改特性，也不用把 DLL 拷到 exe 旁边。
    use_dll_dir_from_registry();
    winfsp_init().map_err(|err| format!("初始化 WinFsp 失败：{err:?}"))?;

    let mut volume = VolumeParams::new();
    volume
        .sector_size(4096)
        .sectors_per_allocation_unit(1)
        .volume_serial_number(VOLUME_SERIAL)
        .file_info_timeout(FILE_INFO_TIMEOUT_MS)
        .case_sensitive_search(false)
        .case_preserved_names(true)
        .unicode_on_disk(true)
        .persistent_acls(false)
        .post_cleanup_when_modified_only(true)
        .filesystem_name(VOLUME_LABEL);

    let failures = WriteFailures::default();
    let mirror: Mirror = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let uploader = Uploader::start(
        Arc::clone(&provider),
        &runtime,
        upload_concurrency_override().unwrap_or(upload_concurrency),
        failures.clone(),
        Arc::clone(&mirror),
    );
    let prefetcher = Prefetcher::start(
        Arc::clone(&provider),
        &runtime,
        download_concurrency.clamp(0, cmcd_core::config::MAX_CONCURRENCY),
    );
    // 上次进程崩溃/退出超时留下的暂存：按 `.meta` 里的云端路径重新排队上传。
    // 这些文件是"用户已经写完、但还没进云端"的内容，当垃圾删掉就是丢数据。
    let orphans = staging::recover(&staging_dir);
    if !orphans.is_empty() {
        tracing::info!(
            target: "cmcd::fs",
            "发现上次未传完的暂存 {} 个，重新排队上传",
            orphans.len()
        );
        for (cloud_path, part) in orphans {
            match staging::adopt(cloud_path.clone(), part) {
                Ok(staged) => {
                    let staged = Arc::new(Mutex::new(staged));
                    if let Ok(mut mirror) = mirror.lock() {
                        mirror.insert(cloud_path.clone(), Arc::clone(&staged));
                    }
                    uploader.enqueue(cloud_path, staged);
                }
                Err(err) => {
                    tracing::warn!(
                        target: "cmcd::fs",
                        "接管残留暂存 {cloud_path} 失败，跳过：{err}"
                    );
                }
            }
        }
    }
    let context = CmcdFs::new(
        provider,
        runtime,
        staging_dir,
        hidden,
        failures.clone(),
        uploader.clone(),
        prefetcher.clone(),
    );
    let mut host: FileSystemHost<CmcdFs> = FileSystemHost::new_async(volume, context)
        .map_err(|err| format!("创建文件系统失败：{err}"))?;
    let point: std::ffi::OsString = std::ffi::OsString::from(format!("{drive}:"));
    host.mount(&point)
        .map_err(|err| format!("挂载 {drive}: 失败：{err}"))?;
    host.start()
        .map_err(|err| format!("启动文件系统失败：{err}"))?;

    Ok(Mounter {
        host: Some(host),
        drive: drive.to_string(),
        failures,
        uploader,
        prefetcher,
    })
}

/// 环境变量覆盖并发度（测试用），没设就用配置里的值。
fn upload_concurrency_override() -> Option<usize> {
    std::env::var("CMCD_UPLOAD_CONCURRENCY")
        .ok()
        .and_then(|text| text.trim().parse::<usize>().ok())
        .map(|value| value.clamp(1, cmcd_core::config::MAX_CONCURRENCY))
}

/// 供日志用：字符串 → 宽字符。
pub fn wide(text: &str) -> Vec<u16> {
    std::ffi::OsStr::new(text).encode_wide().collect()
}

/// 把 `HKLM\SOFTWARE\WOW6432Node\WinFsp\InstallDir\bin` 加进 DLL 搜索路径。
fn use_dll_dir_from_registry() {
    use windows_sys::Win32::System::LibraryLoader::SetDllDirectoryW;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };

    let key_path: Vec<u16> = std::ffi::OsStr::new("SOFTWARE\\WOW6432Node\\WinFsp")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: 注册表路径与缓冲区都是本函数内的合法数据。
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, key_path.as_ptr(), 0, KEY_READ, &mut key) } != 0 {
        return;
    }
    let value: Vec<u16> = std::ffi::OsStr::new("InstallDir")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut buf = [0u16; 512];
    let mut len = size_of_val(&buf) as u32;
    let mut kind = 0u32;
    let ok = unsafe {
        RegQueryValueExW(
            key,
            value.as_ptr(),
            std::ptr::null(),
            &mut kind,
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    } == 0;
    unsafe { RegCloseKey(key) };
    if !ok {
        return;
    }
    let install = String::from_utf16_lossy(&buf[..(len as usize / 2).saturating_sub(1)]);
    let bin = std::path::Path::new(install.trim()).join("bin");
    let bin_w: Vec<u16> = bin
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: 传的是以 NUL 结尾的宽字符串。
    unsafe { SetDllDirectoryW(bin_w.as_ptr()) };
    tracing::debug!(target: "cmcd::fs", "WinFsp DLL 搜索目录：{}", bin.display());
}
