use std::{env, path::PathBuf, process::Command};

fn main() {
    let source = "src/peer.m";
    println!("cargo:rerun-if-changed={source}");
    let object = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("peer.o");
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        other => panic!("unsupported Mac architecture {other}"),
    };
    let status = Command::new("xcrun")
        .args(["--sdk", "macosx", "clang", "-arch", arch, "-mmacosx-version-min=13.0",
               "-fobjc-arc", "-Wall", "-Wextra", "-c", source, "-o"])
        .arg(&object).status().expect("Xcode command line tools are required");
    assert!(status.success(), "could not compile {source}");
    println!("cargo:rustc-link-arg={}", object.display());
    println!("cargo:rustc-link-lib=framework=Foundation");
    println!("cargo:rustc-link-lib=framework=Security");
    println!("cargo:rustc-link-lib=bsm");
    println!("cargo:rustc-link-lib=objc");
}
