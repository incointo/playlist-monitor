use crate::downloader::{Failure, FailureKind, Progress, Tools};
use crate::edge_bridge::{self, BridgeCookie, EdgeBridgeStatus};
use crate::media_files::{available_space, file_identity, prepare_move, publish_move};
use crate::storage::{
    import_cookie_file, import_cookie_records, scan_existing, video_file_id, ChannelTab,
    CookieRecord, ExistingFiles, FileStatus, ItemState, MoveJournal, Playlist, QueueItem,
    Settings, Store, AMBIGUOUS_FILE,
};
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager, State, WindowEvent};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum CookieState {
    Missing,
    Unchecked,
    Valid,
    Expired,
    Blocked,
    Unreachable,
}

#[derive(Default, Serialize)]
struct Counts {
    seen: usize,
    queued: usize,
    completed: usize,
    failed: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PlaylistSummary {
    id: String,
    name: String,
    playlist_url: String,
    monitoring: bool,
    archived: bool,
    auto_download: bool,
    last_check_at: Option<u64>,
    queued: usize,
    is_channel: bool,
    channel_tabs: Vec<ChannelTab>,
    has_filters: bool,
    fetch_limit: Option<u32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DisplayItem {
    #[serde(flatten)]
    item: QueueItem,
    file_status: FileStatus,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    settings: Settings,
    monitoring: bool,
    busy: bool,
    cookie_state: CookieState,
    status: String,
    notice: Option<String>,
    last_check_at: Option<u64>,
    next_check_at: Option<u64>,
    counts: Counts,
    progress: Option<Progress>,
    current_title: Option<String>,
    items: Vec<DisplayItem>,
    selected_id: Option<String>,
    playlists: Vec<PlaylistSummary>,
    output_dir: Option<PathBuf>,
    active_id: Option<String>,
    operation: Option<&'static str>,
    edge_bridge: EdgeBridgeStatus,
}

struct Activity {
    cookie: CookieState,
    status: String,
    next_check: Option<u64>,
    retry_at: u64,
    last_alert: Option<String>,
    download_blocked: bool,
}

impl Activity {
    fn new(cookie: CookieState, monitoring: bool) -> Self {
        Self {
            cookie,
            status: "就绪。".into(),
            next_check: monitoring.then(now),
            retry_at: 0,
            last_alert: None,
            download_blocked: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Checking,
    Downloading,
    Moving,
}

impl Operation {
    fn label(self) -> &'static str {
        match self {
            Self::Checking => "checking",
            Self::Downloading => "downloading",
            Self::Moving => "moving",
        }
    }
}

struct Active {
    id: String,
    operation: Operation,
    automatic: bool,
}

struct CachedFile {
    path: Option<PathBuf>,
    checked: Instant,
    status: FileStatus,
}

struct Notice {
    playlist_id: String,
    message: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CycleMode {
    FullCheck,
    DownloadOnly,
    ProbeOnly,
    ManualEdgeSync,
}

impl CycleMode {
    fn checks_listing(self) -> bool {
        self == Self::FullCheck
    }

    fn downloads(self) -> bool {
        matches!(self, Self::FullCheck | Self::DownloadOnly)
    }

    fn force_edge_sync(self) -> bool {
        self == Self::ManualEdgeSync
    }
}

struct Session {
    store: Store,
    activities: HashMap<String, Activity>,
    cache: HashMap<(String, String), CachedFile>,
    active: Option<Active>,
    exiting: bool,
    requested: VecDeque<String>,
    focused: Option<String>,
    progress: Option<Progress>,
    current_title: Option<String>,
    latest_notice: Option<Notice>,
    edge_sync_cooldown_until: u64,
    startup_probe: Option<String>,
    edge_sync_requested: Option<String>,
}

fn find_playlist<'a>(store: &'a Store, id: &str) -> Result<&'a Playlist, String> {
    store
        .playlists
        .iter()
        .find(|list| list.settings.playlist_id() == id)
        .ok_or_else(|| "找不到此监控列表。".into())
}

fn find_playlist_mut<'a>(store: &'a mut Store, id: &str) -> Result<&'a mut Playlist, String> {
    store
        .playlists
        .iter_mut()
        .find(|list| list.settings.playlist_id() == id)
        .ok_or_else(|| "找不到此监控列表。".into())
}

fn editable_playlist<'a>(store: &'a mut Store, id: &str) -> Result<&'a mut Playlist, String> {
    let list = find_playlist_mut(store, id)?;
    if list.archived {
        return Err("请先恢复此监控列表。".into());
    }
    Ok(list)
}

fn counts(items: &[QueueItem]) -> Counts {
    let count = |wanted| items.iter().filter(|item| item.state == wanted).count();
    Counts {
        seen: items.len(),
        queued: count(ItemState::Queued) + count(ItemState::Downloading),
        completed: count(ItemState::Completed),
        failed: count(ItemState::Failed),
    }
}

impl Session {
    fn new(store: Store, cookie: CookieState) -> Self {
        let activities = store
            .playlists
            .iter()
            .map(|list| {
                (
                    list.settings.playlist_id().to_owned(),
                    Activity::new(cookie, list.monitoring && !list.archived),
                )
            })
            .collect();
        let has_active_monitor = store
            .playlists
            .iter()
            .any(|list| list.monitoring && !list.archived);
        let startup_probe = (!has_active_monitor)
            .then(|| {
                store
                    .playlists
                    .iter()
                    .find(|list| !list.archived)
                    .map(|list| list.settings.playlist_id().to_owned())
            })
            .flatten();
        Self {
            store,
            activities,
            cache: HashMap::new(),
            active: None,
            exiting: false,
            requested: VecDeque::new(),
            focused: None,
            progress: None,
            current_title: None,
            latest_notice: None,
            edge_sync_cooldown_until: 0,
            startup_probe,
            edge_sync_requested: None,
        }
    }

    fn activity(&mut self, id: &str) -> &mut Activity {
        self.activities
            .entry(id.to_owned())
            .or_insert_with(|| Activity::new(CookieState::Unchecked, false))
    }

    fn request_check(&mut self, id: &str) {
        if !self.exiting && !self.requested.iter().any(|list| list == id) {
            self.requested.push_back(id.to_owned());
        }
    }

    fn snapshot(&mut self, preferred: Option<&str>) -> Snapshot {
        let list = preferred
            .and_then(|id| find_playlist(&self.store, id).ok())
            .or_else(|| self.store.playlists.iter().find(|list| !list.archived))
            .or_else(|| self.store.playlists.first());
        let selected = list.map(|list| list.settings.playlist_id().to_owned());
        let activity = selected.as_ref().and_then(|id| self.activities.get(id));
        let is_active = self
            .active
            .as_ref()
            .is_some_and(|active| Some(&active.id) == selected.as_ref());
        let mut items = Vec::new();
        if let Some(list) = list {
            let id = list.settings.playlist_id().to_owned();
            for item in &list.items {
                let status = if item.state == ItemState::Completed {
                    let recently_checked =
                        self.cache
                            .get(&(id.clone(), item.id.clone()))
                            .filter(|cached| {
                                cached.path == item.file_path
                                    && cached.checked.elapsed() < Duration::from_secs(8)
                            });
                    if let Some(cached) = recently_checked {
                        cached.status
                    } else {
                        let status = item.file_status();
                        self.cache.insert(
                            (id.clone(), item.id.clone()),
                            CachedFile {
                                path: item.file_path.clone(),
                                checked: Instant::now(),
                                status,
                            },
                        );
                        status
                    }
                } else {
                    FileStatus::Unknown
                };
                items.push(DisplayItem {
                    item: item.clone(),
                    file_status: status,
                });
            }
        }
        items.sort_by(|left, right| {
            (left.item.index, &left.item.id).cmp(&(right.item.index, &right.item.id))
        });
        Snapshot {
            settings: list
                .map(|list| list.settings.clone())
                .unwrap_or_else(|| Settings::new(Path::new(&self.store.workspace_dir))),
            monitoring: list.is_some_and(|list| list.monitoring && !list.archived),
            busy: self.active.is_some(),
            cookie_state: activity.map_or(CookieState::Missing, |entry| entry.cookie),
            status: activity
                .map_or_else(|| "请添加监控列表。".into(), |entry| entry.status.clone()),
            notice: self.latest_notice.as_ref().and_then(|notice| {
                if selected.as_deref() == Some(notice.playlist_id.as_str()) {
                    activity
                        .is_none_or(|entry| entry.status != notice.message)
                        .then(|| notice.message.clone())
                } else {
                    let name = find_playlist(&self.store, &notice.playlist_id)
                        .map_or(notice.playlist_id.as_str(), |list| {
                            list.settings.name.as_str()
                        });
                    Some(format!("{name} · {}", notice.message))
                }
            }),
            last_check_at: list.and_then(|list| list.last_check_at),
            next_check_at: activity.and_then(|entry| entry.next_check),
            counts: list.map_or_else(Counts::default, |list| counts(&list.items)),
            progress: is_active.then(|| self.progress.clone()).flatten(),
            current_title: is_active.then(|| self.current_title.clone()).flatten(),
            items,
            selected_id: selected,
            playlists: self
                .store
                .playlists
                .iter()
                .map(|list| PlaylistSummary {
                    id: list.settings.playlist_id().to_owned(),
                    name: list.settings.name.clone(),
                    playlist_url: list.settings.playlist_url.clone(),
                    monitoring: list.monitoring && !list.archived,
                    archived: list.archived,
                    auto_download: list.settings.auto_download,
                    last_check_at: list.last_check_at,
                    queued: counts(&list.items).queued,
                    is_channel: list.settings.is_channel(),
                    channel_tabs: list.settings.channel_tabs.clone(),
                    has_filters: !list.settings.title_include.is_empty()
                        || !list.settings.title_exclude.is_empty(),
                    fetch_limit: list.settings.fetch_limit,
                })
                .collect(),
            output_dir: list.map(|list| list.settings.output_dir()),
            active_id: self.active.as_ref().map(|active| active.id.clone()),
            operation: self.active.as_ref().map(|active| active.operation.label()),
            edge_bridge: EdgeBridgeStatus {
                installed: false,
                registered: false,
                connected: false,
                extension_id: edge_bridge::EXTENSION_ID.to_owned(),
                extension_dir: String::new(),
                extension_version: None,
                last_sync_at: None,
                last_error: None,
            },
        }
    }
}

struct Runtime {
    session: Mutex<Session>,
    cancel: AtomicBool,
    app_data_dir: PathBuf,
    bridge_dir: PathBuf,
    store_path: PathBuf,
    cookie_path: PathBuf,
    events_path: PathBuf,
    desktop_notices: Option<SyncSender<String>>,
}

impl Runtime {
    fn snapshot(&self, session: &mut Session, preferred: Option<&str>) -> Snapshot {
        let mut snap = session.snapshot(preferred);
        snap.edge_bridge = edge_bridge::read_status(&self.app_data_dir, now());
        snap
    }

    fn lock(&self) -> MutexGuard<'_, Session> {
        self.session
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn update_store<T>(
        &self,
        session: &mut Session,
        change: impl FnOnce(&mut Store) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut next = session.store.clone();
        let result = change(&mut next)?;
        next.save(&self.store_path)?;
        session.store = next;
        Ok(result)
    }

    fn cookie_on_disk(&self) -> CookieState {
        if self.cookie_path.is_file() {
            CookieState::Unchecked
        } else {
            CookieState::Missing
        }
    }

    fn notice(&self, id: &str, message: &str, dedup: bool) {
        let name = {
            let mut session = self.lock();
            let entry = session.activity(id);
            if dedup && entry.last_alert.as_deref() == Some(message) {
                return;
            }
            if dedup {
                entry.last_alert = Some(message.to_owned());
            }
            session.latest_notice = Some(Notice {
                playlist_id: id.to_owned(),
                message: message.to_owned(),
            });
            find_playlist(&session.store, id)
                .map_or_else(|_| id.to_owned(), |list| list.settings.name.clone())
        };
        let message = format!("{name} · {message}");
        if let Ok(mut file) = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&self.events_path)
        {
            let _ = writeln!(file, "{}  {}", now(), message);
        }
        if let Some(notices) = &self.desktop_notices {
            let _ = notices.try_send(message);
        }
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[tauri::command]
fn get_snapshot(runtime: State<'_, Runtime>, playlist_id: Option<String>) -> Snapshot {
    let mut session = runtime.lock();
    let snapshot = runtime.snapshot(&mut session, playlist_id.as_deref());
    session.focused = snapshot.selected_id.clone();
    snapshot
}

#[tauri::command]
fn save_settings(
    runtime: State<'_, Runtime>,
    playlist_id: Option<String>,
    mut settings: Settings,
) -> Result<Snapshot, String> {
    let mut session = runtime.lock();
    if settings.workspace_dir.trim().is_empty() {
        settings
            .workspace_dir
            .clone_from(&session.store.workspace_dir);
    }
    let settings = settings.normalize()?;
    let id = settings.playlist_id().to_owned();
    let workspace_changed = session.store.workspace_dir != settings.workspace_dir;
    if workspace_changed && session.store.pending_move.is_some() {
        return Err("上一次移动尚未核对。请重新打开应用后再更改工作目录。".into());
    }
    if let Some(active) = &session.active {
        if workspace_changed || active.id == id {
            return Err("请等相关任务结束后再修改设置。".into());
        }
    }
    if playlist_id.as_ref().is_some_and(|previous| previous != &id) {
        return Err("请新增另一个播放列表，保留当前列表的记录。".into());
    }

    let probe_changed = runtime.update_store(&mut session, |store| {
        if workspace_changed {
            store.workspace_dir.clone_from(&settings.workspace_dir);
            for list in &mut store.playlists {
                list.settings.workspace_dir.clone_from(&store.workspace_dir);
            }
        }
        if playlist_id.is_some() {
            let list = editable_playlist(store, &id)?;
            let changed = list.settings.probe_url != settings.probe_url;
            list.settings = settings;
            Ok(changed)
        } else {
            if find_playlist(store, &id).is_ok() {
                return Err("此播放列表已存在。若已归档，可以从归档区恢复。".into());
            }
            store.playlists.push(Playlist::new(settings));
            Ok(true)
        }
    })?;
    let monitoring = find_playlist(&session.store, &id)?.monitoring;
    let entry = session.activity(&id);
    if probe_changed || workspace_changed {
        entry.cookie = runtime.cookie_on_disk();
        entry.download_blocked = false;
        entry.retry_at = 0;
        entry.last_alert = None;
    }
    entry.next_check = monitoring.then(now);
    entry.status = "设置已保存。".into();
    Ok(runtime.snapshot(&mut session, Some(&id)))
}

#[tauri::command]
fn import_cookies(
    runtime: State<'_, Runtime>,
    path: String,
    playlist_id: Option<String>,
) -> Result<Snapshot, String> {
    let mut session = runtime.lock();
    if session.active.is_some() {
        return Err("请等当前任务结束后再导入 Cookies。".into());
    }
    import_cookie_file(Path::new(&path), &runtime.cookie_path)?;
    session.edge_sync_cooldown_until = 0;
    session.latest_notice = None;
    for entry in session.activities.values_mut() {
        entry.cookie = CookieState::Unchecked;
        entry.last_alert = None;
        entry.download_blocked = false;
        entry.retry_at = 0;
        entry.status = "Cookies 已导入，等待验证。".into();
        if entry.next_check.is_some() {
            entry.next_check = Some(now());
        }
    }
    if let Some(id) = playlist_id.as_deref() {
        if find_playlist(&session.store, id).is_ok_and(|list| {
            !list.archived
                && !list
                    .items
                    .iter()
                    .any(|item| item.state == ItemState::Queued && item.manual)
        }) {
            session.request_check(id);
        }
    }
    Ok(runtime.snapshot(&mut session, playlist_id.as_deref()))
}

#[tauri::command]
fn sync_cookies_from_edge(
    runtime: State<'_, Runtime>,
    playlist_id: Option<String>,
) -> Result<Snapshot, String> {
    let mut session = runtime.lock();
    if session.exiting {
        return Err("应用正在退出。".into());
    }
    if !edge_bridge::is_connected(&runtime.bridge_dir, now()) {
        return Err("未检测到已连接的 Edge 扩展。请先打开 Edge 并启用扩展。".into());
    }
    let target = playlist_id
        .as_deref()
        .and_then(|id| find_playlist(&session.store, id).ok())
        .filter(|list| !list.archived)
        .or_else(|| session.store.playlists.iter().find(|list| !list.archived))
        .map(|list| list.settings.playlist_id().to_owned())
        .ok_or("请先添加或恢复一个监控列表。")?;
    session.edge_sync_cooldown_until = 0;
    session.edge_sync_requested = Some(target.clone());
    session.activity(&target).status = "正在排队从 Edge 同步 Cookies…".into();
    Ok(runtime.snapshot(&mut session, Some(&target)))
}

#[tauri::command]
fn setup_edge_bridge(runtime: State<'_, Runtime>) -> Result<Snapshot, String> {
    edge_bridge::install_bridge(&runtime.app_data_dir, None)?;
    let mut session = runtime.lock();
    let focused = session.focused.clone();
    Ok(runtime.snapshot(&mut session, focused.as_deref()))
}

#[tauri::command]
fn open_edge_extension_dir(runtime: State<'_, Runtime>) -> Result<(), String> {
    let dir = edge_bridge::extension_dir(&runtime.app_data_dir);
    fs::create_dir_all(&dir).map_err(|error| format!("无法打开扩展目录。{error}"))?;
    Command::new("explorer.exe")
        .arg(dir)
        .spawn()
        .map(|_| ())
        .map_err(|_| "无法打开扩展目录。".into())
}

#[tauri::command]
fn set_monitoring(
    runtime: State<'_, Runtime>,
    playlist_id: String,
    enabled: bool,
) -> Result<Snapshot, String> {
    let mut session = runtime.lock();
    if session.exiting {
        return Err("应用正在退出。".into());
    }
    runtime.update_store(&mut session, |store| {
        editable_playlist(store, &playlist_id)?.monitoring = enabled;
        Ok(())
    })?;
    let stopping = !enabled
        && session
            .active
            .as_ref()
            .is_some_and(|active| active.id == playlist_id && active.automatic);
    if stopping {
        runtime.cancel.store(true, Ordering::Release);
    }
    let entry = session.activity(&playlist_id);
    entry.next_check = enabled.then(now);
    if enabled {
        entry.retry_at = 0;
        entry.status = "监控已开启，等待检查。".into();
    } else {
        entry.status = if stopping {
            "正在停止自动任务…"
        } else {
            "定时监控已暂停。"
        }
        .into();
    }
    Ok(runtime.snapshot(&mut session, Some(&playlist_id)))
}

#[tauri::command]
fn set_archived(
    runtime: State<'_, Runtime>,
    playlist_id: String,
    archived: bool,
) -> Result<Snapshot, String> {
    let mut session = runtime.lock();
    if session
        .active
        .as_ref()
        .is_some_and(|active| active.id == playlist_id)
    {
        return Err("请等此列表的当前任务结束后再归档。".into());
    }
    runtime.update_store(&mut session, |store| {
        let list = find_playlist_mut(store, &playlist_id)?;
        if list.archived != archived {
            list.archived = archived;
            list.monitoring = false;
        }
        Ok(())
    })?;
    session.requested.retain(|id| id != &playlist_id);
    let entry = session.activity(&playlist_id);
    entry.next_check = None;
    entry.status = if archived {
        "列表已归档，文件和记录已保留。"
    } else {
        "列表已恢复，定时监控已暂停。"
    }
    .into();
    Ok(runtime.snapshot(&mut session, Some(&playlist_id)))
}

#[tauri::command]
fn check_now(runtime: State<'_, Runtime>, playlist_id: String) -> Result<Snapshot, String> {
    let mut session = runtime.lock();
    if find_playlist(&session.store, &playlist_id)?.archived {
        return Err("请先恢复此监控列表。".into());
    }
    session.request_check(&playlist_id);
    Ok(runtime.snapshot(&mut session, Some(&playlist_id)))
}

fn queue_selection(
    runtime: &Runtime,
    id: &str,
    destination: Option<&Path>,
    select: impl FnOnce(&Playlist) -> Vec<String>,
) -> Result<Snapshot, String> {
    let mut session = runtime.lock();
    if session.store.pending_move.is_some()
        || session
            .active
            .as_ref()
            .is_some_and(|active| active.operation == Operation::Moving)
    {
        return Err("请等文件移动结束后再修改下载队列。".into());
    }
    let list = find_playlist(&session.store, id)?;
    let ids = select(list);
    let added = runtime.update_store(&mut session, |store| {
        editable_playlist(store, id)?.enqueue_selected(&ids, destination)
    })?;
    if !session
        .active
        .as_ref()
        .is_some_and(|active| active.id == id)
    {
        session.activity(id).status = if added == 0 {
            "没有新的可下载任务。".into()
        } else {
            format!("已加入 {added} 个手动下载任务。")
        };
    }
    Ok(runtime.snapshot(&mut session, Some(id)))
}

#[tauri::command]
fn enqueue_selected(
    runtime: State<'_, Runtime>,
    playlist_id: String,
    video_ids: Vec<String>,
    destination: Option<String>,
) -> Result<Snapshot, String> {
    queue_selection(
        &runtime,
        &playlist_id,
        destination.as_deref().map(Path::new),
        |_| video_ids,
    )
}

fn requeue_state(runtime: &Runtime, id: &str, state: ItemState) -> Result<Snapshot, String> {
    queue_selection(runtime, id, None, |list| {
        list.items
            .iter()
            .filter(|item| item.state == state)
            .map(|item| item.id.clone())
            .collect()
    })
}

#[tauri::command]
fn enqueue_existing(runtime: State<'_, Runtime>, playlist_id: String) -> Result<Snapshot, String> {
    requeue_state(&runtime, &playlist_id, ItemState::Known)
}

#[tauri::command]
fn retry_failed(runtime: State<'_, Runtime>, playlist_id: String) -> Result<Snapshot, String> {
    requeue_state(&runtime, &playlist_id, ItemState::Failed)
}

#[tauri::command]
fn open_output(runtime: State<'_, Runtime>, playlist_id: String) -> Result<(), String> {
    let output = find_playlist(&runtime.lock().store, &playlist_id)?
        .settings
        .output_dir();
    fs::create_dir_all(&output).map_err(|error| format!("无法打开默认下载目录。{error}"))?;
    Command::new("explorer.exe")
        .arg(output)
        .spawn()
        .map(|_| ())
        .map_err(|_| "无法打开默认下载目录。".into())
}

fn exclusive_workspace_lock(workspace: &Path) -> Result<File, String> {
    let records = workspace.join("records");
    fs::create_dir_all(&records).map_err(|_| "无法创建下载记录目录。".to_owned())?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    options
        .open(records.join("download.lock"))
        .map_err(|_| "无法取得下载锁。请检查目录权限，或等正在运行的旧下载脚本结束。".to_owned())
}

fn classify_cookie(error: &Failure) -> CookieState {
    match error.kind {
        FailureKind::Auth => CookieState::Expired,
        FailureKind::Unavailable | FailureKind::RateLimited => CookieState::Blocked,
        _ => CookieState::Unreachable,
    }
}

fn cookie_message(state: CookieState, failure: Option<&Failure>) -> String {
    match state {
        CookieState::Missing => "请导入从浏览器导出的 YouTube Cookies TXT。".into(),
        CookieState::Expired => "YouTube 登录已失效。请重新导入 Cookies，队列已保留。".into(),
        CookieState::Blocked | CookieState::Unreachable => failure
            .map(|error| format!("暂时无法验证 YouTube 登录。{}", error.message))
            .unwrap_or_else(|| "暂时无法验证 YouTube 登录。".into()),
        _ => "YouTube 登录验证通过。".into(),
    }
}

fn pending_items(list: &Playlist, allow_auto: bool) -> Vec<QueueItem> {
    if list.archived {
        return Vec::new();
    }
    let mut pending: Vec<_> = list
        .items
        .iter()
        .filter(|item| {
            item.state == ItemState::Queued
                && (item.manual || (allow_auto && list.monitoring && list.settings.auto_download))
        })
        .cloned()
        .collect();
    pending.sort_by_key(|item| (item.index, item.id.clone()));
    pending
}

fn discover_existing(settings: &Settings, legacy_targets: Vec<PathBuf>) -> ExistingFiles {
    let primary = settings.output_dir();
    let mut folders = HashSet::new();
    let mut existing = ExistingFiles::new();
    for folder in std::iter::once(primary)
        .chain(std::iter::once(settings.legacy_output_dir()))
        .chain(legacy_targets)
    {
        if !folders.insert(path_key(&folder)) {
            continue;
        }
        if let Ok(files) = scan_existing(&folder) {
            for (id, paths) in files {
                existing.entry(id).or_default().extend(paths);
            }
        }
    }
    existing
}

fn collect_cross_list_completed(store: &Store, exclude_id: &str) -> ExistingFiles {
    let mut existing = ExistingFiles::new();
    for list in &store.playlists {
        if list.settings.playlist_id() == exclude_id {
            continue;
        }
        for item in &list.items {
            if item.state == ItemState::Completed && item.file_status() == FileStatus::Available {
                if let Some(path) = &item.file_path {
                    existing
                        .entry(item.id.clone())
                        .or_default()
                        .push(path.clone());
                }
            }
        }
    }
    existing
}

fn refresh_listing(
    runtime: &Runtime,
    settings: &Settings,
    tools: &Tools,
    authenticated: bool,
) -> Result<Option<usize>, Failure> {
    let id = settings.playlist_id();
    let cookie = authenticated.then_some(runtime.cookie_path.as_path());
    let mut videos = tools.list_source(settings, cookie, &runtime.cancel)?;
    if runtime.cancel.load(Ordering::Acquire) {
        return Ok(None);
    }
    let (legacy_targets, cross_list) = {
        let session = runtime.lock();
        let legacy_targets = find_playlist(&session.store, id)
            .map_err(|message| Failure {
                kind: FailureKind::Other,
                message,
            })?
            .items
            .iter()
            .filter(|item| item.state == ItemState::Completed && item.file_path.is_none())
            .filter_map(|item| item.target_dir.clone())
            .collect();
        let cross_list = collect_cross_list_completed(&session.store, id);
        (legacy_targets, cross_list)
    };
    let mut existing = discover_existing(settings, legacy_targets);
    for (video_id, paths) in cross_list {
        existing.entry(video_id).or_insert(paths);
    }
    let partial_listing = !authenticated || settings.is_channel() || settings.fetch_limit.is_some();
    let mut session = runtime.lock();
    let count = runtime
        .update_store(&mut session, |store| {
            let list = find_playlist_mut(store, id)?;
            let old_ids: HashSet<_> = list.items.iter().map(|item| item.id.clone()).collect();
            let baseline = list.initialized;
            let additions = if baseline {
                videos
                    .iter()
                    .filter(|video| !old_ids.contains(&video.id))
                    .count()
            } else {
                0
            };
            if !authenticated {
                // An incomplete logged-out listing must preserve restricted entries
                // and leave new videos eligible for the next authenticated scan.
                if baseline && list.settings.auto_download {
                    videos.retain(|video| old_ids.contains(&video.id));
                }
                let visible: HashSet<_> = videos.iter().map(|video| video.id.clone()).collect();
                videos.extend(
                    list.items
                        .iter()
                        .filter(|item| {
                            item.state != ItemState::Removed && !visible.contains(&item.id)
                        })
                        .map(QueueItem::video),
                );
            }
            list.reconcile_with_options(videos, &existing, partial_listing);
            if !authenticated {
                list.initialized = baseline;
            }
            list.last_check_at = Some(now());
            Ok(if authenticated { additions } else { 0 })
        })
        .map_err(|message| Failure {
            kind: FailureKind::Other,
            message,
        })?;
    Ok(Some(count))
}

fn mark_cookie(runtime: &Runtime, id: &str, state: CookieState) {
    let mut session = runtime.lock();
    let entry = session.activity(id);
    entry.cookie = state;
    entry.download_blocked = matches!(state, CookieState::Missing | CookieState::Expired);
    entry.retry_at = now()
        + match state {
            CookieState::Blocked => 300,
            CookieState::Unreachable => 60,
            _ => 0,
        };
}

fn save_item(
    runtime: &Runtime,
    session: &mut Session,
    id: &str,
    video_id: &str,
    change: impl FnOnce(&mut QueueItem),
) -> Result<(), String> {
    runtime.update_store(session, |store| {
        let item = find_playlist_mut(store, id)?
            .items
            .iter_mut()
            .find(|item| item.id == video_id)
            .ok_or("找不到此视频。")?;
        change(item);
        Ok(())
    })
}

fn mark_completed(
    runtime: &Runtime,
    session: &mut Session,
    id: &str,
    video_id: &str,
    path: PathBuf,
) -> Result<(), String> {
    save_item(runtime, session, id, video_id, |item| {
        item.state = ItemState::Completed;
        item.file_path = Some(path);
        item.attempts = 0;
        item.reason = None;
    })
}

fn bridge_cookies_to_records(cookies: Vec<BridgeCookie>) -> Vec<CookieRecord> {
    cookies
        .into_iter()
        .map(|cookie| CookieRecord {
            domain: cookie.domain,
            host_only: cookie.host_only,
            path: cookie.path,
            secure: cookie.secure,
            http_only: cookie.http_only,
            session: cookie.session,
            expiration_date: cookie.expiration_date,
            name: cookie.name,
            value: cookie.value,
        })
        .collect()
}

const EDGE_SYNC_COOLDOWN_SECS: u64 = 300;

fn edge_error_message(code: &str) -> &'static str {
    match code {
        "login" => "请在 Edge 中登录 YouTube 后再同步。",
        "empty" => "未在 Edge 中读取到可用的 YouTube Cookies。",
        "timeout" => "Edge 同步超时，请确认 Edge 已打开且网络正常。",
        _ => "Edge 扩展暂时无法同步 Cookies。",
    }
}

fn mark_cookies_synced(runtime: &Runtime, id: &str, refreshed: bool) {
    let mut session = runtime.lock();
    session.edge_sync_cooldown_until = 0;
    for (playlist_id, entry) in session.activities.iter_mut() {
        entry.download_blocked = false;
        entry.retry_at = 0;
        entry.last_alert = None;
        if playlist_id == id {
            entry.cookie = CookieState::Valid;
        } else {
            entry.cookie = CookieState::Unchecked;
        }
    }
    drop(session);
    let message = if refreshed {
        "已通过 Edge 后台刷新并自动更新 YouTube Cookies。"
    } else {
        "已通过 Edge 扩展自动更新 YouTube Cookies。"
    };
    runtime.notice(id, message, false);
}

fn apply_synced_cookies(
    runtime: &Runtime,
    settings: &Settings,
    tools: &Tools,
    cookies: Vec<BridgeCookie>,
) -> Result<(), Failure> {
    let records = bridge_cookies_to_records(cookies);
    import_cookie_records(&records, &runtime.cookie_path)
        .map_err(|message| Failure {
            kind: FailureKind::Other,
            message,
        })?;
    tools.probe(&settings.probe_url, &runtime.cookie_path, &runtime.cancel)
}

fn try_edge_cookie_sync(
    runtime: &Runtime,
    settings: &Settings,
    tools: &Tools,
    force: bool,
) -> Option<Result<(), Failure>> {
    let id = settings.playlist_id();
    let current_time = now();
    if !edge_bridge::is_connected(&runtime.bridge_dir, current_time) {
        return None;
    }
    if !force && current_time < runtime.lock().edge_sync_cooldown_until {
        return None;
    }

    // Stage 1: Fast read of existing YouTube cookies from Edge without opening a tab.
    runtime.lock().activity(id).status = "检测到 Cookies 失效，正在从 Edge 自动同步…".into();
    let stage1 = edge_bridge::request_sync(
        &runtime.bridge_dir,
        false,
        Duration::from_secs(15),
        &runtime.cancel,
    );
    if runtime.cancel.load(Ordering::Acquire) {
        return Some(Err(Failure {
            kind: FailureKind::Cancelled,
            message: "已取消 Edge 同步。".into(),
        }));
    }

    let need_refresh_page;
    match stage1 {
        Ok(result) if result.ok => {
            if let Some(cookies) = result.cookies.filter(|list| !list.is_empty()) {
                match apply_synced_cookies(runtime, settings, tools, cookies) {
                    Ok(()) => {
                        mark_cookies_synced(runtime, id, false);
                        return Some(Ok(()));
                    }
                    Err(error) if error.kind == FailureKind::Auth => {
                        need_refresh_page = true;
                    }
                    Err(error) => {
                        if !force {
                            runtime.lock().edge_sync_cooldown_until = now() + EDGE_SYNC_COOLDOWN_SECS;
                        }
                        return Some(Err(error));
                    }
                }
            } else {
                need_refresh_page = true;
            }
        }
        Ok(result) => {
            let code = result.error.as_deref().unwrap_or("unknown");
            if code == "empty" {
                need_refresh_page = true;
            } else {
                if !force {
                    runtime.lock().edge_sync_cooldown_until = now() + EDGE_SYNC_COOLDOWN_SECS;
                }
                return Some(Err(Failure {
                    kind: if code == "login" {
                        FailureKind::Auth
                    } else {
                        FailureKind::Transient
                    },
                    message: edge_error_message(code).into(),
                }));
            }
        }
        Err(message) => {
            if !force {
                runtime.lock().edge_sync_cooldown_until = now() + EDGE_SYNC_COOLDOWN_SECS;
            }
            return Some(Err(Failure {
                kind: FailureKind::Transient,
                message,
            }));
        }
    }

    if !need_refresh_page || runtime.cancel.load(Ordering::Acquire) {
        return None;
    }

    // Stage 2: Silently refresh https://www.youtube.com/ in a background tab to rotate tokens.
    runtime.lock().activity(id).status = "正在通过 Edge 后台刷新 YouTube 会话并同步 Cookies…".into();
    let stage2 = edge_bridge::request_sync(
        &runtime.bridge_dir,
        true,
        Duration::from_secs(30),
        &runtime.cancel,
    );
    if runtime.cancel.load(Ordering::Acquire) {
        return Some(Err(Failure {
            kind: FailureKind::Cancelled,
            message: "已取消 Edge 同步。".into(),
        }));
    }
    match stage2 {
        Ok(result) if result.ok => {
            let cookies = result.cookies.unwrap_or_default();
            match apply_synced_cookies(runtime, settings, tools, cookies) {
                Ok(()) => {
                    mark_cookies_synced(runtime, id, true);
                    Some(Ok(()))
                }
                Err(error) => {
                    if !force {
                        runtime.lock().edge_sync_cooldown_until = now() + EDGE_SYNC_COOLDOWN_SECS;
                    }
                    Some(Err(error))
                }
            }
        }
        Ok(result) => {
            let code = result.error.as_deref().unwrap_or("unknown");
            if !force {
                runtime.lock().edge_sync_cooldown_until = now() + EDGE_SYNC_COOLDOWN_SECS;
            }
            Some(Err(Failure {
                kind: if code == "login" {
                    FailureKind::Auth
                } else {
                    FailureKind::Transient
                },
                message: edge_error_message(code).into(),
            }))
        }
        Err(message) => {
            if !force {
                runtime.lock().edge_sync_cooldown_until = now() + EDGE_SYNC_COOLDOWN_SECS;
            }
            Some(Err(Failure {
                kind: FailureKind::Transient,
                message,
            }))
        }
    }
}

fn download_pending(
    runtime: &Runtime,
    settings: &Settings,
    tools: &Tools,
    allow_auto: bool,
) -> Result<String, String> {
    download_pending_inner(runtime, settings, tools, allow_auto, false)
}

fn download_pending_inner(
    runtime: &Runtime,
    settings: &Settings,
    tools: &Tools,
    allow_auto: bool,
    retried_auth: bool,
) -> Result<String, String> {
    let id = settings.playlist_id();
    let pending = pending_items(find_playlist(&runtime.lock().store, id)?, allow_auto);
    if pending.is_empty() {
        return Ok("检查完成，暂无可执行的下载任务。".into());
    }

    let mut completed = 0;
    let mut failed = 0;
    for planned in pending {
        let mut session = runtime.lock();
        if runtime.cancel.load(Ordering::Acquire) {
            return Ok("本轮已暂停，待下载任务已保留。".into());
        }
        let list = find_playlist(&session.store, id)?;
        let Some(item) = list
            .items
            .iter()
            .find(|item| item.id == planned.id)
            .cloned()
        else {
            continue;
        };
        if item.state != ItemState::Queued
            || !(item.manual || (allow_auto && list.monitoring && list.settings.auto_download))
        {
            continue;
        }
        let output = item
            .target_dir
            .clone()
            .unwrap_or_else(|| settings.output_dir());
        let video = item.video();
        if let Some(active) = session.active.as_mut() {
            active.operation = Operation::Downloading;
            active.automatic = !item.manual;
        }
        session.current_title = Some(video.title.clone());
        session.progress = None;
        session.activity(id).status = format!("正在下载第 {} 集。", video.index);
        drop(session);

        // Recover an already published file if the previous process stopped
        // between finalizing the video and saving its record.
        let on_disk = match scan_existing(&output) {
            Ok(files) => files,
            Err(message) => {
                save_item(runtime, &mut runtime.lock(), id, &item.id, |item| {
                    item.state = ItemState::Failed;
                    item.reason = Some(message);
                })?;
                failed += 1;
                continue;
            }
        };
        let existing = item
            .file_path
            .clone()
            .filter(|_| item.file_status() == FileStatus::Available)
            .or_else(|| {
                on_disk
                    .get(&item.id)
                    .filter(|paths| paths.len() == 1)
                    .and_then(|paths| paths.first().cloned())
            })
            .or_else(|| {
                let cross = collect_cross_list_completed(&runtime.lock().store, id);
                cross
                    .get(&item.id)
                    .and_then(|paths| paths.first().cloned())
            });
        if let Some(path) = existing {
            mark_completed(runtime, &mut runtime.lock(), id, &item.id, path)?;
            completed += 1;
            continue;
        }
        if on_disk.get(&item.id).is_some_and(|paths| paths.len() > 1) {
            save_item(runtime, &mut runtime.lock(), id, &item.id, |item| {
                item.state = ItemState::Completed;
                item.file_path = None;
                item.reason = Some(AMBIGUOUS_FILE.into());
            })?;
            continue;
        }

        save_item(runtime, &mut runtime.lock(), id, &item.id, |item| {
            item.target_dir = Some(output.clone());
            item.state = ItemState::Downloading;
            item.reason = None;
        })?;
        let result = tools.download_with_options(
            &video,
            &runtime.cookie_path,
            &output,
            !settings.is_channel(),
            &runtime.cancel,
            |progress| {
                runtime.lock().progress = Some(progress);
            },
        );
        let mut session = runtime.lock();
        session.progress = None;
        session.current_title = None;
        match result {
            Ok(path) => {
                mark_completed(runtime, &mut session, id, &item.id, path)?;
                completed += 1;
            }
            Err(error) => {
                let kind = error.kind;
                let holding = matches!(
                    kind,
                    FailureKind::Auth
                        | FailureKind::Cancelled
                        | FailureKind::RateLimited
                        | FailureKind::MissingTools
                );
                save_item(runtime, &mut session, id, &item.id, |item| {
                    if !holding {
                        item.attempts = item.attempts.saturating_add(1);
                    }
                    item.state = if holding || (kind == FailureKind::Transient && item.attempts < 3)
                    {
                        ItemState::Queued
                    } else {
                        ItemState::Failed
                    };
                    item.reason = (kind != FailureKind::Cancelled).then(|| error.message.clone());
                })?;
                drop(session);
                match kind {
                    FailureKind::Cancelled => return Ok("本轮已暂停，待下载任务已保留。".into()),
                    FailureKind::Auth | FailureKind::RateLimited => {
                        if kind == FailureKind::Auth && !retried_auth {
                            if let Some(Ok(())) = try_edge_cookie_sync(runtime, settings, tools, false) {
                                return download_pending_inner(
                                    runtime,
                                    settings,
                                    tools,
                                    allow_auto,
                                    true,
                                );
                            }
                        }
                        let state = if kind == FailureKind::Auth {
                            CookieState::Expired
                        } else {
                            CookieState::Blocked
                        };
                        mark_cookie(runtime, id, state);
                        let message = cookie_message(state, Some(&error));
                        runtime.notice(id, &message, true);
                        return Ok(message);
                    }
                    FailureKind::MissingTools => return Err(error.message),
                    _ => failed += 1,
                }
            }
        }
    }
    let message = format!("本轮下载结束，已就绪 {completed} 集，本轮未完成 {failed} 集。");
    runtime.lock().activity(id).last_alert = None;
    runtime.notice(id, &message, false);
    Ok(message)
}

#[cfg(test)]
fn run_cycle(runtime: &Runtime, settings: &Settings, check: bool) -> Result<String, String> {
    run_cycle_mode(
        runtime,
        settings,
        if check {
            CycleMode::FullCheck
        } else {
            CycleMode::DownloadOnly
        },
    )
}

fn run_cycle_mode(
    runtime: &Runtime,
    settings: &Settings,
    mode: CycleMode,
) -> Result<String, String> {
    let id = settings.playlist_id();
    let workspace = Path::new(&settings.workspace_dir);
    let _lock = exclusive_workspace_lock(workspace)?;
    let tools = Tools {
        directory: workspace.join("tools"),
    };
    tools.validate().map_err(|error| error.message)?;

    let (mut state, mut probe_error) = if mode.force_edge_sync() {
        match try_edge_cookie_sync(runtime, settings, &tools, true) {
            Some(Ok(())) => (CookieState::Valid, None),
            Some(Err(error)) if error.kind == FailureKind::Cancelled => {
                return Ok("已取消 Edge 同步。".into());
            }
            Some(Err(error)) => (classify_cookie(&error), Some(error)),
            None => {
                return Err("未检测到已连接的 Edge 扩展。请先打开 Edge 并启用扩展。".into());
            }
        }
    } else {
        let probe = runtime
            .cookie_path
            .is_file()
            .then(|| tools.probe(&settings.probe_url, &runtime.cookie_path, &runtime.cancel));
        if runtime.cancel.load(Ordering::Acquire) {
            return Ok("本轮已暂停。".into());
        }
        match probe {
            None => (CookieState::Missing, None),
            Some(Ok(())) => (CookieState::Valid, None),
            Some(Err(error)) => (classify_cookie(&error), Some(error)),
        }
    };

    if !mode.force_edge_sync() && matches!(state, CookieState::Missing | CookieState::Expired) {
        if let Some(sync_result) = try_edge_cookie_sync(runtime, settings, &tools, false) {
            match sync_result {
                Ok(()) => {
                    state = CookieState::Valid;
                    probe_error = None;
                }
                Err(error) if error.kind == FailureKind::Cancelled => {
                    return Ok("本轮已暂停。".into());
                }
                Err(error) => {
                    if error.kind != FailureKind::Transient {
                        state = classify_cookie(&error);
                    }
                    probe_error = Some(error);
                }
            }
        }
    }

    mark_cookie(runtime, id, state);
    let can_download = state == CookieState::Valid;
    let message = cookie_message(state, probe_error.as_ref());
    if !can_download {
        runtime.notice(id, &message, true);
    }
    let check = mode.checks_listing();
    if check && state != CookieState::Blocked {
        match refresh_listing(runtime, settings, &tools, can_download) {
            Ok(Some(added)) if added > 0 => {
                runtime.notice(id, &format!("发现 {added} 个新增视频。"), false)
            }
            Ok(Some(_)) => {}
            Ok(None) => return Ok("本轮已暂停。".into()),
            Err(error) if error.kind == FailureKind::Cancelled => return Ok("本轮已暂停。".into()),
            Err(error) if matches!(error.kind, FailureKind::Auth | FailureKind::RateLimited) => {
                let state = classify_cookie(&error);
                mark_cookie(runtime, id, state);
                let message = cookie_message(state, Some(&error));
                runtime.notice(id, &message, true);
                return Ok(message);
            }
            Err(error) => return Err(error.message),
        }
    }
    if !can_download {
        return Ok(message);
    }
    if !mode.downloads() {
        return Ok(if mode.force_edge_sync() {
            "已从 Edge 同步并通过 YouTube 登录验证。".into()
        } else {
            "YouTube 登录验证通过。".into()
        });
    }
    download_pending(runtime, settings, &tools, check)
}

fn next_job(session: &mut Session) -> Option<(Settings, CycleMode, bool)> {
    if let Some(id) = session.edge_sync_requested.take() {
        if let Ok(list) = find_playlist(&session.store, &id) {
            if !list.archived {
                return Some((list.settings.clone(), CycleMode::ManualEdgeSync, false));
            }
        }
    }
    while let Some(id) = session.requested.pop_front() {
        if let Ok(list) = find_playlist(&session.store, &id) {
            if !list.archived {
                return Some((list.settings.clone(), CycleMode::FullCheck, false));
            }
        }
    }
    if let Some(id) = session.startup_probe.take() {
        if let Ok(list) = find_playlist(&session.store, &id) {
            if !list.archived {
                return Some((list.settings.clone(), CycleMode::ProbeOnly, true));
            }
        }
    }
    let time = now();
    let due = session
        .store
        .playlists
        .iter()
        .filter(|list| list.monitoring && !list.archived)
        .filter_map(|list| {
            let entry = session.activities.get(list.settings.playlist_id())?;
            let scheduled = entry.next_check?.max(entry.retry_at);
            (scheduled <= time).then_some((scheduled, list))
        })
        .min_by_key(|(scheduled, _)| *scheduled);
    if let Some((_, list)) = due {
        return Some((list.settings.clone(), CycleMode::FullCheck, true));
    }

    let manual = session
        .store
        .playlists
        .iter()
        .filter(|list| !list.archived)
        .filter_map(|list| {
            let entry = session.activities.get(list.settings.playlist_id())?;
            (!entry.download_blocked
                && entry.retry_at <= time
                && list
                    .items
                    .iter()
                    .any(|item| item.manual && item.state == ItemState::Queued))
            .then_some((entry.retry_at, list))
        })
        .min_by_key(|(retry_at, _)| *retry_at);
    manual.map(|(_, list)| (list.settings.clone(), CycleMode::DownloadOnly, false))
}

fn consume_pushed_cookies(runtime: &Runtime) {
    let Some(push) = edge_bridge::take_pushed_cookies(&runtime.bridge_dir) else {
        return;
    };
    let records = bridge_cookies_to_records(push.cookies);
    let mut session = runtime.lock();
    if session.active.is_some() {
        return;
    }
    let target = session
        .focused
        .as_deref()
        .and_then(|id| find_playlist(&session.store, id).ok())
        .filter(|list| !list.archived)
        .or_else(|| session.store.playlists.iter().find(|list| !list.archived))
        .map(|list| list.settings.playlist_id().to_owned());
    match import_cookie_records(&records, &runtime.cookie_path) {
        Ok(_) => {
            session.edge_sync_cooldown_until = 0;
            session.latest_notice = None;
            for entry in session.activities.values_mut() {
                entry.cookie = CookieState::Unchecked;
                entry.last_alert = None;
                entry.download_blocked = false;
                entry.retry_at = 0;
                entry.status = "已收到 Edge 推送的 Cookies，等待验证。".into();
                if entry.next_check.is_some() {
                    entry.next_check = Some(now());
                }
            }
            if let Some(id) = target.as_deref() {
                session.startup_probe = Some(id.to_owned());
            }
            drop(session);
            if let Some(id) = target.as_deref() {
                runtime.notice(id, "已收到 Edge 扩展推送的 YouTube Cookies，正在验证。", false);
            }
        }
        Err(error) => {
            drop(session);
            if let Some(id) = target.as_deref() {
                runtime.notice(id, &error, true);
            }
        }
    }
}

fn worker(app: AppHandle) {
    let runtime = app.state::<Runtime>();
    loop {
        consume_pushed_cookies(&runtime);
        let job = {
            let mut session = runtime.lock();
            if session.exiting && session.active.is_none() {
                drop(session);
                app.exit(0);
                return;
            }
            let job = if session.active.is_none() && !session.exiting {
                next_job(&mut session)
            } else {
                None
            };
            if let Some((settings, mode, automatic)) = &job {
                let id = settings.playlist_id();
                runtime.cancel.store(false, Ordering::Release);
                session.active = Some(Active {
                    id: id.to_owned(),
                    operation: Operation::Checking,
                    automatic: *automatic,
                });
                let entry = session.activity(id);
                entry.status = match mode {
                    CycleMode::FullCheck => "正在验证登录并检查播放列表…",
                    CycleMode::DownloadOnly => "正在验证登录，准备下载所选视频…",
                    CycleMode::ProbeOnly => "正在检查 YouTube 登录状态…",
                    CycleMode::ManualEdgeSync => "正在从 Edge 同步 YouTube Cookies…",
                }
                .into();
                if mode.checks_listing() {
                    entry.next_check = None;
                }
            }
            job
        };
        if let Some((settings, mode, _)) = job {
            let id = settings.playlist_id();
            let check = mode.checks_listing();
            let result = run_cycle_mode(&runtime, &settings, mode);
            let mut session = runtime.lock();
            session.active = None;
            session.progress = None;
            session.current_title = None;
            let monitor = find_playlist(&session.store, id)
                .is_ok_and(|list| list.monitoring && !list.archived);
            let entry = session.activity(id);
            if check && monitor {
                entry
                    .next_check
                    .get_or_insert(now() + settings.interval_minutes * 60);
            }
            let issue = result.as_ref().err().cloned();
            entry.status = result.unwrap_or_else(|message| message);
            // Prevent network or disk failures from retrying on every worker wakeup.
            if issue.is_some() || (mode == CycleMode::DownloadOnly && entry.cookie == CookieState::Valid) {
                entry.retry_at = entry.retry_at.max(now() + 15);
            }
            if issue.is_some() {
                if let Ok(list) = find_playlist_mut(&mut session.store, id) {
                    for item in &mut list.items {
                        if item.state == ItemState::Downloading {
                            item.state = ItemState::Queued;
                        }
                    }
                }
            }
            drop(session);
            if let Some(message) = issue {
                runtime.notice(id, &message, true);
            }
        }
        std::thread::sleep(Duration::from_millis(350));
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MoveEntry {
    video_id: String,
    title: String,
    source: Option<PathBuf>,
    destination: Option<PathBuf>,
    bytes: Option<u64>,
    message: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MovePreview {
    count: usize,
    bytes: u64,
    required_bytes: u64,
    available_bytes: Option<u64>,
    entries: Vec<MoveEntry>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MoveResult {
    video_id: String,
    title: String,
    status: &'static str,
    message: String,
}

fn selected_media(store: &Store, id: &str, ids: &[String]) -> Result<Vec<QueueItem>, String> {
    let list = find_playlist(store, id)?;
    let selected: HashSet<_> = ids.iter().collect();
    if selected.is_empty() {
        return Err("请先选择已下载的视频。".into());
    }
    let items: Vec<_> = list
        .items
        .iter()
        .filter(|item| selected.contains(&item.id))
        .cloned()
        .collect();
    if items.len() != selected.len() {
        return Err("部分视频已不在当前列表，请重新选择。".into());
    }
    Ok(items)
}

fn completed_path(item: &QueueItem) -> Result<&Path, String> {
    if item.state != ItemState::Completed {
        return Err("视频尚未下载完成。".into());
    }
    if item.file_status() != FileStatus::Available {
        return Err("未找到可用成品，请先重新关联文件。".into());
    }
    item.file_path
        .as_deref()
        .ok_or_else(|| "未找到成品路径。".into())
}

#[tauri::command]
fn reveal_file(
    runtime: State<'_, Runtime>,
    playlist_id: String,
    video_id: String,
) -> Result<(), String> {
    let item = selected_media(&runtime.lock().store, &playlist_id, &[video_id])?.remove(0);
    crate::media_files::reveal_file(completed_path(&item)?)
}

#[tauri::command]
fn relink_file(
    runtime: State<'_, Runtime>,
    playlist_id: String,
    video_id: String,
    path: String,
    confirm_unmarked: bool,
) -> Result<Snapshot, String> {
    let path = PathBuf::from(path);
    if !path.is_absolute()
        || !path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("mkv"))
        || !fs::metadata(&path).is_ok_and(|file| file.is_file() && file.len() > 0)
    {
        return Err("请选择一个可访问的非空 MKV 成品。".into());
    }
    let resolved = path
        .canonicalize()
        .map_err(|error| format!("无法读取所选文件。{error}"))?;
    match video_file_id(&resolved) {
        Some(id) if id != video_id => return Err("所选文件的视频 ID 与该集不符。".into()),
        None if !confirm_unmarked => return Err("文件名缺少视频 ID，请确认它是该集的成品。".into()),
        _ => {}
    }
    let mut session = runtime.lock();
    if session.active.is_some() || session.store.pending_move.is_some() {
        return Err("请等当前任务结束后再重新关联文件。".into());
    }
    let item = selected_media(&session.store, &playlist_id, &[video_id])?.remove(0);
    if item.state != ItemState::Completed {
        return Err("视频尚未下载完成。".into());
    }
    mark_completed(&runtime, &mut session, &playlist_id, &item.id, path)?;
    session.cache.remove(&(playlist_id.clone(), item.id));
    session.activity(&playlist_id).status = "已更新成品所在位置。".into();
    Ok(runtime.snapshot(&mut session, Some(&playlist_id)))
}

fn path_key(path: &Path) -> PathBuf {
    path.canonicalize()
        .or_else(|_| {
            let parent = path.parent().ok_or(std::io::ErrorKind::NotFound)?;
            let name = path.file_name().ok_or(std::io::ErrorKind::NotFound)?;
            parent.canonicalize().map(|dir| dir.join(name))
        })
        .unwrap_or_else(|_| path.to_path_buf())
}

fn display_path(path: &Path) -> PathBuf {
    let rendered = path.to_string_lossy();
    if let Some(path) = rendered.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{path}"));
    }
    rendered
        .strip_prefix(r"\\?\")
        .map(PathBuf::from)
        .unwrap_or_else(|| path.to_path_buf())
}

fn update_moved_paths(store: &mut Store, journal: &MoveJournal) {
    let target = display_path(&journal.destination);
    for item in store.playlists.iter_mut().flat_map(|list| &mut list.items) {
        if item
            .file_path
            .as_ref()
            .is_some_and(|path| journal.references.contains(path))
        {
            item.file_path = Some(target.clone());
        }
    }
}

fn build_move_plan(
    items: Vec<QueueItem>,
    folder: &Path,
) -> Vec<(QueueItem, Result<MoveJournal, String>)> {
    let mut destinations = HashSet::new();
    items
        .into_iter()
        .map(|item| {
            let plan = completed_path(&item)
                .and_then(|source| prepare_move(source, folder))
                .and_then(|journal| {
                    let key = journal.destination.to_string_lossy().to_lowercase();
                    if !destinations.insert(key) {
                        return Err("这批文件中存在相同目标文件名，已跳过重复项。".into());
                    }
                    Ok(journal)
                });
            (item, plan)
        })
        .collect()
}

#[tauri::command]
fn preview_move(
    runtime: State<'_, Runtime>,
    playlist_id: String,
    video_ids: Vec<String>,
    destination: String,
) -> Result<MovePreview, String> {
    let items = selected_media(&runtime.lock().store, &playlist_id, &video_ids)?;
    let folder = Path::new(&destination);
    if !folder.is_absolute() || !folder.is_dir() {
        return Err("请选择一个已存在的目标文件夹。".into());
    }
    let mut preview = MovePreview {
        count: 0,
        bytes: 0,
        required_bytes: 0,
        available_bytes: available_space(folder).ok(),
        entries: Vec::new(),
    };
    for (item, result) in build_move_plan(items, folder) {
        let mut entry = MoveEntry {
            video_id: item.id,
            title: item.title,
            source: item.file_path,
            destination: None,
            bytes: None,
            message: None,
        };
        match result {
            Ok(journal) => {
                preview.count += 1;
                preview.bytes = preview.bytes.saturating_add(journal.length);
                if !journal.same_volume {
                    preview.required_bytes = preview.required_bytes.saturating_add(journal.length);
                }
                entry.destination = Some(display_path(&journal.destination));
                entry.bytes = Some(journal.length);
            }
            Err(message) => entry.message = Some(message),
        }
        preview.entries.push(entry);
    }
    Ok(preview)
}

fn move_one(
    runtime: &Runtime,
    playlist_id: &str,
    title: &str,
    mut journal: MoveJournal,
) -> Result<String, String> {
    {
        let mut session = runtime.lock();
        let source = path_key(&journal.source);
        journal.references = session
            .store
            .playlists
            .iter()
            .flat_map(|list| &list.items)
            .filter_map(|item| item.file_path.as_ref())
            .filter(|path| path_key(path) == source)
            .cloned()
            .collect();
        runtime.update_store(&mut session, |store| {
            store.pending_move = Some(journal.clone());
            Ok(())
        })?;
        session.current_title = Some(title.to_owned());
        session.progress = None;
        session.activity(playlist_id).status = "正在移动视频文件…".into();
    }
    let result = publish_move(&journal, |bytes| {
        runtime.lock().progress = Some(Progress {
            percent: Some((bytes as f64 / journal.length as f64 * 100.0).min(100.0)),
            detail: "正在复制或核对文件".into(),
        });
    });
    journal.destination_identity = match result {
        Ok(identity) => Some(identity),
        Err(message) => {
            if journal.source.is_file() && !journal.destination.exists() {
                runtime.update_store(&mut runtime.lock(), |store| {
                    store.pending_move = None;
                    Ok(())
                })?;
            }
            return Err(message);
        }
    };
    journal.published = true;
    {
        let mut session = runtime.lock();
        runtime.update_store(&mut session, |store| {
            update_moved_paths(store, &journal);
            // Keep the journal durable through any cross-volume source cleanup.
            store.pending_move = (!journal.same_volume).then(|| journal.clone());
            Ok(())
        })?;
        session.cache.clear();
    }

    if journal.same_volume {
        return Ok("已移动。".into());
    }
    let cleanup = crate::media_files::remove_copied_source(&journal);
    runtime.update_store(&mut runtime.lock(), |store| {
        store.pending_move = None;
        Ok(())
    })?;
    Ok(match cleanup {
        Ok(()) => "已移动。".into(),
        Err(error) => format!("已保存到新位置，原位置可能仍有副本。{error}"),
    })
}

fn move_selected(
    runtime: &Runtime,
    playlist_id: &str,
    ids: &[String],
    folder: &Path,
) -> Result<Vec<MoveResult>, String> {
    if !folder.is_absolute() || !folder.is_dir() {
        return Err("请选择一个已存在的目标文件夹。".into());
    }
    let (items, _workspace_lock) = {
        let mut session = runtime.lock();
        if session.active.is_some() || session.exiting {
            return Err("请等当前任务结束后再移动文件。".into());
        }
        if session.store.pending_move.is_some() {
            return Err("上一次移动尚未核对，请重新打开应用后再试。".into());
        }
        let lock = exclusive_workspace_lock(Path::new(&session.store.workspace_dir))?;
        let items = selected_media(&session.store, playlist_id, ids)?;
        runtime.cancel.store(false, Ordering::Release);
        session.active = Some(Active {
            id: playlist_id.into(),
            operation: Operation::Moving,
            automatic: false,
        });
        (items, lock)
    };

    let run = || -> Result<Vec<MoveResult>, String> {
        let plans = build_move_plan(items, folder);
        let required = plans
            .iter()
            .filter_map(|(_, plan)| plan.as_ref().ok())
            .filter(|journal| !journal.same_volume)
            .fold(0u64, |sum, journal| sum.saturating_add(journal.length));
        if required > 0 && required > available_space(folder)? {
            return Err("目标磁盘空间不足，请减少选中的视频或更换目录。".into());
        }
        let mut results = Vec::with_capacity(plans.len());
        let mut interrupted = false;
        for (item, plan) in plans {
            let (status, message) = if interrupted || runtime.cancel.load(Ordering::Acquire) {
                ("skipped", "移动已停止，可重新选择此文件。".into())
            } else {
                match plan {
                    Ok(journal) => match move_one(runtime, playlist_id, &item.title, journal) {
                        Ok(message) => ("moved", message),
                        Err(message) => {
                            interrupted = runtime.lock().store.pending_move.is_some();
                            ("failed", message)
                        }
                    },
                    Err(message) => ("skipped", message),
                }
            };
            results.push(MoveResult {
                video_id: item.id,
                title: item.title,
                status,
                message,
            });
        }
        Ok(results)
    };

    let result = run();
    let mut session = runtime.lock();
    session.active = None;
    session.current_title = None;
    session.progress = None;
    session.activity(playlist_id).status = match &result {
        Ok(items) => format!(
            "文件移动结束，已移动 {} 集。",
            items.iter().filter(|item| item.status == "moved").count()
        ),
        Err(message) => message.clone(),
    };
    result
}

#[tauri::command]
async fn move_files(
    app: AppHandle,
    playlist_id: String,
    video_ids: Vec<String>,
    destination: String,
) -> Result<Vec<MoveResult>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        move_selected(
            &app.state::<Runtime>(),
            &playlist_id,
            &video_ids,
            Path::new(&destination),
        )
    })
    .await
    .map_err(|error| format!("移动任务已中断。{error}"))?
}

fn recover_move(store: &mut Store, path: &Path) -> Result<Option<String>, String> {
    let Some(journal) = store.pending_move.clone() else {
        return Ok(None);
    };
    let _workspace_lock = exclusive_workspace_lock(Path::new(&store.workspace_dir))?;
    let mut next = store.clone();
    let destination_exists = fs::metadata(&journal.destination)
        .is_ok_and(|entry| entry.is_file() && entry.len() == journal.length);
    let source_exists = journal.source.is_file();
    let matches_move = if !destination_exists {
        false
    } else if journal.same_volume {
        journal.identity.as_ref().is_some_and(|identity| {
            file_identity(&journal.destination).is_ok_and(|actual| &actual == identity)
        })
    } else if journal.published {
        journal
            .destination_identity
            .as_ref()
            .is_some_and(|identity| {
                file_identity(&journal.destination).is_ok_and(|actual| &actual == identity)
            })
    } else {
        source_exists
            && journal.identity.as_ref().is_some_and(|identity| {
                file_identity(&journal.source).is_ok_and(|actual| &actual == identity)
            })
            && crate::media_files::files_match(&journal.source, &journal.destination)
                .unwrap_or(false)
    };
    let message = if matches_move {
        update_moved_paths(&mut next, &journal);
        if source_exists {
            "上次移动的成品已登记到新位置，原位置的文件仍保留。"
        } else {
            "已找回上次移动的成品并更新所在位置。"
        }
    } else {
        "上次移动中断。现有文件已保留，请核对路径或重新关联。"
    };
    next.pending_move = None;
    next.save(path)?;
    *store = next;
    Ok(Some(message.into()))
}

fn show_main(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        if window.is_minimized().unwrap_or(false) {
            let _ = window.unminimize();
        }
        let _ = window.set_focus();
    }
}

pub fn run() {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            show_main(app)
        }))
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let folder = app.path().app_local_data_dir()?;
            fs::create_dir_all(&folder)?;
            let _ = edge_bridge::install_bridge(&folder, None);
            let bridge_dir = edge_bridge::bridge_dir(&folder);
            fs::create_dir_all(&bridge_dir)?;
            let workspace = app.path().desktop_dir()?.join("PlaylistMonitor");
            let store_path = folder.join("monitor.json");
            let cookie_path = folder.join("youtube.cookies.txt");
            let mut store = Store::load(&store_path, Settings::new(&workspace))
                .map_err(std::io::Error::other)?;
            let recovery = recover_move(&mut store, &store_path)
                .unwrap_or_else(|error| Some(format!("上次移动尚未核对。{error}")));
            let cookie = if cookie_path.is_file() {
                CookieState::Unchecked
            } else {
                CookieState::Missing
            };
            let mut session = Session::new(store, cookie);
            if let Some(message) = recovery {
                for entry in session.activities.values_mut() {
                    entry.status.clone_from(&message);
                }
            }
            #[cfg(windows)]
            let desktop_notices = app
                .get_webview_window("main")
                .and_then(|window| window.hwnd().ok())
                .and_then(|window| crate::notifications::start(window.0 as isize).ok());
            #[cfg(not(windows))]
            let desktop_notices = None;
            app.manage(Runtime {
                cancel: AtomicBool::new(false),
                session: Mutex::new(session),
                app_data_dir: folder.clone(),
                bridge_dir,
                store_path,
                cookie_path,
                events_path: folder.join("events.log"),
                desktop_notices,
            });

            let open = MenuItem::with_id(app, "open", "打开播放列表监控", true, None::<&str>)?;
            let check = MenuItem::with_id(app, "scan", "立即检查", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "退出监控程序", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &check, &quit])?;
            let mut tray = TrayIconBuilder::new()
                .tooltip("播放列表监控")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => show_main(app),
                    "scan" => {
                        let runtime = app.state::<Runtime>();
                        let mut session = runtime.lock();
                        let id = session
                            .focused
                            .as_deref()
                            .and_then(|id| find_playlist(&session.store, id).ok())
                            .filter(|list| !list.archived)
                            .or_else(|| session.store.playlists.iter().find(|list| !list.archived))
                            .map(|list| list.settings.playlist_id().to_owned());
                        if let Some(id) = id {
                            session.request_check(&id);
                        }
                    }
                    "quit" => {
                        let runtime = app.state::<Runtime>();
                        runtime.lock().exiting = true;
                        runtime.cancel.store(true, Ordering::Release);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;

            let handle = app.handle().clone();
            std::thread::Builder::new()
                .name("playlist-monitor".into())
                .spawn(move || worker(handle))?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_snapshot,
            save_settings,
            import_cookies,
            sync_cookies_from_edge,
            setup_edge_bridge,
            open_edge_extension_dir,
            set_monitoring,
            check_now,
            enqueue_existing,
            retry_failed,
            open_output,
            set_archived,
            enqueue_selected,
            reveal_file,
            relink_file,
            preview_move,
            move_files,
        ])
        .run(tauri::generate_context!())
        .expect("播放列表监控无法启动");
}

#[cfg(test)]
#[path = "app_tests.rs"]
mod tests;
