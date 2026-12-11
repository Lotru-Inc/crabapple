//! Throwaway spike: a WebDriver server (the Appium XCUITest subset that
//! `agent-device`'s hosted-WebDriver engine calls) in front of an x86sim device.
//!
//! Reading the screen, screenshots, text and app lifecycle go through the x86sim
//! command line; touches go to the device's documented `simhid.sock` line protocol.
//! Nothing here is linked against or copied from x86sim.
//!
//!   wd-bridge --x86sim /path/to/x86sim [--listen 127.0.0.1:7392] [--phone NAME]
//!
//! `--phone` is the device a session gets when its capabilities name none
//! (`appium:deviceName`).

use std::{
    collections::HashMap,
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{Method, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use base64::Engine;
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt, net::UnixStream, process::Command, sync::Mutex, time::sleep};

/// The W3C key every element reference is returned under.
const ELEMENT_KEY: &str = "element-6066-11e4-a52e-4f735466cecf";
/// simhid drops a touch line that follows the previous one within 16 ms unless
/// the contact changed, so moves are spaced a little wider than that.
const MOVE_STEP_MS: u64 = 20;
/// How long a tap's finger stays down.
const TAP_HOLD_MS: u64 = 40;
/// x86sim's acting commands wait for the screen to settle and print it, about
/// 4 s each. The client reads the screen itself, so that is switched off (60 ms).
const QUIET: (&str, &str) = ("--after", "none");
/// How long a launched app gets to show its first readable screen. The first
/// launch after an install was seen taking about 30 s here.
const LAUNCH_WAIT_SECS: u64 = 90;

struct Config {
    x86sim: PathBuf,
    default_phone: Option<String>,
}

struct Session {
    phone: String,
    dir: PathBuf,
    /// Screen size in points, which is the unit WebDriver clients use on iOS.
    points: (f64, f64),
    /// Serialises touch sequences so two requests cannot interleave fingers.
    touch: Mutex<()>,
}

struct App {
    cfg: Config,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    counter: AtomicU64,
}

type Shared = Arc<App>;

struct WdError {
    status: StatusCode,
    error: &'static str,
    message: String,
}

impl WdError {
    fn new(status: StatusCode, error: &'static str, message: impl Into<String>) -> Self {
        Self { status, error, message: message.into() }
    }
    fn unknown(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "unknown error", message)
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid argument", message)
    }
    fn unsupported(what: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, "unknown command", format!("{what} is not implemented"))
    }
}

impl IntoResponse for WdError {
    fn into_response(self) -> Response {
        let body = json!({"value": {"error": self.error, "message": self.message, "stacktrace": ""}});
        (self.status, Json(body)).into_response()
    }
}

type WdResult = Result<Json<Value>, WdError>;

fn ok(value: Value) -> WdResult {
    Ok(Json(json!({ "value": value })))
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(x86sim) = flag(&args, "--x86sim").or_else(|| std::env::var("X86SIM").ok()) else {
        eprintln!("usage: wd-bridge --x86sim /path/to/x86sim [--listen 127.0.0.1:7392] [--phone NAME]");
        std::process::exit(2);
    };
    let listen = flag(&args, "--listen").unwrap_or_else(|| "127.0.0.1:7392".into());
    let app = Arc::new(App {
        cfg: Config { x86sim: x86sim.into(), default_phone: flag(&args, "--phone") },
        sessions: Mutex::new(HashMap::new()),
        counter: AtomicU64::new(1),
    });

    let router = Router::new()
        .route("/status", get(status))
        .route("/session", post(create_session))
        .route("/session/{sid}", delete(delete_session))
        .route("/session/{sid}/source", get(source))
        .route("/session/{sid}/screenshot", get(screenshot))
        .route("/session/{sid}/window/rect", get(window_rect))
        .route("/session/{sid}/actions", post(actions).delete(release_actions))
        .route("/session/{sid}/keys", post(keys))
        .route("/session/{sid}/element/active", get(active_element))
        .route("/session/{sid}/element/{eid}/rect", get(element_rect))
        .route("/session/{sid}/element/{eid}/clear", post(element_clear))
        .route("/session/{sid}/element/{eid}/value", post(element_value))
        .route("/session/{sid}/appium/device/activate_app", post(activate_app))
        .route("/session/{sid}/appium/device/terminate_app", post(terminate_app))
        .route("/session/{sid}/appium/device/install_app", post(install_app))
        .route("/session/{sid}/appium/device/is_keyboard_shown", get(keyboard_shown))
        .route("/session/{sid}/execute/sync", post(execute))
        .route("/session/{sid}/back", post(back))
        .route("/session/{sid}/orientation", post(orientation))
        .route("/session/{sid}/rotation", post(rotation))
        .fallback(fallback)
        .layer(middleware::from_fn(log_requests))
        .with_state(app);

    let listener = tokio::net::TcpListener::bind(&listen).await.expect("bind the listen address");
    eprintln!("wd-bridge listening on http://{listen}/");
    axum::serve(listener, router).await.expect("serve");
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

/// One line per request, so a run shows exactly which routes a client needs.
async fn log_requests(req: Request, next: Next) -> Response {
    let (method, path, start) = (req.method().clone(), req.uri().path().to_string(), Instant::now());
    let res = next.run(req).await;
    eprintln!("{} {} -> {} in {} ms", method, path, res.status().as_u16(), start.elapsed().as_millis());
    res
}

async fn fallback(method: Method, uri: Uri) -> WdError {
    WdError::unsupported(&format!("{method} {}", uri.path()))
}

async fn status() -> WdResult {
    ok(json!({"ready": true, "message": "wd-bridge spike", "build": {"version": env!("CARGO_PKG_VERSION")}}))
}

// ---- x86sim ---------------------------------------------------------------

/// Runs one x86sim command and returns its stdout. A non-zero exit is an error
/// that carries what the command said.
async fn x86sim(cfg: &Config, phone: Option<&str>, args: &[&str], secs: u64) -> Result<String, WdError> {
    let mut cmd = Command::new(&cfg.x86sim);
    if let Some(phone) = phone {
        cmd.args(["--phone", phone]);
    }
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let what = args.first().copied().unwrap_or("x86sim");
    let out = tokio::time::timeout(Duration::from_secs(secs), cmd.output())
        .await
        .map_err(|_| WdError::new(StatusCode::INTERNAL_SERVER_ERROR, "timeout", format!("x86sim {what} did not finish in {secs} s")))?
        .map_err(|e| WdError::unknown(format!("could not run x86sim: {e}")))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(WdError::unknown(format!("x86sim {what} failed: {} {}", stderr.trim(), stdout.trim())));
    }
    Ok(stdout)
}

async fn snapshot(app: &App, s: &Session) -> Result<Value, WdError> {
    let text = x86sim(&app.cfg, Some(&s.phone), &["snapshot", "--json"], 30).await?;
    serde_json::from_str(&text).map_err(|e| WdError::unknown(format!("x86sim snapshot was not JSON: {e}")))
}

fn valid_phone(name: &str) -> bool {
    !name.is_empty() && !name.starts_with(['-', '.']) && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

async fn session(app: &App, sid: &str) -> Result<Arc<Session>, WdError> {
    app.sessions
        .lock()
        .await
        .get(sid)
        .cloned()
        .ok_or_else(|| WdError::new(StatusCode::NOT_FOUND, "invalid session id", format!("no session {sid}")))
}

// ---- sessions ---------------------------------------------------------------

async fn create_session(State(app): State<Shared>, Json(body): Json<Value>) -> WdResult {
    let caps = &body["capabilities"]["alwaysMatch"];
    let wanted = ["appium:deviceName", "deviceName"].iter().find_map(|k| caps[*k].as_str()).map(str::to_string);
    let not_created = |m: String| WdError::new(StatusCode::INTERNAL_SERVER_ERROR, "session not created", m);
    let phone = wanted
        .or_else(|| app.cfg.default_phone.clone())
        .ok_or_else(|| not_created("the capabilities name no appium:deviceName and wd-bridge has no --phone".into()))?;
    if !valid_phone(&phone) {
        return Err(not_created(format!("not a device name: {phone}")));
    }

    let dir = PathBuf::from(x86sim(&app.cfg, None, &["device", "path", &phone], 15).await?.trim());
    let env = std::fs::read_to_string(dir.join("sim.env")).unwrap_or_default();
    let env_value = |key: &str| env.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).map(str::to_string);

    let mut s = Session { phone: phone.clone(), dir, points: (0.0, 0.0), touch: Mutex::new(()) };
    // The first read also proves the device is booted and its screen reader answers.
    let snap = snapshot(&app, &s).await.map_err(|e| not_created(format!("{phone} is not usable: {}", e.message)))?;
    s.points = match (snap["screen"][0].as_f64(), snap["screen"][1].as_f64()) {
        (Some(w), Some(h)) if w > 0.0 && h > 0.0 => (w, h),
        _ => return Err(not_created(format!("x86sim reported no screen size for {phone}"))),
    };

    let sid = format!("crab-{:x}-{}", std::process::id(), app.counter.fetch_add(1, Ordering::Relaxed));
    app.sessions.lock().await.insert(sid.clone(), Arc::new(s));
    ok(json!({
        "sessionId": sid,
        "capabilities": {
            "platformName": "iOS",
            "appium:automationName": "XCUITest",
            "appium:deviceName": phone,
            "appium:platformVersion": env_value("SIMULATOR_RUNTIME_VERSION"),
            "appium:udid": env_value("SIMULATOR_UDID"),
        }
    }))
}

async fn delete_session(State(app): State<Shared>, Path(sid): Path<String>) -> WdResult {
    app.sessions.lock().await.remove(&sid);
    ok(Value::Null)
}

// ---- reading the screen -----------------------------------------------------

async fn source(State(app): State<Shared>, Path(sid): Path<String>) -> WdResult {
    let s = session(&app, &sid).await?;
    let snap = snapshot(&app, &s).await?;
    ok(Value::String(source_xml(&snap, s.points)))
}

/// x86sim's flat element list as the XML an XCUITest driver returns: one
/// application element the size of the screen, with every element under it.
fn source_xml(snap: &Value, points: (f64, f64)) -> String {
    let front = snap["front"][0].as_str().unwrap_or("");
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<AppiumAUT>\n");
    xml.push_str(&format!(
        "  <XCUIElementTypeApplication type=\"XCUIElementTypeApplication\" name=\"{0}\" label=\"{0}\" enabled=\"true\" visible=\"true\" x=\"0\" y=\"0\" width=\"{1}\" height=\"{2}\">\n",
        esc(front), points.0, points.1
    ));
    for el in snap["elements"].as_array().map(Vec::as_slice).unwrap_or_default() {
        let kind = element_type(el["role"].as_str().unwrap_or(""));
        let label = el["label"].as_str().unwrap_or("");
        let name = el["id"].as_str().filter(|s| !s.is_empty()).unwrap_or(label);
        let mut attrs = format!("type=\"XCUIElementType{kind}\"");
        for (key, value) in [("name", name), ("label", label), ("value", el["value"].as_str().unwrap_or(""))] {
            if !value.is_empty() {
                attrs.push_str(&format!(" {key}=\"{}\"", esc(value)));
            }
        }
        attrs.push_str(&format!(" enabled=\"{}\" visible=\"true\" accessible=\"true\"", !has_state(el, "disabled")));
        for state in ["focused", "selected"] {
            if has_state(el, state) {
                attrs.push_str(&format!(" {state}=\"true\""));
            }
        }
        if let Some([x, y, w, h]) = frame(el) {
            attrs.push_str(&format!(" x=\"{x}\" y=\"{y}\" width=\"{w}\" height=\"{h}\""));
        }
        xml.push_str(&format!("    <XCUIElementType{kind} {attrs}/>\n"));
    }
    xml.push_str("  </XCUIElementTypeApplication>\n</AppiumAUT>\n");
    xml
}

fn element_type(role: &str) -> &'static str {
    match role {
        "text" => "StaticText",
        "textfield" => "TextField",
        "securetextfield" | "password" => "SecureTextField",
        "searchfield" => "SearchField",
        "textview" => "TextView",
        "button" | "tab" => "Button",
        "icon" => "Icon",
        "key" => "Key",
        "image" => "Image",
        "switch" | "toggle" => "Switch",
        "slider" => "Slider",
        "link" => "Link",
        "cell" => "Cell",
        "alert" => "Alert",
        "picker" => "Picker",
        _ => "Other",
    }
}

fn has_state(el: &Value, state: &str) -> bool {
    el[state].as_bool() == Some(true)
        || el["states"].as_array().is_some_and(|a| a.iter().any(|s| s.as_str() == Some(state)))
}

fn frame(el: &Value) -> Option<[f64; 4]> {
    let f = el["frame"].as_array()?;
    Some([f.first()?.as_f64()?, f.get(1)?.as_f64()?, f.get(2)?.as_f64()?, f.get(3)?.as_f64()?])
}

fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' => out.push_str("&#10;"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

async fn screenshot(State(app): State<Shared>, Path(sid): Path<String>) -> WdResult {
    let s = session(&app, &sid).await?;
    let file = std::env::temp_dir().join(format!("wd-bridge-{}-{}.png", std::process::id(), app.counter.fetch_add(1, Ordering::Relaxed)));
    let shot = x86sim(&app.cfg, Some(&s.phone), &["screenshot", &file.to_string_lossy()], 30).await;
    let bytes = std::fs::read(&file);
    let _ = std::fs::remove_file(&file);
    shot?;
    let bytes = bytes.map_err(|e| WdError::unknown(format!("x86sim wrote no screenshot: {e}")))?;
    ok(Value::String(base64::engine::general_purpose::STANDARD.encode(bytes)))
}

async fn window_rect(State(app): State<Shared>, Path(sid): Path<String>) -> WdResult {
    let s = session(&app, &sid).await?;
    ok(json!({"x": 0, "y": 0, "width": s.points.0, "height": s.points.1}))
}

async fn keyboard_shown(State(app): State<Shared>, Path(sid): Path<String>) -> WdResult {
    let s = session(&app, &sid).await?;
    let snap = snapshot(&app, &s).await?;
    let keys = snap["elements"].as_array().is_some_and(|a| a.iter().any(|e| e["role"] == "key"));
    ok(Value::Bool(keys))
}

// ---- elements (only what `fill` needs: the focused one) -----------------------

async fn active_element(State(app): State<Shared>, Path(sid): Path<String>) -> WdResult {
    let s = session(&app, &sid).await?;
    let snap = snapshot(&app, &s).await?;
    let focused = snap["elements"].as_array().and_then(|a| a.iter().find(|e| has_state(e, "focused")));
    match focused.and_then(|e| e["ref"].as_str()) {
        Some(id) => ok(json!({ ELEMENT_KEY: id })),
        None => Err(WdError::new(StatusCode::NOT_FOUND, "no such element", "nothing has the keyboard focus")),
    }
}

async fn element_rect(State(app): State<Shared>, Path((sid, eid)): Path<(String, String)>) -> WdResult {
    let s = session(&app, &sid).await?;
    let snap = snapshot(&app, &s).await?;
    let found = snap["elements"].as_array().and_then(|a| a.iter().find(|e| e["ref"].as_str() == Some(eid.as_str())));
    match found.and_then(frame) {
        Some([x, y, width, height]) => ok(json!({"x": x, "y": y, "width": width, "height": height})),
        None => Err(WdError::new(StatusCode::NOT_FOUND, "no such element", format!("element {eid} is not on the screen"))),
    }
}

async fn element_clear(State(app): State<Shared>, Path((sid, _eid)): Path<(String, String)>) -> WdResult {
    let s = session(&app, &sid).await?;
    // The client only clears the element it just focused, so the keys land there.
    x86sim(&app.cfg, Some(&s.phone), &["key", "cmd+a", QUIET.0, QUIET.1], 30).await?;
    x86sim(&app.cfg, Some(&s.phone), &["key", "delete", QUIET.0, QUIET.1], 30).await?;
    ok(Value::Null)
}

async fn element_value(State(app): State<Shared>, Path((sid, _eid)): Path<(String, String)>, Json(body): Json<Value>) -> WdResult {
    let s = session(&app, &sid).await?;
    type_text(&app, &s, &text_of(&body)).await
}

async fn keys(State(app): State<Shared>, Path(sid): Path<String>, Json(body): Json<Value>) -> WdResult {
    let s = session(&app, &sid).await?;
    type_text(&app, &s, &text_of(&body)).await
}

fn text_of(body: &Value) -> String {
    match (&body["text"], &body["value"]) {
        (Value::String(text), _) => text.clone(),
        (_, Value::Array(chars)) => chars.iter().filter_map(Value::as_str).collect(),
        _ => String::new(),
    }
}

async fn type_text(app: &App, s: &Session, text: &str) -> WdResult {
    if text == "\n" || text == "\r" {
        x86sim(&app.cfg, Some(&s.phone), &["key", "return", QUIET.0, QUIET.1], 30).await?;
    } else if !text.is_empty() {
        x86sim(&app.cfg, Some(&s.phone), &["type", text, QUIET.0, QUIET.1], 60).await?;
    }
    ok(Value::Null)
}

// ---- touches ------------------------------------------------------------------

async fn actions(State(app): State<Shared>, Path(sid): Path<String>, Json(body): Json<Value>) -> WdResult {
    let s = session(&app, &sid).await?;
    let sources = body["actions"].as_array().ok_or_else(|| WdError::invalid("actions must be a list"))?;
    let pointers: Vec<&Value> = sources.iter().filter(|a| a["type"] == "pointer").collect();
    let [pointer] = pointers.as_slice() else {
        return Err(WdError::unsupported(&format!("a gesture with {} fingers", pointers.len())));
    };
    let steps = touch_plan(pointer["actions"].as_array().map(Vec::as_slice).unwrap_or_default(), s.points)?;

    let _one_at_a_time = s.touch.lock().await;
    let mut hid = UnixStream::connect(s.dir.join("data/simhid.sock"))
        .await
        .map_err(|e| WdError::unknown(format!("could not open the input socket of {}: {e}", s.phone)))?;
    for step in steps {
        match step {
            Step::Wait(ms) => sleep(Duration::from_millis(ms)).await,
            Step::Line(line) => hid
                .write_all(format!("{line}\n").as_bytes())
                .await
                .map_err(|e| WdError::unknown(format!("the input socket of {} closed: {e}", s.phone)))?,
        }
    }
    ok(Value::Null)
}

async fn release_actions(State(app): State<Shared>, Path(sid): Path<String>) -> WdResult {
    session(&app, &sid).await?;
    ok(Value::Null)
}

#[derive(Debug, PartialEq)]
enum Step {
    Line(String),
    Wait(u64),
}

/// One finger's W3C pointer actions as simhid lines and the waits between them.
/// WebDriver gives points; simhid takes 0..1 of the screen.
fn touch_plan(actions: &[Value], points: (f64, f64)) -> Result<Vec<Step>, WdError> {
    let at = |(x, y): (f64, f64)| format!("{:.5} {:.5}", (x / points.0).clamp(0.0, 1.0), (y / points.1).clamp(0.0, 1.0));
    let mut steps = Vec::new();
    let (mut pos, mut down, mut held_since_down) = ((0.0, 0.0), false, 0u64);
    for action in actions {
        let duration = action["duration"].as_u64().unwrap_or(0);
        match action["type"].as_str() {
            Some("pointerMove") => {
                let to = match (action["x"].as_f64(), action["y"].as_f64()) {
                    (Some(x), Some(y)) => (x, y),
                    _ => return Err(WdError::invalid("pointerMove needs x and y")),
                };
                if down {
                    let count = (duration / MOVE_STEP_MS).max(1);
                    for i in 1..=count {
                        let t = i as f64 / count as f64;
                        steps.push(Step::Wait((duration / count).max(MOVE_STEP_MS)));
                        steps.push(Step::Line(format!("touch move {}", at((pos.0 + (to.0 - pos.0) * t, pos.1 + (to.1 - pos.1) * t)))));
                    }
                    held_since_down += duration.max(MOVE_STEP_MS);
                }
                pos = to;
            }
            Some("pointerDown") => {
                steps.push(Step::Line(format!("touch down {}", at(pos))));
                (down, held_since_down) = (true, 0);
            }
            Some("pointerUp") => {
                if held_since_down < TAP_HOLD_MS {
                    steps.push(Step::Wait(TAP_HOLD_MS - held_since_down));
                }
                steps.push(Step::Line(format!("touch up {}", at(pos))));
                down = false;
            }
            Some("pause") => {
                steps.push(Step::Wait(duration));
                held_since_down += duration;
            }
            other => return Err(WdError::invalid(format!("unknown pointer action {other:?}"))),
        }
    }
    if down {
        steps.push(Step::Line(format!("touch up {}", at(pos))));
    }
    Ok(steps)
}

// ---- apps, buttons and the rest ------------------------------------------------

fn app_id(body: &Value) -> Result<String, WdError> {
    ["appId", "bundleId"]
        .iter()
        .find_map(|k| body[*k].as_str())
        .filter(|id| !id.is_empty() && !id.starts_with('-'))
        .map(str::to_string)
        .ok_or_else(|| WdError::invalid("appId is required"))
}

async fn activate_app(State(app): State<Shared>, Path(sid): Path<String>, Json(body): Json<Value>) -> WdResult {
    let s = session(&app, &sid).await?;
    launch(&app, &s, &app_id(&body)?).await?;
    ok(Value::Null)
}

/// Launches an app and waits until it is in front and has drawn something.
/// x86sim's `launch` returns as soon as the process exists, seconds before a
/// cold app shows its first screen, and a client that reads the screen in that
/// gap sees an empty one. An XCUITest driver blocks here too.
async fn launch(app: &App, s: &Session, bundle: &str) -> Result<(), WdError> {
    x86sim(&app.cfg, Some(&s.phone), &["launch", bundle], 120).await?;
    let deadline = Instant::now() + Duration::from_secs(LAUNCH_WAIT_SECS);
    loop {
        let snap = snapshot(app, s).await?;
        let in_front = snap["front"].as_array().is_some_and(|f| f.iter().any(|b| b == bundle));
        let drawn = snap["elements"].as_array().is_some_and(|a| a.iter().any(|e| e["app"] == bundle));
        if in_front && drawn {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(WdError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "timeout",
                format!("{bundle} was launched but showed nothing readable in {LAUNCH_WAIT_SECS} s"),
            ));
        }
        sleep(Duration::from_millis(250)).await;
    }
}

async fn terminate_app(State(app): State<Shared>, Path(sid): Path<String>, Json(body): Json<Value>) -> WdResult {
    let s = session(&app, &sid).await?;
    ok(Value::Bool(terminate(&app, &s, &app_id(&body)?).await?))
}

/// Stops an app. Like an XCUITest driver, answers false when it was not running;
/// x86sim reports that case as a failed command.
async fn terminate(app: &App, s: &Session, bundle: &str) -> Result<bool, WdError> {
    match x86sim(&app.cfg, Some(&s.phone), &["terminate", bundle], 60).await {
        Ok(_) => Ok(true),
        Err(e) if e.message.contains("found nothing to terminate") => Ok(false),
        Err(e) => Err(e),
    }
}

async fn install_app(State(app): State<Shared>, Path(sid): Path<String>, Json(body): Json<Value>) -> WdResult {
    let s = session(&app, &sid).await?;
    let path = body["appPath"].as_str().filter(|p| !p.starts_with('-')).ok_or_else(|| WdError::invalid("appPath is required"))?;
    x86sim(&app.cfg, Some(&s.phone), &["install", path], 600).await?;
    ok(Value::Null)
}

async fn execute(State(app): State<Shared>, Path(sid): Path<String>, Json(body): Json<Value>) -> WdResult {
    let s = session(&app, &sid).await?;
    let script = body["script"].as_str().unwrap_or("").replace(' ', "");
    let arg = &body["args"][0];
    let run = |args: Vec<String>| {
        let (app, s) = (app.clone(), s.clone());
        async move {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            x86sim(&app.cfg, Some(&s.phone), &args, 120).await
        }
    };
    match script.as_str() {
        "mobile:pressButton" => {
            let button = match arg["name"].as_str() {
                Some("home") => "home",
                Some("volumeup") => "volup",
                Some("volumedown") => "voldown",
                other => return Err(WdError::invalid(format!("unknown button {other:?}"))),
            };
            run(vec!["button".into(), button.into()]).await?;
            ok(Value::Null)
        }
        // 187 is the app switcher in the client's key table.
        "mobile:pressKey" if arg["keycode"] == 187 => {
            run(vec!["appswitcher".into()]).await?;
            ok(Value::Null)
        }
        "mobile:activateApp" => {
            launch(&app, &s, &app_id(arg)?).await?;
            ok(Value::Null)
        }
        "mobile:terminateApp" => ok(Value::Bool(terminate(&app, &s, &app_id(arg)?).await?)),
        "mobile:deepLink" => {
            let url = arg["url"].as_str().filter(|u| !u.starts_with('-')).ok_or_else(|| WdError::invalid("url is required"))?;
            run(vec!["openurl".into(), url.into()]).await?;
            ok(Value::Null)
        }
        "mobile:getClipboard" => ok(Value::String(run(vec!["pbpaste".into()]).await?)),
        "mobile:setClipboard" => {
            run(vec!["pbcopy".into(), arg["content"].as_str().unwrap_or("").into()]).await?;
            ok(Value::Null)
        }
        _ => Err(WdError::unsupported(body["script"].as_str().unwrap_or("this script"))),
    }
}

async fn back(State(app): State<Shared>, Path(sid): Path<String>) -> WdResult {
    let s = session(&app, &sid).await?;
    x86sim(&app.cfg, Some(&s.phone), &["swipe", "back", QUIET.0, QUIET.1], 60).await?;
    ok(Value::Null)
}

async fn orientation(State(app): State<Shared>, Path(sid): Path<String>, Json(body): Json<Value>) -> WdResult {
    let name = match body["orientation"].as_str().map(str::to_ascii_uppercase).as_deref() {
        Some("PORTRAIT") => "portrait",
        Some("LANDSCAPE") => "landscapeLeft",
        other => return Err(WdError::invalid(format!("unknown orientation {other:?}"))),
    };
    set_orientation(&app, &sid, name).await
}

async fn rotation(State(app): State<Shared>, Path(sid): Path<String>, Json(body): Json<Value>) -> WdResult {
    let name = match body["z"].as_i64() {
        Some(0) => "portrait",
        Some(90) => "landscapeLeft",
        Some(180) => "portraitUpsideDown",
        Some(270) => "landscapeRight",
        other => return Err(WdError::invalid(format!("unknown rotation {other:?}"))),
    };
    set_orientation(&app, &sid, name).await
}

async fn set_orientation(app: &App, sid: &str, name: &str) -> WdResult {
    let s = session(app, sid).await?;
    x86sim(&app.cfg, Some(&s.phone), &["orientation", name], 60).await?;
    ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tap_holds_the_finger_down_briefly() {
        let actions = json!([
            {"type": "pointerMove", "duration": 0, "x": 201, "y": 437},
            {"type": "pointerDown", "button": 0},
            {"type": "pointerUp", "button": 0},
        ]);
        let steps = touch_plan(actions.as_array().unwrap(), (402.0, 874.0)).ok().unwrap();
        assert_eq!(
            steps,
            vec![
                Step::Line("touch down 0.50000 0.50000".into()),
                Step::Wait(TAP_HOLD_MS),
                Step::Line("touch up 0.50000 0.50000".into()),
            ]
        );
    }

    #[test]
    fn a_swipe_moves_in_spaced_steps_and_ends_where_asked() {
        let actions = json!([
            {"type": "pointerMove", "duration": 0, "x": 100, "y": 800},
            {"type": "pointerDown", "button": 0},
            {"type": "pointerMove", "duration": 100, "x": 100, "y": 400},
            {"type": "pointerUp", "button": 0},
        ]);
        let steps = touch_plan(actions.as_array().unwrap(), (400.0, 800.0)).ok().unwrap();
        let lines: Vec<&String> = steps.iter().filter_map(|s| if let Step::Line(l) = s { Some(l) } else { None }).collect();
        assert_eq!(lines.len(), 7, "down, five moves, up");
        assert_eq!(lines[5], "touch move 0.25000 0.50000");
        assert_eq!(lines[6], "touch up 0.25000 0.50000");
        assert!(steps.iter().all(|s| !matches!(s, Step::Wait(ms) if *ms < MOVE_STEP_MS)));
    }

    #[test]
    fn source_is_one_application_with_typed_escaped_elements() {
        let snap = json!({
            "front": ["com.example.app"],
            "elements": [
                {"ref": "e1", "role": "button", "label": "Save & \"quit\"", "frame": [10.0, 20.0, 30.0, 40.0]},
                {"ref": "e2", "role": "textfield", "label": "Name", "value": "Ada", "id": "name-field", "states": ["focused"], "frame": [0.0, 0.0, 5.0, 5.0]},
                {"ref": "e3", "role": "mystery", "label": "?", "states": ["disabled"]},
            ]
        });
        let xml = source_xml(&snap, (402.0, 874.0));
        assert!(xml.contains("<XCUIElementTypeApplication type=\"XCUIElementTypeApplication\" name=\"com.example.app\""));
        assert!(xml.contains("width=\"402\" height=\"874\""));
        assert!(xml.contains("<XCUIElementTypeButton type=\"XCUIElementTypeButton\" name=\"Save &amp; &quot;quit&quot;\""));
        assert!(xml.contains("name=\"name-field\" label=\"Name\" value=\"Ada\" enabled=\"true\" visible=\"true\" accessible=\"true\" focused=\"true\" x=\"0\""));
        assert!(xml.contains("<XCUIElementTypeOther type=\"XCUIElementTypeOther\" name=\"?\" label=\"?\" enabled=\"false\""));
    }

    #[test]
    fn text_comes_from_either_field_of_a_keys_body() {
        assert_eq!(text_of(&json!({"text": "hi", "value": ["h", "i"]})), "hi");
        assert_eq!(text_of(&json!({"value": ["o", "k"]})), "ok");
    }

    #[test]
    fn phone_names_cannot_be_flags_or_paths() {
        assert!(valid_phone("crab1"));
        assert!(!valid_phone("--help"));
        assert!(!valid_phone("../x"));
        assert!(!valid_phone(""));
    }
}
