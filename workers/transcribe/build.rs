fn main() {
    // MACOSX_DEPLOYMENT_TARGET comes from the repository's .cargo/config.toml.
    link_clang_runtime();
}

/// ggml's Metal code uses `@available`, which needs `___isPlatformVersionAtLeast`
/// from clang's runtime; Rust links without it, so name the library here
/// (as src-tauri/build.rs does).
fn link_clang_runtime() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let Ok(output) = std::process::Command::new("xcrun")
        .args(["clang", "--print-resource-dir"])
        .output()
    else {
        return;
    };
    let resource_dir = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let darwin = std::path::Path::new(&resource_dir).join("lib/darwin");
    if darwin.join("libclang_rt.osx.a").exists() {
        println!("cargo:rustc-link-search=native={}", darwin.display());
        println!("cargo:rustc-link-lib=static=clang_rt.osx");
    }
}
