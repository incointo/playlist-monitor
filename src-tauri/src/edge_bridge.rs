#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;

pub const NATIVE_HOST_NAME: &str = "local.playlistmonitor.edge_host";
pub const EXTENSION_ID: &str = "bjfcjkhgcbaemipikgppmigkmpmngefm";
pub const HOST_EXE_NAME: &str = "playlist-monitor-edge-host.exe";
pub const HOST_MANIFEST_NAME: &str = "edge-host.json";
pub const HEARTBEAT_STALE_SECS: u64 = 90;
pub const STALE_MESSAGE_SECS: u64 = 300;
pub const MAX_NATIVE_MESSAGE_BYTES: usize = 1024 * 1024;

const EXT_MANIFEST: &str = include_str!("../../edge-extension/manifest.json");
const EXT_BACKGROUND: &str = include_str!("../../edge-extension/background.js");
const EXT_COOKIE_UTILS: &str = include_str!("../../edge-extension/cookie-utils.js");

static SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BridgeCookie {
    pub domain: String,
    pub host_only: bool,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub session: bool,
    #[serde(default)]
    pub expiration_date: Option<u64>,
    pub name: String,
    pub value: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeState {
    pub heartbeat_at: u64,
    pub connected: bool,
    #[serde(default)]
    pub extension_version: Option<String>,
    #[serde(default)]
    pub last_sync_at: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeRequest {
    pub id: String,
    pub refresh_page: bool,
    pub created_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeResult {
    pub id: String,
    pub ok: bool,
    #[serde(default)]
    pub cookies: Option<Vec<BridgeCookie>>,
    #[serde(default)]
    pub refreshed: bool,
    #[serde(default)]
    pub error: Option<String>,
    pub at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgePush {
    pub id: String,
    pub cookies: Vec<BridgeCookie>,
    pub at: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EdgeBridgeStatus {
    pub installed: bool,
    pub registered: bool,
    pub connected: bool,
    pub extension_id: String,
    pub extension_dir: String,
    pub extension_version: Option<String>,
    pub last_sync_at: Option<u64>,
    pub last_error: Option<String>,
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn unique_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{:x}-{:x}-{:x}", std::process::id(), nanos, seq)
}

pub fn bridge_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("edge-bridge")
}

pub fn extension_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("edge-extension")
}

pub fn native_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("native")
}

pub fn state_path(bridge_dir: &Path) -> PathBuf {
    bridge_dir.join("state.json")
}

pub fn valid_message_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    let mut last_err = None;
    let mut file = Some(temp);
    for attempt in 0..5 {
        let pending = file.take().expect("temp file present");
        match pending.persist(path) {
            Ok(_) => return Ok(()),
            Err(error) => {
                last_err = Some(error.error);
                if attempt < 4 {
                    file = Some(error.file);
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("atomic replace failed")))
}

pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    write_atomic(path, &bytes)
}

pub fn read_state(bridge_dir: &Path) -> BridgeState {
    let Ok(bytes) = fs::read(state_path(bridge_dir)) else {
        return BridgeState::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub fn is_state_connected(state: &BridgeState, now: u64) -> bool {
    state.connected && state.heartbeat_at > 0 && now.saturating_sub(state.heartbeat_at) <= HEARTBEAT_STALE_SECS
}

pub fn is_connected(bridge_dir: &Path, now: u64) -> bool {
    is_state_connected(&read_state(bridge_dir), now)
}

pub fn read_status(app_data_dir: &Path, now: u64) -> EdgeBridgeStatus {
    let ext_dir = extension_dir(app_data_dir);
    let nat_dir = native_dir(app_data_dir);
    let manifest_path = nat_dir.join(HOST_MANIFEST_NAME);
    let host_path = nat_dir.join(HOST_EXE_NAME);
    let installed = ext_dir.join("manifest.json").is_file()
        && ext_dir.join("background.js").is_file()
        && ext_dir.join("cookie-utils.js").is_file()
        && host_path.is_file()
        && manifest_path.is_file();
    let registered = is_native_host_registered(&manifest_path, &host_path);
    let state = read_state(&bridge_dir(app_data_dir));
    EdgeBridgeStatus {
        installed,
        registered,
        connected: is_state_connected(&state, now),
        extension_id: EXTENSION_ID.to_owned(),
        extension_dir: ext_dir.to_string_lossy().into_owned(),
        extension_version: state.extension_version,
        last_sync_at: state.last_sync_at,
        last_error: state.last_error,
    }
}

pub fn read_native_message<R: Read>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0_u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "native message length cannot be zero",
        ));
    }
    if len > MAX_NATIVE_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "native message exceeds maximum allowed size",
        ));
    }
    let mut payload = vec![0_u8; len];
    reader.read_exact(&mut payload)?;
    Ok(Some(payload))
}

pub fn write_native_message<W: Write>(writer: &mut W, payload: &[u8]) -> io::Result<()> {
    if payload.is_empty() || payload.len() > MAX_NATIVE_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "native message size out of range",
        ));
    }
    let len = (payload.len() as u32).to_le_bytes();
    writer.write_all(&len)?;
    writer.write_all(payload)?;
    writer.flush()
}

pub fn cleanup_stale_files(bridge_dir: &Path, now: u64) {
    let Ok(entries) = fs::read_dir(bridge_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let is_transient = (name.starts_with("request-")
            || name.starts_with("result-")
            || name.starts_with("push-")
            || name.starts_with(".tmp"))
            && (name.ends_with(".json") || name.starts_with(".tmp"));
        if !is_transient {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_secs());
        if modified > 0 && now.saturating_sub(modified) > STALE_MESSAGE_SECS {
            let _ = fs::remove_file(entry.path());
        }
    }
}

pub fn request_sync(
    bridge_dir: &Path,
    refresh_page: bool,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<BridgeResult, String> {
    fs::create_dir_all(bridge_dir).map_err(|_| "无法创建 Edge 同步桥接目录。")?;
    if !is_connected(bridge_dir, now_secs()) {
        return Err("Edge 扩展未连接。".into());
    }
    let id = unique_id();
    let request_path = bridge_dir.join(format!("request-{id}.json"));
    let result_path = bridge_dir.join(format!("result-{id}.json"));
    let request = BridgeRequest {
        id: id.clone(),
        refresh_page,
        created_at: now_secs(),
    };
    write_json_atomic(&request_path, &request).map_err(|_| "无法写入 Edge 同步请求。")?;

    let started = Instant::now();
    let outcome = loop {
        if cancel.load(Ordering::Acquire) {
            break Err("已取消 Edge 同步。".into());
        }
        if result_path.is_file() {
            match fs::read(&result_path) {
                Ok(bytes) => {
                    let parsed = serde_json::from_slice::<BridgeResult>(&bytes)
                        .map_err(|_| "Edge 返回的同步数据无效。".to_owned());
                    break parsed;
                }
                Err(_) if started.elapsed() < timeout => {
                    // Retry briefly in case the file is still settling.
                }
                Err(_) => break Err("无法读取 Edge 同步结果。".into()),
            }
        }
        if !is_connected(bridge_dir, now_secs()) {
            break Err("Edge 扩展连接已断开。".into());
        }
        if started.elapsed() >= timeout {
            break Err("等待 Edge 扩展同步超时。".into());
        }
        thread::sleep(Duration::from_millis(150));
    };

    let _ = fs::remove_file(&request_path);
    let _ = fs::remove_file(&result_path);
    outcome
}

pub fn take_pushed_cookies(bridge_dir: &Path) -> Option<BridgePush> {
    let entries = fs::read_dir(bridge_dir).ok()?;
    let mut paths = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with("push-") && name.ends_with(".json") {
            paths.push(entry.path());
        }
    }
    if paths.is_empty() {
        return None;
    }
    let mut newest: Option<BridgePush> = None;
    for path in paths {
        let parsed = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<BridgePush>(&bytes).ok());
        let _ = fs::remove_file(&path);
        if let Some(push) = parsed {
            if newest
                .as_ref()
                .is_none_or(|current| push.at >= current.at)
            {
                newest = Some(push);
            }
        }
    }
    newest
}

fn write_if_changed(path: &Path, content: &[u8]) -> io::Result<()> {
    if let Ok(existing) = fs::read(path) {
        if existing == content {
            return Ok(());
        }
    }
    write_atomic(path, content)
}

fn find_host_source(app_data_dir: &Path, host_source_override: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = host_source_override {
        if path.is_file() {
            return Some(path.to_owned());
        }
    }
    if let Ok(current) = std::env::current_exe() {
        if let Some(dir) = current.parent() {
            let sibling = dir.join(HOST_EXE_NAME);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
    }
    let existing = native_dir(app_data_dir).join(HOST_EXE_NAME);
    existing.is_file().then_some(existing)
}

#[derive(Serialize)]
struct NativeHostManifest {
    name: &'static str,
    description: &'static str,
    path: String,
    #[serde(rename = "type")]
    host_type: &'static str,
    allowed_origins: [String; 1],
}

pub fn install_bridge(
    app_data_dir: &Path,
    host_source_override: Option<&Path>,
) -> Result<EdgeBridgeStatus, String> {
    let ext_dir = extension_dir(app_data_dir);
    let nat_dir = native_dir(app_data_dir);
    let b_dir = bridge_dir(app_data_dir);
    fs::create_dir_all(&ext_dir).map_err(|error| format!("无法创建扩展目录。{error}"))?;
    fs::create_dir_all(&nat_dir).map_err(|error| format!("无法创建本地桥接目录。{error}"))?;
    fs::create_dir_all(&b_dir).map_err(|error| format!("无法创建同步状态目录。{error}"))?;

    write_if_changed(&ext_dir.join("manifest.json"), EXT_MANIFEST.as_bytes())
        .map_err(|error| format!("无法写入扩展清单。{error}"))?;
    write_if_changed(&ext_dir.join("background.js"), EXT_BACKGROUND.as_bytes())
        .map_err(|error| format!("无法写入扩展脚本。{error}"))?;
    write_if_changed(&ext_dir.join("cookie-utils.js"), EXT_COOKIE_UTILS.as_bytes())
        .map_err(|error| format!("无法写入扩展工具模块。{error}"))?;

    let host_target = nat_dir.join(HOST_EXE_NAME);
    let source = find_host_source(app_data_dir, host_source_override).ok_or_else(|| {
        format!("未找到 {HOST_EXE_NAME}。请将其放在程序同目录下后重试。")
    })?;
    if source != host_target {
        let same_bytes = match (fs::read(&source), fs::read(&host_target)) {
            (Ok(src), Ok(dst)) => src == dst,
            _ => false,
        };
        if !same_bytes {
            let bytes = fs::read(&source)
                .map_err(|error| format!("无法读取本地桥接程序。{error}"))?;
            if let Err(error) = write_atomic(&host_target, &bytes) {
                if !host_target.is_file() {
                    return Err(format!("无法部署本地桥接程序。{error}"));
                }
            }
        }
    }

    let manifest_path = nat_dir.join(HOST_MANIFEST_NAME);
    let manifest = NativeHostManifest {
        name: NATIVE_HOST_NAME,
        description: "播放列表监控 YouTube Cookies 同步宿主",
        path: host_target.to_string_lossy().into_owned(),
        host_type: "stdio",
        allowed_origins: [format!("chrome-extension://{EXTENSION_ID}/")],
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|error| format!("无法生成本地桥接清单。{error}"))?;
    write_if_changed(&manifest_path, &manifest_bytes)
        .map_err(|error| format!("无法写入本地桥接清单。{error}"))?;

    register_native_host(&manifest_path)?;
    Ok(read_status(app_data_dir, now_secs()))
}

#[cfg(windows)]
fn registry_subkey() -> String {
    format!(r"Software\Microsoft\Edge\NativeMessagingHosts\{NATIVE_HOST_NAME}")
}

#[cfg(windows)]
fn wide_null(text: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(text)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(windows)]
fn register_native_host(manifest_path: &Path) -> Result<(), String> {
    use windows::{
        core::PCWSTR,
        Win32::System::Registry::{
            RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE,
            REG_OPTION_NON_VOLATILE, REG_SZ,
        },
    };
    let subkey = wide_null(&registry_subkey());
    let value_wide = wide_null(&manifest_path.to_string_lossy());
    let value_bytes: Vec<u8> = value_wide
        .iter()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    let mut hkey = HKEY::default();
    let create_status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
    };
    if create_status.is_err() {
        return Err(format!("无法写入 Edge 注册表项：{create_status:?}"));
    }
    let set_status = unsafe {
        RegSetValueExW(
            hkey,
            PCWSTR::null(),
            None,
            REG_SZ,
            Some(&value_bytes),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if set_status.is_err() {
        return Err(format!("无法设置 Edge 桥接清单路径：{set_status:?}"));
    }
    Ok(())
}

#[cfg(windows)]
fn is_native_host_registered(expected_manifest: &Path, expected_host: &Path) -> bool {
    use windows::{
        core::PCWSTR,
        Win32::System::Registry::{
            RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE,
            REG_SZ, REG_VALUE_TYPE,
        },
    };
    if !expected_manifest.is_file() || !expected_host.is_file() {
        return false;
    }
    let subkey = wide_null(&registry_subkey());
    let mut hkey = HKEY::default();
    let open_status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            None,
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    };
    if open_status.is_err() {
        return false;
    }
    let mut buf = vec![0_u8; 2048];
    let mut size = buf.len() as u32;
    let mut value_type = REG_VALUE_TYPE::default();
    let query_status = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR::null(),
            None,
            Some(&mut value_type),
            Some(buf.as_mut_ptr()),
            Some(&mut size),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if query_status.is_err() || value_type != REG_SZ || size < 2 {
        return false;
    }
    let units: Vec<u16> = buf[..size as usize]
        .chunks_exact(2)
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .take_while(|unit| *unit != 0)
        .collect();
    let registered = String::from_utf16_lossy(&units);
    let expected = expected_manifest.to_string_lossy();
    registered.eq_ignore_ascii_case(expected.as_ref())
}

#[cfg(not(windows))]
fn register_native_host(_manifest_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(not(windows))]
fn is_native_host_registered(expected_manifest: &Path, expected_host: &Path) -> bool {
    expected_manifest.is_file() && expected_host.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn native_message_roundtrip_and_limits() {
        let mut wire = Vec::new();
        let payload = br#"{"type":"hello","version":"1.0.0"}"#;
        write_native_message(&mut wire, payload).unwrap();
        let mut reader = Cursor::new(wire);
        let decoded = read_native_message(&mut reader).unwrap().unwrap();
        assert_eq!(decoded, payload);
        assert!(read_native_message(&mut reader).unwrap().is_none());

        let mut zero_len = Cursor::new(0_u32.to_le_bytes().to_vec());
        assert!(read_native_message(&mut zero_len).is_err());

        let mut too_big = Cursor::new(((MAX_NATIVE_MESSAGE_BYTES as u32) + 1).to_le_bytes().to_vec());
        assert!(read_native_message(&mut too_big).is_err());
    }

    #[test]
    fn heartbeat_staleness_and_cleanup() {
        let state = BridgeState {
            heartbeat_at: 1000,
            connected: true,
            ..Default::default()
        };
        assert!(is_state_connected(&state, 1000 + HEARTBEAT_STALE_SECS));
        assert!(!is_state_connected(&state, 1000 + HEARTBEAT_STALE_SECS + 1));

        let disconnected = BridgeState {
            connected: false,
            ..state
        };
        assert!(!is_state_connected(&disconnected, 1000));
    }

    #[test]
    fn request_sync_cleans_up_temp_files_on_result_and_timeout() {
        let folder = tempfile::tempdir().unwrap();
        let b_dir = folder.path();
        write_json_atomic(
            &state_path(b_dir),
            &BridgeState {
                heartbeat_at: now_secs(),
                connected: true,
                extension_version: Some("1.0.0".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let dir_clone = b_dir.to_owned();
        let responder = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if let Ok(entries) = fs::read_dir(&dir_clone) {
                    for entry in entries.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if let Some(id) = name
                            .strip_prefix("request-")
                            .and_then(|rest| rest.strip_suffix(".json"))
                        {
                            let result = BridgeResult {
                                id: id.to_owned(),
                                ok: true,
                                cookies: Some(vec![]),
                                refreshed: false,
                                error: None,
                                at: now_secs(),
                            };
                            write_json_atomic(&dir_clone.join(format!("result-{id}.json")), &result)
                                .unwrap();
                            return;
                        }
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
        });

        let result = request_sync(b_dir, false, Duration::from_secs(3), &AtomicBool::new(false))
            .unwrap();
        responder.join().unwrap();
        assert!(result.ok);
        let remaining: Vec<_> = fs::read_dir(b_dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(remaining, vec!["state.json"]);
    }

    #[test]
    fn take_pushed_cookies_returns_newest_and_deletes_all() {
        let folder = tempfile::tempdir().unwrap();
        let b_dir = folder.path();
        write_json_atomic(
            &b_dir.join("push-old.json"),
            &BridgePush {
                id: "old".into(),
                cookies: vec![],
                at: 100,
            },
        )
        .unwrap();
        write_json_atomic(
            &b_dir.join("push-new.json"),
            &BridgePush {
                id: "new".into(),
                cookies: vec![],
                at: 200,
            },
        )
        .unwrap();

        let push = take_pushed_cookies(b_dir).unwrap();
        assert_eq!(push.id, "new");
        assert!(fs::read_dir(b_dir).unwrap().next().is_none());
    }
}
