use std::{env, path::PathBuf, process::Command};

fn run(command: &mut Command) {
    let status = command.status().expect("Xcode command line tools are required");
    assert!(status.success(), "{command:?} exited with {status}");
}

fn main() {
    let source = "src/power/macos.m";
    println!("cargo:rerun-if-changed={source}");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let object = out.join("power.o");
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        other => panic!("unsupported Mac architecture {other}"),
    };
    run(Command::new("xcrun").args(["--sdk", "macosx", "clang", "-arch", arch,
        "-mmacosx-version-min=13.0", "-fobjc-arc", "-fblocks", "-Wall", "-Wextra",
        "-c", source, "-o"]).arg(&object));
    run(Command::new("xcrun").args(["libtool", "-static", "-o"])
        .arg(out.join("libember_power.a")).arg(object));
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=ember_power");
    for framework in ["Foundation", "IOKit", "CoreFoundation", "CoreGraphics"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
    println!("cargo:rustc-link-lib=objc");
}
