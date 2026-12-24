use super::*;
use crate::downloader::Video;
use crate::storage::DEFAULT_PLAYLIST_ID;

#[test]
fn notifications_are_visible_inline_and_remain_in_the_event_log() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("monitor.json");
    let store = Store::load(&path, Settings::new(folder.path())).unwrap();
    let runtime = Runtime {
        session: Mutex::new(Session::new(store, CookieState::Unchecked)),
        cancel: AtomicBool::new(false),
        app_data_dir: folder.path().to_owned(),
        bridge_dir: edge_bridge::bridge_dir(folder.path()),
        store_path: path,
        cookie_path: folder.path().join("test-cookies.txt"),
        events_path: folder.path().join("events.log"),
        desktop_notices: None,
    };
    let message = "发现 1 个新增视频。";
    runtime.notice(DEFAULT_PLAYLIST_ID, message, true);
    runtime.notice(DEFAULT_PLAYLIST_ID, message, true);
    let mut session = runtime.lock();
    assert_eq!(
        session
            .snapshot(Some(DEFAULT_PLAYLIST_ID))
            .notice
            .as_deref(),
        Some(message)
    );
    session.activity(DEFAULT_PLAYLIST_ID).status = message.into();
    assert!(session.snapshot(Some(DEFAULT_PLAYLIST_ID)).notice.is_none());
    let log = fs::read_to_string(&runtime.events_path).unwrap();
    assert_eq!(log.lines().count(), 1);
    assert!(log.contains(message));
}

#[test]
fn manual_queue_keeps_destination_after_monitoring_is_paused() {
    let folder = tempfile::tempdir().unwrap();
    let mut store = Store::load(
        &folder.path().join("monitor.json"),
        Settings::new(folder.path()),
    )
    .unwrap();
    let playlist = find_playlist_mut(&mut store, DEFAULT_PLAYLIST_ID).unwrap();
    playlist.reconcile(
        vec![
            Video {
                id: "fixture0001".into(),
                title: "第一集".into(),
                index: 1,
                members_only: false,
            },
            Video {
                id: "fixture0002".into(),
                title: "第二集".into(),
                index: 2,
                members_only: false,
            },
        ],
        &Default::default(),
    );
    let destination = folder.path().join("selected");
    fs::create_dir(&destination).unwrap();
    playlist
        .enqueue_selected(&["fixture0002".into()], Some(&destination))
        .unwrap();

    let pending = pending_items(playlist, false);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, "fixture0002");
    assert_eq!(
        pending[0].target_dir.as_deref(),
        Some(destination.as_path())
    );
    playlist.archived = true;
    assert!(pending_items(playlist, false).is_empty());
}

#[cfg(windows)]
#[test]
fn recovers_same_volume_move_and_updates_every_reference() {
    let folder = tempfile::tempdir().unwrap();
    let output = folder.path().join("archive");
    fs::create_dir(&output).unwrap();
    let source = folder.path().join("一, A [fixture0002].mkv");
    fs::write(&source, b"recorded video").unwrap();
    let path = folder.path().join("monitor.json");
    let settings = Settings::new(folder.path());
    let mut store = Store::load(&path, settings.clone()).unwrap();
    let list = &mut store.playlists[0];
    list.reconcile(
        vec![Video {
            id: "fixture0002".into(),
            title: "影片".into(),
            index: 2,
            members_only: false,
        }],
        &scan_existing(folder.path()).unwrap(),
    );
    let mut second = list.clone();
    second.settings.playlist_url = "https://www.youtube.com/playlist?list=PLfixtureTwo".into();
    second.archived = true;
    store.playlists.push(second);

    let mut journal = prepare_move(&source, &output).unwrap();
    journal.references = vec![source.clone()];
    store.pending_move = Some(journal.clone());
    store.save(&path).unwrap();
    publish_move(&journal, |_| {}).unwrap();

    let mut restarted = Store::load(&path, settings).unwrap();
    assert!(recover_move(&mut restarted, &path).unwrap().is_some());
    assert!(restarted.pending_move.is_none());
    assert!(!source.exists());
    for list in restarted.playlists {
        let item = &list.items[0];
        assert_eq!(
            item.file_path.as_ref().unwrap().parent(),
            Some(output.as_path())
        );
        assert_eq!(item.file_status(), FileStatus::Available);
    }
}

#[cfg(windows)]
#[test]
fn new_video_waits_for_login_then_downloads_after_cookie_import() {
    let folder = tempfile::tempdir().unwrap();
    let workspace = folder.path();
    let tools_dir = workspace.join("tools");
    fs::create_dir(&tools_dir).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/youtube_fixture.rs");
    let status = Command::new("rustc")
        .arg(fixture)
        .arg("-o")
        .arg(tools_dir.join("yt-dlp.exe"))
        .status()
        .unwrap();
    assert!(status.success());
    for exe in ["ffprobe.exe", "ffmpeg.exe", "deno.exe"] {
        fs::copy(tools_dir.join("yt-dlp.exe"), tools_dir.join(exe)).unwrap();
    }

    let mut settings = Settings::new(workspace);
    settings.auto_download = true;
    let store_path = workspace.join("monitor.json");
    let mut store = Store::load(&store_path, settings.clone()).unwrap();
    let list = find_playlist_mut(&mut store, settings.playlist_id()).unwrap();
    list.monitoring = true;
    list.settings = settings.clone();
    let runtime = Runtime {
        session: Mutex::new(Session::new(store, CookieState::Unchecked)),
        cancel: AtomicBool::new(false),
        app_data_dir: workspace.to_owned(),
        bridge_dir: edge_bridge::bridge_dir(workspace),
        store_path,
        cookie_path: workspace.join("youtube.cookies.txt"),
        events_path: workspace.join("events.log"),
        desktop_notices: None,
    };
    let import_source = workspace.join("export.txt");
    let import = |value| {
        fs::write(
                &import_source,
                format!("# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tSID\t{value}\n.example.com\tTRUE\t/\tTRUE\t0\tother\tfake\n"),
            ).unwrap();
        assert_eq!(
            import_cookie_file(&import_source, &runtime.cookie_path).unwrap(),
            1
        );
    };
    import("valid");
    run_cycle(&runtime, &settings, true).unwrap();
    assert_eq!(runtime.lock().store.playlists[0].items.len(), 1);
    assert_eq!(
        runtime.lock().store.playlists[0].items[0].state,
        ItemState::Known
    );

    fs::write(tools_dir.join("has-update"), "").unwrap();
    import("expires-during-download");
    run_cycle(&runtime, &settings, true).unwrap();
    assert!(runtime.lock().activity(settings.playlist_id()).cookie == CookieState::Expired);
    let state = Store::load(&runtime.store_path, settings.clone()).unwrap();
    assert_eq!(state.playlists[0].items[1].state, ItemState::Queued);
    assert!(scan_existing(&settings.output_dir()).unwrap().is_empty());

    import("valid");
    run_cycle(&runtime, &settings, true).unwrap();
    let state = Store::load(&runtime.store_path, settings.clone()).unwrap();
    assert_eq!(state.playlists[0].items[0].state, ItemState::Known);
    assert_eq!(state.playlists[0].items[1].state, ItemState::Completed);
    let playlist_file = state.playlists[0].items[1].file_path.as_ref().unwrap();
    assert!(
        playlist_file
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("20261220 - "),
        "expected date prefix for playlist download: {}",
        playlist_file.display()
    );
    assert!(scan_existing(&settings.output_dir())
        .unwrap()
        .contains_key("fixture0002"));
    run_cycle(&runtime, &settings, true).unwrap();
    assert_eq!(runtime.lock().snapshot(None).counts.completed, 1);
    let destination = folder.path().join("moved");
    fs::create_dir(&destination).unwrap();
    let results = move_selected(
        &runtime,
        settings.playlist_id(),
        &["fixture0002".into()],
        &destination,
    )
    .unwrap();
    assert_eq!(results[0].status, "moved", "{}", results[0].message);
    run_cycle(&runtime, &settings, true).unwrap();
    let store = Store::load(&runtime.store_path, settings.clone()).unwrap();
    let moved = store.playlists[0].items[1].file_path.as_ref().unwrap();
    assert_eq!(path_key(moved.parent().unwrap()), path_key(&destination));
    assert_eq!(fs::read(moved).unwrap(), b"test media");
    assert!(scan_existing(&settings.output_dir()).unwrap().is_empty());

    let selected = folder.path().join("batch");
    fs::create_dir(&selected).unwrap();
    fs::remove_file(moved).unwrap();
    runtime
        .update_store(&mut runtime.lock(), |store| {
            let list = find_playlist_mut(store, settings.playlist_id())?;
            list.monitoring = false;
            assert_eq!(
                list.enqueue_selected(&["fixture0002".into()], Some(&selected))?,
                1
            );
            Ok(())
        })
        .unwrap();
    run_cycle(&runtime, &settings, false).unwrap();
    let state = Store::load(&runtime.store_path, settings.clone()).unwrap();
    let list = &state.playlists[0];
    assert!(!list.monitoring);
    assert_eq!(list.items[0].state, ItemState::Known);
    let saved = list.items[1].file_path.as_ref().unwrap();
    assert_eq!(path_key(saved.parent().unwrap()), path_key(&selected));
    assert_eq!(fs::read(saved).unwrap(), b"test media");
}

#[cfg(windows)]
fn build_fixture_tools(workspace: &Path) {
    let tools_dir = workspace.join("tools");
    fs::create_dir_all(&tools_dir).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/youtube_fixture.rs");
    let status = Command::new("rustc")
        .arg(fixture)
        .arg("-o")
        .arg(tools_dir.join("yt-dlp.exe"))
        .status()
        .unwrap();
    assert!(status.success());
    for exe in ["ffprobe.exe", "ffmpeg.exe", "deno.exe"] {
        fs::copy(tools_dir.join("yt-dlp.exe"), tools_dir.join(exe)).unwrap();
    }
}

#[cfg(windows)]
fn test_cookie(value: &str) -> BridgeCookie {
    BridgeCookie {
        domain: ".youtube.com".into(),
        host_only: false,
        path: "/".into(),
        secure: true,
        http_only: true,
        session: false,
        expiration_date: Some(edge_bridge::now_secs() + 3600),
        name: "SID".into(),
        value: value.into(),
    }
}

#[cfg(windows)]
fn spawn_fake_extension_host(bridge_dir: &Path, stage1_value: &str, stage2_value: Option<&str>) -> std::thread::JoinHandle<Vec<bool>> {
    use std::io::BufReader;
    use std::process::Stdio;
    let host_bin = std::env::var_os("CARGO_BIN_EXE_playlist-monitor-edge-host")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("debug")
                .join(edge_bridge::HOST_EXE_NAME)
        });
    assert!(host_bin.is_file(), "missing debug edge host at {}", host_bin.display());
    fs::create_dir_all(bridge_dir).unwrap();
    let mut child = Command::new(host_bin)
        .env("PLAYLIST_MONITOR_BRIDGE_DIR", bridge_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let stage1 = stage1_value.to_owned();
    let stage2 = stage2_value.map(str::to_owned);
    let expected = if stage2.is_some() { 2 } else { 1 };

    std::thread::spawn(move || {
        edge_bridge::write_native_message(&mut stdin, br#"{"type":"hello","version":"1.0.0"}"#)
            .unwrap();
        let mut seen = Vec::new();
        while seen.len() < expected {
            let Some(bytes) = edge_bridge::read_native_message(&mut stdout).unwrap() else {
                break;
            };
            let msg: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if msg["type"] != "sync_cookies" {
                continue;
            }
            let id = msg["id"].as_str().unwrap();
            let refresh_page = msg["refreshPage"].as_bool().unwrap_or(false);
            seen.push(refresh_page);
            let value = if refresh_page {
                stage2.as_deref().unwrap_or(&stage1)
            } else {
                &stage1
            };
            let reply = serde_json::json!({
                "type": "result",
                "id": id,
                "ok": true,
                "refreshed": refresh_page,
                "version": "1.0.0",
                "cookies": [test_cookie(value)],
            });
            edge_bridge::write_native_message(&mut stdin, &serde_json::to_vec(&reply).unwrap())
                .unwrap();
        }
        drop(stdin);
        let _ = child.wait();
        seen
    })
}

#[cfg(windows)]
#[test]
fn edge_host_stage1_auto_recovers_expired_cookies_and_downloads() {
    let folder = tempfile::tempdir().unwrap();
    let workspace = folder.path();
    build_fixture_tools(workspace);

    let mut settings = Settings::new(workspace);
    settings.auto_download = true;
    let store_path = workspace.join("monitor.json");
    let mut store = Store::load(&store_path, settings.clone()).unwrap();
    store.playlists[0].reconcile(
        vec![Video {
            id: "fixture0002".into(),
            title: "待下载测试集".into(),
            index: 1,
            members_only: false,
        }],
        &Default::default(),
    );
    store.playlists[0]
        .enqueue_selected(&["fixture0002".into()], None)
        .unwrap();
    let bridge_dir = edge_bridge::bridge_dir(workspace);
    let runtime = Runtime {
        session: Mutex::new(Session::new(store, CookieState::Unchecked)),
        cancel: AtomicBool::new(false),
        app_data_dir: workspace.to_owned(),
        bridge_dir: bridge_dir.clone(),
        store_path,
        cookie_path: workspace.join("youtube.cookies.txt"),
        events_path: workspace.join("events.log"),
        desktop_notices: None,
    };
    fs::write(
        &runtime.cookie_path,
        "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tSID\tfixture-probe-expired\n",
    )
    .unwrap();

    let host_thread = spawn_fake_extension_host(&bridge_dir, "valid", None);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !edge_bridge::is_connected(&bridge_dir, now()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(edge_bridge::is_connected(&bridge_dir, now()));

    run_cycle_mode(&runtime, &settings, CycleMode::DownloadOnly).unwrap();
    let calls = host_thread.join().unwrap();
    assert_eq!(calls, vec![false]);
    assert_eq!(runtime.lock().activity(settings.playlist_id()).cookie, CookieState::Valid);
    assert_eq!(runtime.lock().store.playlists[0].items[0].state, ItemState::Completed);

    // Ensure transient request/result files are deleted.
    let files: Vec<_> = fs::read_dir(&bridge_dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files, vec!["state.json"]);
}

#[cfg(windows)]
#[test]
fn edge_host_stage2_refreshes_youtube_session_when_stage1_still_expired() {
    let folder = tempfile::tempdir().unwrap();
    let workspace = folder.path();
    build_fixture_tools(workspace);

    let settings = Settings::new(workspace);
    let store_path = workspace.join("monitor.json");
    let store = Store::load(&store_path, settings.clone()).unwrap();
    let bridge_dir = edge_bridge::bridge_dir(workspace);
    let runtime = Runtime {
        session: Mutex::new(Session::new(store, CookieState::Unchecked)),
        cancel: AtomicBool::new(false),
        app_data_dir: workspace.to_owned(),
        bridge_dir: bridge_dir.clone(),
        store_path,
        cookie_path: workspace.join("youtube.cookies.txt"),
        events_path: workspace.join("events.log"),
        desktop_notices: None,
    };

    let host_thread = spawn_fake_extension_host(&bridge_dir, "fixture-probe-expired", Some("valid"));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !edge_bridge::is_connected(&bridge_dir, now()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(edge_bridge::is_connected(&bridge_dir, now()));

    // Missing cookie + paused monitoring startup ProbeOnly triggers Stage 1 -> Stage 2.
    let message = run_cycle_mode(&runtime, &settings, CycleMode::ProbeOnly).unwrap();
    let calls = host_thread.join().unwrap();
    assert_eq!(calls, vec![false, true]);
    assert_eq!(runtime.lock().activity(settings.playlist_id()).cookie, CookieState::Valid);
    assert!(message.contains("验证通过"));
}

#[test]
fn failed_edge_sync_sets_cooldown_and_startup_probe_targets_paused_playlist() {
    let folder = tempfile::tempdir().unwrap();
    let workspace = folder.path();
    let store_path = workspace.join("monitor.json");
    let store = Store::load(&store_path, Settings::new(workspace)).unwrap();
    let session = Session::new(store, CookieState::Unchecked);
    assert_eq!(session.startup_probe.as_deref(), Some(DEFAULT_PLAYLIST_ID));

    let bridge_dir = edge_bridge::bridge_dir(workspace);
    edge_bridge::write_json_atomic(
        &edge_bridge::state_path(&bridge_dir),
        &edge_bridge::BridgeState {
            heartbeat_at: now(),
            connected: true,
            ..Default::default()
        },
    )
    .unwrap();
    let runtime = Runtime {
        session: Mutex::new(session),
        cancel: AtomicBool::new(false),
        app_data_dir: workspace.to_owned(),
        bridge_dir: bridge_dir.clone(),
        store_path,
        cookie_path: workspace.join("youtube.cookies.txt"),
        events_path: workspace.join("events.log"),
        desktop_notices: None,
    };
    let tools = Tools {
        directory: workspace.join("tools"),
    };
    let settings = Settings::new(workspace);

    // Pre-set cooldown so automatic sync is skipped.
    runtime.lock().edge_sync_cooldown_until = now() + 300;
    assert!(try_edge_cookie_sync(&runtime, &settings, &tools, false).is_none());
}

#[test]
fn consume_pushed_cookies_imports_and_schedules_probe() {
    let folder = tempfile::tempdir().unwrap();
    let workspace = folder.path();
    let store_path = workspace.join("monitor.json");
    let store = Store::load(&store_path, Settings::new(workspace)).unwrap();
    let bridge_dir = edge_bridge::bridge_dir(workspace);
    edge_bridge::write_json_atomic(
        &bridge_dir.join("push-1.json"),
        &edge_bridge::BridgePush {
            id: "1".into(),
            cookies: vec![BridgeCookie {
                domain: ".youtube.com".into(),
                host_only: false,
                path: "/".into(),
                secure: true,
                http_only: true,
                session: false,
                expiration_date: Some(now() + 3600),
                name: "SID".into(),
                value: "pushed-synthetic".into(),
            }],
            at: now(),
        },
    )
    .unwrap();
    let runtime = Runtime {
        session: Mutex::new(Session::new(store, CookieState::Expired)),
        cancel: AtomicBool::new(false),
        app_data_dir: workspace.to_owned(),
        bridge_dir: bridge_dir.clone(),
        store_path,
        cookie_path: workspace.join("youtube.cookies.txt"),
        events_path: workspace.join("events.log"),
        desktop_notices: None,
    };

    consume_pushed_cookies(&runtime);
    assert!(runtime.cookie_path.is_file());
    assert_eq!(runtime.lock().activity(DEFAULT_PLAYLIST_ID).cookie, CookieState::Unchecked);
    assert_eq!(runtime.lock().startup_probe.as_deref(), Some(DEFAULT_PLAYLIST_ID));
    assert!(fs::read_dir(&bridge_dir).unwrap().next().is_none());
}

#[cfg(windows)]
#[test]
fn channel_monitor_merges_tabs_filters_keywords_skips_upcoming_and_deduplicates() {
    let folder = tempfile::tempdir().unwrap();
    let workspace = folder.path();
    build_fixture_tools(workspace);

    let store_path = workspace.join("monitor.json");
    let playlist_settings = Settings::new(workspace);
    let mut store = Store::load(&store_path, playlist_settings.clone()).unwrap();

    // Seed an already-downloaded video inside the existing playlist monitor.
    let existing_video_path = workspace.join("existing-playlist-video [fixture0002].mkv");
    fs::write(&existing_video_path, b"existing media").unwrap();
    store.playlists[0].items.push(QueueItem {
        id: "fixture0002".into(),
        title: "已有成品".into(),
        index: 1,
        state: ItemState::Completed,
        reason: None,
        attempts: 0,
        file_path: Some(existing_video_path.clone()),
        target_dir: Some(workspace.to_owned()),
        manual: false,
        members_only: false,
    });

    // Add a channel monitor covering Videos + Streams + Membership with include/exclude filters.
    let mut channel_settings = Settings::new(workspace);
    channel_settings.name = "频道专题".into();
    channel_settings.playlist_url = "https://www.youtube.com/@fixturechannel".into();
    channel_settings.channel_tabs = vec![
        ChannelTab::Videos,
        ChannelTab::Streams,
        ChannelTab::Membership,
    ];
    channel_settings.title_include = vec!["专题教程".into()];
    channel_settings.title_exclude = vec!["预告".into()];
    channel_settings.fetch_limit = Some(50);
    let channel_settings = channel_settings.normalize().unwrap();
    store.playlists.push(Playlist::new(channel_settings.clone()));

    let runtime = Runtime {
        session: Mutex::new(Session::new(store, CookieState::Unchecked)),
        cancel: AtomicBool::new(false),
        app_data_dir: workspace.to_owned(),
        bridge_dir: edge_bridge::bridge_dir(workspace),
        store_path,
        cookie_path: workspace.join("youtube.cookies.txt"),
        events_path: workspace.join("events.log"),
        desktop_notices: None,
    };
    fs::write(
        &runtime.cookie_path,
        "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tSID\tvalid\n",
    )
    .unwrap();

    run_cycle_mode(&runtime, &channel_settings, CycleMode::FullCheck).unwrap();

    let session = runtime.lock();
    let channel = find_playlist(&session.store, channel_settings.playlist_id()).unwrap();
    let ids: Vec<&str> = channel.items.iter().map(|item| item.id.as_str()).collect();
    // Should include: chvid000001 (Videos match), fixture0002 (cross-list dedup),
    // chstrm00002 (Streams replay match), chmem000001 (Membership UUMO match).
    // Should exclude: chvid000002 (missing keyword), chvid000003 (excluded keyword), chstrm00001 (is_upcoming).
    assert_eq!(ids, vec!["chvid000001", "fixture0002", "chstrm00002", "chmem000001"]);

    // Cross-list dedup marks fixture0002 as Completed pointing to the existing playlist file.
    let reused = channel.items.iter().find(|item| item.id == "fixture0002").unwrap();
    assert_eq!(reused.state, ItemState::Completed);
    assert_eq!(reused.file_path.as_deref(), Some(existing_video_path.as_path()));

    // Membership item carries members_only flag.
    let member = channel.items.iter().find(|item| item.id == "chmem000001").unwrap();
    assert!(member.members_only);
    drop(session);

    // Download one channel item and verify filename omits drifting index prefix.
    runtime
        .update_store(&mut runtime.lock(), |store| {
            let list = find_playlist_mut(store, channel_settings.playlist_id())?;
            assert_eq!(list.enqueue_selected(&["chmem000001".into()], None)?, 1);
            Ok(())
        })
        .unwrap();
    run_cycle_mode(&runtime, &channel_settings, CycleMode::DownloadOnly).unwrap();
    let session = runtime.lock();
    let channel = find_playlist(&session.store, channel_settings.playlist_id()).unwrap();
    let saved = channel
        .items
        .iter()
        .find(|item| item.id == "chmem000001")
        .unwrap()
        .file_path
        .as_ref()
        .unwrap();
    let name = saved.file_name().unwrap().to_string_lossy();
    assert!(name.starts_with("20261220 - "), "unexpected date prefix in {name}");
    assert!(name.ends_with("[chmem000001].mkv"), "unexpected filename {name}");
}
