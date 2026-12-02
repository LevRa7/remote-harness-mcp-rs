use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RHM_EMBED_PAYLOAD_ZIP");
    println!("cargo::rustc-check-cfg=cfg(rhm_embedded_payload)");

    // Embed an asInvoker UAC manifest on MSVC Windows targets so 32-bit (x86)
    // Windows Installer Detection heuristics do not unexpectedly force UAC
    // elevation for a per-user %LOCALAPPDATA% install.
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "windows" && target_env == "msvc" {
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTUAC:level='asInvoker' uiAccess='false'");
    }

    #[cfg(windows)]
    if target_os == "windows" {
        let icon_path = "../../assets/icons/rhm-installer.ico";
        println!("cargo:rerun-if-changed={icon_path}");
        let mut res = winresource::WindowsResource::new();
        res.set_icon(icon_path)
            .set("ProductName", "Remote Harness MCP")
            .set("FileDescription", "Remote Harness MCP Windows Installer");
        res.compile()
            .expect("failed to compile Windows icon resource");
    }

    // Optional self-contained payload ZIP (rhm-node.exe, rhm-desktop.exe, tsfunnel.dll)
    // produced by scripts/build-win-installer.ps1 before building rhm-installer.
    if let Ok(raw) = std::env::var("RHM_EMBED_PAYLOAD_ZIP") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_file() {
                let abs = std::fs::canonicalize(&path).unwrap_or(path);
                let display = abs.display().to_string();
                let clean = display.strip_prefix(r"\\?\").unwrap_or(&display);
                println!("cargo:rerun-if-changed={clean}");
                println!("cargo:rustc-cfg=rhm_embedded_payload");
                println!("cargo:rustc-env=RHM_EMBEDDED_PAYLOAD_PATH={clean}");
            }
        }
    }
}
