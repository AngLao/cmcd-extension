//! 写后异步上传队列：`flush` 只负责入队，真正的四步上传在后台并发跑。
//!
//! 为什么要它：资源管理器复制文件夹时**一次只处理一个文件**，每个文件 4 次云端往返
//! （实测约 286 ms），于是吞吐被死死钉在 3.5 个文件/秒。把上传挪到后台以后，
//! 复制不再等待云端，上传按并发度并行推进——这是小文件唯一能提速的地方
//! （单文件内的分片并发被云端协议禁止：`InvalidPartOrder`）。
//!
//! 同一个文件在传的过程中又被写了一遍，不排第二个任务：队列只记"这个路径最新的内容是哪份"，
//! 正在跑的 worker 传完手上这版发现内容变了，会接着传最新那版。这样既不会让旧版本覆盖新版本，
//! 也不会出现两个 worker 同时传同一个文件（那会互相删掉对方刚传上去的对象）。
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cmcd_core::provider::StorageProvider;
use tokio::sync::mpsc;

use crate::WriteFailures;
use crate::staging::Staging;

/// 队列快照，给管理台和日志用。
#[derive(Debug, Clone, Copy, Default)]
pub struct UploadStats {
    pub pending: u64,
    pub active: u64,
    pub done: u64,
    pub failed: u64,
}

#[derive(Debug, Default)]
struct Counters {
    pending: AtomicU64,
    active: AtomicU64,
    done: AtomicU64,
    failed: AtomicU64,
}

type Mirror = Arc<Mutex<HashMap<String, Arc<Mutex<Staging>>>>>;

/// 队列状态。`pending` / `queued` / `working` 必须在同一把锁下一起改：
/// worker 的"取不到活就收工"和入队的"要不要排新任务"必须互斥，否则会漏掉一次写入。
#[derive(Debug, Default)]
struct Queue {
    /// 路径 → (版本号, 最新内容)。
    pending: HashMap<String, (u64, Arc<Mutex<Staging>>)>,
    /// 已排进通道、还没被 worker 领走的路径。
    queued: HashSet<String>,
    /// 有 worker 正在（或即将）处理这个路径。
    working: HashSet<String>,
}

/// 队列句柄：克隆它就能入队，内部共享同一个工作池。
#[derive(Clone, Debug)]
pub struct Uploader {
    tx: mpsc::UnboundedSender<String>,
    counters: Arc<Counters>,
    queue: Arc<Mutex<Queue>>,
    mirror: Mirror,
    concurrency: usize,
}

impl Uploader {
    /// 启动工作池。`concurrency` 是同时在传的文件数。
    pub fn start(
        provider: Arc<dyn StorageProvider>,
        runtime: &tokio::runtime::Handle,
        concurrency: usize,
        failures: WriteFailures,
        mirror: Mirror,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let counters = Arc::new(Counters::default());
        let queue: Arc<Mutex<Queue>> = Arc::new(Mutex::new(Queue::default()));
        let workers = concurrency.clamp(1, cmcd_core::config::MAX_CONCURRENCY);
        let shared = Arc::new(tokio::sync::Mutex::new(rx));
        for _ in 0..workers {
            let rx = Arc::clone(&shared);
            let provider = Arc::clone(&provider);
            let counters = Arc::clone(&counters);
            let queue = Arc::clone(&queue);
            let mirror = Arc::clone(&mirror);
            let failures = failures.clone();
            runtime.spawn(async move {
                worker(rx, provider, counters, queue, mirror, failures).await;
            });
        }
        tracing::info!(target: "cmcd::fs", "上传队列已启动，并发={workers}");
        Self {
            tx,
            counters,
            queue,
            mirror,
            concurrency: workers,
        }
    }

    pub fn concurrency(&self) -> usize {
        self.concurrency
    }

    /// 入队一个待上传的暂存文件。
    pub fn enqueue(&self, path: String, staging: Arc<Mutex<Staging>>) {
        let Ok(mut queue) = self.queue.lock() else {
            self.counters.failed.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let version = queue
            .pending
            .get(&path)
            .map(|(version, _)| version + 1)
            .unwrap_or(1);
        queue.pending.insert(path.clone(), (version, staging));

        // 已经有 worker 在处理这个路径：它会自己读到刚更新的内容，不必再排一个任务。
        if queue.queued.contains(&path) || queue.working.contains(&path) {
            return;
        }
        queue.queued.insert(path.clone());
        self.counters.pending.fetch_add(1, Ordering::Relaxed);
        if self.tx.send(path.clone()).is_err() {
            queue.queued.remove(&path);
            queue.pending.remove(&path);
            self.counters.pending.fetch_sub(1, Ordering::Relaxed);
            self.counters.failed.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn stats(&self) -> UploadStats {
        UploadStats {
            pending: self.counters.pending.load(Ordering::Relaxed),
            active: self.counters.active.load(Ordering::Relaxed),
            done: self.counters.done.load(Ordering::Relaxed),
            failed: self.counters.failed.load(Ordering::Relaxed),
        }
    }

    /// 这个路径是不是还有内容没进云端（决定镜像条目能不能丢）。
    pub fn is_in_flight(&self, path: &str) -> bool {
        self.queue
            .lock()
            .map(|queue| queue.queued.contains(path) || queue.working.contains(path))
            .unwrap_or(false)
    }

    /// 等队列排空（退出前调用）。返回是否在超时前排空。
    pub async fn drain(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            let stats = self.stats();
            if stats.pending + stats.active == 0 {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        false
    }

    /// 还没传完的内容（退出时超时未排空：标记为保留，下次启动接着传）。
    pub fn preserve_pending(&self) -> usize {
        let Ok(queue) = self.queue.lock() else {
            return 0;
        };
        let mut kept = 0;
        for (_, staging) in queue.pending.values() {
            if let Ok(mut staged) = staging.lock() {
                staged.keep();
                kept += 1;
            }
        }
        kept
    }

    /// 镜像表（`close` 里判断用）。
    pub fn mirror(&self) -> &Mirror {
        &self.mirror
    }
}

async fn worker(
    rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>>,
    provider: Arc<dyn StorageProvider>,
    counters: Arc<Counters>,
    queue: Arc<Mutex<Queue>>,
    mirror: Mirror,
    failures: WriteFailures,
) {
    loop {
        let path = {
            let mut guard = rx.lock().await;
            match guard.recv().await {
                Some(path) => path,
                None => return,
            }
        };
        if let Ok(mut queue) = queue.lock() {
            queue.queued.remove(&path);
            queue.working.insert(path.clone());
        }
        counters.pending.fetch_sub(1, Ordering::Relaxed);

        // 一轮可能传多次：每传完一版就看看有没有更新的版本顶上来。
        loop {
            let next = queue
                .lock()
                .ok()
                .and_then(|queue| queue.pending.get(&path).cloned());
            let Some((version, staging)) = next else {
                // 没有活了：在锁内收工，避免"刚判断完没活、入队刚好插进来"的漏传。
                if let Ok(mut queue) = queue.lock() {
                    queue.working.remove(&path);
                }
                break;
            };

            counters.active.fetch_add(1, Ordering::Relaxed);
            let result = upload_with_retry(&provider, &path, &staging).await;
            counters.active.fetch_sub(1, Ordering::Relaxed);

            match result {
                Ok(()) => {
                    counters.done.fetch_add(1, Ordering::Relaxed);
                    // 只有确认这版还是最新的才收尾；中途又写了一遍就接着传新版。
                    let superseded = match queue.lock() {
                        Ok(mut queue) => match queue.pending.get(&path) {
                            Some((current, _)) if *current == version => {
                                queue.pending.remove(&path);
                                queue.working.remove(&path);
                                false
                            }
                            Some(_) => true,
                            None => {
                                queue.working.remove(&path);
                                false
                            }
                        },
                        Err(_) => false,
                    };
                    if !superseded {
                        // 上传完成，镜像条目可以退场（读到的是云端新内容）。
                        if let Ok(mut map) = mirror.lock() {
                            map.remove(&path);
                        }
                        break;
                    }
                }
                Err(err) => {
                    counters.failed.fetch_add(1, Ordering::Relaxed);
                    failures.record(format!("{path}：上传失败（已重试 3 次）：{err}"));
                    tracing::warn!(target: "cmcd::fs", "上传 {path} 最终失败：{err}");
                    // 失败的暂存留在磁盘上：进程退出时也不删，下次启动按 `.meta` 重排。
                    if let Ok(mut staged) = staging.lock() {
                        staged.keep();
                    }
                    if let Ok(mut queue) = queue.lock() {
                        queue.pending.remove(&path);
                        queue.working.remove(&path);
                    }
                    break;
                }
            }
        }
    }
}

async fn upload_with_retry(
    provider: &Arc<dyn StorageProvider>,
    path: &str,
    staging: &Arc<Mutex<Staging>>,
) -> Result<(), String> {
    let local: PathBuf = {
        let staged = staging.lock().map_err(|_| "暂存锁损坏".to_string())?;
        if staged.deleted() {
            return Err("暂存文件已被删除（多为杀毒软件隔离）".to_string());
        }
        staged.path().to_path_buf()
    };
    for attempt in 1..=3u32 {
        match provider.replace(path, &local).await {
            Ok(()) => return Ok(()),
            Err(err) => {
                let message = err.to_string();
                if attempt == 3 {
                    return Err(message);
                }
                tracing::warn!(
                    target: "cmcd::fs",
                    "上传 {path} 第 {attempt} 次失败，退避重试：{message}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(300 * u64::from(attempt)))
                    .await;
            }
        }
    }
    Err("上传重试次数用尽".to_string())
}
