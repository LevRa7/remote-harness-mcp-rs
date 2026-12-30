//! Speculative Plan-and-Verify local GUI runner (`gui_agent` `mode = "plan"`).
//!
//! Executes an LLM-authored sequence of semantic desktop steps locally (UIA / OCR /
//! Neural / Win32 focus / hotkeys) with fast post-condition polling on every step.
//! Never invokes any VLM: if a step cannot locate its target or fails its expected
//! post-condition, execution stops immediately and returns `status: "needs_replan"`
//! along with the live UIA snapshot so the caller LLM can replan from that exact point.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::desktop_input;
use crate::policy::NodePolicy;

const MAX_PLAN_STEPS: usize = 25;
const DEFAULT_LOCATE_TIMEOUT_MS: u64 = 3000;
const DEFAULT_VERIFY_TIMEOUT_MS: u64 = 3500;
const POLL_INTERVAL_MS: u64 = 120;

pub fn execute_plan(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let steps = args
        .get("steps")
        .and_then(Value::as_array)
        .ok_or("gui_agent mode='plan' requires a non-empty 'steps' array")?;
    if steps.is_empty() {
        return Err("gui_agent mode='plan' requires at least 1 step".to_string());
    }
    if steps.len() > MAX_PLAN_STEPS {
        return Err(format!(
            "plan has {} steps, maximum is {MAX_PLAN_STEPS}",
            steps.len()
        ));
    }

    let default_window = args.get("window").and_then(Value::as_str);
    let confirm_destructive = args
        .get("confirm_destructive")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let kill_switch_enabled = args
        .get("kill_switch_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let kill_switch = crate::gui_safety::KillSwitchMonitor::start(kill_switch_enabled);
    let mut last_expected_cursor: Option<(i32, i32)> = None;
    let t_plan = Instant::now();
    let mut trace: Vec<Value> = Vec::with_capacity(steps.len());

    for (idx, step) in steps.iter().enumerate() {
        let step_num = idx + 1;
        let t_step = Instant::now();
        if let Some(reason) = kill_switch.check(
            last_expected_cursor,
            crate::gui_safety::physical_cursor_pos(),
        ) {
            return Ok(json!({
                "ok": true,
                "mode": "plan",
                "status": "aborted_by_user",
                "steps_taken": trace.len(),
                "total_ms": t_plan.elapsed().as_millis() as u64,
                "trace": trace,
                "summary": reason.message(),
            }));
        }
        let action = step
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_ascii_lowercase();
        if confirm_destructive && action != "wait" {
            let check_text = format!(
                "{} {} {}",
                step.get("query").and_then(Value::as_str).unwrap_or(""),
                step.get("goal").and_then(Value::as_str).unwrap_or(""),
                step.get("text").and_then(Value::as_str).unwrap_or("")
            );
            if let Some(decision) = crate::gui_safety::classify_consequential_action(&check_text) {
                return Ok(json!({
                    "ok": true,
                    "mode": "plan",
                    "status": "needs_confirmation",
                    "steps_taken": trace.len(),
                    "failed_step": step_num,
                    "safety_category": decision.category.code(),
                    "reason": decision.reason,
                    "proposed_action": step,
                    "trace": trace,
                }));
            }
        }
        let step_window = step
            .get("window")
            .and_then(Value::as_str)
            .or(default_window);
        let locate_timeout_ms = step
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_LOCATE_TIMEOUT_MS)
            .min(15_000);
        let verify_timeout_ms = step
            .get("verify_timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_VERIFY_TIMEOUT_MS)
            .min(15_000);

        let exec_res = match action.as_str() {
            "focus_or_launch" | "focus_window" | "launch" => {
                if policy.read_only {
                    return Err(format!(
                        "read-only mode: gui_agent plan action '{action}' is not allowed"
                    ));
                }
                run_focus_or_launch(step, locate_timeout_ms)
            }
            "click" => {
                if policy.read_only {
                    return Err(
                        "read-only mode: gui_agent plan action 'click' is not allowed".to_string(),
                    );
                }
                run_click_step(policy, step, step_window, locate_timeout_ms)
            }
            "key_press" => {
                if policy.read_only {
                    return Err(
                        "read-only mode: gui_agent plan action 'key_press' is not allowed"
                            .to_string(),
                    );
                }
                let keys = step.get("keys").cloned().unwrap_or_else(|| json!([]));
                desktop_input::desktop_input(
                    policy,
                    &json!({ "action": "key_press", "keys": keys }),
                )
                .map(|r| json!({ "source": "key_press", "detail": r }))
            }
            "type_text" => {
                if policy.read_only {
                    return Err(
                        "read-only mode: gui_agent plan action 'type_text' is not allowed"
                            .to_string(),
                    );
                }
                let text = step.get("text").and_then(Value::as_str).unwrap_or("");
                desktop_input::desktop_input(
                    policy,
                    &json!({ "action": "type_text", "text": text }),
                )
                .map(|r| json!({ "source": "type_text", "detail": r }))
            }
            "wait" => {
                let ms = step
                    .get("ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(300)
                    .min(10_000);
                std::thread::sleep(Duration::from_millis(ms));
                Ok(json!({ "source": "wait", "ms": ms }))
            }
            other => {
                if policy.read_only
                    && matches!(
                        other,
                        "double_click" | "right_click" | "hotkey" | "scroll" | "drag" | "move"
                    )
                {
                    return Err(format!(
                        "read-only mode: gui_agent plan action '{other}' is not allowed"
                    ));
                }
                Err(format!("unsupported plan step action '{other}'"))
            }
        };

        let detail = match exec_res {
            Ok(d) => {
                if action == "click" {
                    last_expected_cursor = crate::gui_safety::physical_cursor_pos();
                }
                d
            }
            Err(reason) => {
                return Ok(build_replan_payload(
                    policy,
                    step_window,
                    step_num,
                    &action,
                    &reason,
                    t_plan.elapsed().as_millis() as u64,
                    trace,
                ));
            }
        };

        // Post-condition verification (fast local polling on UIA / window title / OCR).
        let expect_window = step.get("expect_window").and_then(Value::as_str);
        let expect_uia = step.get("expect_uia").and_then(Value::as_str);
        let expect_ocr = step.get("expect_ocr").and_then(Value::as_str);

        let mut verify_ms = 0u64;
        if expect_window.is_some() || expect_uia.is_some() || expect_ocr.is_some() {
            let t_ver = Instant::now();
            match verify_postcondition(
                policy,
                step_window,
                expect_window,
                expect_uia,
                expect_ocr,
                verify_timeout_ms,
            ) {
                Ok(_) => {
                    verify_ms = t_ver.elapsed().as_millis() as u64;
                }
                Err(reason) => {
                    trace.push(json!({
                        "step": step_num,
                        "action": action,
                        "elapsed_ms": t_step.elapsed().as_millis() as u64,
                        "detail": detail,
                        "verified": false,
                    }));
                    return Ok(build_replan_payload(
                        policy,
                        step_window,
                        step_num,
                        &action,
                        &reason,
                        t_plan.elapsed().as_millis() as u64,
                        trace,
                    ));
                }
            }
        }

        trace.push(json!({
            "step": step_num,
            "action": action,
            "elapsed_ms": t_step.elapsed().as_millis() as u64,
            "verify_ms": verify_ms,
            "detail": detail,
            "verified": true,
        }));
    }

    let total_ms = t_plan.elapsed().as_millis() as u64;
    Ok(json!({
        "ok": true,
        "mode": "plan",
        "status": "completed",
        "steps_taken": trace.len(),
        "total_ms": total_ms,
        "trace": trace,
        "summary": format!("Completed {}-step verified plan in {}ms", trace.len(), total_ms),
    }))
}

fn run_click_step(
    policy: &NodePolicy,
    step: &Value,
    window_hint: Option<&str>,
    timeout_ms: u64,
) -> Result<Value, String> {
    let query = step
        .get("query")
        .or_else(|| step.get("goal"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("click step requires 'query' or 'goal'")?;
    let control_type = step.get("control_type").and_then(Value::as_str);
    let button = step.get("button").and_then(Value::as_str).unwrap_or("left");
    let count = step
        .get("count")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .clamp(1, 3);
    let allow_ocr = step
        .get("allow_ocr")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let allow_neural = step
        .get("allow_neural")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let clean_query = crate::ocr_grounding::strip_leading_action_verb(query);

    loop {
        // Tier 0: UIA fast path with optional control_type filter + on-screen check.
        if let Some((x, y, name, ctype, score)) =
            find_uia_target(policy, window_hint, clean_query, query, control_type)
        {
            let click_res = desktop_input::desktop_input(
                policy,
                &json!({ "action": "click", "x": x, "y": y, "button": button, "count": count }),
            )?;
            return Ok(json!({
                "source": "uia_fast_path",
                "matched_text": name,
                "control_type": ctype,
                "confidence": (score * 100.0).round() / 100.0,
                "coordinates": { "x": x, "y": y },
                "button": button,
                "count": count,
                "click_result": click_res,
            }));
        }

        // Tier 1 (OCR) & optional Tier 1.5 (Neural) only when UIA hasn't matched yet.
        if allow_ocr || allow_neural {
            if let Ok(frame) = crate::media::capture_primary_screen_image() {
                if allow_ocr {
                    if let Ok(Some(m)) =
                        crate::ocr_grounding::locate_via_ocr_in_image(query, &frame)
                    {
                        let click_res = desktop_input::desktop_input(
                            policy,
                            &json!({ "action": "click", "x": m.x, "y": m.y, "button": button, "count": count }),
                        )?;
                        return Ok(json!({
                            "source": "ocr_fast_path",
                            "matched_text": m.text,
                            "confidence": (m.score * 100.0).round() / 100.0,
                            "ocr_ms": m.ocr_ms,
                            "coordinates": { "x": m.x, "y": m.y },
                            "button": button,
                            "count": count,
                            "click_result": click_res,
                        }));
                    }
                }
                if allow_neural {
                    if let Ok(Some(nm)) = crate::neural_grounding::locate_in_image(query, &frame) {
                        let click_res = desktop_input::desktop_input(
                            policy,
                            &json!({ "action": "click", "x": nm.x, "y": nm.y, "button": button, "count": count }),
                        )?;
                        return Ok(json!({
                            "source": "neural_fast_path",
                            "raw_sim": (nm.raw_sim * 1000.0).round() / 1000.0,
                            "margin": (nm.margin * 1000.0).round() / 1000.0,
                            "yolo_ms": nm.yolo_ms,
                            "clip_ms": nm.clip_ms,
                            "coordinates": { "x": nm.x, "y": nm.y },
                            "button": button,
                            "count": count,
                            "click_result": click_res,
                        }));
                    }
                }
            }
        }

        if Instant::now() >= deadline {
            return Err(format!(
                "could not locate target '{query}' (window={window_hint:?}, control_type={control_type:?}) within {timeout_ms}ms"
            ));
        }
        std::thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
    }
}

fn find_uia_target(
    policy: &NodePolicy,
    window_hint: Option<&str>,
    clean_query: &str,
    raw_query: &str,
    control_type: Option<&str>,
) -> Option<(i64, i64, String, String, f64)> {
    let mut args = json!({ "action": "get_tree", "query": clean_query, "max_items": 30 });
    if let Some(w) = window_hint {
        args["window"] = json!(w);
    }
    let elems = desktop_input::desktop_input(policy, &args)
        .ok()
        .and_then(|v| v.get("elements").and_then(Value::as_array).cloned())
        .unwrap_or_default();

    let mut best: Option<(i64, i64, String, String, f64)> = None;
    let q_lower = clean_query.to_lowercase();

    for e in &elems {
        let Some(name) = e.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(x) = e.get("x").and_then(Value::as_i64) else {
            continue;
        };
        let Some(y) = e.get("y").and_then(Value::as_i64) else {
            continue;
        };
        let ctype = e
            .get("control_type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Some(req_ct) = control_type {
            if !ctype.eq_ignore_ascii_case(req_ct) {
                continue;
            }
        }
        let mut s = crate::ocr_grounding::score_grounding_candidate(raw_query, name, x, y, 0, 0);
        // Substring match directly returned by UIA query (e.g. "Write a message..." for "Write a message")
        if s < 0.72 && name.to_lowercase().contains(&q_lower) {
            s = 0.78;
        }
        if s >= 0.72 {
            let replace = match &best {
                None => true,
                Some(b) => s > b.4,
            };
            if replace {
                best = Some((x, y, name.to_string(), ctype, s));
            }
        }
    }
    best
}

fn verify_postcondition(
    policy: &NodePolicy,
    window_hint: Option<&str>,
    expect_window: Option<&str>,
    expect_uia: Option<&str>,
    expect_ocr: Option<&str>,
    timeout_ms: u64,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut last_win = String::new();

    loop {
        let mut ok = true;

        if let Some(ew) = expect_window {
            let ew_l = ew.to_lowercase();
            let tree = desktop_input::desktop_input(
                policy,
                &json!({ "action": "get_tree", "max_items": 5 }),
            )
            .ok();
            let win = tree
                .as_ref()
                .and_then(|v| v.get("window").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            last_win = win.clone();
            if !win.to_lowercase().contains(&ew_l) {
                ok = false;
            }
        }

        if ok {
            if let Some(eu) = expect_uia {
                let mut args = json!({ "action": "get_tree", "query": eu, "max_items": 10 });
                if let Some(w) = window_hint {
                    args["window"] = json!(w);
                }
                let elems = desktop_input::desktop_input(policy, &args)
                    .ok()
                    .and_then(|v| v.get("elements").and_then(Value::as_array).cloned())
                    .unwrap_or_default();
                let visible = elems.iter().any(|e| {
                    e.get("x").and_then(Value::as_i64).is_some()
                        && e.get("y").and_then(Value::as_i64).is_some()
                });
                if !visible {
                    ok = false;
                }
            }
        }

        if ok {
            if let Some(eo) = expect_ocr {
                let matched = crate::media::capture_primary_screen_image()
                    .ok()
                    .and_then(|img| crate::ocr_grounding::locate_via_ocr_in_image(eo, &img).ok())
                    .flatten()
                    .is_some();
                if !matched {
                    ok = false;
                }
            }
        }

        if ok {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "post-condition not met within {timeout_ms}ms (expect_window={expect_window:?}, expect_uia={expect_uia:?}, expect_ocr={expect_ocr:?}, active_window={last_win:?})"
            ));
        }
        std::thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
    }
}

fn build_replan_payload(
    policy: &NodePolicy,
    window_hint: Option<&str>,
    failed_step: usize,
    failed_action: &str,
    reason: &str,
    elapsed_ms: u64,
    trace: Vec<Value>,
) -> Value {
    let mut tree_args = json!({ "action": "get_tree", "max_items": 40 });
    if let Some(w) = window_hint {
        tree_args["window"] = json!(w);
    }
    let snapshot = desktop_input::desktop_input(policy, &tree_args).unwrap_or_else(|_| json!({}));
    json!({
        "ok": false,
        "mode": "plan",
        "status": "needs_replan",
        "failed_step": failed_step,
        "failed_action": failed_action,
        "reason": reason,
        "elapsed_ms": elapsed_ms,
        "trace": trace,
        "screen_state": snapshot,
    })
}

fn run_focus_or_launch(step: &Value, timeout_ms: u64) -> Result<Value, String> {
    let title_sub = step.get("window").and_then(Value::as_str);
    let process_sub = step.get("process").and_then(Value::as_str);
    let command = step.get("command").and_then(Value::as_str);
    let cmd_args: Vec<String> = step
        .get("args")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

    #[cfg(windows)]
    {
        if let Some(title) = win32_focus_matching_window(title_sub, process_sub) {
            return Ok(json!({ "source": "win32_focus", "window": title, "launched": false }));
        }
        if let Some(cmd) = command {
            let mut c = std::process::Command::new(cmd);
            c.args(&cmd_args);
            c.spawn()
                .map_err(|e| format!("failed to launch '{cmd}': {e}"))?;
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            while Instant::now() < deadline {
                if let Some(title) = win32_focus_matching_window(title_sub, process_sub) {
                    return Ok(
                        json!({ "source": "win32_launch_and_focus", "window": title, "launched": true }),
                    );
                }
                std::thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
            }
            return Err(format!(
                "launched '{cmd}' but no window matching title={title_sub:?} process={process_sub:?} appeared within {timeout_ms}ms"
            ));
        }
        Err(format!(
            "no open window matched title={title_sub:?} process={process_sub:?} and no 'command' provided"
        ))
    }

    #[cfg(not(windows))]
    {
        let _ = (title_sub, process_sub, command, cmd_args, timeout_ms);
        Err("focus_or_launch is currently implemented on Windows".to_string())
    }
}

#[cfg(windows)]
fn win32_focus_matching_window(
    title_sub: Option<&str>,
    process_sub: Option<&str>,
) -> Option<String> {
    use std::ffi::{c_void, OsString};
    use std::os::windows::ffi::OsStringExt;

    type Hwnd = isize;
    type Bool = i32;

    #[link(name = "user32")]
    #[allow(clashing_extern_declarations)]
    extern "system" {
        fn EnumWindows(cb: extern "system" fn(Hwnd, isize) -> Bool, lparam: isize) -> Bool;
        fn IsWindowVisible(hwnd: Hwnd) -> Bool;
        fn GetWindowTextLengthW(hwnd: Hwnd) -> i32;
        fn GetWindowTextW(hwnd: Hwnd, buf: *mut u16, max_count: i32) -> i32;
        fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
        fn ShowWindow(hwnd: Hwnd, cmd: i32) -> Bool;
        fn SetForegroundWindow(hwnd: Hwnd) -> Bool;
        fn keybd_event(vk: u8, scan: u8, flags: u32, extra: usize);
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: Bool, pid: u32) -> *mut c_void;
        fn QueryFullProcessImageNameW(
            proc: *mut c_void,
            flags: u32,
            buf: *mut u16,
            size: *mut u32,
        ) -> Bool;
        fn CloseHandle(h: *mut c_void) -> Bool;
    }

    struct SearchCtx {
        title_lower: Option<String>,
        proc_lower: Option<String>,
        found: Option<(Hwnd, String)>,
    }

    extern "system" fn enum_cb(hwnd: Hwnd, lparam: isize) -> Bool {
        unsafe {
            let ctx = &mut *(lparam as *mut SearchCtx);
            if IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return 1;
            }
            let mut buf = vec![0u16; (len + 1) as usize];
            let got = GetWindowTextW(hwnd, buf.as_mut_ptr(), len + 1);
            if got <= 0 {
                return 1;
            }
            let title = OsString::from_wide(&buf[..got as usize])
                .to_string_lossy()
                .to_string();

            if let Some(ref tl) = ctx.title_lower {
                if !title.to_lowercase().contains(tl) {
                    return 1;
                }
            }
            if let Some(ref pl) = ctx.proc_lower {
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, &mut pid);
                let h = OpenProcess(0x1000, 0, pid); // PROCESS_QUERY_LIMITED_INFORMATION
                if h.is_null() {
                    return 1;
                }
                let mut pbuf = vec![0u16; 512];
                let mut plen = pbuf.len() as u32;
                let ok = QueryFullProcessImageNameW(h, 0, pbuf.as_mut_ptr(), &mut plen);
                CloseHandle(h);
                if ok == 0 || plen == 0 {
                    return 1;
                }
                let exe = OsString::from_wide(&pbuf[..plen as usize])
                    .to_string_lossy()
                    .to_lowercase();
                if !exe.contains(pl) {
                    return 1;
                }
            }

            ctx.found = Some((hwnd, title));
            0
        }
    }

    let mut ctx = SearchCtx {
        title_lower: title_sub.map(|s| s.to_lowercase()),
        proc_lower: process_sub.map(|s| s.to_lowercase()),
        found: None,
    };
    if ctx.title_lower.is_none() && ctx.proc_lower.is_none() {
        return None;
    }

    unsafe {
        EnumWindows(enum_cb, (&mut ctx as *mut SearchCtx) as isize);
        if let Some((hwnd, title)) = ctx.found {
            ShowWindow(hwnd, 9); // SW_RESTORE
            keybd_event(0x12, 0, 0, 0); // VK_MENU down
            SetForegroundWindow(hwnd);
            keybd_event(0x12, 0, 2, 0); // VK_MENU up
            return Some(title);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_policy(read_only: bool) -> NodePolicy {
        NodePolicy {
            read_only,
            ..Default::default()
        }
    }

    #[test]
    fn rejects_missing_empty_and_oversized_steps() {
        let policy = test_policy(false);

        let err_missing = execute_plan(&policy, &json!({})).unwrap_err();
        assert!(
            err_missing.contains("steps"),
            "unexpected err: {err_missing}"
        );

        let err_empty = execute_plan(&policy, &json!({ "steps": [] })).unwrap_err();
        assert!(
            err_empty.contains("at least 1 step"),
            "unexpected err: {err_empty}"
        );

        let too_many: Vec<Value> = (0..=MAX_PLAN_STEPS)
            .map(|_| json!({ "action": "wait", "ms": 1 }))
            .collect();
        let err_max = execute_plan(&policy, &json!({ "steps": too_many })).unwrap_err();
        assert!(err_max.contains("maximum"), "unexpected err: {err_max}");
    }

    #[test]
    fn wait_step_completes_cleanly() {
        let policy = test_policy(true);
        let res = execute_plan(
            &policy,
            &json!({ "steps": [{ "action": "wait", "ms": 1 }] }),
        )
        .expect("wait step should succeed even in read_only mode");
        assert_eq!(res.get("ok").and_then(Value::as_bool), Some(true));
        assert_eq!(res.get("status").and_then(Value::as_str), Some("completed"));
        assert_eq!(res.get("steps_taken").and_then(Value::as_u64), Some(1));
    }

    #[test]
    fn read_only_policy_blocks_mutating_actions() {
        let policy = test_policy(true);

        let err_launch = execute_plan(
            &policy,
            &json!({
                "steps": [{ "action": "focus_or_launch", "window": "Notepad", "command": "notepad.exe" }]
            }),
        )
        .unwrap_err();
        assert!(
            err_launch.contains("read-only"),
            "unexpected err: {err_launch}"
        );

        let err_click = execute_plan(
            &policy,
            &json!({ "steps": [{ "action": "click", "query": "OK" }] }),
        )
        .unwrap_err();
        assert!(
            err_click.contains("read-only"),
            "unexpected err: {err_click}"
        );

        let err_type = execute_plan(
            &policy,
            &json!({ "steps": [{ "action": "type_text", "text": "hello" }] }),
        )
        .unwrap_err();
        assert!(err_type.contains("read-only"), "unexpected err: {err_type}");

        let err_key = execute_plan(
            &policy,
            &json!({ "steps": [{ "action": "key_press", "keys": ["enter"] }] }),
        )
        .unwrap_err();
        assert!(err_key.contains("read-only"), "unexpected err: {err_key}");
    }

    #[test]
    fn stop_on_first_failure_returns_needs_replan_with_trace() {
        let policy = test_policy(false);
        let res = execute_plan(
            &policy,
            &json!({
                "steps": [
                    { "action": "wait", "ms": 1 },
                    { "action": "not_a_real_action" },
                    { "action": "wait", "ms": 1 }
                ]
            }),
        )
        .expect("plan failure should return needs_replan payload");
        assert_eq!(res.get("ok").and_then(Value::as_bool), Some(false));
        assert_eq!(
            res.get("status").and_then(Value::as_str),
            Some("needs_replan")
        );
        assert_eq!(res.get("failed_step").and_then(Value::as_u64), Some(2));
        assert_eq!(
            res.get("failed_action").and_then(Value::as_str),
            Some("not_a_real_action")
        );
        assert!(res
            .get("reason")
            .and_then(Value::as_str)
            .is_some_and(|r| r.contains("unsupported")));
        let trace = res
            .get("trace")
            .and_then(Value::as_array)
            .expect("trace array");
        assert_eq!(trace.len(), 1);
    }
}
