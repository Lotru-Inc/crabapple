//! crabapple: serves Linux-hosted Apple simulators (run by x86sim) to tools that
//! expect a Mac.
//!
//!   crabapple serve [--x86sim PATH] [--listen 127.0.0.1:7390] [--var DIR]
//!   crabapple simctl VERB DEVICE [ARGS...]
//!
//! One loopback HTTP server with three faces:
//!   /v1/devices...            list, boot, shut down, screenshot
//!   /vendor/serve-sim/...     live video and input in the formats T3 Code's
//!                             Device panel reads from a Mac's simulators
//!   /wd/...                   WebDriver, for the `agent-device` provider plugin
//!
//! With CRABAPPLE_TOKEN set, every request must carry it as a bearer token. The
//! address and token are recorded in a file only the user can read (see
//! `endpoint_file`), which is how the `agent-device` plugin finds this server.

mod engine;
mod stream;
mod webdriver;

use std::{path::PathBuf, sync::Arc, time::Instant};

use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::json;

use engine::Engine;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("serve") => {}
        Some("simctl") => std::process::exit(simctl(&args[1..]).await),
        _ => {
            eprintln!("usage: crabapple serve [--x86sim PATH] [--listen 127.0.0.1:7390] [--var DIR]");
            eprintln!("       crabapple simctl VERB DEVICE [ARGS...]");
            std::process::exit(2);
        }
    }
    let Some(x86sim) = engine::locate(flag(&args, "--x86sim")) else {
        eprintln!("crabapple: x86sim was not found; name it with --x86sim or X86SIM");
        std::process::exit(2);
    };
    let var = flag(&args, "--var").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share/x86sim/var")
    });
    let listen = flag(&args, "--listen").unwrap_or_else(|| "127.0.0.1:7390".into());
    let token = std::env::var("CRABAPPLE_TOKEN").ok().filter(|t| !t.is_empty());
    let token_for_record = token.clone();
    let engine = Arc::new(Engine::new(x86sim, var));

    let router = Router::new()
        .route("/v1/devices", get(list_devices))
        .route("/v1/devices/{id}/boot", post(boot_device))
        .route("/v1/devices/{id}/shutdown", post(shutdown_device))
        .route("/v1/devices/{id}/screenshot.png", get(screenshot_device))
        .with_state(engine.clone())
        .merge(stream::router(engine.clone()))
        .nest("/wd", webdriver::router(engine))
        .layer(middleware::from_fn_with_state(Arc::new(token), require_token))
        // Outside the token check, so a supervisor can probe without the secret.
        .route("/health", get(|| async { "ok" }))
        .layer(middleware::from_fn(log_requests));

    let listener = match tokio::net::TcpListener::bind(&listen).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("crabapple: cannot listen on {listen}: {e}");
            std::process::exit(1);
        }
    };
    let address = listener.local_addr().map(|a| a.to_string()).unwrap_or(listen);
    if let Err(e) = record_endpoint(&address, token_for_record.as_deref()) {
        eprintln!("crabapple: could not record the endpoint: {e}");
    }
    eprintln!("crabapple: listening on http://{address}/");
    if let Err(e) = axum::serve(listener, router).await {
        eprintln!("crabapple: {e}");
        std::process::exit(1);
    }
}

/// `xcrun simctl`'s argument order (`VERB DEVICE ARGS...`) for tools written against
/// a Mac. x86sim names its commands after simctl's, so the verb and the rest pass
/// through unchanged; x86sim refuses what it does not have.
async fn simctl(args: &[String]) -> i32 {
    let (Some(verb), Some(device)) = (args.first(), args.get(1)) else {
        eprintln!("usage: crabapple simctl VERB DEVICE [ARGS...]");
        return 2;
    };
    if verb.starts_with('-') || !engine::valid_device_id(device) {
        eprintln!("crabapple simctl: not a verb and a device id: {verb} {device}");
        return 2;
    }
    let Some(x86sim) = engine::locate(None) else {
        eprintln!("crabapple: x86sim was not found; name it with X86SIM");
        return 2;
    };
    let status = tokio::process::Command::new(x86sim)
        .args(["--phone", device.as_str(), verb.as_str()])
        .args(&args[2..])
        .status()
        .await;
    match status {
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            eprintln!("crabapple: could not run x86sim: {e}");
            1
        }
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

/// Where the `agent-device` plugin finds this server: `CRABAPPLE_ENDPOINT_FILE`,
/// else `crabapple-serve.json` in the user's runtime folder. The file holds the
/// token, so only its owner may read it.
fn endpoint_file() -> Option<PathBuf> {
    if let Some(file) = std::env::var_os("CRABAPPLE_ENDPOINT_FILE") {
        return Some(PathBuf::from(file));
    }
    Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("crabapple-serve.json"))
}

fn record_endpoint(address: &str, token: Option<&str>) -> std::io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let Some(file) = endpoint_file() else { return Ok(()) };
    let body = json!({ "url": format!("http://{address}/"), "token": token, "pid": std::process::id() });
    let temporary = file.with_extension(format!("json.{}", std::process::id()));
    let mut out = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&temporary)?;
    out.write_all(body.to_string().as_bytes())?;
    std::fs::rename(&temporary, &file)
}

async fn require_token(State(token): State<Arc<Option<String>>>, req: Request, next: Next) -> Response {
    if let Some(token) = token.as_deref() {
        let given = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok());
        if given != Some(format!("Bearer {token}").as_str()) {
            return (StatusCode::UNAUTHORIZED, "missing or wrong bearer token").into_response();
        }
    }
    next.run(req).await
}

async fn log_requests(req: Request, next: Next) -> Response {
    let (method, path, start) = (req.method().clone(), req.uri().path().to_string(), Instant::now());
    let res = next.run(req).await;
    eprintln!("{method} {path} -> {} in {} ms", res.status().as_u16(), start.elapsed().as_millis());
    res
}

fn failed(error: engine::AnyError) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": error.to_string() }))).into_response()
}

fn bad_id() -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": "not a device id" }))).into_response()
}

async fn list_devices(State(engine): State<Arc<Engine>>) -> Response {
    match engine::devices(&engine).await {
        Ok(devices) => Json(json!({ "devices": devices })).into_response(),
        Err(e) => failed(e),
    }
}

async fn boot_device(State(engine): State<Arc<Engine>>, Path(id): Path<String>) -> Response {
    if !engine::valid_device_id(&id) {
        return bad_id();
    }
    match engine::boot(&engine, &id).await {
        Ok(()) => Json(json!({ "id": id, "booted": true })).into_response(),
        Err(e) => failed(e),
    }
}

async fn shutdown_device(State(engine): State<Arc<Engine>>, Path(id): Path<String>) -> Response {
    if !engine::valid_device_id(&id) {
        return bad_id();
    }
    match engine::shutdown(&engine, &id).await {
        Ok(()) => Json(json!({ "id": id, "booted": false })).into_response(),
        Err(e) => failed(e),
    }
}

async fn screenshot_device(State(engine): State<Arc<Engine>>, Path(id): Path<String>) -> Response {
    if !engine::valid_device_id(&id) {
        return bad_id();
    }
    match engine::screenshot(&engine, &id).await {
        Ok(png) => ([(header::CONTENT_TYPE, "image/png")], png).into_response(),
        Err(e) => failed(e),
    }
}
