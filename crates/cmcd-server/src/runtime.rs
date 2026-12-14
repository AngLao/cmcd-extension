//! 运行期诊断与临时目录清理。
//!
//! 日志本身的装配在 [`crate::observability`]；这里只放「日志写不进去时还能被界面看到」的旁路状态，
//! 以及常驻服务启动时的过期文件清理。
use std::path::Path;
use std::sync::{Mutex, OnceLock};

/// 无法用日志说明自己的失败时（例如日志本身写不进去），把原因挂在内存里，
/// 由管理台的 `/api/status` 读出去——否则用户只看到"什么都没发生"。
#[derive(Debug, Default, Clone)]
pub struct Diagnostics {
    pub log_error: Option<String>,
    pub tray_ok: Option<bool>,
    pub tray_error: Option<String>,
}

static DIAGNOSIS: OnceLock<Mutex<Diagnostics>> = OnceLock::new();

fn diagnosis() -> &'static Mutex<Diagnostics> {
    DIAGNOSIS.get_or_init(|| Mutex::new(Diagnostics::default()))
}

pub fn note_log_error(message: &str) {
    if let Ok(mut guard) = diagnosis().lock()
        && guard.log_error.is_none()
    {
        guard.log_error = Some(message.to_string());
    }
}

pub fn note_tray(result: Result<(), &str>) {
    if let Ok(mut guard) = diagnosis().lock() {
        match result {
            Ok(()) => {
                guard.tray_ok = Some(true);
                guard.tray_error = None;
            }
            Err(err) => {
                guard.tray_ok = Some(false);
                guard.tray_error = Some(err.to_string());
            }
        }
    }
}

pub fn diagnostics() -> Diagnostics {
    diagnosis()
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

fn age_of(path: &Path) -> Option<std::time::Duration> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    modified.elapsed().ok()
}

/// 启动时清理：上传 spool 留存 24 小时，续传日志留存 3 天。
pub fn cleanup_runtime_dirs(data_dir: &Path) -> (usize, usize) {
    let spool_removed = purge(&data_dir.join("spool"), 24 * 3600, |_| true);
    let journals_removed = purge(&data_dir.join("uploads"), 3 * 24 * 3600, |path| {
        path.extension()
            .map(|ext| ext.eq_ignore_ascii_case("json"))
            .unwrap_or(false)
    });
    (spool_removed, journals_removed)
}

fn purge(dir: &Path, max_age_secs: u64, filter: impl Fn(&Path) -> bool) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let limit = std::time::Duration::from_secs(max_age_secs);
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || !filter(&path) {
            continue;
        }
        if age_of(&path).map(|age| age > limit).unwrap_or(false)
            && std::fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }
    removed
}
