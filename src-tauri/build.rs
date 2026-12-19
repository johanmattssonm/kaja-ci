use std::fs;
use std::path::Path;
use std::process::Command;

fn track_changes(path: &Path) {
    if path.is_file() {
        println!("cargo:rerun-if-changed={}", path.display());
        return;
    }

    if path.is_dir() {
        println!("cargo:rerun-if-changed={}", path.display());

        let entries = fs::read_dir(path)
            .unwrap_or_else(|e| panic!("Failed to read directory {}: {e}", path.display()));

        for entry in entries {
            let entry = entry.unwrap_or_else(|e| {
                panic!("Failed to read entry in directory {}: {e}", path.display())
            });
            track_changes(&entry.path());
        }
        return;
    }

    panic!("Path does not exist: {}", path.display());
}

fn build_frontend() {
    track_changes(Path::new("../frontend/src"));
    track_changes(Path::new("../frontend/Cargo.toml"));
    track_changes(Path::new("../frontend/main.js"));
    track_changes(Path::new("../frontend/styles.css"));

    let frontend_dir = Path::new("../frontend");
    println!(
        "cargo:warning=Building wasm frontend in {}",
        frontend_dir.display()
    );

    let status = Command::new("wasm-pack")
        .args([
            "build",
            "--release",
            "--target",
            "web",
            "--out-dir",
            "pkg",
            "--out-name",
            "kajaci",
            "--no-typescript",
        ])
        .current_dir(frontend_dir)
        .status()
        .expect("Failed to run wasm-pack for frontend build");

    if !status.success() {
        panic!("Frontend wasm build failed while running wasm-pack");
    }

    let pkg_dir = frontend_dir.join("pkg");
    fs::create_dir_all(&pkg_dir)
        .unwrap_or_else(|e| panic!("Failed to create {}: {e}", pkg_dir.display()));

    let main_js_src = frontend_dir.join("main.js");
    let styles_css_src = frontend_dir.join("styles.css");
    let main_js_dst = pkg_dir.join("main.js");
    let styles_css_dst = pkg_dir.join("styles.css");

    fs::copy(&main_js_src, &main_js_dst).unwrap_or_else(|e| {
        panic!(
            "Failed to copy {} to {}: {e}",
            main_js_src.display(),
            main_js_dst.display()
        )
    });
    fs::copy(&styles_css_src, &styles_css_dst).unwrap_or_else(|e| {
        panic!(
            "Failed to copy {} to {}: {e}",
            styles_css_src.display(),
            styles_css_dst.display()
        )
    });

    println!("cargo:warning=Frontend wasm build complete");
}

fn main() {
    //build_frontend();

    // Backend is built by Cargo automatically through the path dependency:
    // kaja-ci-backend = { path = "../backend" }
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(&["pick_project_folder"])),
    )
    .expect("failed to run tauri-build")
}
