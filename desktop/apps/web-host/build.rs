use std::env;
use std::path::PathBuf;

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let native_webview = env::var_os("CARGO_FEATURE_NATIVE_WEBVIEW").is_some();

    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=assets/mpt-web.manifest");

    if target_os == "windows" && target_env == "msvc" {
        let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
        let manifest_path = manifest_dir.join("assets").join("mpt-web.manifest");
        println!("cargo::rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo::rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest_path.display()
        );
    }

    if target_os == "macos" && native_webview {
        println!("cargo::rustc-link-lib=framework=Cocoa");
        println!("cargo::rustc-link-lib=framework=WebKit");
        println!("cargo::rustc-link-lib=framework=Foundation");
    }
}
