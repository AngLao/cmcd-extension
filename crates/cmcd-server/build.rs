//! 前端资源用 `include_str!` 编进二进制，改了文件就必须重建。
//!
//! Cargo 默认按 mtime 判断，若替换文件时保留了旧时间戳，可能误判为"没变"，
//! 打出嵌着旧界面的包。这里显式声明依赖，并在文件比产物新时提示。

fn main() {
    for name in ["index.html", "app.js", "style.css"] {
        println!("cargo:rerun-if-changed=ui/{name}");
    }
    println!("cargo:rerun-if-changed=../../assets/cmcd-extension.ico");
}
