use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "macos" {
        // install_name 写成 @rpath/libheng_core.dylib：嵌入 .app 的 Contents/Frameworks
        // 后由主程序 LC_RPATH 解析。注意不要在此加 -Wl,-rpath：<abs 路径>——
        // Xcode 27 的 ld 链接此类 dylib 时报 mis-aligned LINKEDIT string pool。
        println!("cargo:rustc-link-arg=-Wl,-install_name,@rpath/libheng_core.dylib");
    }

    // 关闭 `librime` feature 时为 100% 纯 Rust 构建（移动端 / 轻量桌面端零 C++ 依赖）
    if std::env::var_os("CARGO_FEATURE_LIBRIME").is_none() {
        return;
    }

    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let lib = manifest
        .join("../third_party/librime/dist/lib")
        .canonicalize()
        .unwrap_or_else(|_| manifest.join("../third_party/librime/dist/lib"));

    // Windows/macOS：必须用 third_party 官方预编译产物（MSVC 命名 rime.lib / macOS librime.dylib）。
    // Linux：官方 release 无预编译产物，优先 third_party 本地产物，否则链发行版包 librime-dev。
    if target_os == "windows" || target_os == "macos" {
        let name = if target_os == "windows" {
            "rime.lib"
        } else {
            "librime.dylib"
        };
        if !lib.join(name).exists() {
            panic!(
                "未找到 {}。请先获取 librime 预编译产物，见 third_party/README.md；或使用 --no-default-features 启用纯 Rust 引擎构建。",
                lib.join(name).display()
            );
        }
        println!("cargo:rustc-link-search=native={}", lib.display());
    } else if lib.join("librime.so").exists() {
        println!("cargo:rustc-link-search=native={}", lib.display());
    }
    println!("cargo:rustc-link-lib=dylib=rime");
}
