//! 跨文件下载预取。
//!
//! 单文件分段并发在这条链路上没有收益（实测分段 28.4 MB/s vs 单流 29.1 MB/s），
//! 但"逐个文件串行读"每次都要一次云端往返（约 190 ms/文件）。所以下载的并发做在
//! **跨文件**上：读到某个文件时，把同目录后面若干个文件提前取进内存。
//!
//! 预取是"押注"：押对了省一次往返，押错了白烧流量和内存。所以这里有三条自约束：
//! - 队列有深度上限，队列一深就不再规划新任务（预取永远抢不到超过 N 个在途请求）；
//! - 前探个数按命中率伸缩：命中多就多看几个，一直空转就退回最小；
//! - 缓存按字节 LRU 淘汰，淘汰时统计"取了却没人读"的浪费量，便于判断预取是否值得。
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use cmcd_core::provider::StorageProvider;
use tokio::sync::mpsc;

/// 单个文件超过这个大小就不预取（大文件靠 `Range` 现读更省内存）。
pub const MAX_PREFETCH_FILE: u64 = 4 * 1024 * 1024;
/// 预取缓存的总内存上限。
const CACHE_BYTES: usize = 64 * 1024 * 1024;
/// 一次往后看多少个同目录文件（起点与上下限）。
const LOOKAHEAD_MIN: usize = 2;
const LOOKAHEAD_START: usize = 8;
const LOOKAHEAD_MAX: usize = 16;
/// 队列深度达到"并发 × 这个倍数"就不再规划新任务，把连接让给前台读。
const QUEUE_FACTOR: usize = 2;
/// 命中率低于这个值就缩小前探，高于这个值才允许扩大。
const HIT_RATE_LOW: f64 = 0.2;
const HIT_RATE_HIGH: f64 = 0.5;

#[derive(Debug, Clone, Copy, Default)]
pub struct PrefetchStats {
    /// 命中缓存的次数。
    pub hits: u64,
    /// 从云端取回的文件数。
    pub fetched: u64,
    /// 取了却没人读就被淘汰掉的文件数（预取浪费）。
    pub wasted: u64,
}

#[derive(Debug, Default)]
struct Counters {
    hits: AtomicU64,
    fetched: AtomicU64,
    wasted: AtomicU64,
}

#[derive(Default)]
struct Cache {
    map: HashMap<String, Slot>,
    order: VecDeque<String>,
    bytes: usize,
}

struct Slot {
    data: Arc<Vec<u8>>,
    /// 被读过没有：淘汰时用来统计浪费。
    hit: bool,
}

/// 预取器句柄。
#[derive(Clone, Debug)]
pub struct Prefetcher {
    tx: mpsc::UnboundedSender<String>,
    cache: Arc<Mutex<Cache>>,
    counters: Arc<Counters>,
    /// 已经排队、还没取回来的路径。取回（成功或失败）就移出，失败的下次还能再排。
    queued: Arc<Mutex<HashSet<String>>>,
    /// 队列深度上限。
    queue_limit: usize,
    /// 当前前探个数（按命中率伸缩）。
    lookahead: Arc<AtomicUsize>,
    enabled: bool,
}

impl Prefetcher {
    /// 启动预取工作池；`concurrency == 0` 表示关闭。
    pub fn start(
        provider: Arc<dyn StorageProvider>,
        runtime: &tokio::runtime::Handle,
        concurrency: usize,
    ) -> Self {
        let enabled = concurrency > 0;
        let workers = concurrency.clamp(0, cmcd_core::config::MAX_CONCURRENCY);
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let cache = Arc::new(Mutex::new(Cache::default()));
        let counters = Arc::new(Counters::default());
        let queued = Arc::new(Mutex::new(HashSet::new()));
        let shared = Arc::new(tokio::sync::Mutex::new(rx));
        for _ in 0..workers {
            let rx = Arc::clone(&shared);
            let provider = Arc::clone(&provider);
            let cache = Arc::clone(&cache);
            let counters = Arc::clone(&counters);
            let queued = Arc::clone(&queued);
            runtime.spawn(async move {
                loop {
                    let path = {
                        let mut guard = rx.lock().await;
                        match guard.recv().await {
                            Some(path) => path,
                            None => return,
                        }
                    };
                    match provider.open(&path, None).await {
                        Ok(response) => match response.bytes().await {
                            Ok(bytes) => {
                                let evicted = cache
                                    .lock()
                                    .map(|mut guard| guard.insert(path.clone(), bytes.to_vec()))
                                    .unwrap_or_default();
                                counters.wasted.fetch_add(evicted, Ordering::Relaxed);
                                counters.fetched.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(err) => {
                                tracing::debug!(target: "cmcd::fs", "预取 {path} 读正文失败：{err}");
                            }
                        },
                        Err(err) => {
                            tracing::debug!(target: "cmcd::fs", "预取 {path} 打开失败：{err}");
                        }
                    }
                    // 无论成败都出队：失败的下次 kick 还会再排，成功的有缓存挡着。
                    if let Ok(mut set) = queued.lock() {
                        set.remove(&path);
                    }
                }
            });
        }
        if enabled {
            tracing::info!(target: "cmcd::fs", "下载预取已启动，并发={workers}");
        }
        Self {
            tx,
            cache,
            counters,
            queued,
            queue_limit: workers.max(1) * QUEUE_FACTOR,
            lookahead: Arc::new(AtomicUsize::new(LOOKAHEAD_START)),
            enabled,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn stats(&self) -> PrefetchStats {
        PrefetchStats {
            hits: self.counters.hits.load(Ordering::Relaxed),
            fetched: self.counters.fetched.load(Ordering::Relaxed),
            wasted: self.counters.wasted.load(Ordering::Relaxed),
        }
    }

    /// 命中缓存：返回内容与字节数。
    pub fn get(&self, path: &str) -> Option<Arc<Vec<u8>>> {
        let hit = self.cache.lock().ok().and_then(|mut cache| {
            let slot = cache.map.get_mut(path)?;
            slot.hit = true;
            Some(Arc::clone(&slot.data))
        });
        if hit.is_some() {
            self.counters.hits.fetch_add(1, Ordering::Relaxed);
        }
        hit
    }

    /// 把刚读到的完整文件放进缓存：同一文件被反复打开（资源管理器读属性、杀毒扫描）
    /// 时不必再走网络。只接受整份内容，部分 Range 不能进这个按整文件索引的表。
    pub fn put(&self, path: &str, bytes: Vec<u8>) {
        let wasted = self
            .cache
            .lock()
            .map(|mut cache| cache.insert(path.to_string(), bytes))
            .unwrap_or(0);
        self.counters.wasted.fetch_add(wasted, Ordering::Relaxed);
    }

    /// 内容变了就作废这一条：留着会让"改完再读"读到旧内容。
    pub fn forget(&self, path: &str) {
        if let Ok(mut cache) = self.cache.lock() {
            if let Some(slot) = cache.map.remove(path) {
                cache.bytes = cache.bytes.saturating_sub(slot.data.len());
            }
            cache.order.retain(|item| item != path);
        }
    }

    /// 读到一个小文件后，把同目录后面几个文件排进预取队列。
    pub fn kick(
        &self,
        provider: Arc<dyn StorageProvider>,
        runtime: &tokio::runtime::Handle,
        path: String,
    ) {
        if !self.enabled {
            return;
        }
        // 队列已经积压：这一轮不规划，把连接让给前台读。
        let depth = self.queued.lock().map(|set| set.len()).unwrap_or(0);
        if depth >= self.queue_limit {
            return;
        }
        let tx = self.tx.clone();
        let queued = Arc::clone(&self.queued);
        let cache = Arc::clone(&self.cache);
        let counters = Arc::clone(&self.counters);
        let lookahead = Arc::clone(&self.lookahead);
        let limit = self.queue_limit;
        runtime.spawn(async move {
            let Ok(items) = provider.list(&parent_of(&path)).await else {
                return;
            };
            let Some(position) = items.iter().position(|item| item.path == path) else {
                return;
            };
            let plan = lookahead.load(Ordering::Relaxed);
            let mut planned = 0usize;
            for item in items.iter().skip(position + 1) {
                if planned >= plan {
                    break;
                }
                if item.is_dir || item.size > MAX_PREFETCH_FILE {
                    continue;
                }
                // 已经在缓存里、或者已经排着队：都不必再排一次。
                let cached = cache
                    .lock()
                    .map(|guard| guard.map.contains_key(&item.path))
                    .unwrap_or(false);
                if cached {
                    continue;
                }
                let is_new = match queued.lock() {
                    Ok(mut set) => set.insert(item.path.clone()),
                    Err(_) => false,
                };
                if !is_new {
                    continue;
                }
                if queued.lock().map(|set| set.len()).unwrap_or(0) > limit {
                    if let Ok(mut set) = queued.lock() {
                        set.remove(&item.path);
                    }
                    break;
                }
                planned += 1;
                if tx.send(item.path.clone()).is_err() {
                    return;
                }
            }
            // 命中率决定下一次看多远：一直空转就退到最小，押得准才敢多看。
            let hits = counters.hits.load(Ordering::Relaxed) as f64;
            let fetched = counters.fetched.load(Ordering::Relaxed) as f64;
            if fetched >= 32.0 {
                let rate = hits / fetched;
                let next = if rate < HIT_RATE_LOW {
                    (plan / 2).max(LOOKAHEAD_MIN)
                } else if rate > HIT_RATE_HIGH {
                    (plan * 2).min(LOOKAHEAD_MAX)
                } else {
                    plan
                };
                lookahead.store(next, Ordering::Relaxed);
            }
        });
    }
}

fn parent_of(path: &str) -> String {
    match path.rfind('/') {
        Some(0) => "/".to_string(),
        Some(index) => path[..index].to_string(),
        None => "/".to_string(),
    }
}

impl Cache {
    /// 放进缓存，返回这次被淘汰的条目数（其中没被读过的计入预取浪费）。
    fn insert(&mut self, path: String, bytes: Vec<u8>) -> u64 {
        if self.map.contains_key(&path) {
            return 0;
        }
        let size = bytes.len();
        if size > CACHE_BYTES {
            return 0;
        }
        let mut wasted = 0u64;
        while self.bytes + size > CACHE_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(dropped) = self.map.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(dropped.data.len());
                if !dropped.hit {
                    wasted += 1;
                }
            }
        }
        self.bytes += size;
        self.order.push_back(path.clone());
        self.map.insert(
            path,
            Slot {
                data: Arc::new(bytes),
                hit: false,
            },
        );
        wasted
    }
}

impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cache")
            .field("entries", &self.map.len())
            .field("bytes", &self.bytes)
            .finish()
    }
}
