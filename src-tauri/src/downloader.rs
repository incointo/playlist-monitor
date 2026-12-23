use crate::storage::{ChannelTab, Settings};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fmt, fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Video {
    pub id: String,
    pub title: String,
    pub index: u32,
    #[serde(default)]
    pub members_only: bool,
}

struct ParsedEntry {
    video: Video,
    channel_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Progress {
    pub percent: Option<f64>,
    pub detail: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    MissingTools,
    Auth,
    RateLimited,
    Unavailable,
    Transient,
    Cancelled,
    Other,
}

#[derive(Clone, Debug)]
pub struct Failure {
    pub kind: FailureKind,
    pub message: String,
}

impl Failure {
    fn new(kind: FailureKind, message: &str) -> Self {
        Self {
            kind,
            message: message.to_owned(),
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

pub struct Tools {
    pub directory: PathBuf,
}

impl Tools {
    pub fn validate(&self) -> Result<(), Failure> {
        for name in ["yt-dlp.exe", "ffmpeg.exe", "ffprobe.exe", "deno.exe"] {
            let path = self.directory.join(name);
            if !path.is_absolute() || !path.is_file() {
                return Err(Failure::new(
                    FailureKind::MissingTools,
                    &format!("工具目录缺少 {name}。"),
                ));
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn list(
        &self,
        playlist_url: &str,
        cookie: Option<&Path>,
        cancel: &AtomicBool,
    ) -> Result<Vec<Video>, Failure> {
        let (entries, _) = self.list_url(playlist_url, None, cookie, cancel, false, 120)?;
        Ok(entries)
    }

    pub fn list_source(
        &self,
        settings: &Settings,
        cookie: Option<&Path>,
        cancel: &AtomicBool,
    ) -> Result<Vec<Video>, Failure> {
        if !settings.is_channel() {
            let (entries, _) =
                self.list_url(&settings.playlist_url, settings.fetch_limit, cookie, cancel, false, 120)?;
            return Ok(entries);
        }
        let timeout_secs = if settings.fetch_limit.is_some() { 120 } else { 180 };
        let mut merged: Vec<Video> = Vec::new();
        let mut positions: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut discovered_channel_id = settings.channel_id_suffix().map(|s| format!("UC{s}"));
        let mut succeeded_tabs = 0_usize;
        let mut last_soft_error: Option<Failure> = None;

        for tab in &settings.channel_tabs {
            if cancel.load(Ordering::Acquire) {
                return Err(Failure::new(FailureKind::Cancelled, "已取消列表检查。"));
            }
            let (url, force_members) = match tab {
                ChannelTab::Videos => (format!("{}/videos", settings.playlist_url), false),
                ChannelTab::Streams => (format!("{}/streams", settings.playlist_url), false),
                ChannelTab::Membership => {
                    if discovered_channel_id.is_none() {
                        discovered_channel_id = self
                            .probe_channel_id(&settings.playlist_url, cookie, cancel);
                    }
                    let url = if let Some(suffix) = discovered_channel_id
                        .as_deref()
                        .and_then(|id| id.strip_prefix("UC"))
                    {
                        format!("https://www.youtube.com/playlist?list=UUMO{suffix}")
                    } else {
                        format!("{}/membership", settings.playlist_url)
                    };
                    (url, true)
                }
            };
            match self.list_url(&url, settings.fetch_limit, cookie, cancel, force_members, timeout_secs) {
                Ok((entries, found_channel_id)) => {
                    succeeded_tabs += 1;
                    if discovered_channel_id.is_none() {
                        discovered_channel_id = found_channel_id;
                    }
                    for video in entries {
                        if let Some(&pos) = positions.get(&video.id) {
                            merged[pos].members_only |= video.members_only;
                        } else {
                            let pos = merged.len();
                            positions.insert(video.id.clone(), pos);
                            merged.push(video);
                        }
                    }
                }
                Err(error)
                    if matches!(
                        error.kind,
                        FailureKind::Auth
                            | FailureKind::RateLimited
                            | FailureKind::Cancelled
                            | FailureKind::MissingTools
                    ) =>
                {
                    return Err(error);
                }
                Err(error) => {
                    last_soft_error = Some(error);
                }
            }
        }
        if succeeded_tabs == 0 {
            if let Some(error) = last_soft_error {
                return Err(error);
            }
        }
        for (idx, video) in merged.iter_mut().enumerate() {
            video.index = (idx + 1) as u32;
        }
        Ok(merged)
    }

    fn probe_channel_id(
        &self,
        channel_url: &str,
        cookie: Option<&Path>,
        cancel: &AtomicBool,
    ) -> Option<String> {
        for suffix in ["videos", "streams"] {
            let url = format!("{channel_url}/{suffix}");
            let mut command = self.ytdlp(cookie);
            command
                .args([
                    "--flat-playlist",
                    "--skip-download",
                    "--playlist-items",
                    "1",
                    "--print",
                    "MONITOR_ENTRY:%(.{id,title,playlist_index,live_status,availability,channel_id})j",
                    "--",
                ])
                .arg(url);
            let mut found = None;
            let _ = run(command, cancel, Limits::total(30), |stderr, line| {
                if !stderr {
                    if let Some(json) = line.strip_prefix("MONITOR_ENTRY:") {
                        if let Ok(Some(entry)) = parse_entry_full(json, 1) {
                            if entry.channel_id.is_some() {
                                found = entry.channel_id;
                            }
                        }
                    }
                }
                Ok(true)
            });
            if found.is_some() {
                return found;
            }
        }
        None
    }

    fn list_url(
        &self,
        target_url: &str,
        limit: Option<u32>,
        cookie: Option<&Path>,
        cancel: &AtomicBool,
        force_members_only: bool,
        timeout_secs: u64,
    ) -> Result<(Vec<Video>, Option<String>), Failure> {
        if !valid_list_target_url(target_url) {
            return Err(Failure::new(FailureKind::Other, "播放列表或频道地址无效。"));
        }
        let mut command = self.ytdlp(cookie);
        command.args(["--flat-playlist", "--skip-download"]);
        if let Some(limit) = limit {
            command.args(["--playlist-end", &limit.to_string()]);
        } else if target_url.starts_with("https://www.youtube.com/playlist?list=") {
            command.arg("--yes-playlist");
        }
        command
            .args([
                "--print",
                "MONITOR_ENTRY:%(.{id,title,playlist_index,live_status,availability,channel_id})j",
                "--",
            ])
            .arg(target_url);

        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        let mut index = 0_u32;
        let mut channel_id = None;
        run(command, cancel, Limits::total(timeout_secs), |stderr, line| {
            if !stderr {
                if let Some(json) = line.strip_prefix("MONITOR_ENTRY:") {
                    index = index.saturating_add(1);
                    if let Some(mut parsed) = parse_entry_full(json, index)? {
                        if channel_id.is_none() {
                            channel_id = parsed.channel_id.take();
                        }
                        if force_members_only {
                            parsed.video.members_only = true;
                        }
                        if seen.insert(parsed.video.id.clone()) {
                            entries.push(parsed.video);
                        }
                    }
                }
            }
            Ok(true)
        })?;
        if index > 0 && entries.is_empty() && !target_url.ends_with("/streams") {
            return Err(Failure::new(
                FailureKind::Transient,
                "列表暂时未返回有效的视频 ID。",
            ));
        }
        Ok((entries, channel_id))
    }

    pub fn probe(
        &self,
        video_url: &str,
        cookie: &Path,
        cancel: &AtomicBool,
    ) -> Result<(), Failure> {
        let id = video_url
            .strip_prefix("https://www.youtube.com/watch?v=")
            .or_else(|| video_url.strip_prefix("https://youtu.be/"))
            .filter(|id| valid_video_id(id))
            .ok_or_else(|| Failure::new(FailureKind::Other, "验证视频地址无效。"))?;
        let mut command = self.ytdlp(Some(cookie));
        command
            .args([
                "--no-playlist",
                "--simulate",
                "--format",
                VIDEO_FORMAT,
                "--print",
                "MONITOR_FORMAT:%(format_id)s",
                "--",
            ])
            .arg(watch_url(id));
        let mut found = false;
        run(command, cancel, Limits::total(90), |stderr, line| {
            if !stderr {
                if let Some(format) = line.strip_prefix("MONITOR_FORMAT:") {
                    found |= !format.is_empty() && format != "NA";
                }
            }
            Ok(true)
        })?;
        if found {
            Ok(())
        } else {
            Err(Failure::new(
                FailureKind::Unavailable,
                "验证视频未返回可用的音视频格式。",
            ))
        }
    }

    #[cfg(test)]
    pub fn download(
        &self,
        video: &Video,
        cookie: &Path,
        output_dir: &Path,
        cancel: &AtomicBool,
        progress: impl FnMut(Progress),
    ) -> Result<PathBuf, Failure> {
        self.download_with_options(video, cookie, output_dir, true, cancel, progress)
    }

    pub fn download_with_options(
        &self,
        video: &Video,
        cookie: &Path,
        output_dir: &Path,
        use_index_prefix: bool,
        cancel: &AtomicBool,
        mut progress: impl FnMut(Progress),
    ) -> Result<PathBuf, Failure> {
        if !valid_video_id(&video.id) || !output_dir.is_absolute() {
            return Err(Failure::new(FailureKind::Other, "下载参数无效。"));
        }
        fs::create_dir_all(output_dir)
            .map_err(|_| Failure::new(FailureKind::Other, "无法创建下载目录。"))?;
        let template = find_partial(output_dir, &video.id)
            .map(|stem| format!("{}.%(ext)s", stem.replace('%', "%%")))
            .unwrap_or_else(|| {
                if use_index_prefix {
                    format!("{:03} - %(title).100s [%(id)s].%(ext)s", video.index)
                } else {
                    "%(title).100s [%(id)s].%(ext)s".to_owned()
                }
            });

        let mut command = self.ytdlp(Some(cookie));
        command.args(["--no-playlist", "--no-simulate", "--no-overwrites", "--continue",
            "--windows-filenames", "--format", VIDEO_FORMAT, "--merge-output-format", "mkv",
            "--remux-video", "mkv", "--abort-on-unavailable-fragments", "--retries", "3",
            "--fragment-retries", "3", "--sleep-interval", "10", "--max-sleep-interval", "20",
            "--progress", "--newline", "--progress-delta", "2", "--progress-template",
            "download:MONITOR_PROGRESS:%(progress.downloaded_bytes)s|%(progress.total_bytes,progress.total_bytes_estimate)s|%(progress.status)s",
            "--print", "after_move:MONITOR_FILE:%(filepath)j", "--paths"])
            .arg(output_dir).arg(format!("--output={template}")).arg("--").arg(watch_url(&video.id));

        let mut output = None;
        let mut last_transferred = None;
        progress(Progress {
            percent: None,
            detail: "正在获取下载格式".into(),
        });
        run(
            command,
            cancel,
            Limits {
                total: None,
                idle: Duration::from_secs(300),
            },
            |stderr, line| {
                if let Some(value) = line.strip_prefix("MONITOR_PROGRESS:") {
                    if let Some((bytes, update)) = parse_progress(value) {
                        let activity = bytes != last_transferred;
                        last_transferred = bytes;
                        progress(update);
                        return Ok(activity);
                    }
                }
                if !stderr {
                    if let Some(value) = line.strip_prefix("MONITOR_FILE:") {
                        output = serde_json::from_str::<PathBuf>(value).ok();
                    }
                }
                Ok(true)
            },
        )?;

        let file = checked_output(output_dir, output.as_deref(), &video.id)?;
        progress(Progress {
            percent: None,
            detail: "正在检查音视频流".into(),
        });
        // A finished merge must be checked even if the user pauses at this point.
        if let Err(failure) = self.verify_file(&file, &AtomicBool::new(false)) {
            quarantine(&file)?;
            return Err(failure);
        }
        Ok(file)
    }

    fn ytdlp(&self, cookie: Option<&Path>) -> Command {
        let mut command = native_command(&self.directory.join("yt-dlp.exe"));
        let mut deno = std::ffi::OsString::from("deno:");
        deno.push(self.directory.join("deno.exe"));
        command
            .args([
                "--ignore-config",
                "--no-plugin-dirs",
                "--no-remote-components",
                "--encoding",
                "utf-8",
                "--socket-timeout",
                "25",
                "--extractor-retries",
                "1",
                "--ffmpeg-location",
            ])
            .arg(&self.directory)
            .arg("--js-runtimes")
            .arg(deno);
        if let Some(path) = cookie {
            command.arg("--cookies").arg(path);
        }
        command
    }

    fn verify_file(&self, file: &Path, cancel: &AtomicBool) -> Result<(), Failure> {
        let mut command = native_command(&self.directory.join("ffprobe.exe"));
        command
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "file",
                "-f",
                "matroska",
                "-show_entries",
                "stream=codec_type:format=duration",
                "-of",
                "json=compact=1",
                "-i",
            ])
            .arg(file);
        let mut output = String::new();
        run(command, cancel, Limits::total(15), |stderr, line| {
            if !stderr {
                output.push_str(line);
                output.push('\n');
            }
            Ok(true)
        })?;
        let data: serde_json::Value = serde_json::from_str(&output)
            .map_err(|_| Failure::new(FailureKind::Other, "无法读取成品的音视频信息。"))?;
        let streams = data["streams"].as_array();
        let has_stream = |kind| {
            streams.is_some_and(|streams| {
                streams
                    .iter()
                    .any(|stream| stream["codec_type"].as_str() == Some(kind))
            })
        };
        let duration = data["format"]["duration"]
            .as_str()
            .and_then(|duration| duration.parse::<f64>().ok());
        if has_stream("video")
            && has_stream("audio")
            && duration.is_some_and(|seconds| seconds.is_finite() && seconds > 0.0)
        {
            Ok(())
        } else {
            Err(Failure::new(
                FailureKind::Other,
                "成品缺少有效时长、视频流或音频流。",
            ))
        }
    }
}

const VIDEO_FORMAT: &str = "bv*[height<=1080]+ba/b[height<=1080]";

fn valid_id_text(id: &str) -> bool {
    id.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn valid_video_id(id: &str) -> bool {
    id.len() == 11 && valid_id_text(id)
}

fn watch_url(id: &str) -> String {
    format!("https://www.youtube.com/watch?v={id}")
}

fn valid_list_target_url(target_url: &str) -> bool {
    if let Some(id) = target_url.strip_prefix("https://www.youtube.com/playlist?list=") {
        return !id.is_empty() && id.len() <= 128 && valid_id_text(id);
    }
    if let Some(rest) = target_url.strip_prefix("https://www.youtube.com/@") {
        let Some((handle, tab)) = rest.split_once('/') else {
            return false;
        };
        return (2..=64).contains(&handle.len())
            && !handle.starts_with('.')
            && !handle.ends_with('.')
            && handle
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
            && matches!(tab, "videos" | "streams" | "membership");
    }
    if let Some(rest) = target_url.strip_prefix("https://www.youtube.com/channel/") {
        let Some((id, tab)) = rest.split_once('/') else {
            return false;
        };
        return id.starts_with("UC")
            && (12..=64).contains(&id.len())
            && valid_id_text(id)
            && matches!(tab, "videos" | "streams" | "membership");
    }
    false
}

fn parse_entry_full(line: &str, fallback_index: u32) -> Result<Option<ParsedEntry>, Failure> {
    let value: serde_json::Value = serde_json::from_str(line)
        .map_err(|_| Failure::new(FailureKind::Transient, "播放列表返回了无法识别的数据。"))?;
    let Some(id) = value["id"].as_str().filter(|id| valid_video_id(id)) else {
        return Ok(None);
    };
    if matches!(
        value["live_status"].as_str(),
        Some("is_upcoming" | "is_live" | "post_live")
    ) {
        return Ok(None);
    }
    let title = value["title"]
        .as_str()
        .filter(|title| !title.is_empty())
        .unwrap_or("标题不可用");
    let index = value["playlist_index"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0)
        .unwrap_or(fallback_index);
    let members_only = value["availability"].as_str() == Some("subscriber_only");
    let channel_id = value["channel_id"]
        .as_str()
        .filter(|id| id.starts_with("UC") && (12..=64).contains(&id.len()) && valid_id_text(id))
        .map(str::to_owned);
    Ok(Some(ParsedEntry {
        video: Video {
            id: id.to_owned(),
            title: title.to_owned(),
            index,
            members_only,
        },
        channel_id,
    }))
}

#[cfg(test)]
fn parse_entry(line: &str, fallback_index: u32) -> Result<Option<Video>, Failure> {
    parse_entry_full(line, fallback_index).map(|entry| entry.map(|parsed| parsed.video))
}

fn parse_progress(line: &str) -> Option<(Option<u64>, Progress)> {
    let mut fields = line.splitn(3, '|');
    let bytes = fields.next()?.parse::<u64>().ok();
    let total = fields
        .next()?
        .parse::<u64>()
        .ok()
        .filter(|total| *total > 0);
    let status = fields.next()?;
    let percent = bytes
        .zip(total)
        .map(|(bytes, total)| (bytes as f64 / total as f64 * 100.0).clamp(0.0, 100.0));
    let detail = if status == "finished" {
        "音视频流下载完成，正在处理文件"
    } else {
        "正在下载音视频流"
    };
    Some((
        bytes,
        Progress {
            percent,
            detail: detail.into(),
        },
    ))
}

fn partial_stem<'a>(filename: &'a str, id: &str) -> Option<&'a str> {
    let marker = format!("[{id}]");
    let (stem, suffix) = filename.rsplit_once(&marker)?;
    if suffix.ends_with(".part") || suffix.starts_with(".f") && suffix.matches('.').count() >= 2 {
        Some(&filename[..stem.len() + marker.len()])
    } else {
        None
    }
}

fn find_partial(dir: &Path, id: &str) -> Option<String> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let filename = entry.file_name();
            let stem = partial_stem(filename.to_str()?, id)?;
            Some((entry.metadata().ok()?.len(), stem.to_owned()))
        })
        .max()
        .map(|(_, stem)| stem)
}

fn checked_output(dir: &Path, path: Option<&Path>, id: &str) -> Result<PathBuf, Failure> {
    let fail = || Failure::new(FailureKind::Other, "下载工具未报告有效的 MKV 成品。");
    let path = path.ok_or_else(fail)?;
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        dir.join(path)
    };
    let resolved = path.canonicalize().map_err(|_| fail())?;
    if resolved.parent() != Some(dir.canonicalize().map_err(|_| fail())?.as_path())
        || !resolved.is_file()
        || resolved.extension() != Some(OsStr::new("mkv"))
        || !resolved
            .file_stem()
            .and_then(OsStr::to_str)
            .is_some_and(|stem| stem.ends_with(&format!("[{id}]")))
    {
        return Err(fail());
    }
    Ok(path)
}

fn quarantine(file: &Path) -> Result<(), Failure> {
    let destination = (0..)
        .map(|suffix| {
            if suffix == 0 {
                file.with_extension("mkv.invalid")
            } else {
                file.with_extension(format!("mkv.{suffix}.invalid"))
            }
        })
        .find(|candidate| !candidate.exists())
        .expect("there is an unused quarantine path");
    fs::rename(file, destination).map_err(|_| {
        Failure::new(
            FailureKind::Other,
            "成品校验失败，且无法移动该文件，请检查文件是否正在使用。",
        )
    })
}

fn classify_line(line: &str) -> Option<Failure> {
    let lower = line.to_lowercase();
    let has = |pattern: &str| lower.contains(pattern);
    let result =
        if has("youtube account cookies are no longer valid") || has("cookies have expired") {
            (
                FailureKind::Auth,
                "YouTube 登录已失效，请重新导出 Cookies。",
            )
        } else if has("http error 429") || has("too many requests") || has("not a bot") {
            (
                FailureKind::RateLimited,
                "YouTube 暂时限制了请求或要求人工验证。",
            )
        } else if !lower.starts_with("error:") {
            return None;
        } else if [
            "members only",
            "members-only",
            "members on level",
            "join this channel",
            "private video",
            "video is private",
            "removed",
            "recording is not available",
            "drm protected",
            "has not made this video available",
        ]
        .iter()
        .any(|pattern| has(pattern))
        {
            (
                FailureKind::Unavailable,
                "视频受会员等级或访问权限限制，或当前无法播放。",
            )
        } else if [
            "sign in",
            "log in",
            "age verification",
            "invalid cookie",
            "does not look like a netscape",
        ]
        .iter()
        .any(|pattern| has(pattern))
        {
            (FailureKind::Auth, "YouTube 要求重新登录或完成年龄验证。")
        } else if [
            "no space left",
            "disk full",
            "not enough space",
            "no space",
            "winerror 112",
        ]
        .iter()
        .any(|pattern| has(pattern))
        {
            (FailureKind::Other, "磁盘空间不足，无法保存视频。")
        } else if [
            "http error",
            "timed out",
            "timeout",
            "unable to download webpage",
            "connection",
            "temporarily",
            "network",
            "giving up after",
            "unable to download video data",
        ]
        .iter()
        .any(|pattern| has(pattern))
        {
            (FailureKind::Transient, "视频请求或传输失败，可稍后重试。")
        } else if has("video unavailable") || has("not available") {
            (FailureKind::Unavailable, "视频当前无法播放。")
        } else {
            return None;
        };
    Some(Failure::new(result.0, result.1))
}

struct Limits {
    total: Option<Duration>,
    idle: Duration,
}

impl Limits {
    fn total(seconds: u64) -> Self {
        let limit = Duration::from_secs(seconds);
        Self {
            total: Some(limit),
            idle: limit,
        }
    }
}

fn native_command(program: &Path) -> Command {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn start_reader(
    pipe: impl Read + Send + 'static,
    stderr: bool,
    tx: mpsc::SyncSender<(bool, String)>,
) {
    thread::spawn(move || {
        let mut reader = BufReader::new(pipe);
        let mut data = Vec::new();
        loop {
            data.clear();
            match reader.read_until(b'\n', &mut data) {
                Ok(0) | Err(_) => return,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&data)
                        .trim_end_matches(['\r', '\n'])
                        .to_owned();
                    if tx.send((stderr, line)).is_err() {
                        return;
                    }
                }
            }
        }
    });
}

fn run(
    mut command: Command,
    cancel: &AtomicBool,
    limits: Limits,
    mut on_line: impl FnMut(bool, &str) -> Result<bool, Failure>,
) -> Result<(), Failure> {
    let cancelled = || Failure::new(FailureKind::Cancelled, "本次任务已暂停。");
    if cancel.load(Ordering::Relaxed) {
        return Err(cancelled());
    }
    let child = command.spawn().map_err(|error| {
        let kind = if error.kind() == std::io::ErrorKind::NotFound {
            FailureKind::MissingTools
        } else {
            FailureKind::Other
        };
        Failure::new(kind, "无法启动本地下载或校验工具。")
    })?;
    let mut process = ManagedChild::new(child)?;
    let (send, receive) = mpsc::sync_channel(64);
    if let Some(stdout) = process.child.stdout.take() {
        start_reader(stdout, false, send.clone());
    }
    if let Some(stderr) = process.child.stderr.take() {
        start_reader(stderr, true, send);
    }

    let started = Instant::now();
    let mut last_activity = started;
    let mut disconnected = false;
    let mut error_hint = None;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        if limits.total.is_some_and(|total| started.elapsed() >= total)
            || last_activity.elapsed() >= limits.idle
        {
            return Err(Failure::new(
                FailureKind::Transient,
                "工具暂时没有进展，已停止本次操作。",
            ));
        }

        if !disconnected {
            match receive.recv_timeout(Duration::from_millis(150)) {
                Ok((stderr, line)) => {
                    if stderr {
                        if let Some(hint) = classify_line(&line) {
                            if matches!(hint.kind, FailureKind::Auth | FailureKind::RateLimited) {
                                return Err(hint);
                            }
                            error_hint = Some(hint);
                        }
                    }
                    if on_line(stderr, &line)? {
                        last_activity = Instant::now();
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => disconnected = true,
            }
        }
        if disconnected {
            if let Some(status) = process
                .child
                .try_wait()
                .map_err(|_| Failure::new(FailureKind::Other, "无法取得工具运行结果。"))?
            {
                return if status.success() {
                    Ok(())
                } else {
                    Err(error_hint.unwrap_or_else(|| {
                        Failure::new(FailureKind::Other, "下载或校验工具返回错误。")
                    }))
                };
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

struct ManagedChild {
    child: Child,
    #[cfg(windows)]
    job: windows_job::Job,
}

impl ManagedChild {
    fn new(mut child: Child) -> Result<Self, Failure> {
        #[cfg(windows)]
        {
            let Some(job) = windows_job::Job::for_child(&child) else {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Failure::new(
                    FailureKind::Other,
                    "无法安全管理下载工具的子进程。",
                ));
            };
            Ok(Self { child, job })
        }
        #[cfg(not(windows))]
        {
            Ok(Self { child })
        }
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        #[cfg(windows)]
        self.job.terminate();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(windows)]
mod windows_job {
    use std::{ffi::c_void, mem::size_of, os::windows::io::AsRawHandle, process::Child, ptr::null};

    type Handle = *mut c_void;

    const EXTENDED_LIMIT_INFORMATION: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    // Win32 JOBOBJECT_BASIC_LIMIT_INFORMATION and JOBOBJECT_EXTENDED_LIMIT_INFORMATION.
    // io_counters contains the six consecutive ULONGLONG fields of IO_COUNTERS.
    #[derive(Default)]
    #[repr(C)]
    struct BasicLimits {
        process_user_time: i64,
        job_user_time: i64,
        flags: u32,
        min_working_set: usize,
        max_working_set: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[derive(Default)]
    #[repr(C)]
    struct ExtendedLimits {
        basic: BasicLimits,
        io_counters: [u64; 6],
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            info_class: i32,
            info: *const c_void,
            bytes: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, code: u32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    pub struct Job(Handle);

    impl Job {
        pub fn for_child(child: &Child) -> Option<Self> {
            // An unnamed job keeps the downloader and any ffmpeg children in one tree.
            let handle = unsafe { CreateJobObjectW(null(), null()) };
            if handle.is_null() {
                return None;
            }
            let job = Self(handle);
            let mut limits = ExtendedLimits::default();
            limits.basic.flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if unsafe {
                SetInformationJobObject(
                    job.0,
                    EXTENDED_LIMIT_INFORMATION,
                    (&limits as *const ExtendedLimits).cast(),
                    size_of::<ExtendedLimits>() as u32,
                )
            } == 0
            {
                return None;
            }
            if unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) } == 0 {
                return None;
            }
            Some(job)
        }

        pub fn terminate(&self) {
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_authentication_and_item_errors_separately() {
        assert_eq!(
            classify_line(
                "WARNING: [youtube] The provided YouTube account cookies are no longer valid."
            )
            .unwrap()
            .kind,
            FailureKind::Auth
        );
        assert_eq!(
            classify_line("ERROR: This item is available to this channel's members only. This video is age-restricted.")
                .unwrap().kind,
            FailureKind::Unavailable
        );
        assert_eq!(
            classify_line("ERROR: Sign in to confirm your age.")
                .unwrap()
                .kind,
            FailureKind::Auth
        );
        assert_eq!(
            classify_line("ERROR: unable to download video data: HTTP Error 403: Forbidden")
                .unwrap()
                .kind,
            FailureKind::Transient
        );
        assert_eq!(
            classify_line("ERROR: Sign in to confirm you’re not a bot.")
                .unwrap()
                .kind,
            FailureKind::RateLimited
        );
        assert!(classify_line(
            "WARNING: [youtube] Some formats have been skipped as they are DRM protected."
        )
        .is_none());
    }

    #[test]
    fn parses_structured_playlist_records_without_reinterpreting_titles() {
        let line = r#"{"id":"TESTVIDEO01","title":"夜晚 | 一集\n下一行","playlist_index":47}"#;
        let video = parse_entry(line, 1).unwrap().unwrap();
        assert_eq!(video.index, 47);
        assert_eq!(video.title, "夜晚 | 一集\n下一行");
        let missing_title = r#"{"id":"6RMppSQkXV4","playlist_index":43}"#;
        assert_eq!(parse_entry(missing_title, 1).unwrap().unwrap().index, 43);
        assert!(parse_entry(r#"{"id":"../../escape"}"#, 1)
            .unwrap()
            .is_none());
        assert!(parse_entry("not-json", 1).is_err());

        // Live status filtering and members-only extraction.
        for status in ["is_upcoming", "is_live", "post_live"] {
            let entry = format!(r#"{{"id":"TESTVIDEO01","title":"live","live_status":"{status}"}}"#);
            assert!(parse_entry(&entry, 1).unwrap().is_none());
        }
        let replay = r#"{"id":"TESTVIDEO01","title":"replay","live_status":"was_live","availability":"subscriber_only","channel_id":"UCsampleChannelId0000001"}"#;
        let parsed = parse_entry_full(replay, 1).unwrap().unwrap();
        assert!(parsed.video.members_only);
        assert_eq!(parsed.channel_id.as_deref(), Some("UCsampleChannelId0000001"));
    }

    #[test]
    fn recognizes_same_video_partial_names_across_playlist_edits() {
        let id = "TESTVIDEO01";
        assert_eq!(
            partial_stem("003 - 旧标题 100% [TESTVIDEO01].f399.mp4.part", id),
            Some("003 - 旧标题 100% [TESTVIDEO01]")
        );
        assert!(partial_stem("003 - 标题 [TESTVIDEO01].mkv", id).is_none());
        assert!(partial_stem("003 - 标题 [6RMppSQkXV4].f399.mp4.part", id).is_none());
    }

    #[test]
    fn clamps_progress_and_handles_unknown_total() {
        assert_eq!(
            parse_progress("50|100|downloading").unwrap().1.percent,
            Some(50.0)
        );
        assert_eq!(
            parse_progress("110|100|downloading").unwrap().1.percent,
            Some(100.0)
        );
        assert_eq!(parse_progress("5|NA|downloading").unwrap().1.percent, None);
        assert!(parse_progress("unrelated").is_none());
    }

    #[test]
    fn quarantines_invalid_file_without_overwriting_previous_diagnostics() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("playlist-monitor-quarantine-{unique}"));
        fs::create_dir(&dir).unwrap();
        let source = dir.join("047 - test [TESTVIDEO01].mkv");
        let prior = source.with_extension("mkv.invalid");
        let quarantined = source.with_extension("mkv.1.invalid");
        fs::write(&source, "invalid").unwrap();
        fs::write(&prior, "prior").unwrap();

        quarantine(&source).unwrap();
        assert!(!source.exists());
        assert_eq!(fs::read_to_string(&prior).unwrap(), "prior");
        assert_eq!(fs::read_to_string(&quarantined).unwrap(), "invalid");

        fs::remove_file(prior).unwrap();
        fs::remove_file(quarantined).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn closing_job_handle_stops_the_assigned_process() {
        let windows = PathBuf::from(std::env::var_os("WINDIR").unwrap());
        let mut child = native_command(&windows.join("System32\\PING.EXE"))
            .args(["-n", "10", "127.0.0.1"])
            .spawn()
            .unwrap();
        let job = windows_job::Job::for_child(&child).unwrap();
        assert!(child.try_wait().unwrap().is_none());
        drop(job);
        let wait = Instant::now();
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if wait.elapsed() >= Duration::from_secs(2) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("job close did not terminate the assigned child");
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}
