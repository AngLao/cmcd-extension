"use strict";

/* ---------------- 常量与状态 ---------------- */

const $ = (id) => document.getElementById(id);
const LIST_PAGE = 200;
const UPLOAD_CONCURRENCY = 3;
const SIZE_CONCURRENCY = 3;
const LOG_POLL_MS = 2000;
const STATUS_POLL_MS = 30000;
const LOG_LIMITS = [200, 400, 1000, 2000, 5000];

function readPrefs() {
  try {
    const raw = localStorage.getItem("cmcd.ui.prefs");
    const parsed = raw ? JSON.parse(raw) : {};
    return parsed && typeof parsed === "object" ? parsed : {};
  } catch {
    return {};
  }
}

function savePrefs(patch) {
  try {
    const next = Object.assign(readPrefs(), patch);
    localStorage.setItem("cmcd.ui.prefs", JSON.stringify(next));
  } catch {
    // 隐私模式下 localStorage 可能不可用，偏好保存失败不影响使用。
  }
}

const prefs = readPrefs();
const state = {
  view: "drive",
  path: "/",
  items: [],
  filter: "",
  sortKey: ["name", "size", "mtime"].includes(prefs.sortKey) ? prefs.sortKey : "name",
  sortDir: prefs.sortDir === "desc" ? "desc" : "asc",
  mode: prefs.mode === "grid" ? "grid" : "list",
  selected: new Set(),
  specialDirs: new Set(),
  dirSizes: new Map(),
  sizePending: new Set(),
  viewGen: 0,
  loading: false,
  loaded: false,
  status: null,
  transfers: [],
  transferSeq: 0,
  uploadActive: 0,
};

const sizeQueue = [];
let sizeRunning = 0;
let listCtrl = null;
let renderGeneration = 0;
let sortScheduled = false;
let searchTimer = 0;

/* ---------------- 基础工具 ---------------- */

function el(tag, cls, text) {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  if (text !== undefined) node.textContent = text;
  return node;
}

function icon(name, cls) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("class", cls || "file-ico");
  svg.setAttribute("aria-hidden", "true");
  const use = document.createElementNS("http://www.w3.org/2000/svg", "use");
  use.setAttribute("href", `#${name}`);
  svg.appendChild(use);
  return svg;
}

function isAbort(err) {
  return Boolean(err) && (err.name === "AbortError" || err.code === 20);
}

function isEditable(target) {
  if (!target) return false;
  const tag = target.tagName;
  return tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || target.isContentEditable;
}

let toastTimer = 0;
function toast(message, kind) {
  const node = $("toast");
  node.textContent = message;
  node.classList.toggle("error", kind === "error");
  node.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { node.hidden = true; }, 3600);
}

function fmtSize(bytes) {
  if (bytes === null || bytes === undefined) return "–";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = Number(bytes);
  if (!Number.isFinite(value)) return "–";
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) { value /= 1024; unit += 1; }
  return `${value.toFixed(unit === 0 ? 0 : 1)} ${units[unit]}`;
}

function fmtTime(text) {
  if (!text) return "–";
  const date = new Date(text);
  if (Number.isNaN(date.getTime())) return String(text);
  const pad = (n) => String(n).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

function fmtAgo(seconds) {
  if (typeof seconds !== "number" || Number.isNaN(seconds)) return "–";
  const value = Math.max(0, Math.floor(seconds));
  if (value < 60) return `${value} 秒前`;
  if (value < 3600) return `${Math.floor(value / 60)} 分钟前`;
  if (value < 86400) return `${Math.floor(value / 3600)} 小时前`;
  return `${Math.floor(value / 86400)} 天前`;
}

function fmtUptime(seconds) {
  if (typeof seconds !== "number" || Number.isNaN(seconds)) return "–";
  const value = Math.max(0, Math.floor(seconds));
  const days = Math.floor(value / 86400);
  const hours = Math.floor((value % 86400) / 3600);
  const minutes = Math.floor((value % 3600) / 60);
  const secs = value % 60;
  if (days > 0) return `${days} 天 ${hours} 小时`;
  if (hours > 0) return `${hours} 小时 ${minutes} 分钟`;
  if (minutes > 0) return `${minutes} 分 ${secs} 秒`;
  return `${secs} 秒`;
}

function fmtClock(date) {
  const pad = (n) => String(n).padStart(2, "0");
  return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

function joinPath(dir, name) {
  return dir === "/" ? `/${name}` : `${dir}/${name}`;
}

function parentOf(path) {
  const parts = path.split("/").filter(Boolean);
  parts.pop();
  return parts.length ? `/${parts.join("/")}` : "/";
}

/* ---------------- API ---------------- */

class ApiError extends Error {
  constructor(message, raw, status, code) {
    super(message);
    this.name = "ApiError";
    this.raw = raw;
    this.status = status;
    this.code = code;
  }
}

/** 云端的几个错误码对用户没意义，就地翻译成人话。 */
function explain(message) {
  const text = String(message);
  if (text.includes("04010106") || text.includes("特殊目录")) {
    return "云端把这个目录列为特殊目录，不允许删除";
  }
  return text;
}

function isSpecialError(err) {
  const raw = String((err && (err.raw || err.message)) || "");
  return raw.includes("特殊目录") || raw.includes("04010106");
}

let sessionCheck = null;
function notifySessionLost() {
  if (sessionCheck) return;
  sessionCheck = loadStatus({ silent: true }).then((data) => {
    if (!data || !data.loggedIn) showLoginIfNeeded();
  }).finally(() => {
    sessionCheck = null;
  });
}

async function api(path, options) {
  const response = await fetch(path, Object.assign({ credentials: "same-origin" }, options || {}));
  const text = await response.text();
  let payload = null;
  if (text) {
    try { payload = JSON.parse(text); } catch { /* 非 JSON 响应按错误处理 */ }
  }
  if (!payload || payload.ok !== true) {
    let raw = payload && (payload.message || payload.code);
    if (!raw) raw = response.ok ? "服务器返回了无法识别的响应" : `HTTP ${response.status}`;
    const rawText = String(raw);
    if (response.status === 401 || rawText.includes("登录态") || rawText.includes("未登录")) {
      notifySessionLost();
    }
    throw new ApiError(explain(rawText), rawText, response.status, payload && payload.code);
  }
  return payload.data;
}

function parseXhrError(xhr) {
  const text = xhr.responseText || "";
  if (text) {
    try {
      const payload = JSON.parse(text);
      if (payload && (payload.message || payload.code)) return explain(payload.message || payload.code);
    } catch { /* 不是 JSON 就原样展示 */ }
    return explain(text);
  }
  return `HTTP ${xhr.status}`;
}

/* ---------------- 对话框 ---------------- */

let dialogResolve = null;
let dialogReturnFocus = null;

function openAsk({ title, text, input, value, okLabel, danger }) {
  dialogReturnFocus = document.activeElement;
  $("askTitle").textContent = title || "提示";
  $("askText").textContent = text || "";
  $("askText").hidden = !text;
  const box = $("askInput");
  box.hidden = !input;
  box.value = value || "";
  const ok = $("askOk");
  ok.textContent = okLabel || "确定";
  ok.className = `btn ${danger ? "danger" : "primary"}`;
  $("askMask").hidden = false;
  setTimeout(() => (input ? box.select() : ok.focus()), 0);
  return new Promise((resolve) => { dialogResolve = resolve; });
}

function closeAsk(result) {
  if ($("askMask").hidden) return;
  $("askMask").hidden = true;
  const resolve = dialogResolve;
  dialogResolve = null;
  if (resolve) resolve(result);
  if (dialogReturnFocus && dialogReturnFocus.focus) dialogReturnFocus.focus();
  dialogReturnFocus = null;
}

function askText(title, label, value) {
  return openAsk({ title, text: label, input: true, value, okLabel: "确定" }).then((result) => {
    if (result === null) return null;
    return $("askInput").value.trim() || null;
  });
}

function confirmBox(text, okLabel, danger) {
  return openAsk({ title: "请确认", text, okLabel: okLabel || "确定", danger }).then((result) => result !== null);
}

/* ---------------- 登录 ---------------- */

let loginPoll = 0;
let loginSession = null;
let loginPollBusy = false;

function stopLoginPolling() {
  if (loginPoll) {
    clearInterval(loginPoll);
    loginPoll = 0;
  }
  loginSession = null;
  loginPollBusy = false;
}

async function startQrLogin() {
  stopLoginPolling();
  const qr = $("qr");
  qr.replaceChildren();
  $("loginStatus").textContent = "正在生成二维码…";
  try {
    const data = await api("/api/login/qr");
    if (!data || !data.svg) throw new Error("服务器没有返回二维码");
    qr.innerHTML = data.svg;
    loginSession = data.sessionId;
    $("loginStatus").textContent = "等待扫码…";
    loginPoll = setInterval(() => { pollQrOnce(data.sessionId); }, 2000);
  } catch (err) {
    $("loginStatus").textContent = `生成二维码失败：${err.message}`;
  }
}

async function pollQrOnce(sessionId) {
  if (loginPollBusy || sessionId !== loginSession) return;
  loginPollBusy = true;
  try {
    const data = await api(`/api/login/qr/poll?sessionId=${encodeURIComponent(sessionId)}`);
    if (sessionId !== loginSession) return;
    if (data.status === "scanned") {
      $("loginStatus").textContent = "已扫码，请在手机上确认…";
    } else if (data.status === "ok") {
      stopLoginPolling();
      $("login").hidden = true;
      toast(`登录成功：${data.account}`);
      if (data.mount) {
        toast(data.mount.ok ? `已自动挂载 ${data.mount.drive}:` : `自动挂载失败：${data.mount.error}`, data.mount.ok ? undefined : "error");
      }
      await loadStatus({ silent: true });
      loadQuota({ silent: true });
      refreshTrashDot();
      if (state.view === "drive") loadList();
      if (state.view === "dav") renderDav();
    }
  } catch (err) {
    if (sessionId === loginSession) {
      $("loginStatus").textContent = `轮询失败：${err.message}`;
    }
  } finally {
    loginPollBusy = false;
  }
}

function showLoginIfNeeded() {
  const loggedIn = Boolean(state.status && state.status.loggedIn);
  if (loggedIn) {
    if (!$("login").hidden) {
      stopLoginPolling();
      $("login").hidden = true;
    }
    return true;
  }
  if ($("login").hidden || !loginSession) {
    $("login").hidden = false;
    startQrLogin();
  }
  return false;
}

/* ---------------- 状态与配额 ---------------- */

function setMountLabels(mount) {
  const text = mount && mount.drive ? `${mount.drive}: 已挂载` : "未挂载";
  $("sideMount").textContent = text;
}

function updateSystemInfo(data) {
  $("sysDataDir").textContent = data.dataDir || "–";
  $("sysLogFile").textContent = data.logFile || "–";
  $("sysUptime").textContent = typeof data.uptimeSec === "number" ? fmtUptime(data.uptimeSec) : "–";
  $("sysStats").textContent = `请求 ${data.requests ?? 0} · 错误 ${data.errors ?? 0}`;
}

function renderVersion(status) {
  const version = status.version || "–";
  $("versionText").textContent = `v${version}`;
}

function renderAbout() {
  if (state.status) renderVersion(state.status);
}

function applyStatus(data) {
  const account = data.account || "";
  $("sideAccount").textContent = account ? `账号 ${account}` : "未连接";
  $("btnLogout").disabled = !data.loggedIn;
  setMountLabels(data.mount || {});
  $("stats").textContent = `请求 ${data.requests ?? 0} · 错误 ${data.errors ?? 0}`;
  renderVersion(data);
  updateSystemInfo(data);
}

async function loadStatus(options) {
  const opts = options || {};
  try {
    const data = await api("/api/status");
    state.status = data;
    applyStatus(data);
    return data;
  } catch (err) {
    if (!opts.silent) toast(err.message, "error");
    return null;
  }
}

async function loadQuota(options) {
  const opts = options || {};
  try {
    const quota = await api("/api/quota");
    const pct = quota.total > 0 ? Math.min(100, (quota.used / quota.total) * 100) : 0;
    const fill = $("quotaFill");
    fill.style.width = `${pct.toFixed(1)}%`;
    fill.classList.toggle("warn", pct >= 80 && pct < 95);
    fill.classList.toggle("danger", pct >= 95);
    $("quotaUsed").textContent = fmtSize(quota.used);
    $("quotaTotal").textContent = `共 ${fmtSize(quota.total)}`;
  } catch {
    if (!opts.silent) {
      $("quotaUsed").textContent = "–";
      $("quotaTotal").textContent = "共 –";
      $("quotaFill").style.width = "0%";
    }
  }
}

/* ---------------- 视图切换 ---------------- */

const VIEWS = {
  drive: "我的云盘",
  transfer: "传输列表",
  trash: "回收站",
  dav: "挂载与接入",
  clients: "访问客户端",
  logs: "运行日志",
  settings: "设置",
  about: "关于",
};

function switchView(view) {
  if (!VIEWS[view]) view = "drive";
  const previous = state.view;
  if (previous === "logs" && view !== "logs") stopLogPolling();
  state.view = view;
  for (const name of Object.keys(VIEWS)) {
    $(`view-${name}`).hidden = name !== view;
  }
  document.querySelectorAll(".nav-item").forEach((btn) => {
    const active = btn.dataset.view === view;
    btn.classList.toggle("active", active);
    if (active) btn.setAttribute("aria-current", "page");
    else btn.removeAttribute("aria-current");
  });
  document.title = `${VIEWS[view]} · CMCD`;
  closeContext();

  if (view === "drive") {
    if (state.status && !state.status.loggedIn) {
      showLoginIfNeeded();
    } else {
      loadList();
      loadQuota({ silent: true });
      refreshTrashDot();
    }
  } else if (view === "transfer") {
    renderTransfers();
  } else if (view === "trash") {
    loadTrash();
  } else if (view === "dav") {
    renderDav();
  } else if (view === "clients") {
    loadClients();
  } else if (view === "logs") {
    loadLogs();
    startLogPolling();
  } else if (view === "settings") {
    renderSettings();
  } else if (view === "about") {
    renderAbout();
  }
}

function setMode(mode, options) {
  const opts = options || {};
  state.mode = mode;
  $("btnViewList").classList.toggle("on", mode === "list");
  $("btnViewGrid").classList.toggle("on", mode === "grid");
  $("btnViewList").setAttribute("aria-pressed", String(mode === "list"));
  $("btnViewGrid").setAttribute("aria-pressed", String(mode === "grid"));
  $("fileHead").hidden = mode !== "list";
  savePrefs({ mode });
  if (opts.render !== false) renderRows();
}

/* ---------------- 目录浏览 ---------------- */

function renderCrumb() {
  const box = $("crumb");
  box.replaceChildren();
  $("btnUp").disabled = state.path === "/";
  const root = el("button", "", "我的云盘");
  root.type = "button";
  root.addEventListener("click", () => navigate("/"));
  box.appendChild(root);
  const parts = state.path.split("/").filter(Boolean);
  let acc = "";
  parts.forEach((part, index) => {
    acc += `/${part}`;
    box.appendChild(icon("i-chevron", "chev"));
    if (index === parts.length - 1) {
      const current = el("span", "crumb-here", part);
      current.title = part;
      box.appendChild(current);
      return;
    }
    const btn = el("button", "", part);
    btn.type = "button";
    btn.title = part;
    const target = acc;
    btn.addEventListener("click", () => navigate(target));
    box.appendChild(btn);
  });
}

const EXT = {
  pdf: "i-file-pdf",
  doc: "i-file-doc", docx: "i-file-doc", rtf: "i-file-doc", txt: "i-file-doc", md: "i-file-doc",
  xls: "i-file-doc", xlsx: "i-file-doc", csv: "i-file-doc", ppt: "i-file-doc", pptx: "i-file-doc",
  jpg: "i-file-img", jpeg: "i-file-img", png: "i-file-img", gif: "i-file-img", webp: "i-file-img",
  bmp: "i-file-img", heic: "i-file-img", svg: "i-file-img", ico: "i-file-img",
  mp4: "i-file-video", mkv: "i-file-video", avi: "i-file-video", mov: "i-file-video",
  wmv: "i-file-video", flv: "i-file-video", m4v: "i-file-video", ts: "i-file-video",
  mp3: "i-file-audio", flac: "i-file-audio", wav: "i-file-audio", aac: "i-file-audio",
  m4a: "i-file-audio", ogg: "i-file-audio",
  zip: "i-file-zip", rar: "i-file-zip", "7z": "i-file-zip", gz: "i-file-zip",
  tar: "i-file-zip", bz2: "i-file-zip", xz: "i-file-zip",
  js: "i-file-code", tsx: "i-file-code", json: "i-file-code", rs: "i-file-code", go: "i-file-code",
  py: "i-file-code", java: "i-file-code", c: "i-file-code", h: "i-file-code", html: "i-file-code",
  css: "i-file-code", sql: "i-file-code", sh: "i-file-code", ps1: "i-file-code",
};

function iconFor(item) {
  if (item.isDir) return "i-folder";
  const name = item.name || "";
  const dot = name.lastIndexOf(".");
  if (dot < 0) return "i-file";
  return EXT[name.slice(dot + 1).toLowerCase()] || "i-file";
}

function applyView(items) {
  const keyword = state.filter.trim().toLowerCase();
  const list = keyword
    ? items.filter((item) => (item.name || "").toLowerCase().includes(keyword))
    : items.slice();
  const dir = state.sortDir === "desc" ? -1 : 1;
  const sizeOf = (item) => {
    if (!item.isDir) return item.size || 0;
    const known = state.dirSizes.get(item.path);
    return known ? known.size : 0;
  };
  list.sort((a, b) => {
    if (a.isDir !== b.isDir) return a.isDir ? -1 : 1;
    let delta;
    if (state.sortKey === "size") delta = sizeOf(a) - sizeOf(b);
    else if (state.sortKey === "mtime") delta = String(a.mtime || "").localeCompare(String(b.mtime || ""));
    else delta = (a.name || "").localeCompare(b.name || "", "zh-Hans-CN");
    return delta * dir;
  });
  return list;
}

function toggleSelect(path, checked) {
  if (checked) state.selected.add(path);
  else state.selected.delete(path);
  updateSelection();
}

function clearSelection() {
  state.selected.clear();
  renderRows();
}

function updateSelection() {
  const count = state.selected.size;
  $("selBar").hidden = count === 0;
  $("selCount").textContent = String(count);
  const all = $("checkAll");
  if (!all) return;
  const list = applyView(state.items);
  if (list.length === 0) {
    all.setAttribute("aria-checked", "false");
    return;
  }
  const visibleSelected = list.reduce((total, item) => total + (state.selected.has(item.path) ? 1 : 0), 0);
  if (visibleSelected === 0) {
    all.setAttribute("aria-checked", count > 0 ? "mixed" : "false");
  } else if (visibleSelected === list.length) {
    all.setAttribute("aria-checked", "true");
  } else {
    all.setAttribute("aria-checked", "mixed");
  }
}

function checkBox(path, holder) {
  const box = el("button", "check");
  box.type = "button";
  box.setAttribute("role", "checkbox");
  box.setAttribute("aria-label", "选择");
  box.setAttribute("aria-checked", state.selected.has(path) ? "true" : "false");
  box.addEventListener("click", (event) => {
    event.stopPropagation();
    const next = box.getAttribute("aria-checked") !== "true";
    box.setAttribute("aria-checked", next ? "true" : "false");
    toggleSelect(path, next);
    if (holder) holder.classList.toggle("selected", next);
  });
  return box;
}

function timeNode(item, extraClass) {
  const node = el("span", `item-time${extraClass ? ` ${extraClass}` : ""}`, fmtTime(item.mtime));
  if (item.mtime) node.title = item.mtime;
  return node;
}

function sizeNode(item, extraClass) {
  const node = el("span", `item-size${extraClass ? ` ${extraClass}` : ""}`);
  if (!item.isDir) {
    node.textContent = fmtSize(item.size);
    return node;
  }
  node.dataset.sizeFor = item.path;
  const known = state.dirSizes.get(item.path);
  if (known) {
    node.textContent = known.text;
    node.title = `${known.files} 项`;
  } else {
    node.textContent = state.sizePending.has(item.path) ? "…" : "–";
    node.title = "正在统计文件夹大小";
  }
  return node;
}

function actButton(iconName, title, handler) {
  const btn = el("button", "act-btn");
  btn.type = "button";
  btn.title = title;
  btn.setAttribute("aria-label", title);
  btn.appendChild(icon(iconName, "act-ico"));
  btn.addEventListener("click", (event) => {
    event.stopPropagation();
    handler(event, btn);
  });
  return btn;
}

function actionsFor(item) {
  const box = el("div", "item-actions");
  const downloadTitle = item.isDir ? "下载文件夹（ZIP）" : "下载";
  box.appendChild(actButton("i-download", downloadTitle, () => download(item)));
  box.appendChild(actButton("i-more", "更多操作", (event, btn) => openItemMenu(item, btn)));
  return box;
}

function queueDirSizes(items) {
  const gen = state.viewGen;
  for (const item of items) {
    if (!item.isDir || !item.fileId) continue;
    if (state.dirSizes.has(item.path) || state.sizePending.has(item.path)) continue;
    state.sizePending.add(item.path);
    sizeQueue.push({ path: item.path, id: item.fileId, gen });
  }
  pumpSizeQueue();
}

function pumpSizeQueue() {
  while (sizeRunning < SIZE_CONCURRENCY && sizeQueue.length > 0) {
    const job = sizeQueue.shift();
    if (job.gen !== state.viewGen) continue;
    sizeRunning += 1;
    api(`/api/stats?id=${encodeURIComponent(job.id)}`)
      .then((stats) => {
        state.dirSizes.set(job.path, {
          size: stats.size,
          files: stats.files,
          text: fmtSize(stats.size),
        });
        if (job.gen === state.viewGen) paintSize(job.path);
      })
      // 统计失败就留空，不拿 toast 打扰人：这本来只是锦上添花的信息。
      .catch(() => {})
      .finally(() => {
        sizeRunning -= 1;
        if (job.gen === state.viewGen) {
          state.sizePending.delete(job.path);
          paintSize(job.path);
        }
        setTimeout(pumpSizeQueue, 80);
      });
  }
}

function paintSize(path) {
  const info = state.dirSizes.get(path);
  for (const cell of document.querySelectorAll(".item-size[data-size-for]")) {
    if (cell.dataset.sizeFor !== path) continue;
    cell.textContent = info ? info.text : "–";
    if (info) cell.title = `${info.files} 项`;
    else cell.removeAttribute("title");
  }
  if (info && state.sortKey === "size") scheduleSort();
}

function scheduleSort() {
  if (sortScheduled) return;
  sortScheduled = true;
  requestAnimationFrame(() => {
    sortScheduled = false;
    renderRows();
  });
}

function nameButton(item, className) {
  const btn = el("button", className, item.name || item.path);
  btn.type = "button";
  btn.title = item.name || item.path;
  btn.addEventListener("click", (event) => {
    event.stopPropagation();
    openItem(item);
  });
  return btn;
}

function listRow(item) {
  const row = el("div", `drive-row${state.selected.has(item.path) ? " selected" : ""}`);
  row.dataset.path = item.path;
  row.appendChild(checkBox(item.path, row));

  const name = el("div", "item-name");
  name.appendChild(icon(iconFor(item), item.isDir ? "file-ico is-folder" : "file-ico"));
  const label = el("div", "item-label");
  label.appendChild(nameButton(item, "name-text"));
  const sub = el("div", "item-sub");
  sub.append(sizeNode(item, "sub-size"), el("span", "meta-dot", "·"), timeNode(item));
  label.appendChild(sub);
  name.appendChild(label);
  row.appendChild(name);

  row.appendChild(sizeNode(item));
  row.appendChild(timeNode(item));
  row.appendChild(actionsFor(item));

  row.addEventListener("contextmenu", (event) => {
    event.preventDefault();
    event.stopPropagation();
    showContext(event, item);
  });
  return row;
}

function gridItem(item) {
  const card = el("div", `drive-card${state.selected.has(item.path) ? " selected" : ""}`);
  card.dataset.path = item.path;
  card.appendChild(checkBox(item.path, card));
  card.appendChild(icon(iconFor(item), item.isDir ? "file-ico is-folder" : "file-ico"));
  const label = el("div", "item-label");
  label.appendChild(nameButton(item, "grid-name"));
  const meta = el("div", "card-meta");
  meta.append(sizeNode(item, "card-size"), el("span", "meta-dot", "·"), timeNode(item));
  label.appendChild(meta);
  card.appendChild(label);
  card.appendChild(actionsFor(item));
  card.addEventListener("contextmenu", (event) => {
    event.preventDefault();
    event.stopPropagation();
    showContext(event, item);
  });
  return card;
}

function renderRows() {
  const generation = ++renderGeneration;
  const rows = $("rows");
  const list = applyView(state.items);
  const isGrid = state.mode === "grid";
  rows.className = isGrid ? "drive-items grid" : "drive-items";
  rows.replaceChildren();

  const empty = $("driveEmpty");
  const showEmpty = list.length === 0 && (state.loading || state.loaded);
  empty.hidden = !showEmpty;
  if (showEmpty) {
    const filtering = Boolean(state.filter.trim());
    $("emptyMain").textContent = state.loading ? "正在加载…" : filtering ? "没有找到匹配的文件" : "这个目录还是空的";
    const actions = empty.querySelector(".empty-btn");
    if (actions) actions.hidden = state.loading || filtering;
  }

  const count = $("listCount");
  count.hidden = list.length === 0;
  count.textContent = `共 ${list.length} 项`;

  const build = isGrid ? gridItem : listRow;
  let index = 0;
  const chunk = () => {
    if (generation !== renderGeneration) return;
    const frag = document.createDocumentFragment();
    const end = Math.min(index + 120, list.length);
    for (; index < end; index += 1) frag.appendChild(build(list[index]));
    rows.appendChild(frag);
    if (index < list.length) requestAnimationFrame(chunk);
  };
  chunk();
  renderSortArrows();
  updateSelection();
  queueDirSizes(list);
}

function renderSortArrows() {
  document.querySelectorAll("#fileHead [data-sort]").forEach((cell) => {
    const arrow = cell.querySelector(".sort-arrow");
    if (!arrow) return;
    const active = cell.dataset.sort === state.sortKey;
    arrow.classList.toggle("on", active);
    arrow.classList.toggle("desc", active && state.sortDir === "desc");
  });
  const label = state.sortKey === "size" ? "大小" : state.sortKey === "mtime" ? "修改时间" : "名称";
  $("sortLabel").textContent = label;
}

async function loadList() {
  if (listCtrl) listCtrl.abort();
  const ctrl = new AbortController();
  listCtrl = ctrl;
  const target = state.path;
  state.viewGen += 1;
  const gen = state.viewGen;
  state.loading = true;
  state.loaded = false;
  state.items = [];
  state.selected.clear();
  sizeQueue.length = 0;
  state.sizePending.clear();
  renderRows();
  const scroll = $("fileScroll");
  if (scroll) scroll.scrollTop = 0;
  try {
    let offset = 0;
    let hasMore = true;
    let first = true;
    while (hasMore) {
      const data = await api(`/api/list?path=${encodeURIComponent(target)}&offset=${offset}&limit=${LIST_PAGE}`, { signal: ctrl.signal });
      if (gen !== state.viewGen || state.path !== target || ctrl.signal.aborted) return;
      const items = Array.isArray(data.items) ? data.items : [];
      state.items = state.items.concat(items);
      offset = state.items.length;
      hasMore = Boolean(data.hasMore) && items.length > 0;
      if (first) {
        first = false;
        state.loading = false;
        state.loaded = true;
      }
      renderRows();
    }
  } catch (err) {
    if (isAbort(err) || gen !== state.viewGen) return;
    state.items = [];
    state.loaded = true;
    state.loading = false;
    toast(err.message, "error");
    renderRows();
  } finally {
    if (gen === state.viewGen && !ctrl.signal.aborted) {
      state.loading = false;
      state.loaded = true;
      renderRows();
    }
  }
}

function resetSearch() {
  state.filter = "";
  clearTimeout(searchTimer);
  searchTimer = 0;
  const input = $("searchInput");
  if (input) input.value = "";
}

function navigate(path) {
  state.path = path;
  resetSearch();
  closeContext();
  renderCrumb();
  loadList();
}

function openItem(item) {
  if (item.isDir) navigate(item.path);
  else download(item);
}

/* ---------------- 下载与行内改名 ---------------- */

function download(item) {
  const base = item.name || item.path.split("/").filter(Boolean).pop() || "download";
  const name = item.isDir ? `${base}.zip` : base;
  const url = `/api/download?path=${encodeURIComponent(item.path)}`;
  const link = document.createElement("a");
  link.href = url;
  link.download = name;
  link.rel = "noopener";
  link.style.display = "none";
  document.body.appendChild(link);
  link.click();
  link.remove();
  toast(item.isDir ? `开始下载文件夹「${base}」（ZIP）` : `开始下载「${name}」`);
}

function startRename(item) {
  const holders = [...document.querySelectorAll(".drive-row, .drive-card")];
  const holder = holders.find((node) => node.dataset.path === item.path);
  const target = holder ? holder.querySelector(".name-text, .grid-name") : null;
  if (!target) return;

  const input = el("input", "rename-input");
  input.value = item.name;
  input.setAttribute("aria-label", "重命名");
  target.replaceWith(input);
  input.focus();
  const dot = item.name.lastIndexOf(".");
  input.setSelectionRange(0, dot > 0 && !item.isDir ? dot : item.name.length);

  let done = false;
  const finish = async (commit) => {
    if (done) return;
    done = true;
    const name = input.value.trim();
    const isGridName = target.classList.contains("grid-name");
    const restore = nameButton(item, isGridName ? "grid-name" : "name-text");
    input.replaceWith(restore);
    if (!commit || !name || name === item.name) return;
    try {
      await api("/api/rename", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ from: item.path, to: joinPath(parentOf(item.path), name) }),
      });
      toast("已重命名");
      loadList();
    } catch (err) {
      toast(err.message, "error");
    }
  };

  input.addEventListener("keydown", (event) => {
    if (event.key === "Enter") { event.preventDefault(); finish(true); }
    if (event.key === "Escape") { event.preventDefault(); finish(false); }
  });
  input.addEventListener("blur", () => finish(true));
  input.addEventListener("click", (event) => event.stopPropagation());
}

/* ---------------- 文件操作 ---------------- */

async function mkdir() {
  const name = await askText("新建文件夹", "文件夹名称", "");
  if (!name) return;
  try {
    await api("/api/mkdir", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ path: joinPath(state.path, name) }),
    });
    toast("已创建文件夹");
    loadList();
  } catch (err) {
    toast(err.message, "error");
  }
}

function markSpecial(path, err) {
  if (isSpecialError(err)) {
    state.specialDirs.add(path);
    renderRows();
  }
}

async function removeItem(item) {
  const ok = await confirmBox(`确定删除「${item.name}」？删除后会进回收站。`, "删除", true);
  if (!ok) return;
  try {
    await api("/api/delete", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ path: item.path }),
    });
    toast("已删除");
    loadList();
    loadQuota({ silent: true });
    refreshTrashDot();
  } catch (err) {
    markSpecial(item.path, err);
    toast(err.message, "error");
  }
}

async function batchDelete() {
  const targets = [...state.selected];
  if (targets.length === 0) return;
  const ok = await confirmBox(`确定删除选中的 ${targets.length} 项？删除后会进回收站。`, "删除", true);
  if (!ok) return;
  let done = 0;
  let failed = 0;
  let locked = 0;
  for (const path of targets) {
    try {
      await api("/api/delete", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ path }),
      });
      done += 1;
    } catch (err) {
      failed += 1;
      if (isSpecialError(err)) {
        state.specialDirs.add(path);
        locked += 1;
      }
    }
  }
  state.selected.clear();
  if (failed === 0) toast(`已删除 ${done} 项`);
  else if (locked === failed) toast(`${locked} 项是云端特殊目录，不允许删除`, "error");
  else toast(`删除 ${done} 项，${failed} 项失败`, "error");
  loadList();
  loadQuota({ silent: true });
  refreshTrashDot();
}

/* ---------------- 右键菜单 ---------------- */

let ctxTarget = null;

function closeContext() {
  const menu = $("ctxMenu");
  if (!menu) return;
  menu.hidden = true;
  ctxTarget = null;
}

function menuEntry(text, handler, options) {
  const opts = options || {};
  const item = el("button", `ctx-item${opts.danger ? " danger" : ""}${opts.disabled ? " disabled" : ""}`, text);
  item.type = "button";
  item.setAttribute("role", "menuitem");
  if (opts.disabled) {
    item.disabled = true;
    return item;
  }
  item.addEventListener("click", () => {
    closeContext();
    handler();
  });
  return item;
}

function positionMenu(menu, x, y) {
  menu.hidden = false;
  const rect = menu.getBoundingClientRect();
  const left = Math.min(x, window.innerWidth - rect.width - 8);
  const top = Math.min(y, window.innerHeight - rect.height - 8);
  menu.style.left = `${Math.max(8, left)}px`;
  menu.style.top = `${Math.max(8, top)}px`;
}

function fillItemMenu(menu, item) {
  menu.appendChild(menuEntry(item.isDir ? "下载文件夹（ZIP）" : "下载", () => download(item)));
  menu.appendChild(menuEntry("重命名", () => startRename(item)));
  menu.appendChild(el("div", "ctx-sep"));
  if (item.isDir && state.specialDirs.has(item.path)) {
    menu.appendChild(menuEntry("特殊目录，不可删除", () => {}, { disabled: true }));
  } else {
    menu.appendChild(menuEntry("删除", () => removeItem(item), { danger: true }));
  }
}

function showContext(event, item) {
  const menu = $("ctxMenu");
  menu.replaceChildren();
  ctxTarget = item;
  if (item) {
    fillItemMenu(menu, item);
  } else {
    menu.appendChild(menuEntry("上传文件", () => $("fileInput").click()));
    menu.appendChild(menuEntry("新建文件夹", mkdir));
    menu.appendChild(el("div", "ctx-sep"));
    menu.appendChild(menuEntry("刷新", loadList));
  }
  positionMenu(menu, event.clientX, event.clientY);
}

function openItemMenu(item, anchor) {
  const menu = $("ctxMenu");
  menu.replaceChildren();
  ctxTarget = item;
  fillItemMenu(menu, item);
  menu.hidden = false;
  const anchorRect = anchor.getBoundingClientRect();
  const rect = menu.getBoundingClientRect();
  let top = anchorRect.bottom + 6;
  if (top + rect.height > window.innerHeight - 8) {
    top = Math.max(8, anchorRect.top - rect.height - 6);
  }
  const left = Math.max(8, Math.min(anchorRect.right - rect.width, window.innerWidth - rect.width - 8));
  menu.style.left = `${left}px`;
  menu.style.top = `${top}px`;
}

function showSortMenu(anchor) {
  const menu = $("ctxMenu");
  menu.replaceChildren();
  ctxTarget = null;
  const entries = [
    ["name", "按文件名"],
    ["size", "按大小"],
    ["mtime", "按修改时间"],
  ];
  for (const [key, label] of entries) {
    const active = state.sortKey === key;
    const text = active ? `${label} · ${state.sortDir === "asc" ? "升序" : "降序"}` : label;
    const entry = menuEntry(text, () => {
      if (state.sortKey === key) state.sortDir = state.sortDir === "asc" ? "desc" : "asc";
      else {
        state.sortKey = key;
        state.sortDir = "asc";
      }
      savePrefs({ sortKey: state.sortKey, sortDir: state.sortDir });
      renderRows();
    });
    if (active) entry.classList.add("active");
    menu.appendChild(entry);
  }
  menu.hidden = false;
  const anchorRect = anchor.getBoundingClientRect();
  const rect = menu.getBoundingClientRect();
  let top = anchorRect.bottom + 6;
  if (top + rect.height > window.innerHeight - 8) top = Math.max(8, anchorRect.top - rect.height - 6);
  const left = Math.max(8, Math.min(anchorRect.left, window.innerWidth - rect.width - 8));
  menu.style.left = `${left}px`;
  menu.style.top = `${top}px`;
}

/* ---------------- 传输列表 ---------------- */

function isActiveTransfer(task) {
  return task.state === "queued" || task.state === "running";
}

function refreshTransferBadge() {
  const running = state.transfers.filter(isActiveTransfer).length;
  const badge = $("transferBadge");
  badge.hidden = running <= 0;
  badge.textContent = String(running);
}

function transferPercent(task) {
  if (task.state === "done") return 100;
  if (!task.total) return 0;
  return Math.min(100, (task.loaded / task.total) * 100);
}

function transferStatusText(task) {
  switch (task.state) {
    case "queued": return "等待中";
    // 字节已经发完、还没收到服务端回执：这时百分比停在 100%，写「上传中」会让人以为卡住了。
    case "running": return task.total > 0 && task.loaded >= task.total ? "处理中" : "上传中";
    case "done": return "已完成";
    case "failed": return "失败";
    case "canceled": return "已取消";
    default: return task.state;
  }
}

function transferOps(task, box) {
  box.replaceChildren();
  const add = (text, handler, danger) => {
    const btn = el("button", `link-btn${danger ? " danger" : ""}`, text);
    btn.type = "button";
    btn.addEventListener("click", handler);
    box.appendChild(btn);
  };
  if (isActiveTransfer(task)) add("取消", () => cancelTransfer(task));
  if (task.state === "failed" || task.state === "canceled") add("重试", () => retryTransfer(task));
  if (task.state === "done") {
    add("打开所在目录", () => {
      state.path = parentOf(task.target);
      resetSearch();
      renderCrumb();
      switchView("drive");
    });
  }
  if (!isActiveTransfer(task)) add("移除", () => removeTransfer(task), task.state === "failed");
}

function transferRow(task) {
  const row = el("div", "transfer-row");
  row.dataset.transferId = String(task.id);
  row.dataset.state = task.state;

  const name = el("div", "cell-name");
  name.appendChild(icon(iconFor({ name: task.name, isDir: false })));
  const label = el("span", "cell-name-text", task.name);
  label.title = task.target;
  name.appendChild(label);
  row.appendChild(name);

  row.appendChild(el("span", "cell-size", fmtSize(task.size)));

  const progress = el("div", "cell-progress");
  const track = el("div", "progress-track");
  const fill = el("div", "progress-fill");
  fill.style.width = `${transferPercent(task).toFixed(1)}%`;
  track.appendChild(fill);
  progress.append(track, el("span", "progress-pct", `${Math.round(transferPercent(task))}%`));
  row.appendChild(progress);

  row.appendChild(el("span", `cell-status status-${task.state}`, transferStatusText(task)));

  const ops = el("div", "cell-ops");
  transferOps(task, ops);
  row.appendChild(ops);
  return row;
}

function renderTransfers() {
  const rows = $("transferRows");
  rows.replaceChildren();
  const items = state.transfers.slice().reverse();
  for (const task of items) rows.appendChild(transferRow(task));
  $("transferEmpty").hidden = items.length > 0;
  refreshTransferBadge();
}

/** 只改进度条与状态，避免每次进度事件重建整张表。 */
function paintTransfer(task) {
  const row = document.querySelector(`.transfer-row[data-transfer-id="${task.id}"]`);
  if (row) {
    const pct = transferPercent(task);
    row.dataset.state = task.state;
    const fill = row.querySelector(".progress-fill");
    if (fill) fill.style.width = `${pct.toFixed(1)}%`;
    const label = row.querySelector(".progress-pct");
    if (label) label.textContent = `${Math.round(pct)}%`;
    const status = row.querySelector(".cell-status");
    if (status) {
      status.className = `cell-status status-${task.state}`;
      status.textContent = transferStatusText(task);
    }
    const ops = row.querySelector(".cell-ops");
    if (ops) transferOps(task, ops);
  }
  refreshTransferBadge();
}

function startTransfer(task) {
  task.state = "running";
  task.loaded = 0;
  task.error = null;
  const xhr = new XMLHttpRequest();
  task.xhr = xhr;
  xhr.open("PUT", `/api/upload?path=${encodeURIComponent(task.target)}`);
  xhr.upload.onprogress = (event) => {
    if (!event.lengthComputable) return;
    task.loaded = event.loaded;
    task.total = event.total;
    paintTransfer(task);
  };
  xhr.onload = () => {
    task.xhr = null;
    if (xhr.status >= 200 && xhr.status < 300) {
      task.state = "done";
      task.loaded = task.total;
      if (state.view === "drive" && state.path === parentOf(task.target)) {
        loadList();
        loadQuota({ silent: true });
      }
    } else {
      task.state = "failed";
      task.error = parseXhrError(xhr);
      toast(`上传失败：${task.error}`, "error");
    }
    settleTransfer(task);
  };
  xhr.onerror = () => {
    task.xhr = null;
    task.state = "failed";
    task.error = "网络错误";
    toast("上传失败：网络错误", "error");
    settleTransfer(task);
  };
  xhr.onabort = () => {
    task.xhr = null;
    task.state = "canceled";
    settleTransfer(task);
  };
  xhr.send(task.file);
  paintTransfer(task);
}

function settleTransfer(task) {
  state.uploadActive = Math.max(0, state.uploadActive - 1);
  paintTransfer(task);
  pumpUploads();
}

function pumpUploads() {
  while (state.uploadActive < UPLOAD_CONCURRENCY) {
    const task = state.transfers.find((item) => item.state === "queued");
    if (!task) return;
    state.uploadActive += 1;
    startTransfer(task);
  }
}

function retryTransfer(task) {
  task.state = "queued";
  task.error = null;
  task.loaded = 0;
  paintTransfer(task);
  pumpUploads();
}

function cancelTransfer(task) {
  if (task.state === "running" && task.xhr) {
    task.xhr.abort();
    return;
  }
  task.state = "canceled";
  paintTransfer(task);
}

function removeTransfer(task) {
  state.transfers = state.transfers.filter((item) => item.id !== task.id);
  if (state.view === "transfer") renderTransfers();
  else refreshTransferBadge();
}

function clearFinishedTransfers() {
  state.transfers = state.transfers.filter(isActiveTransfer);
  if (state.view === "transfer") renderTransfers();
  else refreshTransferBadge();
}

function uploadFiles(fileList) {
  if (!fileList || fileList.length === 0) return;
  for (const file of fileList) {
    state.transferSeq += 1;
    state.transfers.push({
      id: state.transferSeq,
      name: file.name,
      file,
      target: joinPath(state.path, file.name),
      size: file.size,
      total: file.size,
      loaded: 0,
      state: "queued",
      error: null,
      xhr: null,
    });
  }
  if (state.view === "transfer") renderTransfers();
  else refreshTransferBadge();
  pumpUploads();
}

/* ---------------- 回收站 ---------------- */

async function refreshTrashDot() {
  try {
    const data = await api("/api/trash");
    $("trashDot").hidden = !data.items || data.items.length === 0;
  } catch {
    $("trashDot").hidden = true;
  }
}

function trashRow(item) {
  const row = el("div", "trash-row");
  const name = el("div", "cell-name");
  name.appendChild(icon(iconFor(item)));
  const label = el("span", "cell-name-text", item.name);
  label.title = item.name;
  name.appendChild(label);
  row.appendChild(name);
  row.appendChild(el("span", "cell-size", fmtSize(item.size)));

  const ops = el("div", "cell-ops");
  const restore = el("button", "link-btn", "还原");
  restore.type = "button";
  restore.addEventListener("click", async () => {
    try {
      await api("/api/trash/restore", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ ids: [item.fileId] }),
      });
      toast(`已还原「${item.name}」`);
      loadTrash();
      refreshTrashDot();
    } catch (err) {
      toast(err.message, "error");
    }
  });
  const purge = el("button", "link-btn danger", "彻底删除");
  purge.type = "button";
  purge.addEventListener("click", async () => {
    if (!(await confirmBox(`彻底删除「${item.name}」？不可恢复。`, "彻底删除", true))) return;
    try {
      await api("/api/trash/purge", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ ids: [item.fileId] }),
      });
      toast("已彻底删除");
      loadTrash();
      refreshTrashDot();
    } catch (err) {
      toast(err.message, "error");
    }
  });
  ops.append(restore, purge);
  row.appendChild(ops);
  return row;
}

async function loadTrash() {
  const rows = $("trashRows");
  rows.replaceChildren();
  try {
    const data = await api("/api/trash");
    const items = Array.isArray(data.items) ? data.items : [];
    for (const item of items) rows.appendChild(trashRow(item));
    $("trashEmpty").hidden = items.length > 0;
    $("trashDot").hidden = items.length === 0;
  } catch (err) {
    toast(err.message, "error");
  }
}

/* ---------------- 挂载与接入 ---------------- */

function copyText(text, label) {
  if (!text || text === "–") {
    toast("暂无可复制的内容", "error");
    return;
  }
  if (!navigator.clipboard || !navigator.clipboard.writeText) {
    toast("当前环境不支持剪贴板，请手动复制", "error");
    return;
  }
  navigator.clipboard.writeText(text).then(() => {
    toast(`已复制${label}`);
  }).catch(() => {
    toast("复制失败，请手动选择复制", "error");
  });
}

function renderDav() {
  const status = state.status;
  if (!status) return;
  const dav = status.webdav || {};
  const shownHost = ["127.0.0.1", "0.0.0.0", "::", "[::]", "*", ""].includes(dav.bind) ? "localhost" : dav.bind;
  const url = `http://${shownHost}:${dav.port}/`;
  $("davUrl").textContent = url;
  $("davUrl").dataset.value = url;
  $("davUser").textContent = dav.user || "–";
  $("davUser").dataset.value = dav.user || "";
  $("davPass").textContent = "••••••••";
  $("davPass").dataset.hidden = "1";
  $("davPass").dataset.value = dav.password || "";
  $("btnReveal").textContent = "显示";

  const mount = status.mount || {};
  $("driveMount").textContent = mount.drive ? `${mount.drive}:` : "未挂载";
  $("setAutoMount").setAttribute("aria-checked", mount.auto === false ? "false" : "true");
  $("setMountDrive").value = mount.preferred || "";
  setMountLabels(mount);
  $("elevatedHint").hidden = !status.elevated;

  const mountError = $("mountError");
  mountError.hidden = !mount.error;
  mountError.textContent = mount.error ? `上次挂载没成功：${mount.error}` : "";

  const failures = mount.failedWrites || [];
  const failedBox = $("writeFailures");
  failedBox.hidden = failures.length === 0;
  failedBox.textContent = failures.length
    ? `有 ${failures.length} 个文件没写进网盘：${failures.slice(-3).join("；")}`
    : "";

  const client = mount.client || {};
  const clientCell = $("davClient");
  // Windows 上盘符挂载只走 WinFsp：它能给出真实容量，也不再受 WebDAV 客户端的限制。
  const label = client.winfsp ? `WinFsp ${client.winfsp}` : "WinFsp 未知";
  clientCell.textContent = client.winfspUsable === false ? `${label}（未就绪）` : label;
  clientCell.classList.toggle("status-failed", Boolean(client.problem));
  clientCell.title = client.problem || "";

  const diag = status.diagnostics || {};
  const problems = [];
  if (typeof status.integrity === "number" && status.integrity > 0 && status.integrity < 0x2000) {
    problems.push("当前以低完整性运行：Windows 会禁止加托盘图标、禁止写日志。把 exe 复制到普通目录再运行。");
  }
  if (diag.trayOk === false) problems.push(`托盘图标没创建成功（${diag.trayError || "原因未知"}）`);
  if (diag.logError) problems.push(`日志写不进去：${diag.logError}`);
  $("trayHint").hidden = problems.length === 0;
  $("trayHint").textContent = problems.join("；");
  updateSystemInfo(status);
}

async function mountDrive() {
  const btn = $("btnMount");
  btn.disabled = true;
  try {
    const res = await api("/api/mount", { method: "POST" });
    toast(`已挂载 ${res.drive}:`);
    await loadStatus({ silent: true });
    renderDav();
  } catch (err) {
    toast(err.message, "error");
  } finally {
    btn.disabled = false;
  }
}

async function unmountDrive() {
  const btn = $("btnUnmount");
  btn.disabled = true;
  try {
    const res = await api("/api/unmount", { method: "POST" });
    toast(res.drive ? `已断开 ${res.drive}:` : "没有自动挂载的盘符");
    await loadStatus({ silent: true });
    renderDav();
  } catch (err) {
    toast(err.message, "error");
  } finally {
    btn.disabled = false;
  }
}

/* ---------------- 访问客户端 ---------------- */

function clientRow(item) {
  const row = el("div", "client-row");
  const name = el("div", "cell-name");
  const main = el("div", "client-main");
  const title = el("div", "client-title");
  title.appendChild(el("span", "kind-badge", item.kind || "未知"));
  const agent = el("span", "", item.agent || "未知客户端");
  agent.title = item.agent || "(无 User-Agent)";
  title.appendChild(agent);
  main.appendChild(title);
  const last = `${item.lastMethod || ""} ${item.lastPath || ""}`.trim();
  main.appendChild(el("div", "client-sub", last || "暂无请求记录"));
  name.appendChild(main);
  row.appendChild(name);
  row.appendChild(el("span", "cell-ip", item.ip || "–"));
  row.appendChild(el("span", "cell-time", fmtAgo(item.onlineSec)));
  const stat = el("span", `cell-ops client-stat${item.denied > 0 ? " denied" : ""}`, `${item.requests ?? 0} / ${item.denied ?? 0}`);
  stat.title = "请求数 / 被拒数";
  row.appendChild(stat);
  return row;
}

async function loadClients() {
  try {
    const data = await api("/api/clients");
    const rows = $("clientRows");
    rows.replaceChildren();
    const items = Array.isArray(data.items) ? data.items : [];
    $("clientsEmpty").hidden = items.length > 0;
    for (const item of items) rows.appendChild(clientRow(item));
  } catch (err) {
    toast(err.message, "error");
  }
}

async function clearClients() {
  try {
    await api("/api/clients/clear", { method: "POST" });
    toast("客户端记录已清空");
    loadClients();
  } catch (err) {
    toast(err.message, "error");
  }
}

/* ---------------- 运行日志 ---------------- */

const ANSI_RE = /\x1b\[[0-9;]*m/g;
const LOG_LINE_RE = /^(\d{4}-\d{2}-\d{2})[ T](\d{2}:\d{2}:\d{2}(?:\.\d+)?)\s+(TRACE|DEBUG|INFO|WARN|ERROR)\s+(\S+):\s?(.*)$/;

const logState = {
  file: "",
  limit: LOG_LIMITS.includes(prefs.logLimit) ? prefs.logLimit : 400,
  level: "ALL",
  query: "",
  follow: true,
  live: prefs.logLive !== false,
  entries: [],
  filtered: [],
  signature: "",
  filesSignature: "",
  truncated: false,
  lastUpdated: null,
  loading: false,
  seq: 0,
  timer: 0,
  searchTimer: 0,
  suppressScroll: false,
};

function levelKey(level) {
  if (level === "WARN") return "warn";
  if (level === "ERROR") return "error";
  if (level === "INFO") return "info";
  if (level === "DEBUG") return "debug";
  if (level === "TRACE") return "trace";
  return "unknown";
}

function parseLogLines(lines) {
  const entries = [];
  let serial = 0;
  for (const original of lines) {
    const raw = String(original).replace(ANSI_RE, "");
    const match = LOG_LINE_RE.exec(raw);
    if (match) {
      entries.push({
        id: ++serial,
        date: match[1],
        time: match[2],
        level: match[3],
        target: match[4],
        message: match[5] || "",
        extra: [],
        raw,
      });
    } else if (entries.length > 0) {
      const last = entries[entries.length - 1];
      last.extra.push(raw);
      last.raw += `\n${raw}`;
    } else {
      entries.push({
        id: ++serial,
        date: "",
        time: "",
        level: "",
        target: "",
        message: raw,
        extra: [],
        raw,
      });
    }
  }
  return entries;
}

function logCounts(entries) {
  const counts = { all: entries.length, error: 0, warn: 0, info: 0, debug: 0, trace: 0, other: 0 };
  for (const entry of entries) {
    switch (entry.level) {
      case "ERROR": counts.error += 1; break;
      case "WARN": counts.warn += 1; break;
      case "INFO": counts.info += 1; break;
      case "DEBUG": counts.debug += 1; break;
      case "TRACE": counts.trace += 1; break;
      default: counts.other += 1; break;
    }
  }
  return counts;
}

function matchesLogLevel(entry, level) {
  if (level === "ALL") return true;
  if (level === "DEBUG") return entry.level === "DEBUG" || entry.level === "TRACE";
  return entry.level === level;
}

function filterLogEntries() {
  const query = logState.query.trim().toLowerCase();
  return logState.entries.filter((entry) => matchesLogLevel(entry, logState.level)
    && (!query || entry.raw.toLowerCase().includes(query)));
}

function appendHighlighted(container, text, query) {
  const haystack = text.toLowerCase();
  const needle = query.toLowerCase();
  if (!needle) {
    container.textContent = text;
    return;
  }
  let start = 0;
  let index = haystack.indexOf(needle, start);
  if (index < 0) {
    container.textContent = text;
    return;
  }
  while (index !== -1) {
    if (index > start) container.appendChild(document.createTextNode(text.slice(start, index)));
    const mark = el("mark", "", text.slice(index, index + needle.length));
    container.appendChild(mark);
    start = index + needle.length;
    index = haystack.indexOf(needle, start);
  }
  if (start < text.length) container.appendChild(document.createTextNode(text.slice(start)));
}

function updateLogSummary() {
  const pieces = [];
  if (logState.lastUpdated) {
    pieces.push(`显示 ${logState.filtered.length} / ${logState.entries.length} 行`);
  }
  if (logState.truncated) pieces.push("仅读取文件末尾");
  if (logState.lastUpdated) pieces.push(`更新于 ${fmtClock(logState.lastUpdated)}`);
  $("logSummary").textContent = pieces.join(" · ") || "尚未加载";
}

function renderLogs(options) {
  const opts = options || {};
  const entries = filterLogEntries();
  logState.filtered = entries;
  const counts = logCounts(logState.entries);
  const countValues = {
    ALL: counts.all,
    ERROR: counts.error,
    WARN: counts.warn,
    INFO: counts.info,
    DEBUG: counts.debug + counts.trace,
  };
  document.querySelectorAll("#logLevels [data-level]").forEach((tab) => {
    const level = tab.dataset.level;
    const active = level === logState.level;
    tab.classList.toggle("active", active);
    tab.setAttribute("aria-selected", String(active));
    const count = tab.querySelector(".level-count");
    if (count) count.textContent = String(countValues[level] ?? 0);
  });

  const empty = $("logEmpty");
  const body = $("logBody");
  const hasEntries = logState.entries.length > 0;
  if (entries.length === 0) {
    $("logEmptyMain").textContent = hasEntries ? "没有符合条件的日志" : "暂无日志";
    empty.hidden = false;
    body.hidden = true;
    body.replaceChildren();
  } else {
    empty.hidden = true;
    body.hidden = false;
    const query = logState.query.trim();
    const frag = document.createDocumentFragment();
    for (const entry of entries) {
      const key = levelKey(entry.level);
      const row = el("div", `log-row level-${key}`);
      const time = el("span", "log-time", entry.time || "—");
      if (entry.date) time.title = `${entry.date} ${entry.time}`;
      const level = el("span", "log-level", entry.level || "LOG");
      const target = el("span", "log-target", entry.target || "");
      if (entry.target) target.title = entry.target;
      const msg = el("div", "log-msg");
      if (query) appendHighlighted(msg, entry.message, query);
      else msg.textContent = entry.message;
      row.append(time, level, target, msg);
      if (entry.extra.length > 0) {
        row.appendChild(el("div", "log-extra", entry.extra.join("\n")));
      }
      frag.appendChild(row);
    }
    body.replaceChildren(frag);
  }

  const viewport = $("logViewport");
  const keepTop = typeof opts.scrollTop === "number" ? opts.scrollTop : viewport.scrollTop;
  logState.suppressScroll = true;
  if (opts.scrollTop === 0) {
    viewport.scrollTop = 0;
  } else if (logState.follow) {
    viewport.scrollTop = viewport.scrollHeight;
  } else {
    viewport.scrollTop = keepTop;
  }
  requestAnimationFrame(() => { logState.suppressScroll = false; });
  updateLogSummary();
}

function setLogFollow(enabled, scroll) {
  logState.follow = Boolean(enabled);
  const btn = $("btnLogFollow");
  btn.classList.toggle("on", logState.follow);
  btn.setAttribute("aria-pressed", String(logState.follow));
  btn.textContent = logState.follow ? "跟随最新" : "跳到底部";
  if (logState.follow && scroll !== false) {
    const viewport = $("logViewport");
    logState.suppressScroll = true;
    viewport.scrollTop = viewport.scrollHeight;
    requestAnimationFrame(() => { logState.suppressScroll = false; });
  }
}

function onLogScroll() {
  if (logState.suppressScroll) return;
  const viewport = $("logViewport");
  const distance = viewport.scrollHeight - viewport.scrollTop - viewport.clientHeight;
  const atBottom = distance <= 24;
  if (!atBottom && logState.follow) setLogFollow(false, false);
  else if (atBottom && !logState.follow) setLogFollow(true, false);
}

function formatLogFileName(name) {
  const match = /^cmcd-extension-(\d{4})(\d{2})(\d{2})\.log(?:\.(\d+))?$/.exec(name);
  if (!match) return name;
  return `${match[1]}-${match[2]}-${match[3]}${match[4] ? ` · 切分 ${match[4]}` : ""}`;
}

function syncLogFiles(files) {
  if (!Array.isArray(files)) return;
  const select = $("logFileSelect");
  const signature = `${files.map((file) => `${file.name}:${file.size}:${file.modified}`).join("|")}#${logState.file}`;
  if (signature === logState.filesSignature) return;
  logState.filesSignature = signature;
  select.replaceChildren();
  const auto = el("option", "", "最新日志（自动）");
  auto.value = "";
  select.appendChild(auto);
  let found = logState.file === "";
  for (const file of files) {
    const option = el("option", "", formatLogFileName(file.name));
    option.value = file.name;
    option.title = file.name;
    if (file.name === logState.file) {
      option.selected = true;
      found = true;
    }
    select.appendChild(option);
  }
  if (!found) {
    logState.file = "";
    logState.filesSignature = "";
  }
  select.value = logState.file;
}

async function loadLogs(options) {
  const opts = options || {};
  if (opts.background && (logState.loading || state.view !== "logs")) return;
  const seq = ++logState.seq;
  logState.loading = true;
  const params = new URLSearchParams();
  params.set("lines", String(logState.limit));
  if (logState.file) params.set("file", logState.file);
  try {
    const data = await api(`/api/logs?${params.toString()}`);
    if (seq !== logState.seq) return;
    logState.loading = false;
    $("logPath").textContent = data.path || "–";
    $("logPath").title = data.path || "";
    syncLogFiles(data.files);
    const lines = Array.isArray(data.lines) ? data.lines : [];
    const signature = `${data.file || ""}\n${lines.join("\n")}`;
    logState.truncated = Boolean(data.truncated);
    logState.lastUpdated = new Date();
    if (signature === logState.signature) {
      updateLogSummary();
      return;
    }
    logState.signature = signature;
    logState.entries = parseLogLines(lines);
    const viewport = $("logViewport");
    const keepTop = logState.follow ? undefined : viewport.scrollTop;
    renderLogs({ scrollTop: keepTop });
  } catch (err) {
    if (seq !== logState.seq) return;
    logState.loading = false;
    if (isAbort(err)) return;
    if (err.status === 404 && logState.file) {
      logState.file = "";
      logState.filesSignature = "";
      if (opts.background) return;
      return loadLogs(opts);
    }
    if (opts.background) return;
    logState.entries = [];
    logState.filtered = [];
    logState.signature = "";
    renderLogs();
    $("logEmpty").hidden = false;
    $("logEmptyMain").textContent = `读取日志失败：${err.message}`;
    $("logBody").hidden = true;
    toast(err.message, "error");
  } finally {
    if (seq === logState.seq) logState.loading = false;
  }
}

function startLogPolling() {
  stopLogPolling();
  if (!logState.live) return;
  logState.timer = setInterval(() => {
    if (state.view !== "logs" || document.visibilityState !== "visible") return;
    loadLogs({ background: true });
  }, LOG_POLL_MS);
}

function stopLogPolling() {
  if (logState.timer) {
    clearInterval(logState.timer);
    logState.timer = 0;
  }
}

async function copyVisibleLogs() {
  const text = logState.filtered.map((entry) => entry.raw).join("\n");
  if (!text) {
    toast("没有可复制的日志", "error");
    return;
  }
  try {
    await navigator.clipboard.writeText(text);
    toast(`已复制 ${logState.filtered.length} 行日志`);
  } catch {
    toast("复制失败，请手动选择日志", "error");
  }
}

/* ---------------- 更新 ---------------- */

function setUpdateHint(text) {
  const node = $("updateHint");
  node.textContent = text || "";
  node.hidden = !text;
}

async function checkUpdate() {
  $("btnCheckUpdate").disabled = true;
  setUpdateHint("正在检查…");
  try {
    const info = await api("/api/update/check", { method: "POST" });
    if (!info.enabled) {
      setUpdateHint("未启用更新");
      return;
    }
    const hasNew = info.latest && info.latest !== info.current;
    $("latestText").textContent = `v${info.latest}`;
    $("btnApplyUpdate").hidden = !hasNew;
    $("updateNotes").hidden = !info.notesUrl;
    if (info.notesUrl) $("updateNotes").href = info.notesUrl;
    setUpdateHint(hasNew ? `发现新版本 v${info.latest}` : "已是最新版本");
  } catch (err) {
    setUpdateHint(`检查失败：${err.message}`);
  } finally {
    $("btnCheckUpdate").disabled = false;
  }
}

async function applyUpdate() {
  $("btnApplyUpdate").disabled = true;
  setUpdateHint("正在下载…");
  try {
    const info = await api("/api/update/apply", { method: "POST" });
    setUpdateHint(`v${info.version} 已下载，重启后生效`);
    $("btnApplyUpdate").hidden = true;
  } catch (err) {
    setUpdateHint(`更新失败：${err.message}`);
  } finally {
    $("btnApplyUpdate").disabled = false;
  }
}

/* ---------------- 设置 ---------------- */

function renderSettings() {
  const status = state.status;
  if (!status) return;
  const dav = status.webdav || {};
  $("setUser").value = dav.user || "";
  $("setPass").value = dav.password || "";
  $("setBind").value = dav.bind || "";
  $("setPort").value = dav.port ?? "";
  $("setUploadConcurrency").value = dav.uploadConcurrency ?? 64;
  $("setDownloadConcurrency").value = dav.downloadConcurrency ?? 64;
}

async function saveMountSettings() {
  const mountDrive = $("setMountDrive").value.trim().replace(/:$/, "").toUpperCase();
  if (mountDrive && !/^[A-Z]$/.test(mountDrive)) {
    toast("盘符请填单个字母", "error");
    $("setMountDrive").focus();
    return;
  }
  const payload = {
    autoMount: $("setAutoMount").getAttribute("aria-checked") === "true",
    mountDrive,
  };
  const btn = $("btnSaveMount");
  btn.disabled = true;
  try {
    await api("/api/settings", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    });
    toast("已保存");
    await loadStatus({ silent: true });
    renderDav();
  } catch (err) {
    toast(err.message, "error");
  } finally {
    btn.disabled = false;
  }
}

async function saveSettings() {
  const dav = (state.status && state.status.webdav) || {};
  const payload = {
    user: $("setUser").value.trim(),
    password: $("setPass").value,
    bind: $("setBind").value.trim(),
    port: Number($("setPort").value),
    uploadConcurrency: Number($("setUploadConcurrency").value),
    downloadConcurrency: Number($("setDownloadConcurrency").value),
  };
  if (!payload.user || !payload.password) {
    toast("用户名和密码都不能为空", "error");
    return;
  }
  if (!Number.isInteger(payload.port) || payload.port < 1 || payload.port > 65535) {
    toast("端口必须是 1-65535 的整数", "error");
    $("setPort").focus();
    return;
  }
  if (!Number.isInteger(payload.uploadConcurrency) || payload.uploadConcurrency < 1 || payload.uploadConcurrency > 512) {
    toast("上传并发必须是 1-512 的整数", "error");
    $("setUploadConcurrency").focus();
    return;
  }
  if (!Number.isInteger(payload.downloadConcurrency) || payload.downloadConcurrency < 0 || payload.downloadConcurrency > 512) {
    toast("下载并发必须是 0-512 的整数", "error");
    $("setDownloadConcurrency").focus();
    return;
  }
  const credsChanged = payload.user !== (dav.user || "") || payload.password !== (dav.password || "");
  const btn = $("btnSaveSettings");
  btn.disabled = true;
  try {
    const res = await api("/api/settings", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    });
    if (res.restartRequired) {
      toast("已保存，重启后生效");
    } else if (credsChanged) {
      toast("已保存，请用新凭据重新连接");
    } else {
      toast("已保存");
    }
    await loadStatus({ silent: true });
    renderSettings();
  } catch (err) {
    toast(err.message, "error");
  } finally {
    btn.disabled = false;
  }
}

async function logout() {
  if (!(await confirmBox("退出登录？之后需要重新扫码才能访问云盘。", "退出", true))) return;
  try {
    await api("/api/logout", { method: "POST" });
    toast("已退出登录");
    state.status = null;
    state.items = [];
    state.loaded = false;
    state.loading = false;
    state.selected.clear();
    if (listCtrl) listCtrl.abort();
    renderRows();
    await loadStatus({ silent: true });
    showLoginIfNeeded();
  } catch (err) {
    toast(err.message, "error");
  }
}

/* ---------------- 事件绑定 ---------------- */

function bind() {
  document.querySelectorAll(".nav-item").forEach((btn) => {
    if (!btn.dataset.view) return;
    btn.addEventListener("click", () => switchView(btn.dataset.view));
  });

  document.querySelectorAll("#fileHead [data-sort]").forEach((cell) => {
    cell.addEventListener("click", () => {
      const key = cell.dataset.sort;
      if (state.sortKey === key) state.sortDir = state.sortDir === "asc" ? "desc" : "asc";
      else {
        state.sortKey = key;
        state.sortDir = "asc";
      }
      savePrefs({ sortKey: state.sortKey, sortDir: state.sortDir });
      renderRows();
    });
  });

  $("btnSort").addEventListener("click", (event) => {
    event.stopPropagation();
    showSortMenu($("btnSort"));
  });
  $("btnViewList").addEventListener("click", () => setMode("list"));
  $("btnViewGrid").addEventListener("click", () => setMode("grid"));
  $("btnReload").addEventListener("click", () => loadList());
  $("btnUp").addEventListener("click", () => {
    if (state.path !== "/") navigate(parentOf(state.path));
  });
  $("btnMkdir").addEventListener("click", mkdir);
  $("btnUpload").addEventListener("click", () => $("fileInput").click());
  $("btnEmptyUpload").addEventListener("click", () => $("fileInput").click());
  $("fileInput").addEventListener("change", (event) => {
    uploadFiles(event.target.files);
    event.target.value = "";
  });

  $("checkAll").addEventListener("click", () => {
    const list = applyView(state.items);
    const all = $("checkAll").getAttribute("aria-checked") === "true";
    for (const item of list) {
      if (all) state.selected.delete(item.path);
      else state.selected.add(item.path);
    }
    renderRows();
  });
  $("btnBatchDelete").addEventListener("click", batchDelete);
  $("btnClearSelection").addEventListener("click", clearSelection);

  $("searchInput").addEventListener("input", (event) => {
    const value = event.target.value;
    clearTimeout(searchTimer);
    searchTimer = setTimeout(() => {
      state.filter = value;
      renderRows();
    }, 120);
  });

  $("btnTrashRefresh").addEventListener("click", loadTrash);
  $("btnTrashClear").addEventListener("click", async () => {
    if (!(await confirmBox("清空回收站？其中的文件会被彻底删除，无法恢复。", "清空", true))) return;
    try {
      await api("/api/trash/clear", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({}),
      });
      toast("回收站已清空");
      loadTrash();
      refreshTrashDot();
    } catch (err) {
      toast(err.message, "error");
    }
  });

  $("btnReveal").addEventListener("click", () => {
    const cell = $("davPass");
    const hidden = cell.dataset.hidden === "1";
    cell.dataset.hidden = hidden ? "0" : "1";
    cell.textContent = hidden ? cell.dataset.value : "••••••••";
    $("btnReveal").textContent = hidden ? "隐藏" : "显示";
  });
  $("btnCopyDavUrl").addEventListener("click", () => copyText($("davUrl").dataset.value, "WebDAV 地址"));
  $("btnCopyDavUser").addEventListener("click", () => copyText($("davUser").dataset.value, "用户名"));
  $("btnCopyDavPass").addEventListener("click", () => copyText($("davPass").dataset.value, "应用密码"));

  $("btnMount").addEventListener("click", mountDrive);
  $("btnUnmount").addEventListener("click", unmountDrive);
  $("btnRefreshClients").addEventListener("click", loadClients);
  $("btnClearClients").addEventListener("click", clearClients);
  $("btnCheckUpdate").addEventListener("click", checkUpdate);
  $("btnApplyUpdate").addEventListener("click", applyUpdate);
  $("btnSaveSettings").addEventListener("click", saveSettings);
  $("btnSaveMount").addEventListener("click", saveMountSettings);
  $("setAutoMount").addEventListener("click", () => {
    const node = $("setAutoMount");
    node.setAttribute("aria-checked", node.getAttribute("aria-checked") === "true" ? "false" : "true");
  });
  $("setMountDrive").addEventListener("input", (event) => {
    event.target.value = event.target.value.replace(/[^a-zA-Z]/g, "").slice(0, 1).toUpperCase();
  });

  $("btnTransferClear").addEventListener("click", clearFinishedTransfers);
  $("btnTransferUpload").addEventListener("click", () => $("transferInput").click());
  $("btnTransferEmptyUpload").addEventListener("click", () => $("transferInput").click());
  $("transferInput").addEventListener("change", (event) => {
    uploadFiles(event.target.files);
    event.target.value = "";
  });

  $("btnLogout").addEventListener("click", logout);
  $("btnQrRefresh").addEventListener("click", startQrLogin);
  $("askOk").addEventListener("click", () => closeAsk($("askInput").hidden ? true : $("askInput").value));
  $("askCancel").addEventListener("click", () => closeAsk(null));
  $("askInput").addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      closeAsk($("askInput").value);
    }
  });
  $("askMask").addEventListener("click", (event) => {
    if (event.target === $("askMask")) closeAsk(null);
  });

  $("btnLogRefresh").addEventListener("click", () => loadLogs());
  $("btnLogCopy").addEventListener("click", copyVisibleLogs);
  $("btnLogFollow").addEventListener("click", () => {
    if (logState.follow) setLogFollow(false, false);
    else setLogFollow(true, true);
  });
  $("logLive").addEventListener("change", (event) => {
    logState.live = Boolean(event.target.checked);
    savePrefs({ logLive: logState.live });
    if (logState.live) {
      loadLogs();
      startLogPolling();
    } else {
      stopLogPolling();
    }
  });
  $("logLines").addEventListener("change", (event) => {
    const value = Number(event.target.value);
    if (!LOG_LIMITS.includes(value)) return;
    logState.limit = value;
    savePrefs({ logLimit: value });
    loadLogs();
  });
  $("logFileSelect").addEventListener("change", (event) => {
    logState.file = event.target.value;
    logState.signature = "";
    setLogFollow(true, false);
    loadLogs();
  });
  $("logLevels").addEventListener("click", (event) => {
    const tab = event.target.closest("[data-level]");
    if (!tab) return;
    const level = tab.dataset.level;
    if (logState.level === level) return;
    logState.level = level;
    setLogFollow(false, false);
    renderLogs({ scrollTop: 0 });
  });
  $("logSearch").addEventListener("input", (event) => {
    const value = event.target.value;
    clearTimeout(logState.searchTimer);
    logState.searchTimer = setTimeout(() => {
      logState.query = value;
      setLogFollow(false, false);
      renderLogs({ scrollTop: 0 });
    }, 150);
  });
  $("logViewport").addEventListener("scroll", onLogScroll, { passive: true });

  document.addEventListener("click", (event) => {
    if (!event.target.closest("#ctxMenu")) closeContext();
  });

  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape") {
      closeContext();
      if (!$("askMask").hidden) closeAsk(null);
    }
    if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === "a" && state.view === "drive" && !isEditable(event.target)) {
      event.preventDefault();
      applyView(state.items).forEach((item) => state.selected.add(item.path));
      renderRows();
    }
  });

  const fileScroll = $("fileScroll");
  fileScroll.addEventListener("contextmenu", (event) => {
    if (event.target.closest(".drive-row, .drive-card")) return;
    event.preventDefault();
    showContext(event, null);
  });
  fileScroll.addEventListener("dragover", (event) => event.preventDefault());

  const view = $("view-drive");
  let dragDepth = 0;
  ["dragenter", "dragover"].forEach((name) => {
    view.addEventListener(name, (event) => {
      if (!event.dataTransfer || ![...(event.dataTransfer.types || [])].includes("Files")) return;
      event.preventDefault();
      if (name === "dragenter") dragDepth += 1;
      $("dropMask").hidden = false;
    });
  });
  ["dragleave", "drop"].forEach((name) => {
    view.addEventListener(name, (event) => {
      event.preventDefault();
      dragDepth = Math.max(0, dragDepth - 1);
      if (name === "drop") dragDepth = 0;
      if (dragDepth === 0) $("dropMask").hidden = true;
    });
  });
  view.addEventListener("drop", (event) => {
    if (event.dataTransfer && event.dataTransfer.files.length) uploadFiles(event.dataTransfer.files);
  });

  window.addEventListener("resize", closeContext);
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState !== "visible") return;
    if (state.view === "logs" && logState.live) loadLogs({ background: true });
    else {
      loadStatus({ silent: true });
      if (state.view === "drive") loadQuota({ silent: true });
    }
  });
}

function startStatusPolling() {
  setInterval(() => {
    if (document.visibilityState !== "visible") return;
    if (!state.status) return;
    loadStatus({ silent: true });
    if (state.view === "drive") loadQuota({ silent: true });
  }, STATUS_POLL_MS);
}

/* ---------------- 初始化 ---------------- */

function init() {
  $("logLines").value = String(logState.limit);
  $("logLive").checked = logState.live;
  bind();
  renderCrumb();
  setMode(state.mode, { render: false });
  renderRows();
  document.title = "我的云盘 · CMCD";
  startStatusPolling();
  loadStatus().then(() => {
    const loggedIn = showLoginIfNeeded();
    if (loggedIn) {
      loadQuota({ silent: true });
      loadList();
      refreshTrashDot();
    }
  });
}

init();
