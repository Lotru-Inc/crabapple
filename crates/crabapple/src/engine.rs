//! The x86sim engine as crabapple uses it: its command line, its device folders
//! and its local hub. x86sim runs as a separate program; nothing of it is linked
//! or copied here.

use std::{
    path::PathBuf,
    process::Stdio,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::{process::Command, sync::Mutex, time::sleep};

pub type AnyError = Box<dyn std::error::Error + Send + Sync>;

/// How long a cold boot may take to reach the home screen. The first boot after
/// a runtime install was seen taking 140 s; later ones about 20 s.
const BOOT_WAIT_SECS: u64 = 300;
/// How long after the home screen shows the device may take to answer reads.
const READY_WAIT_SECS: u64 = 90;

pub struct Engine {
    pub x86sim: PathBuf,
    /// The folder x86sim keeps its devices in, one folder per device id.
    pub var: PathBuf,
    hub: Mutex<()>,
}

impl Engine {
    pub fn new(x86sim: PathBuf, var: PathBuf) -> Self {
        Self { x86sim, var, hub: Mutex::new(()) }
    }

    /// Runs one x86sim command and returns its stdout; a non-zero exit is an error
    /// that carries what the command said.
    pub async fn run(&self, phone: Option<&str>, args: &[&str], secs: u64) -> Result<String, AnyError> {
        let mut cmd = Command::new(&self.x86sim);
        if let Some(phone) = phone {
            cmd.args(["--phone", phone]);
        }
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        let what = args.first().copied().unwrap_or("x86sim");
        let out = tokio::time::timeout(Duration::from_secs(secs), cmd.output())
            .await
            .map_err(|_| format!("x86sim {what} did not finish in {secs} s"))?
            .map_err(|e| format!("could not run x86sim: {e}"))?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(format!("x86sim {what} failed: {} {}", stderr.trim(), stdout.trim()).into());
        }
        Ok(stdout)
    }
}

/// The x86sim program: the one named, else `X86SIM`, else `x86sim` on PATH, else
/// the newest AppImage under `~/.local/share/crabapple/engines/x86sim`.
pub fn locate(named: Option<String>) -> Option<PathBuf> {
    if let Some(path) = named.or_else(|| std::env::var("X86SIM").ok()).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .map(|dir| dir.join("x86sim"))
        .find(|file| file.is_file());
    if on_path.is_some() {
        return on_path;
    }
    let engines = PathBuf::from(std::env::var_os("HOME")?).join(".local/share/crabapple/engines/x86sim");
    let mut images: Vec<PathBuf> = std::fs::read_dir(engines)
        .ok()?
        .flatten()
        .flat_map(|version| std::fs::read_dir(version.path()).into_iter().flatten().flatten())
        .map(|entry| entry.path())
        .filter(|file| file.extension().is_some_and(|ext| ext == "AppImage"))
        .collect();
    // Version folders sort by name; good enough until crabapple manages engines itself.
    images.sort();
    images.pop()
}

/// Device folder names only: the id becomes a path segment, a URL part and a
/// command argument.
pub fn valid_device_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with(['.', '-'])
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

/// Every device x86sim has, as `{id, name, model, os, booted}`.
pub async fn devices(engine: &Engine) -> Result<Vec<Value>, AnyError> {
    let text = engine.run(None, &["device", "list", "--json"], 30).await?;
    let list: Value = serde_json::from_str(&text)?;
    Ok(list["phones"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|d| d["id"].as_str().is_some_and(valid_device_id))
        .map(|d| {
            json!({
                "id": d["id"], "name": d["name"], "model": d["model"], "os": d["os"],
                "booted": d["state"] == "running",
            })
        })
        .collect())
}

async fn device(engine: &Engine, id: &str) -> Result<Value, AnyError> {
    devices(engine)
        .await?
        .into_iter()
        .find(|d| d["id"] == id)
        .ok_or_else(|| format!("x86sim has no device {id}").into())
}

/// Whether the device answers reads with something on screen. x86sim's own
/// `wait home` returns up to 8 s before that, and a tap sent in the gap is lost.
async fn readable(engine: &Engine, id: &str) -> bool {
    let Ok(text) = engine.run(Some(id), &["snapshot", "--json"], 30).await else { return false };
    let Ok(snap) = serde_json::from_str::<Value>(&text) else { return false };
    let elements = snap["elements"].as_array().map(Vec::as_slice).unwrap_or_default();
    match snap["front"][0].as_str() {
        // The home screen counts once its icons carry their names.
        Some("com.apple.springboard") => elements.iter().any(|e| e["role"] == "icon"),
        Some(_) => !elements.is_empty(),
        None => false,
    }
}

/// Boots the device if it is off and returns once it is usable.
pub async fn boot(engine: &Engine, id: &str) -> Result<(), AnyError> {
    let found = device(engine, id).await?;
    if found["booted"] != true {
        let name = found["name"].as_str().ok_or("x86sim listed the device without a name")?;
        engine.run(None, &["start", name], 60).await?;
        let wait = BOOT_WAIT_SECS.to_string();
        engine.run(Some(id), &["wait", "home", &wait], BOOT_WAIT_SECS + 20).await?;
    }
    let deadline = Instant::now() + Duration::from_secs(READY_WAIT_SECS);
    while !readable(engine, id).await {
        if Instant::now() >= deadline {
            return Err(format!("{id} booted but did not answer reads in {READY_WAIT_SECS} s").into());
        }
        sleep(Duration::from_millis(500)).await;
    }
    ensure_hub(engine).await?;
    Ok(())
}

pub async fn shutdown(engine: &Engine, id: &str) -> Result<(), AnyError> {
    let found = device(engine, id).await?;
    if found["booted"] == true {
        let name = found["name"].as_str().ok_or("x86sim listed the device without a name")?;
        engine.run(None, &["stop", name], 120).await?;
    }
    Ok(())
}

pub async fn screenshot(engine: &Engine, id: &str) -> Result<Vec<u8>, AnyError> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file = std::env::temp_dir().join(format!("crabapple-{}-shot-{n}.png", std::process::id()));
    let shot = engine.run(Some(id), &["screenshot", &file.to_string_lossy()], 30).await;
    let bytes = std::fs::read(&file);
    let _ = std::fs::remove_file(&file);
    shot?;
    Ok(bytes?)
}

/// The address of x86sim's local hub, which is where live video comes from;
/// starts the hub when it is not running.
pub async fn ensure_hub(engine: &Engine) -> Result<String, AnyError> {
    let _one_at_a_time = engine.hub.lock().await;
    if let Some(listen) = running_hub() {
        return Ok(listen);
    }
    engine.run(None, &["serve", "--bg"], 60).await?;
    for _ in 0..50 {
        if let Some(listen) = running_hub() {
            return Ok(listen);
        }
        sleep(Duration::from_millis(100)).await;
    }
    Err("x86sim serve started but recorded no address".into())
}

/// The hub's address from the file it records itself in, if that process is alive.
fn running_hub() -> Option<String> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let text = std::fs::read_to_string(PathBuf::from(dir).join("x86sim-serve.json")).ok()?;
    let info: Value = serde_json::from_str(&text).ok()?;
    let pid = info["pid"].as_u64()?;
    if !PathBuf::from(format!("/proc/{pid}")).exists() {
        return None;
    }
    info["listen"].as_str().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_ids_cannot_be_flags_or_paths() {
        assert!(valid_device_id("device-a64-crab1"));
        assert!(!valid_device_id("--help"));
        assert!(!valid_device_id("../x"));
        assert!(!valid_device_id("a/b"));
        assert!(!valid_device_id(""));
    }
}
