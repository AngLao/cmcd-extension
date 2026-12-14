/// 扫码登录与登录态解密。
pub mod auth;

/// 个人云文件接口（`/hcy/file/*`、`/user/disk/*`）。
pub mod file;

/// 下载：取直链并流式落盘。
pub mod download;

/// 四步上传（含 sha256 摘要与秒传）。
pub mod upload;

/// 可续传的上传（分片进度落盘）。
pub mod upload_resume;
