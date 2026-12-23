#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[path = "../edge_bridge.rs"]
mod edge_bridge;

use edge_bridge::{
    bridge_dir, cleanup_stale_files, now_secs, read_native_message, read_state, state_path,
    unique_id, valid_message_id, write_json_atomic, write_native_message, BridgeCookie,
    BridgePush, BridgeRequest, BridgeResult, BridgeState,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, BufReader},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum IncomingMessage {
    Hello {
        #[serde(default)]
        version: Option<String>,
    },
    Result {
        id: String,
        ok: bool,
        #[serde(default)]
        cookies: Option<Vec<BridgeCookie>>,
        #[serde(default)]
        refreshed: bool,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        version: Option<String>,
    },
    PushCookies {
        cookies: Vec<BridgeCookie>,
        #[serde(default)]
        version: Option<String>,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OutgoingSync<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    refresh_page: bool,
}

fn resolve_bridge_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("PLAYLIST_MONITOR_BRIDGE_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    bridge_dir(&local_app_data.join("local.playlistmonitor"))
}

fn save_state(dir: &PathBuf, state: &Arc<Mutex<BridgeState>>, connected: bool) {
    let mut guard = state.lock().unwrap_or_else(|poison| poison.into_inner());
    guard.connected = connected;
    guard.heartbeat_at = now_secs();
    let _ = write_json_atomic(&state_path(dir), &*guard);
}

fn main() {
    let dir = resolve_bridge_dir();
    let _ = fs::create_dir_all(&dir);
    let initial = {
        let mut loaded = read_state(&dir);
        loaded.connected = true;
        loaded.heartbeat_at = now_secs();
        loaded
    };
    let state = Arc::new(Mutex::new(initial));
    let shutdown = Arc::new(AtomicBool::new(false));
    save_state(&dir, &state, true);

    let reader_dir = dir.clone();
    let reader_state = Arc::clone(&state);
    let reader_shutdown = Arc::clone(&shutdown);
    let reader = thread::spawn(move || {
        let stdin = io::stdin();
        let mut input = BufReader::new(stdin.lock());
        loop {
            match read_native_message(&mut input) {
                Ok(Some(bytes)) => {
                    let Ok(message) = serde_json::from_slice::<IncomingMessage>(&bytes) else {
                        continue;
                    };
                    match message {
                        IncomingMessage::Hello { version } => {
                            let mut guard =
                                reader_state.lock().unwrap_or_else(|poison| poison.into_inner());
                            guard.connected = true;
                            guard.heartbeat_at = now_secs();
                            if version.is_some() {
                                guard.extension_version = version;
                            }
                            let _ = write_json_atomic(&state_path(&reader_dir), &*guard);
                        }
                        IncomingMessage::Result {
                            id,
                            ok,
                            cookies,
                            refreshed,
                            error,
                            version,
                        } => {
                            if !valid_message_id(&id) {
                                continue;
                            }
                            let at = now_secs();
                            let result = BridgeResult {
                                id: id.clone(),
                                ok,
                                cookies,
                                refreshed,
                                error: error.clone(),
                                at,
                            };
                            let _ = write_json_atomic(
                                &reader_dir.join(format!("result-{id}.json")),
                                &result,
                            );
                            let mut guard =
                                reader_state.lock().unwrap_or_else(|poison| poison.into_inner());
                            guard.connected = true;
                            guard.heartbeat_at = at;
                            if version.is_some() {
                                guard.extension_version = version;
                            }
                            if ok {
                                guard.last_sync_at = Some(at);
                                guard.last_error = None;
                            } else {
                                guard.last_error = error;
                            }
                            let _ = write_json_atomic(&state_path(&reader_dir), &*guard);
                        }
                        IncomingMessage::PushCookies { cookies, version } => {
                            let at = now_secs();
                            let id = unique_id();
                            let push = BridgePush {
                                id: id.clone(),
                                cookies,
                                at,
                            };
                            let _ = write_json_atomic(
                                &reader_dir.join(format!("push-{id}.json")),
                                &push,
                            );
                            let mut guard =
                                reader_state.lock().unwrap_or_else(|poison| poison.into_inner());
                            guard.connected = true;
                            guard.heartbeat_at = at;
                            if version.is_some() {
                                guard.extension_version = version;
                            }
                            guard.last_sync_at = Some(at);
                            guard.last_error = None;
                            let _ = write_json_atomic(&state_path(&reader_dir), &*guard);
                        }
                    }
                }
                Ok(None) | Err(_) => {
                    reader_shutdown.store(true, Ordering::Release);
                    break;
                }
            }
        }
    });

    let stdout = io::stdout();
    let mut last_heartbeat = Instant::now();
    let mut last_sweep = Instant::now();
    while !shutdown.load(Ordering::Acquire) {
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if !(name.starts_with("request-") && name.ends_with(".json")) {
                    continue;
                }
                let path = entry.path();
                let request = fs::read(&path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<BridgeRequest>(&bytes).ok());
                let _ = fs::remove_file(&path);
                let Some(request) = request else {
                    continue;
                };
                if !valid_message_id(&request.id) {
                    continue;
                }
                let payload = OutgoingSync {
                    kind: "sync_cookies",
                    id: &request.id,
                    refresh_page: request.refresh_page,
                };
                if let Ok(bytes) = serde_json::to_vec(&payload) {
                    let mut out = stdout.lock();
                    if write_native_message(&mut out, &bytes).is_err() {
                        shutdown.store(true, Ordering::Release);
                        break;
                    }
                }
            }
        }
        if last_heartbeat.elapsed() >= Duration::from_secs(15) {
            save_state(&dir, &state, true);
            last_heartbeat = Instant::now();
        }
        if last_sweep.elapsed() >= Duration::from_secs(60) {
            cleanup_stale_files(&dir, now_secs());
            last_sweep = Instant::now();
        }
        thread::sleep(Duration::from_millis(150));
    }

    let _ = reader.join();
    save_state(&dir, &state, false);
}
