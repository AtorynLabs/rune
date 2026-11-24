//! End-to-end real GUI & browser automation tests for `computer_use` (Option 1).
//!
//! Exercises the real `Engine` -> `Command::ToolInvoke` -> `PermissionRequest`
//! -> vision gate -> `ComputerUse` -> OS GUI / CDP -> PNG file verification &
//! application-owned state verification across Linux (X11 and Wayland across
//! distros), Windows (real WinForms + UIA + PrintWindow + Win32), and macOS
//! (native CoreGraphics FFI + honest TCC checks + Chrome CDP).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

use runeengine::{
    engine::{Config, Engine},
    platform::{computer_use as cu, Os, OS},
    proto::Decision,
    provider::{Chunk, Flow, Provider, Request},
    settings::providers::ModelInfo,
    Command, Event,
};
use serde_json::{json, Value};

struct NoopProvider;
impl Provider for NoopProvider {
    fn name(&self) -> &str {
        "cu-e2e-provider"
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
    root: PathBuf,
    next_id: u64,
}

impl Drop for CuHarness {
    fn drop(&mut self) {
        self.engine.shutdown();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl CuHarness {
    fn new(label: &str, vision: bool) -> Self {
        let root = std::env::temp_dir().join(format!(
            "rune-cu-e2e-{}-{label}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("project")).unwrap();
        let project = runeengine::platform::canonical(&root.join("project")).unwrap();
        let home = root.join("home");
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
        let config = Config::at(root.join("rune.db"), home, provider).unwrap();
        let (mut engine, events) = Engine::start(config).unwrap();
        let session = engine.open(project.to_str().unwrap()).unwrap().id();
        let mut h = Self {
            engine,
            events,
            session,
            root,
            next_id: 100,
        };
        h.configure_vision(vision);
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
        panic!("timed out waiting for Ack({wanted_id})");
    }

    fn configure_vision(&mut self, vision: bool) {
        let id2 = self.next_cmd_id();
        self.engine.handle(Command::SettingsSelect {
            id: id2,
            session: self.session,
            provider: "cu-vision".into(),
            model: "vision-1".into(),
            custom: true,
        });
        let _ = self.wait_ack(id2);

        let id3 = self.next_cmd_id();
        let modalities = if vision {
            vec!["text".into(), "image".into()]
        } else {
            vec!["text".into()]
        };
        self.engine.handle(Command::ProviderConfigureModel {
            id: id3,
            provider: "cu-vision".into(),
            model: Box::new(ModelInfo {
                id: "vision-1".into(),
                modalities,
                context: Some(128_000),
                ..Default::default()
            }),
        });
        let _ = self.wait_ack(id3);
    }

    fn invoke(&mut self, mut args: Value) -> (bool, String, String, Value) {
        if args.get("action").is_none() {
            if let Some(obj) = args.as_object_mut() {
                obj.insert(
                    "action".into(),
                    json!("Running E2E computer_use verification step."),
                );
            }
        }
        let op_label = args
            .get("operation")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        let sub_label = args
            .get("browser_do")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let cmd_id = self.next_cmd_id();
        self.engine.handle(Command::ToolInvoke {
            id: cmd_id,
            session: self.session,
            name: "computer_use".into(),
            args,
        });
        let deadline = Instant::now() + Duration::from_secs(45);
        while Instant::now() < deadline {
            match self.events.recv_timeout(Duration::from_secs(5)) {
                Ok(Event::PermissionRequest { req, .. }) => {
                    let reply_id = self.next_cmd_id();
                    self.engine.handle(Command::PermissionReply {
                        id: reply_id,
                        req,
                        decision: Decision::AllowOnce,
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
                    return (ok, summary, content, detail.unwrap_or(Value::Null));
                }
                Ok(Event::Error {
                    session: Some(s),
                    code,
                    message,
                }) if s == self.session => {
                    return (false, code, message, Value::Null);
                }
                _ => {}
            }
        }
        panic!("timed out waiting for computer_use ToolResult (op={op_label} sub={sub_label})");
    }
}

struct ChildGuard(Option<Child>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Spawn a tiny local HTTP server serving a multi-page interactive HTML application
/// so Chrome/Chromium/Edge CDP tests exercise real HTTP navigation, DOM form controls,
/// history navigation, scrolling, and screenshots without any external internet access.
fn start_local_web_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test web server");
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
                r#"<!doctype html><html><head><title>Rune CDP Canvas</title></head>
                <body style="margin:0;background:#fff">
                <canvas id="art" width="500" height="360" style="display:block;border:1px solid #ccc"></canvas>
                <script>
                const c = document.getElementById('art');
                const ctx = c.getContext('2d');
                ctx.fillStyle = '#ffffff'; ctx.fillRect(0, 0, c.width, c.height);
                ctx.strokeStyle = '#ff0000'; ctx.lineWidth = 8; ctx.lineCap = 'round';
                let drawing = false;
                c.addEventListener('mousedown', e => { drawing = true; ctx.beginPath(); ctx.moveTo(e.offsetX, e.offsetY); });
                c.addEventListener('mousemove', e => { if (!drawing) return; ctx.lineTo(e.offsetX, e.offsetY); ctx.stroke(); });
                window.addEventListener('mouseup', () => { drawing = false; });
                </script></body></html>"#
            } else if path.starts_with("/page2") {
                r#"<!doctype html><html><head><title>Rune CDP Page 2</title></head>
                <body><h1 id="p2">Page Two Reached</h1>
                <a id="backlink" href="/">Back Home</a></body></html>"#
            } else {
                r#"<!doctype html><html><head><title>Rune CDP E2E App</title></head>
                <body style="height:2400px;margin:16px;font-family:sans-serif">
                <h1>Rune Option 1 Browser E2E</h1>
                <label for="project">Project Name</label>
                <input id="project" name="project" type="text" placeholder="Enter project" value="">
                <label for="tier">Tier</label>
                <select id="tier" name="tier">
                    <option value="starter">Starter</option>
                    <option value="enterprise">Enterprise</option>
                </select>
                <button id="apply-btn" onclick="
                    const p = document.getElementById('project').value;
                    const t = document.getElementById('tier').value;
                    document.getElementById('status').textContent = 'APPLIED:' + p + ':' + t;
                    document.title = 'Applied ' + p;
                ">Apply Changes</button>
                <a id="go-p2" href="/page2">Open Page 2</a>
                <div id="status">READY</div>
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

#[test]
#[ignore = "runs real Chrome/Chromium/Edge over CDP and real GUI fixtures (run with --ignored)"]
fn e2e_option1_cross_platform_gui_and_browser_suite() {
    println!("=== 1. VERIFYING CAPABILITIES STATUS & APP DISCOVERY ===");
    let mut h = CuHarness::new("suite", true);

    let (ok, summary, content, detail) = h.invoke(json!({ "operation": "status" }));
    assert!(ok, "status failed: {summary} {content}");
    println!("status summary: {summary}");
    assert!(!detail["os"].as_str().unwrap_or("").is_empty());
    assert!(!detail["backend"].as_str().unwrap_or("").is_empty());
    assert_eq!(detail["vision_modality_enabled"], json!(true));
    assert!(
        !content.trim_start().starts_with('{'),
        "status content must use compact human/model lines rather than verbose pretty JSON:\n{content}"
    );

    let (ok, summary, list_content, apps_detail) = h.invoke(json!({ "operation": "list_apps" }));
    assert!(ok, "list_apps failed: {summary}");
    assert!(
        !list_content.trim_start().starts_with('{'),
        "list_apps content must use compact 1-line-per-app format"
    );
    let app_count = apps_detail["count"].as_u64().unwrap_or(0);
    println!("list_apps discovered {app_count} installed application(s)");

    // Launching an uninstalled binary must fail honestly and immediately.
    let (ok, _summary, err_content, _) = h.invoke(json!({
        "operation": "launch_app",
        "app": "nonexistent_gui_binary_991122"
    }));
    assert!(!ok, "uninstalled binary must be refused honestly");
    assert!(
        err_content.contains("nonexistent_gui_binary_991122"),
        "error must name missing binary: {err_content}"
    );

    // Vision gate check: a non-vision model must be refused only when a screenshot is requested.
    {
        let mut no_vision = CuHarness::new("novision", false);
        let (ok_list, _, _, _) = no_vision.invoke(json!({ "operation": "list_apps" }));
        assert!(ok_list, "list_apps must work without vision modality");
        let (ok_shot, _, shot_err, _) = no_vision.invoke(json!({ "operation": "screenshot" }));
        assert!(
            !ok_shot,
            "screenshot without image modality must be refused"
        );
        assert!(
            shot_err.contains("Modalities"),
            "vision refusal must explain how to enable image modality: {shot_err}"
        );
    }

    // === 2. REAL BROWSER CDP E2E (IDENTICAL ACROSS LINUX, WINDOWS, MACOS) ===
    if cu::find_chrome_binary().is_some() {
        println!("=== 2. RUNNING REAL CHROME/EDGE CDP BACKGROUND E2E ===");
        let web_port = start_local_web_server();
        let home_url = format!("http://127.0.0.1:{web_port}/");
        let headless = cu::display_backend() == cu::DisplayBackend::Headless
            || std::env::var("RUNE_TEST_CDP_HEADLESS").ok().as_deref() == Some("1");

        let (ok, summary, content, launch_detail) = h.invoke(json!({
            "operation": "launch_chrome",
            "url": home_url,
            "headless": headless
        }));
        assert!(ok, "launch_chrome failed: {summary} | {content}");
        let cdp_port = launch_detail["debug_port"]
            .as_u64()
            .expect("launch_chrome must report debug_port") as u16;
        println!("Chrome CDP running on port {cdp_port} (summary: {summary})");

        let test_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (ok, _, _, tabs_detail) = h.invoke(json!({ "operation": "browser_tabs" }));
            assert!(ok);
            assert!(
                !tabs_detail["tabs"].as_array().unwrap().is_empty(),
                "browser_tabs must list open page tab"
            );

            let (ok, _, content, snap) = h.invoke(json!({ "operation": "browser_snapshot" }));
            assert!(ok, "browser_snapshot failed: {content}");
            assert_eq!(snap["delivery"], json!("cdp_background"));
            let elems = snap["elements"].as_array().expect("snapshot elements");
            assert!(
                elems.len() >= 4,
                "expected input, select, button, link in DOM snapshot: {elems:?}"
            );

            let input_idx = elems
                .iter()
                .find(|e| e["tag"] == "input")
                .and_then(|e| e["index"].as_u64())
                .expect("input index");
            let select_idx = elems
                .iter()
                .find(|e| e["tag"] == "select")
                .and_then(|e| e["index"].as_u64())
                .expect("select index");
            let btn_idx = elems
                .iter()
                .find(|e| e["tag"] == "button")
                .and_then(|e| e["index"].as_u64())
                .expect("button index");

            // Execute a multi-step batch in the browser + capture_after: true!
            let (ok, summary, content, batch_detail) = h.invoke(json!({
                "operation": "batch",
                "capture_after": true,
                "actions": [
                    {
                        "operation": "browser_action",
                        "browser_do": "fill",
                        "element_index": input_idx,
                        "text": "RuneStudio0128"
                    },
                    {
                        "operation": "browser_action",
                        "browser_do": "select",
                        "element_index": select_idx,
                        "text": "Enterprise"
                    },
                    {
                        "operation": "browser_action",
                        "browser_do": "click",
                        "element_index": btn_idx
                    },
                    {
                        "operation": "browser_action",
                        "browser_do": "scroll",
                        "scroll_delta": 3
                    }
                ]
            }));
            assert!(ok, "browser batch failed: {summary} | {content}");
            assert_eq!(batch_detail["completed"], json!(4));
            let shot_path = batch_detail["screenshot_path"]
                .as_str()
                .expect("batch capture_after must attach screenshot_path");
            let dims = cu::png_dimensions(std::path::Path::new(shot_path))
                .expect("batch CDP screenshot must be a valid PNG on disk");
            assert!(
                dims.0 >= 400 && dims.1 >= 300,
                "unexpected PNG dims: {dims:?}"
            );
            assert_eq!(
                batch_detail["screenshot_focus_changed"],
                json!(false),
                "CDP screenshot must never change window focus"
            );

            // Verify real DOM state mutated and scroll position moved
            let (ok, _, _, snap2) = h.invoke(json!({ "operation": "browser_snapshot" }));
            assert!(ok);
            assert_eq!(snap2["title"], json!("Applied RuneStudio0128"));
            assert!(
                snap2["text_excerpt"]
                    .as_str()
                    .unwrap_or("")
                    .contains("APPLIED:RuneStudio0128:enterprise"),
                "DOM text must confirm applied form values: {}",
                snap2["text_excerpt"]
            );
            assert!(
                snap2["scroll_y"].as_i64().unwrap_or(0) > 0,
                "scroll_y must reflect CDP scroll"
            );

            // Navigate to Page 2 by clicking the link via selector, then navigate back
            let (ok, _, content, nav_click) = h.invoke(json!({
                "operation": "browser_action",
                "browser_do": "click",
                "selector": "#go-p2"
            }));
            assert!(ok, "click #go-p2 failed: {content}");
            let _ = nav_click;
            std::thread::sleep(Duration::from_millis(250));

            let (ok, _, _, snap_p2) = h.invoke(json!({ "operation": "browser_snapshot" }));
            assert!(ok);
            assert_eq!(snap_p2["title"], json!("Rune CDP Page 2"));
            assert!(snap_p2["text_excerpt"]
                .as_str()
                .unwrap_or("")
                .contains("Page Two Reached"));

            // Real HTML5 canvas drawing via CDP background `drag` (zero eval draw cheat, 0% focus steal)
            let canvas_url = format!("http://127.0.0.1:{web_port}/canvas");
            let (ok_c, sum_c, cont_c, _) = h.invoke(json!({
                "operation": "browser_navigate",
                "url": canvas_url
            }));
            assert!(ok_c, "navigate /canvas failed: {sum_c} | {cont_c}");
            let (ok_cs, _, _, _) = h.invoke(json!({ "operation": "browser_screenshot" }));
            assert!(ok_cs, "canvas screenshot failed");
            let (ok_drag, sum_drag, cont_drag, drag_det) = h.invoke(json!({
                "operation": "browser_action",
                "browser_do": "drag",
                "x": 60,
                "y": 60,
                "end_x": 420,
                "end_y": 280,
                "capture_after": true
            }));
            assert!(ok_drag, "CDP canvas drag failed: {sum_drag} | {cont_drag}");
            assert_eq!(drag_det["action"], json!("drag"));
            assert_eq!(drag_det["delivery"], json!("cdp_background"));
            let (ok_px, _, _, px_det) = h.invoke(json!({
                "operation": "browser_action",
                "browser_do": "eval",
                "text": "(() => { const d = document.getElementById('art').getContext('2d').getImageData(0,0,500,360).data; let n = 0; for (let i=0;i<d.length;i+=4) if (d[i]>200 && d[i+1]<50 && d[i+2]<50) n++; return n; })()"
            }));
            assert!(ok_px, "canvas pixel readback failed");
            let painted = px_det["value"].as_u64().unwrap_or(0);
            println!("CDP background drag painted {painted} red canvas pixels");
            assert!(
                painted > 300,
                "CDP drag must paint real red pixels onto HTML5 canvas (got {painted})"
            );

            // Navigate back to Page 2 and then Home
            let (ok_b1, _, _, _) = h.invoke(json!({
                "operation": "browser_navigate",
                "url": "back"
            }));
            assert!(ok_b1);

            let (ok, _, _, back_rep) = h.invoke(json!({
                "operation": "browser_navigate",
                "url": "back"
            }));
            assert!(ok);
            assert!(back_rep["url"]
                .as_str()
                .unwrap_or("")
                .contains(&web_port.to_string()));
        }));

        let _ = cu::browser_close(Some(cdp_port));
        if let Err(p) = test_res {
            std::panic::resume_unwind(p);
        }
        println!("=== REAL CHROME CDP E2E PASSED 100% ===");
    } else {
        println!("No Chrome/Chromium/Edge installed on this machine; skipped CDP section.");
    }

    // === 3. OS-SPECIFIC REAL NATIVE DESKTOP GUI E2E ===
    match OS {
        Os::Linux => run_linux_native_gui_e2e(&mut h),
        Os::Windows => run_windows_native_gui_e2e(&mut h),
        Os::MacOs => run_macos_native_gui_e2e(&mut h),
    }
}

fn run_linux_native_gui_e2e(h: &mut CuHarness) {
    let backend = cu::display_backend();
    if backend == cu::DisplayBackend::Headless {
        println!("Linux session is Headless (no DISPLAY/WAYLAND_DISPLAY); skipping native GUI window section.");
        return;
    }
    println!(
        "=== 3. RUNNING LINUX REAL DESKTOP GUI E2E ON {} ===",
        backend.as_str()
    );

    let state_file = h.root.join("gui_state.txt");
    let script_path = h.root.join("fixture_gui.py");
    // Real GUI application using GTK3 (works natively on both X11 and Wayland and exposes full
    // AT-SPI2 accessibility actions + editable text AND responds to real X11/Wayland pointer clicks
    // and keyboard typing). Falls back to Tkinter if GTK3 gir bindings are absent.
    let py_gui = r#"
import sys, os

state_file = sys.argv[1]
def write_state(s):
    with open(state_file, "w") as f:
        f.write(s)
        f.flush()

try:
    import gi
    gi.require_version("Gtk", "3.0")
    from gi.repository import Gtk, GLib

    class RuneFixtureWin(Gtk.Window):
        def __init__(self):
            super().__init__(title="RuneRealGuiFixture")
            self.set_default_size(420, 260)
            self.set_size_request(420, 260)
            self.clicks = 0
            fixed = Gtk.Fixed()
            self.add(fixed)

            self.entry = Gtk.Entry()
            self.entry.set_size_request(380, 45)
            self.entry.set_text("")
            self.entry.get_accessible().set_name("RuneEntry")
            self.entry.connect("changed", self.on_changed)
            fixed.put(self.entry, 20, 20)

            self.btn = Gtk.Button(label="ApplyFix")
            self.btn.set_size_request(380, 60)
            self.btn.get_accessible().set_name("ApplyFix")
            self.btn.connect("clicked", self.on_click)
            fixed.put(self.btn, 20, 80)

            self.lbl = Gtk.Label(label="READY")
            self.lbl.set_size_request(380, 32)
            self.lbl.get_accessible().set_name("RuneStatus")
            fixed.put(self.lbl, 20, 155)

        def on_changed(self, *args):
            txt = self.entry.get_text()
            write_state(f"TYPED:{txt}:CLICKS:{self.clicks}")

        def on_click(self, *args):
            self.clicks += 1
            txt = self.entry.get_text()
            st = f"APPLIED:{txt}:CLICKS:{self.clicks}"
            self.lbl.set_text(st)
            write_state(st)

    win = RuneFixtureWin()
    win.connect("destroy", Gtk.main_quit)
    win.show_all()
    GLib.timeout_add(50, lambda: (write_state("READY"), False)[1])
    GLib.timeout_add(40000, Gtk.main_quit)
    Gtk.main()
except Exception as gtk_err:
    import tkinter as tk
    root = tk.Tk()
    root.title("RuneRealGuiFixture")
    root.geometry("420x260+80+80")
    clicks = [0]
    var = tk.StringVar()
    def on_change(*a):
        write_state(f"TYPED:{var.get()}:CLICKS:{clicks[0]}")
    var.trace_add("write", on_change)
    entry = tk.Entry(root, textvariable=var, font=("Sans", 13))
    entry.place(x=20, y=20, width=380, height=45)
    entry.focus_set()
    lbl = tk.Label(root, text="READY", font=("Sans", 13))
    def on_btn():
        clicks[0] += 1
        st = f"APPLIED:{var.get()}:CLICKS:{clicks[0]}"
        lbl.config(text=st)
        write_state(st)
    btn = tk.Button(root, text="ApplyFix", command=on_btn, font=("Sans", 13))
    btn.place(x=20, y=80, width=380, height=60)
    lbl.place(x=20, y=155, width=380, height=32)
    root.after(100, lambda: write_state("READY"))
    root.after(40000, root.destroy)
    root.mainloop()
"#;
    std::fs::write(&script_path, py_gui).unwrap();

    let mut cmd = ProcessCommand::new("python3");
    cmd.arg(&script_path)
        .arg(&state_file)
        .env("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1")
        .env("GTK_MODULES", "gail:atk-bridge")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in cu::linux::desktop_env_vars() {
        cmd.env(k, v);
    }
    let child = cmd.spawn().expect("spawn python3 GTK/Tk GUI fixture");
    let _guard = ChildGuard(Some(child));

    // Wait for the real GUI window to map and write "READY"
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if std::fs::read_to_string(&state_file)
            .ok()
            .is_some_and(|s| s.starts_with("READY"))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    assert_eq!(
        std::fs::read_to_string(&state_file).unwrap_or_default(),
        "READY",
        "GUI fixture window did not initialize"
    );

    // Wait for window to appear in list_windows
    let mut handle = String::new();
    let mut win_geom = (0i32, 0i32, 0u32, 0u32);
    for _ in 0..30 {
        cu::invalidate_window_cache();
        let (ok, _, _, detail) = h.invoke(json!({ "operation": "list_windows" }));
        if ok {
            if let Some(w) = detail["windows"].as_array().and_then(|arr| {
                arr.iter().find(|w| {
                    w["title"]
                        .as_str()
                        .unwrap_or("")
                        .contains("RuneRealGuiFixture")
                })
            }) {
                handle = w["handle"].as_str().unwrap().to_string();
                win_geom = (
                    w["x"].as_i64().unwrap_or(0) as i32,
                    w["y"].as_i64().unwrap_or(0) as i32,
                    w["width"].as_u64().unwrap_or(0) as u32,
                    w["height"].as_u64().unwrap_or(0) as u32,
                );
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !handle.is_empty(),
        "RuneRealGuiFixture must appear in list_windows"
    );
    println!("Found real Linux GUI window: handle={handle} geom={win_geom:?}");

    // Path 1: AT-SPI2 semantic background actions (works on both X11 and Wayland!)
    let (ok_tree, _, _, tree_detail) = h.invoke(json!({
        "operation": "inspect_tree",
        "window_handle": handle
    }));
    let elements = tree_detail["elements"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    println!(
        "inspect_tree on RuneRealGuiFixture (ok={ok_tree}): {} element(s)",
        elements.len()
    );
    let has_atspi_apply = elements
        .iter()
        .any(|e| e["name"].as_str().unwrap_or("").contains("ApplyFix"));

    if has_atspi_apply {
        println!("Testing AT-SPI2 background semantic type_text + click...");
        let (ok_type, sum_type, _, det_type) = h.invoke(json!({
            "operation": "type_text",
            "window_handle": handle,
            "target_element": "RuneEntry",
            "text": "AtspiZeroSteal"
        }));
        assert!(ok_type, "AT-SPI type_text failed: {sum_type}");
        assert_eq!(det_type["delivery"], json!("accessibility_background"));

        let (ok_click, sum_click, _, det_click) = h.invoke(json!({
            "operation": "click",
            "window_handle": handle,
            "target_element": "ApplyFix"
        }));
        assert!(ok_click, "AT-SPI click failed: {sum_click}");
        assert_eq!(det_click["delivery"], json!("accessibility_background"));

        std::thread::sleep(Duration::from_millis(120));
        let state = std::fs::read_to_string(&state_file).unwrap_or_default();
        println!("GUI state file after AT-SPI background actions: {state}");
        assert_eq!(
            state, "APPLIED:AtspiZeroSteal:CLICKS:1",
            "real GTK3 app must record background AT-SPI text and button click"
        );
    }

    // Path 2: Live X11 / unlocked desktop screenshot + foreground pixel click & typing
    if backend == cu::DisplayBackend::LinuxX11 || !cu::linux::is_screen_locked() {
        let (ok_shot, sum_shot, content_shot, shot_detail) = h.invoke(json!({
            "operation": "screenshot",
            "window_handle": handle
        }));
        assert!(
            ok_shot,
            "window screenshot failed: {sum_shot} | {content_shot}"
        );
        let shot_w = shot_detail["width"].as_u64().unwrap_or(0) as i32;
        let shot_h = shot_detail["height"].as_u64().unwrap_or(0) as i32;
        let shot_path = shot_detail["path"].as_str().unwrap_or("");
        assert!(shot_w >= 200 && shot_h >= 120);
        assert_eq!(
            cu::png_dimensions(std::path::Path::new(shot_path)),
            Some((shot_w as u32, shot_h as u32))
        );
        println!("Captured real window screenshot: {shot_w}x{shot_h} at {shot_path}");

        // Human Anchor Window zero-focus-steal verification:
        // Focus `RuneRealGuiFixture` as the human's active work window, then launch a
        // visible Chrome CDP browser (`headless: false`) and verify the human's active
        // window stays focused and its geometry is not split!
        if cu::find_chrome_binary().is_some() {
            let (ok_f, _, _, _) = h.invoke(json!({
                "operation": "focus_window",
                "window_handle": handle
            }));
            if ok_f {
                std::thread::sleep(Duration::from_millis(180));
                cu::invalidate_window_cache();
                let anchor_before = cu::find_matching_window(Some(&handle));
                if anchor_before.as_ref().is_some_and(|w| w.active) {
                    let (ok_vis, sum_vis, cont_vis, det_vis) = h.invoke(json!({
                        "operation": "launch_chrome",
                        "chrome_profile": "rune-anchor-e2e",
                        "url": "data:text/html,<title>AnchorCheck</title><h1>ZeroSteal</h1>",
                        "headless": false
                    }));
                    assert!(
                        ok_vis,
                        "visible launch_chrome failed: {sum_vis} | {cont_vis}"
                    );
                    let vis_port = det_vis["debug_port"].as_u64().unwrap() as u16;
                    std::thread::sleep(Duration::from_millis(200));
                    cu::invalidate_window_cache();
                    let anchor_after = cu::find_matching_window(Some(&handle))
                        .expect("Human Anchor Window must remain present");
                    let _ = cu::browser_close(Some(vis_port));
                    assert!(
                        anchor_after.active,
                        "HUMAN ANCHOR FOCUS STEAL REGRESSION on {}: visible launch_chrome stole focus from `{}`!",
                        backend.as_str(),
                        anchor_after.title
                    );
                    println!(
                        "Verified 0% focus steal on {}: Human Anchor Window `{}` stayed active!",
                        backend.as_str(),
                        anchor_after.title
                    );
                }
            }
        }

        if backend == cu::DisplayBackend::LinuxX11 {
            // Test real X11 foreground pixel click + type_text inside the captured window image coordinates!
            let entry_x = shot_w / 2;
            let entry_y = 42;
            let btn_x = shot_w / 2;
            let btn_y = 110;
            let (ok_batch, sum_batch, content_batch, _) = h.invoke(json!({
                "operation": "batch",
                "window_handle": handle,
                "capture_after": true,
                "actions": [
                    { "operation": "click", "x": entry_x, "y": entry_y },
                    { "operation": "key_press", "key": "ctrl+a" },
                    { "operation": "key_press", "key": "BackSpace" },
                    { "operation": "type_text", "text": "X11PixelLive" },
                    { "operation": "click", "x": btn_x, "y": btn_y }
                ]
            }));
            assert!(
                ok_batch,
                "X11 foreground batch failed: {sum_batch} | {content_batch}"
            );
            std::thread::sleep(Duration::from_millis(180));
            let state = std::fs::read_to_string(&state_file).unwrap_or_default();
            println!("GUI state file after X11 foreground pixel batch: {state}");
            assert!(
                state.starts_with("APPLIED:X11PixelLive:CLICKS:"),
                "real GUI app must receive X11 pixel clicks and typed text, got: {state}"
            );
        }
    }
    println!("=== LINUX REAL DESKTOP GUI E2E PASSED 100% ===");
}

fn run_windows_native_gui_e2e(h: &mut CuHarness) {
    println!("=== 3. RUNNING WINDOWS REAL WINFORMS + UIA + WIN32 E2E ===");
    let state_file = h.root.join("win_gui_state.txt");
    let script_path = h.root.join("win_fixture.ps1");
    let state_str = state_file.display().to_string().replace('\'', "''");

    let ps_gui = format!(
        r#"
Add-Type -AssemblyName System.Windows.Forms,System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()
$stateFile = '{state_str}'
$form = New-Object System.Windows.Forms.Form
$form.Text = "RuneRealGuiFixture"
$form.Size = New-Object System.Drawing.Size(420, 260)
$form.StartPosition = [System.Windows.Forms.FormStartPosition]::Manual
$form.Location = New-Object System.Drawing.Point(80, 80)
$form.TopMost = $true

$box = New-Object System.Windows.Forms.TextBox
$box.Name = "RuneEntry"
$box.AccessibleName = "RuneEntry"
$box.Location = New-Object System.Drawing.Point(30, 30)
$box.Size = New-Object System.Drawing.Size(340, 32)
$form.Controls.Add($box)

$script:clicks = 0
$lbl = New-Object System.Windows.Forms.Label
$lbl.Name = "RuneStatus"
$lbl.AccessibleName = "RuneStatus"
$lbl.Text = "READY"
$lbl.Location = New-Object System.Drawing.Point(30, 140)
$lbl.Size = New-Object System.Drawing.Size(340, 32)
$form.Controls.Add($lbl)

$btn = New-Object System.Windows.Forms.Button
$btn.Name = "ApplyFix"
$btn.AccessibleName = "ApplyFix"
$btn.Text = "ApplyFix"
$btn.Location = New-Object System.Drawing.Point(30, 80)
$btn.Size = New-Object System.Drawing.Size(340, 44)
$btn.Add_Click({{
    $script:clicks += 1
    $st = "APPLIED:$($box.Text):CLICKS:$($script:clicks)"
    $lbl.Text = $st
    [System.IO.File]::WriteAllText($stateFile, $st)
}})
$form.Controls.Add($btn)

$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 40000
$timer.Add_Tick({{ $form.Close() }})
$timer.Start()

$form.Add_Shown({{
    [System.IO.File]::WriteAllText($stateFile, "READY")
}})
[void]$form.ShowDialog()
"#
    );
    std::fs::write(&script_path, ps_gui).unwrap();

    let child = ProcessCommand::new("powershell")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            script_path.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn Windows Forms GUI fixture");
    let _guard = ChildGuard(Some(child));

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if std::fs::read_to_string(&state_file)
            .ok()
            .is_some_and(|s| s.trim() == "READY")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        std::fs::read_to_string(&state_file)
            .unwrap_or_default()
            .trim(),
        "READY",
        "Windows Forms fixture did not become READY"
    );

    let mut handle = String::new();
    for _ in 0..30 {
        cu::invalidate_window_cache();
        let (ok, _, _, detail) = h.invoke(json!({ "operation": "list_windows" }));
        if ok {
            if let Some(w) = detail["windows"].as_array().and_then(|arr| {
                arr.iter().find(|w| {
                    w["title"]
                        .as_str()
                        .unwrap_or("")
                        .contains("RuneRealGuiFixture")
                })
            }) {
                handle = w["handle"].as_str().unwrap().to_string();
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !handle.is_empty(),
        "RuneRealGuiFixture HWND must appear in Windows list_windows"
    );
    println!("Found real Windows HWND: {handle}");

    // 1. Inspect UIA tree
    let (ok_tree, sum_tree, _, tree_detail) = h.invoke(json!({
        "operation": "inspect_tree",
        "window_handle": handle
    }));
    assert!(ok_tree, "Windows UIA inspect_tree failed: {sum_tree}");
    let elems = tree_detail["elements"].as_array().unwrap();
    println!(
        "Windows UIA inspect_tree returned {} element(s): {:?}",
        elems.len(),
        elems
    );
    assert!(
        elems
            .iter()
            .any(|e| e["name"].as_str().unwrap_or("").contains("ApplyFix")),
        "UIA tree must expose ApplyFix button"
    );

    // 2. Background UIA ValuePattern + InvokePattern
    let (ok_type, sum_type, content_type, det_type) = h.invoke(json!({
        "operation": "type_text",
        "window_handle": handle,
        "target_element": "RuneEntry",
        "text": "WinUIABackground"
    }));
    assert!(
        ok_type,
        "Windows UIA type_text failed: {sum_type} | {content_type}"
    );
    assert_eq!(det_type["delivery"], json!("accessibility_background"));

    let (ok_click, sum_click, content_click, det_click) = h.invoke(json!({
        "operation": "click",
        "window_handle": handle,
        "target_element": "ApplyFix"
    }));
    assert!(
        ok_click,
        "Windows UIA click failed: {sum_click} | {content_click}"
    );
    assert_eq!(det_click["delivery"], json!("accessibility_background"));

    std::thread::sleep(Duration::from_millis(150));
    let state = std::fs::read_to_string(&state_file)
        .unwrap_or_default()
        .trim()
        .to_string();
    println!("Windows GUI state after background UIA actions: {state}");
    assert_eq!(state, "APPLIED:WinUIABackground:CLICKS:1");

    // 3. Background PrintWindow screenshot
    let (ok_shot, sum_shot, content_shot, shot_detail) = h.invoke(json!({
        "operation": "screenshot",
        "window_handle": handle
    }));
    assert!(
        ok_shot,
        "Windows screenshot failed: {sum_shot} | {content_shot}"
    );
    let shot_path = shot_detail["path"].as_str().unwrap();
    let dims = cu::png_dimensions(std::path::Path::new(shot_path))
        .expect("Windows PrintWindow PNG must have valid IHDR dimensions");
    assert!(dims.0 >= 200 && dims.1 >= 120);

    // 4. Human Anchor Window zero-focus-steal check (`SW_SHOWNOACTIVATE`):
    // Focus `RuneRealGuiFixture` as the human's active window, then launch `notepad.exe`
    // via `launch_app` and verify `RuneRealGuiFixture` NEVER loses foreground focus!
    let (ok_foc, _, _, _) = h.invoke(json!({
        "operation": "focus_window",
        "window_handle": handle
    }));
    assert!(ok_foc);
    std::thread::sleep(Duration::from_millis(150));
    cu::invalidate_window_cache();
    if cu::find_matching_window(Some(&handle)).is_some_and(|w| w.active) {
        let (ok_np, sum_np, cont_np, det_np) = h.invoke(json!({
            "operation": "launch_app",
            "app": "notepad.exe"
        }));
        assert!(
            ok_np,
            "Windows launch_app notepad.exe failed: {sum_np} | {cont_np}"
        );
        std::thread::sleep(Duration::from_millis(200));
        cu::invalidate_window_cache();
        let anchor_now = cu::find_matching_window(Some(&handle))
            .expect("Windows Human Anchor Window must exist");
        if let Some(np_pid) = det_np["pid"].as_u64() {
            let _ = ProcessCommand::new("taskkill")
                .args(["/F", "/T", "/PID", &np_pid.to_string()])
                .status();
        }
        assert!(
            anchor_now.active,
            "WINDOWS FOCUS STEAL REGRESSION: `launch_app` stole foreground focus from Human Anchor Window!"
        );
        println!("Verified Windows SW_SHOWNOACTIVATE 0% focus steal on Human Anchor Window!");
    }

    // 5. Native Win32 `SendInput` foreground pixel click + Unicode typing batch
    let win_info = cu::find_matching_window(Some(&handle)).expect("WinForms window info");
    let edit_el = elems
        .iter()
        .find(|e| e["editable"].as_bool() == Some(true))
        .expect("editable Edit element in UIA tree");
    let apply_el = elems
        .iter()
        .find(|e| e["name"].as_str().unwrap_or("").contains("ApplyFix"))
        .expect("ApplyFix Button element in UIA tree");
    let shot_w = shot_detail["width"].as_u64().unwrap_or(dims.0 as u64) as f64;
    let shot_h = shot_detail["height"].as_u64().unwrap_or(dims.1 as u64) as f64;
    let to_img = |el: &Value| -> (i32, i32) {
        let cx =
            el["x"].as_i64().unwrap_or(0) as f64 + el["width"].as_u64().unwrap_or(0) as f64 / 2.0;
        let cy =
            el["y"].as_i64().unwrap_or(0) as f64 + el["height"].as_u64().unwrap_or(0) as f64 / 2.0;
        let ix =
            ((cx - win_info.x as f64) * shot_w / (win_info.width.max(1) as f64)).round() as i32;
        let iy =
            ((cy - win_info.y as f64) * shot_h / (win_info.height.max(1) as f64)).round() as i32;
        (ix, iy)
    };
    let (entry_x, entry_y) = to_img(edit_el);
    let (btn_x, btn_y) = to_img(apply_el);
    let (ok_fg, sum_fg, cont_fg, _) = h.invoke(json!({
        "operation": "batch",
        "window_handle": handle,
        "actions": [
            { "operation": "click", "x": entry_x, "y": entry_y },
            { "operation": "wait", "wait_ms": 60 },
            { "operation": "key_press", "key": "ctrl+a" },
            { "operation": "key_press", "key": "BackSpace" },
            { "operation": "type_text", "text": "WinSendInputFFI" },
            { "operation": "wait", "wait_ms": 60 },
            { "operation": "click", "x": btn_x, "y": btn_y }
        ]
    }));
    assert!(
        ok_fg,
        "Windows native SendInput batch failed: {sum_fg} | {cont_fg}"
    );
    std::thread::sleep(Duration::from_millis(180));
    let state_fg = std::fs::read_to_string(&state_file)
        .unwrap_or_default()
        .trim()
        .to_string();
    println!("Windows GUI state after native SendInput FFI batch: {state_fg}");
    assert!(
        state_fg.starts_with("APPLIED:WinSendInputFFI:CLICKS:"),
        "Windows native SendInput FFI must type and click into real WinForms app (got {state_fg})"
    );
    println!("=== WINDOWS REAL WINFORMS + UIA + NATIVE SENDINPUT E2E PASSED 100% ===");
}

fn run_macos_native_gui_e2e(h: &mut CuHarness) {
    println!("=== 3. RUNNING MACOS NATIVE COREGRAPHICS FFI & TCC TRUTH E2E ===");
    let (ok_st, _, _, st_detail) = h.invoke(json!({ "operation": "status" }));
    assert!(ok_st);
    let screen_tcc = st_detail["screenshot"].as_bool().unwrap_or(false);
    let ax_tcc = st_detail["accessibility"].as_bool().unwrap_or(false);
    println!("macOS TCC permissions: ScreenRecording={screen_tcc}, Accessibility={ax_tcc}");

    // Launch a real macOS application (Calculator) so at least one normal layer-0 window exists.
    let (ok_launch, sum_launch, content_launch, _launch_det) = h.invoke(json!({
        "operation": "launch_app",
        "app": "Calculator"
    }));
    println!("macOS launch_app Calculator: ok={ok_launch} {sum_launch} | {content_launch}");
    std::thread::sleep(Duration::from_millis(800));

    // Native CoreGraphics FFI `CGWindowListCopyWindowInfo` works without Python/PyObjC and without TCC!
    let (ok_wins, sum_wins, content_wins, wins_detail) =
        h.invoke(json!({ "operation": "list_windows" }));
    assert!(
        ok_wins,
        "macOS CoreGraphics FFI list_windows failed: {sum_wins} | {content_wins}"
    );
    println!(
        "macOS native CoreGraphics FFI list_windows: {}",
        wins_detail["windows"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0)
    );

    // Honest TCC verification: never pretend screenshot or AX succeeded if TCC is ungranted.
    let (ok_shot, _sum_shot, content_shot, shot_detail) =
        h.invoke(json!({ "operation": "screenshot" }));
    if screen_tcc {
        assert!(
            ok_shot,
            "macOS screenshot with TCC granted failed: {content_shot}"
        );
        let p = shot_detail["path"].as_str().unwrap();
        assert!(cu::png_dimensions(std::path::Path::new(p)).is_some());
    } else if !ok_shot {
        assert!(
            content_shot.contains("Screen Recording")
                || content_shot.contains("CGPreflightScreenCaptureAccess")
                || content_shot.contains("screencapture"),
            "macOS without Screen Recording TCC must report honest TCC reason: {content_shot}"
        );
        println!("Verified honest macOS Screen Recording TCC refusal: {content_shot}");
    }

    let (ok_tree, _sum_tree, content_tree, tree_det) = h.invoke(json!({
        "operation": "inspect_tree",
        "window_handle": "Calculator"
    }));
    if ax_tcc {
        assert!(
            ok_tree,
            "macOS inspect_tree with AXIsProcessTrusted=true failed: {content_tree}"
        );
        let elems = tree_det["elements"].as_array().cloned().unwrap_or_default();
        println!(
            "macOS native AXUIElement inspect_tree on Calculator returned {} element(s)",
            elems.len()
        );
        // If Calculator exposes its buttons via AX, press 7 * 6 = in 100% background via AXPress!
        let has_seven = elems.iter().any(|e| {
            let n = e["name"].as_str().unwrap_or("");
            n.eq_ignore_ascii_case("7") || n.eq_ignore_ascii_case("Seven")
        });
        if has_seven {
            let find_btn = |names: &[&str]| -> Option<String> {
                for &cand in names {
                    if let Some(el) = elems.iter().find(|e| {
                        let n = e["name"].as_str().unwrap_or("");
                        n.eq_ignore_ascii_case(cand)
                            || n.to_ascii_lowercase().contains(&cand.to_ascii_lowercase())
                    }) {
                        return Some(el["name"].as_str().unwrap().to_string());
                    }
                }
                None
            };
            if let (Some(b7), Some(bm), Some(b6), Some(be)) = (
                find_btn(&["7", "Seven"]),
                find_btn(&["multiply", "×", "*"]),
                find_btn(&["6", "Six"]),
                find_btn(&["equals", "="]),
            ) {
                for btn in [b7, bm, b6, be] {
                    let (ok_c, sum_c, _, det_c) = h.invoke(json!({
                        "operation": "click",
                        "window_handle": "Calculator",
                        "target_element": btn
                    }));
                    assert!(ok_c, "macOS AXPress on Calculator `{btn}` failed: {sum_c}");
                    assert_eq!(det_c["delivery"], json!("accessibility_background"));
                    std::thread::sleep(Duration::from_millis(80));
                }
                let (_, _, _, after_tree) = h.invoke(json!({
                    "operation": "inspect_tree",
                    "window_handle": "Calculator"
                }));
                let vals: Vec<String> = after_tree["elements"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|e| {
                        e["value"]
                            .as_str()
                            .or_else(|| e["name"].as_str())
                            .map(str::to_string)
                    })
                    .filter(|s| s.contains("42"))
                    .collect();
                println!("macOS Calculator background AXPress 7*6= values containing 42: {vals:?}");
                assert!(
                    !vals.is_empty(),
                    "macOS Calculator display must show 42 after background AXPress 7 * 6 ="
                );
            }
        }
    } else {
        assert!(
            !ok_tree,
            "macOS without Accessibility TCC must not fake inspect_tree success"
        );
        assert!(
            content_tree.contains("AXIsProcessTrusted"),
            "macOS without Accessibility TCC must name AXIsProcessTrusted: {content_tree}"
        );
        println!("Verified honest macOS Accessibility TCC refusal: {content_tree}");
    }
    let _ = ProcessCommand::new("killall").arg("Calculator").status();
    println!("=== MACOS NATIVE FFI & TCC TRUTH E2E PASSED 100% ===");
}
