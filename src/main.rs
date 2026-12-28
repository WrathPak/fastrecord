// Hide the console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod api;
mod app;
mod audio;
mod buffer;
mod config;
mod games;
mod hotkeys;
mod mux;
mod notify;
mod settings;
mod startup;
mod tray;
mod types;
mod video;
mod winreg;

use api::{ApiServer, Controller};
use app::App;
use config::{Action, Config, HotkeyBinding};
use crossbeam_channel::{unbounded, Receiver, Sender};
use global_hotkey::{GlobalHotKeyEvent, HotKeyState};
use parking_lot::Mutex;
use std::os::windows::process::CommandExt;
use std::sync::Arc;
use tray::TrayCmd;
use tray_icon::menu::MenuEvent;
use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};
use windows::core::HSTRING;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HANDLE, LPARAM, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::Threading::{CreateEventW, CreateMutexW, GetCurrentThreadId, SetEvent, WaitForSingleObject, INFINITE};
use windows::Win32::UI::WindowsAndMessaging::*;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

enum Job {
    Action(Action),
    Tray(TrayCmd),
}

/// Messages for the UI (main) thread, which owns the hotkey manager.
enum Ui {
    Rebind(Vec<HotkeyBinding>),
    StartupChecked(bool),
}

fn init_logging() {
    use simplelog::*;
    let mut loggers: Vec<Box<dyn SharedLogger>> = Vec::new();
    let level = if cfg!(debug_assertions) { LevelFilter::Debug } else { LevelFilter::Info };
    let _ = std::fs::create_dir_all(config::config_dir());
    if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(config::config_dir().join("fastrecord.log")) {
        loggers.push(WriteLogger::new(level, log_config(), f));
    }
    if cfg!(debug_assertions) {
        loggers.push(TermLogger::new(level, log_config(), TerminalMode::Mixed, ColorChoice::Auto));
    }
    let _ = CombinedLogger::init(loggers);
}

fn log_config() -> simplelog::Config {
    let mut b = simplelog::ConfigBuilder::new();
    let _ = b.set_time_offset_to_local();
    b.set_time_format_rfc3339().build()
}

fn run_hidden(prog: &str, args: &[&std::ffi::OsStr]) {
    let _ = std::process::Command::new(prog).args(args).creation_flags(CREATE_NO_WINDOW).spawn();
}

fn copy_to_clipboard(text: &str) {
    use std::io::Write;
    use std::process::Stdio;
    if let Ok(mut c) = std::process::Command::new("clip").stdin(Stdio::piped()).creation_flags(CREATE_NO_WINDOW).spawn() {
        if let Some(mut si) = c.stdin.take() {
            let _ = si.write_all(text.as_bytes());
        }
        let _ = c.wait();
    }
}

fn worker(
    rx: Receiver<Job>,
    app: Arc<App>,
    api: Arc<Mutex<Option<ApiServer>>>,
    settings: Arc<settings::Settings>,
    ui_tx: Sender<Ui>,
    main_tid: u32,
) {
    let wake = move || unsafe {
        let _ = PostThreadMessageW(main_tid, WM_NULL, WPARAM(0), LPARAM(0));
    };
    for job in rx {
        match job {
            Job::Action(a) => app.execute(&a),
            Job::Tray(cmd) => match cmd {
                TrayCmd::Save => app.execute(&Action::Save { seconds: None }),
                TrayCmd::Toggle => app.execute(&Action::Toggle),
                TrayCmd::OpenFolder => {
                    let dir = app.config().save_dir;
                    let _ = std::fs::create_dir_all(&dir);
                    run_hidden("explorer.exe", &[dir.as_os_str()]);
                }
                TrayCmd::Settings => settings.open(),
                TrayCmd::CopyUrl => copy_to_clipboard(&api::url_with_token(&app.config().api)),
                TrayCmd::ToggleStartup => {
                    if let Err(e) = startup::set_enabled(!startup::is_enabled()) {
                        log::error!("start with windows: {e:#}");
                    }
                    let _ = ui_tx.send(Ui::StartupChecked(startup::is_enabled()));
                    wake();
                }
                TrayCmd::Quit => {
                    quit(&app, &api);
                    wake_quit(main_tid);
                    return;
                }
            },
        }
    }
}

fn quit(app: &Arc<App>, api: &Arc<Mutex<Option<ApiServer>>>) {
    log::info!("quitting");
    if let Some(mut s) = api.lock().take() {
        s.stop();
    }
    app.stop();
}

fn wake_quit(tid: u32) {
    unsafe {
        let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
    }
}

/// `--enable-startup` / `--disable-startup`: touch the Run key and exit.
fn startup_flag() -> Option<bool> {
    std::env::args().skip(1).find_map(|a| match a.as_str() {
        "--enable-startup" => Some(true),
        "--disable-startup" => Some(false),
        _ => None,
    })
}

fn main() -> anyhow::Result<()> {
    if let Some(on) = startup_flag() {
        init_logging();
        return match startup::set_enabled(on) {
            Ok(()) => {
                log::info!("start with windows: {}", if on { "enabled" } else { "disabled" });
                Ok(())
            }
            Err(e) => {
                log::error!("start with windows failed: {e:#}");
                std::process::exit(1);
            }
        };
    }

    let open_settings = std::env::args().any(|a| a == "--settings");
    // Single instance. A copy with its own data folder runs beside the normal one.
    let suffix = if config::custom_dir().is_some() { "-custom" } else { "" };
    let (_mutex, open_event) = unsafe {
        let event = CreateEventW(None, false, false, &HSTRING::from(format!("Local\\fastrecord-open-settings{suffix}"))).ok();
        let h = CreateMutexW(None, true, &HSTRING::from(format!("Local\\fastrecord-single-instance{suffix}")));
        if h.is_ok() && GetLastError() == ERROR_ALREADY_EXISTS {
            if let Some(e) = event {
                let _ = SetEvent(e);
            }
            return Ok(());
        }
        (h, event)
    };

    init_logging();
    std::panic::set_hook(Box::new(|info| log::error!("panic: {info}")));
    // Keep the COM multithreaded apartment alive for the whole process. Without this, stopping
    // the buffer tears it down (the capture threads were its only members), Windows unloads the
    // capture DLL, and the next start calls through a stale cached factory and crashes.
    let _mta = unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() };
    log::info!("fastrecord {} starting", env!("CARGO_PKG_VERSION"));

    let first_run = !config::config_path().exists();
    let cfg = match Config::load_or_create() {
        Ok(c) => c,
        Err(e) => {
            log::error!("cannot load config: {e:#}");
            return Err(e);
        }
    };

    let app = Arc::new(App::new(cfg.clone()));
    let main_tid = unsafe { GetCurrentThreadId() };
    notify::set_main_thread(main_tid);
    notify::init();
    let (job_tx, job_rx) = unbounded::<Job>();
    let (ui_tx, ui_rx) = unbounded::<Ui>();

    // API server.
    let api: Arc<Mutex<Option<ApiServer>>> = Arc::new(Mutex::new(None));
    ApiServer::restart(&mut api.lock(), app.clone() as Arc<dyn Controller>, &cfg.api);

    let settings = {
        let (tx, tx2) = (ui_tx.clone(), ui_tx.clone());
        let wake = move || unsafe {
            let _ = PostThreadMessageW(main_tid, WM_NULL, WPARAM(0), LPARAM(0));
        };
        settings::Settings::new(
            app.clone(),
            api.clone(),
            move |b| {
                let _ = tx.send(Ui::Rebind(b));
                wake();
            },
            move |on| {
                let _ = tx2.send(Ui::StartupChecked(on));
                wake();
            },
        )
    };
    if first_run || open_settings {
        let _ = job_tx.send(Job::Tray(TrayCmd::Settings));
    }
    if let Some(ev) = open_event {
        // Starting fastrecord again opens the settings of the copy that's already running.
        let (tx, ev) = (job_tx.clone(), ev.0 as isize);
        std::thread::spawn(move || unsafe {
            while WaitForSingleObject(HANDLE(ev as *mut _), INFINITE) == WAIT_OBJECT_0 {
                let _ = tx.send(Job::Tray(TrayCmd::Settings));
            }
        });
    }

    // Worker thread: all potentially slow work happens here, never on the UI thread.
    {
        let (app, api, ui_tx, settings) = (app.clone(), api.clone(), ui_tx.clone(), settings.clone());
        std::thread::Builder::new().name("worker".into()).spawn(move || worker(job_rx, app, api, settings, ui_tx, main_tid))?;
    }
    if cfg.start_enabled {
        let _ = job_tx.send(Job::Action(Action::Start));
    }

    // Hotkeys (must live on this thread).
    let mut hotkeys = match hotkeys::Hotkeys::new() {
        Ok(h) => Some(h),
        Err(e) => {
            log::error!("hotkeys unavailable: {e:#}");
            None
        }
    };
    if let Some(h) = hotkeys.as_mut() {
        {
            let tx = job_tx.clone();
            h.set_mouse_sink(move |a| {
                let _ = tx.send(Job::Action(a));
            });
        }
        h.register(&cfg.hotkeys);
        let map = h.map();
        let tx = job_tx.clone();
        GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
            if e.state == HotKeyState::Pressed {
                if let Some(a) = map.lock().get(&e.id).cloned() {
                    let _ = tx.send(Job::Action(a));
                }
            }
        }));
    }

    // Tray.
    let tray = match tray::Tray::new(false) {
        Ok((t, ids)) => {
            let tx = job_tx.clone();
            let click = job_tx.clone();
            TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
                if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                    let _ = click.send(Job::Tray(TrayCmd::Settings));
                }
            }));
            MenuEvent::set_event_handler(Some(move |e: tray_icon::menu::MenuEvent| {
                if let Some(cmd) = ids.get(&e.id) {
                    let _ = tx.send(Job::Tray(*cmd));
                }
            }));
            Some(t)
        }
        Err(e) => {
            log::error!("tray icon failed: {e:#}");
            None
        }
    };
    let mut tray = tray;

    // Win32 message loop (required by global-hotkey and tray-icon).
    let mut last_tick = std::time::Instant::now() - std::time::Duration::from_secs(10);
    'outer: loop {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'outer;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let wait = if tray.as_ref().map_or(false, |t| t.is_flashing()) { 100 } else { 500 };
            MsgWaitForMultipleObjects(None, false, wait, QS_ALLINPUT);
        }
        if notify::take_flash() {
            if let Some(t) = tray.as_mut() {
                t.flash();
            }
        }
        if let Some(t) = tray.as_mut() {
            t.poll_flash();
        }
        while let Ok(m) = ui_rx.try_recv() {
            match m {
                Ui::Rebind(b) => {
                    if let Some(h) = hotkeys.as_mut() {
                        h.register(&b);
                    }
                }
                Ui::StartupChecked(on) => {
                    if let Some(t) = tray.as_ref() {
                        t.set_startup_checked(on);
                    }
                }
            }
        }
        if last_tick.elapsed() >= std::time::Duration::from_millis(900) {
            last_tick = std::time::Instant::now();
            if let Some(t) = tray.as_mut() {
                t.update(&app.status(), &api::base_url(&app.config().api));
            }
        }
    }
    log::info!("exited");
    Ok(())
}
