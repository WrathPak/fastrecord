//! HTTP control API (tiny_http). Routing lives in the pure function [`handle`].

use crate::app::Status;
use crate::config::ApiSettings;
use serde::Serialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
pub struct ClipInfo {
    pub name: String,
    pub size: u64,
    pub modified: String,
}

/// What the HTTP layer needs from the application.
pub trait Controller: Send + Sync {
    fn status(&self) -> Status;
    fn save(&self, seconds: Option<u32>) -> anyhow::Result<PathBuf>;
    fn start(&self) -> anyhow::Result<()>;
    fn stop(&self) -> anyhow::Result<()>;
    /// Returns running state after the toggle.
    fn toggle(&self) -> anyhow::Result<bool>;
    fn clips(&self) -> Vec<ClipInfo>;
    /// Current API token (empty = no auth).
    fn api_token(&self) -> String;
}

pub type Reply = (u16, &'static str, String);

const JSON: &str = "application/json";

fn jreply(code: u16, v: Value) -> Reply {
    (code, JSON, v.to_string())
}

fn err(code: u16, msg: &str) -> Reply {
    jreply(code, json!({"ok": false, "error": msg}))
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u32;
    for i in 0..a.len().max(b.len()) {
        diff |= (*a.get(i).unwrap_or(&0) ^ *b.get(i).unwrap_or(&0)) as u32;
    }
    diff == 0
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                let h = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok());
                if let Some(v) = h {
                    out.push(v);
                    i += 2;
                } else {
                    out.push(b'%');
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(q: &str, key: &str) -> Option<String> {
    q.split('&').filter_map(|kv| kv.split_once('=').or(Some((kv, "")))).find(|(k, _)| *k == key).map(|(_, v)| pct_decode(v))
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

/// Pure request router. `headers` are (name, value) pairs.
pub fn handle(app: &dyn Controller, method: &str, url: &str, headers: &[(String, String)]) -> Reply {
    let method = method.to_ascii_uppercase();
    if method == "OPTIONS" {
        return (204, "text/plain", String::new());
    }
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let path = if path.len() > 1 { path.trim_end_matches('/') } else { path };

    let token = app.api_token();
    if !token.is_empty() {
        let mut supplied: Vec<String> = Vec::new();
        if let Some(a) = header(headers, "authorization") {
            let a = a.trim();
            if a.len() > 7 && a[..7].eq_ignore_ascii_case("bearer ") {
                supplied.push(a[7..].trim().to_string());
            }
        }
        if let Some(t) = header(headers, "x-token") {
            supplied.push(t.trim().to_string());
        }
        if let Some(t) = query_param(query, "token") {
            supplied.push(t);
        }
        // Check every candidate without early exit.
        let ok = supplied.iter().fold(false, |acc, s| ct_eq(s, &token) | acc);
        if !ok {
            return err(401, "unauthorized: missing or invalid token");
        }
    }

    if method != "GET" && method != "POST" && method != "HEAD" {
        return err(405, "method not allowed");
    }

    match path {
        "/" | "/index.html" => (200, "text/html; charset=utf-8", PAGE.to_string()),
        "/api/status" => {
            let mut v = serde_json::to_value(app.status()).unwrap_or(json!({}));
            v["ok"] = json!(true);
            jreply(200, v)
        }
        "/api/save" => {
            let seconds = match query_param(query, "seconds") {
                None => None,
                Some(s) if s.is_empty() => None,
                Some(s) => match s.trim().parse::<u32>() {
                    Ok(n) if n > 0 => Some(n),
                    _ => return err(400, "seconds must be a positive integer"),
                },
            };
            match app.save(seconds) {
                Ok(p) => {
                    let secs = seconds.map(|s| s as f64).unwrap_or_else(|| app.status().buffered_seconds).round() as u32;
                    jreply(200, json!({"ok": true, "path": p.display().to_string(), "seconds": secs}))
                }
                Err(e) => {
                    let code = if app.status().running { 500 } else { 409 };
                    err(code, &format!("{e:#}"))
                }
            }
        }
        "/api/start" => match app.start() {
            Ok(()) => jreply(200, json!({"ok": true, "running": true})),
            Err(e) => err(500, &format!("{e:#}")),
        },
        "/api/stop" => match app.stop() {
            Ok(()) => jreply(200, json!({"ok": true, "running": false})),
            Err(e) => err(500, &format!("{e:#}")),
        },
        "/api/toggle" => match app.toggle() {
            Ok(r) => jreply(200, json!({"ok": true, "running": r})),
            Err(e) => err(500, &format!("{e:#}")),
        },
        "/api/clips" => jreply(200, json!({"ok": true, "clips": app.clips()})),
        _ => err(404, "not found"),
    }
}

/// Primary LAN IPv4 of this PC (UDP "connect" trick; sends no packets).
pub fn lan_ip() -> Option<std::net::Ipv4Addr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    match s.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() => Some(v4),
        _ => None,
    }
}

/// Human-usable base URL, e.g. "http://192.168.1.20:7878".
pub fn base_url(s: &ApiSettings) -> String {
    let host = if s.bind == "0.0.0.0" || s.bind.is_empty() {
        lan_ip().map(|i| i.to_string()).unwrap_or_else(|| "127.0.0.1".into())
    } else {
        s.bind.clone()
    };
    format!("http://{}:{}", host, s.port)
}

/// Base URL plus `/?token=...` when a token is configured.
pub fn url_with_token(s: &ApiSettings) -> String {
    if s.token.is_empty() {
        base_url(s)
    } else {
        format!("{}/?token={}", base_url(s), s.token)
    }
}

pub struct ApiServer {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ApiServer {
    pub fn start(app: Arc<dyn Controller>, s: &ApiSettings) -> anyhow::Result<ApiServer> {
        let addr = format!("{}:{}", s.bind, s.port);
        let server = tiny_http::Server::http(&addr).map_err(|e| anyhow::anyhow!("binding {addr}: {e}"))?;
        log::info!("API listening on {addr}");
        log::info!("  local:   http://127.0.0.1:{}/", s.port);
        if s.bind == "0.0.0.0" {
            if let Some(ip) = lan_ip() {
                log::info!("  LAN:     http://{}:{}/", ip, s.port);
            }
        }
        if s.token.is_empty() {
            log::warn!("API token is empty: no authentication!");
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle = std::thread::Builder::new().name("api".into()).spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                match server.recv_timeout(Duration::from_millis(200)) {
                    Ok(Some(req)) => {
                        let app = app.clone();
                        std::thread::spawn(move || serve(app.as_ref(), req));
                    }
                    Ok(None) => {}
                    Err(e) => {
                        log::error!("API server error: {e}");
                        break;
                    }
                }
            }
        })?;
        Ok(ApiServer { stop, handle: Some(handle) })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    /// Stop any running server in `slot` and start a new one if `s.enabled`.
    pub fn restart(slot: &mut Option<ApiServer>, app: Arc<dyn Controller>, s: &ApiSettings) {
        if let Some(mut old) = slot.take() {
            old.stop();
        }
        if s.enabled {
            match ApiServer::start(app, s) {
                Ok(srv) => *slot = Some(srv),
                Err(e) => log::error!("API failed to start: {e:#}"),
            }
        }
    }
}

fn serve(app: &dyn Controller, req: tiny_http::Request) {
    let method = req.method().as_str().to_string();
    let url = req.url().to_string();
    let headers: Vec<(String, String)> =
        req.headers().iter().map(|h| (h.field.as_str().as_str().to_string(), h.value.as_str().to_string())).collect();
    let (code, ct, body) = handle(app, &method, &url, &headers);
    log::debug!("{method} {} -> {code}", url.split('?').next().unwrap_or(""));
    let hdr = |k: &str, v: &str| tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap();
    let mut resp = tiny_http::Response::from_string(body)
        .with_status_code(code)
        .with_header(hdr("Content-Type", ct))
        .with_header(hdr("Access-Control-Allow-Origin", "*"))
        .with_header(hdr("Access-Control-Allow-Methods", "GET, POST, OPTIONS"))
        .with_header(hdr("Access-Control-Allow-Headers", "Authorization, X-Token, Content-Type"))
        .with_header(hdr("Cache-Control", "no-store"));
    if method.eq_ignore_ascii_case("OPTIONS") {
        resp = resp.with_header(hdr("Access-Control-Max-Age", "600"));
    }
    let _ = req.respond(resp);
}

const PAGE: &str = r#"<!doctype html><html><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>fastrecord</title>
<style>
body{font-family:system-ui,sans-serif;background:#111;color:#eee;margin:0;padding:16px;text-align:center}
button{display:block;width:100%;max-width:420px;margin:12px auto;border:0;border-radius:16px;font-size:1.4rem;padding:22px;color:#fff;background:#444}
#save{background:#c62828;font-size:2.2rem;padding:48px 0}
#msg{min-height:1.5em;color:#8f8}
#st{color:#aaa;line-height:1.6}
</style></head><body>
<h2>fastrecord</h2>
<button id="save">SAVE CLIP</button>
<button id="toggle">Buffer on/off</button>
<div id="msg"></div><div id="st">...</div>
<script>
const t=new URLSearchParams(location.search).get('token')||'';
const q=t?('token='+encodeURIComponent(t)):'';
const u=(p,x)=>p+'?'+[q,x].filter(Boolean).join('&');
const msg=s=>document.getElementById('msg').textContent=s;
async function call(p,x){try{const r=await fetch(u(p,x),{method:'POST'});return await r.json()}catch(e){return{ok:false,error:String(e)}}}
async function refresh(){const j=await call('/api/status');
 document.getElementById('st').innerHTML=j.ok?(j.running?'Buffering ':'Stopped ')+(j.running?j.buffered_seconds+' / '+j.max_seconds+' s<br>'+(j.resolution||'')+' '+(j.fps?j.fps+' fps':'')+(j.audio?' + audio':'')+(j.target?'<br>Recording: '+j.target:''):'')+'<br>Clips saved: '+j.clips_saved:(j.error||'error');}
document.getElementById('save').onclick=async()=>{msg('Saving...');const j=await call('/api/save');msg(j.ok?'Saved '+j.path:'Error: '+j.error);refresh()};
document.getElementById('toggle').onclick=async()=>{const j=await call('/api/toggle');msg(j.ok?(j.running?'Started':'Stopped'):'Error: '+j.error);refresh()};
refresh();setInterval(refresh,2000);
</script></body></html>"#;

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    struct Fake {
        token: String,
        saves: Mutex<Vec<Option<u32>>>,
        running: Mutex<bool>,
    }
    impl Fake {
        fn new(token: &str) -> Self {
            Fake { token: token.into(), saves: Mutex::new(vec![]), running: Mutex::new(true) }
        }
    }
    impl Controller for Fake {
        fn status(&self) -> Status {
            Status { running: *self.running.lock(), buffered_seconds: 42.0, max_seconds: 120, version: "t".into(), ..Default::default() }
        }
        fn save(&self, s: Option<u32>) -> anyhow::Result<PathBuf> {
            self.saves.lock().push(s);
            Ok(PathBuf::from("C:/clips/a.mp4"))
        }
        fn start(&self) -> anyhow::Result<()> {
            *self.running.lock() = true;
            Ok(())
        }
        fn stop(&self) -> anyhow::Result<()> {
            *self.running.lock() = false;
            Ok(())
        }
        fn toggle(&self) -> anyhow::Result<bool> {
            let mut r = self.running.lock();
            *r = !*r;
            Ok(*r)
        }
        fn clips(&self) -> Vec<ClipInfo> {
            vec![ClipInfo { name: "a.mp4".into(), size: 1, modified: "x".into() }]
        }
        fn api_token(&self) -> String {
            self.token.clone()
        }
    }

    fn h(k: &str, v: &str) -> Vec<(String, String)> {
        vec![(k.to_string(), v.to_string())]
    }

    #[test]
    fn auth() {
        let f = Fake::new("sekret");
        assert_eq!(handle(&f, "GET", "/api/status", &[]).0, 401);
        assert_eq!(handle(&f, "GET", "/api/status?token=nope", &[]).0, 401);
        assert_eq!(handle(&f, "GET", "/api/status?token=sekret", &[]).0, 200);
        assert_eq!(handle(&f, "GET", "/api/status", &h("Authorization", "Bearer sekret")).0, 200);
        assert_eq!(handle(&f, "GET", "/api/status", &h("authorization", "bearer sekret")).0, 200);
        assert_eq!(handle(&f, "GET", "/api/status", &h("X-Token", "sekret")).0, 200);
        assert_eq!(handle(&f, "GET", "/api/status", &h("X-Token", "sekre")).0, 401);
        let (c, ct, body) = handle(&f, "GET", "/api/status", &[]);
        assert_eq!((c, ct), (401, "application/json"));
        assert!(body.contains("\"ok\":false"));
    }

    #[test]
    fn no_token_means_open() {
        let f = Fake::new("");
        assert_eq!(handle(&f, "GET", "/api/status", &[]).0, 200);
    }

    #[test]
    fn save_with_seconds() {
        let f = Fake::new("");
        let (c, _, body) = handle(&f, "GET", "/api/save?seconds=30", &[]);
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["seconds"], 30);
        assert_eq!(v["path"], "C:/clips/a.mp4");
        let (c, _, body) = handle(&f, "POST", "/api/save", &[]);
        assert_eq!(c, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["seconds"], 42);
        assert_eq!(*f.saves.lock(), vec![Some(30), None]);
        assert_eq!(handle(&f, "GET", "/api/save?seconds=abc", &[]).0, 400);
        assert_eq!(handle(&f, "GET", "/api/save?token=x&seconds=5", &[]).0, 200);
    }

    #[test]
    fn toggle_and_unknown() {
        let f = Fake::new("");
        let (_, _, b) = handle(&f, "GET", "/api/toggle", &[]);
        assert!(b.contains("\"running\":false"));
        assert_eq!(handle(&f, "GET", "/api/nope", &[]).0, 404);
        assert_eq!(handle(&f, "GET", "/api/clips", &[]).0, 200);
        assert_eq!(handle(&f, "GET", "/", &[]).1, "text/html; charset=utf-8");
        assert_eq!(handle(&f, "DELETE", "/api/save", &[]).0, 405);
    }

    #[test]
    fn cors_preflight_needs_no_auth() {
        let f = Fake::new("sekret");
        let (c, _, b) = handle(&f, "OPTIONS", "/api/save", &[]);
        assert_eq!(c, 204);
        assert!(b.is_empty());
    }

    #[test]
    fn decode() {
        assert_eq!(pct_decode("a%20b+c%2"), "a b c%2");
        assert_eq!(query_param("token=a%21&x=1", "token").unwrap(), "a!");
    }
}
