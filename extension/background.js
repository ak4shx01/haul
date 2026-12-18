const HOST = "dev.diy.haul";
const DEFAULTS = { catchDownloads: true, minSizeMB: 1 };
const MB = 1024 * 1024;

const settings = () => chrome.storage.local.get(DEFAULTS);
const isWeb = (url) => /^https?:\/\//i.test(url || "");

function friendly(err) {
  const msg = err?.message || String(err);
  if (/native messaging host not found|not found/i.test(msg)) return "Open Haul once so it can connect to this browser";
  if (/exited|disconnected/i.test(msg)) return "Haul isn't responding";
  return msg;
}

function notify(title, message) {
  chrome.notifications.create({ type: "basic", iconUrl: "icons/icon128.png", title, message });
}

async function send(msg) {
  return chrome.runtime.sendNativeMessage(HOST, msg);
}

// Haul downloads outside the browser, so it needs the browser's session to reach
// files behind a login.
async function headersFor(url, referrer) {
  const headers = [["User-Agent", navigator.userAgent]];
  if (referrer) headers.push(["Referer", referrer]);
  try {
    const cookies = await chrome.cookies.getAll({ url });
    if (cookies.length) headers.push(["Cookie", cookies.map((c) => `${c.name}=${c.value}`).join("; ")]);
  } catch {}
  return headers;
}

async function handOff(url, { referrer, filename } = {}) {
  const headers = await headersFor(url, referrer);
  let res;
  try {
    res = await send({ type: "add", url, filename: filename || null, headers });
  } catch (e) {
    throw new Error(friendly(e));
  }
  if (!res?.ok) throw new Error(res?.error || "Haul didn't accept the download");
}

async function shouldTake(item) {
  const { catchDownloads, minSizeMB } = await settings();
  if (!catchDownloads) return false;
  // blob:, data: and file: URLs only exist inside the browser, so it has to save those itself.
  if (!isWeb(item.finalUrl || item.url)) return false;
  const size = item.totalBytes > 0 ? item.totalBytes : item.fileSize;
  return !(size > 0 && size < minSizeMB * MB);
}

// Taken here rather than in onCreated: the browser hasn't settled the filename yet, so with
// "Ask where to save each file" on, cancelling now means its Save dialog never opens.
chrome.downloads.onDeterminingFilename.addListener((item, suggest) => {
  (async () => {
    if (!(await shouldTake(item))) return suggest();
    try {
      await handOff(item.finalUrl || item.url, { referrer: item.referrer, filename: item.filename });
    } catch (e) {
      // Never lose a download: if Haul can't take it, the browser carries on as normal.
      notify("Downloading in the browser instead", e.message);
      return suggest();
    }
    await chrome.downloads.cancel(item.id).catch(() => {});
    await chrome.downloads.erase({ id: item.id }).catch(() => {});
  })();
  return true; // we answer asynchronously
});

chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.create({
    id: "haul-download",
    title: "Download with Haul",
    contexts: ["link", "image", "video", "audio"],
  });
});

chrome.contextMenus.onClicked.addListener(async (info) => {
  const url = info.linkUrl || info.srcUrl;
  if (!isWeb(url)) {
    notify("Haul can't download this", "Only http and https links can be downloaded outside the browser.");
    return;
  }
  try {
    await handOff(url, { referrer: info.pageUrl });
  } catch (e) {
    notify("Couldn't send to Haul", e.message);
  }
});

// The popup asks through here so all native messaging lives in one place.
chrome.runtime.onMessage.addListener((msg, _sender, reply) => {
  if (msg?.type === "add_many") {
    addMany(msg.items || [], msg.referrer).then(reply);
    return true;
  }
  send(msg).then(reply, (e) => reply({ ok: false, error: friendly(e) }));
  return true;
});

async function addMany(items, referrer) {
  let sent = 0, error = null;
  for (const { url } of items) {
    if (!isWeb(url)) continue;
    try {
      await handOff(url, { referrer });
      sent++;
    } catch (e) {
      error = e.message;
    }
  }
  return sent ? { ok: true, sent } : { ok: false, error: error || "Nothing to download" };
}
