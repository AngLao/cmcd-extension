//! cmcd-extension协议层：中国移动云盘（和彩云 mCloud）客户端与网关核心。
//!
//! 设计约束：
//! - 不依赖任何 GUI/Electron 能力，可在 Windows / Linux / macOS / Docker 直接运行；
//! - 全部能力必须在真机上用真实账号验证，不提供 mock 入口。

/// 云盘业务接口（列目录、容量、上传、下载等）。
pub mod api;
/// 客户端配置（不含任何密钥）。
pub mod config;
/// 与官方客户端一致的加密/摘要算法。
pub mod crypto;
/// 统一错误模型。
pub mod error;
/// 域名路由、请求头契约与 HTTP 往返。
pub mod http;
/// WinFsp 安装包的按需下载与校验。
pub mod installer;
/// 旧版数据目录与密钥库条目的一次性迁移。
pub mod migrate;
/// 存储侧统一契约与云盘实现。
pub mod provider;
/// 系统密钥库（Windows 凭据管理器）。
pub mod secret;
/// 登录态与设备指纹的持久化。
pub mod session;
/// 上传指纹索引（内容没变就跳过重传）。
pub mod upload_index;
/// 路径 ↔ fileId 索引与缓存。
pub mod vfs;

pub use error::AppError;
pub use http::Client;
pub use session::{Session, Store};

/// 客户端版本号，参与设备指纹与 CP_VERSION 头，必须与官方客户端一致。
pub const UPSTREAM_CLIENT_VERSION: &str = "8.10.0.0";
