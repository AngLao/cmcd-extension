use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::UPSTREAM_CLIENT_VERSION;
use crate::crypto::md5_upper;
use crate::error::{AppError, Result};

/// 登录态。字段名与官方客户端 `state.json` 对齐，可直接复用已有登录态。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Session {
    #[serde(default)]
    pub account: String,

    #[serde(rename = "authToken", default)]
    pub auth_token: String,

    /// `routerInfo` 可能是数组、对象或 JSON 字符串，原样保存，取用时再归一化。
    #[serde(default)]
    pub router: serde_json::Value,

    #[serde(rename = "userDomainId", default)]
    pub user_domain_id: Option<String>,

    #[serde(rename = "cutoverStatus", default)]
    pub cutover_status: Option<i64>,
}

impl Session {
    /// 归一化成 `[(modName, httpsUrl)]`，兼容数组/对象/字符串三种形态。
    pub fn router_entries(&self) -> Vec<(String, String)> {
        fn walk(value: &serde_json::Value, out: &mut Vec<(String, String)>) {
            match value {
                serde_json::Value::Array(items) => {
                    for item in items {
                        let mod_name = item
                            .get("modName")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string();
                        let url = item
                            .get("httpsUrl")
                            .or_else(|| item.get("httpUrl"))
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string();
                        if !mod_name.is_empty() && !url.is_empty() {
                            out.push((mod_name, url));
                        }
                    }
                }
                serde_json::Value::Object(map) => {
                    for (mod_name, v) in map {
                        let url = v
                            .get("httpsUrl")
                            .or_else(|| v.get("httpUrl"))
                            .and_then(|x| x.as_str())
                            .or_else(|| v.as_str())
                            .unwrap_or_default();
                        if !url.is_empty() {
                            out.push((mod_name.clone(), url.to_string()));
                        }
                    }
                }
                serde_json::Value::String(s) => {
                    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(s) {
                        walk(&parsed, out);
                    }
                }
                _ => {}
            }
        }

        let mut out = Vec::new();
        walk(&self.router, &mut out);
        out
    }

    pub fn router_base(&self, mod_name: &str) -> Option<String> {
        self.router_entries()
            .into_iter()
            .find(|(name, _)| name == mod_name)
            .map(|(_, url)| url)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StateFile {
    #[serde(default)]
    machine: Option<String>,
    #[serde(default)]
    session: Option<Session>,
}

/// token 存哪里。
/// - `Keyring`：规范登录态文件（`%APPDATA%\cmcd-extension\state.json`），token 进系统凭据管理器；
/// - `File`：用 `--state` 指定的临时/测试文件，token 只留在该文件里，**绝不动密钥库**。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenStorage {
    Keyring,
    File,
}

/// `state.json` 的门面：位置由调用方注入，核心层不假设任何平台路径。
#[derive(Debug)]
pub struct Store {
    path: PathBuf,
    state: StateFile,
    storage: TokenStorage,
}

impl Store {
    /// 规范登录态：token 进系统密钥库。
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        Self::open_with(path, TokenStorage::Keyring)
    }

    /// 临时登录态：token 留在文件里，不碰密钥库（避免覆盖真实凭据）。
    pub fn open_file_backed(path: impl Into<PathBuf>) -> Result<Self> {
        Self::open_with(path, TokenStorage::File)
    }

    pub fn open_with(path: impl Into<PathBuf>, storage: TokenStorage) -> Result<Self> {
        let path = path.into();
        let state = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text)
                .map_err(|e| AppError::Config(format!("{} 不是合法 JSON：{e}", path.display())))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => StateFile::default(),
            Err(e) => return Err(AppError::Io(e)),
        };

        let mut store = Self {
            path,
            state,
            storage,
        };
        if store.state.machine.is_none() {
            // 首次运行生成设备指纹并落盘，后续保持不变（云盘侧以它识别设备）。
            store.state.machine = Some(format!("{}-ENDIN", md5_upper(&random_token())));
            store.save()?;
        }
        if storage == TokenStorage::Keyring {
            store.migrate_token_to_keyring()?;
            store.hydrate_token()?;
        }
        Ok(store)
    }

    /// 把明文 token 从 `state.json` 搬进系统密钥库，并从磁盘抹掉。
    fn migrate_token_to_keyring(&mut self) -> Result<()> {
        let Some(session) = self.state.session.as_mut() else {
            return Ok(());
        };
        if session.auth_token.is_empty() {
            return Ok(());
        }
        crate::secret::save(
            &crate::secret::token_key(&session.account),
            &session.auth_token,
        )?;
        session.auth_token.clear();
        self.save()
    }

    /// 从密钥库取回 token 放进内存（不落盘）。
    fn hydrate_token(&mut self) -> Result<()> {
        let Some(session) = self.state.session.as_mut() else {
            return Ok(());
        };
        if !session.auth_token.is_empty() {
            return Ok(());
        }
        if let Some(token) = crate::secret::load(&crate::secret::token_key(&session.account))? {
            session.auth_token = token;
        }
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn session(&self) -> Option<&Session> {
        self.state
            .session
            .as_ref()
            .filter(|s| !s.auth_token.is_empty())
    }

    pub fn machine(&self) -> String {
        self.state.machine.clone().unwrap_or_default()
    }

    /// 与官方客户端一致的设备指纹串（11 = Windows PC）。
    pub fn device_info(&self) -> String {
        format!(
            "||11|{UPSTREAM_CLIENT_VERSION}|PC|QkYtMjAyMDAzMTAxNjQ3|{}|| Windows 10 (10.0)|1920X1040|Q2hpbmVzZSAoU2ltcGxpZmllZCk=|||",
            self.machine()
        )
    }

    pub fn set_session(&mut self, session: Session) -> Result<()> {
        match self.storage {
            TokenStorage::Keyring => {
                crate::secret::save(
                    &crate::secret::token_key(&session.account),
                    &session.auth_token,
                )?;
                let mut on_disk = session.clone();
                on_disk.auth_token.clear();
                self.state.session = Some(on_disk);
                self.save()?;
                if let Some(current) = self.state.session.as_mut() {
                    current.auth_token = session.auth_token;
                }
            }
            TokenStorage::File => {
                self.state.session = Some(session);
                self.save()?;
            }
        }
        Ok(())
    }

    /// 退出登录：规范存储会连密钥库一起清理。
    pub fn clear_session(&mut self) -> Result<()> {
        if let Some(session) = self.state.session.take() {
            if self.storage == TokenStorage::Keyring {
                crate::secret::delete(&crate::secret::token_key(&session.account))?;
            }
        }
        self.save()
    }

    fn save(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let text = serde_json::to_string_pretty(&self.state)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

fn random_token() -> String {
    use rand::Rng;
    let mut rng = rand::rng();
    let bytes: [u8; 16] = rng.random();
    hex::encode(bytes)
}
