//! The settings window: a page served on 127.0.0.1 only, on its own port, behind a key made fresh
//! on every start. Separate from the HTTP API, which can be open to the network.

use crate::api::{self, ApiServer, Controller};
use crate::app::App;
use crate::config::{self, Config, HotkeyBinding};
use crate::{games, hotkeys, startup, video};
use anyhow::{anyhow, bail, Context};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

const PAGE: &str = include_str!("settings.html");
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_BODY: u64 = 256 * 1024;

pub struct Settings {
    app: Arc<App>,
    api: Arc<Mutex<Option<ApiServer>>>,
    /// Hand hotkeys to the UI thread, which owns them.
    rebind: Box<dyn Fn(Vec<HotkeyBinding>) + Send + Sync>,
    startup_changed: Box<dyn Fn(bool) + Send + Sync>,
    key: String,
    port: Mutex<Option<u16>>,
    /// Serialises config changes.
    applying: Mutex<()>,
    pause_gen: AtomicU32,
}

impl Settings {
    pub fn new(
        app: Arc<App>,
        api: Arc<Mutex<Option<ApiServer>>>,
        rebind: impl Fn(Vec<HotkeyBinding>) + Send + Sync + 'static,
        startup_changed: impl Fn(bool) + Send + Sync + 'static,
    ) -> Arc<Settings> {
        Arc::new(Settings {
            app,
            api,
            rebind: Box::new(rebind),
            startup_changed: Box::new(startup_changed),
            key: config::random_token() + &config::random_token(),
            port: Mutex::new(None),
            applying: Mutex::new(()),
            pause_gen: AtomicU32::new(0),
        })
    }

    /// Start the server if needed and return the page's address.
    pub fn url(self: &Arc<Self>) -> anyhow::Result<String> {
        let mut port = self.port.lock();
        if port.is_none() {
            let server = tiny_http::Server::http("127.0.0.1:0").map_err(|e| anyhow!("settings server: {e}"))?;
            let p = server.server_addr().to_ip().context("settings server address")?.port();
            let me = self.clone();
            std::thread::Builder::new().name("settings".into()).spawn(move || {
                for req in server.incoming_requests() {
                    let me = me.clone();
                    std::thread::spawn(move || me.serve(p, req));
                }
            })?;
            *port = Some(p);
        }
        Ok(format!("http://127.0.0.1:{}/?key={}", port.unwrap(), self.key))
    }

    pub fn open(self: &Arc<Self>) {
        match self.url() {
            // Debug builds with their own data folder only say where the page is.
            Ok(u) if cfg!(debug_assertions) && config::custom_dir().is_some() => println!("settings: {u}"),
            Ok(u) => open_window(&u),
            Err(e) => log::error!("{e:#}"),
        }
    }

    /// Re-read config.toml after it was edited by hand.
    pub fn reload(&self) -> anyhow::Result<()> {
        self.apply(Config::load_or_create()?)
    }

    fn apply(&self, new: Config) -> anyhow::Result<()> {
        let old = self.app.config();
        let r = self.app.apply_config(new.clone());
        if old.api != new.api || api::last_error().is_some() {
            ApiServer::restart(&mut self.api.lock(), self.app.clone() as Arc<dyn Controller>, &new.api);
        }
        (self.rebind)(new.hotkeys);
        r
    }

    /// Merge `patch` into the config, check it, save it and use it.
    fn change(&self, patch: &Value) -> anyhow::Result<()> {
        let _g = self.applying.lock();
        let new = patched(&self.app.config(), patch)?;
        new.save().context("saving settings")?;
        self.apply(new)
    }

    fn state(&self) -> Value {
        let cfg = self.app.config();
        let phone = cfg.api.enabled && cfg.api.bind != "127.0.0.1";
        let url = api::url_with_token(&cfg.api);
        json!({
            "ok": true,
            "config": cfg,
            "status": self.app.status(),
            "startup": startup::is_enabled(),
            "monitors": video::monitors(),
            "bad_hotkeys": hotkeys::failed(),
            "api_error": api::last_error(),
            "phone": phone,
            "phone_url": url,
            "phone_qr": if phone { qr_svg(&url) } else { None },
            "save_url": format!("http://127.0.0.1:{}/api/save?token={}", cfg.api.port, cfg.api.token),
            "clips": self.app.recent_clips(30),
            "config_path": config::config_path(),
        })
    }

    /// Stop hotkeys while the page listens for a new one, or they'd fire and never reach it.
    /// They come back by themselves in case the window is closed halfway.
    fn pause_hotkeys(self: &Arc<Self>, on: bool) {
        let gen = self.pause_gen.fetch_add(1, Ordering::SeqCst) + 1;
        if !on {
            (self.rebind)(self.app.config().hotkeys);
            return;
        }
        (self.rebind)(Vec::new());
        let me = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(20));
            if me.pause_gen.load(Ordering::SeqCst) == gen {
                (me.rebind)(me.app.config().hotkeys);
            }
        });
    }

    fn call(self: &Arc<Self>, path: &str, body: &Value) -> anyhow::Result<Value> {
        let clip = || clip_path(&self.app.config().save_dir, body["name"].as_str().unwrap_or(""));
        match path {
            "/state" => return Ok(self.state()),
            "/config" => self.change(body)?,
            "/save" => {
                let secs = body["seconds"].as_u64().map(|s| s as u32);
                let p = self.app.save(secs)?;
                return Ok(json!({"ok": true, "name": p.file_name().map(|n| n.to_string_lossy().into_owned())}));
            }
            "/toggle" => {
                self.app.toggle()?;
            }
            "/startup" => {
                startup::set_enabled(body["on"].as_bool().unwrap_or(false))?;
                (self.startup_changed)(startup::is_enabled());
            }
            "/new-link" => self.change(&json!({"api": {"token": config::random_token()}}))?,
            "/hotkeys" => {
                self.pause_hotkeys(body["pause"].as_bool().unwrap_or(false));
                return Ok(json!({"ok": true}));
            }
            "/programs" => return Ok(json!({"ok": true, "programs": games::open_programs()})),
            "/pick-folder" => {
                if let Some(p) = pick_folder(&self.app.config().save_dir)? {
                    self.change(&json!({"save_dir": p}))?;
                }
            }
            "/open-folder" => {
                let dir = self.app.config().save_dir;
                std::fs::create_dir_all(&dir)?;
                explorer(&format!("\"{}\"", dir.display()));
            }
            "/open-clip" => explorer(&format!("\"{}\"", clip()?.display())),
            "/show-clip" => explorer(&format!("/select,\"{}\"", clip()?.display())),
            "/open-config" => {
                std::process::Command::new("notepad.exe").arg(config::config_path()).spawn()?;
                return Ok(json!({"ok": true}));
            }
            "/reload" => self.reload()?,
            _ => bail!("not found"),
        }
        Ok(self.state())
    }

    fn serve(self: Arc<Self>, port: u16, mut req: tiny_http::Request) {
        let head = |n: &str| {
            req.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(n)).map(|h| h.value.as_str().to_string())
        };
        let (host, key) = (head("host"), head("x-key"));
        let url = req.url().to_string();
        let (path, query) = url.split_once('?').unwrap_or((&url, ""));
        let get = req.method().as_str() == "GET";
        let (code, kind, body) = if host.as_deref() != Some(&format!("127.0.0.1:{port}")) {
            (403, "text/plain", "wrong host".to_string())
        } else if get && path == "/" {
            match api::query_param(query, "key") {
                Some(k) if api::ct_eq(&k, &self.key) => (200, "text/html; charset=utf-8", PAGE.to_string()),
                _ => (403, "text/plain; charset=utf-8", "Open this from the fastrecord tray icon.".to_string()),
            }
        } else if get || !key.map_or(false, |k| api::ct_eq(&k, &self.key)) {
            (403, "application/json", json!({"ok": false, "error": "not allowed"}).to_string())
        } else {
            let mut text = String::new();
            let read = std::io::Read::read_to_string(&mut std::io::Read::take(req.as_reader(), MAX_BODY), &mut text);
            let body: Value = if read.is_ok() { serde_json::from_str(&text).unwrap_or(Value::Null) } else { Value::Null };
            let v = self.call(path, &body).unwrap_or_else(|e| json!({"ok": false, "error": format!("{e:#}")}));
            (200, "application/json", v.to_string())
        };
        let h = |k: &str, v: &str| tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap();
        let _ = req.respond(
            tiny_http::Response::from_string(body)
                .with_status_code(code)
                .with_header(h("Content-Type", kind))
                .with_header(h("Cache-Control", "no-store"))
                .with_header(h("X-Frame-Options", "DENY"))
                .with_header(h("Referrer-Policy", "no-referrer")),
        );
    }
}

fn merge(into: &mut Value, patch: &Value) {
    match (into, patch) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                merge(a.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
        (a, b) => *a = b.clone(),
    }
}

/// `cfg` with `patch` merged in, or why it can't be used.
fn patched(cfg: &Config, patch: &Value) -> anyhow::Result<Config> {
    if !patch.is_object() {
        bail!("nothing to change");
    }
    let mut v = serde_json::to_value(cfg)?;
    merge(&mut v, patch);
    let mut c: Config = serde_json::from_value(v).context("that value doesn't fit")?;
    let range = |name: &str, v: u32, lo: u32, hi: u32| if (lo..=hi).contains(&v) { Ok(()) } else { Err(anyhow!("{name} has to be between {lo} and {hi}")) };
    range("Clip length", c.buffer_seconds, 5, 3600)?;
    range("Frame rate", c.video.fps, 10, 240)?;
    range("Video quality", c.video.bitrate_kbps, 1000, 300_000)?;
    range("Audio quality", c.audio.bitrate_kbps, 64, 320)?;
    range("Keyframe interval", c.video.keyframe_interval_s, 1, 10)?;
    range("Port", c.api.port as u32, 1, 65535)?;
    if !c.save_dir.is_absolute() {
        bail!("pick a full folder path");
    }
    c.file_prefix = c.file_prefix.trim().to_string();
    if c.file_prefix.is_empty() || c.file_prefix.contains(|ch: char| "\\/:*?\"<>|".contains(ch) || ch.is_control()) {
        bail!("file names can't be empty or use \\ / : * ? \" < > |");
    }
    for h in &c.hotkeys {
        match hotkeys::parse_mouse_hotkey(&h.keys) {
            Some(r) => r.map(|_| ()),
            None => hotkeys::parse_hotkey(&h.keys).map(|_| ()),
        }
        .map_err(|e| anyhow!(e))?;
    }
    if c.api.enabled && c.api.token.is_empty() && c.api.bind != "127.0.0.1" {
        c.api.token = config::random_token();
    }
    Ok(c)
}

/// A clip by file name, only if it's really in the clips folder.
fn clip_path(dir: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let p = dir.join(name);
    let plain = Path::new(name).file_name().map_or(false, |n| n == name) && !name.contains(['/', '\\', ':', '"']);
    if !plain || !name.to_ascii_lowercase().ends_with(".mp4") || !p.is_file() {
        bail!("that clip isn't there any more");
    }
    Ok(p)
}

fn qr_svg(text: &str) -> Option<String> {
    let qr = qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium).ok()?;
    let n = qr.size();
    let mut d = String::new();
    for y in 0..n {
        for x in 0..n {
            if qr.get_module(x, y) {
                d += &format!("M{} {}h1v1h-1z", x + 2, y + 2);
            }
        }
    }
    let s = n + 4;
    Some(format!("<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {s} {s}\" shape-rendering=\"crispEdges\"><path fill=\"#fff\" d=\"M0 0h{s}v{s}H0z\"/><path d=\"{d}\"/></svg>"))
}

fn explorer(args: &str) {
    let _ = std::process::Command::new("explorer.exe").raw_arg(args).creation_flags(CREATE_NO_WINDOW).spawn();
}

/// Its own window in Edge or Chrome, or a tab in the default browser.
fn open_window(url: &str) {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    for exe in ["msedge.exe", "chrome.exe"] {
        for root in [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER] {
            let sub = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{exe}");
            if let Some(p) = games::reg_get_string(root, &sub, "") {
                let ok = std::process::Command::new(p.trim_matches('"')).arg(format!("--app={url}")).arg("--window-size=980,800").spawn();
                if ok.is_ok() {
                    return;
                }
            }
        }
    }
    explorer(&format!("\"{url}\""));
}

fn pick_folder(start: &Path) -> anyhow::Result<Option<PathBuf>> {
    // Windows only opens the current folder if the path uses backslashes.
    let start = PathBuf::from(start.to_string_lossy().replace('/', "\\"));
    // The dialog needs a thread of its own in a single-threaded apartment.
    std::thread::spawn(move || unsafe {
        use windows::core::HSTRING;
        use windows::Win32::System::Com::*;
        use windows::Win32::UI::Shell::*;
        use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let r = (|| -> windows::core::Result<Option<PathBuf>> {
            let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            d.SetOptions(d.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
            d.SetTitle(&HSTRING::from("Where should clips go?"))?;
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(start.as_os_str()), None) {
                let _ = d.SetFolder(&item);
            }
            if d.Show(GetForegroundWindow()).is_err() {
                return Ok(None); // cancelled
            }
            let name = d.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let s = name.to_string().unwrap_or_default();
            CoTaskMemFree(Some(name.0 as *const _));
            Ok(Some(PathBuf::from(s)))
        })();
        CoUninitialize();
        Ok(r?)
    })
    .join()
    .map_err(|_| anyhow!("folder window failed"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_keeps_the_rest() {
        let c = Config::default();
        let n = patched(&c, &json!({"buffer_seconds": 30, "video": {"fps": 120}, "hotkeys": [{"keys": "Mouse4", "action": {"type": "save", "seconds": 15}}]})).unwrap();
        assert_eq!((n.buffer_seconds, n.video.fps, n.video.bitrate_kbps), (30, 120, c.video.bitrate_kbps));
        assert_eq!(n.hotkeys.len(), 1);
        let text = toml::to_string_pretty(&n).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.hotkeys[0].action, crate::config::Action::Save { seconds: Some(15) });
    }

    #[test]
    fn bad_values_are_refused() {
        let c = Config::default();
        for p in [
            json!({"buffer_seconds": 0}),
            json!({"buffer_seconds": "x"}),
            json!({"video": {"fps": 1000}}),
            json!({"save_dir": "clips"}),
            json!({"file_prefix": "a/b"}),
            json!({"hotkeys": [{"keys": "Ctrl+", "action": {"type": "toggle"}}]}),
            json!({"api": {"port": 0}}),
            json!([]),
        ] {
            assert!(patched(&c, &p).is_err(), "{p}");
        }
    }

    #[test]
    fn opening_to_the_network_always_has_a_token() {
        let n = patched(&Config::default(), &json!({"api": {"bind": "0.0.0.0", "token": ""}})).unwrap();
        assert!(!n.api.token.is_empty());
    }

    #[test]
    fn clips_stay_in_the_folder() {
        let d = std::env::temp_dir().join(format!("fr-clips-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.mp4"), b"x").unwrap();
        std::fs::write(d.join("a.txt"), b"x").unwrap();
        assert!(clip_path(&d, "a.mp4").is_ok());
        for bad in ["", "a.txt", "b.mp4", "../a.mp4", r"..\a.mp4", "C:a.mp4", r"C:\a.mp4"] {
            assert!(clip_path(&d, bad).is_err(), "{bad}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn qr() {
        assert!(qr_svg("http://192.168.1.20:7878/?token=abc").unwrap().starts_with("<svg"));
    }
}
