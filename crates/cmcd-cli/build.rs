//! 把 assets\cmcd-extension.ico 与版本信息嵌进 exe。
//!
//! 图标是 Windows 资源，只能在链接阶段由 rc.exe 合并进 PE，所以必须有构建脚本。

#[cfg(windows)]
fn main() {
    println!("cargo:rerun-if-changed=../../assets/cmcd-extension.ico");

    // 盘符挂载依赖 WinFsp 的 DLL，而它装在任意目录（启动时靠注册表定位 + LoadLibrary），
    // 所以最终 exe 必须延迟加载它，否则进程一起来就会因为找不到 DLL 而退出（0xC0000135）。
    winfsp::build::winfsp_link_delayload();

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let icon = std::path::PathBuf::from(&manifest_dir).join("../../assets/cmcd-extension.ico");
    let icon = std::fs::canonicalize(&icon).unwrap_or(icon);
    let icon_text = icon.display().to_string();
    let Some(icon_path) = icon.to_str() else {
        panic!("图标路径不是合法 UTF-8：{icon_text}");
    };

    let mut res = winresource::WindowsResource::new();
    res.set_icon(icon_path);
    res.set("ProductName", "cmcd-extension");
    res.set("FileDescription", "cmcd-extension（盘符挂载 + WebDAV）");
    res.set("OriginalFilename", "cmcd-extension.exe");

    if let Err(err) = res.compile() {
        panic!("嵌入 Windows 资源失败（需要 Windows SDK 的 rc.exe）：{err}");
    }
}

#[cfg(not(windows))]
fn main() {}
