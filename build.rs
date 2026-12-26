use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=src/native_bridge/audio/macos_atmos.m");
    println!("cargo:rerun-if-changed=src/native_bridge/audio/windows_atmos.cpp");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_OS");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_ARCH");
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_MAX");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let has_max = std::env::var_os("CARGO_FEATURE_MAX").is_some();

    if target_os == "macos" && target_arch == "aarch64" && has_max {
        cc::Build::new()
            .file("src/native_bridge/audio/macos_atmos.m")
            .flag("-fobjc-arc")
            .cargo_metadata(false)
            .compile("void_macos_atmos");

        let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR not set by Cargo");
        let archive = Path::new(&out_dir).join("libvoid_macos_atmos.a");
        assert!(
            archive.is_file(),
            "Expected static archive at {}",
            archive.display()
        );

        // Cargo only applies `cargo:rustc-link-lib` to the `[lib]` target when a
        // package defines both `[lib]` and `[[bin]]`. Since `src/main.rs` compiles
        // `mod native_bridge;` directly without linking `libvoid.rlib`, we must
        // pass the static archive and Apple frameworks via `cargo:rustc-link-arg`
        // so `--bin void` (and tests) actually receive them at link time.
        println!("cargo:rustc-link-arg={}", archive.display());
        println!("cargo:rustc-link-arg=-framework");
        println!("cargo:rustc-link-arg=AVFoundation");
        println!("cargo:rustc-link-arg=-framework");
        println!("cargo:rustc-link-arg=AudioToolbox");
        println!("cargo:rustc-link-arg=-framework");
        println!("cargo:rustc-link-arg=CoreMedia");
        println!("cargo:rustc-link-arg=-framework");
        println!("cargo:rustc-link-arg=Foundation");
    } else if target_os == "windows" && has_max {
        cc::Build::new()
            .cpp(true)
            .file("src/native_bridge/audio/windows_atmos.cpp")
            .cargo_metadata(false)
            .compile("void_windows_atmos");

        let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR not set by Cargo");
        let msvc_lib = Path::new(&out_dir).join("void_windows_atmos.lib");
        let gnu_lib = Path::new(&out_dir).join("libvoid_windows_atmos.a");
        if msvc_lib.is_file() {
            println!("cargo:rustc-link-arg={}", msvc_lib.display());
            println!("cargo:rustc-link-arg=ole32.lib");
        } else if gnu_lib.is_file() {
            println!("cargo:rustc-link-arg={}", gnu_lib.display());
            println!("cargo:rustc-link-arg=-lole32");
        } else {
            panic!(
                "Expected Windows spatial audio archive in {}",
                out_dir
            );
        }
    }
}
