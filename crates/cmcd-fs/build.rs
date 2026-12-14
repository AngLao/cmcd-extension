//! WinFsp 的 DLL 必须延迟加载。
//!
//! `winfsp` crate 自带导入库，链接期不需要开发机装 "Developer" 文件；但运行期它要先
//! 通过注册表找到 WinFsp 装在哪里再 `LoadLibrary`，所以进程启动时不能硬依赖
//! `winfsp-x64.dll` —— 这就是这里的 `/DELAYLOAD`。

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    winfsp::build::winfsp_link_delayload();
}
