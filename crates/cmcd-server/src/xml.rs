//! WebDAV 的属性与多状态响应（RFC 4918）。

use cmcd_core::vfs::VfsEntry;

use crate::locks::LockTable;
use crate::time;

pub fn esc(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// href 逐段百分号编码，保留分隔符。
pub fn encode_href(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            segment
                .bytes()
                .map(|b| match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                        (b as char).to_string()
                    }
                    _ => format!("%{b:02X}"),
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("/")
}

const CONTENT_TYPES: &[(&str, &str)] = &[
    ("epub", "application/epub+zip"),
    ("pdf", "application/pdf"),
    ("mobi", "application/x-mobipocket-ebook"),
    ("azw", "application/vnd.amazon.ebook"),
    ("azw3", "application/vnd.amazon.ebook"),
    ("txt", "text/plain; charset=utf-8"),
    ("md", "text/markdown; charset=utf-8"),
    ("json", "application/json"),
    ("xml", "application/xml"),
    ("html", "text/html; charset=utf-8"),
    ("htm", "text/html; charset=utf-8"),
    ("css", "text/css"),
    ("js", "application/javascript"),
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("svg", "image/svg+xml"),
    ("mp3", "audio/mpeg"),
    ("m4a", "audio/mp4"),
    ("flac", "audio/flac"),
    ("wav", "audio/wav"),
    ("mp4", "video/mp4"),
    ("mkv", "video/x-matroska"),
    ("webm", "video/webm"),
    ("zip", "application/zip"),
    ("rar", "application/vnd.rar"),
    ("7z", "application/x-7z-compressed"),
];

pub fn content_type(name: &str, is_dir: bool) -> String {
    if is_dir {
        return "httpd/unix-directory".to_string();
    }
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    CONTENT_TYPES
        .iter()
        .find(|(known, _)| *known == ext)
        .map(|(_, value)| (*value).to_string())
        .unwrap_or_else(|| "application/octet-stream".to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropRequest {
    AllProp,
    PropName,
    Named(Vec<String>),
}

/// 解析 PROPFIND 请求体（不引入完整 XML 解析器，只取需要的元素名）。
pub fn parse_propfind(body: &str) -> PropRequest {
    let lower = body.to_ascii_lowercase();
    if lower.trim().is_empty() || lower.contains("allprop") {
        return PropRequest::AllProp;
    }
    if lower.contains("propname") {
        return PropRequest::PropName;
    }

    // 注意要跳过 <D:propfind>，只定位 <D:prop> 段本身。
    let Some(open_start) = ["<d:prop>", "<d:prop ", "<prop>", "<prop "]
        .iter()
        .find_map(|needle| lower.find(needle))
    else {
        return PropRequest::Named(Vec::new());
    };
    let Some(open_len) = lower[open_start..].find('>') else {
        return PropRequest::Named(Vec::new());
    };
    let content_start = open_start + open_len + 1;
    let content_end = ["</d:prop>", "</prop>"]
        .iter()
        .find_map(|needle| lower[content_start..].find(needle))
        .map(|idx| content_start + idx)
        .unwrap_or(body.len());

    let mut names = Vec::new();
    for token in body[content_start..content_end].split('<').skip(1) {
        // 取出元素名的完整限定名（可能在 ':' 前带命名空间前缀），再去掉前缀。
        let qualified: String = token
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '/' && *c != '>')
            .collect();
        let name = qualified
            .rsplit(':')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !name.is_empty() {
            names.push(name);
        }
    }
    PropRequest::Named(names)
}

const ALL_PROPS: [&str; 11] = [
    "displayname",
    "resourcetype",
    "getlastmodified",
    "creationdate",
    "getetag",
    "getcontentlength",
    "getcontenttype",
    "supportedlock",
    "lockdiscovery",
    "quota-available-bytes",
    "quota-used-bytes",
];

fn prop_value(
    name: &str,
    entry: &VfsEntry,
    quota: Option<(u64, u64)>,
    locks: &LockTable,
) -> Option<String> {
    let mtime = if entry.mtime.is_empty() {
        time::now_iso_utc()
    } else {
        entry.mtime.clone()
    };

    match name {
        "displayname" => Some(if entry.path == "/" {
            "<D:displayname>/</D:displayname>".to_string()
        } else {
            format!("<D:displayname>{}</D:displayname>", esc(&entry.name))
        }),
        "resourcetype" => Some(if entry.is_dir {
            "<D:resourcetype><D:collection/></D:resourcetype>".to_string()
        } else {
            "<D:resourcetype/>".to_string()
        }),
        "getlastmodified" => Some(format!(
            "<D:getlastmodified>{}</D:getlastmodified>",
            time::rfc1123(&mtime)
        )),
        "creationdate" => Some(format!(
            "<D:creationdate>{}</D:creationdate>",
            time::iso_utc(&mtime)
        )),
        "getetag" => Some(format!("<D:getetag>{}</D:getetag>", esc(&entry.etag))),
        "getcontentlength" if !entry.is_dir => {
            Some(format!("<D:getcontentlength>{}</D:getcontentlength>", entry.size))
        }
        "getcontenttype" if !entry.is_dir => Some(format!(
            "<D:getcontenttype>{}</D:getcontenttype>",
            content_type(&entry.name, false)
        )),
        "supportedlock" => Some(
            "<D:supportedlock>\
             <D:lockentry><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockentry>\
             <D:lockentry><D:lockscope><D:shared/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockentry>\
             </D:supportedlock>"
                .to_string(),
        ),
        "lockdiscovery" => Some(locks.discovery_xml(&entry.path)),
        "quota-available-bytes" if entry.path == "/" => quota
            .map(|(_, free)| format!("<D:quota-available-bytes>{free}</D:quota-available-bytes>")),
        "quota-used-bytes" if entry.path == "/" => quota.map(|(total, free)| {
            format!(
                "<D:quota-used-bytes>{}</D:quota-used-bytes>",
                total.saturating_sub(free)
            )
        }),
        _ => None,
    }
}

pub fn build_response(
    entry: &VfsEntry,
    request: &PropRequest,
    quota: Option<(u64, u64)>,
    locks: &LockTable,
) -> String {
    let href = encode_href(&entry.path);
    let (ok, missing): (Vec<String>, Vec<String>) = match request {
        PropRequest::PropName => (
            ALL_PROPS.iter().map(|n| format!("<D:{n}/>")).collect(),
            Vec::new(),
        ),
        PropRequest::AllProp => {
            let mut ok = Vec::new();
            for name in ALL_PROPS {
                if let Some(value) = prop_value(name, entry, quota, locks) {
                    ok.push(value);
                }
            }
            (ok, Vec::new())
        }
        PropRequest::Named(names) => {
            let mut ok = Vec::new();
            let mut missing = Vec::new();
            for name in names {
                match prop_value(name, entry, quota, locks) {
                    Some(value) => ok.push(value),
                    None => missing.push(format!("<D:{name}/>")),
                }
            }
            (ok, missing)
        }
    };

    let mut body = format!("<D:response><D:href>{}</D:href>", esc(&href));
    if !ok.is_empty() {
        body.push_str(&format!(
            "<D:propstat><D:prop>{}</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>",
            ok.join("")
        ));
    }
    if !missing.is_empty() {
        body.push_str(&format!(
            "<D:propstat><D:prop>{}</D:prop><D:status>HTTP/1.1 404 Not Found</D:status></D:propstat>",
            missing.join("")
        ));
    }
    body.push_str("</D:response>");
    body
}

pub fn multistatus(responses: &[String]) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:multistatus xmlns:D=\"DAV:\">{}</D:multistatus>",
        responses.join("")
    )
}

pub fn error_xml(condition: &str) -> String {
    let inner = if condition.is_empty() {
        String::new()
    } else {
        format!("<D:{condition}/>")
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:error xmlns:D=\"DAV:\">{inner}</D:error>"
    )
}
