//! 上传指纹索引：内容没变就不必再走四步上传。
//!
//! 四步上传（create → getUploadUrl → PUT → complete）是协议强制的，新文件至少要 4 次往返。
//! 但"同一个文件再次同步"完全不必重传：只要本地内容哈希没变、云端还是我们上次上传的那个
//! 对象（fileId 相同），就可以直接跳过——0 次云端调用。
//!
//! 索引存在 `%APPDATA%\cmcd-extension\upload-index.json`，只记 (sha256, size, fileId)，
//! 不含任何内容或凭据。
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::{AppError, Result};

/// 一条指纹记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadRecord {
    pub sha256: String,
    pub size: u64,
    /// 上次上传成功后云端返回的 fileId；再同步时用它确认"云端还是那一份"。
    pub file_id: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Stored {
    #[serde(default)]
    entries: HashMap<String, UploadRecord>,
}

/// 指纹索引（进程内共享）。
#[derive(Debug)]
pub struct UploadIndex {
    path: PathBuf,
    entries: Mutex<HashMap<String, UploadRecord>>,
    dirty: AtomicBool,
}

impl UploadIndex {
    /// 从磁盘加载（文件不存在或不合法就当空索引）。
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let entries = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Stored>(&bytes).ok())
            .map(|stored| stored.entries)
            .unwrap_or_default();
        Self {
            path,
            entries: Mutex::new(entries),
            dirty: AtomicBool::new(false),
        }
    }

    /// 查这个路径上次上传的指纹。
    pub fn lookup(&self, cloud_path: &str) -> Option<UploadRecord> {
        self.entries
            .lock()
            .ok()
            .and_then(|entries| entries.get(cloud_path).cloned())
    }

    /// 记录一次成功上传。
    pub fn record(&self, cloud_path: &str, record: UploadRecord) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.insert(cloud_path.to_string(), record);
        }
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// 文件被删除：忘掉它，避免下次"看起来没变"而跳过。
    pub fn forget(&self, cloud_path: &str) {
        if let Ok(mut entries) = self.entries.lock() {
            if entries.remove(cloud_path).is_some() {
                self.dirty.store(true, Ordering::Relaxed);
            }
        }
    }

    /// 改名/移动：跟着搬。
    pub fn rename(&self, from: &str, to: &str) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Some(record) = entries.remove(from) {
                entries.insert(to.to_string(), record);
                self.dirty.store(true, Ordering::Relaxed);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .map(|entries| entries.len())
            .unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 有改动就落盘（先写临时文件再改名，避免半截 JSON）。
    pub fn flush(&self) -> Result<()> {
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return Ok(());
        }
        let snapshot = Stored {
            entries: self
                .entries
                .lock()
                .map_err(|_| AppError::Config("上传指纹索引锁损坏".to_string()))?
                .clone(),
        };
        let bytes = serde_json::to_vec(&snapshot)?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temp = self.path.with_extension("json.tmp");
        std::fs::write(&temp, &bytes)?;
        std::fs::rename(&temp, &self.path)?;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_lookup_forget_rename() {
        let dir = std::env::temp_dir().join(format!("yb-index-test-{}", std::process::id()));
        let index = UploadIndex::load(dir.join("index.json"));
        index.record(
            "/a.bin",
            UploadRecord {
                sha256: "abc".to_string(),
                size: 3,
                file_id: "f1".to_string(),
            },
        );
        assert_eq!(
            index.lookup("/a.bin").map(|r| r.file_id),
            Some("f1".to_string())
        );
        index.rename("/a.bin", "/b.bin");
        assert!(index.lookup("/a.bin").is_none());
        assert_eq!(index.lookup("/b.bin").map(|r| r.size), Some(3));
        index.forget("/b.bin");
        assert!(index.lookup("/b.bin").is_none());
        assert_eq!(index.len(), 0);
    }
}
