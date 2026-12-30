//! Live End-to-End GUI Agent Tests (real Windows desktop, real mouse clicks, real Gemini Live WS).
//!
//! Marked `#[ignore]` so `cargo test` never hijacks the user's mouse in CI or regular runs.
//! Run explicitly with:
//!   cargo test -p rhm-core --test gui_agent_live_e2e -- --ignored --nocapture --test-threads=1

#![cfg(windows)]

use std::path::Path;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

use rhm_core::desktop_input;
use rhm_core::gui_agent::{self, ApiBackendConfig, GuiAgentBackend, GuiAgentConfig};
use rhm_core::policy::NodePolicy;
use serde_json::{json, Value};

const TEST_WIN_TITLE: &str = "RHM GUI Test Calculator";

struct ConfigGuard {
    original: GuiAgentConfig,
}

impl ConfigGuard {
    fn save_current() -> Self {
        Self {
            original: gui_agent::load_config(),
        }
    }
}

impl Drop for ConfigGuard {
    fn drop(&mut self) {
        let _ = gui_agent::save_config(&self.original);
    }
}

/// Spawns a real, visible, TopMost native Win32/WinForms Calculator window for live
/// mouse-click E2E tests and closes it cleanly on Drop.
struct TestCalcGuard {
    child: Child,
}

impl TestCalcGuard {
    fn launch(policy: &NodePolicy) -> Self {
        let ps_script = r#"
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()
$form = New-Object System.Windows.Forms.Form
$form.Text = 'RHM GUI Test Calculator'
$form.Size = New-Object System.Drawing.Size(440, 520)
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class WinTop {
    [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr hWnd, IntPtr hWndInsertAfter, int X, int Y, int cx, int cy, uint uFlags);
}
"@
$form.StartPosition = 'Manual'
$form.Location = New-Object System.Drawing.Point(520, 140)
$form.TopMost = $true
$form.BackColor = [System.Drawing.Color]::FromArgb(24, 28, 36)
$form.KeyPreview = $true

$script:acc = 0.0
$script:cur = '0'
$script:op = ''
$script:fresh = $true

$disp = New-Object System.Windows.Forms.Label
$disp.Text = 'Display: 0'
$disp.Font = New-Object System.Drawing.Font('Segoe UI', 24, [System.Drawing.FontStyle]::Bold)
$disp.ForeColor = [System.Drawing.Color]::White
$disp.BackColor = [System.Drawing.Color]::FromArgb(36, 42, 54)
$disp.TextAlign = 'MiddleRight'
$disp.Location = New-Object System.Drawing.Point(20, 20)
$disp.Size = New-Object System.Drawing.Size(384, 68)
$form.Controls.Add($disp)

$update = {
    $disp.Text = 'Display: ' + $script:cur
}

$reset = {
    $script:acc = 0.0
    $script:cur = '0'
    $script:op = ''
    $script:fresh = $true
    & $update
}

$eval = {
    $rhs = [double]$script:cur
    switch ($script:op) {
        '+' { $script:acc = $script:acc + $rhs }
        '-' { $script:acc = $script:acc - $rhs }
        '*' { $script:acc = $script:acc * $rhs }
        default { $script:acc = $rhs }
    }
    $script:cur = ([string]$script:acc)
    $script:op = ''
    $script:fresh = $true
    & $update
}

$form.Add_KeyDown({
    if ($_.KeyCode -eq 'Escape') { & $reset }
})

$rows = @(
    @('7', '8', '9', '*'),
    @('4', '5', '6', '-'),
    @('1', '2', '3', '+'),
    @('Clear', '0', '=', '')
)

for ($r = 0; $r -lt $rows.Count; $r++) {
    for ($c = 0; $c -lt 4; $c++) {
        $label = $rows[$r][$c]
        if ([string]::IsNullOrEmpty($label)) { continue }
        $btn = New-Object System.Windows.Forms.Button
        $btn.Text = $label
        $btn.Name = 'btn_' + $label
        $btn.Font = New-Object System.Drawing.Font('Segoe UI', 16, [System.Drawing.FontStyle]::Bold)
        $btn.FlatStyle = 'Flat'
        if ($label -eq '=') {
            $btn.BackColor = [System.Drawing.Color]::FromArgb(46, 134, 222)
            $btn.ForeColor = [System.Drawing.Color]::White
            $btn.Size = New-Object System.Drawing.Size(186, 76)
        } elseif ($label -eq 'Clear') {
            $btn.BackColor = [System.Drawing.Color]::FromArgb(200, 68, 68)
            $btn.ForeColor = [System.Drawing.Color]::White
            $btn.Size = New-Object System.Drawing.Size(88, 76)
        } elseif ($label -in @('+','-','*')) {
            $btn.BackColor = [System.Drawing.Color]::FromArgb(72, 84, 108)
            $btn.ForeColor = [System.Drawing.Color]::White
            $btn.Size = New-Object System.Drawing.Size(88, 76)
        } else {
            $btn.BackColor = [System.Drawing.Color]::FromArgb(52, 60, 76)
            $btn.ForeColor = [System.Drawing.Color]::White
            $btn.Size = New-Object System.Drawing.Size(88, 76)
        }
        $btn.Location = New-Object System.Drawing.Point((20 + $c * 98), (108 + $r * 88))
        $cap = $label
        $btn.Add_Click({
            param($s, $e)
            $t = $s.Text
            if ($t -eq 'Clear') {
                & $reset
            } elseif ($t -eq '=') {
                & $eval
            } elseif ($t -in @('+','-','*')) {
                if ($script:op -ne '' -and -not $script:fresh) { & $eval }
                $script:acc = [double]$script:cur
                $script:op = $t
                $script:fresh = $true
            } else {
                if ($script:fresh -or $script:cur -eq '0') {
                    $script:cur = $t
                    $script:fresh = $false
                } else {
                    $script:cur = $script:cur + $t
                }
                & $update
            }
        })
        $form.Controls.Add($btn)
    }
}

$form.Add_Shown({
    $form.TopMost = $false
    $form.TopMost = $true
    [WinTop]::SetWindowPos($form.Handle, [IntPtr](-1), 0, 0, 0, 0, 0x0013) | Out-Null
})
[void]$form.ShowDialog()
"#;

        use base64::Engine as _;
        let utf16: Vec<u8> = ps_script
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&utf16);

        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let child = Command::new("powershell")
            .args(["-NoProfile", "-STA", "-EncodedCommand", &encoded])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("failed to launch WinForms test calculator");

        // Wait until UIA actually sees our calculator's "Display: 0" label
        // (not a fallback foreground window).
        for _ in 0..40 {
            thread::sleep(Duration::from_millis(250));
            if let Ok(v) = desktop_input::desktop_input(
                policy,
                &json!({ "action": "get_tree", "window": TEST_WIN_TITLE, "max_items": 40 }),
            ) {
                let has_display = v
                    .get("elements")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter().any(|e| {
                            e.get("name")
                                .and_then(Value::as_str)
                                .map(|n| n.starts_with("Display:"))
                                .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false);
                if has_display {
                    thread::sleep(Duration::from_millis(300));
                    return Self { child };
                }
            }
        }
        Self { child }
    }
}

impl Drop for TestCalcGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn live_policy() -> NodePolicy {
    NodePolicy {
        allow_desktop_input: true,
        read_only: false,
        ..NodePolicy::default()
    }
}

fn read_calculator_display(policy: &NodePolicy, window: &str) -> Option<String> {
    let tree = desktop_input::desktop_input(
        policy,
        &json!({ "action": "get_tree", "window": window, "max_items": 60 }),
    )
    .ok()?;
    let elems = tree.get("elements").and_then(Value::as_array)?;
    for e in elems {
        let name = e.get("name").and_then(Value::as_str).unwrap_or("");
        if name.starts_with("Display:") {
            return Some(name.to_string());
        }
    }
    None
}

#[test]
#[ignore]
fn live_e2e_fast_native_all_modes_and_safety() {
    let _guard = ConfigGuard::save_current();
    let policy = live_policy();

    let cfg = GuiAgentConfig {
        enabled: true,
        backend: GuiAgentBackend::FastNative,
        confirm_destructive: true,
        kill_switch_enabled: true,
        ..Default::default()
    };
    gui_agent::save_config(&cfg).expect("save fast_native config");

    let _calc = TestCalcGuard::launch(&policy);
    let win = TEST_WIN_TITLE;
    println!("=== [TEST 1] fast_native on window: {win} ===");

    // 1. mode='observe'
    let t0 = Instant::now();
    let obs = gui_agent::tool_gui_agent(
        &policy,
        &json!({ "mode": "observe", "window": win, "goal": "Inspect Calculator UI" }),
    )
    .expect("observe failed");
    let obs_ms = t0.elapsed().as_millis();
    println!(
        "[observe] {obs_ms}ms | status={} | rev={:?} | raw={} | pruned={} | interactive={} | elements={} | screenshot={:?}",
        obs["status"],
        obs["snapshot_rev"],
        obs["raw_count"],
        obs["pruned_count"],
        obs["interactive_count"],
        obs["elements"].as_array().map(|a| a.len()).unwrap_or(0),
        obs["screenshot_path"]
    );
    assert_eq!(obs["ok"], json!(true));
    assert!(obs["snapshot_rev"].as_u64().unwrap_or(0) >= 1);
    if let Some(sp) = obs["screenshot_path"].as_str() {
        assert!(
            Path::new(sp).exists(),
            "observe screenshot should exist: {sp}"
        );
    }

    // Find digit 7 button ref from observe snapshot
    let elems = obs["elements"].as_array().expect("elements array");
    let sample_names: Vec<&str> = elems
        .iter()
        .filter_map(|e| e.get("name").and_then(Value::as_str))
        .take(25)
        .collect();
    println!("[observe] UIA elements: {sample_names:?}");

    let digit_ref = elems
        .iter()
        .find(|e| e.get("name").and_then(Value::as_str) == Some("7"))
        .and_then(|e| {
            e.get("ref_id")
                .or_else(|| e.get("ref"))
                .and_then(Value::as_str)
        })
        .map(ToOwned::to_owned)
        .expect("should find digit 7 ref in Calculator observe snapshot");
    println!("[observe] picked ref for '7': {digit_ref}");

    // 2. mode='locate'
    let t_loc = Instant::now();
    let loc = gui_agent::tool_gui_agent(
        &policy,
        &json!({ "mode": "locate", "window": win, "goal": "7" }),
    )
    .expect("locate failed");
    let loc_ms = t_loc.elapsed().as_millis();
    println!("[locate] {loc_ms}ms | result={loc}");
    assert_eq!(loc["ok"], json!(true));
    let lx = loc["coordinates"]["x"].as_i64().expect("locate x");
    let ly = loc["coordinates"]["y"].as_i64().expect("locate y");

    // 3. mode='zoom'
    let t_zoom = Instant::now();
    let zm = gui_agent::tool_gui_agent(&policy, &json!({ "mode": "zoom", "x": lx, "y": ly }))
        .expect("zoom failed");
    let zoom_ms = t_zoom.elapsed().as_millis();
    println!("[zoom] {zoom_ms}ms | result={zm}");
    assert_eq!(zm["ok"], json!(true));
    if let Some(zp) = zm["screenshot_path"].as_str() {
        assert!(Path::new(zp).exists(), "zoom crop should exist: {zp}");
    }

    // 4. mode='act' via snapshot ref (REAL mouse click on digit 7!)
    let t_act = Instant::now();
    let act = gui_agent::tool_gui_agent(&policy, &json!({ "mode": "act", "ref": digit_ref }))
        .expect("act by ref failed");
    let act_ms = t_act.elapsed().as_millis();
    thread::sleep(Duration::from_millis(200));
    let disp_after_7 = read_calculator_display(&policy, win);
    println!("[act by ref] {act_ms}ms | result={act} | calc_display={disp_after_7:?}");
    assert_eq!(act["ok"], json!(true));
    assert_eq!(act["status"], json!("completed"));
    assert!(
        disp_after_7.as_deref().unwrap_or("").contains('7'),
        "Calculator display should show 7 after clicking ref {digit_ref}, got {disp_after_7:?}"
    );

    // 5. STALE_REF check: take a new observe (bumps snapshot rev), then try clicking old ref
    let obs2 = gui_agent::tool_gui_agent(&policy, &json!({ "mode": "observe", "window": win }))
        .expect("observe #2 failed");
    assert!(obs2["snapshot_rev"].as_u64().unwrap_or(0) > obs["snapshot_rev"].as_u64().unwrap_or(0));
    let stale = gui_agent::tool_gui_agent(&policy, &json!({ "mode": "act", "ref": digit_ref }))
        .expect("stale ref call failed");
    println!("[stale_ref] result={stale}");
    assert_eq!(stale["status"], json!("stale_ref"));
    assert_eq!(stale["error_code"], json!("STALE_REF"));

    // 6. confirm_destructive check
    let blocked = gui_agent::tool_gui_agent(
        &policy,
        &json!({
            "mode": "act",
            "goal": "Оплатить заказ картой",
            "confirm_destructive": true
        }),
    )
    .expect("destructive check failed");
    println!("[confirm_destructive] result={blocked}");
    assert_eq!(blocked["status"], json!("needs_confirmation"));
    assert_eq!(blocked["safety_category"], json!("FINANCIAL_TRANSACTIONS"));

    println!("=== [TEST 1] PASSED ===");
}

#[test]
#[ignore]
fn live_e2e_plan_multi_step_benchmark() {
    let _guard = ConfigGuard::save_current();
    let policy = live_policy();

    let cfg = GuiAgentConfig {
        enabled: true,
        backend: GuiAgentBackend::FastNative,
        confirm_destructive: true,
        kill_switch_enabled: true,
        ..Default::default()
    };
    gui_agent::save_config(&cfg).expect("save fast_native config");

    let _calc = TestCalcGuard::launch(&policy);
    let win = TEST_WIN_TITLE;
    println!("=== [TEST 2] Multi-step plan benchmark on window: {win} ===");

    // 12-step speculative plan:
    // Clear -> 7 * 6 = (verify 42) -> Clear -> 1 2 + 3 4 = (verify 46)
    let steps = json!([
        { "action": "click", "query": "Clear" },
        { "action": "click", "query": "7" },
        { "action": "click", "query": "*" },
        { "action": "click", "query": "6" },
        { "action": "click", "query": "=", "expect_uia": "42" },
        { "action": "click", "query": "Clear" },
        { "action": "click", "query": "1" },
        { "action": "click", "query": "2" },
        { "action": "click", "query": "+" },
        { "action": "click", "query": "3" },
        { "action": "click", "query": "4" },
        { "action": "click", "query": "=", "expect_uia": "46" }
    ]);

    let t0 = Instant::now();
    let res = gui_agent::tool_gui_agent(
        &policy,
        &json!({
            "mode": "plan",
            "window": win,
            "steps": steps,
            "kill_switch_enabled": true
        }),
    )
    .expect("plan execution failed");
    let total_ms = t0.elapsed().as_millis();
    let disp = read_calculator_display(&policy, win);
    let steps_taken = res["steps_taken"].as_u64().unwrap_or(0);
    let avg_ms = if steps_taken > 0 {
        total_ms as f64 / steps_taken as f64
    } else {
        0.0
    };
    println!(
        "[plan] status={} | steps_taken={steps_taken} | total_ms={total_ms}ms | avg={avg_ms:.1}ms/step | final_display={disp:?}",
        res["status"]
    );
    if res["status"] != json!("completed") {
        println!(
            "[plan] full response: {}",
            serde_json::to_string_pretty(&res).unwrap()
        );
    }
    assert_eq!(
        res["status"],
        json!("completed"),
        "plan should complete all 12 steps"
    );
    assert!(
        disp.as_deref().unwrap_or("").contains("46"),
        "expected Calculator display to show 46, got {disp:?}"
    );
    println!("=== [TEST 2] PASSED ===");
}

#[test]
#[ignore]
fn live_e2e_gemini_live_proxy_2048() {
    let _guard = ConfigGuard::save_current();
    let policy = live_policy();

    let model = std::env::var("RHM_LIVE_MODEL")
        .unwrap_or_else(|_| "gemini-3.1-flash-live-preview".to_string());
    let base_url =
        std::env::var("RHM_LIVE_URL").unwrap_or_else(|_| "http://127.0.0.1:2048/v1".to_string());
    let api_key = std::env::var("RHM_LIVE_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
        .or_else(|| gui_agent::load_config().api.api_key)
        .unwrap_or_default();

    let cfg = GuiAgentConfig {
        enabled: true,
        backend: GuiAgentBackend::Api,
        confirm_destructive: true,
        kill_switch_enabled: true,
        api: ApiBackendConfig {
            base_url: base_url.clone(),
            api_key: Some(api_key),
            model: model.clone(),
            orchestrator_endpoint_id: None,
            extra_headers: Default::default(),
        },
        ..Default::default()
    };
    gui_agent::save_config(&cfg).expect("save gemini_live api config");

    let _calc = TestCalcGuard::launch(&policy);
    let win = TEST_WIN_TITLE;
    println!("=== [TEST 3] Gemini Live ({model} @ {base_url}) on window: {win} ===");

    // 3a. Live observe
    let t_obs = Instant::now();
    let obs = gui_agent::tool_gui_agent(
        &policy,
        &json!({
            "mode": "observe",
            "goal": "What window is in the center of the screen and what number is on its Display?"
        }),
    )
    .expect("gemini_live observe failed");
    println!(
        "[live observe] {}ms | backend={} | latency_ms={} | summary={}",
        t_obs.elapsed().as_millis(),
        obs["backend_used"],
        obs["latency_ms"],
        obs["summary"]
    );
    assert_eq!(obs["backend_used"], json!("gemini_live"));

    // 3b. Live multi-step act: watch screen and click buttons with the mouse to compute 8 * 9 = 72!
    let t_act = Instant::now();
    let act = gui_agent::tool_gui_agent(
        &policy,
        &json!({
            "mode": "act",
            "window": win,
            "max_steps": 10,
            "goal": "Using ONLY mouse clicks on the 'RHM GUI Test Calculator' window, calculate 8 multiplied by 9: click button '8', then click button '*', then click button '9', then click button '='. Once the display shows 'Display: 72', call gui_action(action='done', summary='72')."
        }),
    )
    .expect("gemini_live act failed");
    let act_ms = t_act.elapsed().as_millis();
    thread::sleep(Duration::from_millis(300));
    let disp = read_calculator_display(&policy, win);
    println!(
        "[live act] {act_ms}ms | status={} | steps={} | display={disp:?}",
        act["status"], act["steps_taken"]
    );
    println!(
        "[live act] full response:\n{}",
        serde_json::to_string_pretty(&act).unwrap()
    );

    assert_eq!(act["backend_used"], json!("gemini_live"));
    println!("=== [TEST 3] FINISHED (display={disp:?}) ===");
}

fn ps_run(script: &str) -> String {
    use base64::Engine as _;
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let wrapped = format!("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8\n{script}");
    let utf16: Vec<u8> = wrapped
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(&utf16);
    let out = Command::new("powershell")
        .args(["-NoProfile", "-STA", "-EncodedCommand", &encoded])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Err(_) => String::new(),
    }
}

fn focus_process_window(proc_name: &str) -> bool {
    let script = format!(
        r#"
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class WinFocus {{
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);
    [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
    [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint idAttach, uint idAttachTo, bool fAttach);
    [DllImport("user32.dll")] public static extern void keybd_event(byte bVk, byte bScan, uint dwFlags, UIntPtr dwExtraInfo);
}}
"@
$p = Get-Process -Name '{proc_name}' -ErrorAction SilentlyContinue | Where-Object {{ $_.MainWindowHandle -ne 0 }} | Select-Object -First 1
if ($p) {{
    $h = $p.MainWindowHandle
    $fg = [WinFocus]::GetForegroundWindow()
    [uint32]$pidFg = 0
    [uint32]$pidTarget = 0
    $fgTid = [WinFocus]::GetWindowThreadProcessId($fg, [ref]$pidFg)
    $tgtTid = [WinFocus]::GetWindowThreadProcessId($h, [ref]$pidTarget)
    $curTid = [WinFocus]::GetCurrentThreadId()
    [WinFocus]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero)
    [WinFocus]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
    [void][WinFocus]::AttachThreadInput($curTid, $fgTid, $true)
    [void][WinFocus]::AttachThreadInput($curTid, $tgtTid, $true)
    [void][WinFocus]::ShowWindow($h, 3)
    [void][WinFocus]::BringWindowToTop($h)
    [void][WinFocus]::SetForegroundWindow($h)
    [void][WinFocus]::AttachThreadInput($curTid, $tgtTid, $false)
    [void][WinFocus]::AttachThreadInput($curTid, $fgTid, $false)
    Write-Output "OK:$($p.MainWindowTitle)"
}}
"#
    );
    ps_run(&script).starts_with("OK:")
}

fn focus_window_by_title_substring(substr: &str) -> bool {
    let script = format!(
        r#"
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class WinFocusTitle {{
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);
    [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
    [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint idAttach, uint idAttachTo, bool fAttach);
    [DllImport("user32.dll")] public static extern void keybd_event(byte bVk, byte bScan, uint dwFlags, UIntPtr dwExtraInfo);
}}
"@
$p = Get-Process | Where-Object {{ $_.MainWindowHandle -ne 0 -and $_.MainWindowTitle -like '*{substr}*' }} | Select-Object -First 1
if ($p) {{
    $h = $p.MainWindowHandle
    $fg = [WinFocusTitle]::GetForegroundWindow()
    [uint32]$pidFg = 0
    [uint32]$pidTarget = 0
    $fgTid = [WinFocusTitle]::GetWindowThreadProcessId($fg, [ref]$pidFg)
    $tgtTid = [WinFocusTitle]::GetWindowThreadProcessId($h, [ref]$pidTarget)
    $curTid = [WinFocusTitle]::GetCurrentThreadId()
    [WinFocusTitle]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero)
    [WinFocusTitle]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
    [void][WinFocusTitle]::AttachThreadInput($curTid, $fgTid, $true)
    [void][WinFocusTitle]::AttachThreadInput($curTid, $tgtTid, $true)
    [void][WinFocusTitle]::ShowWindow($h, 3)
    [void][WinFocusTitle]::BringWindowToTop($h)
    [void][WinFocusTitle]::SetForegroundWindow($h)
    [void][WinFocusTitle]::AttachThreadInput($curTid, $tgtTid, $false)
    [void][WinFocusTitle]::AttachThreadInput($curTid, $fgTid, $false)
    Write-Output "OK:$($p.MainWindowTitle)"
}}
"#
    );
    ps_run(&script).starts_with("OK:")
}

fn get_foreground_window_title() -> String {
    let script = r#"
Add-Type -TypeDefinition @"
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class WinTitle {
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr hWnd, StringBuilder text, int count);
}
"@
$h = [WinTitle]::GetForegroundWindow()
$sb = New-Object System.Text.StringBuilder 512
[void][WinTitle]::GetWindowText($h, $sb, 512)
Write-Output $sb.ToString()
"#;
    ps_run(script)
}

fn uia_texts_in_foreground(policy: &NodePolicy, max_items: usize) -> Vec<String> {
    let Ok(tree) = desktop_input::desktop_input(
        policy,
        &json!({ "action": "get_tree", "max_items": max_items }),
    ) else {
        return Vec::new();
    };
    tree.get("elements")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|e| e.get("name").and_then(Value::as_str))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
#[ignore]
fn live_e2e_multi_app_windows_browser_telegram() {
    let _guard = ConfigGuard::save_current();
    let policy = live_policy();

    let model = std::env::var("RHM_LIVE_MODEL")
        .unwrap_or_else(|_| "gemini-3.1-flash-live-preview".to_string());
    let base_url =
        std::env::var("RHM_LIVE_URL").unwrap_or_else(|_| "http://127.0.0.1:2048/v1".to_string());
    let api_key = std::env::var("RHM_LIVE_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
        .or_else(|| gui_agent::load_config().api.api_key)
        .unwrap_or_default();

    let cfg = GuiAgentConfig {
        enabled: true,
        backend: GuiAgentBackend::Api,
        confirm_destructive: true,
        kill_switch_enabled: true,
        api: ApiBackendConfig {
            base_url: base_url.clone(),
            api_key: Some(api_key),
            model: model.clone(),
            orchestrator_endpoint_id: None,
            extra_headers: Default::default(),
        },
        ..Default::default()
    };
    gui_agent::save_config(&cfg).expect("save gemini_live api config");

    let suite_t0 = Instant::now();
    println!("=== [MULTI-APP LIVE E2E] Model={model} @ {base_url} ===");

    // -----------------------------------------------------------------------
    // SCENARIO 1: Windows Settings (3-step sidebar navigation)
    // -----------------------------------------------------------------------
    println!("\n--- [SCENARIO 1] Windows Settings ---");
    let _ = ps_run("Start-Process 'ms-settings:system'");
    thread::sleep(Duration::from_millis(2200));
    if !focus_window_by_title_substring("Параметры") {
        let _ = focus_window_by_title_substring("Settings");
    }
    thread::sleep(Duration::from_millis(500));
    println!(
        "[S1 Settings before] fg={:?}",
        get_foreground_window_title()
    );

    let t1 = Instant::now();
    let res1 = gui_agent::tool_gui_agent(
        &policy,
        &json!({
            "mode": "act",
            "max_steps": 8,
            "goal": "In the Windows Settings window ('Параметры' / 'Settings'), perform these 3 UI clicks in order: 1) Click 'Bluetooth и устройства' (or 'Bluetooth & devices') in the left sidebar. 2) Click 'Персонализация' (or 'Personalization') in the left sidebar. 3) Click 'Приложения' (or 'Apps') in the left sidebar. Once the Apps ('Приложения') page is open, call gui_action(action='done', summary='Opened Apps page in Windows Settings')."
        }),
    )
    .expect("scenario 1 failed");
    let ms1 = t1.elapsed().as_millis();
    thread::sleep(Duration::from_millis(300));
    let fg1 = get_foreground_window_title();
    let uia1 = uia_texts_in_foreground(&policy, 80);
    let hit1 = uia1.iter().any(|t| {
        let low = t.to_lowercase();
        low.contains("установленные приложения")
            || low.contains("installed apps")
            || low.contains("приложения по умолчанию")
            || low.contains("default apps")
    });
    println!(
        "[S1 Settings] {ms1}ms | status={} | steps={} | frames={} | verified_apps_page={hit1} | fg={fg1:?}",
        res1["status"], res1["steps_taken"], res1["frames_streamed"]
    );
    println!(
        "[S1 history] {}",
        serde_json::to_string_pretty(&res1["history"]).unwrap()
    );
    let _ = ps_run("Stop-Process -Name SystemSettings -ErrorAction SilentlyContinue");
    thread::sleep(Duration::from_millis(500));

    // -----------------------------------------------------------------------
    // SCENARIO 2: Browser (Google Chrome — isolated window)
    // -----------------------------------------------------------------------
    println!("\n--- [SCENARIO 2] Browser (Google Chrome) ---");
    let chrome_profile = std::env::temp_dir().join("rhm_chrome_e2e_profile");
    let _ = std::fs::create_dir_all(&chrome_profile);
    let profile_str = chrome_profile.display().to_string();
    let launch_chrome = format!(
        "Start-Process 'chrome.exe' -ArgumentList '--user-data-dir={profile_str}','--guest','--new-window','--no-first-run','--no-default-browser-check','--start-maximized','https://example.com'"
    );
    let _ = ps_run(&launch_chrome);
    thread::sleep(Duration::from_millis(3200));
    let _ = focus_window_by_title_substring("Example Domain");
    thread::sleep(Duration::from_millis(500));
    let fg2_before = get_foreground_window_title();
    println!("[S2 Chrome before] fg={fg2_before:?}");

    let t2 = Instant::now();
    let res2 = gui_agent::tool_gui_agent(
        &policy,
        &json!({
            "mode": "act",
            "max_steps": 10,
            "goal": "In the Google Chrome window showing 'Example Domain', perform these steps: 1) Click the link 'Learn more' (or 'More information...') on the page. 2) Once the new page loads, click the browser Back arrow button in the top-left toolbar to go back to Example Domain. 3) Click the address bar at the top, type 'chrome://version' and press Enter. 4) Once the Chrome version page is visible, call gui_action(action='done', summary='Navigated link -> Back -> chrome://version')."
        }),
    )
    .expect("scenario 2 failed");
    let ms2 = t2.elapsed().as_millis();
    thread::sleep(Duration::from_millis(400));
    let fg2_after = get_foreground_window_title();
    let hit2 = {
        let low = fg2_after.to_lowercase();
        low.contains("version") || low.contains("верс")
    };
    println!(
        "[S2 Chrome] {ms2}ms | status={} | steps={} | frames={} | verified_version_page={hit2} | fg_after={fg2_after:?}",
        res2["status"], res2["steps_taken"], res2["frames_streamed"]
    );
    println!(
        "[S2 history] {}",
        serde_json::to_string_pretty(&res2["history"]).unwrap()
    );
    // Close only the dedicated test Chrome window
    let _ = desktop_input::desktop_input(
        &policy,
        &json!({ "action": "key_press", "keys": ["ctrl", "w"] }),
    );
    thread::sleep(Duration::from_millis(500));

    // -----------------------------------------------------------------------
    // SCENARIO 3: Telegram Desktop (read-only Settings -> Chat Settings)
    // -----------------------------------------------------------------------
    println!("\n--- [SCENARIO 3] Telegram Desktop ---");
    let tg_focused = focus_process_window("Telegram");
    thread::sleep(Duration::from_millis(600));
    println!(
        "[S3 Telegram focused={tg_focused}] fg={:?}",
        get_foreground_window_title()
    );

    if tg_focused {
        let t3 = Instant::now();
        let res3 = gui_agent::tool_gui_agent(
            &policy,
            &json!({
                "mode": "act",
                "max_steps": 8,
                "goal": "In the Telegram Desktop window, perform ONLY these read-only navigation clicks (do NOT click any chat message input or send any message): 1) Click the hamburger menu button (three horizontal lines) in the top-left corner of Telegram. 2) Click 'Настройки' (or 'Settings') in the side menu. 3) Inside Settings, click 'Настройки чатов' (or 'Chat Settings'). 4) Once the Chat Settings ('Настройки чатов') panel is visible, call gui_action(action='done', summary='Opened Telegram Settings -> Chat Settings')."
            }),
        )
        .expect("scenario 3 failed");
        let ms3 = t3.elapsed().as_millis();
        thread::sleep(Duration::from_millis(400));

        // Verify via quick Live observe whether Chat Settings is open
        let obs3 = gui_agent::tool_gui_agent(
            &policy,
            &json!({
                "mode": "observe",
                "goal": "Is the Telegram Settings / Chat Settings ('Настройки чатов') modal currently open on screen? Answer YES or NO and name the visible panel title."
            }),
        )
        .ok();
        let obs3_summary = obs3
            .as_ref()
            .and_then(|v| v["summary"].as_str())
            .unwrap_or("<observe failed>");
        let hit3 = obs3_summary.to_uppercase().contains("YES");
        println!(
            "[S3 Telegram] {ms3}ms | status={} | steps={} | frames={} | verified_chat_settings={hit3} | observe={obs3_summary:?}",
            res3["status"], res3["steps_taken"], res3["frames_streamed"]
        );
        println!(
            "[S3 history] {}",
            serde_json::to_string_pretty(&res3["history"]).unwrap()
        );

        // Close Telegram Settings modal cleanly (Esc x3)
        for _ in 0..3 {
            let _ = desktop_input::desktop_input(
                &policy,
                &json!({ "action": "key_press", "keys": ["escape"] }),
            );
            thread::sleep(Duration::from_millis(150));
        }
    } else {
        println!("[S3 Telegram] SKIPPED (Telegram window not found)");
    }

    println!(
        "\n=== [MULTI-APP LIVE E2E] TOTAL SUITE TIME: {}ms ===",
        suite_t0.elapsed().as_millis()
    );
}

#[test]
#[ignore]
fn live_e2e_custom_goal_from_env() {
    let _guard = ConfigGuard::save_current();
    let policy = live_policy();

    let goal = std::env::var("RHM_LIVE_GOAL")
        .expect("set RHM_LIVE_GOAL env var to run live_e2e_custom_goal_from_env");
    let max_steps: u32 = std::env::var("RHM_LIVE_MAX_STEPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(12);
    let model = std::env::var("RHM_LIVE_MODEL")
        .unwrap_or_else(|_| "gemini-3.1-flash-live-preview".to_string());
    let base_url =
        std::env::var("RHM_LIVE_URL").unwrap_or_else(|_| "http://127.0.0.1:2048/v1".to_string());
    let api_key = std::env::var("RHM_LIVE_KEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
        .or_else(|| gui_agent::load_config().api.api_key)
        .unwrap_or_default();

    let cfg = GuiAgentConfig {
        enabled: true,
        backend: GuiAgentBackend::Api,
        confirm_destructive: true,
        kill_switch_enabled: true,
        api: ApiBackendConfig {
            base_url: base_url.clone(),
            api_key: Some(api_key),
            model: model.clone(),
            orchestrator_endpoint_id: None,
            extra_headers: Default::default(),
        },
        ..Default::default()
    };
    gui_agent::save_config(&cfg).expect("save gemini_live api config");

    println!("=== [CUSTOM LIVE DEMO] Model={model} @ {base_url} ===");
    println!("[goal] {goal}");
    let t0 = Instant::now();
    let res = gui_agent::tool_gui_agent(
        &policy,
        &json!({
            "mode": "act",
            "max_steps": max_steps,
            "goal": goal,
        }),
    )
    .expect("custom live demo failed");
    let elapsed_ms = t0.elapsed().as_millis();
    let fg = get_foreground_window_title();
    println!(
        "[demo] {elapsed_ms}ms | status={} | steps={} | frames={} | fg={fg:?}",
        res["status"], res["steps_taken"], res["frames_streamed"]
    );
    println!(
        "[demo response]\n{}",
        serde_json::to_string_pretty(&res).unwrap()
    );
}
