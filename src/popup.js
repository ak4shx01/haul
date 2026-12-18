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
  if (document.title !== d.file_name) {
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
}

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
