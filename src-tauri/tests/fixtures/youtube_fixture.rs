use std::{env, fs, path::Path};

fn main() {
    let args: Vec<String> = env::args().collect();
    let exe = env::current_exe().unwrap();
    if exe.file_stem().unwrap() == "ffprobe" {
        println!(
            r#"{{"streams":[{{"codec_type":"video"}},{{"codec_type":"audio"}}],"format":{{"duration":"1.0"}}}}"#
        );
        return;
    }
    if args.iter().any(|arg| arg == "--flat-playlist") {
        let target = args.last().map(String::as_str).unwrap_or("");
        if target.contains("/@fixturechannel/videos") {
            println!(r#"MONITOR_ENTRY:{{"id":"chvid000001","title":"专题教程：第一期","playlist_index":1,"live_status":"not_live","availability":"public","channel_id":"UCfixtureChan0000000001"}}"#);
            println!(r#"MONITOR_ENTRY:{{"id":"chvid000002","title":"普通日常直播","playlist_index":2,"live_status":"not_live","availability":"public","channel_id":"UCfixtureChan0000000001"}}"#);
            println!(r#"MONITOR_ENTRY:{{"id":"chvid000003","title":"12月 预告 专题教程","playlist_index":3,"live_status":"not_live","availability":"public","channel_id":"UCfixtureChan0000000001"}}"#);
            println!(r#"MONITOR_ENTRY:{{"id":"fixture0002","title":"专题教程 已有成品","playlist_index":4,"live_status":"not_live","availability":"public","channel_id":"UCfixtureChan0000000001"}}"#);
            return;
        }
        if target.contains("/@fixturechannel/streams") {
            println!(r#"MONITOR_ENTRY:{{"id":"chstrm00001","title":"专题教程 即将开播","playlist_index":1,"live_status":"is_upcoming","availability":"public","channel_id":"UCfixtureChan0000000001"}}"#);
            println!(r#"MONITOR_ENTRY:{{"id":"chstrm00002","title":"深夜访谈专题教程回放","playlist_index":2,"live_status":"was_live","availability":"public","channel_id":"UCfixtureChan0000000001"}}"#);
            return;
        }
        if target.contains("list=UUMOfixtureChan0000000001") {
            println!(r#"MONITOR_ENTRY:{{"id":"chmem000001","title":"会员专享专题教程","playlist_index":1,"live_status":"was_live","availability":"subscriber_only","channel_id":"UCfixtureChan0000000001"}}"#);
            return;
        }
        println!(r#"MONITOR_ENTRY:{{"id":"fixture0001","title":"历史视频","playlist_index":1}}"#);
        if exe.with_file_name("has-update").is_file() {
            println!(
                r#"MONITOR_ENTRY:{{"id":"fixture0002","title":"新增视频","playlist_index":2}}"#
            );
        }
        return;
    }
    if args.iter().any(|arg| arg == "--simulate") {
        let cookie = fs::read_to_string(after(&args, "--cookies")).unwrap_or_default();
        if cookie.contains("fixture-probe-expired") {
            eprintln!("ERROR: Sign in to confirm you’re not a bot. The provided YouTube account cookies are no longer valid.");
            std::process::exit(1);
        }
        println!("MONITOR_FORMAT:137+251");
        return;
    }
    let cookie = fs::read_to_string(after(&args, "--cookies")).unwrap();
    if cookie.contains("expires-during-download") {
        eprintln!("WARNING: The provided YouTube account cookies are no longer valid.");
        std::process::exit(1);
    }
    let output_template = args
        .iter()
        .find_map(|arg| arg.strip_prefix("--output="))
        .unwrap_or("");
    let video_url = args.last().map(String::as_str).unwrap_or("");
    let vid = video_url.rsplit('=').next().unwrap_or("fixture0002");
    let filename = if output_template.contains("upload_date") {
        format!("20261220 - 标题 [{vid}].mkv")
    } else if vid == "fixture0002" {
        "002 - 新增视频 [fixture0002].mkv".to_owned()
    } else {
        format!("001 - 视频 [{vid}].mkv")
    };
    let path = Path::new(after(&args, "--paths")).join(filename);
    fs::write(&path, "test media").unwrap();
    println!("MONITOR_PROGRESS:10|10|finished");
    eprintln!("fixture produced media");
    let json_path = path.to_str().unwrap().replace('\\', "\\\\");
    println!("MONITOR_FILE:\"{json_path}\"");
}

fn after<'a>(args: &'a [String], option: &str) -> &'a str {
    let index = args.iter().position(|arg| arg == option).unwrap();
    &args[index + 1]
}
