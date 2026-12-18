#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bridge;
mod engine;
mod manager;
mod tray;
mod util;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use manager::{Manager, ProbeInfo, Settings, Snapshot};
use tauri::{Emitter, Manager as _, State};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

type Mgr<'a> = State<'a, Arc<Manager>>;

#[tauri::command]
fn list(m: Mgr) -> Vec<Snapshot> {
    m.list()
}

#[tauri::command]
async fn probe(m: Mgr<'_>, url: String, dir: Option<PathBuf>) -> Result<ProbeInfo, String> {
    m.probe(&url, dir).await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn add(
    m: Mgr,
    url: String,
    dir: Option<PathBuf>,
    file_name: Option<String>,
    connections: Option<u32>,
    checksum: Option<String>,
    force: Option<bool>,
) -> Result<Snapshot, String> {
    m.add(&url, dir, file_name, connections, checksum, force.unwrap_or(false), vec![])
}

#[tauri::command]
fn answer_duplicate(m: Mgr, token: String, download: bool) -> Result<(), String> {
    m.answer_duplicate(&token, download)
}

#[tauri::command]
fn pause(m: Mgr, id: String) -> Result<(), String> {
    m.pause(&id)
}

#[tauri::command]
fn resume(m: Mgr, id: String) -> Result<(), String> {
    m.resume(&id)
}

#[tauri::command]
fn pause_all(m: Mgr) {
    m.pause_all()
}

#[tauri::command]
fn start_now(m: Mgr, id: String) -> Result<(), String> {
    m.start_now(&id)
}

#[tauri::command]
fn cancel_when_done(m: Mgr) {
    m.cancel_when_done()
}

#[tauri::command]
fn resume_all(m: Mgr) {
    m.resume_all()
}

#[tauri::command]
fn remove(m: Mgr, id: String, delete_file: bool) -> Result<(), String> {
    m.remove(&id, delete_file)
}

#[tauri::command]
fn clear_completed(m: Mgr) {
    m.clear_completed()
}

#[tauri::command]
async fn refresh_url(m: Mgr<'_>, id: String, url: String) -> Result<(), String> {
    m.refresh_url(&id, &url, None).await
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        ensure_on_screen(&w);
        let _ = w.show();
        let _ = w.set_focus();
    }
}

/// macOS can restore a window to where a now-disconnected display used to be; pull it back.
fn ensure_on_screen(w: &tauri::WebviewWindow) {
    let (Ok(pos), Ok(size), Ok(monitors)) = (w.outer_position(), w.outer_size(), w.available_monitors()) else {
        return;
    };
    let (x, y, ww, wh) = (pos.x as i64, pos.y as i64, size.width as i64, size.height as i64);
    let visible: i64 = monitors
        .iter()
        .map(|m| {
            let (mx, my) = (m.position().x as i64, m.position().y as i64);
            let (mw, mh) = (m.size().width as i64, m.size().height as i64);
            let dx = (x + ww).min(mx + mw) - x.max(mx);
            let dy = (y + wh).min(my + mh) - y.max(my);
            dx.max(0) * dy.max(0)
        })
        .sum();
    if visible * 2 < ww * wh {
        let _ = w.center();
    }
}

#[tauri::command]
fn hide_main(app: tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
    }
}

#[tauri::command]
fn quit_now(app: tauri::AppHandle) {
    app.exit(0);
}

/// Quitting stops running downloads, so ask first; with nothing running there's nothing to lose.
pub fn request_quit(app: &tauri::AppHandle) {
    let running = app.try_state::<Arc<Manager>>().map_or(0, |m| m.tray_summary().active.len());
    if running == 0 {
        app.exit(0);
        return;
    }
    show_main_window(app);
    let _ = app.emit_to("main", "confirm-quit", running);
}

/// The default menu's Quit terminates outright; this one goes through request_quit.
fn app_menu(app: &tauri::AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{MenuBuilder, MenuItem, SubmenuBuilder};
    let quit = MenuItem::with_id(app, "app_quit", "Quit Haul", true, Some("CmdOrCtrl+Q"))?;
    let haul = SubmenuBuilder::new(app, "Haul").about(None).separator().hide().hide_others().separator().item(&quit).build()?;
    let edit = SubmenuBuilder::new(app, "Edit").undo().redo().separator().cut().copy().paste().select_all().build()?;
    let window = SubmenuBuilder::new(app, "Window").minimize().close_window().build()?;
    MenuBuilder::new(app).items(&[&haul, &edit, &window]).build()
}

#[tauri::command]
fn show_main(app: tauri::AppHandle, id: Option<String>) {
    show_main_window(&app);
    if let Some(id) = id {
        let _ = app.emit_to("main", "select", id);
    }
}

#[tauri::command]
fn cancel(m: Mgr, id: String) -> Result<(), String> {
    m.cancel(&id)
}

#[tauri::command]
fn remove_soon(m: Mgr, id: String, delete_file: bool) -> Result<(), String> {
    m.remove_soon(&id, delete_file)
}

#[tauri::command]
fn undo(m: Mgr, id: String) -> Result<(), String> {
    m.undo(&id)
}

#[tauri::command]
fn redownload(m: Mgr, id: String) -> Result<(), String> {
    m.redownload(&id)
}

#[tauri::command]
fn move_to_top(m: Mgr, id: String) -> Result<(), String> {
    m.move_to_top(&id)
}

#[tauri::command]
fn disk_info(m: Mgr) -> manager::DiskInfo {
    m.disk_info()
}

#[tauri::command]
fn get_settings(m: Mgr) -> Settings {
    m.settings()
}

#[tauri::command]
fn set_settings(app: tauri::AppHandle, m: Mgr, settings: Settings) -> Result<(), String> {
    let login = settings.open_at_login;
    m.set_settings(settings);
    sync_open_at_login(&app, login)
}

fn sync_open_at_login(app: &tauri::AppHandle, on: bool) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    let auto = app.autolaunch();
    // Enabling again rewrites the entry, so it follows the app if it was moved.
    let res = if on { auto.enable() } else if auto.is_enabled().unwrap_or(false) { auto.disable() } else { Ok(()) };
    res.map_err(|e| format!("couldn't change Open at login: {e}"))
}

#[tauri::command]
fn request_quit_cmd(app: tauri::AppHandle) {
    request_quit(&app);
}

/// Answer to "Haul keeps running in the menu bar": hide, and maybe never ask again.
#[tauri::command]
fn close_hint_answer(app: tauri::AppHandle, m: Mgr, remember: bool) {
    if remember {
        m.mark_close_hint_seen();
    }
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
    }
}

#[tauri::command]
fn set_quiet_done(m: Mgr, id: String, quiet: bool) -> Result<(), String> {
    m.set_quiet_done(&id, quiet)
}

#[tauri::command]
fn open_in_browser(app: tauri::AppHandle, url: String) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("not a web link".into());
    }
    app.opener().open_url(url, None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
fn sign_in(m: Mgr, id: String, user: String, password: String, remember: bool) -> Result<(), String> {
    m.sign_in(&id, &user, &password, remember)
}

#[tauri::command]
fn set_login(m: Mgr, url: String, user: String, password: String, remember: bool) -> Result<(), String> {
    m.set_login(&url, &user, &password, remember)
}

#[tauri::command]
fn set_download_limits(m: Mgr, id: String, connections: u32, speed_limit_kbps: u64) -> Result<(), String> {
    m.set_download_limits(&id, connections, speed_limit_kbps)
}

#[tauri::command]
fn open_file(app: tauri::AppHandle, m: Mgr, id: String) -> Result<(), String> {
    let (path, done) = m.paths(&id)?;
    if !done {
        return Err("the file isn't finished yet".into());
    }
    app.opener().open_path(path.to_string_lossy(), None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
fn reveal(app: tauri::AppHandle, m: Mgr, id: String) -> Result<(), String> {
    let (path, _) = m.paths(&id)?;
    app.opener().reveal_item_in_dir(path).map_err(|e| e.to_string())
}

/// Polls the clipboard and offers any freshly copied http(s) link to the UI.
fn watch_clipboard(app: tauri::AppHandle, m: Arc<Manager>) {
    std::thread::spawn(move || {
        let Ok(mut cb) = arboard::Clipboard::new() else { return };
        let mut last = cb.get_text().unwrap_or_default();
        loop {
            std::thread::sleep(Duration::from_millis(800));
            if !m.settings().clipboard_watch {
                continue;
            }
            let Ok(text) = cb.get_text() else { continue };
            if text == last {
                continue;
            }
            last = text.clone();
            let t = text.trim();
            if t.contains(char::is_whitespace) || !(t.starts_with("http://") || t.starts_with("https://")) {
                continue;
            }
            let _ = app.emit("clipboard-url", t.to_string());
            let focused = app.get_webview_window("main").and_then(|w| w.is_focused().ok()).unwrap_or(false);
            if !focused && util::looks_like_file(t) {
                let name = url::Url::parse(t).ok().and_then(|u| util::filename_from_url(&u)).unwrap_or_default();
                let _ = app
                    .notification()
                    .builder()
                    .title("Download copied link?")
                    .body(format!("{name} — click to open Haul"))
                    .show();
            }
        }
    });
}

/// Passed when macOS starts Haul at login, so it starts in the menu bar without a window.
const AT_LOGIN: &str = "--at-login";

fn main() {
    // Launched by a browser as the extension's native host: relay and exit, no UI.
    if bridge::is_native_host_launch() {
        bridge::run_native_host();
    }
    tauri::Builder::default()
        // Must be registered first. A second launch (e.g. /Applications and a dev build) would run
        // a second downloader over the same state, so it just brings this one forward instead.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_main_window(app)))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec![AT_LOGIN])))
        .setup(|app| {
            let data_dir = app.path().app_data_dir()?;
            let m = Manager::new(app.handle().clone(), data_dir);
            m.start();
            watch_clipboard(app.handle().clone(), m.clone());
            bridge::install_native_hosts();
            let handle = app.handle().clone();
            bridge::serve(m.clone(), move || show_main_window(&handle));
            if let Some(w) = app.get_webview_window("main") {
                ensure_on_screen(&w);
                if !std::env::args().any(|a| a == AT_LOGIN) {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }
            if m.settings().open_at_login {
                let _ = sync_open_at_login(app.handle(), true);
            }
            // Info.plist starts us without a Dock icon so it doesn't flash; bring it back if the
            // menu bar icon is off.
            #[cfg(target_os = "macos")]
            if !m.settings().menu_bar {
                app.set_activation_policy(tauri::ActivationPolicy::Regular);
            }
            app.set_menu(app_menu(app.handle())?)?;
            app.on_menu_event(|app, ev| {
                if ev.id().as_ref() == "app_quit" {
                    request_quit(app);
                }
            });
            tray::install(app.handle(), m.clone())?;
            app.manage(m);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            list,
            probe,
            add,
            pause,
            resume,
            pause_all,
            resume_all,
            remove,
            clear_completed,
            refresh_url,
            get_settings,
            set_settings,
            open_file,
            reveal,
            move_to_top,
            redownload,
            show_main,
            hide_main,
            quit_now,
            cancel,
            remove_soon,
            undo,
            disk_info,
            start_now,
            cancel_when_done,
            answer_duplicate,
            sign_in,
            set_login,
            open_in_browser,
            request_quit_cmd,
            close_hint_answer,
            set_quiet_done,
            set_download_limits
        ])
        .build(tauri::generate_context!())
        .expect("error while building Haul")
        .run(|app, ev| match ev {
            tauri::RunEvent::WindowEvent { label, event: tauri::WindowEvent::CloseRequested { api, .. }, .. } => {
                if label == "main" {
                    // Downloads keep going with the window closed; the menu bar icon brings it back.
                    api.prevent_close();
                    let hint = app.try_state::<Arc<Manager>>().is_some_and(|m| !m.close_hint_seen());
                    if hint {
                        let _ = app.emit_to("main", "close-hint", ());
                    } else if let Some(w) = app.get_webview_window("main") {
                        let _ = w.hide();
                    }
                } else if let Some(id) = label.strip_prefix("dl-") {
                    if let Some(m) = app.try_state::<Arc<Manager>>() {
                        m.progress_window_closed(id);
                    }
                }
            }
            tauri::RunEvent::WindowEvent { label, event: tauri::WindowEvent::Moved(pos), .. } if label.starts_with("dl-") => {
                if let (Some(m), Some(w)) = (app.try_state::<Arc<Manager>>(), app.get_webview_window(&label)) {
                    let sf = w.scale_factor().unwrap_or(1.0);
                    let p = pos.to_logical::<f64>(sf);
                    m.progress_window_moved(&label, p.x, p.y);
                }
            }
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen { .. } => show_main_window(app),
            tauri::RunEvent::Exit => {
                if let Some(m) = app.try_state::<Arc<Manager>>() {
                    m.finalize_all();
                    m.save();
                    m.save_settings_now();
                }
            }
            _ => {}
        });
}
