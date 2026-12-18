use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Emitter, Wry};

use crate::manager::{Manager, TraySummary};
use crate::util::human_bytes;

const MAX_LISTED: usize = 6;

/// Items whose text changes every tick. The menu is only rebuilt when its shape changes, so an
/// open menu isn't yanked away while the numbers update.
struct Live {
    shape: String,
    status: Option<MenuItem<Wry>>,
    rows: Vec<MenuItem<Wry>>,
}

pub fn install(app: &AppHandle, m: Arc<Manager>) -> tauri::Result<()> {
    let icon = Image::from_bytes(include_bytes!("../icons/tray.png"))?;
    let tray = TrayIconBuilder::with_id("haul")
        .icon_templated(icon)
        .tooltip("Haul")
        .on_menu_event({
            let m = m.clone();
            move |app, ev| on_menu(app, &m, ev.id().as_ref())
        })
        .build(app)?;
    let live = Arc::new(Mutex::new(Live { shape: String::new(), status: None, rows: vec![] }));
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        let mut in_menu_bar = None;
        loop {
            tick.tick().await;
            let s = m.settings();
            if in_menu_bar != Some(s.menu_bar) {
                in_menu_bar = Some(s.menu_bar);
                let _ = tray.set_visible(s.menu_bar);
                // Lives in the menu bar only; with that icon turned off the Dock is the only way back in.
                #[cfg(target_os = "macos")]
                let _ = app.set_activation_policy(if s.menu_bar {
                    tauri::ActivationPolicy::Accessory
                } else {
                    tauri::ActivationPolicy::Regular
                });
            }
            if !s.menu_bar {
                continue;
            }
            let sum = m.tray_summary();
            let title = (s.menu_bar_speed && !sum.active.is_empty()).then(|| format!("{}/s", human_bytes(sum.speed)));
            let _ = tray.set_title(title);
            let _ = refresh(&app, &tray, &live, &sum);
        }
    });
    Ok(())
}

fn status_line(s: &TraySummary) -> String {
    if let Some((action, secs)) = &s.when_done {
        let verb = match action.as_str() {
            "sleep" => "Sleeping",
            "shutdown" => "Shutting down",
            _ => "Quitting",
        };
        return format!("All done · {verb} in {secs}s");
    }
    match s.active.len() {
        0 => match &s.scheduled {
            Some((n, at)) => format!("{n} waiting for {at}"),
            None if s.queued > 0 => format!("{} queued", s.queued),
            None => "Nothing downloading".into(),
        },
        n => format!("{n} downloading · {}/s", human_bytes(s.speed)),
    }
}

fn row_text((_, name, pct, speed): &(String, String, Option<u64>, u64)) -> String {
    let name = if name.chars().count() > 34 { format!("{}…", name.chars().take(33).collect::<String>()) } else { name.clone() };
    match pct {
        Some(p) => format!("{name}   {p}% · {}/s", human_bytes(*speed)),
        None => format!("{name}   {}/s", human_bytes(*speed)),
    }
}

fn refresh(app: &AppHandle, tray: &TrayIcon, live: &Mutex<Live>, s: &TraySummary) -> tauri::Result<()> {
    let listed: Vec<_> = s.active.iter().take(MAX_LISTED).collect();
    let shape = format!(
        "{}|{}|{}|{}|{}",
        listed.iter().map(|a| a.0.as_str()).collect::<Vec<_>>().join(","),
        s.active.len() > MAX_LISTED,
        !s.active.is_empty() || s.queued > 0,
        s.paused > 0,
        s.scheduled.is_some(),
    ) + if s.when_done.is_some() { "|done" } else { "" };
    let mut live = live.lock();
    if live.shape == shape {
        if let Some(item) = &live.status {
            item.set_text(status_line(s))?;
        }
        for (item, a) in live.rows.iter().zip(&listed) {
            item.set_text(row_text(a))?;
        }
        return Ok(());
    }

    let menu = Menu::new(app)?;
    let status = MenuItem::with_id(app, "status", status_line(s), false, None::<&str>)?;
    menu.append(&status)?;
    let mut rows = vec![];
    for a in &listed {
        let item = MenuItem::with_id(app, format!("dl:{}", a.0), row_text(a), true, None::<&str>)?;
        menu.append(&item)?;
        rows.push(item);
    }
    if s.active.len() > MAX_LISTED {
        menu.append(&MenuItem::with_id(app, "show", format!("and {} more…", s.active.len() - MAX_LISTED), true, None::<&str>)?)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    if s.when_done.is_some() {
        menu.append(&MenuItem::with_id(app, "cancel_done", "Cancel", true, None::<&str>)?)?;
    }
    if s.scheduled.is_some() {
        menu.append(&MenuItem::with_id(app, "start_queue", "Start waiting downloads now", true, None::<&str>)?)?;
    }
    if !s.active.is_empty() || s.queued > 0 {
        menu.append(&MenuItem::with_id(app, "pause_all", "Pause all", true, None::<&str>)?)?;
    }
    if s.paused > 0 {
        menu.append(&MenuItem::with_id(app, "resume_all", "Resume all", true, None::<&str>)?)?;
    }
    menu.append(&MenuItem::with_id(app, "show", "Open Haul", true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "settings", "Settings…", true, None::<&str>)?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(app, "quit", "Quit Haul", true, Some("CmdOrCtrl+Q"))?)?;
    tray.set_menu(Some(menu))?;
    *live = Live { shape, status: Some(status), rows };
    Ok(())
}

fn on_menu(app: &AppHandle, m: &Arc<Manager>, id: &str) {
    match id {
        "pause_all" => m.pause_all(),
        "resume_all" => m.resume_all(),
        "start_queue" => m.start_queue_now(),
        "cancel_done" => m.cancel_when_done(),
        "quit" => crate::request_quit(app),
        "show" => crate::show_main_window(app),
        "settings" => {
            crate::show_main_window(app);
            let _ = app.emit_to("main", "open-settings", ());
        }
        other => {
            if let Some(dl) = other.strip_prefix("dl:") {
                crate::show_main_window(app);
                let _ = app.emit_to("main", "select", dl.to_string());
            }
        }
    }
}
