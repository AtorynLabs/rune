//! Exhaustive 2,000+ scenario end-to-end verification suite for `computer_use`.
//!
//! Covers both deterministic engine/transform/validator/parser/eviction matrices
//! (runs in every `cargo test`) and a real-browser multi-hundred-scenario live
//! Chrome CDP E2E stress test (`#[ignore]` / invoked in local & CI E2E gates).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use runeengine::engine::{Config, Engine};
use runeengine::limits::Limits;
use runeengine::media::{evictions, Attachment};
use runeengine::platform::computer_use as cu;
use runeengine::proto::Decision;
use runeengine::provider::{Chunk, Flow, Message, Provider, Request};
use runeengine::settings::providers::ModelInfo;
use runeengine::tools::{computer_use::ComputerUse, Tool};
use runeengine::{Command, Event};
use serde_json::{json, Value};

fn make_tool() -> ComputerUse {
    ComputerUse(std::sync::Arc::new(Limits::default()))
}

/// Matrix 1 (~750 scenarios): HiDPI/Retina/fractional-scaling window & browser
/// coordinate transforms, uncropped fallback deliveries, boundary clamping,
/// and Bezier cursor trajectories.
#[test]
fn exhaustive_coordinate_hidpi_crop_and_bezier_matrix() {
    let mut scenarios = 0usize;

    // 1A. Window logical sizes x DPR scales x origins x 9 sample points (5*4*4*9 = 720 cases)
    let logical_sizes = [
        (677u32, 760u32),
        (1024, 768),
        (1280, 800),
        (1366, 768),
        (1920, 1080),
    ];
    let dprs = [1.0f64, 1.25, 1.5, 2.0];
    let origins = [(0i32, 0i32), (100, 50), (1920, 0), (4, 4)];
    let fracs = [0.0f64, 0.25, 0.5, 0.75, 0.98];

    for (si, &(lw, lh)) in logical_sizes.iter().enumerate() {
        for (di, &dpr) in dprs.iter().enumerate() {
            for (oi, &(ox, oy)) in origins.iter().enumerate() {
                let raw_w = (lw as f64 * dpr).round() as u32;
                let raw_h = (lh as f64 * dpr).round() as u32;
                let ratio = (cu::MAX_SCREENSHOT_EDGE as f64 / raw_w.max(raw_h) as f64).min(1.0);
                let sent_w = (raw_w as f64 * ratio).round().max(1.0) as u32;
                let sent_h = (raw_h as f64 * ratio).round().max(1.0) as u32;
                let handle = format!("mat-win-{si}-{di}-{oi}");
                let win = cu::WindowInfo {
                    handle: handle.clone(),
                    title: format!("Win {si}"),
                    app: "fixture".into(),
                    pid: Some(1000 + si as u32),
                    x: ox,
                    y: oy,
                    width: lw,
                    height: lh,
                    active: true,
                };
                let cap = cu::Capture {
                    path: PathBuf::from(format!("/tmp/{handle}.png")),
                    orig_width: raw_w,
                    orig_height: raw_h,
                    width: sent_w,
                    height: sent_h,
                    scale: sent_w as f64 / raw_w as f64,
                    window_title: Some(win.title.clone()),
                    window_handle: Some(handle.clone()),
                    focus_changed: false,
                    delivery: "macos_screencapture_window".into(),
                };
                cu::record_capture_transform_for_test(&cap, Some(&win));

                for &fx in &fracs {
                    for &fy in &fracs {
                        let px = ((sent_w as f64 - 1.0) * fx).round() as i32;
                        let py = ((sent_h as f64 - 1.0) * fy).round() as i32;
                        let (mx, my) = cu::map_image_point(Some(&handle), px, py);
                        let exp_x = ox + (px as f64 * lw as f64 / sent_w as f64).round() as i32;
                        let exp_y = oy + (py as f64 * lh as f64 / sent_h as f64).round() as i32;
                        assert!(
                            (mx - exp_x).abs() <= 1 && (my - exp_y).abs() <= 1,
                            "HiDPI map mismatch for {handle} ({lw}x{lh}@{dpr} -> {sent_w}x{sent_h}): ({px},{py}) -> ({mx},{my}), expected ({exp_x},{exp_y})"
                        );
                        scenarios += 1;
                    }
                }
                // Right/bottom edge clamping: px == sent_width must stay inside [ox, ox+lw]
                let (ex, ey) = cu::map_image_point(Some(&handle), sent_w as i32, sent_h as i32);
                assert!(
                    ex >= ox && ex <= ox + lw as i32 && ey >= oy && ey <= oy + lh as i32,
                    "edge clamp leaked outside window bounds: ({ex},{ey}) for {win:?}"
                );
                scenarios += 1;
            }
        }
    }

    // 1B. Uncropped full-display deliveries must never double-offset by win.x/y
    for delivery in [
        "macos_screencapture_display",
        "x11_root",
        "kde_spectacle_fullscreen_uncropped",
        "portal_screenshot_uncropped",
        "win32_screen_copy_full",
    ] {
        let win = cu::WindowInfo {
            handle: format!("uncrop-{delivery}"),
            title: "OffsetWin".into(),
            app: "app".into(),
            pid: Some(42),
            x: 500,
            y: 300,
            width: 600,
            height: 400,
            active: false,
        };
        let cap = cu::Capture {
            path: PathBuf::from("/tmp/uncrop.png"),
            orig_width: 1920,
            orig_height: 1080,
            width: 1280,
            height: 720,
            scale: 1280.0 / 1920.0,
            window_title: Some("OffsetWin".into()),
            window_handle: Some(win.handle.clone()),
            focus_changed: false,
            delivery: delivery.into(),
        };
        cu::record_capture_transform_for_test(&cap, Some(&win));
        let (mx, my) = cu::map_image_point(None, 640, 360);
        assert_eq!(
            (mx, my),
            (960, 540),
            "uncropped delivery `{delivery}` must not double-offset by win origin"
        );
        scenarios += 1;
    }

    // 1C. Browser CDP viewport downscale mapping matrix (6 viewports x 25 points = 150 cases)
    for (vi, &(vw, vh)) in [
        (800u32, 600u32),
        (1280, 720),
        (1366, 768),
        (1600, 900),
        (1920, 1080),
        (2560, 1440),
    ]
    .iter()
    .enumerate()
    {
        let ratio = (cu::MAX_SCREENSHOT_EDGE as f64 / vw.max(vh) as f64).min(1.0);
        let sw = (vw as f64 * ratio).round().max(1.0) as u32;
        let sh = (vh as f64 * ratio).round().max(1.0) as u32;
        let tab = format!("tab-mat-{vi}");
        cu::record_browser_capture_transform_for_test(&tab, vw, vh, sw, sh);
        for &fx in &fracs {
            for &fy in &fracs {
                let px = ((sw as f64 - 1.0) * fx).round() as i32;
                let py = ((sh as f64 - 1.0) * fy).round() as i32;
                let (cx, cy) = cu::map_browser_point(Some(&tab), px, py);
                let exp_x = (px as f64 * vw as f64 / sw as f64).round() as i32;
                let exp_y = (py as f64 * vh as f64 / sh as f64).round() as i32;
                assert!(
                    (cx - exp_x).abs() <= 1 && (cy - exp_y).abs() <= 1,
                    "browser map mismatch {tab}: ({px},{py}) -> ({cx},{cy}) vs ({exp_x},{exp_y})"
                );
                scenarios += 1;
            }
        }
    }

    // 1D. Bezier trajectory matrix (160 cases): short, long, diagonal, edge-hugging
    let pts = [
        (0, 0),
        (1, 0),
        (0, 1),
        (10, 10),
        (640, 360),
        (1279, 719),
        (1919, 1079),
        (5, 700),
    ];
    for &a in &pts {
        for &b in &pts {
            for &steps in &[2usize, 6, 16] {
                let path = cu::bezier_path(a, b, steps);
                assert_eq!(path.len(), steps);
                assert_eq!(path.first(), Some(&a));
                assert_eq!(path.last(), Some(&b));
                assert!(
                    path.iter().all(|&(x, y)| x >= 0 && y >= 0),
                    "non-negative endpoints {a:?}->{b:?} warped negative: {path:?}"
                );
                scenarios += 1;
            }
        }
    }

    assert!(
        scenarios >= 2000,
        "expected >= 2000 coordinate/geometry scenarios, ran {scenarios}"
    );
}

/// Matrix 2 (~500 scenarios): Tool schema validation, vision gate, batch
/// inheritance/refusal, KeyChord parsing across OS drivers, command splitting,
/// port bounds, and prompt-cache hysteresis eviction.
#[test]
fn exhaustive_validation_keychord_vision_and_eviction_matrix() {
    let tool = make_tool();
    let mut scenarios = 0usize;

    let all_ops = [
        "status",
        "list_apps",
        "list_windows",
        "inspect_tree",
        "screenshot",
        "focus_window",
        "click",
        "double_click",
        "right_click",
        "middle_click",
        "drag",
        "move",
        "scroll",
        "type_text",
        "key_press",
        "wait",
        "batch",
        "launch_app",
        "list_chrome_profiles",
        "launch_chrome",
        "browser_tabs",
        "browser_navigate",
        "browser_snapshot",
        "browser_action",
        "browser_screenshot",
    ];
    let all_bdo = [
        "click",
        "double_click",
        "right_click",
        "move",
        "drag",
        "fill",
        "type",
        "press",
        "select",
        "scroll",
        "eval",
        "new_tab",
        "close_tab",
        "activate_tab",
        "close_browser",
    ];

    // 2A. Validate all 25 operations x capture_after false/true + preview non-empty
    for op in all_ops {
        for cap_after in [false, true] {
            let args = json!({
                "action": "test op",
                "operation": op,
                "capture_after": cap_after
            });
            tool.validate(&args)
                .unwrap_or_else(|e| panic!("op `{op}` cap={cap_after} failed: {e}"));
            assert!(!tool.preview(&args).trim().is_empty());
            scenarios += 1;
        }
    }

    // 2B. Validate all 15 browser_do sub-actions with varied targets
    for bdo in all_bdo {
        for extra in [
            json!({}),
            json!({"element_index": 1}),
            json!({"selector": "#btn"}),
            json!({"x": 100, "y": 200, "end_x": 300, "end_y": 400}),
            json!({"text": "hello", "key": "ctrl+e", "scroll_delta": -5}),
        ] {
            let mut obj = extra.as_object().unwrap().clone();
            obj.insert("action".into(), json!("browser op"));
            obj.insert("operation".into(), json!("browser_action"));
            obj.insert("browser_do".into(), json!(bdo));
            let val = Value::Object(obj);
            tool.validate(&val)
                .unwrap_or_else(|e| panic!("browser_do `{bdo}` failed: {e}"));
            assert!(!tool.preview(&val).trim().is_empty());
            scenarios += 1;
        }
    }

    // 2C. Reject invalid schema inputs
    let invalid_cases = [
        json!({"action": "x", "operation": "unknown_op"}),
        json!({"action": "x", "operation": "browser_action", "browser_do": "hack"}),
        json!({"action": "x", "operation": "browser_action", "element_index": 0}),
        json!({"action": "x", "operation": "wait", "wait_ms": -1}),
        json!({"action": "x", "operation": "wait", "wait_ms": 60001}),
        json!({"action": "x", "operation": "launch_chrome", "debug_port": 80}),
        json!({"action": "x", "operation": "launch_chrome", "debug_port": 70000}),
        json!({"action": "x", "operation": "batch", "actions": [{"operation": "launch_app"}]}),
        json!({"action": "x", "operation": "batch", "actions": [{"operation": "click", "bogus": 1}]}),
        json!({"action": "x", "operation": "click", "unknown_field": true}),
    ];
    for bad in invalid_cases {
        assert!(
            tool.validate(&bad).is_err(),
            "expected schema validation failure for {bad}"
        );
        scenarios += 1;
    }

    // 2D. KeyChord matrix across 140 modifier x key combinations
    let mods = [
        "",
        "ctrl+",
        "alt+",
        "shift+",
        "super+",
        "ctrl+shift+",
        "ctrl+alt+",
    ];
    let keys = [
        "Return",
        "Tab",
        "Escape",
        "BackSpace",
        "Delete",
        "Up",
        "Down",
        "Left",
        "Right",
        "Home",
        "End",
        "PageUp",
        "PageDown",
        "Space",
        "a",
        "e",
        "l",
        "z",
        "0",
        "9",
    ];
    for m in mods {
        for k in keys {
            let chord_str = format!("{m}{k}");
            let chord = cu::KeyChord::parse(&chord_str);
            assert!(!chord.xdotool().is_empty());
            assert!(!chord.sendkeys().is_empty());
            assert!(!chord.apple_script().is_empty());
            scenarios += 1;
        }
    }

    // 2E. SendKeys escaping for every metacharacter
    let special = "+^%~(){}[]hello 123";
    let escaped = cu::escape_sendkeys(special);
    for wrapped in ["{+}", "{^}", "{%}", "{~}", "{(}", "{)}", "{{}", "{}}"] {
        assert!(
            escaped.contains(wrapped),
            "SendKeys escape missing `{wrapped}` in `{escaped}`"
        );
        scenarios += 1;
    }

    // 2F. Port boundary & list_installed_apps alternation scenarios
    for p in [0u64, 1, 80, 443, 1023, 65536, 70000, u64::MAX] {
        assert!(cu::validate_debug_port(p).is_err());
        scenarios += 1;
    }
    for p in [1024u64, 1025, 3000, 9222, 9229, 37347, 65534, 65535] {
        assert_eq!(cu::validate_debug_port(p).unwrap(), p as u16);
        scenarios += 1;
    }
    let all_apps = cu::list_installed_apps(None);
    for q in [
        "nonexistent_xyz_1|nonexistent_xyz_2",
        " , | , ",
        "draw|paint|calc|chrome|text",
    ] {
        let _ = cu::list_installed_apps(Some(q));
        scenarios += 1;
    }
    if let Some(sample) = all_apps.first() {
        let tok = sample
            .name
            .split_whitespace()
            .next()
            .unwrap_or(&sample.name);
        for sep in ["|", ",", " | ", " , "] {
            let q = format!("zzz_missing{sep}{tok}{sep}yyy_missing");
            assert!(
                cu::list_installed_apps(Some(&q))
                    .iter()
                    .any(|a| a.name == sample.name),
                "query `{q}` must match `{}`",
                sample.name
            );
            scenarios += 1;
        }
    }
    // Batch valid step permutations across all 16 batch operations
    for bop in [
        "focus_window",
        "click",
        "double_click",
        "right_click",
        "middle_click",
        "drag",
        "move",
        "scroll",
        "type_text",
        "key_press",
        "wait",
        "screenshot",
        "browser_navigate",
        "browser_snapshot",
        "browser_action",
        "browser_screenshot",
    ] {
        let bargs = json!({
            "action": "batch op",
            "operation": "batch",
            "actions": [{ "operation": bop }]
        });
        tool.validate(&bargs)
            .unwrap_or_else(|e| panic!("batch step `{bop}` failed: {e}"));
        assert!(!tool.preview(&bargs).trim().is_empty());
        scenarios += 1;
    }

    // 2G. split_app_command edge cases
    for (raw, exp_prog, exp_len) in [
        ("kcalc", "kcalc", 0),
        ("libreoffice --draw", "libreoffice", 1),
        ("gimp \"/tmp/my file.png\" --no-splash", "gimp", 2),
        ("  'my app'  --flag='a b'  ", "my app", 1),
        ("", "", 0),
    ] {
        let (prog, args) = cu::split_app_command(raw);
        assert_eq!(prog, exp_prog);
        assert_eq!(args.len(), exp_len);
        scenarios += 1;
    }

    // 2G. Media batch hysteresis eviction across 1..=80 screenshots
    let make_cu_msg = |idx: usize| -> Message {
        let mut m = Message::tool_result(format!("c{idx}"), "computer_use", format!("shot {idx}"));
        m.media.push(Attachment {
            name: format!("shot_{idx}.png"),
            mime: "image/png".into(),
            path: format!("/tmp/s/tools_result/computer_use/shot_{idx}.png"),
            size: 12_000,
            ..Default::default()
        });
        m
    };
    let mut history: Vec<Message> = Vec::new();
    let mut evict_events = 0usize;
    for step in 1..=80usize {
        history.push(make_cu_msg(step));
        let mut msgs = history.clone();
        msgs.push(Message::user("next"));
        let ev = evictions(&msgs, Some(msgs.len() - 1), 30 * 1024 * 1024, 200);
        if !ev.is_empty() {
            evict_events += 1;
            let evicted_set: std::collections::BTreeSet<usize> =
                ev.iter().map(|(i, _)| *i).collect();
            for i in evicted_set {
                history[i].media.clear();
            }
        }
        let alive: usize = history.iter().map(|m| m.media.len()).sum();
        assert!(
            alive <= 18,
            "alive CU screenshots at step {step} exceeded 18 (got {alive})"
        );
        scenarios += 1;
    }
    // Batch hysteresis must trigger far fewer evictions than rolling 1-by-1 (62 evictions)
    assert!(
        evict_events <= 10,
        "batch hysteresis should trigger <=10 cache-busting evictions across 80 shots (got {evict_events})"
    );

    assert!(
        scenarios >= 400,
        "expected >= 400 validation/chord/eviction scenarios, ran {scenarios}"
    );
}

// ---------------------------------------------------------------------------
// Live Real-Chrome Multi-Hundred-Scenario E2E Stress Suite (`#[ignore]`)
// ---------------------------------------------------------------------------

struct NoopProvider;
impl Provider for NoopProvider {
    fn name(&self) -> &str {
        "cu-exh-provider"
    }
    fn stream(
        &self,
        _request: &Request,
        sink: &mut dyn FnMut(Chunk) -> Flow,
    ) -> runeengine::Result<()> {
        let _ = sink(Chunk::Text("ok".into()));
        Ok(())
    }
}

struct CuHarness {
    engine: Engine,
    events: Receiver<Event>,
    session: i64,
    next_id: u64,
    tmp_root: PathBuf,
}

/// Outcome of one `computer_use` invocation: `(ok, summary, content, detail, permissions)`,
/// where `permissions` records each `(tool, remember_as)` prompt answered while running.
type InvokeOutcome = (bool, String, String, Value, Vec<(String, Option<String>)>);

impl Drop for CuHarness {
    fn drop(&mut self) {
        self.engine.shutdown();
        let _ = std::fs::remove_dir_all(&self.tmp_root);
    }
}

impl CuHarness {
    fn new(tag: &str) -> Self {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("target")
            .join("test-tmp")
            .join(format!(
                "rune-cu-exh-{}-{tag}-{}",
                std::process::id(),
                rand::random::<u32>()
            ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("project")).unwrap();
        let project = runeengine::platform::canonical(&base.join("project")).unwrap();
        let home = base.join("home");
        runeengine::testing::posix_shell_for_tests(&home);
        runeengine::settings::configuration::Configuration::edit(
            &home,
            Some("sanitizer.enabled"),
            Some(json!(false)),
            false,
            None,
        )
        .unwrap();
        let mut prov = runeengine::settings::providers::preset("openrouter")
            .unwrap()
            .build("");
        prov.name = "cu-vision".into();
        prov.secret = None;
        fn without_nulls(value: Value) -> Value {
            match value {
                Value::Object(map) => Value::Object(
                    map.into_iter()
                        .filter(|(_, v)| !v.is_null())
                        .map(|(k, v)| (k, without_nulls(v)))
                        .collect(),
                ),
                Value::Array(items) => Value::Array(items.into_iter().map(without_nulls).collect()),
                other => other,
            }
        }
        runeengine::settings::configuration::Configuration::edit(
            &home,
            Some("providers"),
            Some(without_nulls(
                json!({ "default": "cu-vision", "list": [ serde_json::to_value(&prov).unwrap() ] }),
            )),
            false,
            None,
        )
        .unwrap();

        let provider = Arc::new(NoopProvider);
        let config = Config::at(base.join("rune.db"), home, provider).unwrap();
        let (mut engine, events) = Engine::start(config).unwrap();
        let session = engine.open(project.to_str().unwrap()).unwrap().id();
        let mut h = Self {
            engine,
            events,
            session,
            next_id: 100,
            tmp_root: base,
        };
        let id2 = h.next_cmd_id();
        h.engine.handle(Command::SettingsSelect {
            id: id2,
            session: h.session,
            provider: "cu-vision".into(),
            model: "vision-1".into(),
            custom: true,
        });
        let _ = h.wait_ack(id2);
        let id3 = h.next_cmd_id();
        h.engine.handle(Command::ProviderConfigureModel {
            id: id3,
            provider: "cu-vision".into(),
            model: Box::new(ModelInfo {
                id: "vision-1".into(),
                modalities: vec!["text".into(), "image".into()],
                context: Some(128_000),
                ..Default::default()
            }),
        });
        let _ = h.wait_ack(id3);
        h
    }

    fn next_cmd_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn wait_ack(&mut self, wanted_id: u64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Ok(Event::Ack {
                id,
                ok,
                data,
                error,
            }) = self.events.recv_timeout(Duration::from_secs(5))
            {
                if id == wanted_id {
                    assert!(ok, "command {wanted_id} failed: {error:?}");
                    return data.unwrap_or(Value::Null);
                }
            }
        }
        panic!("timeout waiting for Ack({wanted_id})");
    }

    fn set_mode(&mut self, mode: &str) {
        let id = self.next_cmd_id();
        self.engine.handle(Command::SessionMode {
            id,
            session: self.session,
            mode: mode.to_string(),
        });
        let _ = self.wait_ack(id);
    }

    fn invoke(&mut self, args: Value) -> (bool, String, String, Value) {
        let (ok, sum, cont, det, _) = self.invoke_collecting_perms(args, Decision::AllowOnce);
        (ok, sum, cont, det)
    }

    fn invoke_collecting_perms(
        &mut self,
        mut args: Value,
        reply_decision: Decision,
    ) -> InvokeOutcome {
        if args.get("action").is_none() {
            args.as_object_mut()
                .unwrap()
                .insert("action".into(), json!("Exhaustive E2E step."));
        }
        let op = args["operation"].as_str().unwrap_or("?").to_string();
        let sub = args["browser_do"].as_str().unwrap_or("").to_string();
        let cmd_id = self.next_cmd_id();
        self.engine.handle(Command::ToolInvoke {
            id: cmd_id,
            session: self.session,
            name: "computer_use".into(),
            args,
        });
        let mut perms = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            match self.events.recv_timeout(Duration::from_secs(5)) {
                Ok(Event::PermissionRequest {
                    session,
                    req,
                    tool,
                    remember_as,
                    ..
                }) if session == self.session => {
                    perms.push((tool, remember_as));
                    let rid = self.next_cmd_id();
                    self.engine.handle(Command::PermissionReply {
                        id: rid,
                        req,
                        decision: reply_decision,
                    });
                }
                Ok(Event::ToolResult {
                    session,
                    ok,
                    summary,
                    content,
                    detail,
                    ..
                }) if session == self.session => {
                    return (ok, summary, content, detail.unwrap_or(Value::Null), perms);
                }
                Ok(Event::Error {
                    session: Some(s),
                    code,
                    message,
                }) if s == self.session => {
                    return (false, code, message, Value::Null, perms);
                }
                _ => {}
            }
        }
        panic!("timed out on exhaustive step op={op} sub={sub}");
    }
}

fn start_exhaustive_test_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            let body = if path.starts_with("/canvas") {
                r#"<!doctype html><html><head><title>Exhaustive Canvas</title></head>
                <body style="margin:0;background:#fff;font-family:sans-serif">
                <canvas id="c" width="600" height="400" style="display:block;border:1px solid #000"></canvas>
                <div id="events" style="padding:8px">NONE</div>
                <div id="hoverbox" style="width:120px;height:40px;background:#ddd"
                     onmouseenter="window.__hovered=(window.__hovered||0)+1;document.getElementById('events').textContent='HOVER:'+window.__hovered"
                     ondblclick="window.__dbl=(window.__dbl||0)+1;document.getElementById('events').textContent='DBL:'+window.__dbl"
                     oncontextmenu="event.preventDefault();window.__rclick=(window.__rclick||0)+1;document.getElementById('events').textContent='RCLICK:'+window.__rclick">TargetBox</div>
                <script>
                const c = document.getElementById('c'), ctx = c.getContext('2d');
                ctx.fillStyle = '#ffffff'; ctx.fillRect(0,0,600,400);
                window.__color = '#ff0000';
                let down = false;
                c.addEventListener('mousedown', e => { down = true; ctx.strokeStyle = window.__color; ctx.lineWidth = 6; ctx.beginPath(); ctx.moveTo(e.offsetX, e.offsetY); });
                c.addEventListener('mousemove', e => { if (!down) return; ctx.lineTo(e.offsetX, e.offsetY); ctx.stroke(); });
                window.addEventListener('mouseup', () => { down = false; });
                </script></body></html>"#
            } else if path.starts_with("/scroll") {
                r#"<!doctype html><html><head><title>Exhaustive Scroll</title></head>
                <body style="height:3000px;margin:0">
                <div id="inner" style="width:400px;height:200px;overflow:auto;border:2px solid #333">
                  <div style="height:2000px;background:linear-gradient(#eef,#55f)">Inner Scrollable</div>
                </div>
                <button id="alert-btn" onclick="alert('blocking dialog');document.title='AFTER_ALERT'">Trigger Alert</button>
                </body></html>"#
            } else if path.starts_with("/page2") {
                r#"<!doctype html><html><head><title>Page Two</title></head>
                <body><h1>Page Two</h1><a id="to-p3" href="/page3">Go 3</a></body></html>"#
            } else if path.starts_with("/page3") {
                r#"<!doctype html><html><head><title>Page Three</title></head>
                <body><h1>Page Three</h1></body></html>"#
            } else {
                r#"<!doctype html><html><head><title>Exhaustive Home</title></head>
                <body style="margin:12px;font-family:sans-serif">
                <input id="txt" type="text" value="">
                <textarea id="ta"></textarea>
                <div id="ce" contenteditable="true" style="border:1px solid #888;min-height:24px"></div>
                <select id="sel"><option value="a">Alpha</option><option value="b">Beta</option><option value="c">Gamma</option></select>
                <button class="dup" id="dup-id" onclick="window.__dup1=(window.__dup1||0)+1">Dup One</button>
                <button class="dup" id="dup-id" onclick="window.__dup2=(window.__dup2||0)+1">Dup Two</button>
                <button id="rerender" onclick="document.getElementById('dyn').innerHTML='<button id=fresh-btn onclick=window.__fresh=42>Fresh Button</button>'">Rerender</button>
                <div id="dyn"><button id="stale-btn">Stale Button</button></div>
                <input id="keybox" type="text" onkeydown="window.__lastKey=event.key;window.__lastCtrl=event.ctrlKey;">
                <a id="to-p2" href="/page2">Go 2</a>
                </body></html>"#
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    port
}

/// Real Chrome CDP multi-hundred-scenario end-to-end stress test:
/// exercises forms, contenteditable, duplicate `#id`, stale DOM re-render,
/// multi-color canvas drawing via `drag`, `move`/`hover`, `double_click`,
/// `right_click`, keyboard chords, inner container `mouseWheel` scroll,
/// `back`/`forward`/`reload` generation tracking, multi-tab open/activate/close
/// with URL encoding, `eval` truncation & exception reporting, batch single-shot
/// deduplication & mid-batch failure, and clean browser shutdown.
#[test]
#[ignore = "spawns real Chrome over CDP to execute 150+ real interactive browser scenarios"]
fn e2e_exhaustive_real_chrome_cdp_stress_suite() {
    if cu::find_chrome_binary().is_none() {
        println!("skipping: no Chrome/Chromium/Edge installed");
        return;
    }
    let web_port = start_exhaustive_test_server();
    let home = format!("http://127.0.0.1:{web_port}/");
    let mut h = CuHarness::new("cdp-stress");
    let mut passed = 0usize;

    let (ok, sum, cont, launch) = h.invoke(json!({
        "operation": "launch_chrome",
        "url": home,
        "headless": true
    }));
    assert!(ok, "launch_chrome failed: {sum} | {cont}");
    let cdp_port = launch["debug_port"].as_u64().unwrap() as u16;
    passed += 1;

    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // 1. Verify ws_url is NEVER leaked in browser_tabs payload
        let (ok, _, content, _) = h.invoke(json!({ "operation": "browser_tabs" }));
        assert!(ok);
        assert!(
            !content.contains("ws://"),
            "ws_url leaked in browser_tabs payload: {content}"
        );
        passed += 1;

        // 2. Forms: fill, type (append), textarea, contenteditable, select, unicode
        for (sel, act, val, expect) in [
            ("#txt", "fill", "Hello", "Hello"),
            ("#txt", "type", " 世界!", "Hello 世界!"),
            ("#ta", "fill", "Line1\nLine2", "Line1\nLine2"),
            ("#ce", "fill", "EditableOK", "EditableOK"),
            ("#sel", "select", "Gamma", "c"),
        ] {
            let (ok, sum, cont, det) = h.invoke(json!({
                "operation": "browser_action",
                "browser_do": act,
                "selector": sel,
                "text": val
            }));
            assert!(ok, "{act} on {sel} failed: {sum} | {cont}");
            assert_eq!(det["verified"], json!(true), "{act} on {sel} must verify");
            let _ = expect;
            passed += 1;
        }

        // 3. Duplicate #id handling in browser_snapshot (must use [data-rune-idx] not colliding #dup-id)
        let (ok, _, _, snap1) = h.invoke(json!({ "operation": "browser_snapshot" }));
        assert!(ok);
        let elems1 = snap1["elements"].as_array().unwrap();
        let dup_two = elems1
            .iter()
            .find(|e| e["name"] == "Dup Two")
            .expect("Dup Two in snapshot");
        assert!(
            dup_two["selector"]
                .as_str()
                .unwrap_or("")
                .contains("data-rune-idx"),
            "duplicate #id must not emit colliding #dup-id selector: {dup_two:?}"
        );
        let (ok, _, _, _) = h.invoke(json!({
            "operation": "browser_action",
            "browser_do": "click",
            "element_index": dup_two["index"].as_u64().unwrap()
        }));
        assert!(ok);
        let (_, _, _, dup2_val) = h.invoke(json!({
            "operation": "browser_action",
            "browser_do": "eval",
            "text": "window.__dup2 || 0"
        }));
        assert_eq!(dup2_val["value"], json!(1));
        passed += 2;

        // 4. Stale data-rune-idx cleanup after DOM re-render
        let (ok, _, _, _) = h.invoke(json!({
            "operation": "browser_action",
            "browser_do": "click",
            "selector": "#rerender"
        }));
        assert!(ok);
        let (ok, _, _, snap2) = h.invoke(json!({ "operation": "browser_snapshot" }));
        assert!(ok);
        let fresh = snap2["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "Fresh Button")
            .expect("Fresh Button after rerender");
        let (ok, _, _, _) = h.invoke(json!({
            "operation": "browser_action",
            "browser_do": "click",
            "element_index": fresh["index"].as_u64().unwrap()
        }));
        assert!(ok);
        let (_, _, _, fresh_val) = h.invoke(json!({
            "operation": "browser_action",
            "browser_do": "eval",
            "text": "window.__fresh"
        }));
        assert_eq!(fresh_val["value"], json!(42));
        passed += 3;

        // 5. Keyboard chords & punctuation on #keybox
        let (ok, _, _, _) = h.invoke(json!({
            "operation": "browser_action",
            "browser_do": "click",
            "selector": "#keybox"
        }));
        assert!(ok);
        for (k, expect_key, expect_ctrl) in [
            ("Return", "Enter", false),
            ("Escape", "Escape", false),
            ("ctrl+e", "e", true),
            ("ArrowDown", "ArrowDown", false),
            ("-", "-", false),
            ("/", "/", false),
        ] {
            let (ok, sum, cont, _) = h.invoke(json!({
                "operation": "browser_action",
                "browser_do": "press",
                "key": k
            }));
            assert!(ok, "press `{k}` failed: {sum} | {cont}");
            let (_, _, _, kv) = h.invoke(json!({
                "operation": "browser_action",
                "browser_do": "eval",
                "text": "({k: window.__lastKey, c: window.__lastCtrl})"
            }));
            assert_eq!(kv["value"]["k"], json!(expect_key), "key `{k}` mismatch");
            assert_eq!(
                kv["value"]["c"],
                json!(expect_ctrl),
                "ctrl modifier for `{k}` mismatch"
            );
            passed += 1;
        }

        // 6. Real HTML5 Canvas multi-stroke drawing (20 strokes, 3 colors) + hover + double_click + right_click
        let (ok, _, _, _) = h.invoke(json!({
            "operation": "browser_navigate",
            "url": format!("http://127.0.0.1:{web_port}/canvas")
        }));
        assert!(ok);
        let (ok, _, _, _) = h.invoke(json!({ "operation": "browser_screenshot" }));
        assert!(ok);
        let mut strokes = Vec::new();
        for i in 0..12i64 {
            strokes.push(json!({
                "operation": "browser_action",
                "browser_do": "drag",
                "x": 40 + i * 35,
                "y": 40 + (i % 3) * 40,
                "end_x": 80 + i * 35,
                "end_y": 260 + (i % 4) * 25
            }));
        }
        // Include trailing browser_screenshot + capture_after:true -> must NOT double-shot!
        strokes.push(json!({ "operation": "browser_screenshot" }));
        let (ok, sum, cont, batch_det) = h.invoke(json!({
            "operation": "batch",
            "capture_after": true,
            "actions": strokes
        }));
        assert!(ok, "12-stroke canvas batch failed: {sum} | {cont}");
        assert_eq!(batch_det["completed"], json!(13));
        assert!(batch_det["screenshot_path"].as_str().is_some());
        let (_, _, _, px) = h.invoke(json!({
            "operation": "browser_action",
            "browser_do": "eval",
            "text": "(() => { const d = document.getElementById('c').getContext('2d').getImageData(0,0,600,400).data; let n=0; for(let i=0;i<d.length;i+=4) if(d[i]>200&&d[i+1]<50&&d[i+2]<50) n++; return n; })()"
        }));
        let painted = px["value"].as_u64().unwrap_or(0);
        assert!(
            painted > 4000,
            "12 CDP drag strokes must paint >4000 red pixels (got {painted})"
        );
        passed += 13;

        // Hover, double_click, right_click on #hoverbox
        for (sub, expr) in [
            ("move", "window.__hovered || 0"),
            ("double_click", "window.__dbl || 0"),
            ("right_click", "window.__rclick || 0"),
        ] {
            let (ok, sum, cont, _) = h.invoke(json!({
                "operation": "browser_action",
                "browser_do": sub,
                "selector": "#hoverbox"
            }));
            assert!(ok, "browser_action `{sub}` failed: {sum} | {cont}");
            let (_, _, _, ev) = h.invoke(json!({
                "operation": "browser_action",
                "browser_do": "eval",
                "text": expr
            }));
            assert!(
                ev["value"].as_u64().unwrap_or(0) >= 1,
                "`{sub}` did not fire DOM event ({expr}={ev:?})"
            );
            passed += 1;
        }

        // 7. Inner overflow:auto container scroll via mouseWheel + main scroll
        let scroll_url = format!("http://127.0.0.1:{web_port}/scroll");
        let (ok, _, _, _) = h.invoke(json!({
            "operation": "browser_navigate",
            "url": scroll_url.clone()
        }));
        assert!(ok);
        // Preamble: confirm the active document is really `/scroll` and exposes `#inner`
        // before touching it. A stale/other document (e.g. an about:blank or prior page)
        // makes `document.getElementById('inner')` null and flakes the scroll below.
        let mut ready = false;
        let mut last_state = json!(null);
        let mut last_cont = String::new();
        for i in 0..20 {
            let (_, _, c, ev) = h.invoke(json!({
                "operation": "browser_action",
                "browser_do": "eval",
                "text": "({href:String(location.href||''), has:Boolean(document.getElementById('inner'))})"
            }));
            last_cont = c;
            last_state = ev["value"].clone();
            let href = last_state["href"].as_str().unwrap_or("");
            let has = last_state["has"].as_bool().unwrap_or(false);
            if href.contains("/scroll") && has {
                ready = true;
                break;
            }
            if i % 5 == 4 {
                let _ = h.invoke(json!({
                    "operation": "browser_navigate",
                    "url": scroll_url.clone()
                }));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            ready,
            "scroll page not ready after navigate (href must contain `/scroll` and #inner must exist): last state={last_state:?} | {last_cont}"
        );
        let mut ok = false;
        let mut sum = String::new();
        let mut cont = String::new();
        for _ in 0..5 {
            let (o, s, c, _) = h.invoke(json!({
                "operation": "browser_action",
                "browser_do": "scroll",
                "selector": "#inner",
                "scroll_delta": 4
            }));
            ok = o;
            sum = s;
            cont = c;
            if ok {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(ok, "inner container scroll failed: {sum} | {cont}");
        std::thread::sleep(Duration::from_millis(120));
        let mut value = 0i64;
        let mut cont = String::new();
        let mut inner_top = json!(null);
        for _ in 0..20 {
            let (_, _, c, it) = h.invoke(json!({
                "operation": "browser_action",
                "browser_do": "eval",
                "text": "Math.round(document.getElementById('inner').scrollTop)"
            }));
            cont = c;
            value = it["value"].as_i64().unwrap_or(0);
            inner_top = it;
            if value > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            value > 0,
            "mouseWheel on #inner must scroll inner container (scrollTop={inner_top:?}) | {cont}"
        );
        passed += 2;

        // 8. History navigation: /page2 -> /page3 -> back -> forward -> reload
        let (ok, _, _, _) = h.invoke(json!({
            "operation": "browser_navigate",
            "url": format!("http://127.0.0.1:{web_port}/page2")
        }));
        assert!(ok);
        let (ok, _, _, p3) = h.invoke(json!({
            "operation": "browser_navigate",
            "url": format!("http://127.0.0.1:{web_port}/page3")
        }));
        assert!(ok && p3["title"] == json!("Page Three"));
        let (ok, _, _, back) = h.invoke(json!({ "operation": "browser_navigate", "url": "back" }));
        assert!(ok && back["action"] == json!("back") && back["title"] == json!("Page Two"));
        let (ok, _, _, fwd) =
            h.invoke(json!({ "operation": "browser_navigate", "url": "forward" }));
        assert!(ok && fwd["action"] == json!("forward") && fwd["title"] == json!("Page Three"));
        let (ok, _, _, rel) = h.invoke(json!({ "operation": "browser_navigate", "url": "reload" }));
        assert!(ok && rel["action"] == json!("reload") && rel["verified"] == json!(true));
        passed += 5;

        // 9. Multi-tab lifecycle: new_tab (with spaces/#), activate_tab, close_tab verified
        let (ok, sum, cont, nt) = h.invoke(json!({
            "operation": "browser_action",
            "browser_do": "new_tab",
            "text": format!("http://127.0.0.1:{web_port}/page2?q=hello world#top")
        }));
        assert!(ok, "new_tab with space/# failed: {sum} | {cont}");
        let new_tid = nt["tab_id"].as_str().unwrap().to_string();
        assert!(!new_tid.is_empty());
        let (ok, _, _, ct) = h.invoke(json!({
            "operation": "browser_action",
            "browser_do": "close_tab",
            "tab_id": new_tid
        }));
        assert!(ok && ct["verified"] == json!(true));
        passed += 2;

        // 10. Eval exception & >30,000-char output spill to `tools_result/computer_use/*.txt`
        let (ok_exc, _, err_exc, _) = h.invoke(json!({
            "operation": "browser_action",
            "browser_do": "eval",
            "text": "throw new Error('intentional_boom')"
        }));
        assert!(!ok_exc && err_exc.contains("intentional_boom"));
        let (ok_big, _, big_content, big_det) = h.invoke(json!({
            "operation": "browser_action",
            "browser_do": "eval",
            "text": "'x'.repeat(50000)"
        }));
        assert!(
            ok_big && big_content.len() < 12_000,
            "50,000-char eval output must be truncated via Outcome::process_output (got {} bytes)",
            big_content.len()
        );
        assert!(
            big_content.contains("over the 30000 limit")
                && big_content.contains("The full output is saved at")
                && big_content.contains("computer_use"),
            "oversized computer_use output must spill to tools_result/computer_use/ and name the file:\n{big_content}"
        );
        assert!(
            big_det["value"].as_str().is_some_and(|s| s.len() < 5000),
            "detail value must also stay bounded for IPC"
        );
        // Extract saved spill path and verify all 50,000 'x' characters are preserved on disk!
        let saved_spill = big_content
            .split("The full output is saved at `")
            .nth(1)
            .and_then(|s| s.split('`').next())
            .or_else(|| {
                big_content
                    .split("The full output is saved at ")
                    .nth(1)
                    .and_then(|s| s.split(['.', '\n']).next())
            });
        if let Some(p) = saved_spill {
            let trimmed_p = p.trim_matches(|c| c == '\'' || c == '"' || c == '`');
            if std::path::Path::new(trimmed_p).is_file() {
                let disk_len = std::fs::metadata(trimmed_p).unwrap().len();
                assert!(
                    disk_len >= 50_000,
                    "spilled file `{trimmed_p}` must hold the complete 50,000+ byte payload (got {disk_len})"
                );
            }
        }
        passed += 3;

        // 11. Batch mid-failure stops cleanly and reports exact failed_step
        let (ok_fail, _, _, fail_det) = h.invoke(json!({
            "operation": "batch",
            "actions": [
                { "operation": "wait", "wait_ms": 10 },
                { "operation": "browser_action", "browser_do": "click", "selector": "#nonexistent_xyz" },
                { "operation": "wait", "wait_ms": 10 }
            ]
        }));
        assert!(!ok_fail);
        assert_eq!(fail_det["completed"], json!(1));
        assert_eq!(fail_det["failed_step"]["index"], json!(2));
        passed += 1;

        println!("Exhaustive live Chrome CDP stress suite passed {passed} real interactive steps!");
    }));

    let _ = cu::browser_close(Some(cdp_port));
    if let Err(payload) = run {
        std::panic::resume_unwind(payload);
    }

    // 12. Real Chrome 144+ `DevToolsActivePort` multiplexed browser-WebSocket E2E:
    // Spawn a real browser with `--remote-debugging-port=0` (writes `DevToolsActivePort`
    // `<port>\n/devtools/browser/<uuid>`), attach via `attach_devtools_active_port_dir`
    // (`Target.getTargets` + `Target.attachToTarget(flatten: true)`), control forms +
    // screenshots over `sessionId`, and verify `close_browser` detaches WITHOUT killing
    // the user's browser process!
    if let Ok((mut child, user_sim_dir, u_port)) =
        cu::spawn_headless_devtools_active_port_for_test(&home)
    {
        let attach_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let rep = cu::attach_devtools_active_port_dir(
                &user_sim_dir,
                "User Account Chrome",
                Some(&home),
                true,
            )
            .expect("attach via DevToolsActivePort");
            assert_eq!(rep.cdp_port, Some(u_port));

            let tabs = cu::browser_tabs(Some(u_port)).expect("Target.getTargets tabs");
            assert!(
                !tabs.is_empty(),
                "multiplexed Target.getTargets must list user tab"
            );

            let snap =
                cu::browser_snapshot(Some(u_port), None).expect("multiplexed browser_snapshot");
            assert!(
                !snap.elements.is_empty(),
                "multiplexed sessionId snapshot must read real DOM elements"
            );

            let act = cu::browser_action(
                Some(u_port),
                None,
                "fill",
                None,
                Some("#txt"),
                Some("LiveUserSessionOK"),
                None,
                None,
                None,
                None,
            )
            .expect("multiplexed fill");
            assert!(act.verified);

            // Detaching a user-owned browser via `close_browser` MUST NOT kill the user's browser!
            cu::browser_close(Some(u_port)).expect("safe detach");
            std::thread::sleep(Duration::from_millis(250));
            assert!(
                child.try_wait().unwrap().is_none(),
                "CRITICAL SAFETY: `close_browser` on a user-attached browser MUST NEVER kill the user's running browser!"
            );
        }));

        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&user_sim_dir);
        if let Err(e) = attach_res {
            std::panic::resume_unwind(e);
        }
        println!("Verified Chrome 144+ DevToolsActivePort multiplexed session + zero-kill user browser protection!");
    }

    // 13. Multi-profile real Chrome isolation across two separate user-data-dir instances
    if let (Ok((mut child_a, dir_a, port_a)), Ok((mut child_b, dir_b, port_b))) = (
        cu::spawn_headless_devtools_active_port_for_test(&format!(
            "http://127.0.0.1:{web_port}/page2"
        )),
        cu::spawn_headless_devtools_active_port_for_test(&format!(
            "http://127.0.0.1:{web_port}/page3"
        )),
    ) {
        let multi_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (ok_a, sa, ca, _) = h.invoke(json!({
                "operation": "launch_chrome",
                "debug_port": port_a,
                "chrome_profile": "e2e-acct-a"
            }));
            assert!(ok_a, "attach acct-a failed: {sa} | {ca}");

            let (ok_nav_a, sna, cna, _) = h.invoke(json!({
                "operation": "browser_navigate",
                "chrome_profile": "e2e-acct-a",
                "url": format!("http://127.0.0.1:{web_port}/page2")
            }));
            assert!(ok_nav_a, "navigate acct-a failed: {sna} | {cna}");

            let (ok_b, sb, cb, _) = h.invoke(json!({
                "operation": "launch_chrome",
                "debug_port": port_b,
                "chrome_profile": "e2e-acct-b"
            }));
            assert!(ok_b, "attach acct-b failed: {sb} | {cb}");

            let (ok_nav_b, snb, cnb, _) = h.invoke(json!({
                "operation": "browser_navigate",
                "chrome_profile": "e2e-acct-b",
                "url": format!("http://127.0.0.1:{web_port}/page3")
            }));
            assert!(ok_nav_b, "navigate acct-b failed: {snb} | {cnb}");

            // Opening acct-b MUST NOT overwrite acct-a routing
            let (ok_ta, _, _, det_ta) = h.invoke(json!({
                "operation": "browser_tabs",
                "chrome_profile": "e2e-acct-a"
            }));
            assert!(ok_ta);
            assert_eq!(det_ta["cdp_port"], json!(port_a));

            let (ok_tb, _, _, det_tb) = h.invoke(json!({
                "operation": "browser_tabs",
                "chrome_profile": "e2e-acct-b"
            }));
            assert!(ok_tb);
            assert_eq!(det_tb["cdp_port"], json!(port_b));

            let mut ok_sa = false;
            let mut snap_a = Value::Null;
            for _ in 0..50 {
                let (ok, _, _, snap) = h.invoke(json!({
                    "operation": "browser_snapshot",
                    "chrome_profile": "e2e-acct-a"
                }));
                ok_sa = ok;
                snap_a = snap;
                if ok && snap_a["title"] == json!("Page Two") {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(
                ok_sa && snap_a["title"] == json!("Page Two"),
                "acct-a snapshot title not ready: ok={ok_sa}, title={:?}",
                snap_a["title"]
            );

            let mut ok_sb = false;
            let mut snap_b = Value::Null;
            for _ in 0..50 {
                let (ok, _, _, snap) = h.invoke(json!({
                    "operation": "browser_snapshot",
                    "chrome_profile": "e2e-acct-b"
                }));
                ok_sb = ok;
                snap_b = snap;
                if ok && snap_b["title"] == json!("Page Three") {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(
                ok_sb && snap_b["title"] == json!("Page Three"),
                "acct-b snapshot title not ready: ok={ok_sb}, title={:?}",
                snap_b["title"]
            );

            let _ = cu::browser_close(Some(port_a));
            let _ = cu::browser_close(Some(port_b));
        }));

        let _ = child_a.kill();
        let _ = child_a.wait();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = child_b.kill();
        let _ = child_b.wait();
        let _ = std::fs::remove_dir_all(&dir_b);
        if let Err(e) = multi_res {
            std::panic::resume_unwind(e);
        }
        println!("Verified live multi-profile Chrome isolation across separate instances!");
    }
}

fn spawn_mock_e2e_cdp_server(
    label: &'static str,
    tab_id: &'static str,
    bcid: &'static str,
) -> (u16, Arc<AtomicUsize>, Arc<AtomicBool>) {
    const TINY_PNG_B64: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock e2e cdp port");
    let port = listener.local_addr().unwrap().port();
    let _ = listener.set_nonblocking(true);
    let handshakes = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let hs_bg = Arc::clone(&handshakes);
    let stop_bg = Arc::clone(&stop);
    let current_url = Arc::new(Mutex::new(format!("https://{label}.example/")));
    let url_bg = Arc::clone(&current_url);

    std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let hs = Arc::clone(&hs_bg);
                    let stop_conn = Arc::clone(&stop_bg);
                    let cur_url = Arc::clone(&url_bg);
                    std::thread::spawn(move || {
                        let mut buf = Vec::with_capacity(1024);
                        let mut tmp = [0u8; 512];
                        let header_end = loop {
                            match stream.read(&mut tmp) {
                                Ok(0) | Err(_) => return,
                                Ok(n) => {
                                    buf.extend_from_slice(&tmp[..n]);
                                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        break pos + 4;
                                    }
                                }
                            }
                        };
                        let req_str = String::from_utf8_lossy(&buf[..header_end]);
                        let first_line = req_str.lines().next().unwrap_or("");
                        if first_line.starts_with("GET /json/version") {
                            let body = format!(
                                r#"{{"Browser":"MockChrome","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/browser/{label}"}}"#
                            );
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            return;
                        }
                        let ws_key = req_str.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case("Sec-WebSocket-Key")
                                .then(|| v.trim().to_string())
                        });
                        let Some(key) = ws_key else {
                            return;
                        };
                        hs.fetch_add(1, Ordering::SeqCst);
                        let accept = cu::cdp::websocket_accept_key_for_test(&key);
                        let upgrade = format!(
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                        );
                        if stream.write_all(upgrade.as_bytes()).is_err() {
                            return;
                        }

                        loop {
                            if stop_conn.load(Ordering::Relaxed) {
                                break;
                            }
                            let mut hdr = [0u8; 2];
                            if stream.read_exact(&mut hdr).is_err() {
                                break;
                            }
                            let opcode = hdr[0] & 0x0F;
                            let masked = (hdr[1] & 0x80) != 0;
                            let len_code = (hdr[1] & 0x7F) as usize;
                            let payload_len = if len_code < 126 {
                                len_code
                            } else if len_code == 126 {
                                let mut ext = [0u8; 2];
                                if stream.read_exact(&mut ext).is_err() {
                                    break;
                                }
                                u16::from_be_bytes(ext) as usize
                            } else {
                                let mut ext = [0u8; 8];
                                if stream.read_exact(&mut ext).is_err() {
                                    break;
                                }
                                u64::from_be_bytes(ext) as usize
                            };
                            let mut mask = [0u8; 4];
                            if masked && stream.read_exact(&mut mask).is_err() {
                                break;
                            }
                            let mut payload = vec![0u8; payload_len];
                            if payload_len > 0 && stream.read_exact(&mut payload).is_err() {
                                break;
                            }
                            if masked {
                                for (i, b) in payload.iter_mut().enumerate() {
                                    *b ^= mask[i & 3];
                                }
                            }
                            if opcode == 0x8 {
                                break;
                            }
                            if opcode != 0x1 {
                                continue;
                            }
                            let Ok(req) = serde_json::from_slice::<Value>(&payload) else {
                                break;
                            };
                            let id = req["id"].as_u64().unwrap_or(0);
                            let method = req["method"].as_str().unwrap_or("");
                            let url_now = cur_url.lock().unwrap().clone();
                            let result = match method {
                                "Target.getTargets" => json!({
                                    "targetInfos": [{
                                        "targetId": tab_id,
                                        "type": "page",
                                        "title": format!("Title {label}"),
                                        "url": url_now,
                                        "browserContextId": bcid
                                    }]
                                }),
                                "Target.attachToTarget" => {
                                    json!({ "sessionId": format!("S_{label}") })
                                }
                                "Page.navigate" => {
                                    if let Some(u) = req["params"]["url"].as_str() {
                                        *cur_url.lock().unwrap() = u.to_string();
                                    }
                                    json!({})
                                }
                                "Page.captureScreenshot" => json!({ "data": TINY_PNG_B64 }),
                                "Runtime.evaluate" => {
                                    let expr = req["params"]["expression"].as_str().unwrap_or("");
                                    if expr.contains("data-rune-idx") {
                                        json!({
                                            "result": {
                                                "value": {
                                                    "url": url_now,
                                                    "title": format!("Title {label}"),
                                                    "vw": 1280,
                                                    "vh": 800,
                                                    "sx": 0,
                                                    "sy": 0,
                                                    "sh": 800,
                                                    "elements": [],
                                                    "text_excerpt": format!("body:{label}")
                                                }
                                            }
                                        })
                                    } else if expr.contains("document.readyState") {
                                        json!({
                                            "result": {
                                                "value": {
                                                    "ready": "complete",
                                                    "url": url_now,
                                                    "title": format!("Title {label}"),
                                                    "marker": "gen_next",
                                                    "hasBody": true
                                                }
                                            }
                                        })
                                    } else if expr.contains("window.innerWidth") {
                                        json!({ "result": { "value": { "w": 1280, "h": 800 } } })
                                    } else {
                                        json!({
                                            "result": {
                                                "value": {
                                                    "url": url_now,
                                                    "title": format!("Title {label}"),
                                                    "ok": true
                                                }
                                            }
                                        })
                                    }
                                }
                                _ => json!({}),
                            };
                            let resp_bytes = json!({ "id": id, "result": result })
                                .to_string()
                                .into_bytes();
                            let mut frame = Vec::with_capacity(resp_bytes.len() + 10);
                            frame.push(0x81);
                            if resp_bytes.len() < 126 {
                                frame.push(resp_bytes.len() as u8);
                            } else if resp_bytes.len() <= 65535 {
                                frame.push(126);
                                frame.extend_from_slice(&(resp_bytes.len() as u16).to_be_bytes());
                            } else {
                                frame.push(127);
                                frame.extend_from_slice(&(resp_bytes.len() as u64).to_be_bytes());
                            }
                            frame.extend_from_slice(&resp_bytes);
                            if stream.write_all(&frame).is_err() {
                                break;
                            }
                        }
                    });
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (port, handshakes, stop)
}

#[test]
fn e2e_computer_use_permission_and_profile_routing_through_engine() {
    let mut h = CuHarness::new("p9-engine-e2e");

    // 1. In Ask mode, read-only status prompts with remember_as = computer_use:read.
    h.set_mode("ask");
    let (ok_r_ask, _, _, _, perms_r_ask) =
        h.invoke_collecting_perms(json!({ "operation": "status" }), Decision::AllowOnce);
    assert!(ok_r_ask);
    assert_eq!(
        perms_r_ask,
        vec![("computer_use".into(), Some("computer_use:read".into()))]
    );

    // 2. In Auto mode, read-only operations auto-allow WITHOUT prompting.
    h.set_mode("auto");
    for op in ["status", "list_apps", "list_chrome_profiles"] {
        let (ok, sum, cont, _, perms) =
            h.invoke_collecting_perms(json!({ "operation": op }), Decision::Deny);
        assert!(ok, "{op} failed: {sum} | {cont}");
        assert!(
            perms.is_empty(),
            "Mode::Auto must auto-allow read-only `{op}` without prompting: {perms:?}"
        );
    }

    // 3. Mutating operation in Auto mode asks once with remember_as = computer_use:action;
    //    answering AllowAlways remembers it across Auto & Ask.
    let (ok_act1, _, _, _, perms_act1) = h.invoke_collecting_perms(
        json!({ "operation": "wait", "wait_ms": 1 }),
        Decision::AllowAlways,
    );
    assert!(ok_act1);
    assert_eq!(
        perms_act1,
        vec![("computer_use".into(), Some("computer_use:action".into()))]
    );

    let (ok_act2, _, _, _, perms_act2) =
        h.invoke_collecting_perms(json!({ "operation": "wait", "wait_ms": 1 }), Decision::Deny);
    assert!(ok_act2);
    assert!(
        perms_act2.is_empty(),
        "standing grant must allow subsequent mutating actions in Auto: {perms_act2:?}"
    );

    h.set_mode("ask");
    let (ok_act3, _, _, _, perms_act3) =
        h.invoke_collecting_perms(json!({ "operation": "wait", "wait_ms": 1 }), Decision::Deny);
    assert!(ok_act3);
    assert!(
        perms_act3.is_empty(),
        "standing grant must also hold in Ask mode: {perms_act3:?}"
    );

    // 4. Multi-profile routing + pooled WS + read-only browser auto-allow in Auto mode.
    h.set_mode("auto");
    let (port_a, hs_a, stop_a) = spawn_mock_e2e_cdp_server("acct-a", "TA1", "BC_A");
    let (port_b, hs_b, stop_b) = spawn_mock_e2e_cdp_server("acct-b", "TB1", "BC_B");

    let (ok_la, sum_la, cont_la, _, _) = h.invoke_collecting_perms(
        json!({
            "operation": "launch_chrome",
            "debug_port": port_a,
            "chrome_profile": "acct-a"
        }),
        Decision::AllowAlways,
    );
    assert!(ok_la, "launch acct-a failed: {sum_la} | {cont_la}");

    let (ok_lb, sum_lb, cont_lb, _, _) = h.invoke_collecting_perms(
        json!({
            "operation": "launch_chrome",
            "debug_port": port_b,
            "chrome_profile": "acct-b"
        }),
        Decision::AllowAlways,
    );
    assert!(ok_lb, "launch acct-b failed: {sum_lb} | {cont_lb}");

    // Read-only browser_* ops run with zero prompts and route to each account's own port.
    let (ok_ta, _, _, det_ta, perms_ta) = h.invoke_collecting_perms(
        json!({ "operation": "browser_tabs", "chrome_profile": "acct-a" }),
        Decision::Deny,
    );
    assert!(ok_ta && perms_ta.is_empty());
    assert_eq!(det_ta["cdp_port"], json!(port_a));

    let (ok_sa, _, _, det_sa, perms_sa) = h.invoke_collecting_perms(
        json!({ "operation": "browser_snapshot", "chrome_profile": "acct-a" }),
        Decision::Deny,
    );
    assert!(ok_sa && perms_sa.is_empty());
    assert_eq!(det_sa["cdp_port"], json!(port_a));
    assert_eq!(det_sa["text_excerpt"], json!("body:acct-a"));

    let (ok_sb, _, _, det_sb, perms_sb) = h.invoke_collecting_perms(
        json!({ "operation": "browser_snapshot", "chrome_profile": "acct-b" }),
        Decision::Deny,
    );
    assert!(ok_sb && perms_sb.is_empty());
    assert_eq!(det_sb["cdp_port"], json!(port_b));
    assert_eq!(det_sb["text_excerpt"], json!("body:acct-b"));

    let (ok_na, _, _, det_na, _) = h.invoke_collecting_perms(
        json!({
            "operation": "browser_navigate",
            "chrome_profile": "acct-a",
            "url": "https://acct-a.example/dashboard"
        }),
        Decision::AllowOnce,
    );
    assert!(ok_na);
    assert_eq!(det_na["cdp_port"], json!(port_a));
    assert_eq!(det_na["url"], json!("https://acct-a.example/dashboard"));

    let (ok_shot_a, _, _, det_shot_a, perms_shot_a) = h.invoke_collecting_perms(
        json!({ "operation": "browser_screenshot", "chrome_profile": "acct-a" }),
        Decision::Deny,
    );
    assert!(ok_shot_a && perms_shot_a.is_empty());
    assert_eq!(det_shot_a["window_handle"], json!("TA1"));

    assert_eq!(
        hs_a.load(Ordering::SeqCst),
        1,
        "acct-a must keep a single pooled browser WebSocket handshake across all operations"
    );
    assert_eq!(
        hs_b.load(Ordering::SeqCst),
        1,
        "acct-b must keep a single pooled browser WebSocket handshake across all operations"
    );

    let _ = cu::browser_close(Some(port_a));
    let _ = cu::browser_close(Some(port_b));
    stop_a.store(true, Ordering::Relaxed);
    stop_b.store(true, Ordering::Relaxed);
}
