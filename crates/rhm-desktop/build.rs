use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=rhm-desktop.manifest");

    // Embed the Windows 10/11 compatibility + asInvoker + PerMonitorV2 manifest.
    // Tailscale's Go tsnet/wingoes library requires the Windows 10/11 supportedOS GUID
    // in the host process manifest; without it wingoes panics ("incoherent Windows version")
    // and terminates the GUI process with STATUS_WAIT_2.
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "windows" && target_env == "msvc" {
        let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default())
            .join("rhm-desktop.manifest");
        println!("cargo:rustc-link-arg-bin=rhm-desktop=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=rhm-desktop=/MANIFESTINPUT:{}",
            manifest.display()
        );
    }

    #[cfg(windows)]
    if target_os == "windows" {
        let icon_path = "../../assets/icons/rhm-app.ico";
        println!("cargo:rerun-if-changed={icon_path}");
        let mut res = winresource::WindowsResource::new();
        res.set_icon(icon_path)
            .set("ProductName", "Remote Harness MCP")
            .set("FileDescription", "Remote Harness MCP Desktop Launcher");
        res.compile()
            .expect("failed to compile Windows icon resource");
    }
}
