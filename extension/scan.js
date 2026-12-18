// Injected into a page only when the user clicks "Find downloads on this page".
// Must be self-contained: it runs in the page, not the extension.
function haulScan() {
  const TYPES = {
    Video: "mp4 mkv mov avi webm m4v wmv flv",
    Audio: "mp3 flac wav m4a aac ogg opus wma",
    Archives: "zip rar 7z tar gz bz2 xz tgz zst dmg iso",
    Documents: "pdf doc docx xls xlsx ppt pptx epub csv rtf",
    Images: "jpg jpeg png gif webp heic tiff avif",
    Programs: "exe msi pkg deb rpm appimage apk",
  };
  const byExt = {};
  for (const [type, exts] of Object.entries(TYPES)) for (const e of exts.split(" ")) byExt[e] = type;
  const extOf = (u) => {
    try { return (new URL(u).pathname.match(/\.([a-z0-9]{1,9})$/i) || [])[1]?.toLowerCase() || ""; } catch { return ""; }
  };
  const nameOf = (u) => {
    try { return decodeURIComponent(new URL(u).pathname.split("/").pop()) || new URL(u).hostname; } catch { return u; }
  };
  const found = new Map();
  const streams = new Set();
  const add = (raw, type, label, media) => {
    if (!raw) return;
    let url;
    try { url = new URL(raw, location.href).href; } catch { return; }
    if (url.startsWith("blob:") || /\.(m3u8|mpd)(\?|$)/i.test(url)) { if (media) streams.add(url); return; }
    if (!/^https?:/i.test(url) || found.has(url)) return;
    found.set(url, { url, type, name: nameOf(url), label: (label || "").trim().slice(0, 80) });
  };

  for (const a of document.querySelectorAll("a[href]")) {
    const type = byExt[extOf(a.href)];
    if (type) add(a.href, type, a.textContent || a.title);
    else if (a.hasAttribute("download")) add(a.href, "Other", a.textContent || a.getAttribute("download"));
  }
  for (const m of document.querySelectorAll("video, audio")) {
    const type = m.tagName === "VIDEO" ? "Video" : "Audio";
    add(m.currentSrc || m.src, type, document.title, true);
    for (const s of m.querySelectorAll("source[src]")) add(s.src, type, document.title, true);
  }
  for (const meta of document.querySelectorAll('meta[property="og:video"], meta[property="og:video:url"], meta[property="og:video:secure_url"]'))
    add(meta.content, "Video", document.title, true);
  // Media the page already fetched, e.g. a player that sets its source from script.
  for (const r of performance.getEntriesByType("resource")) {
    const type = byExt[extOf(r.name)];
    if (type === "Video" || type === "Audio") add(r.name, type, document.title, true);
    else if (/\.(m3u8|mpd)(\?|$)/i.test(r.name)) streams.add(r.name);
  }
  return { items: [...found.values()], streams: [...streams] };
}
