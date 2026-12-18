//! Browser extension ⇄ Haul.
//!
//! The browser starts Haul's own binary as a native-messaging host (it passes the extension's
//! origin as the first argument). That short-lived process relays each message over a Unix
//! socket to the running app, starting the app first if needed. Native messaging rather than a
//! localhost HTTP port: no web page can reach it, only the one extension id we register.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::manager::Manager;

pub const HOST_NAME: &str = "dev.diy.haul";
pub const EXTENSION_ID: &str = "kjpamoknbfenfkakmiaokiiiblicofmg";
/// Chrome refuses native messages over 1 MB from the host; requests from it are far smaller.
const MAX_MESSAGE: usize = 1 << 20;

pub fn is_native_host_launch() -> bool {
    std::env::args().nth(1).is_some_and(|a| a.starts_with("chrome-extension://"))
}

fn socket_path() -> PathBuf {
    // Lets a test copy run beside the real app without taking its browser traffic.
    if let Some(p) = std::env::var_os("HAUL_SOCKET") {
        return PathBuf::from(p);
    }
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("dev.diy.haul").join("haul.sock")
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Request {
    Ping,
    Show,
    Add {
        url: String,
        #[serde(default)]
        filename: Option<String>,
        #[serde(default)]
        headers: Vec<(String, String)>,
    },
}

/// Runs inside the app: answers relayed extension requests.
pub fn serve(m: Arc<Manager>, show: impl Fn() + Send + Sync + 'static) {
    let path = socket_path();
    let _ = std::fs::create_dir_all(path.parent().unwrap());
    // Another Haul (an installed copy next to a dev build) already answers the extension.
    if UnixStream::connect(&path).is_ok() {
        return;
    }
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("extension bridge disabled: {e}");
            return;
        }
    };
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    let show = Arc::new(show);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (m, show) = (m.clone(), show.clone());
            std::thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let mut line = String::new();
                let mut reader = BufReader::new(&stream).take(MAX_MESSAGE as u64);
                if reader.read_line(&mut line).is_err() {
                    return;
                }
                let reply = match serde_json::from_str::<Request>(&line) {
                    Ok(req) => handle(&m, req, &*show),
                    Err(e) => json!({ "ok": false, "error": format!("bad request: {e}") }),
                };
                let mut out = &stream;
                let _ = writeln!(out, "{reply}");
            });
        }
    });
}

fn handle(m: &Arc<Manager>, req: Request, show: &dyn Fn()) -> Value {
    match req {
        Request::Ping => json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }),
        Request::Show => {
            show();
            json!({ "ok": true })
        }
        Request::Add { url, filename, mut headers } => {
            headers.retain(|(k, _)| crate::engine::header_allowed(k));
            let name = filename.map(|n| n.rsplit(['/', '\\']).next().unwrap_or_default().to_string()).filter(|n| !n.is_empty());
            if tauri::async_runtime::block_on(m.adopt_link(&url, name.as_deref(), &headers)) {
                return json!({ "ok": true, "resumed": true });
            }
            let guess = name.clone().or_else(|| url::Url::parse(&url).ok().and_then(|u| crate::util::filename_from_url(&u)));
            if let Some(dup) = m.find_duplicate(&url, guess.as_deref(), None) {
                show();
                m.ask_duplicate(url, name, headers, dup);
                return json!({ "ok": true, "asked": true });
            }
            // Clicking download in the browser is an explicit request, so a repeat URL is fine.
            match m.add(&url, None, name, None, None, true, headers) {
                Ok(_) => json!({ "ok": true }),
                Err(e) => json!({ "ok": false, "error": e }),
            }
        }
    }
}

/// Runs when the browser launches us as the native host: relay stdin messages to the app.
pub fn run_native_host() -> ! {
    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    loop {
        let mut len = [0u8; 4];
        if stdin.read_exact(&mut len).is_err() {
            std::process::exit(0);
        }
        let len = u32::from_ne_bytes(len) as usize;
        if len > MAX_MESSAGE {
            std::process::exit(1);
        }
        let mut msg = vec![0u8; len];
        if stdin.read_exact(&mut msg).is_err() {
            std::process::exit(1);
        }
        let reply = relay(&msg).unwrap_or_else(|e| json!({ "ok": false, "error": e }).to_string());
        let bytes = reply.trim_end().as_bytes();
        let _ = stdout.write_all(&(bytes.len() as u32).to_ne_bytes());
        let _ = stdout.write_all(bytes);
        let _ = stdout.flush();
    }
}

fn relay(msg: &[u8]) -> Result<String, String> {
    let mut stream = connect_or_launch()?;
    stream.set_read_timeout(Some(Duration::from_secs(15))).ok();
    stream.write_all(msg).map_err(|e| e.to_string())?;
    stream.write_all(b"\n").map_err(|e| e.to_string())?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).map_err(|e| e.to_string())?;
    Ok(reply)
}

fn connect_or_launch() -> Result<UnixStream, String> {
    if let Ok(s) = UnixStream::connect(socket_path()) {
        return Ok(s);
    }
    // .../Haul.app/Contents/MacOS/haul → .../Haul.app; -g keeps the browser in front.
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    if let Some(bundle) = exe.ancestors().nth(3).filter(|p| p.extension().is_some_and(|e| e == "app")) {
        let _ = std::process::Command::new("open").arg("-g").arg(bundle).status();
    }
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        if let Ok(s) = UnixStream::connect(socket_path()) {
            return Ok(s);
        }
    }
    Err("Haul didn't start in time".into())
}

/// Registers this binary as the native host for every installed Chromium browser.
/// Re-run on each launch so the path follows wherever Haul.app currently lives.
pub fn install_native_hosts() {
    let (Some(support), Ok(exe)) = (dirs::data_dir(), std::env::current_exe()) else { return };
    // Only an installed Haul.app registers; a dev or test binary would hijack the browser's link.
    if !exe.to_string_lossy().contains(".app/Contents/MacOS/") {
        return;
    }
    let manifest = json!({
        "name": HOST_NAME,
        "description": "Haul download manager",
        "path": exe,
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{EXTENSION_ID}/")],
    });
    let browsers = [
        "Google/Chrome",
        "Google/Chrome Beta",
        "Google/Chrome Canary",
        "Chromium",
        "BraveSoftware/Brave-Browser",
        "Microsoft Edge",
        "Arc/User Data",
        "Vivaldi",
    ];
    for b in browsers {
        let base = support.join(b);
        if !base.exists() {
            continue;
        }
        let dir = base.join("NativeMessagingHosts");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join(format!("{HOST_NAME}.json")), serde_json::to_vec_pretty(&manifest).unwrap());
    }
}
