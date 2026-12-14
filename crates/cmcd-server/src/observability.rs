//! 运行日志：一处装配、一个写入器。
//!
//! - 级别：`CMCD_LOG` 环境变量 > `config.json` 的 `log.level` > 默认（`--verbose` 时 debug，否则 info）
//! - 落盘：`logs/cmcd-extension-YYYYMMDD.log`，跨日与单日超过 64 MB 时自动切分
//! - 保留：7 天，启动时清理过期文件
//! - 交互式控制台运行时同时回显 stdout；无控制台时不写 stdout（避免每个事件一次无效系统调用）
//!
//! 写入侧只做「拿一次锁 + 追加」，不在每条日志上 flush，避免拖慢 IO 热路径。

use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::time::FormatTime;

use crate::time;

/// 单日日志超过这个体积就切到 `.1`，避免一天写崩磁盘。
pub const MAX_DAILY_BYTES: u64 = 64 * 1024 * 1024;
/// 保留天数。
pub const RETENTION_DAYS: u64 = 7;
const PREFIX: &str = "cmcd-extension-";

/// 装配参数。
#[derive(Debug)]
pub struct LogSetup<'a> {
    pub data_dir: &'a Path,
    pub verbose: bool,
    /// 配置里的 `log.level`；空串表示没配。
    pub configured_level: &'a str,
}

/// 本地时间 `2026-12-13 01:34:05.123`：排查「某时刻发生了什么」时不能省。
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalTimer;

impl FormatTime for LocalTimer {
    fn format_time(
        &self,
        writer: &mut tracing_subscriber::fmt::format::Writer<'_>,
    ) -> std::fmt::Result {
        write!(writer, "{}", time::now_local())
    }
}

/// 初始化全局日志；返回当天日志文件路径。
///
/// 重复初始化会 panic（tracing 的全局订阅者只能设一次），所以调用方要么只调一次，
/// 要么像命令行子命令那样忽略返回值。
pub fn init(setup: &LogSetup<'_>) -> io::Result<PathBuf> {
    let dir = setup.data_dir.join("logs");
    std::fs::create_dir_all(&dir)?;
    purge_old(&dir);
    let log = DailyLog::new(dir);
    let path = log.current_path();
    let level = effective_filter(setup);
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new(level))
        .with_writer(log)
        .with_timer(LocalTimer)
        .with_target(true)
        .init();
    Ok(path)
}

/// `CMCD_LOG`（可写 `debug` 或 `cmcd_poll=debug,cmcd=info`）优先，其次配置，最后命令行开关。
fn effective_filter(setup: &LogSetup<'_>) -> String {
    let from_env = std::env::var("CMCD_LOG").unwrap_or_default();
    let raw = if !from_env.trim().is_empty() {
        from_env
    } else if !setup.configured_level.trim().is_empty() {
        setup.configured_level.to_string()
    } else if setup.verbose {
        "cmcd=debug".to_string()
    } else {
        "cmcd=info".to_string()
    };
    // 只写了级别（`debug`）时补上 crate 前缀：cmcd-* 的 target 都以 `cmcd` 开头。
    if raw.contains('=') {
        raw
    } else {
        format!("cmcd={}", raw.trim())
    }
}

/// 当天日志文件路径。管理台会显示它，便于排查"日志去哪了"。
pub fn current_log_path(data_dir: &Path) -> PathBuf {
    data_dir.join("logs").join(format!(
        "{PREFIX}{}.log",
        time::now_local().date_compact().replace('-', "")
    ))
}

/// 按日切分的日志写入器。
struct DailyLog {
    dir: PathBuf,
    echo_stdout: bool,
    state: Mutex<State>,
}

struct State {
    date: String,
    file: Option<File>,
    written: u64,
}

impl DailyLog {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            echo_stdout: io::stdout().is_terminal(),
            state: Mutex::new(State {
                date: String::new(),
                file: None,
                written: 0,
            }),
        }
    }

    fn current_path(&self) -> PathBuf {
        self.dir.join(format!(
            "{PREFIX}{}.log",
            time::now_local().date_compact().replace('-', "")
        ))
    }

    fn append(&self, buf: &[u8]) {
        if self.echo_stdout {
            let _ = io::stdout().write_all(buf);
        }
        let date = time::now_local().date_compact().replace('-', "");
        let mut state = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let roll = state.date != date || state.written >= MAX_DAILY_BYTES;
        if roll && let Err(err) = state.roll(&self.dir, &date) {
            // 日志打不开时不能再往日志里写原因，交给调用方在界面/诊断里显示。
            crate::runtime::note_log_error(&format!("打开日志文件失败：{err}"));
            return;
        }
        let Some(file) = state.file.as_mut() else {
            return;
        };
        if let Err(err) = file.write_all(buf) {
            crate::runtime::note_log_error(&format!("写入日志失败：{err}"));
            return;
        }
        state.written += buf.len() as u64;
    }
}

impl State {
    fn roll(&mut self, dir: &Path, date: &str) -> io::Result<()> {
        self.file = None;
        let path = dir.join(format!("{PREFIX}{date}.log"));
        // 当天文件已超过上限：把旧的挪到 `.1` 再从头写，保证单文件不会无限长。
        if std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0) >= MAX_DAILY_BYTES {
            let _ = std::fs::rename(&path, path.with_extension("log.1"));
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        self.written = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        self.file = Some(file);
        self.date = date.to_string();
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for DailyLog {
    type Writer = LogWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        LogWriter { log: self }
    }
}

struct LogWriter<'a> {
    log: &'a DailyLog,
}

impl Write for LogWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.log.append(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut state = match self.log.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(file) = state.file.as_mut() {
            file.flush()?;
        }
        Ok(())
    }
}

/// 日志目录里的一份可读日志文件。
#[derive(Debug, Clone)]
pub struct LogFile {
    pub name: String,
    pub size: u64,
    /// 最后修改时间（Unix 秒）；拿不到就为空。
    pub modified: Option<u64>,
}

/// 日志尾部读取结果。
#[derive(Debug)]
pub struct LogTail {
    pub path: PathBuf,
    pub file: String,
    pub lines: Vec<String>,
    /// 为了控制内存只读了文件末尾，前面还有没带出来的内容。
    pub truncated: bool,
}

/// 只接受本程序在日志目录里生成的文件名（单层、无路径分隔符）。
pub fn valid_log_name(name: &str) -> bool {
    name.starts_with(PREFIX)
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && (name.ends_with(".log") || name.ends_with(".log.1"))
}

/// 列出保留期内的日志文件，最新修改的排在前面。
pub fn list_files(data_dir: &Path) -> Vec<LogFile> {
    let dir = data_dir.join("logs");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut files: Vec<LogFile> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            if !valid_log_name(&name) {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let modified = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|elapsed| elapsed.as_secs());
            Some(LogFile {
                name,
                size: meta.len(),
                modified,
            })
        })
        .collect();
    files.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| b.name.cmp(&a.name))
    });
    files
}

/// 读日志尾部：默认今天（或最近一份）日志，也可以指定保留期内的某个文件。
///
/// 只按 `max_lines` 估算一个上限窗口再按行切，日志再大也不会把整份文件读进内存。
pub fn tail(data_dir: &Path, requested: Option<&str>, max_lines: usize) -> io::Result<LogTail> {
    let dir = data_dir.join("logs");
    let today = current_log_path(data_dir);
    let path = match requested {
        Some(name) => {
            if !valid_log_name(name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "日志文件名不合法",
                ));
            }
            let candidate = dir.join(name);
            if !candidate.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "找不到指定的日志文件",
                ));
            }
            candidate
        }
        None => {
            if today.is_file() {
                today
            } else {
                newest_log(&dir).unwrap_or(today)
            }
        }
    };
    let mut file = File::open(&path)?;
    let len = file.metadata()?.len();
    let window = (max_lines as u64 * 240).clamp(128 * 1024, 1024 * 1024);
    let start = len.saturating_sub(window);
    use std::io::{Read as _, Seek as _, SeekFrom};
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity(window as usize);
    file.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    // 从文件中间开始读时，第一行多半是半截，丢掉。
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    let mut truncated = start > 0;
    if lines.len() > max_lines {
        lines.drain(..lines.len() - max_lines);
        truncated = true;
    }
    let file = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_string();
    Ok(LogTail {
        path,
        file,
        lines,
        truncated,
    })
}

fn newest_log(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(PREFIX))
        })
        .max_by_key(|path| {
            std::fs::metadata(path)
                .and_then(|meta| meta.modified())
                .ok()
        })
}

/// 启动时清掉超过保留期的日志（含 `.1` 切分文件）。
fn purge_old(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let limit = Duration::from_secs(RETENTION_DAYS * 24 * 3600);
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(PREFIX) {
            continue;
        }
        let old = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age > limit);
        if old {
            let _ = std::fs::remove_file(&path);
        }
    }
}
