use aes::Aes128;
use ecb::cipher::{BlockDecryptMut, KeyInit, block_padding::Pkcs7};
use md5::Md5;
use sha1::Sha1;
use sha2::{Digest, Sha256};

use crate::error::{AppError, Result};

/// 登录响应里 `data` 字段的 AES-128-ECB 密钥（与官方客户端一致）。
pub const LOGIN_AES_KEY: &str = "qPqDw263XgFgL3u8";

/// 解密登录响应：入参是十六进制密文，出参是 UTF-8 明文 JSON。
pub fn aes_ecb_decrypt_hex(cipher_hex: &str, key: &str) -> Result<String> {
    let mut buf = hex::decode(cipher_hex.trim())
        .map_err(|e| AppError::Config(format!("密文不是合法十六进制：{e}")))?;

    let cipher = ecb::Decryptor::<Aes128>::new_from_slice(key.as_bytes())
        .map_err(|_| AppError::Config("AES 密钥长度必须为 16 字节".into()))?;

    let plain = cipher
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|_| AppError::Config("AES 解密失败（填充不合法）".into()))?;

    String::from_utf8(plain.to_vec())
        .map_err(|e| AppError::Config(format!("解密结果不是 UTF-8：{e}")))
}

pub fn md5_upper(text: &str) -> String {
    format!("{:X}", Md5::digest(text.as_bytes()))
}

pub fn sha1_upper(text: &str) -> String {
    format!("{:X}", Sha1::digest(text.as_bytes()))
}

/// 流式计算文件 sha256，避免把大文件读进内存。
/// 对内存里的字节算 sha256（小文件用：一次读盘同时算哈希和上传）。
pub fn sha256_bytes(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// 同步版：一次读盘算完哈希。
///
/// 只该在阻塞线程池里调用——哈希是纯 CPU，放在 async 任务里会占住 tokio worker，
/// 让同一时刻的网络 I/O 没线程推进。
pub fn sha256_file_blocking(path: &std::path::Path) -> std::io::Result<String> {
    use std::io::Read as _;

    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// 算文件哈希：整段计算放到阻塞线程池，不占 tokio worker。
pub async fn sha256_file(path: &std::path::Path) -> Result<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || sha256_file_blocking(&path))
        .await
        .map_err(|err| AppError::Config(format!("哈希线程异常：{err}")))?
        .map_err(AppError::Io)
}
