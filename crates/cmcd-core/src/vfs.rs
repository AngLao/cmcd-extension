//! 路径 ↔ fileId 索引。WebDAV 以路径为键，云盘以 fileId 为键，这一层负责翻译与缓存。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::RwLock;

use crate::api::file::{self, ListOptions};
use crate::error::{AppError, Result};
use crate::http::Client;

/// 缓存 TTL：切目录能立刻命中，又不至于看到过期内容太久。
const TTL: Duration = Duration::from_secs(20);
/// 单目录最多翻多少页（每页 100 条），防止超大目录打爆请求量。
/// 单次列出最多翻多少页（100 条/页）。1 万个文件的目录需要 100 页，留足余量。
const MAX_PAGES: usize = 400;

#[derive(Debug, Clone)]
pub struct VfsEntry {
    pub path: String,
    pub name: String,
    pub file_id: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: String,
    pub etag: String,
}

/// 目录缓存：`complete` 为假表示只拉了前几页，`cursor` 供续拉。
#[derive(Debug, Clone)]
struct ListCache {
    items: Vec<VfsEntry>,
    at: Instant,
    complete: bool,
    cursor: String,
}

pub struct Vfs {
    client: Arc<Client>,
    items: RwLock<HashMap<String, (VfsEntry, Instant)>>,
    lists: RwLock<HashMap<String, ListCache>>,
}

impl std::fmt::Debug for Vfs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vfs").finish_non_exhaustive()
    }
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(high * 16 + low);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

impl Vfs {
    pub fn new(client: Arc<Client>) -> Self {
        Self {
            client,
            items: RwLock::new(HashMap::new()),
            lists: RwLock::new(HashMap::new()),
        }
    }

    pub fn client(&self) -> &Arc<Client> {
        &self.client
    }

    /// 规范化路径：解码、统一分隔符、消掉 `.`、拒绝 `..`。
    pub fn normalize(path: &str) -> Result<String> {
        let decoded = percent_decode(path).replace('\\', "/");
        let mut segments = Vec::new();
        for segment in decoded.split('/') {
            if segment.is_empty() || segment == "." {
                continue;
            }
            if segment == ".." {
                return Err(AppError::api("BAD_PATH", "路径不允许包含 .."));
            }
            segments.push(segment);
        }
        Ok(format!("/{}", segments.join("/")))
    }

    pub fn join(dir: &str, name: &str) -> String {
        if dir == "/" {
            format!("/{name}")
        } else {
            format!("{dir}/{name}")
        }
    }

    pub fn parent_of(path: &str) -> Option<String> {
        let path = path.trim_end_matches('/');
        if path.is_empty() || path == "/" {
            return None;
        }
        match path.rfind('/') {
            Some(0) | None => Some("/".to_string()),
            Some(idx) => Some(path[..idx].to_string()),
        }
    }

    pub fn base_name(path: &str) -> String {
        let path = path.trim_end_matches('/');
        if path.is_empty() || path == "/" {
            return String::new();
        }
        path.rsplit('/').next().unwrap_or_default().to_string()
    }

    fn root_entry() -> VfsEntry {
        VfsEntry {
            path: "/".to_string(),
            name: String::new(),
            file_id: "/".to_string(),
            is_dir: true,
            size: 0,
            mtime: String::new(),
            etag: "\"root\"".to_string(),
        }
    }

    fn to_entry(dir: &str, item: &file::FileEntry) -> VfsEntry {
        let path = Self::join(dir, &item.name);
        let mtime = item
            .updated_at
            .clone()
            .or_else(|| item.created_at.clone())
            .unwrap_or_default();
        VfsEntry {
            path,
            name: item.name.clone(),
            file_id: item.file_id.clone(),
            is_dir: item.is_dir(),
            size: item.size.unwrap_or(0),
            etag: format!("\"{}-{}\"", item.file_id, mtime),
            mtime,
        }
    }

    async fn cached_item(&self, path: &str) -> Option<VfsEntry> {
        let guard = self.items.read().await;
        guard
            .get(path)
            .filter(|(_, at)| at.elapsed() < TTL)
            .map(|(entry, _)| entry.clone())
    }

    /// 列举一个已解析目录的直接子项；按目录路径缓存，并回填子项索引。
    /// `want` 是本次至少要凑够的条数（`usize::MAX` 表示尽量取全），返回的布尔表示是否还有更多。
    async fn children_window(&self, dir: &VfsEntry, want: usize) -> Result<(Vec<VfsEntry>, bool)> {
        let cached = {
            let guard = self.lists.read().await;
            guard
                .get(&dir.path)
                .filter(|cache| cache.at.elapsed() < TTL)
                .cloned()
        };

        let mut cache = cached.unwrap_or_else(|| ListCache {
            items: Vec::new(),
            at: Instant::now(),
            complete: false,
            cursor: String::new(),
        });

        let parent_id = if dir.path == "/" {
            None
        } else {
            Some(dir.file_id.clone())
        };

        let mut pages = 0;
        while !cache.complete && cache.items.len() < want && pages < MAX_PAGES {
            let page = file::list(
                &self.client,
                ListOptions {
                    parent_file_id: parent_id.clone(),
                    page_cursor: cache.cursor.clone(),
                    page_size: 100,
                    ..Default::default()
                },
            )
            .await?;

            for item in &page.items {
                cache.items.push(Self::to_entry(&dir.path, item));
            }
            cache.cursor = page.next_cursor;
            if cache.cursor.is_empty() {
                cache.complete = true;
            }
            pages += 1;
        }
        cache.at = Instant::now();

        let has_more = !cache.complete || cache.items.len() > want;

        {
            let mut items = self.items.write().await;
            let now = Instant::now();
            for entry in &cache.items {
                items.insert(entry.path.clone(), (entry.clone(), now));
            }
        }
        let all = cache.items.clone();
        {
            let mut lists = self.lists.write().await;
            lists.insert(dir.path.clone(), cache);
        }
        Ok((all, has_more))
    }

    async fn children_of(&self, dir: &VfsEntry) -> Result<Vec<VfsEntry>> {
        Ok(self.children_window(dir, usize::MAX).await?.0)
    }

    /// 目录缓存里已知的子项：`Some(Some)` 存在、`Some(None)` 确定不存在、`None` 未知。
    ///
    /// 批量写入时靠它判断"要不要先删同名文件"，从而不必为每个文件重列目录
    /// （大目录下这是平方级开销：每列一次都是 N/100 页请求）。
    pub async fn known_child(&self, dir_path: &str, name: &str) -> Option<Option<VfsEntry>> {
        let guard = self.lists.read().await;
        let cache = guard
            .get(dir_path)
            .filter(|cache| cache.at.elapsed() < TTL && cache.complete)?;
        if let Some(hit) = cache.items.iter().find(|entry| entry.name == name) {
            return Some(Some(hit.clone()));
        }
        Some(
            cache
                .items
                .iter()
                .find(|entry| Self::same_name(&entry.name, name))
                .cloned(),
        )
    }

    /// 写入/删除后就地更新缓存，而不是把整个目录作废——否则下一个文件又要重新翻页。
    pub async fn note_child(&self, dir_path: &str, name: &str, entry: Option<VfsEntry>) {
        let now = Instant::now();
        {
            let mut lists = self.lists.write().await;
            if let Some(cache) = lists.get_mut(dir_path) {
                cache.items.retain(|item| item.name != name);
                if let Some(fresh) = entry.clone() {
                    cache.items.push(fresh);
                }
                cache.at = now;
            }
        }
        let mut items = self.items.write().await;
        match entry {
            Some(fresh) => {
                items.insert(fresh.path.clone(), (fresh, now));
            }
            None => {
                items.remove(&Self::join(dir_path, name));
            }
        }
    }

    /// 分页窗口：取 `[offset, offset + limit)` 与"是否还有更多"，供管理台边加载边渲染。
    pub async fn list_dir_window(
        &self,
        path: &str,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<VfsEntry>, bool)> {
        if limit == 0 {
            return Ok((Vec::new(), false));
        }
        let entry = self.resolve(path).await?;
        if !entry.is_dir {
            return Err(AppError::api("NOT_DIR", format!("不是目录：{path}")));
        }
        let want = offset.saturating_add(limit);
        let (items, has_more) = self.children_window(&entry, want).await?;
        let slice = items.iter().skip(offset).take(limit).cloned().collect();
        Ok((slice, has_more))
    }

    /// 解析路径：从根目录逐段下行，避免 async 递归。
    /// 名字匹配：先精确，再按 Windows 习惯做大小写不敏感匹配。
    ///
    /// 云端可能存的是 `windows工具`，而资源管理器传过来是 `WINDOWS工具`；
    /// 只做精确匹配会把这种情况判成"路径不存在"，移动/改名直接失败。
    pub(crate) fn same_name(candidate: &str, wanted: &str) -> bool {
        candidate == wanted || candidate.to_lowercase() == wanted.to_lowercase()
    }
    pub async fn resolve(&self, path: &str) -> Result<VfsEntry> {
        let path = Self::normalize(path)?;
        if path == "/" {
            return Ok(Self::root_entry());
        }
        if let Some(hit) = self.cached_item(&path).await {
            return Ok(hit);
        }

        let mut current = Self::root_entry();
        for segment in path.trim_start_matches('/').split('/') {
            let children = self.children_of(&current).await?;
            let exact = children.iter().find(|entry| entry.name == segment);
            current = match exact {
                Some(entry) => entry.clone(),
                None => children
                    .iter()
                    .find(|entry| Self::same_name(&entry.name, segment))
                    .cloned()
                    .ok_or_else(|| AppError::api("NOT_FOUND", format!("路径不存在：{path}")))?,
            };
        }
        Ok(current)
    }

    /// 解析失败返回 `None`（WebDAV 的 stat 语义）。
    pub async fn try_resolve(&self, path: &str) -> Option<VfsEntry> {
        self.resolve(path).await.ok()
    }

    /// 列举目录（含全部页）。
    pub async fn list_dir(&self, path: &str) -> Result<Vec<VfsEntry>> {
        let entry = self.resolve(path).await?;
        if !entry.is_dir {
            return Err(AppError::api(
                "NOT_A_DIR",
                format!("{} 不是目录", entry.path),
            ));
        }
        self.children_of(&entry).await
    }

    /// 写操作后主动失效，避免客户端看到旧内容。
    pub async fn invalidate(&self, path: &str) {
        let prefix = if path == "/" {
            "/".to_string()
        } else {
            format!("{}/", path.trim_end_matches('/'))
        };
        {
            let mut items = self.items.write().await;
            items.retain(|key, _| key != path && !key.starts_with(&prefix));
        }
        let mut lists = self.lists.write().await;
        lists.retain(|key, _| key != path && !key.starts_with(&prefix));
        if let Some(parent) = Self::parent_of(path) {
            lists.remove(&parent);
        }
    }

    pub async fn invalidate_parent(&self, path: &str) {
        let parent = Self::parent_of(path).unwrap_or_else(|| "/".to_string());
        self.invalidate(&parent).await;
    }
}
