use std::path::Path;
use std::process::Command;

#[allow(dead_code)]
fn build_windows() {
    println!("cargo:rerun-if-changed=../frontend/src");
    println!("cargo:rerun-if-changed=../frontend/Cargo.toml");

    println!("cargo:rerun-if-changed=../frontend/build.ps1");
    println!("cargo:rerun-if-changed=../frontend/main.js");
    println!("cargo:rerun-if-changed=../frontend/styles.css");

    let frontend_dir = Path::new("../frontend");
    let status = Command::new("powershell.exe")
        .args(["-ExecutionPolicy", "Bypass", "-File", "build.ps1"])
        .current_dir(frontend_dir)
        .status()
        .expect("Failed to run frontend/build.ps1");

    if !status.success() {
        panic!("Frontend build failed while running frontend/build.ps1");
    }
}

#[allow(dead_code)]
fn build_nix() {
    println!("cargo:rerun-if-changed=../frontend/src");
    println!("cargo:rerun-if-changed=../frontend/Cargo.toml");
    println!("cargo:rerun-if-changed=../frontend/build.sh");
    println!("cargo:rerun-if-changed=../frontend/main.js");
    println!("cargo:rerun-if-changed=../frontend/styles.css");

    let frontend_dir = Path::new("../frontend");
    let status = Command::new("sh")
        .arg("build.sh")
        .current_dir(frontend_dir)
        .status()
        .expect("Failed to run frontend/build.sh");

    if !status.success() {
        panic!("Frontend build failed while running frontend/build.sh");
    }
}

fn main() {
    #[cfg(target_os = "windows")]
    build_windows();

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    build_nix();

    // Backend is built by Cargo automatically through the path dependency:
    // kaja-ci-backend = { path = "../backend" }
    tauri_build::build()
}
