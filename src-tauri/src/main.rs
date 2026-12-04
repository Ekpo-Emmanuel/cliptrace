#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cliptrace_core::{
    BrowseFilter, CaptureConfig, ClipCard, Embedder, NewClip, Store, UpsertOutcome, hybrid_search,
    load_or_create, run_listener, set_clipboard_text,
};
use serde::{Deserialize, Serialize};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, DispatchMessageW, GetMessageW, MSG, TranslateMessage, WM_HOTKEY,
};
use windows::core::PCWSTR;

struct AppState {
    embedder: Mutex<Option<Embedder>>,
    /// Background embedding worker. Shared with the capture thread so commands such as tagging
    /// can queue a clip for a fresh vector. None when the data directory could not be resolved.
    worker: Option<Arc<cliptrace_core::EmbedWorker>>,
    paused: Arc<AtomicBool>,
    keyword_only: Arc<AtomicBool>,
    skip_clipboard: Arc<AtomicBool>,
    recent: Arc<Mutex<Vec<ClipCard>>>,
    pending_deletes: Arc<Mutex<Vec<i64>>>,
    ignore_blur_until: AtomicU64,
    focus_armed: AtomicBool,
    pause_item: Mutex<Option<MenuItem<tauri::Wry>>>,
    blocklist: Arc<RwLock<Vec<String>>>,
    ttl_hours: Arc<AtomicU32>,
    retention_days: Arc<AtomicU32>,
}

#[derive(Clone, Serialize)]
struct StatusDto {
    paused: bool,
    keyword_only: bool,
}

static SINGLETON: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

#[derive(Serialize)]
struct BrowsePayload {
    cards: Vec<ClipCard>,
    pinned: i64,
    total: i64,
    note: Option<String>,
    paused: bool,
}

#[derive(Serialize)]
struct TagDto {
    name: String,
    count: i64,
}

fn main() {
    if !acquire_singleton() {
        std::process::exit(0);
    }

    tauri::Builder::default()
        .setup(|app| {
            // Must run before anything loads the config: it tells a new install from an upgrade
            // by whether the config file already exists.
            apply_autostart_default();
            let paused = Arc::new(AtomicBool::new(false));
            let keyword_only = Arc::new(AtomicBool::new(false));
            let skip_clipboard = Arc::new(AtomicBool::new(false));
            let recent = Arc::new(Mutex::new(Vec::new()));
            let pending_deletes = Arc::new(Mutex::new(Vec::new()));
            let blocklist = Arc::new(RwLock::new(Vec::new()));
            let ttl_hours = Arc::new(AtomicU32::new(24));
            let retention_days = Arc::new(AtomicU32::new(90));
            let worker = build_embed_worker();
            spawn_embedding_backfill(worker.clone());
            spawn_backend(
                app.handle().clone(),
                worker.clone(),
                paused.clone(),
                skip_clipboard.clone(),
                recent.clone(),
                blocklist.clone(),
                ttl_hours.clone(),
                retention_days.clone(),
            );
            app.manage(AppState {
                embedder: Mutex::new(None),
                worker,
                paused: paused.clone(),
                keyword_only: keyword_only.clone(),
                skip_clipboard: skip_clipboard.clone(),
                recent: recent.clone(),
                pending_deletes: pending_deletes.clone(),
                ignore_blur_until: AtomicU64::new(0),
                focus_armed: AtomicBool::new(false),
                pause_item: Mutex::new(None),
                blocklist: blocklist.clone(),
                ttl_hours: ttl_hours.clone(),
                retention_days: retention_days.clone(),
            });
            build_tray(app.handle(), paused, keyword_only)?;
            spawn_hotkey_thread(app.handle().clone());
            warmup_embedder(app.handle().clone());
            open_welcome_on_first_run(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            browse_clips,
            list_recent,
            search_clips,
            list_tags,
            set_pinned,
            add_tag,
            remove_tag,
            mark_clip_secret,
            delete_clip,
            stage_delete,
            unstage_delete,
            clip_text,
            copy_clip,
            hide_popup,
            begin_move,
            set_popup_mode,
            get_settings,
            update_settings,
            status,
        ])
        .on_window_event(|window, event| {
            if window.label() != "popup" {
                return;
            }
            match event {
                tauri::WindowEvent::Moved(_) => {
                    if let Some(state) = window.try_state::<AppState>() {
                        state
                            .ignore_blur_until
                            .store(unix_ms() as u64 + 400, Ordering::SeqCst);
                    }
                }
                tauri::WindowEvent::Focused(true) => {
                    if let Some(state) = window.try_state::<AppState>() {
                        state.focus_armed.store(true, Ordering::SeqCst);
                    }
                }
                tauri::WindowEvent::Focused(false) => {
                    let Some(state) = window.try_state::<AppState>() else {
                        return;
                    };
                    if !state.focus_armed.load(Ordering::SeqCst) {
                        return;
                    }
                    let until = state.ignore_blur_until.load(Ordering::SeqCst);
                    if (unix_ms() as u64) < until {
                        return;
                    }
                    state.focus_armed.store(false, Ordering::SeqCst);
                    hide_popup_now(window.app_handle());
                }
                _ => {}
            }
        })
        .run(tauri::generate_context!())
        .expect("cliptrace-app");
}

fn acquire_singleton() -> bool {
    let name: Vec<u16> = "Local\\CliptraceSingleInstance\0".encode_utf16().collect();
    // Safety: name is a valid NUL-terminated UTF-16 buffer that lives for the call.
    // The mutex handle is leaked on purpose so it lasts the process lifetime.
    let result = unsafe { CreateMutexW(None, true, PCWSTR(name.as_ptr())) };
    match result {
        Ok(handle) => {
            SINGLETON.store(handle.0 as isize, std::sync::atomic::Ordering::SeqCst);
            let err = unsafe { GetLastError() };
            err != ERROR_ALREADY_EXISTS
        }
        Err(_) => {
            let err = unsafe { GetLastError() };
            err != ERROR_ALREADY_EXISTS
        }
    }
}

fn spawn_backend(
    app: AppHandle,
    worker: Option<Arc<cliptrace_core::EmbedWorker>>,
    paused: Arc<AtomicBool>,
    skip_clipboard: Arc<AtomicBool>,
    recent: Arc<Mutex<Vec<ClipCard>>>,
    blocklist: Arc<RwLock<Vec<String>>>,
    ttl_hours: Arc<AtomicU32>,
    retention_days: Arc<AtomicU32>,
) {
    std::thread::Builder::new()
        .name("cliptrace-capture".into())
        .spawn(move || {
            if let Err(err) = run_backend(
                app,
                worker,
                paused,
                skip_clipboard,
                recent,
                blocklist,
                ttl_hours,
                retention_days,
            ) {
                eprintln!("backend: {err}");
            }
        })
        .ok();
}

fn refresh_recent(store: &Store, recent: &Mutex<Vec<ClipCard>>) {
    if let Ok(cards) = store.list_cards(0, 50, &BrowseFilter::default()) {
        if let Ok(mut slot) = recent.lock() {
            *slot = cards.into_iter().map(for_ipc).collect();
        }
    }
}

fn run_backend(
    app: AppHandle,
    worker: Option<Arc<cliptrace_core::EmbedWorker>>,
    paused: Arc<AtomicBool>,
    skip_clipboard: Arc<AtomicBool>,
    recent: Arc<Mutex<Vec<ClipCard>>>,
    blocklist: Arc<RwLock<Vec<String>>>,
    ttl_hours: Arc<AtomicU32>,
    retention_days: Arc<AtomicU32>,
) -> anyhow::Result<()> {
    let paths = cliptrace_core::Paths::resolve()?;
    paths.ensure_data_dir()?;
    let config = load_or_create(&paths)?;
    if let Ok(mut live) = blocklist.write() {
        *live = config
            .blocklist
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
    }
    let store = Store::open(&paths.db_path)?;
    ttl_hours.store(config.secret_ttl_hours, Ordering::SeqCst);
    retention_days.store(config.retention_days, Ordering::SeqCst);
    let _ = store.purge(
        unix_ms(),
        retention_days.load(Ordering::SeqCst),
        ttl_hours.load(Ordering::SeqCst),
    );
    refresh_recent(&store, &recent);
    let db_purge = paths.db_path.clone();
    let (purge_ttl, purge_retention) = (ttl_hours.clone(), retention_days.clone());
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(3600));
        if let Ok(store) = Store::open(&db_purge) {
            let _ = store.purge(
                unix_ms(),
                purge_retention.load(Ordering::SeqCst),
                purge_ttl.load(Ordering::SeqCst),
            );
        }
    });

    let paused_for_capture = paused.clone();
    let recent_cache = recent.clone();
    run_listener(
        CaptureConfig {
            blocklist: Vec::new(),
            live_blocklist: Some(blocklist),
            paused: Some(paused_for_capture),
        },
        move |event| {
            if skip_clipboard.swap(false, Ordering::SeqCst) {
                return;
            }
            if paused.load(Ordering::SeqCst) {
                return;
            }
            let now_ms = unix_ms();
            match store.upsert_clip(
                &NewClip {
                    content: event.text,
                    source_exe: event.source_exe.clone(),
                    window_title: event.window_title,
                },
                now_ms,
                ttl_hours.load(Ordering::SeqCst),
            ) {
                Ok(UpsertOutcome::Inserted { id }) | Ok(UpsertOutcome::Duplicate { id, .. }) => {
                    refresh_recent(&store, &recent_cache);
                    let _ = app.emit("clips-changed", id);
                    if let Some(worker) = &worker {
                        if store.has_embedding(id).ok() == Some(false) {
                            if let Ok(search_text) = store.clip_search_text(id) {
                                worker.submit(id, search_text);
                            }
                        }
                    }
                }
                Err(err) => {
                    eprintln!(
                        "store error exe={} text_len skipped: {err}",
                        event.source_exe
                    );
                }
            }
        },
    )?;
    Ok(())
}

/// Start the background embedding worker. It loads the model on its first job.
fn build_embed_worker() -> Option<Arc<cliptrace_core::EmbedWorker>> {
    let paths = cliptrace_core::Paths::resolve().ok()?;
    let config = load_or_create(&paths).ok()?;
    let dll = config.resolved_onnxruntime_path(&paths);
    Some(Arc::new(cliptrace_core::EmbedWorker::spawn(
        paths.models_dir.clone(),
        paths.db_path.clone(),
        dll,
    )))
}

/// Queue every clip that has no vector, such as one captured while the model was unavailable or
/// one whose vector was dropped when its tags changed. Jobs go in small batches and wait for the
/// worker to catch up, so a clip the user copies or tags meanwhile is not stuck behind thousands.
fn spawn_embedding_backfill(worker: Option<Arc<cliptrace_core::EmbedWorker>>) {
    let Some(worker) = worker else {
        return;
    };
    std::thread::spawn(move || {
        // Let the window and hotkey come up first.
        std::thread::sleep(Duration::from_secs(5));
        let Ok(paths) = cliptrace_core::Paths::resolve() else {
            return;
        };
        let Ok(store) = Store::open(&paths.db_path) else {
            return;
        };
        let Ok(missing) = store.clips_missing_embeddings() else {
            return;
        };
        let batch = cliptrace_core::backfill_batch_size();
        for (id, search_text) in missing {
            while worker.queued() >= batch {
                std::thread::sleep(cliptrace_core::backfill_sleep());
            }
            worker.submit(id, search_text);
        }
    });
}

/// Ask the worker for a fresh vector after a clip's text changed. Errors are ignored: the clip
/// still has keyword search, and the next startup pass queues it again.
fn requeue_embedding(state: &AppState, store: &Store, id: i64) {
    if let Some(worker) = &state.worker {
        if let Ok(search_text) = store.clip_search_text(id) {
            worker.submit(id, search_text);
        }
    }
}

fn warmup_embedder(app: AppHandle) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        let Ok(paths) = cliptrace_core::Paths::resolve() else {
            return;
        };
        let Ok(config) = load_or_create(&paths) else {
            return;
        };
        let dll = config.resolved_onnxruntime_path(&paths);
        match Embedder::load(&paths.models_dir, &dll) {
            Ok(embedder) => {
                if let Some(state) = app.try_state::<AppState>() {
                    if let Ok(mut slot) = state.embedder.lock() {
                        *slot = Some(embedder);
                    }
                }
            }
            Err(err) => {
                eprintln!("embed warmup: {err}");
                if let Some(state) = app.try_state::<AppState>() {
                    state.keyword_only.store(true, Ordering::SeqCst);
                }
            }
        }
    });
}

fn build_tray(
    app: &AppHandle,
    paused: Arc<AtomicBool>,
    keyword_only: Arc<AtomicBool>,
) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "Open", true, None::<&str>)?;
    let pause = MenuItem::with_id(app, "pause", "Pause capture", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &pause, &quit])?;
    let pause_item = pause.clone();
    if let Some(state) = app.try_state::<AppState>() {
        if let Ok(mut slot) = state.pause_item.lock() {
            *slot = Some(pause.clone());
        }
    }
    TrayIconBuilder::with_id("main")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .tooltip("Cliptrace")
        .on_menu_event(move |app, event| match event.id.as_ref() {
            "open" => show_popup(app),
            "pause" => {
                let now = !paused.load(Ordering::SeqCst);
                paused.store(now, Ordering::SeqCst);
                let label = if now {
                    "Resume capture"
                } else {
                    "Pause capture"
                };
                let _ = pause_item.set_text(label);
                let _ = app.emit(
                    "status-changed",
                    StatusDto {
                        paused: now,
                        keyword_only: keyword_only.load(Ordering::SeqCst),
                    },
                );
            }
            "quit" => {
                flush_pending(app);
                app.exit(0);
            }
            _ => {}
        })
        .build(app)?;
    Ok(())
}

fn spawn_hotkey_thread(app: AppHandle) {
    std::thread::Builder::new()
        .name("cliptrace-hotkey".into())
        .spawn(move || {
            let hotkey = load_hotkey_string();
            let Some((modifiers, vk)) = parse_hotkey(&hotkey) else {
                eprintln!("hotkey parse failed: {hotkey}");
                notify_hotkey_failed(&app, &hotkey);
                return;
            };
            // Safety: no HWND; this thread owns the hotkey message loop.
            let ok = unsafe { RegisterHotKey(HWND::default(), 1, modifiers | MOD_NOREPEAT, vk) };
            if ok.is_err() {
                eprintln!("RegisterHotKey failed for {hotkey}");
                notify_hotkey_failed(&app, &hotkey);
                return;
            }
            loop {
                let mut msg = MSG::default();
                let status = unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) };
                if status.0 <= 0 {
                    break;
                }
                if msg.message == WM_HOTKEY {
                    let handle = app.clone();
                    let _ = app.run_on_main_thread(move || show_popup(&handle));
                } else {
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
        })
        .ok();
}

fn load_hotkey_string() -> String {
    cliptrace_core::Paths::resolve()
        .ok()
        .and_then(|p| load_or_create(&p).ok())
        .map(|c| c.hotkey)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Ctrl+Alt+V".to_string())
}

fn parse_hotkey(spec: &str) -> Option<(HOT_KEY_MODIFIERS, u32)> {
    let mut mods = HOT_KEY_MODIFIERS(0);
    let mut vk = None;
    for part in spec.split('+') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        match p.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods |= MOD_CONTROL,
            "alt" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "win" | "super" | "meta" => mods |= MOD_WIN,
            one if one.len() == 1 => {
                vk = Some(u32::from(one.as_bytes()[0].to_ascii_uppercase()));
            }
            _ => return None,
        }
    }
    Some((mods, vk?))
}

fn notify_hotkey_failed(app: &AppHandle, hotkey: &str) {
    if let Some(tray) = app.tray_by_id("main") {
        let _ = tray.set_tooltip(Some(&format!(
            "Cliptrace: hotkey {hotkey} failed, tray Open still works"
        )));
    }
}

/// "Start with Windows" is on by default. Apply that once, so a later opt-out in Settings stays
/// off. A new install (no config file yet) just gets it. An upgrade gets it too, plus a notice in
/// the popup. Someone who already has the Run entry is left alone. Debug builds skip all of this
/// so a dev run never puts a `target\debug` path into the user's Run key.
fn apply_autostart_default() {
    use cliptrace_core::DefaultAction;
    if cfg!(debug_assertions) {
        return;
    }
    let Ok(paths) = cliptrace_core::Paths::resolve() else {
        return;
    };
    let is_new_install = !paths.config_path.exists();
    let Ok(mut config) = load_or_create(&paths) else {
        return;
    };
    let action = cliptrace_core::plan_default(
        config.autostart_initialized,
        is_new_install,
        cliptrace_core::is_autostart_enabled(),
    );
    match action {
        DefaultAction::Skip => return,
        DefaultAction::MarkDone => config.autostart = true,
        DefaultAction::Enable { notice } => {
            let Ok(exe) = std::env::current_exe() else {
                return;
            };
            // Only record the default as applied when the registry write worked, so a failure
            // retries at the next launch.
            if cliptrace_core::set_autostart(true, &exe).is_err() {
                return;
            }
            config.autostart = true;
            config.autostart_notice_pending = notice;
        }
    }
    config.autostart_initialized = true;
    let _ = cliptrace_core::save(&paths, &config);
}

/// On the first launch after install the app would otherwise sit silently in the tray, so open
/// the popup once; the UI shows the welcome screen while `welcome_seen` is false.
fn open_welcome_on_first_run(app: AppHandle) {
    std::thread::spawn(move || {
        let pending = cliptrace_core::Paths::resolve()
            .ok()
            .and_then(|paths| load_or_create(&paths).ok())
            .is_some_and(|config| !config.welcome_seen);
        if !pending {
            return;
        }
        // Give the hidden webview time to load its UI before the window is shown.
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || show_popup(&handle));
    });
}

fn show_popup(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("popup") {
        let cached = app
            .try_state::<AppState>()
            .and_then(|state| state.recent.lock().ok().map(|g| g.clone()))
            .unwrap_or_default();
        let paused = app
            .try_state::<AppState>()
            .map(|state| state.paused.load(Ordering::SeqCst))
            .unwrap_or(false);
        let keyword_only = app
            .try_state::<AppState>()
            .map(|state| state.keyword_only.load(Ordering::SeqCst))
            .unwrap_or(false);
        let payload = serde_json::json!({
            "cards": cached,
            "paused": paused,
            "keyword_only": keyword_only
        });
        let script = format!(
            "window.cliptraceOnOpen && window.cliptraceOnOpen({payload})"
        );
        if let Some(state) = app.try_state::<AppState>() {
            state.focus_armed.store(false, Ordering::SeqCst);
            state
                .ignore_blur_until
                .store(unix_ms() as u64 + 800, Ordering::SeqCst);
        }
        // Hotkey threads are not allowed to steal foreground without this.
        // ASFW_ANY (u32::MAX) is the documented wildcard process id.
        let _ = unsafe { AllowSetForegroundWindow(u32::MAX) };
        // A popup that is already on screen stays where it is.
        if !win.is_visible().unwrap_or(false) {
            place_popup(&win);
        }
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
        let _ = win.eval(script);
        ensure_popup_focus(app, win);
    }
}

/// The first open after launch can miss focus: the webview is still starting, so no
/// `Focused(true)` event arrives and click-outside never hides the popup. Retry the focus
/// for a short while, and arm blur-to-hide once the window really has focus.
fn ensure_popup_focus(app: &AppHandle, win: tauri::WebviewWindow) {
    let app = app.clone();
    std::thread::spawn(move || {
        for _ in 0..8 {
            std::thread::sleep(std::time::Duration::from_millis(120));
            if !win.is_visible().unwrap_or(false) {
                return;
            }
            if win.is_focused().unwrap_or(false) {
                if let Some(state) = app.try_state::<AppState>() {
                    state.focus_armed.store(true, Ordering::SeqCst);
                }
                return;
            }
            let _ = win.set_focus();
        }
    });
}

fn hide_popup_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("popup") {
        let _ = win.eval("window.cliptraceOnHide && window.cliptraceOnHide()");
        save_popup_position(&win);
        let _ = win.hide();
    }
}

fn monitor_areas(win: &tauri::WebviewWindow) -> Vec<cliptrace_core::Area> {
    win.available_monitors()
        .unwrap_or_default()
        .iter()
        .map(|m| cliptrace_core::Area {
            x: m.position().x,
            y: m.position().y,
            width: m.size().width as i32,
            height: m.size().height as i32,
        })
        .collect()
}

/// Put the popup where the user left it. Centre it when it has no saved position, or when that
/// position is no longer reachable, for example after a monitor was unplugged.
fn place_popup(win: &tauri::WebviewWindow) {
    let saved = cliptrace_core::Paths::resolve()
        .ok()
        .and_then(|paths| load_or_create(&paths).ok())
        .and_then(|config| config.popup_x.zip(config.popup_y));
    let width = win.outer_size().map(|s| s.width as i32).unwrap_or(0);
    match saved {
        Some((x, y)) if cliptrace_core::is_reachable((x, y), width, &monitor_areas(win)) => {
            let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
        }
        _ => {
            let _ = win.center();
        }
    }
}

/// Remember where the popup is, so it reopens there, also after a restart.
fn save_popup_position(win: &tauri::WebviewWindow) {
    // Hidden and minimized windows do not report a position worth keeping.
    if !win.is_visible().unwrap_or(false) || win.is_minimized().unwrap_or(false) {
        return;
    }
    let Ok(position) = win.outer_position() else {
        return;
    };
    let Ok(paths) = cliptrace_core::Paths::resolve() else {
        return;
    };
    let Ok(mut config) = load_or_create(&paths) else {
        return;
    };
    if (config.popup_x, config.popup_y) == (Some(position.x), Some(position.y)) {
        return;
    }
    config.popup_x = Some(position.x);
    config.popup_y = Some(position.y);
    if let Err(err) = cliptrace_core::save(&paths, &config) {
        eprintln!("popup position not saved: {err}");
    }
}

fn for_ipc(mut card: ClipCard) -> ClipCard {
    if card.kind != "secret" {
        card.body.clear();
    }
    card
}

fn flush_pending(app: &AppHandle) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let ids = state
        .pending_deletes
        .lock()
        .map(|mut v| std::mem::take(&mut *v))
        .unwrap_or_default();
    if ids.is_empty() {
        return;
    }
    if let Ok(store) = open_store() {
        for id in ids {
            let _ = store.delete_clip(id);
        }
        refresh_recent(&store, &state.recent);
    }
}

fn hide_popup_now(app: &AppHandle) {
    flush_pending(app);
    hide_popup_window(app);
}

#[tauri::command]
fn hide_popup(app: AppHandle) {
    hide_popup_now(&app);
}

/// Resize the popup between Full view (880x580) and Quick paste (380x440).
#[tauri::command]
fn set_popup_mode(app: AppHandle, compact: bool, state: tauri::State<AppState>) {
    let Some(win) = app.get_webview_window("popup") else {
        return;
    };
    // Resizing can fire a spurious blur; do not hide the popup because of it.
    state
        .ignore_blur_until
        .store(unix_ms() as u64 + 800, Ordering::SeqCst);
    let (width, height) = if compact { (380.0, 440.0) } else { (880.0, 580.0) };
    let before = win.outer_position().ok().zip(win.outer_size().ok());
    let _ = win.set_size(tauri::LogicalSize::new(width, height));
    // Keep the top-left corner where the user put it, nudged back if the new size hangs off.
    let scale = win.scale_factor().unwrap_or(1.0);
    let new_size = ((width * scale).round() as i32, (height * scale).round() as i32);
    let target = before.and_then(|(pos, size)| {
        cliptrace_core::fit_after_resize(
            (pos.x, pos.y),
            (size.width as i32, size.height as i32),
            new_size,
            &monitor_areas(&win),
        )
    });
    match target {
        Some((x, y)) => {
            let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
        }
        None => {
            let _ = win.center();
        }
    }
}

#[tauri::command]
fn begin_move(state: tauri::State<AppState>) {
    state
        .ignore_blur_until
        .store(unix_ms() as u64 + 5_000, Ordering::SeqCst);
}

fn open_store() -> Result<Store, String> {
    let paths = cliptrace_core::Paths::resolve().map_err(|e| e.to_string())?;
    Store::open(&paths.db_path).map_err(|e| e.to_string())
}

fn scope_for(tab: &str, tag: &str) -> BrowseFilter {
    let mut filter = BrowseFilter::default();
    if tab == "pinned" {
        filter.pinned_only = true;
    }
    if !tag.trim().is_empty() {
        filter.tags.push(tag.trim().to_string());
    }
    filter
}

#[tauri::command]
fn browse_clips(
    query: String,
    tab: String,
    tag: String,
    offset: i64,
    state: tauri::State<AppState>,
) -> Result<BrowsePayload, String> {
    let paths = cliptrace_core::Paths::resolve().map_err(|e| e.to_string())?;
    let store = Store::open(&paths.db_path).map_err(|e| e.to_string())?;
    let filter = scope_for(&tab, &tag);
    let pinned = store.pinned_count().map_err(|e| e.to_string())?;
    let total = store.clip_count().map_err(|e| e.to_string())?;
    let paused = state.paused.load(Ordering::SeqCst);
    let trimmed = query.trim();
    if trimmed.is_empty() {
        let cards: Vec<ClipCard> = store
            .list_cards(offset.max(0), 50, &filter)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(for_ipc)
            .collect();
        if offset <= 0 && tab == "recent" && tag.trim().is_empty() {
            if let Ok(mut slot) = state.recent.lock() {
                *slot = cards.clone();
            }
        }
        return Ok(BrowsePayload {
            cards,
            pinned,
            total,
            note: None,
            paused,
        });
    }
    let now_ms = unix_ms();
    let mut note = None;
    let mut vector = None;
    let (stripped, _) = cliptrace_core::parse_hash_tags(trimmed);
    let parsed = cliptrace_core::parse_time_phrase(
        &stripped,
        cliptrace_core::local_from_unix_ms(now_ms),
    );
    if cliptrace_core::fts_or_query(&parsed.text).is_some() {
        match state.embedder.lock() {
            Ok(mut slot) => {
                if slot.is_none() {
                    let config = load_or_create(&paths).map_err(|e| e.to_string())?;
                    let dll = config.resolved_onnxruntime_path(&paths);
                    match Embedder::load(&paths.models_dir, &dll) {
                        Ok(e) => *slot = Some(e),
                        Err(err) => {
                            note = Some(format!("keyword-only: {err}"));
                            state.keyword_only.store(true, Ordering::SeqCst);
                        }
                    }
                }
                if let Some(embedder) = slot.as_mut() {
                    match embedder.embed_query(&parsed.text, true) {
                        Ok(v) => {
                            vector = Some(v);
                            state.keyword_only.store(false, Ordering::SeqCst);
                        }
                        Err(err) => {
                            note = Some(format!("keyword-only: {err}"));
                            state.keyword_only.store(true, Ordering::SeqCst);
                        }
                    }
                }
            }
            Err(_) => {
                note = Some("keyword-only: embedder lock".into());
                state.keyword_only.store(true, Ordering::SeqCst);
            }
        }
    }
    let outcome = hybrid_search(&store, trimmed, now_ms, 50, vector.as_deref(), &filter)
        .map_err(|e| e.to_string())?;
    if outcome.keyword_only && note.is_none() && vector.is_none() {
        if let Ok(config) = load_or_create(&paths) {
            let dll = config.resolved_onnxruntime_path(&paths);
            if !dll.is_file() {
                note = Some("keyword-only: onnxruntime.dll missing".into());
                state.keyword_only.store(true, Ordering::SeqCst);
            }
        }
    }
    let ids: Vec<i64> = outcome.hits.iter().map(|h| h.id).collect();
    let cards = store
        .cards_for_ids(&ids)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(for_ipc)
        .collect();
    Ok(BrowsePayload {
        cards,
        pinned,
        total,
        note,
        paused,
    })
}

#[tauri::command]
fn list_recent(
    offset: i64,
    limit: i64,
    tab: String,
    tag: String,
    state: tauri::State<AppState>,
) -> Result<BrowsePayload, String> {
    browse_clips(String::new(), tab, tag, offset, state).map(|mut p| {
        if limit > 0 {
            p.cards.truncate(limit as usize);
        }
        p
    })
}

#[tauri::command]
fn search_clips(
    query: String,
    tab: String,
    tag: String,
    state: tauri::State<AppState>,
) -> Result<BrowsePayload, String> {
    browse_clips(query, tab, tag, 0, state)
}

#[tauri::command]
fn list_tags() -> Result<Vec<TagDto>, String> {
    let store = open_store()?;
    let tags = store.list_tags().map_err(|e| e.to_string())?;
    Ok(tags
        .into_iter()
        .map(|t| TagDto {
            name: t.name,
            count: t.count,
        })
        .collect())
}

#[tauri::command]
fn set_pinned(id: i64, pinned: bool) -> Result<ClipCard, String> {
    let paths = cliptrace_core::Paths::resolve().map_err(|e| e.to_string())?;
    let config = load_or_create(&paths).map_err(|e| e.to_string())?;
    let store = Store::open(&paths.db_path).map_err(|e| e.to_string())?;
    if pinned {
        store.pin_clip(id, unix_ms()).map_err(|e| e.to_string())?;
    } else {
        store
            .unpin_clip(id, unix_ms(), config.secret_ttl_hours)
            .map_err(|e| e.to_string())?;
    }
    one_card(&store, id)
}

#[tauri::command]
fn add_tag(id: i64, tag: String, state: tauri::State<AppState>) -> Result<ClipCard, String> {
    let store = open_store()?;
    store.tag_clip(id, &tag).map_err(|e| e.to_string())?;
    // Tagging drops the clip's vector, so queue a new one that includes the tag.
    requeue_embedding(&state, &store, id);
    one_card(&store, id)
}

#[tauri::command]
fn remove_tag(id: i64, tag: String, state: tauri::State<AppState>) -> Result<ClipCard, String> {
    let store = open_store()?;
    store.untag_clip(id, &tag).map_err(|e| e.to_string())?;
    requeue_embedding(&state, &store, id);
    one_card(&store, id)
}

#[tauri::command]
fn mark_clip_secret(id: i64) -> Result<ClipCard, String> {
    let paths = cliptrace_core::Paths::resolve().map_err(|e| e.to_string())?;
    let config = load_or_create(&paths).map_err(|e| e.to_string())?;
    let store = Store::open(&paths.db_path).map_err(|e| e.to_string())?;
    store
        .mark_secret(id, unix_ms(), config.secret_ttl_hours)
        .map_err(|e| e.to_string())?;
    one_card(&store, id)
}

fn one_card(store: &Store, id: i64) -> Result<ClipCard, String> {
    let mut cards = store.cards_for_ids(&[id]).map_err(|e| e.to_string())?;
    let card = cards.pop().ok_or_else(|| format!("clip {id} not found"))?;
    Ok(for_ipc(card))
}

#[tauri::command]
fn clip_text(id: i64) -> Result<String, String> {
    let store = open_store()?;
    store.clip_plain_text(id).map_err(|e| e.to_string())
}

#[tauri::command]
fn status(state: tauri::State<AppState>) -> StatusDto {
    StatusDto {
        paused: state.paused.load(Ordering::SeqCst),
        keyword_only: state.keyword_only.load(Ordering::SeqCst),
    }
}

#[derive(Serialize)]
struct SettingsDto {
    paused: bool,
    keyword_only: bool,
    hotkey: String,
    secret_ttl_hours: u32,
    retention_days: u32,
    blocklist: Vec<String>,
    autostart: bool,
    /// True once after an upgrade switched "start with Windows" on, until it is dismissed.
    autostart_notice: bool,
    welcomed: bool,
    data_dir: String,
    version: String,
}

#[derive(Deserialize, Default)]
struct SettingsPatch {
    paused: Option<bool>,
    welcomed: Option<bool>,
    autostart: Option<bool>,
    autostart_notice_dismissed: Option<bool>,
    secret_ttl_hours: Option<u32>,
    retention_days: Option<u32>,
    blocklist: Option<Vec<String>>,
}

fn settings_dto(state: &AppState, config: &cliptrace_core::Config, data_dir: &std::path::Path) -> SettingsDto {
    SettingsDto {
        paused: state.paused.load(Ordering::SeqCst),
        keyword_only: state.keyword_only.load(Ordering::SeqCst),
        hotkey: config.hotkey.clone(),
        secret_ttl_hours: config.secret_ttl_hours,
        retention_days: config.retention_days,
        blocklist: config.blocklist.clone(),
        autostart: cliptrace_core::is_autostart_enabled(),
        autostart_notice: config.autostart_notice_pending,
        welcomed: config.welcome_seen,
        data_dir: data_dir.to_string_lossy().into_owned(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

#[tauri::command]
fn get_settings(state: tauri::State<AppState>) -> Result<SettingsDto, String> {
    let paths = cliptrace_core::Paths::resolve().map_err(|e| e.to_string())?;
    let config = load_or_create(&paths).map_err(|e| e.to_string())?;
    Ok(settings_dto(&state, &config, &paths.data_dir))
}

#[tauri::command]
fn update_settings(
    app: AppHandle,
    patch: SettingsPatch,
    state: tauri::State<AppState>,
) -> Result<SettingsDto, String> {
    let paths = cliptrace_core::Paths::resolve().map_err(|e| e.to_string())?;
    let mut config = load_or_create(&paths).map_err(|e| e.to_string())?;

    if let Some(days) = patch.retention_days {
        if !(1..=3650).contains(&days) {
            return Err("History length must be 1 to 3650 days".into());
        }
        state.retention_days.store(days, Ordering::SeqCst);
        config.retention_days = days;
    }
    if let Some(hours) = patch.secret_ttl_hours {
        // u32::MAX means "never": keep secrets until the user deletes them.
        if hours != cliptrace_core::SECRET_TTL_NEVER && !(1..=720).contains(&hours) {
            return Err("Secret self-clear must be 1 to 720 hours, or never".into());
        }
        state.ttl_hours.store(hours, Ordering::SeqCst);
        config.secret_ttl_hours = hours;
    }
    if let Some(list) = patch.blocklist {
        let mut clean: Vec<String> = Vec::new();
        for item in list {
            let name = item.trim().to_lowercase();
            if name.is_empty() || name.len() > 128 || clean.contains(&name) {
                continue;
            }
            clean.push(name);
        }
        if clean.len() > 100 {
            return Err("At most 100 ignored apps".into());
        }
        if let Ok(mut live) = state.blocklist.write() {
            *live = clean.clone();
        }
        config.blocklist = clean;
    }
    if let Some(enabled) = patch.autostart {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        cliptrace_core::set_autostart(enabled, &exe).map_err(|e| e.to_string())?;
        config.autostart = enabled;
        // Changing the setting means the user has seen it, so the notice is not needed.
        config.autostart_notice_pending = false;
    }
    if patch.autostart_notice_dismissed == Some(true) {
        config.autostart_notice_pending = false;
    }
    if let Some(done) = patch.welcomed {
        config.welcome_seen = done;
    }
    cliptrace_core::save(&paths, &config).map_err(|e| e.to_string())?;

    if let Some(now) = patch.paused {
        state.paused.store(now, Ordering::SeqCst);
        if let Ok(slot) = state.pause_item.lock() {
            if let Some(item) = slot.as_ref() {
                let _ = item.set_text(if now { "Resume capture" } else { "Pause capture" });
            }
        }
        let _ = app.emit(
            "status-changed",
            StatusDto {
                paused: now,
                keyword_only: state.keyword_only.load(Ordering::SeqCst),
            },
        );
    }
    Ok(settings_dto(&state, &config, &paths.data_dir))
}

#[tauri::command]
fn copy_clip(id: i64, state: tauri::State<AppState>) -> Result<(), String> {
    let store = open_store()?;
    let content = store.clip_content(id).map_err(|e| e.to_string())?;
    state.skip_clipboard.store(true, Ordering::SeqCst);
    if let Err(err) = set_clipboard_text(&content) {
        state.skip_clipboard.store(false, Ordering::SeqCst);
        return Err(err.to_string());
    }
    Ok(())
}

#[tauri::command]
fn delete_clip(id: i64, state: tauri::State<AppState>) -> Result<(), String> {
    if let Ok(mut pending) = state.pending_deletes.lock() {
        pending.retain(|x| *x != id);
    }
    let store = open_store()?;
    store.delete_clip(id).map_err(|e| e.to_string())?;
    refresh_recent(&store, &state.recent);
    Ok(())
}

#[tauri::command]
fn stage_delete(id: i64, state: tauri::State<AppState>) -> Result<(), String> {
    let mut pending = state
        .pending_deletes
        .lock()
        .map_err(|_| "pending deletes lock".to_string())?;
    if !pending.contains(&id) {
        pending.push(id);
    }
    Ok(())
}

#[tauri::command]
fn unstage_delete(id: i64, state: tauri::State<AppState>) -> Result<(), String> {
    let mut pending = state
        .pending_deletes
        .lock()
        .map_err(|_| "pending deletes lock".to_string())?;
    pending.retain(|x| *x != id);
    Ok(())
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
