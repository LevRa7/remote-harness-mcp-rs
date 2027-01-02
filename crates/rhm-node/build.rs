use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn resolve_go_bin(target_os: &str) -> PathBuf {
    if let Ok(go_env) = env::var("GO") {
        let trimmed = go_env.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }

    let exe_name = if cfg!(windows) { "go.exe" } else { "go" };
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }

    if target_os == "windows" || cfg!(windows) {
        let fallback = Path::new(r"C:\Program Files\Go\bin\go.exe");
        if fallback.is_file() {
            return fallback.to_path_buf();
        }
    }

    PathBuf::from(exe_name)
}

/// Map a Rust target OS to the corresponding Go `GOOS` value.
fn go_os(target_os: &str) -> &str {
    match target_os {
        "macos" => "darwin",
        other => other,
    }
}

/// Map a Rust target architecture to the corresponding Go `GOARCH` value.
fn go_arch(target_arch: &str) -> &str {
    match target_arch {
        "x86_64" => "amd64",
        "x86" => "386",
        "aarch64" => "arm64",
        "powerpc64" => "ppc64",
        other => other,
    }
}

fn should_build_tsfunnel() -> bool {
    env::var("RHM_BUILD_TSFUNNEL")
        .ok()
        .map(|v| {
            let lower = v.trim().to_ascii_lowercase();
            lower == "1" || lower == "true"
        })
        .unwrap_or(false)
}

fn main() {
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();

    println!("cargo:rerun-if-env-changed=RHM_BUILD_TSFUNNEL");

    // Always embed a Windows 10/11 compatibility manifest into rhm-node.exe so
    // Tailscale's wingoes version check does not panic when tsfunnel.dll is
    // loaded at runtime (even when downloaded on demand).
    if target_os == "windows" {
        let manifest_path = out_dir.join("rhm-node.exe.manifest");
        let manifest_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <!-- Windows 10 and Windows 11 -->
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
</assembly>
"#;
        fs::write(&manifest_path, manifest_xml).expect("Failed to write Windows manifest");
        println!("cargo:rustc-link-arg-bin=rhm-node=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=rhm-node=/MANIFESTINPUT:{}",
            manifest_path.display()
        );
    }

    // Skip Go/CGO tsnet build when the `tsnet` feature is disabled or when
    // targeting Android/Termux.
    if env::var_os("CARGO_FEATURE_TSNET").is_none() || target_os == "android" {
        return;
    }

    // Unix loads libtsfunnel.so / libtsfunnel.dylib dynamically via dlopen.
    if target_os == "linux" {
        println!("cargo:rustc-link-lib=dl");
    }

    // By default tsfunnel is distributed as an on-demand plugin downloaded at
    // runtime. Set RHM_BUILD_TSFUNNEL=1 to compile it during `cargo build`.
    if !should_build_tsfunnel() {
        return;
    }

    let go_dir = manifest_dir.parent().unwrap().parent().unwrap().join("go");

    println!(
        "cargo:rerun-if-changed={}",
        go_dir.join("ts_funnel.go").display()
    );
    println!("cargo:rerun-if-changed={}", go_dir.join("go.mod").display());
    println!("cargo:rerun-if-env-changed=RHM_GO_CC");
    println!("cargo:rerun-if-env-changed=RHM_MSYS_BIN");

    let mut new_path = env::var("PATH").unwrap_or_default();
    if target_os == "windows" {
        let default_msys_bin = match target_arch.as_str() {
            "x86" => r"C:\msys64\mingw32\bin",
            "aarch64" => r"C:\msys64\clangarm64\bin",
            _ => r"C:\msys64\mingw64\bin",
        };
        let msys_bin = env::var("RHM_MSYS_BIN")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| default_msys_bin.to_string());
        if Path::new(&msys_bin).is_dir() {
            new_path = format!("{msys_bin};{new_path}");
        }
    }

    let go_bin = resolve_go_bin(&target_os);
    let lib_name = match target_os.as_str() {
        "windows" => "tsfunnel.dll",
        "macos" => "libtsfunnel.dylib",
        _ => "libtsfunnel.so",
    };
    let lib_path = out_dir.join(lib_name);

    let mut cmd = Command::new(go_bin);
    cmd.current_dir(&go_dir)
        .env("GOTMPDIR", &out_dir)
        .env("GOCACHE", &out_dir)
        .env("GOMODCACHE", &out_dir)
        .env("TMP", &out_dir)
        .env("TEMP", &out_dir)
        .env("PATH", new_path)
        .env("GOOS", go_os(&target_os))
        .env("GOARCH", go_arch(&target_arch))
        .env("CGO_ENABLED", "1");

    if target_os == "macos" && env::var_os("MACOSX_DEPLOYMENT_TARGET").is_none() {
        cmd.env("MACOSX_DEPLOYMENT_TARGET", "11.0");
    }

    // Use RHM_GO_CC when set so Go CGO gets the arch-specific MinGW/Clang compiler
    // without overriding CC for Rust's cc-rs (which must stay on MSVC cl.exe).
    if let Ok(go_cc) = env::var("RHM_GO_CC") {
        let trimmed = go_cc.trim();
        if !trimmed.is_empty() {
            cmd.env("CC", trimmed);
        }
    }

    let status = cmd
        .args([
            "build",
            "-buildmode=c-shared",
            "-trimpath",
            "-ldflags=-s -w",
            "-o",
            lib_path.to_str().unwrap(),
            "ts_funnel.go",
        ])
        .status()
        .expect("Failed to execute go compiler");

    if !status.success() {
        panic!("Failed to build Go shared library ({lib_name}): {status}");
    }

    if let Some(profile_dir) = out_dir.ancestors().nth(4) {
        let destination = profile_dir.join(lib_name);
        if let Err(error) = fs::copy(&lib_path, &destination) {
            println!(
                "cargo:warning=failed to copy {lib_name} to {}: {error}. Close any running \
                 rhm-node/rhm-desktop process and rebuild, or copy {} manually.",
                destination.display(),
                lib_path.display()
            );
        }
    }

    println!("cargo:rustc-env=TSFUNNEL_DLL_PATH={}", lib_path.display());
}
