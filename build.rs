use std::path::PathBuf;
use std::process::Command;

fn main() {
    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") => {}
        Ok("windows") => return embed_windows_resources(),
        _ => return,
    }
    let output = Command::new("xcode-select")
        .arg("-p")
        .output()
        .expect("xcode-select is required to locate the Xcode toolchain");
    assert!(output.status.success(), "xcode-select -p failed");
    let developer_dir = String::from_utf8(output.stdout).expect("Xcode path must be UTF-8");
    compile_indicator_shader();
    compile_permission_guide();
    compile_opus_encoder();
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    for runtime in ["swift-5.5/macosx", "swift/macosx"] {
        let swift_runtime = format!(
            "{}/Toolchains/XcodeDefault.xctoolchain/usr/lib/{runtime}",
            developer_dir.trim()
        );
        println!("cargo:rustc-link-arg=-Wl,-rpath,{swift_runtime}");
    }
}

/// The executable's icon and version. GPUI embeds the manifest.
fn embed_windows_resources() {
    for file in ["endu.rc", "endu.ico"] {
        println!("cargo:rerun-if-changed=resources/windows/{file}");
    }
    let part = |name: &str| {
        let value = std::env::var(name).expect("Cargo sets the package version");
        format!("{}={value}", name.replace("CARGO_PKG_VERSION", "ENDU"))
    };
    let version = std::env::var("CARGO_PKG_VERSION").expect("Cargo sets the package version");
    let macros = [
        part("CARGO_PKG_VERSION_MAJOR"),
        part("CARGO_PKG_VERSION_MINOR"),
        part("CARGO_PKG_VERSION_PATCH"),
        format!("ENDU_VERSION={version}"),
    ];
    embed_resource::compile("resources/windows/endu.rc", &macros)
        .manifest_optional()
        .expect("could not embed the Windows resources");
}

fn compile_permission_guide() {
    println!("cargo:rerun-if-changed=native/permission_guide.m");
    println!("cargo:rustc-link-lib=framework=AppKit");
    println!("cargo:rustc-link-lib=framework=ApplicationServices");
    println!("cargo:rustc-link-lib=framework=CoreGraphics");

    cc::Build::new()
        .file("native/permission_guide.m")
        .flag("-fobjc-arc")
        .compile("hex_permission_guide");
}

fn compile_opus_encoder() {
    println!("cargo:rerun-if-changed=native/opus_encoder.c");
    println!("cargo:rustc-link-lib=framework=AudioToolbox");

    cc::Build::new()
        .file("native/opus_encoder.c")
        .compile("endu_opus_encoder");
}

fn compile_indicator_shader() {
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let output_dir = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let source = manifest_dir.join("src/platform/macos/dictation_indicator.metal");
    let air = output_dir.join("dictation_indicator.air");
    let library = output_dir.join("dictation_indicator.metallib");
    println!("cargo:rerun-if-changed={}", source.display());
    println!("cargo:rerun-if-env-changed=HEX_SKIP_SHADER_BUILD");

    if std::env::var_os("HEX_SKIP_SHADER_BUILD").is_some() {
        assert_ne!(
            std::env::var("PROFILE").as_deref(),
            Ok("release"),
            "HEX_SKIP_SHADER_BUILD must not be set for release builds"
        );
        // Developer machines without the Xcode Metal toolchain can still run
        // unit tests that never touch the shader. Release builds must not set
        // this flag.
        if !library.exists() {
            std::fs::write(&library, b"HEX_SHADER_STUB").expect("stub metallib");
        }
        return;
    }
    let metal = Command::new("xcrun")
        .args(["--sdk", "macosx", "metal", "-c"])
        .arg(&source)
        .arg("-o")
        .arg(&air)
        .status()
        .expect("xcrun metal is required to build the dictation indicator");
    assert!(metal.success(), "Metal shader compilation failed");

    let metallib = Command::new("xcrun")
        .args(["--sdk", "macosx", "metallib"])
        .arg(&air)
        .arg("-o")
        .arg(&library)
        .status()
        .expect("xcrun metallib is required to build the dictation indicator");
    assert!(metallib.success(), "Metal library creation failed");
}
