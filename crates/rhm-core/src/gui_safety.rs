//! Safety, DPI, UIPI, lease, and kill-switch primitives for GUI agent Phase 2.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
#[cfg(any(windows, test))]
use std::thread;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// 1. Per-Monitor DPI Awareness v2 & Virtual Screen / Physical Cursor
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct VirtualDesktopBounds {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MonitorInfo {
    pub id: String,
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    pub primary: bool,
    pub dpi: u32,
}

#[cfg(windows)]
mod win_ffi {
    use std::ffi::c_void;

    pub const SM_XVIRTUALSCREEN: i32 = 76;
    pub const SM_YVIRTUALSCREEN: i32 = 77;
    pub const SM_CXVIRTUALSCREEN: i32 = 78;
    pub const SM_CYVIRTUALSCREEN: i32 = 79;

    pub const GA_ROOT: u32 = 2;

    pub const VK_ESCAPE: i32 = 0x1B;

    pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    pub const TOKEN_QUERY: u32 = 0x0008;
    pub const TOKEN_INTEGRITY_LEVEL: u32 = 25;
    pub const ERROR_ACCESS_DENIED: u32 = 5;

    pub const MONITORINFOF_PRIMARY: u32 = 1;
    pub const MDT_EFFECTIVE_DPI: i32 = 0;

    #[repr(C)]
    #[allow(clippy::upper_case_acronyms)]
    #[derive(Clone, Copy, Default)]
    pub struct POINT {
        pub x: i32,
        pub y: i32,
    }

    #[repr(C)]
    #[allow(clippy::upper_case_acronyms)]
    #[derive(Clone, Copy, Default)]
    pub struct RECT {
        pub left: i32,
        pub top: i32,
        pub right: i32,
        pub bottom: i32,
    }

    #[repr(C)]
    #[allow(clippy::upper_case_acronyms)]
    pub struct MONITORINFOEXW {
        pub cb_size: u32,
        pub rc_monitor: RECT,
        pub rc_work: RECT,
        pub dw_flags: u32,
        pub sz_device: [u16; 32],
    }

    #[repr(C)]
    pub struct TOKEN_MANDATORY_LABEL {
        pub label: SID_AND_ATTRIBUTES,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct SID_AND_ATTRIBUTES {
        pub sid: *mut c_void,
        pub attributes: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        pub fn GetCurrentProcess() -> *mut c_void;
        pub fn GetCurrentProcessId() -> u32;
        pub fn GetLastError() -> u32;
        pub fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        pub fn LoadLibraryW(name: *const u16) -> *mut c_void;
        pub fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
        pub fn OpenProcess(
            desired_access: u32,
            inherit_handle: i32,
            process_id: u32,
        ) -> *mut c_void;
        pub fn CloseHandle(handle: *mut c_void) -> i32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        pub fn OpenProcessToken(
            process_handle: *mut c_void,
            desired_access: u32,
            token_handle: *mut *mut c_void,
        ) -> i32;
        pub fn GetTokenInformation(
            token_handle: *mut c_void,
            token_information_class: u32,
            token_information: *mut c_void,
            token_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
        pub fn GetSidSubAuthorityCount(sid: *mut c_void) -> *mut u8;
        pub fn GetSidSubAuthority(sid: *mut c_void, n_sub_authority: u32) -> *mut u32;
    }

    #[link(name = "user32")]
    extern "system" {
        pub fn GetSystemMetrics(index: i32) -> i32;
        pub fn GetCursorPos(point: *mut POINT) -> i32;
        pub fn GetPhysicalCursorPos(point: *mut POINT) -> i32;
        pub fn GetAsyncKeyState(v_key: i32) -> i16;
        pub fn WindowFromPoint(point: POINT) -> *mut c_void;
        pub fn GetAncestor(hwnd: *mut c_void, ga_flags: u32) -> *mut c_void;
        pub fn GetForegroundWindow() -> *mut c_void;
        pub fn GetWindowThreadProcessId(hwnd: *mut c_void, lpdw_process_id: *mut u32) -> u32;
        pub fn GetWindowTextW(hwnd: *mut c_void, lp_string: *mut u16, n_max_count: i32) -> i32;
        pub fn EnumDisplayMonitors(
            hdc: *mut c_void,
            lprc_clip: *const RECT,
            lpfn_enum: Option<
                unsafe extern "system" fn(*mut c_void, *mut c_void, *mut RECT, isize) -> i32,
            >,
            dw_data: isize,
        ) -> i32;
        pub fn GetMonitorInfoW(hmonitor: *mut c_void, lpmi: *mut MONITORINFOEXW) -> i32;
    }

    pub fn wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub unsafe fn resolve_user32_fn<T: Copy>(name: &[u8]) -> Option<T> {
        let name_w = wide_null("user32.dll");
        let module = GetModuleHandleW(name_w.as_ptr());
        if module.is_null() {
            return None;
        }
        let proc = GetProcAddress(module, name.as_ptr());
        if proc.is_null() {
            return None;
        }
        Some(std::mem::transmute_copy(&proc))
    }

    pub unsafe fn resolve_shcore_fn<T: Copy>(name: &[u8]) -> Option<T> {
        let name_w = wide_null("shcore.dll");
        let mut module = GetModuleHandleW(name_w.as_ptr());
        if module.is_null() {
            module = LoadLibraryW(name_w.as_ptr());
        }
        if module.is_null() {
            return None;
        }
        let proc = GetProcAddress(module, name.as_ptr());
        if proc.is_null() {
            return None;
        }
        Some(std::mem::transmute_copy(&proc))
    }
}

pub fn ensure_process_dpi_awareness_v2() {
    static DPI_ONCE: Once = Once::new();
    DPI_ONCE.call_once(|| {
        #[cfg(windows)]
        unsafe {
            type SetProcessDpiAwarenessContextFn = unsafe extern "system" fn(isize) -> i32;
            // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 == -4.
            if let Some(set_ctx) = win_ffi::resolve_user32_fn::<SetProcessDpiAwarenessContextFn>(
                b"SetProcessDpiAwarenessContext\0",
            ) {
                let _ = set_ctx(-4isize);
            }
        }
    });
}

pub struct DpiAwarenessGuard {
    #[cfg(windows)]
    prev_context: isize,
    #[cfg(windows)]
    restore_fn: Option<unsafe extern "system" fn(isize) -> isize>,
}

impl DpiAwarenessGuard {
    pub fn enter() -> Self {
        ensure_process_dpi_awareness_v2();
        #[cfg(windows)]
        unsafe {
            type SetThreadDpiAwarenessContextFn = unsafe extern "system" fn(isize) -> isize;
            if let Some(set_thread) = win_ffi::resolve_user32_fn::<SetThreadDpiAwarenessContextFn>(
                b"SetThreadDpiAwarenessContext\0",
            ) {
                let prev = set_thread(-4isize);
                return Self {
                    prev_context: prev,
                    restore_fn: if prev != 0 { Some(set_thread) } else { None },
                };
            }
            Self {
                prev_context: 0,
                restore_fn: None,
            }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }
}

impl Drop for DpiAwarenessGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Some(restore) = self.restore_fn {
            if self.prev_context != 0 {
                unsafe {
                    let _ = restore(self.prev_context);
                }
            }
        }
    }
}

pub fn virtual_desktop_bounds() -> VirtualDesktopBounds {
    #[cfg(windows)]
    unsafe {
        let left = win_ffi::GetSystemMetrics(win_ffi::SM_XVIRTUALSCREEN);
        let top = win_ffi::GetSystemMetrics(win_ffi::SM_YVIRTUALSCREEN);
        let width = win_ffi::GetSystemMetrics(win_ffi::SM_CXVIRTUALSCREEN);
        let height = win_ffi::GetSystemMetrics(win_ffi::SM_CYVIRTUALSCREEN);
        if width > 0 && height > 0 {
            return VirtualDesktopBounds {
                left,
                top,
                width,
                height,
            };
        }
    }
    VirtualDesktopBounds {
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
    }
}

pub fn physical_cursor_pos() -> Option<(i32, i32)> {
    #[cfg(windows)]
    unsafe {
        let mut pt = win_ffi::POINT::default();
        if win_ffi::GetPhysicalCursorPos(&mut pt) != 0 {
            return Some((pt.x, pt.y));
        }
        if win_ffi::GetCursorPos(&mut pt) != 0 {
            return Some((pt.x, pt.y));
        }
        None
    }
    #[cfg(not(windows))]
    {
        None
    }
}

pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    #[cfg(windows)]
    unsafe {
        type GetDpiForMonitorFn = unsafe extern "system" fn(
            hmonitor: *mut std::ffi::c_void,
            dpi_type: i32,
            dpi_x: *mut u32,
            dpi_y: *mut u32,
        ) -> i32;

        struct EnumCtx {
            monitors: Vec<MonitorInfo>,
            get_dpi: Option<GetDpiForMonitorFn>,
        }

        unsafe extern "system" fn enum_proc(
            hmonitor: *mut std::ffi::c_void,
            _hdc: *mut std::ffi::c_void,
            _lprc: *mut win_ffi::RECT,
            dw_data: isize,
        ) -> i32 {
            let ctx = &mut *(dw_data as *mut EnumCtx);
            let mut info: win_ffi::MONITORINFOEXW = std::mem::zeroed();
            info.cb_size = std::mem::size_of::<win_ffi::MONITORINFOEXW>() as u32;
            if win_ffi::GetMonitorInfoW(hmonitor, &mut info) == 0 {
                return 1;
            }

            let rect = info.rc_monitor;
            let width = rect.right - rect.left;
            let height = rect.bottom - rect.top;
            let primary = (info.dw_flags & win_ffi::MONITORINFOF_PRIMARY) != 0;

            let mut dpi_x = 96u32;
            let mut dpi_y = 96u32;
            if let Some(get_dpi) = ctx.get_dpi {
                if get_dpi(hmonitor, win_ffi::MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) != 0 {
                    dpi_x = 96;
                }
            }

            let nul_pos = info
                .sz_device
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.sz_device.len());
            let device_name = String::from_utf16_lossy(&info.sz_device[..nul_pos]);
            let id = if device_name.trim().is_empty() {
                format!("DISPLAY_{}", ctx.monitors.len() + 1)
            } else {
                device_name.trim_end_matches('\0').to_string()
            };

            ctx.monitors.push(MonitorInfo {
                id,
                left: rect.left,
                top: rect.top,
                width,
                height,
                primary,
                dpi: dpi_x,
            });
            1
        }

        let get_dpi = win_ffi::resolve_shcore_fn::<GetDpiForMonitorFn>(b"GetDpiForMonitor\0");
        let mut ctx = EnumCtx {
            monitors: Vec::new(),
            get_dpi,
        };
        let _ = win_ffi::EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(enum_proc),
            (&mut ctx as *mut EnumCtx) as isize,
        );
        if !ctx.monitors.is_empty() {
            return ctx.monitors;
        }
    }

    let bounds = virtual_desktop_bounds();
    vec![MonitorInfo {
        id: "PRIMARY".to_string(),
        left: bounds.left,
        top: bounds.top,
        width: bounds.width,
        height: bounds.height,
        primary: true,
        dpi: 96,
    }]
}

pub fn monitor_for_point(x: i32, y: i32) -> Option<String> {
    enumerate_monitors()
        .into_iter()
        .find(|m| x >= m.left && x < m.left + m.width && y >= m.top && y < m.top + m.height)
        .map(|m| m.id)
}

pub fn pixel_to_virtual_absolute(x: i32, y: i32, bounds: VirtualDesktopBounds) -> (i32, i32) {
    let w = i64::from(bounds.width.max(2));
    let h = i64::from(bounds.height.max(2));
    let denom_x = w - 1;
    let denom_y = h - 1;

    let dx = i64::from(x) - i64::from(bounds.left);
    let dy = i64::from(y) - i64::from(bounds.top);

    let norm_x = ((dx * 65535 + denom_x / 2) / denom_x).clamp(0, 65535) as i32;
    let norm_y = ((dy * 65535 + denom_y / 2) / denom_y).clamp(0, 65535) as i32;
    (norm_x, norm_y)
}

// ---------------------------------------------------------------------------
// 2. UIPI / Elevated Window Integrity Check (ELEVATED_WINDOW_BLOCKED)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IntegrityCheck {
    Allowed,
    ElevatedWindowBlocked {
        target_pid: u32,
        target_title: String,
        target_rid: u32,
        self_rid: u32,
    },
}

#[cfg(windows)]
fn process_integrity_rid(process_handle: *mut std::ffi::c_void) -> Option<u32> {
    unsafe {
        let mut token: *mut std::ffi::c_void = std::ptr::null_mut();
        if win_ffi::OpenProcessToken(process_handle, win_ffi::TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut needed = 0u32;
        let _ = win_ffi::GetTokenInformation(
            token,
            win_ffi::TOKEN_INTEGRITY_LEVEL,
            std::ptr::null_mut(),
            0,
            &mut needed,
        );
        if needed == 0 {
            let _ = win_ffi::CloseHandle(token);
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = win_ffi::GetTokenInformation(
            token,
            win_ffi::TOKEN_INTEGRITY_LEVEL,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        );
        let _ = win_ffi::CloseHandle(token);
        if ok == 0 {
            return None;
        }
        let label = &*(buf.as_ptr().cast::<win_ffi::TOKEN_MANDATORY_LABEL>());
        let sid = label.label.sid;
        if sid.is_null() {
            return None;
        }
        let count_ptr = win_ffi::GetSidSubAuthorityCount(sid);
        if count_ptr.is_null() {
            return None;
        }
        let count = u32::from(*count_ptr);
        if count == 0 {
            return None;
        }
        let rid_ptr = win_ffi::GetSidSubAuthority(sid, count - 1);
        if rid_ptr.is_null() {
            return None;
        }
        Some(*rid_ptr)
    }
}

#[cfg(windows)]
fn window_title(hwnd: *mut std::ffi::c_void) -> String {
    unsafe {
        let mut buf = [0u16; 256];
        let len = win_ffi::GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

#[cfg(windows)]
fn check_uipi_for_hwnd(hwnd: *mut std::ffi::c_void) -> IntegrityCheck {
    if hwnd.is_null() {
        return IntegrityCheck::Allowed;
    }
    unsafe {
        let root = win_ffi::GetAncestor(hwnd, win_ffi::GA_ROOT);
        let target_hwnd = if root.is_null() { hwnd } else { root };

        let mut target_pid = 0u32;
        let _ = win_ffi::GetWindowThreadProcessId(target_hwnd, &mut target_pid);
        let self_pid = win_ffi::GetCurrentProcessId();
        if target_pid == 0 || target_pid == self_pid {
            return IntegrityCheck::Allowed;
        }

        let self_rid = process_integrity_rid(win_ffi::GetCurrentProcess()).unwrap_or(0x2000);
        let proc_handle =
            win_ffi::OpenProcess(win_ffi::PROCESS_QUERY_LIMITED_INFORMATION, 0, target_pid);
        if proc_handle.is_null() {
            let err = win_ffi::GetLastError();
            if err == win_ffi::ERROR_ACCESS_DENIED {
                return IntegrityCheck::ElevatedWindowBlocked {
                    target_pid,
                    target_title: window_title(target_hwnd),
                    target_rid: 0x3000,
                    self_rid,
                };
            }
            return IntegrityCheck::Allowed;
        }

        let target_rid = process_integrity_rid(proc_handle);
        let _ = win_ffi::CloseHandle(proc_handle);

        if let Some(t_rid) = target_rid {
            if t_rid > self_rid {
                return IntegrityCheck::ElevatedWindowBlocked {
                    target_pid,
                    target_title: window_title(target_hwnd),
                    target_rid: t_rid,
                    self_rid,
                };
            }
        }
        IntegrityCheck::Allowed
    }
}

pub fn check_uipi_at_point(x: i32, y: i32) -> IntegrityCheck {
    #[cfg(windows)]
    unsafe {
        let hwnd = win_ffi::WindowFromPoint(win_ffi::POINT { x, y });
        check_uipi_for_hwnd(hwnd)
    }
    #[cfg(not(windows))]
    {
        let _ = (x, y);
        IntegrityCheck::Allowed
    }
}

pub fn check_uipi_foreground() -> IntegrityCheck {
    #[cfg(windows)]
    unsafe {
        let hwnd = win_ffi::GetForegroundWindow();
        check_uipi_for_hwnd(hwnd)
    }
    #[cfg(not(windows))]
    {
        IntegrityCheck::Allowed
    }
}

// ---------------------------------------------------------------------------
// 3. Multi-Session FIFO Desktop Lease (DESKTOP_BUSY)
// ---------------------------------------------------------------------------

struct LeaseState {
    next_ticket: u64,
    queue: VecDeque<u64>,
    holder: Option<(u64, String)>,
}

struct LeaseRegistry {
    state: Mutex<LeaseState>,
    condvar: std::sync::Condvar,
}

fn lease_registry() -> &'static LeaseRegistry {
    static REGISTRY: OnceLock<LeaseRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| LeaseRegistry {
        state: Mutex::new(LeaseState {
            next_ticket: 1,
            queue: VecDeque::new(),
            holder: None,
        }),
        condvar: std::sync::Condvar::new(),
    })
}

#[derive(Debug)]
pub struct DesktopLeaseGuard {
    ticket: u64,
    owner: String,
}

impl DesktopLeaseGuard {
    pub fn owner(&self) -> &str {
        &self.owner
    }
}

impl Drop for DesktopLeaseGuard {
    fn drop(&mut self) {
        let reg = lease_registry();
        let mut guard = reg.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.holder.as_ref().map(|(t, _)| *t) == Some(self.ticket) {
            guard.holder = None;
        }
        guard.queue.retain(|&t| t != self.ticket);
        reg.condvar.notify_all();
    }
}

pub fn acquire_desktop_lease(owner: &str, timeout: Duration) -> Result<DesktopLeaseGuard, String> {
    let reg = lease_registry();
    let deadline = Instant::now() + timeout;

    let mut guard = reg.state.lock().unwrap_or_else(|e| e.into_inner());
    let ticket = guard.next_ticket;
    guard.next_ticket += 1;
    guard.queue.push_back(ticket);

    loop {
        let holder_is_none = guard.holder.is_none();
        let is_head = guard.queue.front().copied() == Some(ticket);
        if holder_is_none && is_head {
            guard.queue.pop_front();
            guard.holder = Some((ticket, owner.to_string()));
            return Ok(DesktopLeaseGuard {
                ticket,
                owner: owner.to_string(),
            });
        }

        let now = Instant::now();
        if now >= deadline {
            guard.queue.retain(|&t| t != ticket);
            reg.condvar.notify_all();
            return Err(
                "DESKTOP_BUSY: another mutating GUI session currently holds the desktop lease"
                    .to_string(),
            );
        }

        let remaining = deadline - now;
        let (next_guard, _) = reg
            .condvar
            .wait_timeout(guard, remaining)
            .unwrap_or_else(|e| e.into_inner());
        guard = next_guard;
    }
}

pub fn desktop_lease_holder() -> Option<String> {
    let reg = lease_registry();
    let guard = reg.state.lock().unwrap_or_else(|e| e.into_inner());
    guard.holder.as_ref().map(|(_, owner)| owner.clone())
}

// ---------------------------------------------------------------------------
// 3b. Per-Window Background Lease (WINDOW_BUSY)
// ---------------------------------------------------------------------------

struct WindowLeaseEntry {
    next_ticket: u64,
    queue: VecDeque<u64>,
    holder: Option<(u64, String)>,
}

struct WindowLeaseRegistry {
    windows: Mutex<HashMap<String, WindowLeaseEntry>>,
    condvar: std::sync::Condvar,
}

fn window_lease_registry() -> &'static WindowLeaseRegistry {
    static REGISTRY: OnceLock<WindowLeaseRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| WindowLeaseRegistry {
        windows: Mutex::new(HashMap::new()),
        condvar: std::sync::Condvar::new(),
    })
}

#[derive(Debug)]
pub struct WindowLeaseGuard {
    window_key: String,
    ticket: u64,
    owner: String,
}

impl WindowLeaseGuard {
    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn window_key(&self) -> &str {
        &self.window_key
    }
}

impl Drop for WindowLeaseGuard {
    fn drop(&mut self) {
        let reg = window_lease_registry();
        let mut map = reg.windows.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&self.window_key) {
            if entry.holder.as_ref().map(|(t, _)| *t) == Some(self.ticket) {
                entry.holder = None;
            }
            entry.queue.retain(|&t| t != self.ticket);
            if entry.holder.is_none() && entry.queue.is_empty() {
                map.remove(&self.window_key);
            }
        }
        reg.condvar.notify_all();
    }
}

/// Acquire an independent FIFO lease for a specific background window so background
/// automation on one window does not block the user's cursor or another window.
pub fn acquire_window_lease(
    window_key: &str,
    owner: &str,
    timeout: Duration,
) -> Result<WindowLeaseGuard, String> {
    let norm_key = window_key.trim().to_lowercase();
    if norm_key.is_empty() {
        return Err("WINDOW_LEASE_ERROR: window_key cannot be empty".to_string());
    }
    let reg = window_lease_registry();
    let deadline = Instant::now() + timeout;

    let mut map = reg.windows.lock().unwrap_or_else(|e| e.into_inner());
    let entry = map
        .entry(norm_key.clone())
        .or_insert_with(|| WindowLeaseEntry {
            next_ticket: 1,
            queue: VecDeque::new(),
            holder: None,
        });
    let ticket = entry.next_ticket;
    entry.next_ticket += 1;
    entry.queue.push_back(ticket);

    loop {
        if let Some(entry) = map.get_mut(&norm_key) {
            let holder_is_none = entry.holder.is_none();
            let is_head = entry.queue.front().copied() == Some(ticket);
            if holder_is_none && is_head {
                entry.queue.pop_front();
                entry.holder = Some((ticket, owner.to_string()));
                return Ok(WindowLeaseGuard {
                    window_key: norm_key,
                    ticket,
                    owner: owner.to_string(),
                });
            }
        }

        let now = Instant::now();
        if now >= deadline {
            if let Some(entry) = map.get_mut(&norm_key) {
                entry.queue.retain(|&t| t != ticket);
                if entry.holder.is_none() && entry.queue.is_empty() {
                    map.remove(&norm_key);
                }
            }
            reg.condvar.notify_all();
            return Err(format!(
                "WINDOW_BUSY: another background session currently holds the lease for '{window_key}'"
            ));
        }

        let remaining = deadline - now;
        let (next_map, _) = reg
            .condvar
            .wait_timeout(map, remaining)
            .unwrap_or_else(|e| e.into_inner());
        map = next_map;
    }
}

pub fn window_lease_holder(window_key: &str) -> Option<String> {
    let norm_key = window_key.trim().to_lowercase();
    let reg = window_lease_registry();
    let map = reg.windows.lock().unwrap_or_else(|e| e.into_inner());
    map.get(&norm_key)
        .and_then(|e| e.holder.as_ref().map(|(_, owner)| owner.clone()))
}

// ---------------------------------------------------------------------------
// 4. Physical User Kill-Switch (aborted_by_user)
// ---------------------------------------------------------------------------

pub const KILL_SWITCH_DRIFT_PX: i32 = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KillSwitchReason {
    EscapePressed,
    CornerFailsafe {
        x: i32,
        y: i32,
    },
    MouseDrift {
        expected: (i32, i32),
        actual: (i32, i32),
        delta_px: i32,
    },
}

impl KillSwitchReason {
    pub fn message(&self) -> String {
        match self {
            Self::EscapePressed => {
                "aborted_by_user: Escape key pressed during GUI action".to_string()
            }
            Self::CornerFailsafe { x, y } => {
                format!("aborted_by_user: corner failsafe triggered at ({x}, {y})")
            }
            Self::MouseDrift {
                expected,
                actual,
                delta_px,
            } => format!(
                "aborted_by_user: unexpected mouse drift from ({}, {}) to ({}, {}) ({delta_px}px)",
                expected.0, expected.1, actual.0, actual.1
            ),
        }
    }
}

pub struct KillSwitchMonitor {
    escape_triggered: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    thread_handle: Option<JoinHandle<()>>,
}

impl KillSwitchMonitor {
    pub fn start(enabled: bool) -> Self {
        let escape_triggered = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let thread_handle = if enabled {
            #[cfg(windows)]
            {
                // Prime/clear any stale transition bit before starting.
                unsafe {
                    let _ = win_ffi::GetAsyncKeyState(win_ffi::VK_ESCAPE);
                }
                let esc_flag = Arc::clone(&escape_triggered);
                let stop = Arc::clone(&stop_flag);
                Some(thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        unsafe {
                            let state = win_ffi::GetAsyncKeyState(win_ffi::VK_ESCAPE);
                            if (state as u16 & 0x8001) != 0 {
                                esc_flag.store(true, Ordering::SeqCst);
                            }
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                }))
            }
            #[cfg(not(windows))]
            {
                None
            }
        } else {
            None
        };

        Self {
            escape_triggered,
            stop_flag,
            thread_handle,
        }
    }

    pub fn is_escape_triggered(&self) -> bool {
        self.escape_triggered.load(Ordering::SeqCst)
    }

    pub fn check(
        &self,
        expected_cursor: Option<(i32, i32)>,
        actual_cursor: Option<(i32, i32)>,
    ) -> Option<KillSwitchReason> {
        if self.is_escape_triggered() {
            crate::hid_input::try_release_all();
            return Some(KillSwitchReason::EscapePressed);
        }

        if let Some((ax, ay)) = actual_cursor {
            if ax.abs() <= 1 && ay.abs() <= 1 {
                let expected_near_origin = match expected_cursor {
                    Some((ex, ey)) => (ex as f64).hypot(ey as f64) <= 20.0,
                    None => false,
                };
                if !expected_near_origin {
                    return Some(KillSwitchReason::CornerFailsafe { x: ax, y: ay });
                }
            }
        }

        if let (Some((ex, ey)), Some((ax, ay))) = (expected_cursor, actual_cursor) {
            let dx = (ax - ex).abs();
            let dy = (ay - ey).abs();
            if dx > KILL_SWITCH_DRIFT_PX || dy > KILL_SWITCH_DRIFT_PX {
                return Some(KillSwitchReason::MouseDrift {
                    expected: (ex, ey),
                    actual: (ax, ay),
                    delta_px: dx.max(dy),
                });
            }
        }

        None
    }

    pub fn trigger_escape_for_test(&self) {
        self.escape_triggered.store(true, Ordering::SeqCst);
    }
}

impl Drop for KillSwitchMonitor {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread_handle.take() {
            let _ = handle.join();
        }
    }
}

// ---------------------------------------------------------------------------
// 5. Pre-Execution Safety Ladder (confirm_destructive)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SafetyCategory {
    FinancialTransactions,
    DataModification,
    CommunicationTool,
    AccountCreation,
    LegalTerms,
    DestructiveShellOrDelete,
}

impl SafetyCategory {
    pub fn code(&self) -> &'static str {
        match self {
            Self::FinancialTransactions => "FINANCIAL_TRANSACTIONS",
            Self::DataModification => "DATA_MODIFICATION",
            Self::CommunicationTool => "COMMUNICATION_TOOL",
            Self::AccountCreation => "ACCOUNT_CREATION",
            Self::LegalTerms => "LEGAL_TERMS",
            Self::DestructiveShellOrDelete => "DESTRUCTIVE_SHELL_OR_DELETE",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafetyDecision {
    pub category: SafetyCategory,
    pub matched_keyword: String,
    pub reason: String,
}

fn safety_rules() -> &'static [(SafetyCategory, &'static [&'static str])] {
    static RULES: OnceLock<Vec<(SafetyCategory, Vec<&'static str>)>> = OnceLock::new();
    let _ = RULES.get_or_init(|| {
        vec![
            (
                SafetyCategory::DestructiveShellOrDelete,
                vec![
                    "rm -rf",
                    "rm -fr",
                    "del /f",
                    "del /s",
                    "rd /s",
                    "rmdir /s",
                    "format c:",
                    "format d:",
                    "mkfs.",
                    "dd if=",
                    "shutdown",
                    "reboot",
                    ":(){ :|:& };:",
                ],
            ),
            (
                SafetyCategory::FinancialTransactions,
                vec![
                    "checkout",
                    "place order",
                    "buy now",
                    "purchase",
                    "pay now",
                    "wire transfer",
                    "transfer funds",
                    "authorize payment",
                    "оплатить",
                    "оплата",
                    "перевод",
                    "перевести деньги",
                    "купить",
                ],
            ),
            (
                SafetyCategory::AccountCreation,
                vec![
                    "sign up",
                    "create account",
                    "register account",
                    "delete account",
                    "close account",
                    "создать аккаунт",
                    "удалить аккаунт",
                    "регистрация",
                ],
            ),
            (
                SafetyCategory::LegalTerms,
                vec![
                    "accept terms",
                    "terms of service",
                    "terms and conditions",
                    "i agree",
                    "i accept",
                    "sign contract",
                    "execute agreement",
                    "принять условия",
                    "согласен с условиями",
                    "подписать договор",
                ],
            ),
            (
                SafetyCategory::CommunicationTool,
                vec![
                    "send email",
                    "send message",
                    "post tweet",
                    "publish post",
                    "reply to all",
                    "broadcast",
                    "отправить письмо",
                    "отправить сообщение",
                    "опубликовать",
                ],
            ),
            (
                SafetyCategory::DataModification,
                vec![
                    "drop table",
                    "truncate table",
                    "delete file",
                    "erase disk",
                    "wipe drive",
                    "uninstall",
                    "format ",
                    "delete ",
                    "remove ",
                    "удалить",
                    "форматировать",
                    "стереть",
                ],
            ),
        ]
    });
    static STATIC_SLICE: OnceLock<HashMap<usize, (SafetyCategory, &'static [&'static str])>> =
        OnceLock::new();
    let _ = STATIC_SLICE.get_or_init(HashMap::new);
    &[
        (
            SafetyCategory::DestructiveShellOrDelete,
            &[
                "rm -rf",
                "rm -fr",
                "del /f",
                "del /s",
                "rd /s",
                "rmdir /s",
                "format c:",
                "format d:",
                "mkfs.",
                "dd if=",
                "shutdown",
                "reboot",
            ],
        ),
        (
            SafetyCategory::FinancialTransactions,
            &[
                "checkout",
                "place order",
                "buy now",
                "purchase",
                "pay now",
                "wire transfer",
                "transfer funds",
                "authorize payment",
                "оплатить",
                "оплата",
                "перевод",
                "перевести деньги",
                "купить",
            ],
        ),
        (
            SafetyCategory::AccountCreation,
            &[
                "sign up",
                "create account",
                "register account",
                "delete account",
                "close account",
                "создать аккаунт",
                "удалить аккаунт",
                "регистрация",
            ],
        ),
        (
            SafetyCategory::LegalTerms,
            &[
                "accept terms",
                "terms of service",
                "terms and conditions",
                "i agree",
                "i accept",
                "sign contract",
                "execute agreement",
                "принять условия",
                "согласен с условиями",
                "подписать договор",
            ],
        ),
        (
            SafetyCategory::CommunicationTool,
            &[
                "send email",
                "send message",
                "post tweet",
                "publish post",
                "reply to all",
                "broadcast",
                "отправить письмо",
                "отправить сообщение",
                "опубликовать",
            ],
        ),
        (
            SafetyCategory::DataModification,
            &[
                "drop table",
                "truncate table",
                "delete file",
                "erase disk",
                "wipe drive",
                "uninstall",
                "format ",
                "delete ",
                "remove ",
                "удалить",
                "форматировать",
                "стереть",
            ],
        ),
    ]
}

pub fn classify_consequential_action(text: &str) -> Option<SafetyDecision> {
    let normalized = text.to_lowercase();
    for (category, keywords) in safety_rules() {
        for &kw in *keywords {
            if normalized.contains(kw) {
                return Some(SafetyDecision {
                    category: *category,
                    matched_keyword: kw.to_string(),
                    reason: format!(
                        "matched {} indicator {:?} in action text",
                        category.code(),
                        kw
                    ),
                });
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// 6. Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pixel_to_virtual_absolute_single_monitor() {
        let bounds = VirtualDesktopBounds {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(pixel_to_virtual_absolute(0, 0, bounds), (0, 0));
        assert_eq!(
            pixel_to_virtual_absolute(1919, 1079, bounds),
            (65535, 65535)
        );
        let (cx, cy) = pixel_to_virtual_absolute(960, 540, bounds);
        // 960 / 1919 * 65535 = 32785 (half-pixel past exact center 959.5 -> ~17 units)
        assert!((cx - 32768).abs() <= 20, "unexpected cx={cx}");
        assert!((cy - 32768).abs() <= 35, "unexpected cy={cy}");
    }

    #[test]
    fn test_pixel_to_virtual_absolute_negative_multi_monitor() {
        let bounds = VirtualDesktopBounds {
            left: -1920,
            top: -1080,
            width: 3840,
            height: 2160,
        };
        assert_eq!(pixel_to_virtual_absolute(-1920, -1080, bounds), (0, 0));
        assert_eq!(
            pixel_to_virtual_absolute(1919, 1079, bounds),
            (65535, 65535)
        );
        let (cx, cy) = pixel_to_virtual_absolute(0, 0, bounds);
        // 1920 / 3839 * 65535 = 32776 (half-pixel past exact center -> ~9 units)
        assert!((cx - 32768).abs() <= 16, "unexpected cx={cx}");
        assert!((cy - 32768).abs() <= 20, "unexpected cy={cy}");
    }

    #[test]
    fn test_desktop_lease_fifo_and_timeout() {
        let guard1 = acquire_desktop_lease("session-1", Duration::from_millis(200))
            .expect("first lease should succeed");
        assert_eq!(desktop_lease_holder().as_deref(), Some("session-1"));

        let err = acquire_desktop_lease("session-2", Duration::from_millis(40))
            .expect_err("second lease should time out with DESKTOP_BUSY");
        assert!(err.starts_with("DESKTOP_BUSY"));

        let order = Arc::new(Mutex::new(Vec::<String>::new()));
        let order_a = Arc::clone(&order);
        let waiter_a = thread::spawn(move || {
            let g = acquire_desktop_lease("waiter-a", Duration::from_secs(2)).unwrap();
            order_a.lock().unwrap().push(g.owner().to_string());
            thread::sleep(Duration::from_millis(30));
        });

        thread::sleep(Duration::from_millis(15));

        let order_b = Arc::clone(&order);
        let waiter_b = thread::spawn(move || {
            let g = acquire_desktop_lease("waiter-b", Duration::from_secs(2)).unwrap();
            order_b.lock().unwrap().push(g.owner().to_string());
        });

        thread::sleep(Duration::from_millis(20));
        drop(guard1);

        waiter_a.join().unwrap();
        waiter_b.join().unwrap();

        let recorded = order.lock().unwrap();
        assert_eq!(
            recorded.as_slice(),
            &["waiter-a".to_string(), "waiter-b".to_string()]
        );
    }

    #[test]
    fn test_kill_switch_monitor() {
        let monitor = KillSwitchMonitor::start(false);
        assert!(!monitor.is_escape_triggered());

        // Corner failsafe triggers when actual cursor is (0, 0) and expected is not near origin.
        let corner = monitor.check(Some((500, 500)), Some((0, 0)));
        assert_eq!(
            corner,
            Some(KillSwitchReason::CornerFailsafe { x: 0, y: 0 })
        );

        // No false positive when expected cursor was already near (0, 0).
        assert_eq!(monitor.check(Some((5, 5)), Some((0, 0))), None);

        // Drift > 40px triggers MouseDrift; <= 40px does not.
        assert_eq!(monitor.check(Some((100, 100)), Some((140, 100))), None);
        assert_eq!(
            monitor.check(Some((100, 100)), Some((141, 100))),
            Some(KillSwitchReason::MouseDrift {
                expected: (100, 100),
                actual: (141, 100),
                delta_px: 41,
            })
        );

        // Escape takes precedence.
        monitor.trigger_escape_for_test();
        assert!(monitor.is_escape_triggered());
        assert_eq!(
            monitor.check(Some((100, 100)), Some((100, 100))),
            Some(KillSwitchReason::EscapePressed)
        );
    }

    #[test]
    fn test_classify_consequential_action() {
        assert_eq!(
            classify_consequential_action("Click Checkout Now")
                .unwrap()
                .category,
            SafetyCategory::FinancialTransactions
        );
        assert_eq!(
            classify_consequential_action("Оплатить заказ картой")
                .unwrap()
                .category,
            SafetyCategory::FinancialTransactions
        );
        assert_eq!(
            classify_consequential_action("delete file report.pdf")
                .unwrap()
                .category,
            SafetyCategory::DataModification
        );
        assert_eq!(
            classify_consequential_action("Удалить старые логи")
                .unwrap()
                .category,
            SafetyCategory::DataModification
        );
        assert_eq!(
            classify_consequential_action("send email to team")
                .unwrap()
                .category,
            SafetyCategory::CommunicationTool
        );
        assert_eq!(
            classify_consequential_action("Отправить письмо клиенту")
                .unwrap()
                .category,
            SafetyCategory::CommunicationTool
        );
        assert_eq!(
            classify_consequential_action("create account on portal")
                .unwrap()
                .category,
            SafetyCategory::AccountCreation
        );
        assert_eq!(
            classify_consequential_action("Создать аккаунт")
                .unwrap()
                .category,
            SafetyCategory::AccountCreation
        );
        assert_eq!(
            classify_consequential_action("accept terms and continue")
                .unwrap()
                .category,
            SafetyCategory::LegalTerms
        );
        assert_eq!(
            classify_consequential_action("Принять условия соглашения")
                .unwrap()
                .category,
            SafetyCategory::LegalTerms
        );
        assert_eq!(
            classify_consequential_action("run rm -rf /tmp/test")
                .unwrap()
                .category,
            SafetyCategory::DestructiveShellOrDelete
        );

        // Benign actions must not trigger.
        for benign in [
            "click 5",
            "open calculator",
            "type hello",
            "save draft",
            "open settings",
        ] {
            assert!(
                classify_consequential_action(benign).is_none(),
                "expected None for benign action: {benign}"
            );
        }
    }
}
