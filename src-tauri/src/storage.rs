use crate::downloader::Video;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use url::Url;

pub const DEFAULT_PLAYLIST_ID: &str = "PLexamplePlaylistId0000000000000000";
const PLAYLIST_PREFIX: &str = "https://www.youtube.com/playlist?list=";
const CHANNEL_HANDLE_PREFIX: &str = "https://www.youtube.com/@";
const CHANNEL_ID_PREFIX: &str = "https://www.youtube.com/channel/";
const WATCH_PREFIX: &str = "https://www.youtube.com/watch?v=";
const COOKIE_HEADER: &str = "# Netscape HTTP Cookie File";
const MAX_IMPORT_BYTES: usize = 8 * 1024 * 1024;
const MAX_FILTER_KEYWORDS: usize = 32;
const MAX_FILTER_CHARS: usize = 64;
pub const AMBIGUOUS_FILE: &str = "发现多个候选成品，请重新关联。";

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum ChannelTab {
    Videos,
    Streams,
    Membership,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    #[serde(default = "default_playlist_name")]
    pub name: String,
    pub playlist_url: String,
    pub probe_url: String,
    pub workspace_dir: String,
    pub interval_minutes: u64,
    #[serde(default)]
    pub download_dir: Option<String>,
    #[serde(default)]
    pub auto_download: bool,
    #[serde(default)]
    pub channel_tabs: Vec<ChannelTab>,
    #[serde(default)]
    pub title_include: Vec<String>,
    #[serde(default)]
    pub title_exclude: Vec<String>,
    #[serde(default)]
    pub fetch_limit: Option<u32>,
}

fn default_playlist_name() -> String {
    "播放列表".into()
}

impl Settings {
    pub fn new(workspace: &Path) -> Self {
        Self {
            name: default_playlist_name(),
            playlist_url: format!("{PLAYLIST_PREFIX}{DEFAULT_PLAYLIST_ID}"),
            probe_url: format!("{WATCH_PREFIX}TESTVIDEO01"),
            workspace_dir: workspace.to_string_lossy().into_owned(),
            interval_minutes: 30,
            download_dir: None,
            auto_download: false,
            channel_tabs: Vec::new(),
            title_include: Vec::new(),
            title_exclude: Vec::new(),
            fetch_limit: None,
        }
    }

    pub fn normalize(mut self) -> Result<Self, String> {
        self.normalize_saved()?;
        if !Path::new(&self.workspace_dir).is_dir() {
            return Err("请选择一个已存在的工作目录。".into());
        }
        if let Some(path) = &self.download_dir {
            validate_destination(Path::new(path))?;
        }
        Ok(self)
    }

    pub fn playlist_id(&self) -> &str {
        if let Some(id) = self
            .playlist_url
            .strip_prefix(PLAYLIST_PREFIX)
            .filter(|id| valid_playlist_id(id))
        {
            return id;
        }
        if self.playlist_url.starts_with(CHANNEL_HANDLE_PREFIX) {
            let handle = &self.playlist_url["https://www.youtube.com/".len()..];
            if handle.starts_with('@') && valid_channel_handle(&handle[1..]) {
                return handle;
            }
        }
        if let Some(id) = self
            .playlist_url
            .strip_prefix(CHANNEL_ID_PREFIX)
            .filter(|id| valid_channel_id(id))
        {
            return id;
        }
        ""
    }

    pub fn is_channel(&self) -> bool {
        self.playlist_url.starts_with(CHANNEL_HANDLE_PREFIX)
            || self.playlist_url.starts_with(CHANNEL_ID_PREFIX)
    }

    pub fn channel_id_suffix(&self) -> Option<&str> {
        self.playlist_url
            .strip_prefix(CHANNEL_ID_PREFIX)
            .filter(|id| valid_channel_id(id))
            .and_then(|id| id.strip_prefix("UC"))
    }

    pub fn matches_title(&self, title: &str) -> bool {
        let lower = title.to_lowercase();
        if self
            .title_exclude
            .iter()
            .any(|term| lower.contains(&term.to_lowercase()))
        {
            return false;
        }
        if !self.title_include.is_empty()
            && !self
                .title_include
                .iter()
                .any(|term| lower.contains(&term.to_lowercase()))
        {
            return false;
        }
        true
    }

    pub fn output_dir(&self) -> PathBuf {
        self.download_dir
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.legacy_output_dir())
    }

    pub fn legacy_output_dir(&self) -> PathBuf {
        Path::new(&self.workspace_dir)
            .join("videos")
            .join(self.playlist_id())
    }

    fn normalize_saved(&mut self) -> Result<(), String> {
        self.normalize_urls()?;
        self.validate_interval()?;
        self.validate_fetch_limit()?;
        self.title_include = normalize_keywords(&self.title_include, "包含")?;
        self.title_exclude = normalize_keywords(&self.title_exclude, "排除")?;
        self.name = self.name.trim().to_owned();
        if self.name.is_empty()
            || self.name.chars().count() > 100
            || self.name.chars().any(char::is_control)
        {
            return Err("请输入不超过 100 个字符的监控列表名称。".into());
        }
        if !Path::new(&self.workspace_dir).is_absolute() {
            return Err("工作目录必须是绝对路径。".into());
        }
        self.download_dir = self.download_dir.take().and_then(|path| {
            let path = path.trim();
            (!path.is_empty()).then(|| path.to_owned())
        });
        if self
            .download_dir
            .as_deref()
            .is_some_and(|path| !Path::new(path).is_absolute())
        {
            return Err("默认下载目录必须是绝对路径。".into());
        }
        Ok(())
    }

    fn validate_interval(&self) -> Result<(), String> {
        if (5..=1440).contains(&self.interval_minutes) {
            Ok(())
        } else {
            Err("检查间隔须在 5 到 1440 分钟之间。".into())
        }
    }

    fn validate_fetch_limit(&self) -> Result<(), String> {
        if self
            .fetch_limit
            .is_some_and(|limit| !(10..=5000).contains(&limit))
        {
            Err("抓取上限须在 10 到 5000 之间，或留空表示全部。".into())
        } else {
            Ok(())
        }
    }

    fn normalize_urls(&mut self) -> Result<(), String> {
        let source = parse_youtube_url(&self.playlist_url)
            .filter(is_youtube_host)
            .ok_or("请输入有效的 YouTube 播放列表或频道链接。")?;
        let probe = parse_youtube_url(&self.probe_url)
            .and_then(|url| {
                if url.host_str() == Some("youtu.be") {
                    Some(url.path().trim_matches('/').to_owned())
                } else if is_youtube_host(&url) && url.path() == "/watch" {
                    query_value(&url, "v")
                } else {
                    None
                }
            })
            .filter(|id| valid_video_id(id))
            .ok_or("请输入有效的 YouTube 登录验证视频链接。")?;

        if matches!(source.path(), "/playlist" | "/watch") {
            let playlist = query_value(&source, "list")
                .filter(|id| valid_playlist_id(id))
                .ok_or("请输入有效的 YouTube 播放列表或频道链接。")?;
            self.playlist_url = format!("{PLAYLIST_PREFIX}{playlist}");
            self.channel_tabs.clear();
        } else {
            let segments: Vec<&str> = source
                .path()
                .split('/')
                .filter(|part| !part.is_empty())
                .collect();
            let (base_url, suffix) = match segments.as_slice() {
                [handle] if handle.starts_with('@') && valid_channel_handle(&handle[1..]) => {
                    (format!("{CHANNEL_HANDLE_PREFIX}{}", handle[1..].to_ascii_lowercase()), None)
                }
                [handle, tab]
                    if handle.starts_with('@')
                        && valid_channel_handle(&handle[1..])
                        && valid_channel_suffix(tab) =>
                {
                    (
                        format!("{CHANNEL_HANDLE_PREFIX}{}", handle[1..].to_ascii_lowercase()),
                        Some(*tab),
                    )
                }
                ["channel", id] if valid_channel_id(id) => {
                    (format!("{CHANNEL_ID_PREFIX}{id}"), None)
                }
                ["channel", id, tab] if valid_channel_id(id) && valid_channel_suffix(tab) => {
                    (format!("{CHANNEL_ID_PREFIX}{id}"), Some(*tab))
                }
                _ => return Err("请输入有效的 YouTube 播放列表或频道链接。".into()),
            };
            self.playlist_url = base_url;
            if self.channel_tabs.is_empty() {
                self.channel_tabs = match suffix.map(str::to_ascii_lowercase).as_deref() {
                    Some("videos") => vec![ChannelTab::Videos],
                    Some("streams" | "live") => vec![ChannelTab::Streams],
                    Some("membership") => vec![ChannelTab::Membership],
                    _ => vec![ChannelTab::Videos, ChannelTab::Streams],
                };
            } else {
                self.channel_tabs = normalize_channel_tabs(&self.channel_tabs);
            }
        }
        self.probe_url = format!("{WATCH_PREFIX}{probe}");
        Ok(())
    }
}

fn valid_channel_suffix(suffix: &str) -> bool {
    matches!(
        suffix.to_ascii_lowercase().as_str(),
        "featured" | "videos" | "streams" | "live" | "shorts" | "membership"
    )
}

fn valid_channel_handle(handle: &str) -> bool {
    (2..=64).contains(&handle.len())
        && !handle.starts_with('.')
        && !handle.ends_with('.')
        && handle
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

fn valid_channel_id(id: &str) -> bool {
    id.starts_with("UC") && (12..=64).contains(&id.len()) && valid_id_chars(id)
}

fn normalize_channel_tabs(tabs: &[ChannelTab]) -> Vec<ChannelTab> {
    let mut out = Vec::new();
    for canonical in [
        ChannelTab::Videos,
        ChannelTab::Streams,
        ChannelTab::Membership,
    ] {
        if tabs.contains(&canonical) {
            out.push(canonical);
        }
    }
    out
}

fn normalize_keywords(raw: &[String], label: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().count() > MAX_FILTER_CHARS || trimmed.chars().any(char::is_control) {
            return Err(format!(
                "标题{label}关键词不能超过 {MAX_FILTER_CHARS} 个字符或包含控制字符。"
            ));
        }
        if seen.insert(trimmed.to_lowercase()) {
            out.push(trimmed.to_owned());
        }
        if out.len() > MAX_FILTER_KEYWORDS {
            return Err(format!(
                "标题{label}关键词最多支持 {MAX_FILTER_KEYWORDS} 个。"
            ));
        }
    }
    Ok(out)
}

fn parse_youtube_url(value: &str) -> Option<Url> {
    let url = Url::parse(value.trim()).ok()?;
    (url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none())
    .then_some(url)
}

fn is_youtube_host(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com")
    )
}

fn query_value(url: &Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
}

fn valid_playlist_id(id: &str) -> bool {
    (2..=128).contains(&id.len()) && valid_id_chars(id)
}

fn valid_video_id(id: &str) -> bool {
    id.len() == 11 && valid_id_chars(id)
}

fn valid_id_chars(id: &str) -> bool {
    id.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ItemState {
    Known,
    Queued,
    Downloading,
    Completed,
    Failed,
    Removed,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct QueueItem {
    pub id: String,
    pub title: String,
    pub index: u32,
    pub state: ItemState,
    pub reason: Option<String>,
    #[serde(default)]
    pub attempts: u8,
    #[serde(default)]
    pub file_path: Option<PathBuf>,
    #[serde(default)]
    pub target_dir: Option<PathBuf>,
    #[serde(default)]
    pub manual: bool,
    #[serde(default)]
    pub members_only: bool,
}

impl QueueItem {
    pub fn video(&self) -> Video {
        Video {
            id: self.id.clone(),
            title: self.title.clone(),
            index: self.index,
            members_only: self.members_only,
        }
    }

    fn reset(&mut self, state: ItemState) {
        self.state = state;
        self.reason = None;
        self.attempts = 0;
    }

    pub fn file_status(&self) -> FileStatus {
        if self.state != ItemState::Completed {
            return FileStatus::Unknown;
        }
        if let Some(path) = &self.file_path {
            return match fs::metadata(path) {
                Ok(metadata) if metadata.is_file() && metadata.len() != 0 => FileStatus::Available,
                Ok(_) => FileStatus::Missing,
                Err(error) if error.kind() == io::ErrorKind::NotFound && volume_available(path) => {
                    FileStatus::Missing
                }
                Err(_) => FileStatus::Offline,
            };
        }
        if self.reason.as_deref() == Some(AMBIGUOUS_FILE) {
            FileStatus::Unknown
        } else if self
            .target_dir
            .as_deref()
            .is_some_and(|path| !volume_available(path))
        {
            FileStatus::Offline
        } else {
            FileStatus::Missing
        }
    }

    fn adopt_existing(&mut self, existing: &ExistingFiles) {
        // A registered path is durable even if the file is moved or the disk goes offline.
        if self.state == ItemState::Completed && self.file_path.is_some() {
            return;
        }
        let Some(candidates) = existing.get(&self.id) else {
            return;
        };
        let Some(first) = candidates.first() else {
            return;
        };
        self.reset(ItemState::Completed);
        self.manual = false;
        if candidates.iter().all(|path| path == first) {
            self.file_path = Some(first.clone());
        } else {
            self.file_path = None;
            self.reason = Some(AMBIGUOUS_FILE.into());
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FileStatus {
    Available,
    Missing,
    Offline,
    Unknown,
}

fn volume_available(path: &Path) -> bool {
    path.is_absolute() && path.ancestors().last().is_some_and(Path::is_dir)
}

fn validate_destination(path: &Path) -> Result<(), String> {
    if !path.is_absolute() || !path.is_dir() {
        return Err("请选择一个已存在的下载目录。".into());
    }
    Ok(())
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileIdentity {
    pub volume: u64,
    pub file: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct MoveJournal {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub staging: Option<PathBuf>,
    pub same_volume: bool,
    pub published: bool,
    pub length: u64,
    #[serde(default)]
    pub identity: Option<FileIdentity>,
    #[serde(default)]
    pub destination_identity: Option<FileIdentity>,
    #[serde(default)]
    pub references: Vec<PathBuf>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Playlist {
    pub settings: Settings,
    pub monitoring: bool,
    pub initialized: bool,
    pub items: Vec<QueueItem>,
    #[serde(default)]
    pub last_check_at: Option<u64>,
    #[serde(default)]
    pub archived: bool,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Store {
    pub workspace_dir: String,
    pub playlists: Vec<Playlist>,
    #[serde(default)]
    pub pending_move: Option<MoveJournal>,
}

#[derive(Deserialize)]
struct LegacyStore {
    settings: Settings,
    monitoring: bool,
    initialized: bool,
    items: Vec<QueueItem>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SavedStore {
    Current(Store),
    Legacy(LegacyStore),
}

impl Store {
    pub fn load(path: &Path, defaults: Settings) -> Result<Self, String> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    workspace_dir: defaults.workspace_dir.clone(),
                    playlists: vec![Playlist::new(defaults)],
                    pending_move: None,
                });
            }
            Err(error) => return Err(format!("无法读取监控状态。{error}")),
        };
        let stored = serde_json::from_slice(&bytes)
            .map_err(|error| format!("监控状态文件格式无效。{error}"))?;
        let mut store = match stored {
            SavedStore::Current(store) => store,
            SavedStore::Legacy(mut legacy) => {
                legacy.settings.normalize_saved()?;
                let mut store = Self::from_legacy(legacy);
                store.recover()?;
                backup_legacy(path, &bytes)
                    .map_err(|error| format!("无法备份旧版监控状态。{error}"))?;
                store.save(path)?;
                return Ok(store);
            }
        };
        store.recover()?;
        Ok(store)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|error| format!("无法生成监控状态。{error}"))?;
        replace_file(path, &bytes).map_err(|error| format!("无法保存监控状态。{error}"))
    }

    fn from_legacy(mut legacy: LegacyStore) -> Self {
        legacy.settings.auto_download = true;
        let old_output = legacy.settings.legacy_output_dir();
        // An offline drive must not prevent migration. A later scan can recover the paths.
        let existing = scan_existing(&old_output).unwrap_or_default();
        for item in &mut legacy.items {
            if matches!(
                item.state,
                ItemState::Queued
                    | ItemState::Downloading
                    | ItemState::Failed
                    | ItemState::Completed
            ) {
                item.target_dir.get_or_insert_with(|| old_output.clone());
            }
            if item.state == ItemState::Completed {
                item.adopt_existing(&existing);
            }
        }
        Self {
            workspace_dir: legacy.settings.workspace_dir.clone(),
            playlists: vec![Playlist {
                settings: legacy.settings,
                monitoring: legacy.monitoring,
                initialized: legacy.initialized,
                items: legacy.items,
                last_check_at: None,
                archived: false,
            }],
            pending_move: None,
        }
    }

    fn recover(&mut self) -> Result<(), String> {
        if !Path::new(&self.workspace_dir).is_absolute() {
            return Err("工作目录必须是绝对路径。".into());
        }
        let mut playlist_ids = HashSet::new();
        for playlist in &mut self.playlists {
            // Keep the saved workspace visible if a removable drive is offline.
            playlist
                .settings
                .workspace_dir
                .clone_from(&self.workspace_dir);
            playlist.settings.normalize_saved()?;
            if !playlist_ids.insert(playlist.settings.playlist_id().to_owned()) {
                return Err("监控状态文件包含重复的播放列表编号。".into());
            }
            if playlist.archived {
                playlist.monitoring = false;
            }
            let mut video_ids = HashSet::new();
            let output = playlist.settings.output_dir();
            for item in &mut playlist.items {
                if !valid_video_id(&item.id) || !video_ids.insert(&item.id) {
                    return Err("监控状态文件包含无效或重复的视频编号。".into());
                }
                if item
                    .file_path
                    .iter()
                    .chain(&item.target_dir)
                    .any(|path| !path.is_absolute())
                {
                    return Err("监控状态文件包含无效的文件路径。".into());
                }
                if item.state == ItemState::Downloading {
                    item.state = ItemState::Queued;
                    item.reason = None;
                }
                if matches!(item.state, ItemState::Queued | ItemState::Failed)
                    && item.target_dir.is_none()
                {
                    item.target_dir = Some(output.clone());
                }
            }
        }
        Ok(())
    }
}

impl Playlist {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            monitoring: false,
            initialized: false,
            items: Vec::new(),
            last_check_at: None,
            archived: false,
        }
    }

    pub fn reconcile(&mut self, videos: Vec<Video>, existing: &ExistingFiles) {
        self.reconcile_with_options(videos, existing, false);
    }

    pub fn reconcile_with_options(
        &mut self,
        videos: Vec<Video>,
        existing: &ExistingFiles,
        partial_listing: bool,
    ) {
        let mut previous: HashMap<_, _> = std::mem::take(&mut self.items)
            .into_iter()
            .map(|item| (item.id.clone(), item))
            .collect();
        let mut seen = HashSet::new();
        let auto_queue = self.initialized && self.settings.auto_download && !self.archived;
        let output = self.settings.output_dir();
        let mut max_index = 0_u32;
        for video in videos {
            if !valid_video_id(&video.id) || !seen.insert(video.id.clone()) {
                continue;
            }
            let keep_despite_filter = previous.get(&video.id).is_some_and(|item| {
                matches!(
                    item.state,
                    ItemState::Completed | ItemState::Queued | ItemState::Downloading | ItemState::Failed
                )
            });
            if !self.settings.matches_title(&video.title) && !keep_despite_filter {
                continue;
            }
            let id = video.id;
            let mut item = previous.remove(&id).unwrap_or_else(|| QueueItem {
                id,
                title: String::new(),
                index: 0,
                state: if auto_queue {
                    ItemState::Queued
                } else {
                    ItemState::Known
                },
                reason: None,
                attempts: 0,
                file_path: None,
                target_dir: None,
                manual: false,
                members_only: false,
            });
            item.title = video.title;
            item.index = video.index;
            item.members_only |= video.members_only;
            max_index = max_index.max(item.index);
            item.adopt_existing(existing);
            if item.state == ItemState::Removed {
                if auto_queue || (item.manual && !self.archived) {
                    item.reset(ItemState::Queued);
                } else {
                    item.reset(ItemState::Known);
                }
            }
            if item.state == ItemState::Queued && item.target_dir.is_none() {
                item.target_dir = Some(output.clone());
            }
            self.items.push(item);
        }
        let mut remaining: Vec<_> = previous.into_values().collect();
        remaining.sort_by(|left, right| (left.index, &left.id).cmp(&(right.index, &right.id)));
        for mut item in remaining {
            item.adopt_existing(existing);
            if partial_listing {
                if matches!(item.state, ItemState::Known | ItemState::Queued | ItemState::Completed | ItemState::Failed)
                    && item.index <= max_index
                {
                    max_index = max_index.saturating_add(1);
                    item.index = max_index;
                }
            } else if !matches!(item.state, ItemState::Completed | ItemState::Removed) {
                item.reset(ItemState::Removed);
                item.reason = Some("已从播放列表移除。".into());
            }
            self.items.push(item);
        }
        self.items.sort_by(|left, right| {
            (left.state == ItemState::Removed, left.index, &left.id).cmp(&(
                right.state == ItemState::Removed,
                right.index,
                &right.id,
            ))
        });
        self.initialized = true;
    }

    pub fn enqueue_selected(
        &mut self,
        ids: &[String],
        destination: Option<&Path>,
    ) -> Result<usize, String> {
        if self.archived {
            return Err("请先恢复已归档的播放列表。".into());
        }
        if let Some(destination) = destination {
            validate_destination(destination)?;
        }
        let selected: HashSet<_> = ids.iter().map(String::as_str).collect();
        let present: HashSet<_> = self.items.iter().map(|item| item.id.as_str()).collect();
        if !selected.is_subset(&present) {
            return Err("所选视频不属于此播放列表，请刷新后重试。".into());
        }
        let output = destination
            .map(Path::to_owned)
            .unwrap_or_else(|| self.settings.output_dir());
        let mut queued = 0;
        for item in self
            .items
            .iter_mut()
            .filter(|item| selected.contains(item.id.as_str()))
        {
            match item.state {
                ItemState::Queued if !item.manual => {
                    item.manual = true;
                    item.target_dir.get_or_insert_with(|| output.clone());
                    queued += 1;
                }
                ItemState::Known | ItemState::Failed => {
                    item.state = ItemState::Queued;
                    item.attempts = 0;
                    item.manual = true;
                    item.target_dir.get_or_insert_with(|| output.clone());
                    queued += 1;
                }
                ItemState::Completed if item.file_status() == FileStatus::Missing => {
                    item.reset(ItemState::Queued);
                    item.manual = true;
                    item.file_path = None;
                    item.target_dir = Some(output.clone());
                    queued += 1;
                }
                _ => {}
            }
        }
        Ok(queued)
    }
}

pub type ExistingFiles = HashMap<String, Vec<PathBuf>>;

pub fn video_file_id(path: &Path) -> Option<&str> {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.strip_suffix(']'))
        .and_then(|stem| stem.rsplit_once('[').map(|(_, id)| id))
        .filter(|id| valid_video_id(id))
}

pub fn scan_existing(folder: &Path) -> Result<ExistingFiles, String> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ExistingFiles::new()),
        Err(error) => return Err(format!("无法读取视频目录。{error}")),
    };
    let mut files = ExistingFiles::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("无法读取视频目录。{error}"))?;
        let filename = entry.file_name();
        let filename = Path::new(&filename);
        let is_mkv = filename
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("mkv"));
        if !is_mkv {
            continue;
        }
        if let Some(id) = video_file_id(filename) {
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(format!("无法检查已有视频。{error}")),
            };
            if metadata.is_file() && metadata.len() != 0 {
                files.entry(id.to_owned()).or_default().push(entry.path());
            }
        }
    }
    for candidates in files.values_mut() {
        candidates.sort_unstable();
    }
    Ok(files)
}

#[cfg(test)]
pub fn existing_ids(folder: &Path) -> Result<HashSet<String>, String> {
    scan_existing(folder).map(|files| files.into_keys().collect())
}

pub const MAX_COOKIE_RECORDS: usize = 512;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CookieRecord {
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

pub fn import_cookie_file(source: &Path, destination: &Path) -> Result<usize, String> {
    let mut bytes = Vec::new();
    fs::File::open(source)
        .and_then(|file| {
            file.take((MAX_IMPORT_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
        })
        .map_err(|_| "无法读取所选的 Cookies TXT 文件。")?;
    if bytes.len() > MAX_IMPORT_BYTES {
        return Err("Cookies TXT 文件超过 8 MiB。".into());
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| "Cookies TXT 文件须使用 UTF-8 编码。")?;
    import_cookie_text(text, destination)
}

pub fn import_cookie_text(text: &str, destination: &Path) -> Result<usize, String> {
    let mut output = format!("{COOKIE_HEADER}\n");
    let mut count = 0;
    for (line_index, line) in text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .lines()
        .enumerate()
    {
        let fields_line = if let Some(fields) = line.strip_prefix("#HttpOnly_") {
            fields
        } else if line.trim().is_empty() || line.starts_with('#') {
            continue;
        } else {
            line
        };
        let fields: Vec<_> = fields_line.split('\t').collect();
        if !valid_cookie_record(&fields) {
            return Err(format!(
                "Cookies TXT 第 {} 行的 Netscape 格式无效。",
                line_index + 1
            ));
        }
        let domain = fields[0].trim_start_matches('.').to_ascii_lowercase();
        if domain == "youtube.com" || domain.ends_with(".youtube.com") {
            output.push_str(line);
            output.push('\n');
            count += 1;
        }
    }
    if count == 0 {
        return Err("所选文件没有可导入的 YouTube Cookies。".into());
    }
    replace_file(destination, output.as_bytes())
        .map_err(|_| "无法保存筛选后的 YouTube Cookies。")?;
    Ok(count)
}

pub fn import_cookie_records(records: &[CookieRecord], destination: &Path) -> Result<usize, String> {
    if records.is_empty() {
        return Err("未收到可同步的 YouTube Cookies。".into());
    }
    if records.len() > MAX_COOKIE_RECORDS {
        return Err(format!("同步的 Cookies 数量超过上限 {MAX_COOKIE_RECORDS}。"));
    }
    let mut text = format!("{COOKIE_HEADER}\n");
    let mut count = 0;
    for record in records {
        let host = record.domain.trim().trim_start_matches('.').to_ascii_lowercase();
        if !(host == "youtube.com" || host.ends_with(".youtube.com")) {
            continue;
        }
        let (domain, subdomains) = if record.host_only {
            (host, "FALSE")
        } else {
            (format!(".{host}"), "TRUE")
        };
        let path = if record.path.is_empty() {
            "/"
        } else {
            record.path.as_str()
        };
        let secure = if record.secure { "TRUE" } else { "FALSE" };
        let expires = if record.session {
            "0".to_owned()
        } else {
            record
                .expiration_date
                .map_or_else(|| "0".to_owned(), |value| value.to_string())
        };
        let prefix = if record.http_only { "#HttpOnly_" } else { "" };
        let line = format!(
            "{prefix}{domain}\t{subdomains}\t{path}\t{secure}\t{expires}\t{}\t{}",
            record.name, record.value
        );
        text.push_str(&line);
        text.push('\n');
        count += 1;
    }
    if count == 0 {
        return Err("没有可导入的 YouTube Cookies。".into());
    }
    import_cookie_text(&text, destination)
}

fn valid_cookie_record(fields: &[&str]) -> bool {
    let [domain, subdomains, path, secure, expires, name, value] = fields else {
        return false;
    };
    let host = domain.strip_prefix('.').unwrap_or(domain);
    let valid_domain = host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
    valid_domain
        && matches!(*subdomains, "TRUE" | "FALSE")
        && domain.starts_with('.') == (*subdomains == "TRUE")
        && path.starts_with('/')
        && !path.chars().any(char::is_control)
        && matches!(*secure, "TRUE" | "FALSE")
        && valid_cookie_expiry(expires)
        && (!name.is_empty() || !value.is_empty())
        && !name
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
        && !value.chars().any(char::is_control)
}

fn valid_cookie_expiry(value: &str) -> bool {
    // yt-dlp treats a blank expiry as a session cookie and accepts decimal timestamps.
    if value.is_empty() {
        return true;
    }
    let (seconds, fraction) = value.split_once('.').unwrap_or((value, "0"));
    seconds.parse::<u64>().is_ok()
        && seconds.bytes().all(|byte| byte.is_ascii_digit())
        && !fraction.is_empty()
        && fraction.bytes().all(|byte| byte.is_ascii_digit())
}

fn prepare_file(path: &Path, bytes: &[u8]) -> io::Result<NamedTempFile> {
    let folder = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(folder)?;
    let mut temporary = NamedTempFile::new_in(folder)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    Ok(temporary)
}

fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    prepare_file(path, bytes)?
        .persist(path)
        .map_err(|error| error.error)?;
    Ok(())
}

fn backup_legacy(path: &Path, bytes: &[u8]) -> io::Result<()> {
    for index in 0.. {
        let mut backup = path.as_os_str().to_owned();
        backup.push(".v1.bak");
        if index != 0 {
            backup.push(format!(".{index}"));
        }
        let backup = PathBuf::from(backup);
        match fs::read(&backup) {
            Ok(existing) if existing == bytes => return Ok(()),
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        match prepare_file(&backup, bytes)?.persist_noclobber(&backup) {
            Ok(_) => return Ok(()),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.error),
        }
    }
    unreachable!("the index range for backup files is unbounded")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn migrates_legacy_state_with_backup_and_preserves_existing_output() {
        let folder = tempdir().unwrap();
        let workspace = folder.path();
        let state = workspace.join("monitor.json");
        let output = Settings::new(workspace).output_dir();
        fs::create_dir_all(&output).unwrap();
        let file = output.join("001 - existing [aaaaaaaaaaa].mkv");
        fs::write(&file, "fixture").unwrap();
        let legacy = serde_json::json!({
            "settings": {
                "playlistUrl": format!("https://www.youtube.com/playlist?list={DEFAULT_PLAYLIST_ID}"),
                "probeUrl": "https://www.youtube.com/watch?v=TESTVIDEO01",
                "workspaceDir": workspace.to_string_lossy(),
                "intervalMinutes": 12
            },
            "monitoring": true,
            "initialized": true,
            "items": [
                { "id": "aaaaaaaaaaa", "title": "Existing", "index": 1, "state": "completed", "reason": null },
                { "id": "bbbbbbbbbbb", "title": "Interrupted", "index": 2, "state": "downloading", "reason": null },
                { "id": "ccccccccccc", "title": "Failed", "index": 3, "state": "failed", "reason": "retry", "attempts": 2 },
                { "id": "ddddddddddd", "title": "Missing", "index": 4, "state": "completed", "reason": null }
            ]
        }).to_string();
        fs::write(&state, &legacy).unwrap();

        for _ in 0..2 {
            let store = Store::load(&state, Settings::new(workspace)).unwrap();
            assert_eq!(store.playlists.len(), 1);
            assert_eq!(store.workspace_dir, workspace.to_string_lossy());
            let playlist = &store.playlists[0];
            assert!(playlist.monitoring && playlist.initialized && playlist.settings.auto_download);
            assert_eq!(playlist.items[0].file_path.as_deref(), Some(file.as_path()));
            assert_eq!(playlist.items[1].state, ItemState::Queued);
            assert_eq!(
                playlist.items[1].target_dir.as_deref(),
                Some(output.as_path())
            );
            assert_eq!(
                playlist.items[2].target_dir.as_deref(),
                Some(output.as_path())
            );
            assert_eq!(playlist.items[2].attempts, 2);
            assert_eq!(playlist.items[3].state, ItemState::Completed);
            assert_eq!(playlist.items[3].file_status(), FileStatus::Missing);
        }
        assert_eq!(
            fs::read_to_string(workspace.join("monitor.json.v1.bak")).unwrap(),
            legacy
        );
        assert!(fs::read_to_string(&state)
            .unwrap()
            .contains("\"playlists\""));
    }

    #[test]
    fn enqueue_is_idempotent_and_keeps_existing_automatic_target() {
        let folder = tempdir().unwrap();
        let mut settings = Settings::new(folder.path());
        settings.auto_download = true;
        let mut playlist = Playlist::new(settings);
        let default = playlist.settings.output_dir();
        playlist.reconcile(
            vec![video("aaaaaaaaaaa", "History", 1)],
            &ExistingFiles::new(),
        );
        playlist.reconcile(
            vec![
                video("aaaaaaaaaaa", "History", 1),
                video("bbbbbbbbbbb", "New", 2),
            ],
            &ExistingFiles::new(),
        );
        assert_eq!(
            playlist.items[1].target_dir.as_deref(),
            Some(default.as_path())
        );
        assert!(!playlist.items[1].manual);
        let ids = vec![
            "bbbbbbbbbbb".into(),
            "aaaaaaaaaaa".into(),
            "aaaaaaaaaaa".into(),
        ];
        assert_eq!(
            playlist
                .enqueue_selected(&ids, Some(folder.path()))
                .unwrap(),
            2
        );
        assert_eq!(
            playlist
                .enqueue_selected(&ids, Some(folder.path()))
                .unwrap(),
            0
        );
        assert!(playlist.items.iter().all(|item| item.manual));
        assert_eq!(playlist.items[0].target_dir.as_deref(), Some(folder.path()));
        assert_eq!(
            playlist.items[1].target_dir.as_deref(),
            Some(default.as_path())
        );
    }

    #[test]
    fn retry_resets_attempts_and_keeps_the_recorded_failure_and_partial_target() {
        let folder = tempdir().unwrap();
        let mut playlist = Playlist::new(Settings::new(folder.path()));
        playlist.reconcile(
            vec![video("aaaaaaaaaaa", "History", 1)],
            &ExistingFiles::new(),
        );
        let item = &mut playlist.items[0];
        item.state = ItemState::Failed;
        item.reason = Some("需要相应会员等级。".into());
        item.attempts = 3;
        item.target_dir = Some(folder.path().join("previous"));
        assert_eq!(
            playlist
                .enqueue_selected(&["aaaaaaaaaaa".into()], Some(folder.path()))
                .unwrap(),
            1
        );
        let item = &playlist.items[0];
        assert_eq!(item.attempts, 0);
        assert_eq!(item.reason.as_deref(), Some("需要相应会员等级。"));
        assert_eq!(
            item.target_dir.as_deref(),
            Some(folder.path().join("previous").as_path())
        );
    }

    #[test]
    fn missing_legacy_file_can_be_adopted_when_its_directory_returns() {
        let folder = tempdir().unwrap();
        let workspace = folder.path().join("workspace");
        let state = folder.path().join("monitor.json");
        let settings = Settings::new(&workspace);
        let old_output = settings.output_dir();
        let legacy = serde_json::json!({
            "settings": settings,
            "monitoring": true,
            "initialized": true,
            "items": [
                { "id": "aaaaaaaaaaa", "title": "Existing", "index": 1, "state": "completed", "reason": null }
            ]
        });
        fs::write(&state, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let mut store = Store::load(&state, Settings::new(&workspace)).unwrap();
        let playlist = &mut store.playlists[0];
        assert_eq!(playlist.items[0].state, ItemState::Completed);
        assert!(playlist.items[0].file_path.is_none());

        fs::create_dir_all(&old_output).unwrap();
        let recovered = old_output.join("001 - existing [aaaaaaaaaaa].mkv");
        fs::write(&recovered, "fixture").unwrap();
        playlist.settings.download_dir = Some(folder.path().to_string_lossy().into_owned());
        let scan = scan_existing(&playlist.settings.legacy_output_dir()).unwrap();
        playlist.reconcile(vec![video("aaaaaaaaaaa", "Existing", 1)], &scan);
        assert_eq!(
            playlist.items[0].file_path.as_deref(),
            Some(recovered.as_path())
        );
        assert_eq!(playlist.items[0].file_status(), FileStatus::Available);
    }

    #[test]
    fn missing_files_require_explicit_retry_and_ambiguous_files_do_not_redownload() {
        let folder = tempdir().unwrap();
        let file = folder.path().join("001 - existing [aaaaaaaaaaa].mkv");
        let first = folder.path().join("001 - one [bbbbbbbbbbb].mkv");
        let second = folder.path().join("002 - two [bbbbbbbbbbb].mkv");
        for path in [&file, &first, &second] {
            fs::write(path, "fixture").unwrap();
        }
        let mut playlist = Playlist::new(Settings::new(folder.path()));
        let listed = vec![
            video("aaaaaaaaaaa", "Former", 1),
            video("bbbbbbbbbbb", "Ambiguous", 2),
        ];
        playlist.reconcile(listed.clone(), &scan_existing(folder.path()).unwrap());
        assert_eq!(playlist.items[0].file_status(), FileStatus::Available);
        assert_eq!(playlist.items[1].state, ItemState::Completed);
        assert_eq!(playlist.items[1].file_status(), FileStatus::Unknown);

        fs::remove_file(&file).unwrap();
        playlist.reconcile(listed, &scan_existing(folder.path()).unwrap());
        assert_eq!(playlist.items[0].state, ItemState::Completed);
        assert_eq!(playlist.items[0].file_status(), FileStatus::Missing);
        assert_eq!(
            playlist
                .enqueue_selected(&["aaaaaaaaaaa".into(), "bbbbbbbbbbb".into()], None)
                .unwrap(),
            1
        );
        assert_eq!(playlist.items[0].state, ItemState::Queued);
        assert_eq!(playlist.items[1].state, ItemState::Completed);
    }

    fn video(id: &str, title: &str, index: u32) -> Video {
        Video {
            id: id.into(),
            title: title.into(),
            index,
            members_only: false,
        }
    }

    #[test]
    fn normalizes_channel_urls_and_infers_tabs() {
        let folder = tempdir().unwrap();
        let mut s = Settings::new(folder.path());
        s.playlist_url = "https://www.youtube.com/@SampleChannel01/streams".into();
        let s = s.normalize().unwrap();
        assert!(s.is_channel());
        assert_eq!(s.playlist_url, "https://www.youtube.com/@samplechannel01");
        assert_eq!(s.playlist_id(), "@samplechannel01");
        assert_eq!(s.channel_tabs, vec![ChannelTab::Streams]);
        assert!(s.channel_id_suffix().is_none());

        let mut bare = Settings::new(folder.path());
        bare.playlist_url = "https://m.youtube.com/@SampleChannel01/".into();
        let bare = bare.normalize().unwrap();
        assert_eq!(bare.channel_tabs, vec![ChannelTab::Videos, ChannelTab::Streams]);

        let mut by_id = Settings::new(folder.path());
        by_id.playlist_url = "https://www.youtube.com/channel/UCsampleChannelId0000001/membership".into();
        let by_id = by_id.normalize().unwrap();
        assert!(by_id.is_channel());
        assert_eq!(by_id.playlist_id(), "UCsampleChannelId0000001");
        assert_eq!(by_id.channel_id_suffix(), Some("sampleChannelId0000001"));
        assert_eq!(by_id.channel_tabs, vec![ChannelTab::Membership]);

        let mut bad = Settings::new(folder.path());
        bad.playlist_url = "https://www.youtube.com/@bad/playlists".into();
        assert!(bad.normalize().is_err());

        let mut bad_limit = Settings::new(folder.path());
        bad_limit.fetch_limit = Some(5);
        assert!(bad_limit.normalize().is_err());
    }

    #[test]
    fn title_filters_and_partial_reconcile_preserve_existing_history() {
        let folder = tempdir().unwrap();
        let mut settings = Settings::new(folder.path());
        settings.playlist_url = "https://www.youtube.com/@fixturechannel".into();
        settings.title_include = vec!["ASMR".into(), "  asmr ".into(), "舒眠".into()];
        settings.title_exclude = vec!["月表".into()];
        settings.auto_download = true;
        settings.fetch_limit = Some(50);
        let settings = settings.normalize().unwrap();
        assert_eq!(settings.title_include, vec!["ASMR", "舒眠"]);
        assert!(settings.matches_title("深夜ASMR陪睡"));
        assert!(!settings.matches_title("12月 月表 ASMR"));
        assert!(!settings.matches_title("普通游戏直播"));

        let mut list = Playlist::new(settings);
        let mut member_video = video("aaaaaaaaaaa", "會限 ASMR 哄睡", 1);
        member_video.members_only = true;
        list.reconcile_with_options(
            vec![
                member_video,
                video("bbbbbbbbbbb", "普通杂谈", 2),
                video("ccccccccccc", "12月 月表 ASMR", 3),
            ],
            &ExistingFiles::new(),
            true,
        );
        assert_eq!(list.items.len(), 1);
        assert!(list.items[0].members_only);
        assert_eq!(list.items[0].state, ItemState::Known);

        // Partial refresh with a newer video keeps the older item without marking Removed.
        list.reconcile_with_options(
            vec![video("ddddddddddd", "最新舒眠直播", 1)],
            &ExistingFiles::new(),
            true,
        );
        assert_eq!(list.items.len(), 2);
        assert_eq!(list.items[0].id, "ddddddddddd");
        assert_eq!(list.items[0].state, ItemState::Queued);
        assert_eq!(list.items[1].id, "aaaaaaaaaaa");
        assert_eq!(list.items[1].state, ItemState::Known);
    }

    #[test]
    fn import_preserves_youtube_rows_and_filters_lookalike_domains() {
        let folder = tempdir().unwrap();
        let source = folder.path().join("export.txt");
        let destination = folder.path().join("app-data").join("youtube.txt");
        let first = "#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t0\tSESSION\tsynthetic";
        let second = "studio.youtube.com\tFALSE\t/account\tTRUE\t1700000000\tTEST\t";
        fs::write(
            &source,
            format!(
                "\u{feff}# Netscape HTTP Cookie File\r\n{first}\r\n{second}\r\n.youtube.com.invalid\tTRUE\t/\tTRUE\t0\tFAKE\tother\r\nnotyoutube.com\tFALSE\t/\tFALSE\t0\tFAKE\tother\r\n"
            ),
        )
        .unwrap();

        assert_eq!(import_cookie_file(&source, &destination).unwrap(), 2);
        let imported = fs::read_to_string(&destination).unwrap();
        assert_eq!(
            imported.lines().collect::<Vec<_>>(),
            ["# Netscape HTTP Cookie File", first, second]
        );
    }

    #[test]
    fn malformed_import_does_not_replace_existing_file() {
        let folder = tempdir().unwrap();
        let source = folder.path().join("bad.txt");
        let destination = folder.path().join("youtube.txt");
        fs::write(&destination, "previous file").unwrap();
        fs::write(
            &source,
            "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\tbroken\tSESSION\tsynthetic",
        )
        .unwrap();
        let error = import_cookie_file(&source, &destination).unwrap_err();
        assert!(!error.contains("synthetic"));
        assert_eq!(fs::read_to_string(&destination).unwrap(), "previous file");
    }

    #[test]
    fn imports_session_cookies_and_fractional_expiries_supported_by_ytdlp() {
        let folder = tempdir().unwrap();
        let source = folder.path().join("export.txt");
        let destination = folder.path().join("youtube.txt");
        let comment = "# Netscape HTTP Cookie File";
        let session = ".youtube.com\tTRUE\t/\tTRUE\t\tSESSION\tsynthetic";
        let fractional = ".youtube.com\tTRUE\t/\tTRUE\t1800000000.1\t\tunnamed";
        fs::write(&source, format!("{comment}\n{session}\n{fractional}\n")).unwrap();

        assert_eq!(import_cookie_file(&source, &destination).unwrap(), 2);
        let imported = fs::read_to_string(&destination).unwrap();
        assert_eq!(
            imported.lines().collect::<Vec<_>>(),
            [comment, session, fractional]
        );
    }

    #[test]
    fn settings_normalize_youtube_addresses_and_reject_other_hosts() {
        let folder = tempdir().unwrap();
        let mut settings = Settings::new(folder.path());
        settings.playlist_url =
            format!("https://m.youtube.com/watch?v=TESTVIDEO01&list={DEFAULT_PLAYLIST_ID}&index=1");
        settings.probe_url = "https://youtu.be/TESTVIDEO01?t=5".into();
        let mut settings = settings.normalize().unwrap();
        assert_eq!(settings.playlist_id(), DEFAULT_PLAYLIST_ID);
        assert_eq!(
            settings.output_dir(),
            folder.path().join("videos").join(DEFAULT_PLAYLIST_ID)
        );
        assert_eq!(
            settings.probe_url,
            "https://www.youtube.com/watch?v=TESTVIDEO01"
        );
        settings.playlist_url =
            format!("https://youtube.com.invalid/playlist?list={DEFAULT_PLAYLIST_ID}");
        assert!(settings.normalize().is_err());
    }

    #[test]
    fn reconcile_baselines_history_then_queues_additions_and_restores_removed_items() {
        let folder = tempdir().unwrap();
        let mut settings = Settings::new(folder.path());
        settings.auto_download = true;
        let mut playlist = Playlist::new(settings);
        assert!(!playlist.monitoring);
        let existing = ExistingFiles::from([(
            "aaaaaaaaaaa".into(),
            vec![folder.path().join("001 - A [aaaaaaaaaaa].mkv")],
        )]);
        playlist.reconcile(
            vec![video("aaaaaaaaaaa", "A", 1), video("bbbbbbbbbbb", "B", 2)],
            &existing,
        );
        assert_eq!(playlist.items[0].state, ItemState::Completed);
        assert_eq!(playlist.items[1].state, ItemState::Known);

        playlist.reconcile(
            vec![
                video("bbbbbbbbbbb", "Renamed", 1),
                video("ccccccccccc", "New", 2),
                video("ccccccccccc", "Repeated", 3),
                video("aaaaaaaaaaa", "A", 4),
            ],
            &existing,
        );
        assert_eq!(playlist.items.len(), 3);
        assert_eq!(playlist.items[0].title, "Renamed");
        assert_eq!(playlist.items[0].state, ItemState::Known);
        assert_eq!(playlist.items[1].state, ItemState::Queued);

        playlist.reconcile(vec![video("bbbbbbbbbbb", "Renamed", 1)], &existing);
        let removed = playlist
            .items
            .iter()
            .find(|item| item.id == "ccccccccccc")
            .unwrap();
        assert_eq!(removed.state, ItemState::Removed);
        playlist.reconcile(vec![video("ccccccccccc", "Back", 1)], &existing);
        assert_eq!(playlist.items[0].state, ItemState::Queued);
    }

    #[test]
    fn detect_only_keeps_discovered_videos_out_of_the_queue() {
        let folder = tempdir().unwrap();
        let mut playlist = Playlist::new(Settings::new(folder.path()));
        playlist.reconcile(vec![video("aaaaaaaaaaa", "A", 1)], &ExistingFiles::new());
        playlist.reconcile(
            vec![video("aaaaaaaaaaa", "A", 1), video("bbbbbbbbbbb", "B", 2)],
            &ExistingFiles::new(),
        );
        assert!(playlist
            .items
            .iter()
            .all(|item| item.state == ItemState::Known));
    }

    #[test]
    fn reload_persists_settings_and_requeues_interrupted_downloads() {
        let folder = tempdir().unwrap();
        let path = folder.path().join("state.json");
        let defaults = Settings::new(folder.path());
        let mut store = Store::load(&path, defaults.clone()).unwrap();
        let playlist = &mut store.playlists[0];
        playlist.reconcile(vec![video("aaaaaaaaaaa", "A", 1)], &ExistingFiles::new());
        playlist.items[0].state = ItemState::Downloading;
        playlist.items[0].attempts = 2;
        playlist.settings.interval_minutes = 45;
        playlist.monitoring = true;
        store.save(&path).unwrap();
        store.save(&path).unwrap();
        let reloaded = Store::load(&path, defaults).unwrap();
        let playlist = &reloaded.playlists[0];
        assert!(playlist.initialized);
        assert!(playlist.monitoring);
        assert_eq!(playlist.settings.interval_minutes, 45);
        assert_eq!(playlist.items[0].state, ItemState::Queued);
        assert_eq!(playlist.items[0].attempts, 2);
    }

    #[test]
    fn separate_playlists_keep_independent_queues_and_move_journal() {
        let folder = tempdir().unwrap();
        let state = folder.path().join("monitor.json");
        let settings = Settings::new(folder.path());
        let mut second = settings.clone();
        second.playlist_url = "https://www.youtube.com/playlist?list=PLfixture2".into();
        let mut store = Store::load(&state, settings.clone()).unwrap();
        store.playlists.push(Playlist::new(second));
        for playlist in &mut store.playlists {
            playlist.reconcile(
                vec![video("aaaaaaaaaaa", "Existing", 1)],
                &ExistingFiles::new(),
            );
        }
        store.playlists[0]
            .enqueue_selected(&["aaaaaaaaaaa".into()], None)
            .unwrap();
        store.playlists[1].archived = true;
        store.playlists[1].monitoring = true;
        let identity = FileIdentity {
            volume: 5,
            file: 23,
        };
        store.pending_move = Some(MoveJournal {
            source: folder.path().join("source.mkv"),
            destination: folder.path().join("destination.mkv"),
            staging: None,
            same_volume: false,
            published: true,
            length: 100,
            identity: Some(identity),
            destination_identity: Some(FileIdentity {
                volume: 10,
                file: 47,
            }),
            references: vec![folder.path().join("source.mkv")],
        });
        store.save(&state).unwrap();

        let reopened = Store::load(&state, settings).unwrap();
        assert!(reopened.playlists[0].items[0].manual);
        assert_eq!(reopened.playlists[0].items[0].state, ItemState::Queued);
        assert_eq!(reopened.playlists[1].items[0].state, ItemState::Known);
        assert!(reopened.playlists[1].archived && !reopened.playlists[1].monitoring);
        let journal = reopened.pending_move.unwrap();
        assert_eq!(journal.identity, Some(identity));
        assert_eq!(
            journal.destination_identity,
            Some(FileIdentity {
                volume: 10,
                file: 47
            })
        );
        assert_eq!(journal.references, [folder.path().join("source.mkv")]);
    }

    #[test]
    fn reload_rejects_corrupted_poll_interval() {
        let folder = tempdir().unwrap();
        let path = folder.path().join("state.json");
        let settings = Settings::new(folder.path());
        let mut store = Store::load(&path, settings.clone()).unwrap();
        store.playlists[0].settings.interval_minutes = u64::MAX;
        store.save(&path).unwrap();
        assert!(Store::load(&path, settings).is_err());
    }

    #[test]
    fn scans_nonempty_mkv_files_with_a_final_video_id() {
        let folder = tempdir().unwrap();
        assert!(existing_ids(&folder.path().join("missing"))
            .unwrap()
            .is_empty());
        fs::write(folder.path().join("005 - title [abcdefghijk].MKV"), "media").unwrap();
        fs::write(folder.path().join("006 - title [0123456789_].mkv"), "").unwrap();
        fs::write(
            folder.path().join("007 - title [other-id---].mkv.part"),
            "media",
        )
        .unwrap();
        fs::write(folder.path().join("008 - [validID---A] title.mkv"), "media").unwrap();
        fs::create_dir(folder.path().join("009 - directory [directoryYT].mkv")).unwrap();
        assert_eq!(
            existing_ids(folder.path()).unwrap(),
            HashSet::from(["abcdefghijk".into()])
        );
    }

    #[test]
    fn imports_cookie_records_with_httponly_and_host_only_rules() {
        let folder = tempdir().unwrap();
        let destination = folder.path().join("youtube.cookies.txt");
        let records = vec![
            CookieRecord {
                domain: ".youtube.com".into(),
                host_only: false,
                path: "/".into(),
                secure: true,
                http_only: true,
                session: false,
                expiration_date: Some(1_900_000_000),
                name: "SID".into(),
                value: "synthetic-a".into(),
            },
            CookieRecord {
                domain: "www.youtube.com".into(),
                host_only: true,
                path: "/watch".into(),
                secure: true,
                http_only: false,
                session: true,
                expiration_date: None,
                name: "SESSION".into(),
                value: "synthetic-b".into(),
            },
            CookieRecord {
                domain: ".google.com".into(),
                host_only: false,
                path: "/".into(),
                secure: true,
                http_only: true,
                session: false,
                expiration_date: Some(1_900_000_000),
                name: "OTHER".into(),
                value: "ignored".into(),
            },
        ];

        assert_eq!(import_cookie_records(&records, &destination).unwrap(), 2);
        let imported = fs::read_to_string(&destination).unwrap();
        assert_eq!(
            imported.lines().collect::<Vec<_>>(),
            [
                "# Netscape HTTP Cookie File",
                "#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t1900000000\tSID\tsynthetic-a",
                "www.youtube.com\tFALSE\t/watch\tTRUE\t0\tSESSION\tsynthetic-b",
            ]
        );
        // Round-trip through file importer validates identical Netscape format.
        let round_trip = folder.path().join("round-trip.txt");
        assert_eq!(import_cookie_file(&destination, &round_trip).unwrap(), 2);
    }

    #[test]
    fn cookie_records_reject_control_characters_without_overwriting_existing_file() {
        let folder = tempdir().unwrap();
        let destination = folder.path().join("youtube.cookies.txt");
        fs::write(&destination, "existing").unwrap();
        let bad = vec![CookieRecord {
            domain: ".youtube.com".into(),
            host_only: false,
            path: "/".into(),
            secure: true,
            http_only: false,
            session: false,
            expiration_date: Some(1_900_000_000),
            name: "SID".into(),
            value: "bad\tvalue-secret".into(),
        }];

        let err = import_cookie_records(&bad, &destination).unwrap_err();
        assert!(!err.contains("value-secret"));
        assert_eq!(fs::read_to_string(&destination).unwrap(), "existing");
    }
}
