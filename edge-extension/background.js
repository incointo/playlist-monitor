import { filterYoutubeCookies } from './cookie-utils.js';

const HOST_NAME = 'local.playlistmonitor.edge_host';
const RECONNECT_ALARM = 'playlist-monitor.reconnect';
const REFRESH_URL = 'https://www.youtube.com/';
const EXTENSION_VERSION = chrome.runtime.getManifest().version;

let port;
let syncing;
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function setBadge(text, color, title) {
  void chrome.action.setBadgeBackgroundColor({ color }).catch(() => {});
  void chrome.action.setBadgeText({ text }).catch(() => {});
  if (title) void chrome.action.setTitle({ title }).catch(() => {});
  if (text) {
    setTimeout(() => {
      void chrome.action.setBadgeText({ text: '' }).catch(() => {});
    }, 3500);
  }
}

async function readYoutubeCookies() {
  const raw = await chrome.cookies.getAll({ domain: 'youtube.com' });
  return filterYoutubeCookies(raw);
}

async function refreshYoutubeSession() {
  const tab = await chrome.tabs.create({ url: REFRESH_URL, active: false });
  if (!Number.isInteger(tab?.id)) throw new Error('timeout');

  const deadline = Date.now() + 18_000;
  try {
    while (Date.now() < deadline) {
      const current = await chrome.tabs.get(tab.id).catch(() => null);
      if (!current) throw new Error('timeout');
      if (current.url?.startsWith('https://accounts.google.com/')) {
        throw new Error('login');
      }
      if (current.status === 'complete' && current.url?.startsWith('https://www.youtube.com/')) {
        await pause(1500);
        return;
      }
      await pause(400);
    }
    throw new Error('timeout');
  } finally {
    const current = await chrome.tabs.get(tab.id).catch(() => null);
    if (current && !current.active) {
      await chrome.tabs.remove(tab.id).catch(() => {});
    }
  }
}

async function performSync(refreshPage) {
  if (refreshPage) {
    await refreshYoutubeSession();
  }
  const cookies = await readYoutubeCookies();
  if (cookies.length === 0) {
    throw new Error('empty');
  }
  return {
    ok: true,
    cookies,
    refreshed: Boolean(refreshPage),
    version: EXTENSION_VERSION,
  };
}

function connect() {
  if (port) return port;
  const connection = chrome.runtime.connectNative(HOST_NAME);
  port = connection;
  connection.onDisconnect.addListener(() => {
    void chrome.runtime.lastError;
    if (port === connection) port = undefined;
  });
  connection.onMessage.addListener((message) => {
    if (message?.type !== 'sync_cookies' || typeof message.id !== 'string' || !message.id || message.id.length > 128) {
      return;
    }
    const refreshPage = Boolean(message.refreshPage);
    if (!syncing) {
      syncing = performSync(refreshPage)
        .catch((error) => {
          const code = error?.message === 'login' || error?.message === 'empty' ? error.message : 'timeout';
          return { ok: false, error: code, refreshed: refreshPage, version: EXTENSION_VERSION };
        })
        .finally(() => { syncing = undefined; });
    }
    void syncing.then((result) => {
      if (port === connection) {
        connection.postMessage({ type: 'result', id: message.id, ...result });
      }
      if (result.ok) {
        setBadge('OK', '#255d45', '已同步 YouTube Cookies 到播放列表监控');
      } else {
        setBadge('!', '#ab3527', `同步 YouTube Cookies 失败（${result.error}）`);
      }
    }).catch(() => {});
  });
  connection.postMessage({ type: 'hello', version: EXTENSION_VERSION });
  return connection;
}

function start() {
  void chrome.alarms.get(RECONNECT_ALARM).then((alarm) => {
    if (!alarm) return chrome.alarms.create(RECONNECT_ALARM, { periodInMinutes: 0.5 });
  }).catch(() => {});
  try {
    return connect();
  } catch {
    return undefined;
  }
}

async function pushCurrentCookies() {
  try {
    const cookies = await readYoutubeCookies();
    if (cookies.length === 0) {
      setBadge('!', '#ab3527', '未读取到可同步的 YouTube Cookies');
      return;
    }
    const connection = start();
    if (!connection) {
      setBadge('!', '#ab3527', '未连接到播放列表监控本地桥接');
      return;
    }
    connection.postMessage({ type: 'push_cookies', cookies, version: EXTENSION_VERSION });
    setBadge('OK', '#255d45', '已推送 YouTube Cookies 到播放列表监控');
  } catch {
    setBadge('!', '#ab3527', '推送 YouTube Cookies 失败');
  }
}

chrome.runtime.onInstalled.addListener(start);
chrome.runtime.onStartup.addListener(start);
chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === RECONNECT_ALARM) start();
});
chrome.action.onClicked.addListener(() => {
  void pushCurrentCookies();
});
start();
