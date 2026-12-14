use thiserror::Error;

/// 统一错误模型。`code` 对齐云盘错误码表，直接进消息给人看。
#[derive(Debug, Error)]
pub enum AppError {
    #[error("[{code}] {message}")]
    Api { code: String, message: String },

    #[error("网络请求失败：{0}")]
    Network(String),

    #[error("登录态已失效，请重新扫码登录（CLI：cmcd-extension login；管理台：打开首页扫码）")]
    NoSession,

    #[error("没有为该接口配置域名：{0}")]
    NoRoute(String),

    #[error("登录态缺少模块路由（{0}），请重新登录")]
    MissingRoute(String),

    #[error("配置错误：{0}")]
    Config(String),

    #[error("I/O 错误：{0}")]
    Io(#[from] std::io::Error),

    #[error("JSON 解析失败：{0}")]
    Json(#[from] serde_json::Error),
}

impl AppError {
    pub fn api(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Api {
            code: code.into(),
            message: message.into(),
        }
    }

    /// 云端/业务错误码（只有 `Api` 变体带码）。盘符层靠它翻成正确的 Win32 错误。
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Api { code, .. } => Some(code.as_str()),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, AppError>;
