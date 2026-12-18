const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = (s) => document.querySelector(s);
// The window label is "dl-<id>"; a query string on an app URL would be read as part of the file path.
const id = window.__TAURI__.window.getCurrentWindow().label.replace(/^dl-/, "");

function bytes(n) {
  if (n == null) return "—";
  const u = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
  return i === 0 ? `${n} B` : `${n.toFixed(n >= 100 ? 0 : 1)} ${u[i]}`;
}
function duration(s) {
  if (s == null) return "";
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m ${String(s % 60).padStart(2, "0")}s`;
  return `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m`;
}
const CATEGORIES = {
  Video: "mp4 mkv mov avi webm m4v wmv flv ts", Audio: "mp3 flac wav m4a aac ogg opus wma",
  Archives: "zip rar 7z tar gz bz2 xz tgz zst", Documents: "pdf doc docx xls xlsx ppt pptx txt epub csv md rtf",
  Images: "jpg jpeg png gif webp svg heic bmp tiff avif", Programs: "exe msi pkg app deb rpm appimage apk dmg", Disk: "iso img",
};
const categoryOf = (n) => {
  const ext = n.includes(".") ? n.split(".").pop().toLowerCase() : "";
  return Object.keys(CATEGORIES).find((c) => CATEGORIES[c].split(" ").includes(ext)) || "Other";
};

function barHTML(d) {
  if (!d.size) return d.status === "downloading" ? '<i style="left:0;width:30%" class="live"></i>' : "";
  const live = d.status === "downloading";
  return d.segments
    .map(([s, e, p]) => [s, Math.min(p, e), live && p < e])
    .filter(([s, e]) => e > s)
    .map(([s, e, l]) => `<i class="${l ? "live" : ""}" style="left:${(s / d.size) * 100}%;width:${((e - s) / d.size) * 100}%"></i>`)
    .join("");
}

let current = null;
function render(d) {
  current = d;
  const cancelling = d.status === "cancelled" && d.pending === "cancel";
  document.body.className = `pop st-${d.status}${cancelling ? " cancelling" : ""}`;
  if (!classic() && document.title !== d.file_name) {
    document.title = d.file_name;
    window.__TAURI__.window.getCurrentWindow().setTitle(d.file_name).catch(() => {});
  }
  $("#cat").innerHTML = `<svg viewBox="0 0 24 24"><use href="#c-${categoryOf(d.file_name)}"/></svg>`;
  $("#name").textContent = d.file_name;
  $("#name").title = d.url;
  const pct = d.size ? Math.floor((d.downloaded / d.size) * 100) : null;
  $("#pct").textContent = pct != null ? `${pct}%` : "";
  $("#sub").textContent = d.size ? `${bytes(d.downloaded)} of ${bytes(d.size)}` : d.started ? bytes(d.downloaded) : "Connecting…";
  const bar = $("#bar");
  bar.classList.toggle("indeterminate", !d.size && d.status === "downloading");
  bar.innerHTML = barHTML(d);

  let stats;
  if (cancelling) {
    stats = `Cancelled · partial file deleted in ${d.undo_secs_left ?? 10}s`;
  } else if (d.status === "paused") stats = "Paused";
  else if (d.status === "queued") stats = "Waiting for a free slot";
  else if (d.status === "verifying") stats = "Verifying checksum…";
  else if (!d.started) stats = "Connecting…";
  else if (d.retrying > 0 && d.retrying >= d.active_connections) stats = `<span class="err">Reconnecting…</span> ${d.last_error ? "· " + d.last_error : ""}`;
  else stats = [`${bytes(d.speed)}/s`, d.eta != null ? `${duration(d.eta)} left` : "", d.resumable ? `${d.active_connections} conn.` : ""].filter(Boolean).join(" · ");
  if (d.status === "downloading" && d.link_expires_at && d.eta != null) {
    const left = Math.max(0, Math.round((d.link_expires_at - Date.now()) / 1000));
    if (left < d.eta) stats += ` · <span class="err">link expires in ${duration(left)}</span>`;
  }
  $("#stats").innerHTML = stats;
  $("#toggle").hidden = cancelling;
  $("#toggle").textContent = d.status === "paused" ? "Resume" : "Pause";
  $("#toggle").className = d.status === "paused" ? "primary" : "ghost";
  $("#cancel").textContent = cancelling ? "Undo" : "Cancel";
  $("#cancel").className = cancelling ? "primary" : "ghost";
  if (classic()) d.status === "completed" ? renderDone(d) : renderClassic(d, cancelling);
}

const classic = () => document.documentElement.classList.contains("classic");
const tilde = (p) => String(p || "").replace(/^\/(Users|home)\/[^/]+/, "~");
const win = () => window.__TAURI__.window.getCurrentWindow();
let shownDone = false;
let optsLoadedFor = null;

/** One block per connection range, sized by its share of the file and filled as it's written. */
function segsHTML(d) {
  if (!d.size || !d.segments.length) return '<div style="flex:1"><i style="width:0"></i></div>';
  return [...d.segments]
    .sort((a, b) => a[0] - b[0])
    .map(([s, e, p]) => {
      const len = Math.max(1, e - s);
      const done = Math.min(100, ((Math.min(p, e) - s) / len) * 100);
      const live = d.status === "downloading" && p < e;
      return `<div class="${live ? "live" : ""}" style="flex:${len}"><i style="width:${done}%"></i></div>`;
    })
    .join("");
}

function statusLine(d, cancelling) {
  if (cancelling) return `Cancelled · partial file deleted in ${d.undo_secs_left ?? 10}s`;
  if (d.status === "paused") return "Paused";
  if (d.status === "queued") return d.scheduled ? "Waiting for the schedule" : "Waiting for a free slot";
  if (d.status === "verifying") return "Verifying checksum…";
  if (d.status === "failed") return `<span class="err">${d.needs_login ? "Needs sign-in" : (d.error || "Failed").split(" — ")[0]}</span>`;
  if (!d.started) return "Connecting…";
  if (d.retrying > 0 && d.retrying >= d.active_connections) return `<span class="err">Reconnecting…</span>`;
  return d.resumable ? `Downloading · ${d.active_connections} connection${d.active_connections === 1 ? "" : "s"}` : "Downloading · 1 connection";
}

function renderClassic(d, cancelling) {
  const pct = d.size ? Math.floor((d.downloaded / d.size) * 100) : null;
  const title = pct != null && d.status !== "completed" ? `${pct}% · ${d.file_name}` : d.file_name;
  if (document.title !== title) { document.title = title; win().setTitle(title).catch(() => {}); }
  $("#k-link").textContent = d.url;
  $("#k-link").title = d.url;
  $("#k-status").innerHTML = statusLine(d, cancelling);
  $("#k-size").textContent = d.size != null ? bytes(d.size) : "unknown";
  $("#k-done").textContent = pct != null ? `${bytes(d.downloaded)} (${pct}%)` : bytes(d.downloaded);
  const live = d.status === "downloading" && d.started;
  $("#k-speed").textContent = live ? `${bytes(d.speed)}/s` : "—";
  $("#k-eta").textContent = live && d.eta != null ? duration(d.eta) : "—";
  $("#k-dir").textContent = tilde(d.dir);
  $("#k-dir").title = d.dir;
  $("#segs").innerHTML = segsHTML(d);
  $("#segs").classList.toggle("indeterminate", !d.size && d.status === "downloading");
  $("#c-toggle").hidden = cancelling || d.status === "verifying";
  $("#c-toggle").textContent = ["paused", "failed"].includes(d.status) ? "Resume" : "Pause";
  $("#c-cancel").textContent = cancelling ? "Undo" : "Cancel";
  $("#c-reveal").disabled = !d.started;
  if (optsLoadedFor !== d.id) {
    optsLoadedFor = d.id;
    $("#o-conn").value = d.connections;
    $("#o-conn").disabled = d.started && !d.resumable;
    $("#o-limit-on").checked = d.speed_limit_kbps > 0;
    $("#o-limit").value = d.speed_limit_kbps > 0 ? +(d.speed_limit_kbps / 1024).toFixed(1) : 2;
    $("#o-limit").disabled = !d.speed_limit_kbps;
    $("#o-done").checked = !d.quiet_done;
  }
}

function renderDone(d) {
  if (!shownDone) {
    shownDone = true;
    document.title = "Download Complete";
    win().setTitle("Download Complete").catch(() => {});
    const { LogicalSize } = window.__TAURI__.dpi;
    win().setSize(new LogicalSize(480, 170)).catch(() => {});
    $("#d-open").focus();
  }
  $("#d-cat").innerHTML = `<svg viewBox="0 0 24 24"><use href="#c-${categoryOf(d.file_name)}"/></svg>`;
  $("#d-name").textContent = d.file_name;
  const took = d.finished_at && d.added_at ? Math.max(1, Math.round((d.finished_at - d.added_at) / 1000)) : null;
  const avg = took && d.size ? ` (avg ${bytes(Math.round(d.size / took))}/s)` : "";
  $("#d-meta").textContent = `${bytes(d.size ?? d.downloaded)}${took ? ` · took ${duration(took)}${avg}` : ""}`;
  $("#d-dir").textContent = `Saved to ${tilde(d.dir)}`;
  $("#d-dir").title = d.dir;
}

for (const b of document.querySelectorAll(".tabs button")) {
  b.addEventListener("click", () => {
    for (const x of document.querySelectorAll(".tabs button")) x.classList.toggle("on", x === b);
    $("#tab-dl").hidden = b.dataset.tab !== "dl";
    $("#tab-opt").hidden = b.dataset.tab !== "opt";
    if (b.dataset.tab === "opt") optsLoadedFor = null;
    if (current) render(current);
  });
}
$("#o-limit-on").addEventListener("change", (e) => ($("#o-limit").disabled = !e.target.checked));
$("#o-apply").addEventListener("click", async () => {
  const mbps = Math.max(0.1, Number($("#o-limit").value) || 0);
  await invoke("set_download_limits", {
    id,
    connections: Math.min(32, Math.max(1, Math.round(Number($("#o-conn").value) || 1))),
    speedLimitKbps: $("#o-limit-on").checked ? Math.round(mbps * 1024) : 0,
  });
  await invoke("set_quiet_done", { id, quiet: !$("#o-done").checked });
  document.querySelector('.tabs button[data-tab="dl"]').click();
});
$("#c-toggle").addEventListener("click", () => current && invoke(["paused", "failed"].includes(current.status) ? "resume" : "pause", { id }));
$("#c-cancel").addEventListener("click", () => current && invoke(current.status === "cancelled" ? "undo" : "cancel", { id }));
$("#c-reveal").addEventListener("click", () => invoke("reveal", { id }));
$("#d-open").addEventListener("click", () => { invoke("open_file", { id }); win().close(); });
$("#d-folder").addEventListener("click", () => { invoke("reveal", { id }); win().close(); });
$("#d-close").addEventListener("click", () => win().close());
$("#d-never").addEventListener("change", async (e) => {
  const s = await invoke("get_settings");
  await invoke("set_settings", { settings: { ...s, completion_dialog: !e.target.checked } });
});

$("#toggle").addEventListener("click", () => {
  if (!current) return;
  invoke(current.status === "paused" ? "resume" : "pause", { id });
});
$("#cancel").addEventListener("click", () => {
  if (!current) return;
  invoke(current.status === "cancelled" ? "undo" : "cancel", { id });
});
$("#hd").addEventListener("click", () => invoke("show_main", { id }));

// Theme changes in the main window reach this one through shared localStorage.
window.addEventListener("storage", (e) => {
  if (e.key !== "haul-theme") return;
  const t = e.newValue === "system" || !e.newValue ? (matchMedia("(prefers-color-scheme: light)").matches ? "haul-light" : "haul-dark") : e.newValue;
  document.documentElement.dataset.theme = t;
});

listen("downloads", (ev) => {
  const d = ev.payload.find((x) => x.id === id);
  if (d) render(d);
});
invoke("list").then((l) => { const d = l.find((x) => x.id === id); if (d) render(d); });
