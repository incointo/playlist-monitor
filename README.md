# 播放列表监控

Windows 桌面应用。管理多个 YouTube 播放列表，定期检测更新，按集选择下载和整理成品。

## 使用

1. 运行发布目录中的 `播放列表监控.exe`。初次打开会预填播放列表、验证视频和工作目录。升级时应用自动备份原来的 `monitor.json` 到 `monitor.json.v1.bak`，再迁移列表、队列和可识别的成品路径。
2. 在「监控列表」选择或新增播放列表或频道主页。支持粘贴播放列表链接（`/playlist?list=...`）以及频道主页或分类链接（`/@handle`、`/@handle/videos`、`/@handle/streams`、`/channel/UC...`）。监控频道时可勾选抓取分类（视频 / 直播 / 会员专享 `UUMO`）、设置标题包含/排除关键词（逗号分隔）及每次抓取上限（默认 100），应用会自动跳过未开播预约与正在直播，并按视频 ID 与已有监控跨列表去重。所有监控（播放列表和频道）的下载文件名默认按发布日期命名（`YYYYMMDD - 标题 [视频ID].mkv`），无日期信息时省略日期前缀，仍以 `[视频ID].mkv` 结尾以便识别。可编辑设置、开启或暂停监控，也可归档及恢复列表。归档列表仍可查看和整理已下载文件。
3. 推荐启用配套 Edge 扩展自动同步 Cookies：应用启动时会自动将扩展与纯 Rust 本地桥接部署到 `%LOCALAPPDATA%/local.playlistmonitor/` 并注册到 Edge（用户级 HKCU，无需管理员权限）。在 Edge 打开 `edge://extensions`，开启「开发人员模式」，点击「加载解压缩的扩展」并选择界面「Edge 扩展」弹窗显示的扩展目录。启用后，打开软件检测到登录失效或下载途中失效时会自动同步，必要时会在后台静默刷新 YouTube 标签页。也可随时点击「导入 Cookies TXT」手动导入 Netscape TXT。
4. 点击「立即检查」读取列表，或点击「启动监控」定期检查。默认间隔为 30 分钟。新列表默认「仅检测」。选择「自动下载新增」后，首次通过登录验证的检查建立基线，之后发现的新增视频会自动入队。
5. 在视频列表筛选并勾选集数，点击「下载所选」确认本批目录。也可使用「补下往期」和「重试失败」。暂停定时监控后仍可手动下载。登录失效时任务和目录会保留，重新导入 TXT 并验证后继续。
6. 关闭窗口后，应用继续在系统托盘运行。点击托盘图标可恢复窗口。通过托盘菜单退出时，待下载任务保存在本机。

发现新增、登录失效、限流或一轮下载结束等提醒会显示在任务状态区。窗口收起或最小化时，由 Windows 通知区域提供提醒。

## 下载位置和文件整理

工作目录默认是桌面的 `PlaylistMonitor`，工具位于其中的 `tools` 目录。每个列表可单独设置默认下载目录。未设置时使用工作目录下的 `videos/<播放列表ID>`。视频为 MKV 格式，最高 1080p，默认命名为 `YYYYMMDD - 标题 [视频ID].mkv`。

已下载的视频行可查看实际路径。在详情中点击「打开所在位置」会在资源管理器选中成品。单集可在详情中移动，批量整理可通过「已下载」筛选并勾选。移动前可查看容量和同名冲突，移动成功后应用会更新记录。外部手动移动文件后，可用「重新关联」登记新路径。

使用其他播放列表时，设置一个该账号确实能播放、且需要登录才能访问的 YouTube 单集链接作为验证视频。应用以该样本的访问结果判断登录状态。不同频道或等级的视频仍可能有单独的访问要求。

队列、设置、通知记录和筛选后的 Cookies 保存在当前用户的应用数据目录 `%LOCALAPPDATA%/local.playlistmonitor` 中。其中 Cookies TXT 是登录凭据。

## 从源码构建

在项目文件夹运行以下命令。Windows 需要 MSVC C++ 构建工具和 WebView2。

```powershell
npm.cmd ci
node --test edge-extension/cookie-utils.test.mjs
npm.cmd run build
cargo build --manifest-path src-tauri/Cargo.toml --bin playlist-monitor-edge-host
cargo test --manifest-path src-tauri/Cargo.toml
cargo build --release --manifest-path src-tauri/Cargo.toml --bin playlist-monitor-edge-host
npm.cmd run tauri -- build --no-bundle
```

发布程序由 Tauri 构建到 `src-tauri/target/release/playlist-monitor.exe`，配套本地桥接构建到 `src-tauri/target/release/playlist-monitor-edge-host.exe`（应放在主程序同目录下以便自动部署）。
