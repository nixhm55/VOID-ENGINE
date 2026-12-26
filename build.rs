fn main() {
    println!("cargo:rerun-if-changed=src/native_bridge/audio/macos_atmos.m");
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
            .compile("void_macos_atmos");
        println!("cargo:rustc-link-lib=framework=AVFoundation");
        println!("cargo:rustc-link-lib=framework=CoreMedia");
        println!("cargo:rustc-link-lib=framework=Foundation");
    }
}
