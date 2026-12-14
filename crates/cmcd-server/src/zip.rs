//! 文件夹流式 ZIP 下载：不落盘、不压入内存，按条目边读上游边发给浏览器。
//!
//! 只使用 STORE（不压缩）和 data descriptor，避免为了算 CRC/大小先把文件读两遍。
//! 受传统 ZIP 字段限制，单个文件或整个压缩包需小于 4 GB。

use std::collections::VecDeque;
use std::io;
use std::sync::Arc;

use bytes::Bytes;
use cmcd_core::provider::StorageProvider;
use futures_util::StreamExt;
use futures_util::stream::unfold;
use http_body_util::StreamBody;
use http_body_util::combinators::UnsyncBoxBody;
use hyper::body::Frame;
use hyper::{Response, StatusCode};
use tokio::sync::mpsc;

const LOCAL_HEADER_SIG: u32 = 0x0403_4b50;
const CENTRAL_HEADER_SIG: u32 = 0x0201_4b50;
const DATA_DESCRIPTOR_SIG: u32 = 0x0807_4b50;
const END_OF_CENTRAL_SIG: u32 = 0x0605_4b50;
const FLAG_UTF8: u16 = 0x0800;
const FLAG_DATA_DESCRIPTOR: u16 = 0x0008;

type ZipResponse = Response<UnsyncBoxBody<Bytes, io::Error>>;

#[derive(Debug, Clone)]
struct ZipEntry {
    name: String,
    path: Option<String>,
    size: u64,
    is_dir: bool,
}

#[derive(Debug, Clone)]
struct CentralEntry {
    name: String,
    flags: u16,
    crc: u32,
    size: u32,
    offset: u32,
}

/// 把一个云端目录打包成 ZIP 响应。
///
/// 目录树在返回响应前收集完，后续文件内容在后台任务中流式转发。
///
/// # Errors
/// 目录不存在、列出目录失败，或文件数/体积/文件名超出传统 ZIP 限制时返回可读错误。
pub async fn folder_archive(
    provider: Arc<dyn StorageProvider>,
    target: &str,
    root_name: &str,
) -> Result<ZipResponse, String> {
    let root = sanitize_component(if root_name.trim().is_empty() {
        "cmcd-cloud"
    } else {
        root_name
    });
    let mut entries = vec![ZipEntry {
        name: format!("{root}/"),
        path: None,
        size: 0,
        is_dir: true,
    }];
    let mut queue = VecDeque::new();
    queue.push_back((target.to_string(), root.clone()));

    let mut total_estimate = 0u64;
    while let Some((dir_path, prefix)) = queue.pop_front() {
        let mut children = provider
            .list(&dir_path)
            .await
            .map_err(|err| format!("列出目录失败：{dir_path}：{err}"))?;
        children.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        for child in children {
            let name = sanitize_component(&child.name);
            let relative = format!("{prefix}/{name}");
            if child.is_dir {
                entries.push(ZipEntry {
                    name: format!("{relative}/"),
                    path: None,
                    size: 0,
                    is_dir: true,
                });
                queue.push_back((child.path, relative));
            } else {
                let size = child.size;
                total_estimate = total_estimate.saturating_add(size);
                entries.push(ZipEntry {
                    name: relative,
                    path: Some(child.path),
                    size,
                    is_dir: false,
                });
            }
        }
    }

    if entries.len() > u16::MAX as usize {
        return Err(format!(
            "文件夹内条目超过 {} 个，暂不支持打包下载",
            u16::MAX
        ));
    }
    if let Some(entry) = entries
        .iter()
        .find(|entry| entry.name.len() > u16::MAX as usize)
    {
        return Err(format!("文件名过长，无法打包：{}", entry.name));
    }
    if let Some(entry) = entries.iter().find(|entry| entry.size > u32::MAX as u64) {
        return Err(format!("文件超过 4 GB，无法打包下载：{}", entry.name));
    }
    let estimate = entries.iter().try_fold(0u64, |acc, entry| {
        acc.checked_add(entry.size)
            .and_then(|value| value.checked_add(entry.name.len() as u64 + 128))
    });
    if estimate.is_none_or(|value| value > u32::MAX as u64) {
        return Err("文件夹过大，超过 ZIP 4 GB 限制".to_string());
    }

    let (tx, rx) = mpsc::channel::<Result<Bytes, io::Error>>(8);
    tokio::spawn(async move {
        if let Err(err) = stream_archive(provider, entries, tx.clone()).await {
            let _ = tx.send(Err(err)).await;
        }
    });

    let body = UnsyncBoxBody::new(StreamBody::new(
        unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        })
        .map(|item| item.map(Frame::data)),
    ));
    let archive_name = format!("{root}.zip");
    let disposition = format!(
        "attachment; filename=\"download.zip\"; filename*=UTF-8''{}",
        rfc5987_encode(&archive_name)
    );
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/zip")
        .header("Content-Disposition", disposition)
        .header("Cache-Control", "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .body(body)
        .map_err(|err| err.to_string())
}

async fn stream_archive(
    provider: Arc<dyn StorageProvider>,
    entries: Vec<ZipEntry>,
    tx: mpsc::Sender<Result<Bytes, io::Error>>,
) -> io::Result<()> {
    let (time, date) = dos_datetime();
    let mut offset = 0u32;
    let mut central: Vec<CentralEntry> = Vec::with_capacity(entries.len());

    for entry in entries {
        let flags = if entry.is_dir {
            FLAG_UTF8
        } else {
            FLAG_UTF8 | FLAG_DATA_DESCRIPTOR
        };
        let local_offset = offset;
        let header = local_header(&entry.name, flags, time, date);
        advance(&mut offset, header.len())?;
        send_chunk(&tx, Bytes::from(header)).await?;

        if entry.is_dir {
            central.push(CentralEntry {
                name: entry.name,
                flags,
                crc: 0,
                size: 0,
                offset: local_offset,
            });
            continue;
        }

        let Some(path) = entry.path else {
            return Err(io::Error::other("文件条目缺少路径"));
        };
        let response = provider
            .open(&path, None)
            .await
            .map_err(|err| io::Error::other(format!("打开文件失败：{path}：{err}")))?;
        let mut stream = response.bytes_stream();
        let mut crc_state = 0xFFFF_FFFFu32;
        let mut written = 0u64;
        while let Some(chunk) = stream.next().await {
            let chunk =
                chunk.map_err(|err| io::Error::other(format!("读取文件失败：{path}：{err}")))?;
            if chunk.is_empty() {
                continue;
            }
            crc_state = crc32_update(crc_state, &chunk);
            written = written
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| io::Error::other("文件大小溢出"))?;
            if written > u32::MAX as u64 {
                return Err(io::Error::other(format!("文件超过 4 GB：{path}")));
            }
            advance(&mut offset, chunk.len())?;
            send_chunk(&tx, chunk).await?;
        }
        let crc = !crc_state;
        let size = written as u32;
        let descriptor = data_descriptor(crc, size);
        advance(&mut offset, descriptor.len())?;
        send_chunk(&tx, Bytes::from(descriptor)).await?;
        central.push(CentralEntry {
            name: entry.name,
            flags,
            crc,
            size,
            offset: local_offset,
        });
    }

    let cd_offset = offset;
    let mut cd = Vec::new();
    for entry in &central {
        cd.extend_from_slice(&central_header(entry, time, date));
    }
    let cd_len =
        u32::try_from(cd.len()).map_err(|_| io::Error::other("中央目录超过 4 GB，无法完成 ZIP"))?;
    let count =
        u16::try_from(central.len()).map_err(|_| io::Error::other("条目数量超过 ZIP 限制"))?;
    let eocd = end_of_central(count, cd_len, cd_offset);
    send_chunk(&tx, Bytes::from(cd)).await?;
    send_chunk(&tx, Bytes::from(eocd)).await?;
    Ok(())
}

async fn send_chunk(tx: &mpsc::Sender<Result<Bytes, io::Error>>, bytes: Bytes) -> io::Result<()> {
    tx.send(Ok(bytes))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "客户端已断开"))
}

fn advance(offset: &mut u32, len: usize) -> io::Result<()> {
    let next = (*offset as u64)
        .checked_add(len as u64)
        .ok_or_else(|| io::Error::other("ZIP 偏移溢出"))?;
    if next > u32::MAX as u64 {
        return Err(io::Error::other("压缩包超过 4 GB 限制"));
    }
    *offset = next as u32;
    Ok(())
}

fn local_header(name: &str, flags: u16, time: u16, date: u16) -> Vec<u8> {
    let name = name.as_bytes();
    let mut out = Vec::with_capacity(30 + name.len());
    out.extend_from_slice(&LOCAL_HEADER_SIG.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&time.to_le_bytes());
    out.extend_from_slice(&date.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(name);
    out
}

fn central_header(entry: &CentralEntry, time: u16, date: u16) -> Vec<u8> {
    let name = entry.name.as_bytes();
    let mut out = Vec::with_capacity(46 + name.len());
    out.extend_from_slice(&CENTRAL_HEADER_SIG.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&entry.flags.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&time.to_le_bytes());
    out.extend_from_slice(&date.to_le_bytes());
    out.extend_from_slice(&entry.crc.to_le_bytes());
    out.extend_from_slice(&entry.size.to_le_bytes());
    out.extend_from_slice(&entry.size.to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    let external = if entry.name.ends_with('/') {
        0x10u32
    } else {
        0u32
    };
    out.extend_from_slice(&external.to_le_bytes());
    out.extend_from_slice(&entry.offset.to_le_bytes());
    out.extend_from_slice(name);
    out
}

fn data_descriptor(crc: u32, size: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.extend_from_slice(&DATA_DESCRIPTOR_SIG.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out
}

fn end_of_central(count: u16, cd_size: u32, cd_offset: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(22);
    out.extend_from_slice(&END_OF_CENTRAL_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn sanitize_component(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|ch| match ch {
            '/' | '\\' => '_',
            ch if ch.is_control() => '_',
            ch => ch,
        })
        .collect();
    if out.is_empty() || out == "." || out == ".." {
        out = format!(
            "_{}",
            out.chars()
                .map(|ch| match ch {
                    '.' => '_',
                    ch => ch,
                })
                .collect::<String>()
        );
    }
    out
}

fn rfc5987_encode(input: &str) -> String {
    use std::fmt::Write as _;
    const ATTR_CHAR: &[u8] = b"!#$&+-.^_`|~";
    let mut out = String::new();
    for &byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || ATTR_CHAR.contains(&byte) {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn dos_datetime() -> (u16, u16) {
    let now = crate::time::now_local();
    let year = (now.year.clamp(1980, 2107) - 1980) as u16;
    let date = (year << 9) | ((now.month as u16 & 0x0f) << 5) | (now.day as u16 & 0x1f);
    let time = ((now.hour as u16 & 0x1f) << 11)
        | ((now.minute as u16 & 0x3f) << 5)
        | ((now.second as u16 / 2) & 0x1f);
    (time, date)
}

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut index = 0usize;
    while index < 256 {
        let mut crc = index as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                0xEDB8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[index] = crc;
        index += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = crc_table();

fn crc32_update(crc: u32, data: &[u8]) -> u32 {
    let mut state = crc;
    for &byte in data {
        state = CRC_TABLE[((state ^ byte as u32) & 0xff) as usize] ^ (state >> 8);
    }
    state
}
