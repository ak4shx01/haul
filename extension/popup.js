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
