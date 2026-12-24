//! Blue/green process supervisor (`--mode supervisor`):
//! keeps PID1 alive, runs the active Rust server child, and rolls out a new
//! release binary by starting it on the opposite slot with SO_REUSEPORT,
//! waiting for its ready file, then SIGTERM-draining the old child.

use axum::http::{HeaderMap, StatusCode};
use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::sync::Mutex as AsyncMutex;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SlotState {
    slot: String,
    release_no: String,
    binary: String,
    pid: u32,
    ready_file: String,
}

struct ChildRecord {
    state: SlotState,
    child: Child,
}

struct Inner {
    active: Option<ChildRecord>,
    draining_pids: Vec<u32>,
}

struct Shared {
    token: String,
    releases_dir: PathBuf,
    ready_dir: PathBuf,
    control_port: u16,
    rollout_timeout: Duration,
    drain_timeout: Duration,
    inner: Mutex<Inner>,
    rollout_lock: AsyncMutex<()>,
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(default)
}

fn state_file(releases_dir: &Path) -> PathBuf {
    releases_dir.join("system").join("slots.json")
}

fn read_saved_active(releases_dir: &Path) -> Option<SlotState> {
    let raw = std::fs::read_to_string(state_file(releases_dir)).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let active = v.get("active")?.clone();
    let st: SlotState = serde_json::from_value(active).ok()?;
    if Path::new(&st.binary).exists() {
        Some(st)
    } else {
        None
    }
}

fn save_state(shared: &Shared, active: Option<&SlotState>, previous: Option<&SlotState>) {
    let path = state_file(&shared.releases_dir);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let body = json!({
        "active": active,
        "previous": previous,
        "updatedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    });
    let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    if std::fs::write(&tmp, serde_json::to_string_pretty(&body).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn read_ready(ready_file: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(ready_file).ok()?;
    serde_json::from_str(&raw).ok()
}

async fn spawn_slot_child(
    shared: &Arc<Shared>,
    slot: &str,
    release_no: &str,
    binary: &Path,
) -> Result<Child, String> {
    if !binary.exists() {
        return Err(format!("binary not found: {}", binary.display()));
    }
    let ready_file = shared.ready_dir.join(format!("{slot}.{release_no}.ready"));
    let _ = std::fs::remove_file(&ready_file);
    if let Some(parent) = ready_file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut cmd = Command::new(binary);
    cmd.arg("--mode").arg("serve");
    for (k, v) in std::env::vars() {
        cmd.env(k, v);
    }
    cmd.env("OMNIDESK_RELEASE_NO", release_no)
        .env("OMNIDESK_SLOT", slot)
        .env("OMNIDESK_READY_FILE", &ready_file)
        .env(
            "OMNIDESK_SUPERVISOR_URL",
            format!("http://127.0.0.1:{}", shared.control_port),
        )
        .env("OMNIDESK_SUPERVISOR_TOKEN", &shared.token)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {e}", binary.display()))?;
    let pid = child.id().unwrap_or(0);
    let deadline = tokio::time::Instant::now() + shared.rollout_timeout;
    loop {
        if let Some(info) = read_ready(&ready_file) {
            let ready_pid = info.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            if ready_pid == pid {
                return Ok(child);
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("new slot process exited before ready ({status})"));
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = child.kill().await;
            return Err(format!(
                "timed out waiting for ready file {}",
                ready_file.display()
            ));
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
}

fn send_sigterm(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

fn signal_pid(pid: u32, sig: i32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, sig);
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, sig);
    }
}

async fn wait_or_kill(mut child: Child, timeout: Duration, pid: u32) {
    let wait = child.wait();
    match tokio::time::timeout(timeout, wait).await {
        Ok(_) => {}
        Err(_) => {
            signal_pid(pid, 9);
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RolloutRequest {
    release_no: String,
    binary_path: String,
}

async fn rollout_handler(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    Json(req): Json<RolloutRequest>,
) -> (StatusCode, Json<Value>) {
    let token = headers
        .get("x-supervisor-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if token != shared.token {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "error": "unauthorized" })),
        );
    }
    let _guard = shared.rollout_lock.lock().await;
    let binary = PathBuf::from(&req.binary_path);
    if !binary.exists() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": format!("binary not found: {}", req.binary_path) })),
        );
    }
    let (standby_slot, previous_state) = {
        let inner = shared.inner.lock().unwrap();
        let active_slot = inner
            .active
            .as_ref()
            .map(|c| c.state.slot.clone())
            .unwrap_or_else(|| "blue".to_string());
        let standby = if active_slot == "blue" { "green" } else { "blue" };
        let prev = inner.active.as_ref().map(|c| c.state.clone());
        (standby.to_string(), prev)
    };
    let new_child = match spawn_slot_child(&shared, &standby_slot, &req.release_no, &binary).await {
        Ok(c) => c,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": err })),
            )
        }
    };
    let new_pid = new_child.id().unwrap_or(0);
    let ready_file = shared
        .ready_dir
        .join(format!("{standby_slot}.{}.ready", req.release_no));
    let new_state = SlotState {
        slot: standby_slot.clone(),
        release_no: req.release_no.clone(),
        binary: binary.to_string_lossy().to_string(),
        pid: new_pid,
        ready_file: ready_file.to_string_lossy().to_string(),
    };
    let old_record = {
        let mut inner = shared.inner.lock().unwrap();
        let old = inner.active.take();
        inner.active = Some(ChildRecord {
            state: new_state.clone(),
            child: new_child,
        });
        old
    };
    let old_pid = old_record.as_ref().map(|r| r.state.pid).unwrap_or(0);
    if let Some(old) = old_record {
        let pid = old.state.pid;
        send_sigterm(pid);
        let drain = shared.drain_timeout + Duration::from_secs(10);
        tokio::spawn(async move {
            wait_or_kill(old.child, drain, pid).await;
        });
        let mut inner = shared.inner.lock().unwrap();
        inner.draining_pids.retain(|p| *p != pid);
        inner.draining_pids.push(pid);
    }
    save_state(&shared, Some(&new_state), previous_state.as_ref());
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "slot": new_state.slot,
            "releaseNo": new_state.release_no,
            "pid": new_pid,
            "previousReleaseNo": previous_state.as_ref().map(|p| p.release_no.clone()),
            "previousPid": if old_pid == 0 { Value::Null } else { json!(old_pid) },
        })),
    )
}

async fn state_handler(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    let token = headers
        .get("x-supervisor-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if token != shared.token {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "ok": false, "error": "unauthorized" })),
        );
    }
    let inner = shared.inner.lock().unwrap();
    let active = inner.active.as_ref().map(|c| {
        json!({
            "slot": c.state.slot,
            "releaseNo": c.state.release_no,
            "binary": c.state.binary,
            "pid": c.state.pid,
        })
    });
    let draining = inner.draining_pids.clone();
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "active": active, "drainingPids": draining })),
    )
}

async fn wait_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

pub async fn run_supervisor(cfg: crate::config::Config) -> Result<(), Box<dyn std::error::Error>> {
    let releases_dir = {
        let p = PathBuf::from(&cfg.releases_dir);
        if p.is_absolute() {
            p
        } else {
            std::env::current_dir()?.join(p)
        }
    };
    let ready_dir = releases_dir.join("system").join(".slots");
    let _ = std::fs::create_dir_all(&ready_dir);
    let api_port = cfg.api_port;
    let control_port = std::env::var("OMNIDESK_SUPERVISOR_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(api_port + 1);
    let token = std::env::var("OMNIDESK_SUPERVISOR_TOKEN")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    std::env::set_var("OMNIDESK_SUPERVISOR_TOKEN", &token);
    std::env::set_var(
        "OMNIDESK_SUPERVISOR_URL",
        format!("http://127.0.0.1:{control_port}"),
    );
    let rollout_timeout = Duration::from_secs(env_u64("OMNIDESK_ROLLOUT_TIMEOUT_SEC", 45));
    let drain_timeout = Duration::from_secs(env_u64("OMNIDESK_DRAIN_TIMEOUT_SEC", 120));
    std::env::set_var("OMNIDESK_DRAIN_TIMEOUT_SEC", drain_timeout.as_secs().to_string());

    let shared = Arc::new(Shared {
        token: token.clone(),
        releases_dir: releases_dir.clone(),
        ready_dir,
        control_port,
        rollout_timeout,
        drain_timeout,
        inner: Mutex::new(Inner {
            active: None,
            draining_pids: Vec::new(),
        }),
        rollout_lock: AsyncMutex::new(()),
    });

    let initial = match read_saved_active(&releases_dir) {
        Some(st) => st,
        None => SlotState {
            slot: "blue".to_string(),
            release_no: std::env::var("OMNIDESK_RELEASE_NO")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "BOOT-INIT".to_string()),
            binary: std::env::current_exe()?
                .to_string_lossy()
                .to_string(),
            pid: 0,
            ready_file: String::new(),
        },
    };
    let initial_slot = if initial.slot == "green" { "green" } else { "blue" };
    let initial_release = if initial.release_no.is_empty() {
        "BOOT-INIT".to_string()
    } else {
        initial.release_no.clone()
    };
    let initial_binary = PathBuf::from(&initial.binary);
    let initial_child = spawn_slot_child(
        &shared,
        initial_slot,
        &initial_release,
        &initial_binary,
    )
    .await
    .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
    let initial_pid = initial_child.id().unwrap_or(0);
    let initial_ready = shared
        .ready_dir
        .join(format!("{initial_slot}.{initial_release}.ready"));
    let initial_state = SlotState {
        slot: initial_slot.to_string(),
        release_no: initial_release.clone(),
        binary: initial_binary.to_string_lossy().to_string(),
        pid: initial_pid,
        ready_file: initial_ready.to_string_lossy().to_string(),
    };
    {
        let mut inner = shared.inner.lock().unwrap();
        inner.active = Some(ChildRecord {
            state: initial_state.clone(),
            child: initial_child,
        });
    }
    save_state(&shared, Some(&initial_state), None);
    tracing::info!(
        api_port,
        control_port,
        release = %initial_release,
        pid = initial_pid,
        "omnidesk supervisor started initial slot"
    );

    let app = Router::new()
        .route("/rollout", post(rollout_handler))
        .route("/state", get(state_handler))
        .with_state(shared.clone());
    let addr = format!("127.0.0.1:{control_port}");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    let serve = axum::serve(listener, app).with_graceful_shutdown(async move {
        wait_shutdown_signal().await;
        tracing::info!("supervisor shutdown signal received");
    });
    let _ = serve.await;

    // Terminate all child slots.
    let (active_pid, draining) = {
        let mut inner = shared.inner.lock().unwrap();
        let active = inner.active.take();
        if let Some(rec) = active {
            let pid = rec.state.pid;
            send_sigterm(pid);
            (Some((rec, pid)), inner.draining_pids.clone())
        } else {
            (None, inner.draining_pids.clone())
        }
    };
    for pid in draining {
        send_sigterm(pid);
    }
    if let Some((rec, pid)) = active_pid {
        let timeout = drain_timeout.min(Duration::from_secs(15));
        wait_or_kill(rec.child, timeout, pid).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(())
}
