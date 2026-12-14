//! 盘符挂载槽位：Windows 上只走 WinFsp 用户态文件系统。
//!
//! 句柄（`Mounter`）存在槽位里，**丢弃即卸载**——所以「断开网盘」就是把它 take 出来丢掉，
//! 进程退出时也会随 `WebdavState` 一起释放，不需要额外的清理钩子。
use std::sync::{Arc, Mutex};

use cmcd_core::provider::StorageProvider;

/// 当前挂载的卷。
struct Mounted {
    drive: String,
    /// 只有在 `handle` 活着时卷才是挂载状态。
    #[cfg(windows)]
    handle: cmcd_fs::Mounter,
    /// 写入/上传失败的记录（WinFsp 的 cleanup 不返回错误，只能靠它暴露）。
    #[cfg(windows)]
    failures: cmcd_fs::WriteFailures,
}

impl std::fmt::Debug for Mounted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mounted")
            .field("drive", &self.drive)
            .finish()
    }
}

#[derive(Debug, Default)]
pub struct MountSlot {
    inner: Mutex<Option<Mounted>>,
    /// 最近一次挂载失败的原因（给管理台显示）。
    last_error: Mutex<Option<String>>,
}

impl MountSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前挂载的盘符。
    pub fn drive(&self) -> Option<String> {
        self.inner
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|mounted| mounted.drive.clone()))
    }

    pub fn is_mounted(&self) -> bool {
        self.drive().is_some()
    }

    /// 最近一次挂载失败的原因。
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|slot| slot.clone())
    }

    /// 当前挂载期间写入/上传失败的记录（最近的排在后面）。
    pub fn failed_writes(&self) -> Vec<String> {
        #[cfg(windows)]
        {
            if let Ok(guard) = self.inner.lock()
                && let Some(mounted) = guard.as_ref()
            {
                return mounted.failures.snapshot();
            }
        }
        Vec::new()
    }

    /// 下载预取的命中数与取回数。
    pub fn prefetch_stats(&self) -> (u64, u64) {
        #[cfg(windows)]
        {
            if let Ok(guard) = self.inner.lock()
                && let Some(mounted) = guard.as_ref()
            {
                let stats = mounted.handle.prefetch_stats();
                return (stats.hits, stats.fetched);
            }
        }
        (0, 0)
    }

    /// 后台上传队列状态：积压、进行中、已完成、失败。
    pub fn upload_stats(&self) -> (u64, u64, u64, u64) {
        #[cfg(windows)]
        {
            if let Ok(guard) = self.inner.lock()
                && let Some(mounted) = guard.as_ref()
            {
                let stats = mounted.handle.upload_stats();
                return (stats.pending, stats.active, stats.done, stats.failed);
            }
        }
        (0, 0, 0, 0)
    }

    /// 挂载（幂等）：已经挂着就直接返回盘符。
    ///
    /// # Errors
    /// 没有空闲盘符、WinFsp 未安装、或文件系统启动失败时返回可读的错误。
    pub fn mount(
        &self,
        provider: Arc<dyn StorageProvider>,
        runtime: tokio::runtime::Handle,
        preferred: &str,
        hidden: Vec<String>,
        upload_concurrency: usize,
        download_concurrency: usize,
    ) -> Result<String, String> {
        if let Some(drive) = self.drive() {
            return Ok(drive);
        }

        #[cfg(windows)]
        {
            let drive = crate::mount::pick_drive(preferred)
                .ok_or_else(|| "没有空闲盘符可挂载".to_string())?;
            let staging = std::env::var_os("LOCALAPPDATA")
                .map(|dir| {
                    std::path::PathBuf::from(dir)
                        .join("cmcd-extension")
                        .join("staging")
                })
                .unwrap_or_else(|| std::env::temp_dir().join("cmcd-extension-staging"));
            let handle = match cmcd_fs::mount(
                provider,
                runtime,
                &drive,
                staging,
                hidden,
                upload_concurrency,
                download_concurrency,
            ) {
                Ok(handle) => handle,
                Err(err) => {
                    if let Ok(mut slot) = self.last_error.lock() {
                        *slot = Some(err.clone());
                    }
                    return Err(err);
                }
            };
            let failures = handle.failures();
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| "挂载状态锁损坏".to_string())?;
            *guard = Some(Mounted {
                drive: drive.clone(),
                handle,
                failures,
            });
            tracing::info!(target: "cmcd::mount", "已挂载 {drive}:（WinFsp，卷标={}）", crate::mount::MOUNT_LABEL);
            Ok(drive)
        }

        #[cfg(not(windows))]
        {
            let _ = (provider, runtime, preferred);
            Err("只有 Windows 支持盘符挂载".to_string())
        }
    }

    /// 卸载我们挂的那个卷，返回被卸载的盘符（本来就未挂载时返回 `None`）。
    ///
    /// # Errors
    /// 挂载状态锁被污染时返回错误。
    pub fn unmount(&self) -> Result<Option<String>, String> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "挂载状态锁损坏".to_string())?;
        Ok(guard.take().map(|mounted| mounted.drive))
    }

    /// 退出前把后台上传队列排空：`cleanup` 是异步上传的，直接退出会让
    /// "用户以为已经写进网盘"的文件停在本地暂存里。返回是否排空成功。
    pub async fn drain(&self, timeout: std::time::Duration) -> bool {
        #[cfg(windows)]
        {
            let uploader = self
                .inner
                .lock()
                .ok()
                .and_then(|guard| guard.as_ref().map(|mounted| mounted.handle.uploader()));
            let Some(uploader) = uploader else {
                return true;
            };
            let drained = uploader.drain(timeout).await;
            if !drained {
                let kept = uploader.preserve_pending();
                tracing::warn!(
                    target: "cmcd::mount",
                    "退出前未能排空上传队列，{kept} 个文件留在暂存里，下次启动继续上传"
                );
            }
            drained
        }
        #[cfg(not(windows))]
        {
            let _ = timeout;
            true
        }
    }
}

/// 交给上层（托盘）的挂载控制句柄，避免托盘自己去碰挂载细节。
#[derive(Clone)]
pub struct MountControl {
    pub(crate) mount: Arc<dyn Fn() -> Result<String, String> + Send + Sync>,
    pub(crate) unmount: Arc<dyn Fn() -> Result<Option<String>, String> + Send + Sync>,
    pub(crate) drain: Arc<dyn Fn() -> futures_util::future::BoxFuture<'static, bool> + Send + Sync>,
    pub(crate) stats: Arc<dyn Fn() -> (u64, u64, u64, u64) + Send + Sync>,
}

impl std::fmt::Debug for MountControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountControl").finish_non_exhaustive()
    }
}

impl MountControl {
    /// 挂载并返回盘符。
    ///
    /// # Errors
    /// 与 [`MountSlot::mount`] 相同的失败原因。
    pub fn mount(&self) -> Result<String, String> {
        (self.mount)()
    }

    /// 断开并返回被断开的盘符。
    ///
    /// # Errors
    /// 与 [`MountSlot::unmount`] 相同的失败原因。
    pub fn unmount(&self) -> Result<Option<String>, String> {
        (self.unmount)()
    }

    /// 退出前排空后台上传队列。
    pub async fn drain(&self) -> bool {
        (self.drain)().await
    }

    /// 后台上传队列状态：(积压, 进行中, 已完成, 失败)。
    pub fn upload_stats(&self) -> (u64, u64, u64, u64) {
        (self.stats)()
    }
}

/// 进程内唯一的挂载控制句柄（一个进程只跑一个网关）。
static CONTROL: std::sync::OnceLock<MountControl> = std::sync::OnceLock::new();

pub fn install_control(control: MountControl) {
    let _ = CONTROL.set(control);
}

/// 供托盘等上层使用；网关还没起来时为 `None`。
pub fn control() -> Option<&'static MountControl> {
    CONTROL.get()
}
