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

fn main() {
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();

    // Skip Go/CGO tsnet build when the `tsnet` feature is disabled or when
    // targeting Android/Termux (where Go c-archive + bionic is unavailable).
    if env::var_os("CARGO_FEATURE_TSNET").is_none() || target_os == "android" {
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

    if target_os == "windows" {
        // On Windows with MSVC, static linking a MinGW c-archive skips GCC's .ctors
        // section so the Go runtime never initializes and CGO calls deadlock.
        // Building a c-shared DLL ensures DllMain initializes the Go runtime cleanly.
        let dll_path = out_dir.join("tsfunnel.dll");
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
                "-o",
                dll_path.to_str().unwrap(),
                "ts_funnel.go",
            ])
            .status()
            .expect("Failed to execute go compiler");

        if !status.success() {
            panic!("Failed to build Go shared library (tsfunnel.dll): {status}");
        }

        // Copy tsfunnel.dll next to target/<profile>/rhm-node.exe so it is portable.
        // A running rhm-node.exe can hold the previous DLL open; never swallow that
        // failure silently, otherwise the build succeeds with a stale/missing DLL.
        if let Some(profile_dir) = out_dir.ancestors().nth(4) {
            let destination = profile_dir.join("tsfunnel.dll");
            if let Err(error) = fs::copy(&dll_path, &destination) {
                println!(
                    "cargo:warning=failed to copy tsfunnel.dll to {}: {error}. Close any running \
                     rhm-node/rhm-desktop process and rebuild, or copy {} manually.",
                    destination.display(),
                    dll_path.display()
                );
            }
        }

        // Embed a Windows 10/11 compatibility manifest into rhm-node.exe so
        // Tailscale's wingoes version check does not panic with
        // "incoherent Windows version -- missing/outdated manifest?".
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

        println!("cargo:rustc-env=TSFUNNEL_DLL_PATH={}", dll_path.display());
    } else {
        let archive_path = out_dir.join("libtsfunnel.a");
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

        let status = cmd
            .args([
                "build",
                "-buildmode=c-archive",
                "-o",
                archive_path.to_str().unwrap(),
                "ts_funnel.go",
            ])
            .status()
            .expect("Failed to execute go compiler");

        if !status.success() {
            panic!("Failed to build Go static archive: {status}");
        }

        println!("cargo:rustc-link-search=native={}", out_dir.display());
        println!("cargo:rustc-link-lib=static=tsfunnel");
        if target_os == "macos" {
            println!("cargo:rustc-link-lib=framework=CoreFoundation");
            println!("cargo:rustc-link-lib=framework=Security");
            println!("cargo:rustc-link-lib=framework=SystemConfiguration");
            println!("cargo:rustc-link-lib=resolv");
        } else if target_os == "linux" {
            println!("cargo:rustc-link-lib=pthread");
            println!("cargo:rustc-link-lib=dl");
            println!("cargo:rustc-link-lib=m");
            println!("cargo:rustc-link-lib=resolv");
        }
    }
}
