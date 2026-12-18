# Haul

A parallel download manager for macOS that **writes in place**: every connection writes straight
into one preallocated file, so there is no merge step and no 2× disk space at peak.

Most multi-connection downloaders save each connection to its own chunk file and concatenate them
at the end. During that merge the chunks and the merged copy exist together, so a 20 GB download
needs ~40 GB free. Haul needs 20 GB.

## How it stays in place

1. Probe with `Range: bytes=0-0` to learn the size and whether the server can resume.
2. Check free space, then reserve the whole `.part` file up front (`F_PREALLOCATE` / `fallocate`),
   so another app can't take the space mid-download.
3. Each connection writes at its own offset with positioned writes (`pwrite`).
4. When done, `rename` the `.part` to the final name: no copy, no extra space.

Measured on a 1 GB download over 8 connections, sampling disk usage every 20 ms:

| | |
|---|---|
| File size | 1024.0 MB |
| Peak allocated in the folder | 1024.0 MB (1.000×) |
| Files in the folder at any time | 1 |

Run it yourself: `cargo test --manifest-path src-tauri/Cargo.toml --release peak_disk -- --ignored --nocapture`

## Features

- **Parallel connections with work stealing**: a connection that finishes takes half of the
  largest remaining range, so no connection sits idle at the end.
- **Crash-safe resume**: progress is saved every 2 s (positions snapshotted, file fsynced, then
  state written), so a crash or force-quit continues where it left off.
- **Server-friendly**: on 429/503 extra connections step aside and the last one honours `Retry-After`.
  Once the server has been quiet for a minute, Haul adds connections back one at a time, and it
  remembers each site's limit so the next download starts there instead of being refused first.
- **Survives network drops**: a download that loses its connection waits and resumes by itself
  when the host is reachable again.
- **Expired links**: a refused or expired link keeps the bytes on disk. Click the download again
  in the browser, or paste a fresh URL or a mirror, and Haul checks it's the same file (size +
  ETag, or re-fetching a sample of downloaded bytes) before continuing. Signed links (S3, R2,
  GCS, Azure, CloudFront) that will expire before the download finishes get a warning.
- **Progress windows**: a small window per download; downloads keep running with the main
  window closed.
- **Menu bar app**: no Dock icon; total speed next to the menu bar icon, active downloads,
  pause/resume all. ⌘Q asks first while something is downloading. Can open at login.
- **Two layouts**: Classic (toolbar, a window per download showing each connection's block,
  a completion dialog with Open / Open Folder) or Modern (one compact window). Settings → Appearance.
- **Per-download limits**: change a download's connections or speed cap while it runs.
- **Sign-in**: links behind a username/password prompt (HTTP Basic) ask once; "Remember" keeps
  it in the macOS Keychain.
- **Looks like a browser**: links added in Haul are fetched with a Chrome User-Agent (changeable),
  since some hosts block unknown clients. Links from the browser keep its own.
- **Schedule**: only download between set hours (e.g. 01:00–07:00); anything started outside them
  waits, and a download that's still running when the window closes goes back to the queue.
  When everything finishes Haul can sleep or shut down the Mac, after a minute you can cancel.
- **One-click cancel with Undo**, checksum verification (md5/sha1/sha256/sha512), queue with
  concurrency limit, speed limit, sort into folders by type, clipboard link detection,
  13 themes.

## Browser extension

`extension/` holds a Chromium extension (Chrome, Brave, Arc, Edge, Vivaldi) that hands
downloads to Haul along with the browser's cookies, referrer and user-agent, so downloads
behind a login work. If Haul can't take one, the browser keeps downloading it.

**Find downloads on this page** (in the toolbar popup) lists the files a page links to and the
video or audio it plays, so you can pick several and send them to Haul at once. It only looks at
a page when you click it; nothing is added to pages. Streamed video (HLS/DASH) isn't a single
file, so it's mentioned but not offered.

1. Open Haul once; it registers itself with every installed Chromium browser.
2. In the browser open `chrome://extensions`, turn on **Developer mode**, click
   **Load unpacked** and pick the `extension/` folder.

It talks to Haul through native messaging (the browser starts Haul's binary, which relays to
the running app over a user-only Unix socket), so no web page can reach it.

## Develop

Requires Rust and Node.

```sh
npm install
npm run dev     # run the app
npm test        # engine tests: local range server with dropped connections, 429s, expired links
npm run build   # .app and .dmg in src-tauri/target/release/bundle/
```

State lives in `~/Library/Application Support/dev.diy.haul/`.
