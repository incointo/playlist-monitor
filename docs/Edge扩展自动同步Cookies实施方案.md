# Edge 扩展自动同步 YouTube Cookies 实施方案

本文记录针对 `playlist-monitor`（播放列表监控）接入 Edge 扩展自动同步 YouTube Cookies 的调研结论、技术可行性评估、完整架构设计与验收标准。

## 1. 调研结果

1. **GitHub 公开仓库检查**：检索账号 `incointo` 下的公开仓库（`GFWListManager`、`xiaojian`、`jiaolong-mode-viewer`、`my-opencode-deepseek-config`、`incointo.github.io`、`SuperMap`、`-`），未包含 Gemini 余额 OpenCode 插件仓库。
2. **本地实现定位**：
   - OpenCode 插件：`%USERPROFILE%\.config\opencode\plugins\gemini-balance-local\dist\gui-experimental.cjs`
   - Edge 扩展与 Native Messaging 宿主：`%LOCALAPPDATA%\OpenCode\GeminiBalance\`
     - `edge-extension/manifest.json`（MV3，固定 RSA-2048 SPKI `"key"`，ID 为 `eapabpfjekbeggomkhmmaihbanidmken`）
     - `edge-extension/background.js`（使用 `chrome.runtime.connectNative` 与 `chrome.alarms` 维持长连接和重连）
     - `native/edge-host.json` 与 `native/GeminiBalanceHost.exe`
   - Edge 用户级注册表：`HKCU\Software\Microsoft\Edge\NativeMessagingHosts\com.opencodex.gemini_balance`

该模式采用「Edge MV3 扩展 ↔ Windows Native Messaging（stdio 4 字节小端长度前缀 + JSON）↔ 本地状态/请求目录 ↔ 桌面应用」通信，无需管理员权限、不开放本地 TCP 端口、仅允许指定扩展 ID 通信。

## 2. 技术可行性与安全性评估

**结论：完全可行，且比参考实现更轻量安全。**

| 维度 | 评估 |
| --- | --- |
| Cookies 读取完整性 | Edge MV3 `chrome.cookies.getAll({ domain: "youtube.com" })` 在声明 `cookies` 与 `https://*.youtube.com/*`、`https://youtube.com/*` 权限后，可直接读取 `HttpOnly` 与 `Secure` 登录凭据（如 `LOGIN_INFO`、`HSID`、`SSID`、`SAPISID`、`__Secure-3PSID`、`__Secure-3PSIDTS` 等），完全满足 `yt-dlp` 会员/登录验证需求。 |
| 权限最小化 | 仅申请 `cookies`、`nativeMessaging`、`alarms` 与 YouTube 域名 `host_permissions`，不申请 `<all_urls>`、不读取其他站点 Cookies。 |
| 宿主零依赖 | 参考实现依赖 .NET 运行时；本方案在 `src-tauri` 内新增纯 Rust 二进制 `playlist-monitor-edge-host.exe`（`[[bin]]`），无额外运行时依赖。 |
| Origin 固定 | 为扩展生成独立 RSA-2048 SPKI 公钥 `"key"`，推导固定扩展 ID `bjfcjkhgcbaemipikgppmigkmpmngefm`，宿主清单 `allowed_origins` 仅允许该扩展调用。 |
| 凭据安全 | 仅传递 `youtube.com` 与 `*.youtube.com` 且未过期、无分区键、无控制字符的记录；沿用现有 Netscape 严格校验与原子写入；临时响应/推送文件读取后立即删除，失败或超时也清理，后台定时清扫超过 5 分钟的残留文件；日志与错误消息绝不输出 Cookie 值。 |
| 会话轮换处理 | YouTube 存在 `__Secure-1PSIDTS` / `__Secure-3PSIDTS` 等轮换令牌。采用两段式同步：第一段直接读取（通常 <50ms，不打开标签页）；若验证仍为登录失效，第二段静默创建非激活后台标签打开 `https://www.youtube.com/` 触发会话刷新后关闭标签并重读。 |

## 3. 架构与通信协议

```text
Edge MV3 扩展 (bjfcjkhgcbaemipikgppmigkmpmngefm)
  ↕  Native Messaging (stdio, 4B LE length + JSON)
playlist-monitor-edge-host.exe (纯 Rust, HKCU 注册)
  ↕  %LOCALAPPDATA%\local.playlistmonitor\edge-bridge\
     - state.json      (心跳 heartbeatAt、connected、extensionVersion、lastSyncAt、lastError)
     - request-<id>.json  (App → Host，同步指令与 refreshPage 标志，读取后即删)
     - result-<id>.json   (Host → App，同步结果与 Cookies 数组，读取后即删)
     - push-<id>.json     (Host → App，扩展工具栏主动推送，消费后即删)
playlist-monitor.exe (Tauri 桌面应用)
```

### 协议字段
- 扩展 → 宿主：
  - `{ "type": "hello", "version": "1.0.0" }`
  - `{ "type": "result", "id": "<uuid>", "ok": true, "cookies": [...], "refreshed": false, "version": "1.0.0" }`
  - `{ "type": "result", "id": "<uuid>", "ok": false, "error": "login|timeout|empty|...", "version": "1.0.0" }`
  - `{ "type": "push_cookies", "cookies": [...], "version": "1.0.0" }`
- 宿主 → 扩展：
  - `{ "type": "sync_cookies", "id": "<uuid>", "refreshPage": false }`

### Cookie 对象与 Netscape 格式映射
`CookieRecord` 字段：`domain`、`hostOnly`、`path`、`secure`、`httpOnly`、`session`、`expirationDate`、`name`、`value`。
- `hostOnly == true`：域名前无 `.`，`includeSubdomains` 为 `FALSE`
- `hostOnly == false`：域名前带 `.`，`includeSubdomains` 为 `TRUE`
- `httpOnly == true`：行首添加 `#HttpOnly_`
- `session == true` 或无 `expirationDate`：过期时间写 `0`
- 最终统一通过 `storage::import_cookie_text` 执行与 TXT 导入完全一致的格式校验、域名过滤和原子替换。

## 4. 启动探测、失效自动恢复与冷却策略

1. **启动探测**：
   - 若存在开启定时监控的未归档列表，原有后台调度会立即执行检查并验证 Cookies。
   - 若所有未归档列表均处于暂停监控状态，应用启动时自动安排一次 `ProbeOnly` 启动探测（仅验证登录与必要时自动同步 Cookies，不自动拉取列表或下载未请求的视频）。
2. **两段式自动恢复（`try_edge_cookie_sync`）**：
   - 当探测结果为 `Missing` / `Expired`，或下载途中遇到 `FailureKind::Auth` 时触发：
   - 前置条件：Edge 宿主心跳在 90 秒内活跃（`connected == true`），且未处于失败冷却期（自动触发失败后冷却 300 秒；手动同步/导入 TXT/主动推送会立即清除冷却）。
   - 第一段（快速）：下发 `refreshPage: false`（超时 15s）→ 过滤导入 → 立即用当前列表的验证视频探测；若通过，清空冷却、解除所有列表的 `download_blocked`、记录通知并继续任务。
   - 第二段（静默刷新）：若第一段返回的 Cookies 为空或探测仍报 `FailureKind::Auth`（且未取消），下发 `refreshPage: true`（超时 30s），扩展在后台非激活标签加载 `https://www.youtube.com/`（如重定向至 `https://accounts.google.com/` 直接报 `login`）并在完成后等待 1.5s 再关闭标签并重新读取 Cookies → 导入并重探。
   - 若下载中 `Auth` 恢复成功，自动在当前周期内重试一次 `download_pending`（`retried_auth` 防循环保护）。
3. **手动同步与主动推送**：
   - 点击界面「从 Edge 同步」触发 `ManualEdgeSync`，忽略冷却并强制执行同步与验证。
   - 点击 Edge 扩展图标主动推送 Cookies 到 `push-*.json`，后台 worker 空闲时自动消费并重新验证当前焦点列表。

## 5. 界面与安装部署

1. **Cookies 卡片**：新增 Edge 连接状态提示行，以及「从 Edge 同步」「导入 Cookies TXT」「Edge 扩展」三个按钮；未连接 Edge 时自动禁用「从 Edge 同步」。
2. **Edge 扩展弹窗**：展示桥接状态、扩展已连接状态、扩展目录路径、固定扩展 ID、三步加载指引，并提供「安装 / 修复本地桥接」与「打开扩展目录」。
3. **自动安装本地桥接**：桌面应用启动时自动将内置的 `edge-extension/{manifest.json, background.js, cookie-utils.js}` 释放到 `%LOCALAPPDATA%\local.playlistmonitor\edge-extension\`，将 `playlist-monitor-edge-host.exe` 同步到 `native\`，生成 `edge-host.json`，并写入 `HKCU\Software\Microsoft\Edge\NativeMessagingHosts\local.playlistmonitor.edge_host`。
4. **一次性用户操作**：在 Edge 打开 `edge://extensions` → 开启「开发人员模式」→ 点击「加载解压缩的扩展」→ 选择上述扩展目录即可启用自动同步。

## 6. 验收标准

- `node --test edge-extension/cookie-utils.test.mjs` 全部通过（域名过滤、过期过滤、分区 Cookie 排除、控制字符过滤、去重）。
- `npm.cmd run build`（`tsc --noEmit && vite build`）通过。
- `cargo test --manifest-path src-tauri/Cargo.toml` 全部通过，包含：
  - `storage::import_cookie_records` 单元测试（`#HttpOnly_`、`hostOnly`、非 YouTube 过滤、控制字符拒绝、与 TXT 导入兼容）。
  - `edge_bridge` 协议测试（长度前缀分帧、超限拒绝、心跳超时、临时文件清理与陈旧文件清扫）。
  - 真实 `playlist-monitor-edge-host.exe` 进程端到端测试（第一段快速同步恢复过期 Cookies 并完成下载、第二段后台刷新回退、失败冷却、暂停监控启动探测、工具栏主动推送消费）。
- 发布构建并部署到 `发布\` 目录，验证注册表与 `allowed_origins` 匹配，完成实时宿主管道冒烟测试并检查正常/最大化/弹窗三张桌面截图无布局回退。
