import { invoke } from '@tauri-apps/api/core';
import { open } from '@tauri-apps/plugin-dialog';
import {
  Archive, createIcons, FileUp, FolderOpen, KeyRound, ListPlus, ListVideo, PanelTopClose,
  Pause, Play, Plug, Plus, RefreshCw, RotateCcw, Search, Settings2, X,
} from 'lucide';
import './style.css';

type ChannelTab = 'videos' | 'streams' | 'membership';

interface Settings {
  name: string;
  playlistUrl: string;
  probeUrl: string;
  workspaceDir: string;
  intervalMinutes: number;
  downloadDir: string | null;
  autoDownload: boolean;
  channelTabs: ChannelTab[];
  titleInclude: string[];
  titleExclude: string[];
  fetchLimit: number | null;
}

type CookieState = 'missing' | 'unchecked' | 'valid' | 'expired' | 'blocked' | 'unreachable';
type ItemState = 'known' | 'queued' | 'downloading' | 'completed' | 'failed' | 'removed';
type FileStatus = 'available' | 'missing' | 'offline' | 'unknown';

interface Item {
  id: string;
  title: string;
  index: number;
  state: ItemState;
  reason: string | null;
  filePath: string | null;
  targetDir: string | null;
  manual: boolean;
  membersOnly: boolean;
  fileStatus: FileStatus;
}

interface Playlist {
  id: string;
  name: string;
  playlistUrl: string;
  monitoring: boolean;
  archived: boolean;
  autoDownload: boolean;
  lastCheckAt: number | null;
  queued: number;
  isChannel: boolean;
  channelTabs: ChannelTab[];
  hasFilters: boolean;
  fetchLimit: number | null;
}

interface EdgeBridgeStatus {
  installed: boolean;
  registered: boolean;
  connected: boolean;
  extensionId: string;
  extensionDir: string;
  extensionVersion: string | null;
  lastSyncAt: number | null;
  lastError: string | null;
}

interface Snapshot {
  settings: Settings;
  selectedId: string | null;
  playlists: Playlist[];
  outputDir: string | null;
  activeId: string | null;
  operation: string | null;
  monitoring: boolean;
  busy: boolean;
  cookieState: CookieState;
  status: string;
  notice: string | null;
  lastCheckAt: number | null;
  nextCheckAt: number | null;
  counts: { seen: number; queued: number; completed: number; failed: number };
  progress: { percent: number | null; detail: string } | null;
  currentTitle: string | null;
  items: Item[];
  edgeBridge: EdgeBridgeStatus;
}

interface MovePreview {
  count: number;
  bytes: number;
  requiredBytes: number;
  availableBytes?: number | null;
  entries: {
    videoId: string;
    title: string;
    source?: string | null;
    destination?: string | null;
    bytes?: number | null;
    message?: string | null;
  }[];
}

interface MoveResult {
  videoId: string;
  title: string;
  status: 'moved' | 'skipped' | 'failed';
  message: string;
}

type Operation =
  | { kind: 'download'; playlistId: string; items: Item[]; destination: string | null }
  | { kind: 'move'; playlistId: string; items: Item[]; destination: string | null; preview: MovePreview | null }
  | { kind: 'archive'; playlistId: string; name: string }
  | { kind: 'relink'; playlistId: string; item: Item; path: string; confirmUnmarked: boolean }
  | { kind: 'results'; results: MoveResult[] };

const cookieLabels: Record<CookieState, [string, string, string]> = {
  missing: ['未导入', 'neutral', '从已登录的浏览器导出 Netscape 格式的 TXT 文件，再导入到这里。'],
  unchecked: ['待验证', 'neutral', '已导入 TXT，等待验证当前列表的 YouTube 登录。'],
  valid: ['登录有效', 'good', '当前列表的 YouTube 登录验证已通过。'],
  expired: ['登录失效', 'warn', '重新导出并导入 Cookies TXT。验证通过后，待下载任务将继续处理。'],
  blocked: ['需人工处理', 'warn', '请根据任务提示检查账号权限、登录验证或 YouTube 限流状态。'],
  unreachable: ['暂时无法验证', 'warn', '暂时无法连接 YouTube。请检查网络后重试。'],
};
const itemLabels: Record<ItemState, [string, string]> = {
  known: ['可选下载', 'neutral'],
  queued: ['待下载', 'neutral'],
  downloading: ['下载中', 'active'],
  completed: ['已下载', 'good'],
  failed: ['需处理', 'warn'],
  removed: ['已移除', 'neutral'],
};
const fileLabels: Record<FileStatus, string> = {
  available: '文件可用',
  missing: '文件未找到',
  offline: '磁盘不可用',
  unknown: '文件待定位',
};

function el<T extends HTMLElement>(id: string): T {
  const node = document.getElementById(id);
  if (!node) throw new Error(`缺少界面元素 ${id}`);
  return node as T;
}

const button = (id: string) => el<HTMLButtonElement>(id);
const input = (id: string) => el<HTMLInputElement>(id);
const field = (id: string) => input(id).value.trim();
const settingsDialog = el<HTMLDialogElement>('settings-dialog');
const fileDialog = el<HTMLDialogElement>('file-dialog');
const operationDialog = el<HTMLDialogElement>('operation-dialog');
const edgeDialog = el<HTMLDialogElement>('edge-dialog');
const actionMessage = el('action-message');
const settingsError = el('settings-error');
const fileError = el('file-error');
const operationError = el('operation-error');
const edgeError = el('edge-error');
const search = input('search-items');
const queueBody = el<HTMLTableSectionElement>('queue-body');
const currentProgress = el<HTMLProgressElement>('current-progress');
const filterButtons = Array.from(document.querySelectorAll<HTMLButtonElement>('button[data-filter]'));
const clock = new Intl.DateTimeFormat('zh-CN', { month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit', hour12: false });

type Filter = 'all' | 'pending' | 'completed' | 'attention';
let snapshot: Snapshot | null = null;
let filter: Filter = 'all';
let showArchived = false;
let pending = false;
let polling = false;
let revision = 0;
let formPlaylistId: string | null = null;
let fileItemId: string | null = null;
let operation: Operation | null = null;
let railSignature = '';
let queueSignature = '';
const selectedDownloads = new Set<string>();
const selectedFiles = new Set<string>();

const selectedId = () => snapshot?.selectedId ?? null;
const playlist = () => snapshot?.playlists.find((value) => value.id === selectedId());
const activeHere = () => !!snapshot?.busy && snapshot.activeId === selectedId();
const currentFile = () => snapshot?.items.find((item) => item.id === fileItemId);
const movingSelection = () => filter === 'completed';
const selection = () => movingSelection() ? selectedFiles : selectedDownloads;
const itemTitle = (item: Item) => item.title && item.title !== 'NA' ? item.title : item.id;
const itemNumber = (item: Item) => item.index > 0 ? String(item.index).padStart(3, '0') : '—';
const missingFile = (item: Item) => item.state === 'completed' && item.fileStatus !== 'available';
const displayPath = (path: string) => path.replace(/[\\/]+$/, '');
const basename = (path: string) => displayPath(path).split(/[\\/]/).at(-1) ?? path;

function directory(path: string) {
  const lastSeparator = Math.max(path.lastIndexOf('\\'), path.lastIndexOf('/'));
  if (lastSeparator < 0) return path;
  return path.slice(0, lastSeparator === 2 && path[1] === ':' ? 3 : lastSeparator);
}

function downloadable(item: Item) {
  const current = playlist();
  if (!current || current.archived) return false;
  if (item.state === 'queued') return !item.manual && (!current.monitoring || !current.autoDownload);
  if (item.state === 'completed') return item.fileStatus === 'missing';
  return item.state === 'known' || item.state === 'failed';
}

function movable(item: Item) {
  return item.state === 'completed' && !!item.filePath && item.fileStatus === 'available';
}

const selectable = (item: Item) => movingSelection() ? movable(item) : downloadable(item);

function matchesFilter(item: Item) {
  switch (filter) {
    case 'all': return true;
    case 'pending': return item.state === 'queued' || item.state === 'downloading';
    case 'completed': return item.state === 'completed';
    case 'attention': return item.state === 'failed' || item.state === 'removed' || missingFile(item);
  }
}

function visibleItems() {
  const query = search.value.trim().toLocaleLowerCase();
  return (snapshot?.items ?? []).filter((item) => matchesFilter(item) && (
    !query || itemTitle(item).toLocaleLowerCase().includes(query) || item.id.toLowerCase().includes(query)
      || itemNumber(item).includes(query)
  ));
}

function setText(id: string, value: string) {
  const node = el(id);
  if (node.textContent !== value) node.textContent = value;
}

function showMessage(node: HTMLElement, text: string, tone = 'warn') {
  node.className = `action-message tone-${tone}`;
  node.textContent = text;
  node.hidden = !text;
}

function setBadge(id: string, label: string, tone: string) {
  const node = el(id);
  node.className = `badge tone-${tone}`;
  if (node.textContent === label) return;
  const dot = document.createElement('span');
  dot.className = 'dot';
  dot.setAttribute('aria-hidden', 'true');
  node.replaceChildren(dot, document.createTextNode(label));
}

function setTime(id: string, seconds: number | null) {
  const date = seconds == null ? null : new Date(seconds * 1000);
  const node = el<HTMLTimeElement>(id);
  setText(id, date ? clock.format(date) : '—');
  if (date) node.dateTime = date.toISOString();
  else node.removeAttribute('datetime');
}

function controlButtons() {
  const list = playlist();
  const locked = !list || list.archived;
  const busy = !!snapshot?.busy;
  const here = activeHere();
  button('playlist-add').disabled = !snapshot || pending;
  button('settings-open').disabled = locked || pending || here;
  button('playlist-archive').disabled = !list || pending || here;
  button('check-now').disabled = locked || pending || here;
  button('toggle-monitor').disabled = locked || pending;
  button('import-cookies').disabled = !snapshot || pending || busy;
  button('sync-edge-cookies').disabled = !snapshot || !snapshot.edgeBridge.connected || pending || busy;
  button('edge-setup-open').disabled = !snapshot || pending;
  button('edge-install-bridge').disabled = pending || busy;
  button('edge-open-dir').disabled = !snapshot || pending;
  button('open-output').disabled = !list || pending;
  button('enqueue-existing').disabled = locked || pending || here || !snapshot?.items.some((item) => item.state === 'known');
  button('retry-failed').disabled = locked || pending || here || snapshot?.counts.failed === 0;
  button('settings-save').disabled = pending || (here && !!formPlaylistId && formPlaylistId === snapshot?.activeId);
  input('workspace-input').readOnly = busy;
  button('choose-workspace').disabled = pending || busy;
  button('choose-download').disabled = pending;
  setText('workspace-hint', busy ? '任务运行期间保留当前工作目录。' : '目录下应有 tools 子文件夹，包含 yt-dlp、Deno、FFmpeg 和 FFprobe。');
  const file = currentFile();
  button('file-reveal').disabled = pending || !file || !movable(file);
  button('file-move').disabled = pending || busy || !file || !movable(file);
  button('file-relink').disabled = pending || busy || !file || !missingFile(file);
  const moveBlocked = operation?.kind === 'move' && (
    busy || !operation.preview || operation.preview.count === 0 || lacksSpace(operation.preview)
  );
  const otherBlocked = (operation?.kind === 'archive' && here) || (operation?.kind === 'relink' && busy);
  button('choose-destination').disabled = pending || (operation?.kind === 'move' && busy);
  button('reset-destination').disabled = pending;
  button('operation-confirm').disabled = pending || moveBlocked || otherBlocked || (!list && operation?.kind !== 'results');
  button('operation-close').disabled = pending;
  button('operation-cancel').disabled = pending;
}

const channelTabLabels: Record<ChannelTab, string> = {
  videos: '视频',
  streams: '直播',
  membership: '会员',
};

function detectChannelUrl(rawUrl: string): { isChannel: boolean; inferredTabs: ChannelTab[] } {
  const trimmed = rawUrl.trim();
  if (!trimmed) return { isChannel: false, inferredTabs: [] };
  try {
    const parsed = new URL(trimmed);
    const host = parsed.hostname.toLowerCase();
    if (!['youtube.com', 'www.youtube.com', 'm.youtube.com', 'music.youtube.com'].includes(host)) {
      return { isChannel: false, inferredTabs: [] };
    }
    const parts = parsed.pathname.split('/').filter(Boolean);
    let suffix = '';
    if (parts[0]?.startsWith('@') && parts[0].length >= 3) {
      suffix = (parts[1] ?? '').toLowerCase();
    } else if (parts[0] === 'channel' && parts[1]?.startsWith('UC')) {
      suffix = (parts[2] ?? '').toLowerCase();
    } else {
      return { isChannel: false, inferredTabs: [] };
    }
    if (suffix === 'videos') return { isChannel: true, inferredTabs: ['videos'] };
    if (suffix === 'streams' || suffix === 'live') return { isChannel: true, inferredTabs: ['streams'] };
    if (suffix === 'membership') return { isChannel: true, inferredTabs: ['membership'] };
    return { isChannel: true, inferredTabs: ['videos', 'streams'] };
  } catch {
    return { isChannel: false, inferredTabs: [] };
  }
}

function parseKeywords(raw: string): string[] {
  return raw
    .split(/[,，;；]+/)
    .map((item) => item.trim())
    .filter(Boolean);
}

function selectedChannelTabs(): ChannelTab[] {
  const tabs: ChannelTab[] = [];
  if (input('tab-videos').checked) tabs.push('videos');
  if (input('tab-streams').checked) tabs.push('streams');
  if (input('tab-membership').checked) tabs.push('membership');
  return tabs;
}

function applyChannelTabs(tabs: ChannelTab[]) {
  input('tab-videos').checked = tabs.includes('videos');
  input('tab-streams').checked = tabs.includes('streams');
  input('tab-membership').checked = tabs.includes('membership');
}

function syncChannelOptions(applyDefaults: boolean) {
  const detected = detectChannelUrl(input('playlist-input').value);
  el('channel-options').hidden = !detected.isChannel;
  if (detected.isChannel && applyDefaults) {
    applyChannelTabs(detected.inferredTabs);
    if (!input('limit-input').value.trim()) {
      input('limit-input').value = '100';
    }
  }
}

function sourceLabel(list: Playlist): string {
  if (!list.isChannel) return 'YouTube';
  const tabs = list.channelTabs.map((tab) => channelTabLabels[tab]).join(' · ');
  return tabs ? `频道（${tabs}）` : '频道';
}

function renderRail() {
  const lists = snapshot?.playlists ?? [];
  const visible = lists.filter((value) => value.archived === showArchived);
  const signature = JSON.stringify([visible, selectedId(), snapshot?.activeId]);
  if (railSignature !== signature) {
    railSignature = signature;
    const rows = visible.map((list) => {
      const row = document.createElement('button');
      row.type = 'button';
      row.className = 'monitor-row';
      if (list.id === selectedId()) row.setAttribute('aria-current', 'true');
      const name = document.createElement('strong');
      name.textContent = list.name;
      name.title = list.name;
      const meta = document.createElement('span');
      meta.className = 'monitor-row-meta';
      meta.textContent = [
        list.isChannel ? sourceLabel(list) : '',
        list.archived ? '已归档' : list.monitoring ? '监控开启' : '监控暂停',
        list.autoDownload ? '自动下载新增' : '仅检测',
      ].filter(Boolean).join(' · ');
      const time = document.createElement('span');
      time.className = 'monitor-row-meta';
      time.textContent = list.lastCheckAt ? `上次 ${clock.format(new Date(list.lastCheckAt * 1000))}` : '尚未检查';
      row.append(name, meta, time);
      if (list.queued > 0) {
        const count = document.createElement('span');
        count.textContent = `${list.queued} 待下载`;
        count.className = 'rail-count';
        row.append(count);
      }
      row.addEventListener('click', () => void selectPlaylist(list.id));
      return row;
    });
    el('playlists').replaceChildren(...rows);
  }
  button('show-active').setAttribute('aria-pressed', String(!showArchived));
  button('show-archived').setAttribute('aria-pressed', String(showArchived));
  el('playlists-empty').hidden = visible.length > 0;
  setText('playlists-empty', !snapshot ? '正在读取监控列表…' : showArchived ? '暂无归档监控' : '点击「新增」添加播放列表。');
}

function queueRow(item: Item): HTMLTableRowElement {
  const row = document.createElement('tr');
  if (item.state === 'downloading') row.className = 'row-active';
  const mark = row.insertCell();
  mark.className = 'mark-col';
  if (selectable(item)) {
    const checkbox = document.createElement('input');
    checkbox.type = 'checkbox';
    checkbox.dataset.itemId = item.id;
    checkbox.setAttribute('aria-label', `选择 ${itemNumber(item)} ${itemTitle(item)}`);
    checkbox.checked = selection().has(item.id);
    checkbox.addEventListener('change', () => {
      if (checkbox.checked) selection().add(item.id);
      else selection().delete(item.id);
      renderSelection();
    });
    mark.append(checkbox);
  }
  const order = row.insertCell();
  order.className = 'numeric index-col';
  order.textContent = itemNumber(item);
  const main = row.insertCell();
  const titleRow = document.createElement('span');
  titleRow.className = 'item-title-row';
  const title = document.createElement('span');
  title.className = 'item-title';
  title.textContent = itemTitle(item);
  title.title = title.textContent;
  titleRow.append(title);
  if (item.membersOnly) {
    const badge = document.createElement('span');
    badge.className = 'member-tag';
    badge.textContent = '会员';
    titleRow.append(badge);
  }
  main.append(titleRow);
  if (item.filePath || item.targetDir) {
    const path = document.createElement('span');
    path.className = 'item-path';
    path.textContent = item.filePath ? directory(item.filePath) : item.targetDir;
    path.title = item.filePath ?? item.targetDir ?? '';
    main.append(path);
  }
  if (item.reason) {
    const reason = document.createElement('span');
    reason.className = 'item-reason';
    reason.textContent = item.reason;
    reason.title = item.reason;
    main.append(reason);
  }
  const statusCell = row.insertCell();
  statusCell.className = 'state-col';
  const status = document.createElement('span');
  const [label, tone] = missingFile(item) ? [fileLabels[item.fileStatus], 'warn'] : itemLabels[item.state];
  status.className = `item-status tone-${tone}`;
  status.textContent = label;
  statusCell.append(status);
  const actions = row.insertCell();
  actions.className = 'actions-col';
  if (item.state === 'completed') {
    const detail = document.createElement('button');
    detail.type = 'button';
    detail.className = 'button button-quiet row-button';
    detail.textContent = '文件…';
    detail.setAttribute('aria-label', `第 ${itemNumber(item)} 集文件操作`);
    detail.addEventListener('click', () => showFile(item.id));
    actions.append(detail);
  }
  return row;
}

function renderSelection(visible = visibleItems()) {
  const marked = selection();
  const eligible = visible.filter(selectable);
  const selectedVisible = eligible.filter((item) => marked.has(item.id)).length;
  const selectVisible = input('select-visible');
  selectVisible.disabled = eligible.length === 0;
  selectVisible.checked = eligible.length > 0 && selectedVisible === eligible.length;
  selectVisible.indeterminate = selectedVisible > 0 && selectedVisible < eligible.length;
  for (const checkbox of queueBody.querySelectorAll<HTMLInputElement>('[data-item-id]')) {
    checkbox.checked = marked.has(checkbox.dataset.itemId ?? '');
  }
  const hiddenCount = marked.size - selectedVisible;
  setText('selection-count', `已选 ${marked.size} 项${hiddenCount > 0 ? `，其中 ${hiddenCount} 项在当前筛选之外` : ''}`);
  button('clear-selection').hidden = marked.size === 0;
  const action = movingSelection() ? '移动所选' : '下载所选';
  setText('use-selection', marked.size ? `${action}（${marked.size}）` : action);
  button('use-selection').disabled = pending || marked.size === 0 || (movingSelection() ? !!snapshot?.busy : activeHere());
}

function renderQueue() {
  if (snapshot) {
    const validDownloads = new Set(snapshot.items.filter(downloadable).map((item) => item.id));
    const validFiles = new Set(snapshot.items.filter(movable).map((item) => item.id));
    for (const id of selectedDownloads) if (!validDownloads.has(id)) selectedDownloads.delete(id);
    for (const id of selectedFiles) if (!validFiles.has(id)) selectedFiles.delete(id);
  }
  const visible = visibleItems();
  const signature = JSON.stringify([visible, movingSelection(), playlist()?.archived, playlist()?.monitoring, playlist()?.autoDownload]);
  if (signature !== queueSignature) {
    queueSignature = signature;
    queueBody.replaceChildren(...visible.map(queueRow));
  }
  el('queue-table').hidden = visible.length === 0;
  el('queue-empty').hidden = visible.length > 0;
  const noItems = !snapshot?.items.length;
  setText('empty-title', !snapshot ? '正在读取视频列表' : noItems ? '尚无视频记录' : '当前没有匹配的视频');
  setText('empty-detail', !snapshot ? '' : !playlist() ? '先添加或选中一个监控列表。'
    : noItems ? '点击「立即检查」读取列表，或开启定时监控。' : '可以切换筛选条件或清空搜索。');
  renderSelection(visible);
}

function renderFile() {
  if (!fileDialog.open) return;
  const file = currentFile();
  if (!file) {
    if (!pending) fileDialog.close();
    return;
  }
  setText('file-title', `${itemNumber(file)} · ${itemTitle(file)}`);
  setText('file-path', file.filePath ?? '暂无已登记位置');
  setText('file-state', fileLabels[file.fileStatus]);
  button('file-relink').hidden = !missingFile(file);
  button('file-move').hidden = !movable(file);
  button('file-reveal').hidden = !movable(file);
}

function render() {
  controlButtons();
  renderRail();
  if (!snapshot) return;
  const state = snapshot;
  const list = playlist();
  const [cookieLabel, cookieTone, cookieDetail] = cookieLabels[state.cookieState];
  setBadge('cookie-state', cookieLabel, cookieTone);
  setText('cookie-description', cookieDetail);
  renderEdgeBridge(state.edgeBridge);
  let monitorLabel = '监控暂停';
  let monitorTone = 'neutral';
  if (list?.archived) monitorLabel = '已归档';
  else if (activeHere()) {
    monitorLabel = state.operation === 'moving' ? '正在移动'
      : state.currentTitle || state.progress || state.operation === 'downloading' ? '正在下载' : '正在检查';
    monitorTone = 'active';
  } else if (state.monitoring) {
    monitorLabel = '监控开启';
    monitorTone = 'good';
  }
  setBadge('monitor-state', list ? monitorLabel : '未选择', monitorTone);
  setText('monitor-label', state.monitoring ? '暂停监控' : '启动监控');
  setText('archive-label', list?.archived ? '恢复' : '归档');
  document.getElementById('monitor-play')?.toggleAttribute('hidden', state.monitoring);
  document.getElementById('monitor-pause')?.toggleAttribute('hidden', !state.monitoring);
  button('toggle-monitor').setAttribute('aria-pressed', String(state.monitoring));
  setText('playlist-title', list?.name ?? '播放列表');
  el('playlist-title').title = list?.name ?? '';
  const modeText = list ? (list.autoDownload ? '自动下载新增' : '仅检测') : '';
  const filterText = list?.hasFilters ? ' · 关键词过滤' : '';
  const sourceText = list ? sourceLabel(list) : 'YouTube';
  setText(
    'playlist-eyebrow',
    list?.archived
      ? `已归档 · ${sourceText}`
      : list
        ? `${sourceText} · ${modeText}${filterText}`
        : 'YouTube',
  );
  const address = list?.playlistUrl ?? '添加 YouTube 播放列表，开始跟踪更新。';
  setText('playlist-url', address);
  el('playlist-url').title = address;
  setText('activity-status', state.status);
  setText('activity-notice', state.notice ?? '');
  el('activity-notice').hidden = !state.notice;
  for (const [key, value] of Object.entries(state.counts)) setText(`count-${key}`, value.toLocaleString('zh-CN'));
  setTime('last-check', state.lastCheckAt);
  setTime('next-check', state.nextCheckAt);
  el('current-task').hidden = !state.currentTitle && !state.progress;
  setText('current-title', state.currentTitle ?? (state.operation === 'moving' ? '正在移动文件' : '正在处理视频'));
  el('current-title').title = state.currentTitle ?? '';
  const percent = state.progress?.percent;
  if (percent == null || !Number.isFinite(percent)) {
    currentProgress.removeAttribute('value');
    setText('current-percent', '');
  } else {
    currentProgress.value = Math.max(0, Math.min(100, percent));
    setText('current-percent', `${currentProgress.value.toFixed(1)}%`);
  }
  setText('progress-detail', state.progress?.detail ?? '');
  renderQueue();
  renderFile();
}

function renderEdgeBridge(bridge: EdgeBridgeStatus) {
  let summary = '未连接 Edge 扩展。点击「Edge 扩展」查看启用指引。';
  if (bridge.connected) {
    const version = bridge.extensionVersion ? ` v${bridge.extensionVersion}` : '';
    const synced = bridge.lastSyncAt ? `，上次同步 ${clock.format(new Date(bridge.lastSyncAt * 1000))}` : '';
    summary = `Edge 扩展已连接${version}${synced}。`;
  } else if (!bridge.installed || !bridge.registered) {
    summary = 'Edge 本地桥接尚未就绪。点击「Edge 扩展」完成安装或修复。';
  }
  setText('edge-sync-status', summary);
  if (!edgeDialog.open) return;
  setBadge('edge-dialog-badge', bridge.connected ? '扩展已连接' : '扩展未连接', bridge.connected ? 'good' : 'neutral');
  setBadge('edge-host-badge', bridge.registered ? '桥接已注册' : '桥接未注册', bridge.registered ? 'good' : 'warn');
  setText('edge-extension-dir', bridge.extensionDir || '尚未部署');
  setText('edge-extension-id', bridge.extensionId || '—');
  setText(
    'edge-dialog-summary',
    bridge.connected
      ? 'Edge 扩展已就绪。打开软件或检测到 Cookies 失效时，会自动从 Edge 同步并在需要时后台刷新 YouTube 会话。'
      : '安装并启用配套 Edge 扩展后，启动应用或检测到 Cookies 失效时会自动从 Edge 读取并同步 YouTube Cookies。',
  );
}

function resetSelection() {
  selectedDownloads.clear();
  selectedFiles.clear();
  search.value = '';
  setFilter('all');
}

let movingFiles = false;

function renderMoveProgress() {
  const visible = movingFiles && operation?.kind === 'move';
  el('move-progress-panel').hidden = !visible;
  if (!visible) return;
  const progress = el<HTMLProgressElement>('move-progress');
  const moving = activeHere() && snapshot?.operation === 'moving';
  const percent = moving ? snapshot?.progress?.percent : null;
  if (percent == null || !Number.isFinite(percent)) progress.removeAttribute('value');
  else progress.value = Math.max(0, Math.min(100, percent));
  const title = moving ? snapshot?.currentTitle : null;
  setText('move-progress-label', title ? `正在移动 ${title}` : '正在处理移动任务…');
}

function adopt(next: Snapshot) {
  const changed = selectedId() !== next.selectedId;
  snapshot = next;
  if (changed) {
    showArchived = playlist()?.archived ?? false;
    resetSelection();
  }
}

function errorMessage(error: unknown): string {
  if (typeof error === 'string') return error;
  if (error instanceof Error) return error.message;
  return '本地服务未接受此次操作，请稍后重试。';
}

async function runAction(action: () => Promise<Snapshot | void>, message = actionMessage) {
  if (pending) return false;
  pending = true;
  revision += 1;
  showMessage(message, '');
  controlButtons();
  renderSelection();
  try {
    const result = await action();
    if (result) adopt(result);
    return true;
  } catch (error) {
    showMessage(message, errorMessage(error));
    return false;
  } finally {
    pending = false;
    render();
  }
}

async function poll() {
  if ((pending && !movingFiles) || polling) return;
  polling = true;
  const version = revision;
  try {
    const result = await invoke<Snapshot>('get_snapshot', { playlistId: selectedId() });
    if (version !== revision || (pending && !movingFiles)) return;
    adopt(result);
    render();
    renderMoveProgress();
  } catch {
    if (!snapshot) setText('activity-status', '无法连接本地下载服务。请从桌面应用打开。');
  } finally {
    polling = false;
  }
}

async function selectPlaylist(id: string) {
  if (id === selectedId()) return;
  await runAction(() => invoke<Snapshot>('get_snapshot', { playlistId: id }));
}

async function changeRail(archived: boolean) {
  if (pending) return;
  showArchived = archived;
  renderRail();
  const next = snapshot?.playlists.find((value) => value.archived === archived);
  if (next && playlist()?.archived !== archived) await selectPlaylist(next.id);
}

function scoped(command: string, extra: Record<string, unknown> = {}) {
  const playlistId = selectedId();
  if (playlistId) void runAction(() => invoke<Snapshot>(command, { playlistId, ...extra }));
}

async function pickDirectory(title: string) {
  const path = await open({ directory: true, multiple: false, title });
  return typeof path === 'string' ? path : null;
}

function showSettings(create: boolean) {
  const values = snapshot?.settings;
  if (!values) return;
  formPlaylistId = create ? null : selectedId();
  setText('settings-heading', create ? '新增监控' : '编辑监控');
  input('name-input').value = create ? '' : values.name;
  input('playlist-input').value = create ? '' : values.playlistUrl;
  input('playlist-input').readOnly = !create;
  input('probe-input').value = create ? '' : values.probeUrl;
  input('workspace-input').value = values.workspaceDir;
  input('download-input').value = create ? '' : values.downloadDir ?? '';
  input('interval-input').value = create ? '30' : String(values.intervalMinutes);
  input('include-input').value = create ? '' : (values.titleInclude ?? []).join(', ');
  input('exclude-input').value = create ? '' : (values.titleExclude ?? []).join(', ');
  input('limit-input').value = create || values.fetchLimit == null ? '' : String(values.fetchLimit);
  applyChannelTabs(create ? ['videos', 'streams'] : (values.channelTabs ?? []));
  el('channel-options').hidden = create ? true : !detectChannelUrl(values.playlistUrl).isChannel;
  el<HTMLSelectElement>('mode-input').value = !create && values.autoDownload ? 'auto' : 'detect';
  showMessage(settingsError, '');
  controlButtons();
  settingsDialog.showModal();
}

function showFile(id: string) {
  fileItemId = id;
  showMessage(fileError, '');
  fileDialog.showModal();
  renderFile();
  controlButtons();
}

function setFilter(next: Filter) {
  filter = next;
  for (const control of filterButtons) control.setAttribute('aria-pressed', String(control.dataset.filter === next));
  el('queue-scroll').scrollTop = 0;
}

function formatSize(bytes: number) {
  if (bytes < 1024) return `${bytes} B`;
  const units = ['KiB', 'MiB', 'GiB', 'TiB'];
  let size = bytes / 1024;
  let index = 0;
  while (size >= 1024 && index < units.length - 1) {
    size /= 1024;
    index += 1;
  }
  return `${size.toLocaleString('zh-CN', { maximumFractionDigits: 1 })} ${units[index]}`;
}

function lacksSpace(preview: MovePreview) {
  return preview.availableBytes != null && preview.availableBytes < preview.requiredBytes;
}

function operationRows(rows: { title: string; note?: string; tone?: string }[]) {
  const list = el('operation-items');
  list.replaceChildren(...rows.map(({ title, note, tone }) => {
    const item = document.createElement('li');
    const name = document.createElement('strong');
    name.textContent = title;
    item.append(name);
    if (note) {
      const annotation = document.createElement('span');
      annotation.textContent = note;
      if (tone) annotation.classList.add(`text-${tone}`);
      item.append(annotation);
    }
    return item;
  }));
  list.hidden = rows.length === 0;
}

function renderOperation() {
  const job = operation;
  if (!job) return;
  const folder = job.kind === 'download' || job.kind === 'move';
  el('operation-folder').hidden = !folder;
  button('reset-destination').hidden = job.kind !== 'download' || job.destination == null;
  button('operation-cancel').hidden = job.kind === 'results';
  el('operation-summary').hidden = job.kind !== 'move' || !job.preview;
  if (job.kind === 'download') {
    const recovering = job.items.some(missingFile);
    setText('operation-heading', `下载所选（${job.items.length} 项）`);
    setText('operation-copy', recovering
      ? '所选视频中有成品待定位。确认后，将对这些条目重新下载。'
      : '视频将按播放列表顺序加入下载队列。');
    input('destination-input').value = job.destination ?? snapshot?.outputDir ?? '';
    operationRows(job.items.map((item) => ({
      title: `${itemNumber(item)} · ${itemTitle(item)}`,
      note: (item.state === 'queued' || item.state === 'failed') && item.targetDir ? `续传目录 ${item.targetDir}` : undefined,
    })));
    setText('operation-confirm', '确认下载');
  } else if (job.kind === 'move') {
    setText('operation-heading', `移动文件（${job.items.length} 项）`);
    setText('operation-copy', '选择目标文件夹以预览移动结果。同名文件会跳过。');
    input('destination-input').value = job.destination ?? '';
    operationRows(job.preview
      ? job.preview.entries.map((entry) => ({
          title: entry.title,
          note: entry.message ?? entry.destination ?? undefined,
          tone: entry.message ? 'warn' : undefined,
        }))
      : job.items.map((item) => ({ title: itemTitle(item), note: item.filePath ?? undefined })));
    const summary = job.preview;
    if (summary) {
      const needs = summary.requiredBytes > 0 ? `，目标盘需 ${formatSize(summary.requiredBytes)} 可用空间` : '';
      const free = summary.availableBytes != null ? `，可用 ${formatSize(summary.availableBytes)}` : '';
      const blocked = lacksSpace(summary) ? '。空间不足，请更换目录或减少选择。' : '。';
      setText('operation-summary', `可移动 ${summary.count} 项，共 ${formatSize(summary.bytes)}${needs}${free}${blocked}`);
    }
    setText('operation-confirm', '确认移动');
  } else if (job.kind === 'archive') {
    setText('operation-heading', '归档监控');
    setText('operation-copy', `归档「${job.name}」后将停止检查和待执行任务。成品及下载记录仍可从「已归档」中查看。`);
    operationRows([]);
    setText('operation-confirm', '归档监控');
  } else if (job.kind === 'relink') {
    setText('operation-heading', '确认重新关联');
    setText('operation-copy', job.confirmUnmarked
      ? '所选文件名未包含视频 ID。请核对它确实对应这一集。'
      : '请确认所选文件对应这一集。');
    operationRows([{ title: `${itemNumber(job.item)} · ${itemTitle(job.item)}`, note: job.path }]);
    setText('operation-confirm', '确认关联');
  } else {
    const moved = job.results.filter((result) => result.status === 'moved').length;
    const skipped = job.results.filter((result) => result.status === 'skipped').length;
    setText('operation-heading', '移动结果');
    setText('operation-copy', `已移动 ${moved} 项，跳过 ${skipped} 项，失败 ${job.results.length - moved - skipped} 项。`);
    operationRows(job.results.map((result) => ({
      title: result.title,
      note: `${{ moved: '已移动', skipped: '已跳过', failed: '移动失败' }[result.status]} · ${result.message}`,
      tone: result.status === 'moved' ? 'good' : 'warn',
    })));
    setText('operation-confirm', '完成');
  }
  controlButtons();
}

function showOperation(job: Operation) {
  operation = job;
  showMessage(operationError, '');
  renderOperation();
  if (!operationDialog.open) operationDialog.showModal();
}

button('show-active').addEventListener('click', () => void changeRail(false));
button('show-archived').addEventListener('click', () => void changeRail(true));
button('playlist-add').addEventListener('click', () => showSettings(true));
button('settings-open').addEventListener('click', () => showSettings(false));
button('check-now').addEventListener('click', () => scoped('check_now'));
button('toggle-monitor').addEventListener('click', () => scoped('set_monitoring', { enabled: !snapshot?.monitoring }));
button('open-output').addEventListener('click', () => {
  const playlistId = selectedId();
  if (playlistId) void runAction(() => invoke<void>('open_output', { playlistId }));
});
button('enqueue-existing').addEventListener('click', () => scoped('enqueue_existing'));
button('retry-failed').addEventListener('click', () => scoped('retry_failed'));
button('playlist-archive').addEventListener('click', () => {
  const current = playlist();
  if (!current) return;
  if (current.archived) {
    void runAction(async () => {
      const result = await invoke<Snapshot>('set_archived', { playlistId: current.id, archived: false });
      showArchived = false;
      return result;
    });
  } else showOperation({ kind: 'archive', playlistId: current.id, name: current.name });
});
button('import-cookies').addEventListener('click', () => void runAction(async () => {
  const path = await open({ multiple: false, filters: [{ name: 'Cookies TXT', extensions: ['txt'] }], title: '选择导出的 Cookies TXT' });
  if (typeof path === 'string') return invoke<Snapshot>('import_cookies', { path, playlistId: selectedId() });
}));
button('sync-edge-cookies').addEventListener('click', () => void runAction(
  () => invoke<Snapshot>('sync_cookies_from_edge', { playlistId: selectedId() }),
));
button('edge-setup-open').addEventListener('click', () => {
  showMessage(edgeError, '');
  edgeDialog.showModal();
  if (snapshot) renderEdgeBridge(snapshot.edgeBridge);
  controlButtons();
});
button('edge-install-bridge').addEventListener('click', () => void runAction(
  () => invoke<Snapshot>('setup_edge_bridge'),
  edgeError,
));
button('edge-open-dir').addEventListener('click', () => void runAction(
  () => invoke<void>('open_edge_extension_dir'),
  edgeError,
));

for (const [closeId, dialog] of [['settings-close', settingsDialog], ['settings-cancel', settingsDialog], ['file-close', fileDialog],
  ['operation-close', operationDialog], ['operation-cancel', operationDialog], ['edge-close', edgeDialog], ['edge-done', edgeDialog]] as const) {
  button(closeId).addEventListener('click', () => { if (!pending) dialog.close(); });
}
for (const dialog of [settingsDialog, fileDialog, operationDialog, edgeDialog]) {
  dialog.addEventListener('cancel', (event) => { if (pending) event.preventDefault(); });
}
operationDialog.addEventListener('close', () => { operation = null; });
button('choose-workspace').addEventListener('click', () => void runAction(async () => {
  const path = await pickDirectory('选择工作目录');
  if (path) input('workspace-input').value = path;
}, settingsError));
button('choose-download').addEventListener('click', () => void runAction(async () => {
  const path = await pickDirectory('选择默认下载目录');
  if (path) input('download-input').value = path;
}, settingsError));
input('playlist-input').addEventListener('input', () => {
  if (formPlaylistId === null) syncChannelOptions(true);
});
el<HTMLFormElement>('settings-form').addEventListener('submit', async (event) => {
  event.preventDefault();
  const urlValue = field('playlist-input');
  const isChannel = detectChannelUrl(urlValue).isChannel;
  const channelTabs = isChannel ? selectedChannelTabs() : [];
  if (isChannel && channelTabs.length === 0) {
    showMessage(settingsError, '请至少选择一个频道抓取分类（视频、直播或会员专享）。');
    return;
  }
  const limitRaw = field('limit-input');
  const fetchLimit = limitRaw ? Number(limitRaw) : null;
  const settings: Settings = {
    name: field('name-input'),
    playlistUrl: urlValue,
    probeUrl: field('probe-input'),
    workspaceDir: field('workspace-input'),
    intervalMinutes: input('interval-input').valueAsNumber,
    downloadDir: field('download-input') || null,
    autoDownload: el<HTMLSelectElement>('mode-input').value === 'auto',
    channelTabs,
    titleInclude: parseKeywords(input('include-input').value),
    titleExclude: parseKeywords(input('exclude-input').value),
    fetchLimit: fetchLimit != null && Number.isFinite(fetchLimit) ? fetchLimit : null,
  };
  if (!settings.name) {
    showMessage(settingsError, '请输入监控名称。');
    return;
  }
  if (await runAction(() => invoke<Snapshot>('save_settings', { playlistId: formPlaylistId, settings }), settingsError)) settingsDialog.close();
});

for (const control of filterButtons) {
  control.addEventListener('click', () => {
    setFilter(control.dataset.filter as Filter);
    renderQueue();
  });
}
search.addEventListener('input', () => {
  el('queue-scroll').scrollTop = 0;
  renderQueue();
});
input('select-visible').addEventListener('change', () => {
  const marked = selection();
  const checked = input('select-visible').checked;
  for (const item of visibleItems().filter(selectable)) {
    if (checked) marked.add(item.id);
    else marked.delete(item.id);
  }
  renderSelection();
});
button('clear-selection').addEventListener('click', () => {
  selection().clear();
  renderSelection();
});
button('use-selection').addEventListener('click', () => {
  const id = selectedId();
  if (!id || !snapshot) return;
  const items = snapshot.items.filter((item) => selection().has(item.id) && selectable(item));
  if (!items.length) return;
  if (movingSelection()) showOperation({ kind: 'move', playlistId: id, items, destination: null, preview: null });
  else showOperation({ kind: 'download', playlistId: id, items, destination: null });
});

button('file-reveal').addEventListener('click', () => {
  const playlistId = selectedId();
  const item = currentFile();
  if (playlistId && item) void runAction(() => invoke<void>('reveal_file', { playlistId, videoId: item.id }), fileError);
});
button('file-move').addEventListener('click', () => {
  const playlistId = selectedId();
  const item = currentFile();
  if (playlistId && item) {
    fileDialog.close();
    showOperation({ kind: 'move', playlistId, items: [item], destination: null, preview: null });
  }
});
button('file-relink').addEventListener('click', async () => {
  const playlistId = selectedId();
  const item = currentFile();
  if (!playlistId || !item) return;
  let path: string | null = null;
  const picked = await runAction(async () => {
    const selected = await open({ multiple: false, title: '选择这集的成品', filters: [{ name: 'MKV 视频', extensions: ['mkv'] }] });
    if (typeof selected === 'string') path = selected;
  }, fileError);
  if (picked && path) {
    fileDialog.close();
    showOperation({ kind: 'relink', playlistId, item, path, confirmUnmarked: !/\[[A-Za-z0-9_-]{11}\]\.mkv$/i.test(basename(path)) });
  }
});
button('choose-destination').addEventListener('click', () => {
  const job = operation;
  if (!job || (job.kind !== 'download' && job.kind !== 'move')) return;
  void runAction(async () => {
    const destination = await pickDirectory(job.kind === 'move' ? '选择移动目标目录' : '选择本批保存目录');
    if (!destination) return;
    job.destination = destination;
    if (job.kind === 'move') {
      job.preview = null;
      renderOperation();
      job.preview = await invoke<MovePreview>('preview_move', { playlistId: job.playlistId, videoIds: job.items.map((item) => item.id), destination });
    }
    renderOperation();
  }, operationError);
});
button('reset-destination').addEventListener('click', () => {
  if (operation?.kind !== 'download') return;
  operation.destination = null;
  renderOperation();
});
button('operation-confirm').addEventListener('click', async () => {
  const job = operation;
  if (!job || pending) return;
  if (job.kind === 'results') { operationDialog.close(); return; }
  if (job.kind === 'move') {
    if (!job.destination || !job.preview || lacksSpace(job.preview) || job.preview.count === 0 || snapshot?.busy) return;
    movingFiles = true;
    renderMoveProgress();
    const succeeded = await runAction(async () => {
      const results = await invoke<MoveResult[]>('move_files', { playlistId: job.playlistId, videoIds: job.items.map((item) => item.id), destination: job.destination });
      revision += 1;
      for (const result of results) if (result.status === 'moved') selectedFiles.delete(result.videoId);
      showOperation({ kind: 'results', results });
      return invoke<Snapshot>('get_snapshot', { playlistId: job.playlistId });
    }, operationError);
    movingFiles = false;
    renderMoveProgress();
    if (!succeeded && operation === job) {
      job.preview = null;
      renderOperation();
    }
    return;
  }
  const succeeded = await runAction(async () => {
    if (job.kind === 'download') {
      const result = await invoke<Snapshot>('enqueue_selected', { playlistId: job.playlistId, videoIds: job.items.map((item) => item.id), destination: job.destination });
      selectedDownloads.clear();
      return result;
    }
    if (job.kind === 'archive') {
      const result = await invoke<Snapshot>('set_archived', { playlistId: job.playlistId, archived: true });
      showArchived = result.selectedId === job.playlistId;
      return result;
    }
    return invoke<Snapshot>('relink_file', { playlistId: job.playlistId, videoId: job.item.id, path: job.path, confirmUnmarked: job.confirmUnmarked });
  }, operationError);
  if (succeeded) operationDialog.close();
});

createIcons({
  nameAttr: 'data-icon',
  attrs: { 'aria-hidden': 'true', focusable: 'false', 'stroke-width': '1.8' },
  icons: { Archive, FileUp, FolderOpen, KeyRound, ListPlus, ListVideo, PanelTopClose, Pause, Play, Plug, Plus, RefreshCw, RotateCcw, Search, Settings2, X },
});
render();
void poll();
window.setInterval(() => void poll(), 1000);
