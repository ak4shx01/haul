const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const dialogApi = window.__TAURI__.dialog;

const $ = (s) => document.querySelector(s);
const esc = (s) => String(s ?? "").replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);
const isUrl = (t) => /^https?:\/\/\S+$/i.test((t || "").trim());
const host = (u) => { try { return new URL(u).host; } catch { return ""; } };

/* ---------- formatting ---------- */

function bytes(n) {
  if (n == null) return "—";
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
  return i === 0 ? `${n} B` : `${n.toFixed(n >= 100 ? 0 : 1)} ${u[i]}`;
}
const speed = (n) => `${bytes(n)}/s`;
function duration(s) {
  if (s == null || !isFinite(s)) return "";
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m ${String(s % 60).padStart(2, "0")}s`;
  return `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m`;
}
let HOME = "";
const prettyPath = (p) => {
  let s = String(p || "");
  if (HOME && s.startsWith(HOME)) s = "~" + s.slice(HOME.length);
  return s.split("/").filter(Boolean).join(" › ") || s;
};

/* ---------- categories ---------- */

const CATEGORIES = {
  Video: "mp4 mkv mov avi webm m4v wmv flv ts",
  Audio: "mp3 flac wav m4a aac ogg opus wma",
  Archives: "zip rar 7z tar gz bz2 xz tgz zst",
  Documents: "pdf doc docx xls xlsx ppt pptx txt epub csv md rtf",
  Images: "jpg jpeg png gif webp svg heic bmp tiff avif",
  Programs: "exe msi pkg app deb rpm appimage apk dmg",
  Disk: "iso img",
};
const TYPE_LABEL = { Disk: "Disk images" };
const extOf = (n) => (n.includes(".") ? n.split(".").pop().toLowerCase() : "");
const categoryOf = (n) => Object.keys(CATEGORIES).find((c) => CATEGORIES[c].split(" ").includes(extOf(n))) || "Other";
const icon = (id) => `<svg viewBox="0 0 24 24"><use href="#${id}"/></svg>`;

/* ---------- themes ---------- */

const THEMES = [
  ["system", "System"],
  ["haul-dark", "Haul Dark"], ["haul-light", "Haul Light"],
  ["nord", "Nord"], ["dracula", "Dracula"], ["tokyo-night", "Tokyo Night"],
  ["catppuccin-mocha", "Catppuccin Mocha"], ["catppuccin-latte", "Catppuccin Latte"],
  ["solarized-dark", "Solarized Dark"], ["solarized-light", "Solarized Light"],
  ["gruvbox-dark", "Gruvbox Dark"], ["github-dark", "GitHub Dark"], ["github-light", "GitHub Light"],
];
const lightQuery = matchMedia("(prefers-color-scheme: light)");
let themeChoice = localStorage.getItem("haul-theme") || "system";

function applyTheme(choice) {
  const t = choice === "system" ? (lightQuery.matches ? "haul-light" : "haul-dark") : choice;
  document.documentElement.dataset.theme = t;
}
lightQuery.addEventListener("change", () => applyTheme(themeChoice));

/* ---------- toasts & errors ---------- */

function toast(html, { error = false, actions = [], timeout = 6000 } = {}) {
  const el = document.createElement("div");
  el.className = "toast" + (error ? " error" : "");
  el.innerHTML = `<p>${html}</p>`;
  for (const [label, fn, cls] of actions) {
    const b = document.createElement("button");
    b.className = cls || "ghost";
    b.textContent = label;
    b.onclick = () => { el.remove(); fn && fn(); };
    el.appendChild(b);
  }
  $("#toasts").appendChild(el);
  if (timeout) setTimeout(() => el.remove(), timeout);
  return el;
}

async function call(cmd, args) {
  try {
    return await invoke(cmd, args);
  } catch (e) {
    toast(esc(e), { error: true });
    throw e;
  }
}

/* ---------- state ---------- */

let items = [];
let filter = "all";
let sort = JSON.parse(localStorage.getItem("haul-sort") || '{"key":"state","dir":"asc"}');
let selected = new Set();
let anchor = null;
let layout = document.documentElement.classList.contains("classic") ? "classic" : "modern";
let search = "";
const rowEls = new Map();
const speedHistory = [];

const STATE_RANK = { downloading: 0, verifying: 0, failed: 1, cancelled: 1, queued: 2, paused: 2, completed: 3 };
const UNDO_MS = 10000;
const FILTERS = {
  all: () => true,
  downloading: (d) => d.status === "downloading" || d.status === "verifying",
  upnext: (d) => d.status === "queued" || d.status === "paused",
  done: (d) => d.status === "completed",
  failed: (d) => d.status === "failed",
  incomplete: (d) => d.status !== "completed",
};
const matches = (d) =>
  (filter.startsWith("type:") ? categoryOf(d.file_name) === filter.slice(5) : (FILTERS[filter] || FILTERS.all)(d)) &&
  (!search || d.file_name.toLowerCase().includes(search));
const frac = (d) => (d.status === "completed" ? 1 : d.size ? d.downloaded / d.size : 0);

const SORTERS = {
  name: (a, b) => a.file_name.localeCompare(b.file_name, undefined, { numeric: true }),
  progress: (a, b) => frac(a) - frac(b),
  size: (a, b) => (a.size || 0) - (b.size || 0),
  speed: (a, b) => a.speed - b.speed,
  conns: (a, b) => a.active_connections - b.active_connections,
  eta: (a, b) => (a.eta ?? Infinity) - (b.eta ?? Infinity),
  added: (a, b) => a.added_at - b.added_at,
  // Queued items keep queue order (what runs next); the rest show newest first.
  state: (a, b) => STATE_RANK[a.status] - STATE_RANK[b.status] || (STATE_RANK[a.status] === 2 ? a.order - b.order : b.added_at - a.added_at),
};

function visible() {
  const list = items.filter(matches);
  const fn = SORTERS[sort.key] || SORTERS.state;
  list.sort((a, b) => (sort.dir === "desc" ? -fn(a, b) : fn(a, b)) || b.added_at - a.added_at);
  return list;
}

/* ---------- rendering ---------- */

function statusText(d) {
  switch (d.status) {
    case "downloading":
      if (!d.started) return "Connecting…";
      if (d.retrying > 0 && d.retrying >= d.active_connections) return "Reconnecting…";
      return d.eta != null ? `${duration(d.eta)} left` : "Downloading";
    case "verifying": return "Verifying…";
    case "queued": return d.scheduled ? `Waiting for ${scheduleStart}` : "Queued";
    case "paused": return "Paused";
    case "completed": return "Done";
    case "failed": return d.needs_login ? "Needs sign-in" : d.link_expired ? "Link expired" : d.offline ? "Waiting for network" : "Failed";
    case "cancelled": return "Cancelled";
  }
  return d.status;
}

/** Seconds until a signed link expires, if that's sooner than the download will finish. */
function expiresFirst(d) {
  if (d.status !== "downloading" || !d.link_expires_at || d.eta == null) return null;
  const left = Math.max(0, Math.round((d.link_expires_at - Date.now()) / 1000));
  return left < d.eta ? left : null;
}

function barHTML(d) {
  if (d.status === "cancelled") {
    return d.pending === "cancel" ? `<span class="done-txt">Cancelled ·<a class="lnk" data-act="undo">Undo</a></span>` : "";
  }
  if (d.status === "completed") {
    return d.file_missing ? `<span class="done-txt miss">Missing ·<a class="lnk" data-act="redownload">Download again</a></span>` : "";
  }
  if (!d.size) return d.status === "downloading" ? '<div class="bar indeterminate"><i></i></div>' : '<div class="bar"></div>';
  const live = d.status === "downloading";
  const spans = d.segments.map(([s, e, p]) => [s, Math.min(p, e), live && p < e]).filter(([s, e]) => e > s).sort((a, b) => a[0] - b[0]);
  const merged = [];
  for (const sp of spans) {
    const last = merged[merged.length - 1];
    if (last && sp[0] <= last[1] && !sp[2] && !last[2]) last[1] = Math.max(last[1], sp[1]);
    else merged.push([...sp]);
  }
  return `<div class="bar">${merged.map(([s, e, l]) => `<i class="${l ? "live" : ""}" style="left:${(s / d.size) * 100}%;width:${((e - s) / d.size) * 100}%"></i>`).join("")}</div>`;
}

function createRow(id) {
  const el = document.createElement("div");
  el.className = "tr";
  el.dataset.id = id;
  el.innerHTML = layout === "classic"
    ? `<div class="n"></div><div class="c r size"></div><div class="p"></div><div class="c r"></div><div class="c r"></div><div class="c r"></div>`
    : `<div class="n"></div><div class="p"></div><div class="c r size"></div><div class="c r col-speed"></div><div class="c r col-conns"></div><div class="s"></div>`;
  return el;
}

function addedText(ms) {
  const d = new Date(ms), now = new Date();
  const hm = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  const day = (x) => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime();
  const diff = Math.round((day(now) - day(d)) / 86400000);
  if (diff === 0) return `Today ${hm}`;
  if (diff === 1) return "Yesterday";
  return d.toLocaleDateString([], { day: "numeric", month: "short" });
}

/** Classic progress column: a bar while there's progress to show, otherwise the outcome in words. */
function classicProgress(d) {
  if (d.status === "completed") return d.file_missing
    ? `<span class="ctxt err">Missing ·<a class="lnk" data-act="redownload">Download again</a></span>`
    : `<span class="ctxt ok">Complete</span>`;
  if (d.status === "failed") return `<span class="ctxt err" title="${esc(d.error || "")}">${esc(statusText(d))}</span>`;
  if (d.status === "cancelled") return d.pending === "cancel"
    ? `<span class="ctxt mut">Cancelled ·<a class="lnk" data-act="undo">Undo</a></span>`
    : `<span class="ctxt mut">Cancelled</span>`;
  return barHTML(d) + "<em></em>";
}

function updateClassicRow(el, d) {
  el.className = `tr c6 st-${d.status}${selected.has(d.id) ? " sel" : ""}`;
  const nameHTML = `${icon("c-" + categoryOf(d.file_name))}<b title="${esc(d.file_name)}">${esc(d.file_name)}</b>`;
  if (el.children[0].dataset.v !== nameHTML) { el.children[0].innerHTML = nameHTML; el.children[0].dataset.v = nameHTML; }
  el.children[1].textContent = d.size != null ? bytes(d.size) : d.downloaded ? bytes(d.downloaded) : "—";
  const p = el.children[2];
  const sig = `${d.status}|${d.segments.length}|${d.file_missing}|${d.pending}|${d.status === "failed" ? statusText(d) : ""}`;
  if (p.dataset.sig !== sig) { p.innerHTML = classicProgress(d); p.dataset.sig = sig; }
  else if (p.querySelector(".bar")) {
    const tmp = document.createElement("div");
    tmp.innerHTML = barHTML(d);
    p.firstChild.replaceWith(tmp.firstChild);
  }
  const em = p.querySelector("em");
  if (em) em.textContent = d.size ? `${Math.floor(frac(d) * 100)}%` : "";
  const live = d.status === "downloading" && d.started;
  const sp = el.children[3];
  sp.textContent = live ? speed(d.speed) : ["queued", "paused", "verifying", "downloading"].includes(d.status) ? statusText(d) : "";
  sp.title = d.last_error || "";
  el.children[4].textContent = live && d.eta != null ? duration(d.eta) : live ? "—" : "";
  el.children[5].textContent = addedText(d.added_at);
}

function updateRow(el, d) {
  if (layout === "classic") return updateClassicRow(el, d);
  el.className = `tr st-${d.status}${d.status === "completed" ? " dim" : ""}${selected.has(d.id) ? " sel" : ""}`;
  const cat = categoryOf(d.file_name);
  const nameHTML = `${icon("c-" + cat)}<b title="${esc(d.file_name)}">${esc(d.file_name)}</b>`;
  if (el.children[0].dataset.v !== nameHTML) { el.children[0].innerHTML = nameHTML; el.children[0].dataset.v = nameHTML; }
  const pct = !["completed", "cancelled"].includes(d.status) && d.size ? `${Math.floor(frac(d) * 100)}%` : "";
  const segSig = `${d.status}|${d.segments.length}|${d.file_missing}|${d.pending}`;
  const p = el.children[1];
  if (p.dataset.sig !== segSig) { p.innerHTML = barHTML(d) + `<em></em>`; p.dataset.sig = segSig; }
  else {
    // Same layout: just move the bar ends so the CSS transition can glide.
    const tmp = document.createElement("div");
    tmp.innerHTML = barHTML(d);
    const fresh = tmp.firstChild?.children, cur = p.firstChild?.children;
    if (!fresh || !cur) p.innerHTML = barHTML(d) + `<em></em>`;
    else if (fresh.length === cur.length) for (let i = 0; i < cur.length; i++) cur[i].setAttribute("style", fresh[i].getAttribute("style")), cur[i].className = fresh[i].className;
    else p.firstChild.replaceWith(tmp.firstChild);
  }
  p.lastChild.textContent = pct;
  el.children[2].textContent = d.size != null ? bytes(d.size) : d.downloaded ? bytes(d.downloaded) : "—";
  el.children[3].textContent = d.status === "downloading" && d.started ? speed(d.speed) : "—";
  el.children[4].textContent = d.status === "downloading" && d.started ? d.active_connections : "—";
  el.children[5].textContent = statusText(d);
  el.children[5].title = d.error || d.last_error || "";
  if (d.status === "downloading" && d.retrying > 0 && d.retrying >= d.active_connections) el.children[5].style.color = "var(--red)";
  else el.children[5].style.color = "";
}

function render() {
  const list = visible();
  const rows = $("#rows");
  const keep = new Set(list.map((d) => d.id));
  for (const [id, el] of rowEls) if (!keep.has(id)) { el.remove(); rowEls.delete(id); }
  list.forEach((d, i) => {
    let el = rowEls.get(d.id);
    if (!el) { el = createRow(d.id); rowEls.set(d.id, el); }
    updateRow(el, d);
    if (rows.children[i] !== el) rows.insertBefore(el, rows.children[i] || null);
  });
  for (const id of [...selected]) if (!items.some((d) => d.id === id)) selected.delete(id);

  const empty = $("#empty");
  empty.hidden = list.length > 0;
  empty.innerHTML = items.length
    ? `<p class="big">Nothing here</p><p>No downloads match this filter.</p>`
    : `<p class="big">Nothing downloading</p><p>${layout === "classic" ? "Click New URL" : "Paste a link above"}, press <kbd>⌘V</kbd> anywhere, or drop a link onto this window.</p>`;

  renderSidebar();
  renderHeader();
  renderFooter();
  renderSortMarks();
  if (layout === "classic") { renderToolbar(); renderStatusbar(); }
}

function renderToolbar() {
  const list = sel();
  $("#t-resume").disabled = !list.some((d) => ["paused", "failed", "cancelled"].includes(d.status) && d.pending !== "cancel");
  $("#t-pause").disabled = !list.some((d) => ["downloading", "queued", "verifying"].includes(d.status));
  $("#t-delete").disabled = list.length === 0;
}

let diskFree = null;
function renderStatusbar() {
  const active = items.filter((d) => d.status === "downloading");
  const total = active.reduce((s, d) => s + d.speed, 0);
  $("#sb-count").textContent = `${items.length} download${items.length === 1 ? "" : "s"}`;
  $("#sb-speed").textContent = active.length ? `${active.length} downloading · ${speed(total)}` : "";
  $("#sb-free").textContent = diskFree ? `${bytes(diskFree.free)} free` : "";
  $("#sb-free").classList.toggle("low", !!diskFree && diskFree.free / diskFree.total < 0.08);
}

function setLayout(l) {
  if (l === layout) return;
  layout = l;
  localStorage.setItem("haul-layout", l);
  document.documentElement.classList.toggle("classic", l === "classic");
  for (const el of rowEls.values()) el.remove();
  rowEls.clear();
  if (l === "modern" && ["incomplete"].includes(filter)) filter = "all";
  render();
}

function renderSidebar() {
  for (const a of document.querySelectorAll("#status-nav a, #classic-nav a")) {
    const n = items.filter(FILTERS[a.dataset.f]).length;
    a.querySelector("span").textContent = n || "";
    a.classList.toggle("on", filter === a.dataset.f);
  }
  const counts = {};
  for (const d of items) { const c = categoryOf(d.file_name); counts[c] = (counts[c] || 0) + 1; }
  const order = ["Video", "Audio", "Archives", "Documents", "Programs", "Images", "Disk", "Other"].filter((c) => counts[c] || layout === "classic");
  $("#types-h").hidden = order.length === 0;
  $("#types-h").textContent = layout === "classic" ? "Categories" : "Types";
  const html = order.map((c) => `<a data-f="type:${c}" class="${filter === "type:" + c ? "on" : ""}">${icon("c-" + c)}${TYPE_LABEL[c] || c}<span>${counts[c] || ""}</span></a>`).join("");
  const nav = $("#type-nav");
  if (nav.dataset.v !== html) { nav.innerHTML = html; nav.dataset.v = html; }
}

function renderHeader() {
  const active = items.filter((d) => d.status === "downloading");
  const total = active.reduce((s, d) => s + d.speed, 0);
  $("#total-speed").textContent = speed(total);
  const queued = items.filter((d) => d.status === "queued").length;
  $("#total-sub").textContent = active.length ? `${active.length} downloading` : queued ? `${queued} waiting` : "idle";
  const running = items.some((d) => ["downloading", "queued", "verifying"].includes(d.status));
  const paused = items.some((d) => d.status === "paused");
  const btn = $("#toggle-all");
  btn.hidden = !running && !paused;
  btn.textContent = running ? "Pause all" : "Resume all";
}

function drawSpark() {
  const h = speedHistory, n = 60;
  const max = Math.max(1, ...h);
  const pts = h.map((v, i) => [(80 * (n - h.length + i)) / (n - 1), 26 - (v / max) * 22]);
  const idle = h.every((v) => v === 0);
  $("#spark").style.visibility = idle ? "hidden" : "";
  if (pts.length < 2 || idle) { $("#spark-line").setAttribute("d", ""); $("#spark-fill").setAttribute("d", ""); return; }
  const line = pts.map(([x, y], i) => `${i ? "L" : "M"}${x.toFixed(1)} ${y.toFixed(1)}`).join(" ");
  $("#spark-line").setAttribute("d", line);
  $("#spark-fill").setAttribute("d", `${line} L80 28 L${pts[0][0].toFixed(1)} 28Z`);
}

function renderSortMarks() {
  for (const th of document.querySelectorAll("#th [data-sort], #thc [data-sort]")) {
    if (th.dataset.sort === sort.key && sort.key !== "state") th.dataset.dir = sort.dir;
    else delete th.dataset.dir;
  }
}

/* ---------- actions ---------- */

const byId = (id) => items.find((d) => d.id === id);
const sel = () => [...selected].map(byId).filter(Boolean);
let selfCopied = "";

function actionsFor(d) {
  const a = [];
  const id = d.id;
  if (d.status === "cancelled") {
    if (d.pending === "cancel") a.push({ label: "Undo", run: () => call("undo", { id }), primary: true });
    else a.push({ label: "Retry", run: () => call("resume", { id }), primary: true });
    a.push({ label: "Copy link", key: "⌘C", run: () => copyLink(d), menuOnly: true });
    a.push({ label: "Remove", key: "⌫", run: () => removeWithUndo([d]), danger: true });
    return a;
  }
  if (d.scheduled) a.push({ label: "Start now", run: () => call("start_now", { id }), primary: true });
  if (["downloading", "queued", "verifying"].includes(d.status)) a.push({ label: "Pause", key: "Space", run: () => call("pause", { id }) });
  if (d.status === "paused") a.push({ label: "Resume", key: "Space", run: () => call("resume", { id }), primary: true });
  if (d.status === "failed" && d.needs_login) a.push({ label: "Sign in…", run: () => openLogin(d.error, d.url, (l) => call("sign_in", { id, ...l })), primary: true });
  if (d.status === "failed" && d.link_expired) a.push({ label: "Paste new link…", run: () => openRefresh(d), primary: true });
  if (d.status === "failed") a.push({ label: "Retry", run: () => call("resume", { id }), primary: !d.link_expired && !d.needs_login });
  if (d.status !== "completed" && !(d.status === "failed" && d.link_expired)) a.push({ label: "Change link…", run: () => openRefresh(d), menuOnly: d.status !== "failed" });
  if (d.status === "completed" && d.file_missing) a.push({ label: "Download again", run: () => call("redownload", { id }), primary: true });
  if (d.status === "completed" && !d.file_missing) a.push({ label: "Open", key: "↩", run: () => call("open_file", { id }), primary: true });
  if ((d.status === "completed" && !d.file_missing) || (d.status !== "completed" && d.started)) a.push({ label: "Show in Finder", key: "⌘R", run: () => call("reveal", { id }) });
  if (d.status === "queued" || d.status === "paused") a.push({ label: "Move to top", run: () => call("move_to_top", { id }) });
  if (d.status !== "completed") a.push({ label: "Speed & connections…", run: () => openLimits(d), menuOnly: true });
  if (["downloading", "queued", "verifying", "paused"].includes(d.status) || (d.status === "failed" && d.started))
    a.push({ label: "Cancel", run: () => call("cancel", { id }) });
  a.push({ label: "Copy link", key: "⌘C", run: () => copyLink(d), menuOnly: true });
  if (d.status === "completed" && !d.file_missing) a.push({ label: "Move to Trash", key: "⌘⌫", run: () => removeWithUndo([d], true), danger: true, menuOnly: true });
  a.push({ label: d.status === "completed" ? "Remove from list" : "Remove", key: "⌫", run: () => removeWithUndo([d]), danger: true });
  return a;
}

function bulkActions(list) {
  const ids = list.map((d) => d.id);
  const a = [];
  if (list.some((d) => ["downloading", "queued", "verifying"].includes(d.status))) a.push({ label: "Pause", key: "Space", run: () => ids.forEach((id) => call("pause", { id })) });
  if (list.some((d) => ["paused", "failed"].includes(d.status))) a.push({ label: "Resume", key: "Space", run: () => ids.forEach((id) => call("resume", { id })), primary: true });
  if (list.some((d) => ["downloading", "queued", "verifying", "paused"].includes(d.status))) a.push({ label: "Cancel", run: () => ids.forEach((id) => call("cancel", { id })) });
  a.push({ label: `Remove ${list.length}`, key: "⌫", run: () => removeWithUndo(list), danger: true });
  return a;
}

async function copyLink(d) {
  selfCopied = d.url;
  try { await navigator.clipboard.writeText(d.url); toast("Link copied", { timeout: 1500 }); }
  catch { toast("Couldn't copy the link", { error: true }); }
}

function renderFooter() {
  const list = sel();
  const info = $("#foot-info"), acts = $("#foot-acts");
  const sep = '<span class="sep">·</span>';
  let actions = [];
  if (list.length === 0) {
    const done = items.filter((d) => d.status === "completed").length;
    info.innerHTML = items.length ? `${items.length} item${items.length === 1 ? "" : "s"}${done ? sep + done + " done" : ""}` : "";
    actions = done ? [{ label: "Clear finished", run: () => call("clear_completed") }] : [];
  } else if (list.length === 1) {
    const d = list[0];
    const parts = [`<b>${esc(d.file_name)}</b>`];
    if (d.status === "failed" && d.offline) parts.push(`<span class="err" title="${esc(d.error)}">No connection · resumes by itself when it's back</span>`);
    else if (d.status === "failed") parts.push(`<span class="err" title="${esc(d.error)}">${esc((d.error || "failed").split(" — ")[0])}</span>`);
    else if (d.size) parts.push(`${bytes(d.status === "completed" ? d.size : d.downloaded)} of ${bytes(d.size)}`);
    if (d.status === "downloading" && d.retrying > 0 && d.last_error) parts.push(`<span class="err">${esc(d.last_error)}</span>`);
    const exp = expiresFirst(d);
    if (exp != null) parts.push(`<span class="err">Link expires in ${duration(exp)}, before this finishes · click the download again in your browser to renew it</span>`);
    parts.push(esc(host(d.url)));
    if (d.status === "completed" && d.checksum) parts.push("checksum ✓");
    info.innerHTML = parts.join(sep);
    actions = actionsFor(d).filter((a) => !a.menuOnly);
  } else {
    const total = list.reduce((s, d) => s + (d.size || 0), 0);
    info.innerHTML = `<b>${list.length} selected</b>${sep}${bytes(total)}`;
    actions = bulkActions(list);
  }
  const sig = JSON.stringify(actions.map((a) => [a.label, a.primary, a.danger])) + [...selected].join();
  if (acts.dataset.sig === sig) return;
  acts.dataset.sig = sig;
  acts.innerHTML = "";
  for (const a of actions) {
    const b = document.createElement("button");
    b.className = a.primary ? "primary" : a.danger ? "danger" : "ghost";
    b.textContent = a.label;
    b.onclick = a.run;
    acts.appendChild(b);
  }
}

/* ---------- selection, menu, keyboard ---------- */

function select(id, { toggle = false, range = false } = {}) {
  if (range && anchor) {
    const ids = visible().map((d) => d.id);
    const [a, b] = [ids.indexOf(anchor), ids.indexOf(id)].sort((x, y) => x - y);
    if (a >= 0 && b >= 0) selected = new Set(ids.slice(a, b + 1));
  } else if (toggle) {
    selected.has(id) ? selected.delete(id) : selected.add(id);
    anchor = id;
  } else {
    selected = new Set([id]);
    anchor = id;
  }
  render();
}

$("#rows").addEventListener("mousedown", (e) => {
  const row = e.target.closest(".tr");
  if (!row) { if (e.button === 0) { selected.clear(); render(); } return; }
  if (e.button === 2 && selected.has(row.dataset.id)) return;
  select(row.dataset.id, { toggle: e.metaKey, range: e.shiftKey });
});
$("#rows").addEventListener("click", (e) => {
  const act = e.target.closest("[data-act]");
  if (!act) return;
  const id = act.closest(".tr").dataset.id;
  if (act.dataset.act === "redownload") call("redownload", { id });
  if (act.dataset.act === "undo") call("undo", { id });
});
$("#rows").addEventListener("dblclick", (e) => {
  const d = byId(e.target.closest(".tr")?.dataset.id);
  if (!d) return;
  if (d.status === "completed" && !d.file_missing) call("open_file", { id: d.id });
  else if (d.status === "paused" || d.status === "failed") call("resume", { id: d.id });
});

const menu = $("#menu");
function showMenu(x, y) {
  const list = sel();
  if (!list.length) return;
  const actions = list.length === 1 ? actionsFor(list[0]) : bulkActions(list);
  menu.innerHTML = "";
  actions.forEach((a, i) => {
    if (a.danger && i > 0) menu.appendChild(document.createElement("hr"));
    const it = document.createElement("div");
    if (a.danger) it.className = "danger";
    it.innerHTML = `<span>${esc(a.label)}</span>${a.key ? `<kbd>${a.key}</kbd>` : ""}`;
    it.onclick = () => { hideMenu(); a.run(); };
    menu.appendChild(it);
  });
  menu.hidden = false;
  const r = menu.getBoundingClientRect();
  menu.style.left = Math.min(x, innerWidth - r.width - 8) + "px";
  menu.style.top = Math.min(y, innerHeight - r.height - 8) + "px";
}
const hideMenu = () => (menu.hidden = true);
document.addEventListener("contextmenu", (e) => {
  if (e.target.closest("input")) return;
  e.preventDefault();
  if (e.target.closest(".tr")) showMenu(e.clientX, e.clientY);
});
document.addEventListener("mousedown", (e) => { if (!menu.contains(e.target)) hideMenu(); });
window.addEventListener("blur", hideMenu);

document.addEventListener("keydown", (e) => {
  if (e.metaKey && e.key === ",") { e.preventDefault(); openSettings(); return; }
  if (e.metaKey && e.key === "n" && !document.querySelector("dialog[open]")) { e.preventDefault(); openNewUrl(); return; }
  if (e.metaKey && e.key === "f" && layout === "classic") { e.preventDefault(); $("#t-search").focus(); return; }
  if (document.querySelector("dialog[open]") || e.target.closest("input")) return;
  if (e.key === "Escape") { hideMenu(); selected.clear(); render(); return; }
  const ids = visible().map((d) => d.id);
  if (e.key === "ArrowDown" || e.key === "ArrowUp") {
    e.preventDefault();
    const cur = anchor ? ids.indexOf(anchor) : -1;
    const next = ids[Math.max(0, Math.min(ids.length - 1, cur + (e.key === "ArrowDown" ? 1 : -1)))];
    if (next) { select(next, { range: e.shiftKey }); rowEls.get(next)?.scrollIntoView({ block: "nearest" }); if (!e.shiftKey) anchor = next; }
    return;
  }
  if (e.metaKey && e.key === "a") { e.preventDefault(); selected = new Set(ids); render(); return; }
  const list = sel();
  if (!list.length) return;
  const one = list.length === 1 ? list[0] : null;
  if (e.key === " ") {
    e.preventDefault();
    const pause = list.some((d) => ["downloading", "queued", "verifying"].includes(d.status));
    list.forEach((d) => call(pause ? "pause" : "resume", { id: d.id }));
  } else if (e.key === "Backspace" || e.key === "Delete") {
    e.preventDefault();
    const trash = e.metaKey && list.every((d) => d.status === "completed" && !d.file_missing);
    removeWithUndo(list, trash);
  } else if (e.key === "Enter" && one?.status === "completed" && !one.file_missing) {
    call("open_file", { id: one.id });
  } else if (e.metaKey && e.key === "r" && one) {
    e.preventDefault();
    call("reveal", { id: one.id });
  } else if (e.metaKey && e.key === "c" && one && !window.getSelection().toString()) {
    copyLink(one);
  }
});

/* ---------- sidebar & sort ---------- */

document.querySelector(".side").addEventListener("click", (e) => {
  const a = e.target.closest("a[data-f]");
  if (!a) return;
  filter = a.dataset.f;
  render();
});
const sortClick = (e) => {
  const k = e.target.closest("[data-sort]")?.dataset.sort;
  if (!k) return;
  if (sort.key === k && k !== "state") sort.dir = sort.dir === "asc" ? "desc" : "asc";
  else sort = { key: k, dir: k === "name" || k === "state" ? "asc" : "desc" };
  localStorage.setItem("haul-sort", JSON.stringify(sort));
  render();
};
$("#th").addEventListener("click", sortClick);
$("#thc").addEventListener("click", sortClick);

/* ---------- classic toolbar ---------- */

function openNewUrl() {
  const dlg = $("#newurl-dialog");
  $("#nu-url").value = "";
  navigator.clipboard.readText().then((t) => { if (isUrl(t) && !$("#nu-url").value) { $("#nu-url").value = t.trim(); $("#nu-url").select(); } }).catch(() => {});
  dlg.showModal();
  $("#nu-url").focus();
}
$("#nu-go").addEventListener("click", (e) => {
  e.preventDefault();
  const url = $("#nu-url").value.trim();
  if (!isUrl(url)) { toast("That doesn't look like an http(s) link.", { error: true }); return; }
  $("#newurl-dialog").close();
  openAdd(url);
});
$("#t-new").addEventListener("click", openNewUrl);
$("#t-resume").addEventListener("click", () => sel().forEach((d) => call("resume", { id: d.id })));
$("#t-pause").addEventListener("click", () => sel().forEach((d) => call("pause", { id: d.id })));
$("#t-delete").addEventListener("click", () => { const l = sel(); if (l.length) removeWithUndo(l); });
$("#t-settings").addEventListener("click", () => openSettings());
$("#t-quit").addEventListener("click", () => call("request_quit_cmd"));
$("#t-search").addEventListener("input", (e) => { search = e.target.value.trim().toLowerCase(); render(); });
$("#toggle-all").addEventListener("click", () => call($("#toggle-all").textContent === "Pause all" ? "pause_all" : "resume_all"));

/* ---------- disk meter ---------- */

async function refreshDisk() {
  try {
    const [info, s] = await Promise.all([invoke("disk_info"), invoke("get_settings")]);
    if (info.free == null || !info.total) return;
    $("#disk").hidden = false;
    $("#disk-name").textContent = prettyPath(s.download_dir).split(" › ").pop() || "Downloads";
    $("#disk-fill").style.width = `${((info.total - info.free) / info.total) * 100}%`;
    $("#disk-text").textContent = `${bytes(info.free)} free of ${bytes(info.total)}`;
    $("#disk").classList.toggle("low", info.free / info.total < 0.08);
    diskFree = info;
    if (layout === "classic") renderStatusbar();
  } catch {}
}

/* ---------- add flow ---------- */

let probed = null;
let addDir = null;

function ago(ms) {
  const s = (Date.now() - ms) / 1000;
  if (s < 90) return "just now";
  if (s < 3600) return `${Math.round(s / 60)} minutes ago`;
  if (s < 86400) return `${Math.round(s / 3600)} hours ago`;
  if (s < 172800) return "yesterday";
  return new Date(ms).toLocaleDateString(undefined, { day: "numeric", month: "short", year: s > 300 * 86400 ? "numeric" : undefined });
}

/** One line on the entry a new download would repeat. */
function dupText(dup) {
  if (dup.status === "completed") {
    const size = dup.size != null ? ` (${bytes(dup.size)})` : "";
    return `You downloaded <b>${esc(dup.file_name)}</b>${size} ${dup.finished_at ? ago(dup.finished_at) : ""} to ${esc(prettyPath(dup.dir))}.`;
  }
  const where = dup.status === "downloading" && dup.size ? `downloading, ${Math.floor((dup.downloaded / dup.size) * 100)}% done` : dup.status;
  return `<b>${esc(dup.file_name)}</b> is already in your list (${esc(where)}).`;
}

/* Browser downloads that repeat something are held in the backend until answered here. */
const dupQueue = [];
function nextDup() {
  const dlg = $("#dup-dialog");
  if (dlg.open || !dupQueue.length) return;
  const { token, existing } = dupQueue[0];
  const done = existing.status === "completed";
  $("#dup-title").textContent = done ? "Already downloaded" : "Already in your list";
  $("#dup-body").innerHTML = dupText(existing) + " Download it again as a second copy?";
  $("#dup-show").textContent = done ? "Show in Finder" : "Show it";
  $("#dup-show").onclick = () => {
    if (done) call("reveal", { id: existing.id });
    else { filter = "all"; selected = new Set([existing.id]); anchor = existing.id; render(); }
    dlg.close("cancel");
  };
  dlg.onclose = () => {
    dupQueue.shift();
    call("answer_duplicate", { token, download: dlg.returnValue === "go" });
    nextDup();
  };
  dlg.returnValue = "";
  dlg.showModal();
  $("#dup-go").focus();
}

function renderSpace() {
  const size = probed.size, free = probed.free_space;
  const box = $("#f-space");
  if (size == null || free == null) { box.hidden = true; return; }
  box.hidden = false;
  const fits = size <= free;
  $("#f-space-lbl").innerHTML = fits
    ? `<b>${bytes(size)}</b> needed · <b>${bytes(free)}</b> free`
    : `<b>${bytes(free)}</b> free of <b>${bytes(size)}</b> needed`;
  if (fits) {
    // Show the file as a share of free space so you can see what's left afterwards.
    $("#f-fit").style.cssText = `left:0;width:${(size / free) * 100}%`;
    $("#f-short").style.cssText = "width:0";
    $("#f-space-l").textContent = "this download";
    $("#f-space-r").textContent = `${bytes(free - size)} left after`;
    $("#f-space-r").style.color = "";
  } else {
    const ok = (free / size) * 100;
    $("#f-fit").style.cssText = `left:0;width:${ok}%`;
    $("#f-short").style.cssText = `left:${ok}%;width:${100 - ok}%`;
    $("#f-space-l").textContent = "fits";
    $("#f-space-r").textContent = `${bytes(size - free)} short`;
    $("#f-space-r").style.color = "var(--red)";
  }
  const warn = $("#f-space-warn");
  warn.hidden = fits;
  warn.innerHTML = fits ? "" : `Doesn't fit — you need <b>${bytes(size - free)}</b> more. Pick a folder on another drive, or free up space first.`;
  const start = $("#f-start");
  start.disabled = false;
  start.textContent = fits ? (probed.page ? "Save page anyway" : probed.duplicate ? "Download again" : "Start download") : "Choose another folder…";
  start.dataset.mode = fits ? "start" : "pick";
}

async function openAdd(url) {
  url = url.trim();
  if (!isUrl(url)) { toast("That doesn't look like an http(s) link.", { error: true }); return; }
  const dlg = $("#add-dialog");
  probed = null;
  addDir = null;
  dlg.dataset.url = url;
  $("#probe-status").hidden = false;
  $("#probe-status").textContent = `Checking ${host(url)}…`;
  $("#probe-body").hidden = true;
  $("#f-start").disabled = true;
  $("#f-start").textContent = "Start download";
  const s = await call("get_settings");
  $("#f-conn").value = s.connections;
  $("#f-conn-out").textContent = s.connections;
  $("#f-sum").value = "";
  dlg.querySelector("details").open = false;
  if (!dlg.open) dlg.showModal();
  try {
    const p = await invoke("probe", { url });
    if (dlg.dataset.url !== url) return;
    probed = p;
    addDir = p.dir;
    $("#probe-status").hidden = true;
    $("#probe-body").hidden = false;
    $("#a-cat").innerHTML = icon("c-" + categoryOf(p.file_name));
    $("#f-name").value = p.file_name;
    $("#f-sub").textContent = [p.size != null ? bytes(p.size) : "unknown size", p.resumable ? "resumable" : "can't resume", p.resumable ? `${s.connections} connections` : "1 connection"].join(" · ");
    $("#f-dir-text").textContent = prettyPath(p.dir);
    $("#f-conn").disabled = !p.resumable;
    $("#f-dup-warn").hidden = !p.duplicate;
    $("#f-dup-warn").innerHTML = p.duplicate ? dupText(p.duplicate) : "";
    renderSpace();
    if (p.size == null || p.free_space == null) { $("#f-start").disabled = false; $("#f-start").dataset.mode = "start"; }
    $("#f-page-warn").hidden = !p.page;
    if (p.page) {
      $("#f-start").textContent = "Save page anyway";
      $("#f-start").classList.replace("primary", "ghost");
      $("#f-page-open").onclick = () => { call("open_in_browser", { url }); dlg.close(); };
      $("#f-page-open").focus();
    } else {
      $("#f-start").classList.replace("ghost", "primary");
      $("#f-start").focus();
    }
  } catch (e) {
    if (dlg.dataset.url !== url) return;
    const login = String(e).match(/^LOGIN: (.*)/);
    $("#probe-status").innerHTML = `<span class="warn" style="display:block">${esc(login ? login[1] : e)}</span>`
      + (login ? `<button type="button" class="primary" id="probe-login">Sign in…</button>` : "");
    if (login) $("#probe-login").onclick = () => openLogin(login[1], url, async (l) => { await invoke("set_login", { url, ...l }); openAdd(url); });
  }
}

/** `submit` gets {user, password, remember} and throws to keep the dialog open. */
function openLogin(why, url, submit) {
  const dlg = $("#login-dialog");
  $("#lg-body").textContent = `${host(url)}: ${why || "the site needs a username and password"}.`;
  $("#lg-user").value = "";
  $("#lg-pass").value = "";
  $("#lg-err").hidden = true;
  $("#lg-go").onclick = async (e) => {
    e.preventDefault();
    $("#lg-go").disabled = true;
    try {
      await submit({ user: $("#lg-user").value, password: $("#lg-pass").value, remember: $("#lg-remember").checked });
      dlg.close();
    } catch (err) {
      $("#lg-err").hidden = false;
      $("#lg-err").textContent = err;
    } finally {
      $("#lg-go").disabled = false;
    }
  };
  dlg.showModal();
  $("#lg-user").focus();
}

function openLimits(d) {
  const dlg = $("#limits-dialog");
  const fixed = d.started && !d.resumable;
  $("#lm-body").textContent = d.file_name;
  $("#lm-conn").value = d.connections;
  $("#lm-conn").disabled = fixed;
  $("#lm-limit-on").checked = d.speed_limit_kbps > 0;
  $("#lm-limit").value = d.speed_limit_kbps > 0 ? +(d.speed_limit_kbps / 1024).toFixed(1) : 2;
  $("#lm-limit").disabled = !d.speed_limit_kbps;
  $("#lm-hint").textContent = fixed
    ? "This server doesn't allow splitting the file, so it uses one connection."
    : "Applies right away, and is kept when you pause and resume.";
  $("#lm-go").onclick = async (e) => {
    e.preventDefault();
    const mbps = Math.max(0.1, Number($("#lm-limit").value) || 0);
    await call("set_download_limits", {
      id: d.id,
      connections: Math.min(32, Math.max(1, Math.round(Number($("#lm-conn").value) || 1))),
      speedLimitKbps: $("#lm-limit-on").checked ? Math.round(mbps * 1024) : 0,
    });
    dlg.close();
  };
  dlg.showModal();
}
$("#lm-limit-on").addEventListener("change", (e) => ($("#lm-limit").disabled = !e.target.checked));

async function pickAddFolder() {
  const dir = await dialogApi.open({ directory: true, defaultPath: addDir || undefined });
  if (!dir || !probed) return;
  addDir = dir;
  $("#f-dir-text").textContent = prettyPath(dir);
  try {
    const p = await invoke("probe", { url: $("#add-dialog").dataset.url, dir });
    probed.free_space = p.free_space;
  } catch {}
  renderSpace();
}

$("#f-conn").addEventListener("input", (e) => ($("#f-conn-out").textContent = e.target.value));
$("#f-pick").addEventListener("click", pickAddFolder);
$("#f-start").addEventListener("click", async (e) => {
  e.preventDefault();
  if (!probed) return;
  if (e.currentTarget.dataset.mode === "pick") return pickAddFolder();
  const name = $("#f-name").value.trim();
  try {
    await call("add", {
      url: $("#add-dialog").dataset.url,
      dir: addDir,
      fileName: name && name !== probed.file_name ? name : null,
      connections: probed.resumable ? Number($("#f-conn").value) : 1,
      checksum: $("#f-sum").value.trim() || null,
      force: !!probed.duplicate,
    });
    $("#add-dialog").close();
    $("#url").value = "";
    filter = "all";
    render();
  } catch {}
});
$("#add-form").addEventListener("submit", (e) => { e.preventDefault(); openAdd($("#url").value); });

/* ---------- remove / refresh ---------- */

function removeWithUndo(list, trash = false) {
  const ids = list.map((d) => d.id);
  for (const d of list) call("remove_soon", { id: d.id, deleteFile: trash && d.status === "completed" });
  selected.clear();
  const what = list.length === 1 ? `<b>${esc(list[0].file_name)}</b>` : `${list.length} downloads`;
  toast(`${trash ? "Moved to Trash" : "Removed"} ${what}`, {
    actions: [["Undo", () => ids.forEach((id) => call("undo", { id })), "primary"]],
    timeout: UNDO_MS,
  });
}

function openRefresh(d) {
  const dlg = $("#refresh-dialog");
  const expired = d.status === "failed" && d.link_expired;
  $("#rf-title").textContent = expired ? "Paste a fresh link" : "Change link";
  $("#rf-body").textContent = (expired
    ? "The server stopped accepting the old link. Paste a new one for the same file — "
    : "Use another link for the same file, like a mirror or a freshly signed URL — ")
    + "Haul checks it's really the same file and keeps everything already downloaded.";
  $("#rf-go").textContent = d.status === "downloading" ? "Switch link" : "Continue download";
  $("#rf-url").value = "";
  $("#rf-err").hidden = true;
  $("#rf-go").onclick = async (e) => {
    e.preventDefault();
    $("#rf-go").disabled = true;
    $("#rf-err").hidden = true;
    try {
      await invoke("refresh_url", { id: d.id, url: $("#rf-url").value.trim() });
      dlg.close();
    } catch (err) {
      $("#rf-err").hidden = false;
      $("#rf-err").textContent = err;
    } finally {
      $("#rf-go").disabled = false;
    }
  };
  dlg.showModal();
}

/* ---------- settings ---------- */

let settingsDir = "";
let savedTheme = themeChoice;
let loadedSettings = {};
let scheduleStart = "01:00";
let popupPos = "top-right";
const setPos = (p) => {
  popupPos = p;
  for (const b of document.querySelectorAll("#s-pos button")) b.classList.toggle("on", b.dataset.pos === p);
};
$("#s-pos").addEventListener("click", (e) => { const b = e.target.closest("button"); if (b) setPos(b.dataset.pos); });

function renderThemeGrid() {
  $("#theme-grid").innerHTML = THEMES.map(([id, name]) => `
    <button type="button" class="swatch${id === "system" ? " system" : ""}${id === themeChoice ? " on" : ""}" data-t="${id}">
      <div class="pv"${id === "system" ? "" : ` data-theme="${id}"`}>
        <div class="sb"><i></i><i></i><i></i></div>
        <div class="ct"><div class="ln"><u></u><s></s></div><div class="ln"><u></u><s></s></div><div class="ln"><u></u><s></s></div></div>
      </div>
      <span class="name">${name}</span>
    </button>`).join("");
}
$("#theme-grid").addEventListener("click", (e) => {
  const b = e.target.closest(".swatch");
  if (!b) return;
  themeChoice = b.dataset.t;
  applyTheme(themeChoice);
  for (const s of document.querySelectorAll(".swatch")) s.classList.toggle("on", s === b);
});

async function openSettings() {
  const s = await call("get_settings");
  loadedSettings = s;
  savedTheme = themeChoice = s.theme || "system";
  renderThemeGrid();
  setPos(s.progress_window_position || "top-right");
  $("#s-pos").classList.toggle("off", !s.show_progress_window);
  settingsDir = s.download_dir;
  $("#s-dir-text").textContent = prettyPath(settingsDir);
  $("#s-max").value = s.max_concurrent;
  $("#s-conn").value = s.connections;
  $("#s-limit-on").checked = s.speed_limit_kbps > 0;
  $("#s-limit").value = s.speed_limit_kbps > 0 ? +(s.speed_limit_kbps / 1024).toFixed(1) : 5;
  $("#s-limit").disabled = !s.speed_limit_kbps;
  $("#s-sort").checked = s.sort_by_type;
  $("#s-clip").checked = s.clipboard_watch;
  $("#s-popup").checked = s.show_progress_window;
  $("#s-popup-pause").checked = s.progress_window_close_pauses;
  $("#s-popup-pause").disabled = !s.show_progress_window;
  $("#s-popup-top").checked = s.progress_window_on_top;
  $("#s-popup-top").disabled = !s.show_progress_window;
  $("#s-notify").checked = s.notify_on_finish;
  $("#s-sched").checked = s.schedule_enabled;
  $("#s-sched-start").value = s.schedule_start;
  $("#s-sched-stop").value = s.schedule_stop;
  $("#s-done").value = s.when_done;
  $("#s-menubar").checked = s.menu_bar;
  $("#s-login").checked = s.open_at_login;
  $("#s-layout").value = s.layout || "classic";
  $("#s-done-dlg").checked = s.completion_dialog;
  $("#s-done-dlg-row").hidden = $("#s-layout").value !== "classic";
  $("#s-ua").value = s.user_agent;
  $("#s-menubar-speed").checked = s.menu_bar_dot;
  $("#s-menubar-speed").disabled = !s.menu_bar;
  const dlg = $("#settings-dialog");
  dlg.onclose = () => { if (dlg.returnValue !== "saved") { themeChoice = savedTheme; applyTheme(themeChoice); } };
  dlg.returnValue = "";
  dlg.showModal();
  dlg.querySelector(".swatch.on")?.focus();
}
$("#open-settings").addEventListener("click", openSettings);
$("#s-popup").addEventListener("change", (e) => {
  $("#s-popup-pause").disabled = !e.target.checked;
  $("#s-popup-top").disabled = !e.target.checked;
  $("#s-pos").classList.toggle("off", !e.target.checked);
});
$("#s-limit-on").addEventListener("change", (e) => ($("#s-limit").disabled = !e.target.checked));
$("#s-ua-reset").addEventListener("click", () => ($("#s-ua").value = ""));
$("#s-menubar").addEventListener("change", (e) => ($("#s-menubar-speed").disabled = !e.target.checked));
$("#s-layout").addEventListener("change", (e) => ($("#s-done-dlg-row").hidden = e.target.value !== "classic"));
$("#s-pick").addEventListener("click", async () => {
  const dir = await dialogApi.open({ directory: true, defaultPath: settingsDir || undefined });
  if (dir) { settingsDir = dir; $("#s-dir-text").textContent = prettyPath(dir); }
});
$("#s-save").addEventListener("click", async (e) => {
  e.preventDefault();
  const clamp = (v, lo, hi) => Math.min(hi, Math.max(lo, Math.round(Number(v) || lo)));
  const mbps = Math.max(0.1, Number($("#s-limit").value) || 0);
  await call("set_settings", {
    settings: {
      ...loadedSettings,
      progress_window_position: popupPos,
      download_dir: settingsDir,
      max_concurrent: clamp($("#s-max").value, 1, 16),
      connections: clamp($("#s-conn").value, 1, 32),
      speed_limit_kbps: $("#s-limit-on").checked ? Math.round(mbps * 1024) : 0,
      sort_by_type: $("#s-sort").checked,
      clipboard_watch: $("#s-clip").checked,
      theme: themeChoice,
      show_progress_window: $("#s-popup").checked,
      progress_window_close_pauses: $("#s-popup-pause").checked,
      progress_window_on_top: $("#s-popup-top").checked,
      notify_on_finish: $("#s-notify").checked,
      schedule_enabled: $("#s-sched").checked,
      schedule_start: $("#s-sched-start").value || "01:00",
      schedule_stop: $("#s-sched-stop").value || "07:00",
      when_done: $("#s-done").value,
      menu_bar: $("#s-menubar").checked,
      menu_bar_dot: $("#s-menubar-speed").checked,
      open_at_login: $("#s-login").checked,
      layout: $("#s-layout").value,
      completion_dialog: $("#s-done-dlg").checked,
      user_agent: $("#s-ua").value.trim(),
    },
  });
  scheduleStart = $("#s-sched-start").value || "01:00";
  setLayout($("#s-layout").value);
  localStorage.setItem("haul-theme", themeChoice);
  savedTheme = themeChoice;
  $("#settings-dialog").returnValue = "saved";
  $("#settings-dialog").close("saved");
  refreshDisk();
});

/* ---------- paste, drop, clipboard ---------- */

document.addEventListener("paste", (e) => {
  if (e.target.closest("input, dialog")) return;
  const text = e.clipboardData.getData("text");
  if (isUrl(text)) { e.preventDefault(); openAdd(text); }
});

let dragDepth = 0;
document.addEventListener("dragenter", (e) => { e.preventDefault(); dragDepth++; document.body.classList.add("dragging"); });
document.addEventListener("dragleave", () => { if (--dragDepth <= 0) { dragDepth = 0; document.body.classList.remove("dragging"); } });
document.addEventListener("dragover", (e) => e.preventDefault());
document.addEventListener("drop", (e) => {
  e.preventDefault();
  dragDepth = 0;
  document.body.classList.remove("dragging");
  const text = (e.dataTransfer.getData("text/uri-list") || e.dataTransfer.getData("text/plain") || "").split("\n")[0];
  if (isUrl(text)) openAdd(text);
});

let clipToast = null;
listen("clipboard-url", (ev) => {
  const url = ev.payload;
  if (url === selfCopied || document.querySelector("dialog[open]")) return;
  clipToast?.remove();
  let name = host(url);
  try { name = decodeURIComponent(new URL(url).pathname.split("/").filter(Boolean).pop() || name); } catch {}
  // Stays until handled when Haul is in the background, so it's still there when you switch back.
  clipToast = toast(`Copied link: <b>${esc(name)}</b>`, {
    actions: [["Download", () => openAdd(url), "primary"], ["Dismiss"]],
    timeout: document.hasFocus() ? 15000 : 0,
  });
  clipToast.title = url;
});

/* ---------- boot ---------- */

// "Open Haul" in a progress window jumps to that download here.
listen("duplicate", (ev) => { dupQueue.push(ev.payload); nextDup(); });

listen("confirm-quit", (ev) => {
  const dlg = $("#quit-dialog");
  const n = ev.payload;
  $("#quit-title").textContent = `${n} download${n === 1 ? " is" : "s are"} running`;
  if (dlg.open) return;
  dlg.returnValue = "";
  dlg.onclose = () => call(dlg.returnValue === "quit" ? "quit_now" : "hide_main");
  dlg.showModal();
});

listen("close-hint", () => {
  const dlg = $("#close-dialog");
  if (dlg.open) return;
  dlg.returnValue = "";
  dlg.onclose = () => {
    if (dlg.returnValue === "quit") call("request_quit_cmd");
    else call("close_hint_answer", { remember: $("#ch-remember").checked });
  };
  dlg.showModal();
});

listen("open-settings", () => { if (!$("#settings-dialog").open) openSettings(); });

let doneToast = null;
const DONE_VERB = { sleep: "Putting your Mac to sleep", shutdown: "Shutting down your Mac", quit: "Quitting Haul" };
listen("when-done", (ev) => {
  if (!ev.payload) { doneToast?.remove(); doneToast = null; return; }
  const [action, secs] = ev.payload;
  const text = `All downloads finished. ${DONE_VERB[action] || "Finishing"} in <b>${secs}s</b>.`;
  if (doneToast?.isConnected) { doneToast.querySelector("p").innerHTML = text; return; }
  doneToast = toast(text, { timeout: 0, actions: [["Cancel", () => call("cancel_when_done"), "primary"]] });
});

listen("select", (ev) => {
  filter = "all";
  selected = new Set([ev.payload]);
  anchor = ev.payload;
  render();
  rowEls.get(ev.payload)?.scrollIntoView({ block: "nearest" });
});

// Entries waiting out a Remove's undo window are hidden right away.
const visibleItems = (list) => list.filter((d) => d.pending !== "remove");

listen("downloads", (ev) => {
  items = visibleItems(ev.payload);
  speedHistory.push(items.reduce((s, d) => s + (d.status === "downloading" ? d.speed : 0), 0));
  if (speedHistory.length > 60) speedHistory.shift();
  drawSpark();
  render();
});

(async () => {
  try {
    const s = await invoke("get_settings");
    const dl = String(s.download_dir || "");
    const m = dl.match(/^(\/Users\/[^/]+|\/home\/[^/]+)/);
    HOME = m ? m[1] : "";
    themeChoice = savedTheme = s.theme || "system";
    scheduleStart = s.schedule_start || "01:00";
    setLayout(s.layout || "classic");
    localStorage.setItem("haul-theme", themeChoice);
    applyTheme(themeChoice);
  } catch {}
  items = visibleItems(await call("list"));
  render();
  refreshDisk();
  setInterval(refreshDisk, 15000);
})();
