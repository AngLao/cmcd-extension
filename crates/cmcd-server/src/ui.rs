//! 内嵌前端资源。无构建步骤：直接 serve 三个静态文件与一个图标。

pub const INDEX_HTML: &str = include_str!("../ui/index.html");
pub const APP_JS: &str = include_str!("../ui/app.js");
pub const STYLE_CSS: &str = include_str!("../ui/style.css");

/// 浏览器标签页图标：与 exe 图标同一份文件，不额外增加构建步骤。
pub const FAVICON: &[u8] = include_bytes!("../../../assets/cmcd-extension.ico");

/// 按路径返回静态资源（只认固定文件，不做目录遍历）。
pub fn resource(path: &str) -> Option<(&'static str, &'static str)> {
    match path {
        "/" | "/index.html" => Some((INDEX_HTML, "text/html; charset=utf-8")),
        "/app.js" => Some((APP_JS, "application/javascript; charset=utf-8")),
        "/style.css" => Some((STYLE_CSS, "text/css; charset=utf-8")),
        _ => None,
    }
}

/// 图标资源：`/favicon.ico` 与显式引用的同名文件都用它。
pub fn icon(path: &str) -> Option<(&'static [u8], &'static str)> {
    match path {
        "/favicon.ico" | "/favicon.png" => Some((FAVICON, "image/x-icon")),
        _ => None,
    }
}
