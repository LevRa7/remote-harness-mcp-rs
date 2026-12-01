#[cfg(all(feature = "tsnet", not(target_os = "android")))]
mod imp {
    use std::ffi::CString;
    #[cfg(not(target_os = "windows"))]
    use std::os::raw::c_char;
    use std::thread;

    #[cfg(not(target_os = "windows"))]
    extern "C" {
        fn StartTailscaleFunnel(
            hostname: *const c_char,
            auth_key: *const c_char,
            target_port: i32,
            auth_token: *const c_char,
        );
    }

    #[cfg(target_os = "windows")]
    mod win_loader {
        use std::ffi::{c_void, OsStr};
        use std::os::raw::c_char;
        use std::os::windows::ffi::OsStrExt;
        use std::path::PathBuf;

        type StartFunnelFn = unsafe extern "C" fn(*const c_char, *const c_char, i32, *const c_char);

        extern "system" {
            fn LoadLibraryW(lpLibFileName: *const u16) -> *mut c_void;
            fn GetProcAddress(hModule: *mut c_void, lpProcName: *const c_char) -> *mut c_void;
            fn GetLastError() -> u32;
        }

        fn resolve_dll_path() -> PathBuf {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    let candidate = dir.join("tsfunnel.dll");
                    if candidate.is_file() {
                        return candidate;
                    }
                }
            }
            if let Some(build_path) = option_env!("TSFUNNEL_DLL_PATH") {
                let candidate = PathBuf::from(build_path);
                if candidate.is_file() {
                    return candidate;
                }
            }
            PathBuf::from("tsfunnel.dll")
        }

        pub unsafe fn call_start_funnel(
            hostname: *const c_char,
            auth_key: *const c_char,
            target_port: i32,
            auth_token: *const c_char,
        ) {
            let dll_path = resolve_dll_path();
            let wide: Vec<u16> = OsStr::new(&dll_path)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let handle = LoadLibraryW(wide.as_ptr());
            if handle.is_null() {
                let err = GetLastError();
                eprintln!(
                    "[tsnet] Failed to load {} (Win32 error {err})",
                    dll_path.display()
                );
                return;
            }
            let sym = b"StartTailscaleFunnel\0";
            let proc = GetProcAddress(handle, sym.as_ptr() as *const c_char);
            if proc.is_null() {
                let err = GetLastError();
                eprintln!(
                    "[tsnet] StartTailscaleFunnel symbol not found in {} (Win32 error {err})",
                    dll_path.display()
                );
                return;
            }
            let func: StartFunnelFn = std::mem::transmute(proc);
            func(hostname, auth_key, target_port, auth_token);
        }
    }

    pub fn spawn_funnel(hostname: &str, auth_key: &str, mcp_port: u16, auth_token: &str) {
        let c_hostname = CString::new(hostname).expect("Failed to create CString for hostname");
        let c_auth_key = CString::new(auth_key).expect("Failed to create CString for auth_key");
        let c_auth_token =
            CString::new(auth_token).expect("Failed to create CString for auth_token");

        thread::spawn(move || unsafe {
            #[cfg(target_os = "windows")]
            win_loader::call_start_funnel(
                c_hostname.as_ptr(),
                c_auth_key.as_ptr(),
                mcp_port as i32,
                c_auth_token.as_ptr(),
            );

            #[cfg(not(target_os = "windows"))]
            StartTailscaleFunnel(
                c_hostname.as_ptr(),
                c_auth_key.as_ptr(),
                mcp_port as i32,
                c_auth_token.as_ptr(),
            );
        });
    }
}

#[cfg(not(all(feature = "tsnet", not(target_os = "android"))))]
mod imp {
    pub fn spawn_funnel(hostname: &str, _auth_key: &str, mcp_port: u16, _auth_token: &str) {
        eprintln!(
            "[tsnet] In-process Tailscale Funnel is not compiled into this build \
             (hostname={hostname}, port={mcp_port}). Use --cloudflare or run \
             `tailscale funnel` externally."
        );
    }
}

pub fn spawn_funnel(hostname: &str, auth_key: &str, mcp_port: u16, auth_token: &str) {
    imp::spawn_funnel(hostname, auth_key, mcp_port, auth_token);
}
