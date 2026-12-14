//! 写入暂存：WinFsp 的写是"随机写 + Flush"，而云盘只有整文件上传。
//!
//! 策略（写模型 A：**Flush 即上传**）：
//! - `create`/`overwrite` 建一个本地暂存文件；
//! - `write` 直接写暂存文件（随机偏移 / 追加都支持）；
//! - `flush` 把暂存文件整体上传到云盘，成功后暂存文件保留（继续接后续写）；
//! - `cleanup` 里有删除标记就删云端文件，否则再上传一次，然后清掉暂存。
//!
//! 崩溃兜底：暂存文件都在 `%LOCALAPPDATA%\cmcd-extension\staging`，每个 `.part` 旁边有一个
//! `.meta` 记着它的云端路径。进程崩溃/退出超时留下的孤儿不会被当垃圾删掉，
//! 下次挂载时按 `.meta` 重新排进上传队列——否则用户写完就关机的文件会凭空消失。
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// 一个文件的暂存区。
#[derive(Debug)]
pub struct Staging {
    path: PathBuf,
    file: File,
    pub dirty: bool,
    /// 云端路径（写在 `.meta` 里，崩溃恢复时靠它认领孤儿）。
    cloud_path: String,
    /// 为真时 `Drop` 不删文件，留给下次启动恢复。
    keep: bool,
}

impl Staging {
    /// 为 `cloud_path` 建一个新的空暂存文件。
    pub fn create(dir: &Path, cloud_path: &str) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        // 名字里带上原始文件名：杀毒软件/资源管理器里看到这个孤儿文件时，
        // 一眼能认出它是哪个文件的中转副本，而不是一个无名的随机文件。
        let name = format!(
            "{}-{}-{}.part",
            stamp(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            hint(cloud_path)
        );
        let path = dir.join(name);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)?;
        write_meta(&path, cloud_path)?;
        tracing::debug!(target: "cmcd::fs", "暂存建立 {} -> {}", cloud_path, path.display());
        Ok(Self {
            path,
            file,
            dirty: true,
            cloud_path: cloud_path.to_string(),
            keep: false,
        })
    }

    /// 接管一个已存在的暂存文件（启动时恢复孤儿用）。
    fn adopt(path: PathBuf, cloud_path: String) -> std::io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(&path)?;
        Ok(Self {
            path,
            file,
            dirty: true,
            cloud_path,
            keep: false,
        })
    }

    pub fn cloud_path(&self) -> &str {
        &self.cloud_path
    }

    /// 让 `Drop` 保留文件：退出时没排空完，留给下次启动恢复。
    pub fn keep(&mut self) {
        self.keep = true;
    }

    /// 写入（`offset` 为 None 时追加到末尾）。
    pub fn write_at(&mut self, buffer: &[u8], offset: Option<u64>) -> std::io::Result<usize> {
        match offset {
            Some(offset) => {
                self.file.seek(SeekFrom::Start(offset))?;
            }
            None => {
                self.file.seek(SeekFrom::End(0))?;
            }
        }
        self.file.write_all(buffer)?;
        self.dirty = true;
        // 每次写完都确认暂存还在：被隔离时就地失败，让复制方立刻看到错误，
        // 而不是写进空气里、最后静默地"成功"。
        if self.deleted() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "暂存文件已被删除（多为杀毒软件隔离），本次写入未进云盘",
            ));
        }
        Ok(buffer.len())
    }

    /// 从暂存文件读（未 Flush 的写入也能立刻读到）。
    pub fn read_at(&mut self, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
        self.file.seek(SeekFrom::Start(offset))?;
        let mut filled = 0;
        while filled < buffer.len() {
            let read = self.file.read(&mut buffer[filled..])?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        Ok(filled)
    }

    /// 截断/扩展到指定大小（`SetFileSize` 用）。
    pub fn set_len(&mut self, size: u64) -> std::io::Result<()> {
        self.file.set_len(size)?;
        self.dirty = true;
        Ok(())
    }

    pub fn len(&mut self) -> std::io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    /// 暂存文件是否已被外部删除（杀毒软件隔离，或有人删了正在写的临时文件）。
    ///
    /// 句柄仍然有效，写入会安静地写进"已经删除的文件"里。不主动查这个标志，
    /// 复制就会一路写到底、直到收尾上传才发现失败——而收尾阶段的错误无法回传，
    /// 调用者以为自己成功了，云端却什么都没有。
    pub fn deleted(&self) -> bool {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandleEx,
            };

            let mut info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
            // SAFETY: 句柄来自本结构体持有的 File；info 是等大的栈上结构体。
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    self.file.as_raw_handle(),
                    FileStandardInfo,
                    std::ptr::from_mut(&mut info).cast(),
                    size_of::<FILE_STANDARD_INFO>() as u32,
                )
            };
            ok != 0 && (info.DeletePending || info.NumberOfLinks == 0)
        }
        #[cfg(not(windows))]
        {
            !self.path.exists()
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(meta_of(&self.path));
    }
}

/// `.part` → 同名 `.meta`。
fn meta_of(part: &Path) -> PathBuf {
    part.with_extension("part.meta")
}

fn write_meta(part: &Path, cloud_path: &str) -> std::io::Result<()> {
    // 直接存原始路径：Windows 文件名里不可能有换行，不需要再套一层 JSON。
    std::fs::write(meta_of(part), cloud_path)
}

/// 启动时认领上次留下的孤儿暂存，返回 `(云端路径, 暂存文件)`。
///
/// 只认"`.part` 与 `.meta` 成对存在"的；配对不上的（写到一半就被杀、或被手工删了一个）
/// 直接清掉——它们已经没法知道该传到哪儿去，留着只会永远占磁盘。
pub fn recover(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut parts: Vec<PathBuf> = Vec::new();
    let mut metas: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("part") => parts.push(path),
            Some("meta") => metas.push(path),
            _ => {}
        }
    }

    let mut out = Vec::new();
    for part in &parts {
        let meta = meta_of(part);
        let cloud_path = std::fs::read_to_string(&meta)
            .ok()
            .map(|text| text.trim_end_matches(['\r', '\n']).to_string())
            .filter(|text| text.starts_with('/'));
        match cloud_path {
            Some(cloud_path) => out.push((cloud_path, part.clone())),
            None => {
                let _ = std::fs::remove_file(part);
            }
        }
    }
    // 没有对应 `.part` 的 `.meta` 是垃圾。
    for meta in metas {
        let part = meta.with_extension("");
        if !part.is_file() {
            let _ = std::fs::remove_file(&meta);
        }
    }
    out
}

/// 接管孤儿暂存文件，交给调用方重新排队上传。
pub fn adopt(cloud_path: String, part: PathBuf) -> std::io::Result<Staging> {
    Staging::adopt(part, cloud_path)
}

fn stamp() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_nanos())
        .unwrap_or_default()
}

/// 云盘路径 → 能放进文件名的简短提示（保留中文，去掉非法字符）。
fn hint(cloud_path: &str) -> String {
    let base = cloud_path.rsplit('/').next().unwrap_or("write");
    let cleaned: String = base
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                ch
            }
        })
        .take(32)
        .collect();
    let trimmed = cleaned.trim_matches(|ch: char| ch == '.' || ch == ' ');
    if trimmed.is_empty() {
        "write".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::hint;

    #[test]
    fn hint_keeps_readable_name() {
        assert_eq!(
            hint("/HEU_KMS_Activator_v64.0.0.rar"),
            "HEU_KMS_Activator_v64.0.0.rar"
        );
        assert_eq!(hint("/软件/cmcd-extension.exe"), "cmcd-extension.exe");
        assert_eq!(hint("/a:b*c?.txt"), "a_b_c_.txt");
        assert_eq!(hint("/"), "write");
        assert_eq!(hint("/.hidden"), "hidden");
    }
}
