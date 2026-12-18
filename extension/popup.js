const $ = (s) => document.querySelector(s);
const DEFAULTS = { catchDownloads: true, minSizeMB: 1 };
const ask = (msg) => chrome.runtime.sendMessage(msg);

async function init() {
  const s = await chrome.storage.local.get(DEFAULTS);
  $("#catch").checked = s.catchDownloads;
  $("#min").value = String(s.minSizeMB);
  $("#min-row").classList.toggle("off", !s.catchDownloads);

  const res = await ask({ type: "ping" });
  const status = $("#status");
  if (res?.ok) {
    status.textContent = "Connected";
    status.className = "status ok";
  } else {
    status.textContent = "Not connected";
    status.className = "status bad";
    status.title = res?.error || "";
  }
}

$("#catch").addEventListener("change", (e) => {
  chrome.storage.local.set({ catchDownloads: e.target.checked });
  $("#min-row").classList.toggle("off", !e.target.checked);
});
$("#min").addEventListener("change", (e) => chrome.storage.local.set({ minSizeMB: Number(e.target.value) }));
$("#open").addEventListener("click", async () => {
  $("#open").disabled = true;
  await ask({ type: "show" });
  window.close();
});

init();

/* ---------- find downloads on this page (only when asked) ---------- */

let found = [];
let filter = "All";
const picked = new Set();
const esc = (s) => String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);
const shown = () => (filter === "All" ? found : found.filter((f) => f.type === filter));
let pageUrl = "";

$("#scan").addEventListener("click", async () => {
  $("#scan").disabled = true;
  $("#scan").textContent = "Looking…";
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  pageUrl = tab?.url || "";
  const streams = new Set();
  try {
    const target = { tabId: tab.id, allFrames: true };
    await chrome.scripting.executeScript({ target, files: ["scan.js"] });
    const frames = await chrome.scripting.executeScript({ target, func: () => haulScan() });
    const seen = new Set();
    found = [];
    for (const { result } of frames) {
      if (!result) continue;
      for (const u of result.streams) streams.add(u);
      for (const it of result.items) if (!seen.has(it.url)) { seen.add(it.url); found.push(it); }
    }
  } catch (e) {
    showResults(`Haul can't look inside this page (${esc(e.message || e)}).`);
    return;
  }
  // Videos and big files first; they're what people come here for.
  const rank = { Video: 0, Archives: 1, Programs: 2, Audio: 3, Documents: 4, Other: 5, Images: 6 };
  found.sort((a, b) => (rank[a.type] ?? 9) - (rank[b.type] ?? 9));
  picked.clear();
  for (const f of found) if (f.type !== "Images") picked.add(f.url);
  filter = "All";
  const n = streams.size;
  showResults(n ? `This page also plays ${n === 1 ? "a streamed video" : n + " streamed videos"}, which Haul can't save as a file.` : "");
});

function showResults(note) {
  $("#home").hidden = true;
  $("#results").hidden = false;
  $("#note").hidden = !note;
  $("#note").innerHTML = note;
  renderResults();
}

function renderResults() {
  const types = ["All", ...new Set(found.map((f) => f.type))];
  $("#chips").innerHTML = found.length > 1 && types.length > 2
    ? types.map((t) => `<button class="${t === filter ? "on" : ""}" data-t="${t}">${t} ${t === "All" ? found.length : found.filter((f) => f.type === t).length}</button>`).join("")
    : "";
  const list = shown();
  $("#count").textContent = `${found.length} file${found.length === 1 ? "" : "s"} found`;
  $("#list").innerHTML = list.length
    ? list.map((f) => `<li><input type="checkbox" data-u="${esc(f.url)}"${picked.has(f.url) ? " checked" : ""} />
        <div><b title="${esc(f.url)}">${esc(f.name)}</b><small>${esc(f.label && f.label !== f.name ? f.label : new URL(f.url).hostname)}</small></div>
        <span class="tag">${f.type}</span></li>`).join("")
    : `<li class="empty">No downloadable files found on this page.</li>`;
  $("#all").closest(".row").hidden = !list.length;
  $("#all").checked = list.length > 0 && list.every((f) => picked.has(f.url));
  const n = found.filter((f) => picked.has(f.url)).length;
  $("#send").disabled = n === 0;
  $("#send").textContent = n ? `Download ${n} file${n === 1 ? "" : "s"} with Haul` : "Download";
}

$("#chips").addEventListener("click", (e) => {
  const b = e.target.closest("button");
  if (b) { filter = b.dataset.t; renderResults(); }
});
$("#list").addEventListener("change", (e) => {
  const u = e.target.dataset.u;
  if (!u) return;
  e.target.checked ? picked.add(u) : picked.delete(u);
  renderResults();
});
$("#all").addEventListener("change", (e) => {
  for (const f of shown()) e.target.checked ? picked.add(f.url) : picked.delete(f.url);
  renderResults();
});
$("#back").addEventListener("click", () => {
  $("#results").hidden = true;
  $("#home").hidden = false;
  $("#scan").disabled = false;
  $("#scan").textContent = "Find downloads on this page";
});
$("#send").addEventListener("click", async () => {
  // No name: the server's Content-Disposition knows better than the URL ("download.php?id=3").
  const items = found.filter((f) => picked.has(f.url)).map((f) => ({ url: f.url }));
  $("#send").disabled = true;
  $("#send").textContent = "Sending…";
  const res = await ask({ type: "add_many", items, referrer: pageUrl });
  if (res?.ok) window.close();
  else {
    $("#note").hidden = false;
    $("#note").textContent = res?.error || "Haul didn't take the downloads.";
    renderResults();
  }
});
