//! 请求体落盘：四步上传需要先知道大小与 sha256，所以先 spool 到本地临时文件。

use std::path::Path;

use http_body_util::BodyExt;
use hyper::Request;
use hyper::body::Incoming;
use tokio::io::AsyncWriteExt;

#[derive(Debug)]
pub enum SpoolError {
    Io(std::io::Error),
    Body(String),
    TooLarge,
}

impl std::fmt::Display for SpoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "写入临时文件失败：{err}"),
            Self::Body(msg) => write!(f, "读取请求体失败：{msg}"),
            Self::TooLarge => write!(f, "请求体超过上限"),
        }
    }
}

pub async fn spool(req: Request<Incoming>, path: &Path, max_bytes: u64) -> Result<(), SpoolError> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(SpoolError::Io)?;
    }
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(SpoolError::Io)?;
    let mut body = req.into_body();
    let mut written: u64 = 0;

    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| SpoolError::Body(e.to_string()))?;
        if let Some(data) = frame.data_ref() {
            written += data.len() as u64;
            if written > max_bytes {
                return Err(SpoolError::TooLarge);
            }
            file.write_all(data).await.map_err(SpoolError::Io)?;
        }
    }
    file.flush().await.map_err(SpoolError::Io)?;
    Ok(())
}

/// 临时文件名用纳秒时间戳，同一进程内不会重名，也就不必额外引 uuid。
pub fn spool_name(prefix: &str) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{prefix}-{nanos:x}.bin")
}
