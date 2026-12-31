use rhm_core::policy::NodePolicy;
use serde_json::{json, Value};
use std::process::Command;
use std::time::{Duration, Instant};

fn main() {
    let policy = NodePolicy::default();

    println!("=== 1. DXGI ScreenStreamCapturer Benchmark ===");
    let mut cap = rhm_core::screen_stream::ScreenStreamCapturer::new();
    let mut times = Vec::new();
    let mut backends = Vec::new();
    let mut unchanged_count = 0usize;
    for i in 0..15 {
        let t = Instant::now();
        match cap.capture() {
            Ok(frame) => {
                let ms = t.elapsed().as_millis();
                times.push(ms);
                if backends.is_empty() || backends.last() != Some(&frame.backend) {
                    backends.push(frame.backend);
                }
                if frame.unchanged {
                    unchanged_count += 1;
                }
                if i < 3 {
                    println!(
                        "  frame #{i}: {}x{} backend={} unchanged={} dirty_rects={} elapsed={}ms",
                        frame.image.width(),
                        frame.image.height(),
                        frame.backend,
                        frame.unchanged,
                        frame.dirty_rects_count,
                        ms
                    );
                }
            }
            Err(e) => {
                println!("  frame #{i} ERROR: {e}");
            }
        }
        std::thread::sleep(Duration::from_millis(16));
    }
    if !times.is_empty() {
        let avg = times.iter().sum::<u128>() as f64 / times.len() as f64;
        let steady_avg = if times.len() > 2 {
            times[2..].iter().sum::<u128>() as f64 / (times.len() - 2) as f64
        } else {
            avg
        };
        println!(
            "  summary: backends={backends:?} avg={avg:.1}ms steady_avg={steady_avg:.1}ms unchanged={unchanged_count}/{}",
            times.len()
        );
    }

    println!("\n=== 2. HUD Overlay (gui_annotate) Benchmark ===");
    let t = Instant::now();
    let show_res = rhm_core::gui_hud_overlay::tool_gui_annotate(
        &policy,
        &json!({
            "op": "step",
            "x": 200,
            "y": 200,
            "radius": 28,
            "label": "Live Bench HUD",
            "color": "#00E5FF",
            "ttl_ms": 2000
        }),
    );
    println!(
        "  gui_annotate(step): {}ms -> {}",
        t.elapsed().as_millis(),
        format_result(&show_res)
    );
    std::thread::sleep(Duration::from_millis(60));
    let t_clr = Instant::now();
    let clr_res = rhm_core::gui_hud_overlay::tool_gui_annotate(&policy, &json!({ "op": "clear" }));
    println!(
        "  gui_annotate(clear): {}ms -> {}",
        t_clr.elapsed().as_millis(),
        format_result(&clr_res)
    );

    println!("\n=== 3. Gemini Live Config Check & Startup Probe ===");
    let t_probe = Instant::now();
    rhm_core::gui_agent::probe_live_on_startup_if_needed();
    println!(
        "  probe_live_on_startup_if_needed: {}ms",
        t_probe.elapsed().as_millis()
    );
    let snap = rhm_core::gui_agent::snapshot();
    println!(
        "  enabled={} active={} live_tool_active={} backend={:?} model={} base_url={} proto={}",
        snap.enabled,
        snap.active,
        snap.live_tool_active,
        snap.backend,
        snap.api.model,
        snap.api.base_url,
        snap.api.detected_protocol
    );
    if !snap.active {
        eprintln!("GUI agent is not active in config; aborting live benchmark.");
        std::process::exit(1);
    }

    println!("\n=== 4a. Gemini Live COLD observe ===");
    let t = Instant::now();
    let obs1 = rhm_core::gui_agent::tool_gui_live_navigate(
        &policy,
        &json!({
            "mode": "observe",
            "goal": "Name the currently focused window or desktop state in one short sentence."
        }),
    );
    println!(
        "  wall={}ms -> {}",
        t.elapsed().as_millis(),
        format_result(&obs1)
    );

    println!("\n=== 4b. Gemini Live WARM observe (expect session_reused=true) ===");
    let t = Instant::now();
    let obs2 = rhm_core::gui_agent::tool_gui_live_navigate(
        &policy,
        &json!({
            "mode": "observe",
            "goal": "Is the Windows taskbar visible at the bottom of the screen? Answer yes or no."
        }),
    );
    println!(
        "  wall={}ms -> {}",
        t.elapsed().as_millis(),
        format_result(&obs2)
    );

    println!("\n=== 4c. Gemini Live WARM locate ===");
    let t = Instant::now();
    let loc = rhm_core::gui_agent::tool_gui_live_navigate(
        &policy,
        &json!({
            "mode": "locate",
            "goal": "Windows Start button on the taskbar"
        }),
    );
    println!(
        "  wall={}ms -> {}",
        t.elapsed().as_millis(),
        format_result(&loc)
    );

    println!("\n=== 4d. Gemini Live Multi-Step ACT (Notepad) + Background PrintWindow ===");
    let mut child = Command::new("notepad.exe")
        .spawn()
        .expect("failed to launch notepad.exe");
    std::thread::sleep(Duration::from_millis(800));

    let t_bg = Instant::now();
    let bg_cap = rhm_core::background_input::capture_window_image("Notepad");
    match bg_cap {
        Ok(res) => println!(
            "  PrintWindow('Notepad'): {}ms -> {}x{} title='{}'",
            t_bg.elapsed().as_millis(),
            res.image.width(),
            res.image.height(),
            res.title
        ),
        Err(e) => println!("  PrintWindow('Notepad') fallback/err: {e}"),
    }

    let t_bg_act = Instant::now();
    let bg_act = rhm_core::background_input::execute_background_action(
        rhm_core::background_input::BackgroundActionRequest {
            window: "Notepad".to_string(),
            op: rhm_core::background_input::BackgroundOp::TypeText {
                text: "BG ".to_string(),
            },
            allow_brief_focus: false,
            cdp_port: None,
        },
    );
    match bg_act {
        Ok(res) => println!(
            "  Background TypeText('Notepad'): {}ms -> ok={} layer={} detail='{}'",
            t_bg_act.elapsed().as_millis(),
            res.ok,
            res.execution_layer,
            res.detail
        ),
        Err(e) => println!("  Background TypeText('Notepad') err: {e}"),
    }

    let t_act = Instant::now();
    let act = rhm_core::gui_agent::tool_gui_live_navigate(
        &policy,
        &json!({
            "mode": "act",
            "window": "Notepad",
            "max_steps": 5,
            "confirm_destructive": false,
            "goal": "Click inside the Notepad text area if needed, type 'Skydive Live OK', then immediately call done."
        }),
    );
    println!(
        "  act wall={}ms -> {}",
        t_act.elapsed().as_millis(),
        format_result(&act)
    );

    let _ = child.kill();
    let _ = child.wait();
    println!("\n=== Benchmark Complete ===");
}

fn format_result(res: &Result<Value, String>) -> String {
    match res {
        Ok(v) => serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string()),
        Err(e) => format!("ERROR: {e}"),
    }
}
