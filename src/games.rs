//! Figuring out which window is a game.
#![allow(dead_code)]

use crate::config::VideoSettings;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::time::{Duration, Instant};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, MODULEENTRY32W, TH32CS_SNAPMODULE,
    TH32CS_SNAPMODULE32,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetClassNameW, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, IsWindow, IsWindowVisible, GA_ROOTOWNER, GWL_EXSTYLE,
    GWL_STYLE, WS_CAPTION, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameWindow {
    pub hwnd: isize,
    pub pid: u32,
    /// Lowercase exe file name, e.g. "cs2.exe".
    pub exe: String,
    pub title: String,
}

impl GameWindow {
    pub fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut core::ffi::c_void)
    }
}

/// Exe names that are never treated as games (shell, launchers, browsers, common apps).
const NEVER_GAMES: &[&str] = &[
    "explorer.exe",
    "searchhost.exe",
    "searchapp.exe",
    "searchui.exe",
    "startmenuexperiencehost.exe",
    "shellexperiencehost.exe",
    "shellhost.exe",
    "lockapp.exe",
    "applicationframehost.exe",
    "textinputhost.exe",
    "systemsettings.exe",
    "taskmgr.exe",
    "dwm.exe",
    "widgets.exe",
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "opera_gx.exe",
    "vivaldi.exe",
    "iexplore.exe",
    "discord.exe",
    "steam.exe",
    "steamwebhelper.exe",
    "epicgameslauncher.exe",
    "battle.net.exe",
    "galaxyclient.exe",
    "origin.exe",
    "eadesktop.exe",
    "ubisoftconnect.exe",
    "upc.exe",
    "riotclientservices.exe",
    "riotclientux.exe",
    "obs64.exe",
    "obs32.exe",
    "code.exe",
    "devenv.exe",
    "slack.exe",
    "spotify.exe",
    "teams.exe",
    "ms-teams.exe",
    "zoom.exe",
    "windowsterminal.exe",
    "wt.exe",
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "conhost.exe",
    "notepad.exe",
    "winword.exe",
    "excel.exe",
    "powerpnt.exe",
    "outlook.exe",
    "mspaint.exe",
    "vlc.exe",
];

/// Window classes of the desktop shell and system surfaces.
const SHELL_CLASSES: &[&str] = &[
    "progman",
    "workerw",
    "shell_traywnd",
    "shell_secondarytraywnd",
    "xamlexplorerhostislandwindow",
    "windows.ui.core.corewindow",
    "foregroundstaging",
    "multitaskingviewframe",
    "taskswitcherwnd",
];

/// Path fragments of known game library folders (lowercase, backslashes).
const LIBRARY_MARKERS: &[(&str, &str)] = &[
    ("\\steamapps\\common\\", "steam library"),
    ("\\epic games\\", "epic library"),
    ("\\xboxgames\\", "xbox library"),
    ("\\gog galaxy\\games\\", "gog library"),
    ("\\riot games\\", "riot library"),
    ("\\ea games\\", "ea library"),
    ("\\ubisoft game launcher\\games\\", "ubisoft library"),
];

/// Well-known Blizzard install folders, only matched under Program Files.
const BLIZZARD_DIRS: &[&str] = &[
    "\\world of warcraft\\",
    "\\overwatch\\",
    "\\diablo iv\\",
    "\\diablo iii\\",
    "\\hearthstone\\",
    "\\starcraft ii\\",
    "\\call of duty",
    "\\heroes of the storm\\",
];

const STORE_REFRESH: Duration = Duration::from_secs(60);
const ENTRY_TTL: Duration = Duration::from_secs(60);
const GFX_RETRY: Duration = Duration::from_secs(30);

const GFX_MODULES: &[&str] = &[
    "d3d11.dll",
    "d3d12.dll",
    "dxgi.dll",
    "vulkan-1.dll",
    "opengl32.dll",
];

// ---------------------------------------------------------------------------
// Pure helpers

fn norm_name(s: &str) -> String {
    s.trim().to_lowercase()
}

fn norm_path(s: &str) -> String {
    s.trim().replace('/', "\\").to_lowercase()
}

/// True if the list contains this exe (entries may omit ".exe").
fn list_has(list: &[String], exe: &str) -> bool {
    let exe = norm_name(exe);
    let bare = exe.strip_suffix(".exe").unwrap_or(&exe);
    list.iter().any(|e| {
        let e = norm_name(e);
        let eb = e.strip_suffix(".exe").unwrap_or(&e);
        !eb.is_empty() && eb == bare
    })
}

/// Rules 1 and 2. Some((is_game, reason)) when the lists decide it.
fn list_rules(exe: &str, settings: &VideoSettings) -> Option<(bool, &'static str)> {
    if list_has(&settings.ignore, exe) {
        return Some((false, "ignore list"));
    }
    let exe_l = norm_name(exe);
    if NEVER_GAMES.contains(&exe_l.as_str()) {
        return Some((false, "never list"));
    }
    if list_has(&settings.games, exe) {
        return Some((true, "games list"));
    }
    None
}

fn is_shell_class(class: &str) -> bool {
    let c = class.to_lowercase();
    SHELL_CLASSES.contains(&c.as_str())
}

/// Rule 4: does the exe path sit in a known game library?
fn path_in_library(path: &str, steam_libs: &[String]) -> Option<&'static str> {
    let p = norm_path(path);
    for (marker, reason) in LIBRARY_MARKERS {
        if p.contains(marker) {
            return Some(reason);
        }
    }
    if p.contains("\\program files") {
        for d in BLIZZARD_DIRS {
            if p.contains(d) {
                return Some("blizzard install");
            }
        }
    }
    for lib in steam_libs {
        let mut l = norm_path(lib);
        if l.is_empty() {
            continue;
        }
        if !l.ends_with('\\') {
            l.push('\\');
        }
        if p.starts_with(&l) && p[l.len()..].starts_with("steamapps\\common\\") {
            return Some("steam library");
        }
    }
    None
}

/// Pull library paths out of Steam's libraryfolders.vdf.
fn parse_library_vdf(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let toks: Vec<&str> = line.split('"').collect();
        // `"key"  "value"` splits into ["", key, ws, value, ""]
        if toks.len() < 5 {
            continue;
        }
        let key = toks[1];
        let val = toks[3];
        let is_path_key = key.eq_ignore_ascii_case("path");
        let is_old_entry =
            !key.is_empty() && key.chars().all(|c| c.is_ascii_digit()) && looks_like_path(val);
        if is_path_key || is_old_entry {
            let v = val.replace("\\\\", "\\");
            if !v.is_empty() && !out.contains(&v) {
                out.push(v);
            }
        }
    }
    out
}

/// True for anything under the Windows folder (system32, SystemApps, etc).
fn in_windows_dir(norm: &str) -> bool {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    let mut root = norm_path(&root);
    if !root.ends_with('\\') {
        root.push('\\');
    }
    norm.starts_with(&root)
}

fn looks_like_path(s: &str) -> bool {
    s.contains(":\\") || s.contains(":/") || s.starts_with("\\\\")
}

fn exe_name_of(path: &str) -> String {
    let p = path.replace('/', "\\");
    p.rsplit('\\').next().unwrap_or("").to_lowercase()
}

// ---------------------------------------------------------------------------
// Win32 helpers

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

pub fn reg_get_string(root: HKEY, sub: &str, name: &str) -> Option<String> {
    let sub_w = wide(sub);
    let name_w = wide(name);
    let sub_p = if sub.is_empty() {
        PCWSTR::null()
    } else {
        PCWSTR(sub_w.as_ptr())
    };
    let mut size: u32 = 0;
    unsafe {
        let r = RegGetValueW(
            root,
            sub_p,
            PCWSTR(name_w.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        );
        if r != ERROR_SUCCESS || size == 0 {
            return None;
        }
        let mut buf = vec![0u16; size as usize / 2 + 2];
        let mut size2 = (buf.len() * 2) as u32;
        let r = RegGetValueW(
            root,
            sub_p,
            PCWSTR(name_w.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut size2),
        );
        if r != ERROR_SUCCESS {
            return None;
        }
        Some(from_wide(&buf))
    }
}

/// Full exe paths Windows recognized as games (lowercase, backslashes).
fn read_game_config_store() -> HashSet<String> {
    let mut out = HashSet::new();
    let key_path = wide("System\\GameConfigStore\\Children");
    unsafe {
        let mut key = HKEY::default();
        let r = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key_path.as_ptr()),
            0,
            KEY_READ,
            &mut key,
        );
        if r != ERROR_SUCCESS {
            return out;
        }
        let mut idx = 0u32;
        loop {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            let r = RegEnumKeyExW(
                key,
                idx,
                PWSTR(name.as_mut_ptr()),
                &mut len,
                None,
                PWSTR::null(),
                None,
                None,
            );
            if r != ERROR_SUCCESS {
                break;
            }
            idx += 1;
            let sub = from_wide(&name);
            if let Some(p) = reg_get_string(key, &sub, "MatchedExeFullPath") {
                let p = norm_path(&p);
                if !p.is_empty() {
                    out.insert(p);
                }
            }
        }
        let _ = RegCloseKey(key);
    }
    out
}

/// Steam library folders (from the registry path plus libraryfolders.vdf).
fn read_steam_libraries() -> Vec<String> {
    let mut libs = Vec::new();
    let Some(steam) = reg_get_string(HKEY_CURRENT_USER, "Software\\Valve\\Steam", "SteamPath")
    else {
        return libs;
    };
    let steam = steam.replace('/', "\\");
    libs.push(steam.clone());
    let vdf = format!("{}\\steamapps\\libraryfolders.vdf", steam.trim_end_matches('\\'));
    if let Ok(text) = std::fs::read_to_string(&vdf) {
        for p in parse_library_vdf(&text) {
            let p = p.replace('/', "\\");
            if !libs.iter().any(|l| l.eq_ignore_ascii_case(&p)) {
                libs.push(p);
            }
        }
    }
    libs
}

/// Entries Windows' game list currently holds (for diagnostics).
pub fn game_config_store_entries() -> Vec<String> {
    let mut v: Vec<String> = read_game_config_store().into_iter().collect();
    v.sort();
    v
}

/// Steam library folders found on this machine (for diagnostics).
pub fn steam_libraries() -> Vec<String> {
    read_steam_libraries()
}

fn process_path(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

fn window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

fn window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

/// Visible, not cloaked, not a tool window.
fn usable_window(hwnd: HWND) -> bool {
    unsafe {
        if !IsWindow(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        let mut cloaked = 0u32;
        let r = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        );
        if r.is_ok() && cloaked != 0 {
            return false;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW.0 != 0 && ex & WS_EX_APPWINDOW.0 == 0 {
            return false;
        }
    }
    true
}

fn window_rect(hwnd: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut r).ok()? };
    Some(r)
}

/// Window covers its whole monitor and has no title bar (fullscreen or borderless).
fn covers_monitor(hwnd: HWND) -> bool {
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if style & WS_CAPTION.0 == WS_CAPTION.0 {
            return false;
        }
        let Some(r) = window_rect(hwnd) else {
            return false;
        };
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return false;
        }
        let m = mi.rcMonitor;
        r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
    }
}

/// Some(true) if a graphics API dll is loaded, Some(false) if not, None if the
/// process can't be inspected (protected, anti-cheat).
fn has_graphics_modules(pid: u32) -> Option<bool> {
    unsafe {
        let snap =
            CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid).ok()?;
        let mut me = MODULEENTRY32W {
            dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = false;
        if Module32FirstW(snap, &mut me).is_ok() {
            loop {
                let name = from_wide(&me.szModule).to_lowercase();
                if GFX_MODULES.contains(&name.as_str()) {
                    found = true;
                    break;
                }
                if Module32NextW(snap, &mut me).is_err() {
                    break;
                }
            }
        } else {
            let _ = CloseHandle(snap);
            return None;
        }
        let _ = CloseHandle(snap);
        Some(found)
    }
}

// ---------------------------------------------------------------------------
// Cache

struct PidInfo {
    exe: String,
    /// Installed under the Windows folder (system stuff, never a game).
    system: bool,
    /// Rules 3 and 4, decided when the entry was built.
    static_game: Option<&'static str>,
    /// Module check result and when it was taken.
    gfx: Option<(Option<bool>, Instant)>,
    created: Instant,
}

#[derive(Default)]
struct State {
    pids: HashMap<u32, PidInfo>,
    store: Option<(Instant, HashSet<String>)>,
    libs: Option<(Instant, Vec<String>)>,
    last_logged: Option<(u32, bool)>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

impl State {
    fn store(&mut self) -> &HashSet<String> {
        let stale = self
            .store
            .as_ref()
            .map_or(true, |(t, _)| t.elapsed() > STORE_REFRESH);
        if stale {
            self.store = Some((Instant::now(), read_game_config_store()));
        }
        &self.store.as_ref().unwrap().1
    }

    fn libs(&mut self) -> &Vec<String> {
        let stale = self
            .libs
            .as_ref()
            .map_or(true, |(t, _)| t.elapsed() > STORE_REFRESH);
        if stale {
            self.libs = Some((Instant::now(), read_steam_libraries()));
        }
        &self.libs.as_ref().unwrap().1
    }

    fn info(&mut self, pid: u32) -> Option<&mut PidInfo> {
        let fresh = self
            .pids
            .get(&pid)
            .map_or(false, |i| i.created.elapsed() < ENTRY_TTL);
        if !fresh {
            let path = process_path(pid)?;
            let norm = norm_path(&path);
            let exe = exe_name_of(&norm);
            let mut static_game = None;
            if self.store().contains(&norm) {
                static_game = Some("game config store");
            } else {
                let libs = self.libs().clone();
                static_game = path_in_library(&norm, &libs).or(static_game);
            }
            if self.pids.len() > 64 {
                self.pids.retain(|_, i| i.created.elapsed() < ENTRY_TTL);
            }
            self.pids.insert(
                pid,
                PidInfo {
                    exe,
                    system: in_windows_dir(&norm),
                    static_game,
                    gfx: None,
                    created: Instant::now(),
                },
            );
        }
        self.pids.get_mut(&pid)
    }
}

fn game_window_of(hwnd: HWND, pid: u32, exe: &str) -> GameWindow {
    GameWindow {
        hwnd: hwnd.0 as isize,
        pid,
        exe: exe.to_string(),
        title: window_text(hwnd),
    }
}

/// Cheap enough to call every ~500 ms. Returns the foreground window if it looks like a game.
pub fn foreground_game(settings: &VideoSettings) -> Option<GameWindow> {
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() {
        return None;
    }
    let hwnd = unsafe { GetAncestor(fg, GA_ROOTOWNER) };
    let hwnd = if hwnd.0.is_null() { fg } else { hwnd };
    if !usable_window(hwnd) {
        return None;
    }
    let pid = window_pid(hwnd);
    if pid == 0 || pid == unsafe { GetCurrentProcessId() } {
        return None;
    }

    let mut guard = STATE.lock();
    let st = guard.get_or_insert_with(State::default);

    let (exe, static_game, system) = {
        let info = st.info(pid)?;
        (info.exe.clone(), info.static_game, info.system)
    };

    let (is_game, reason): (bool, &'static str) = if is_shell_class(&window_class(hwnd)) {
        (false, "shell window")
    } else if let Some(d) = list_rules(&exe, settings) {
        d
    } else if system {
        (false, "windows component")
    } else if let Some(r) = static_game {
        (true, r)
    } else if covers_monitor(hwnd) {
        let info = st.pids.get_mut(&pid)?;
        let need = match info.gfx {
            None => true,
            Some((Some(true), _)) => false,
            Some((_, t)) => t.elapsed() > GFX_RETRY,
        };
        if need {
            info.gfx = Some((has_graphics_modules(pid), Instant::now()));
        }
        match info.gfx {
            Some((Some(true), _)) => (true, "fullscreen with graphics api"),
            Some((None, _)) => (false, "modules unreadable"),
            _ => (false, "fullscreen without graphics api"),
        }
    } else {
        (false, "no rule matched")
    };

    if st.last_logged != Some((pid, is_game)) {
        st.last_logged = Some((pid, is_game));
        log::debug!(
            "foreground {}: {} ({})",
            exe,
            if is_game { "game" } else { "not a game" },
            reason
        );
    }

    if is_game {
        Some(game_window_of(hwnd, pid, &exe))
    } else {
        None
    }
}

/// True while the window still exists (game hasn't closed).
pub fn is_alive(w: &GameWindow) -> bool {
    let h = w.hwnd();
    unsafe { IsWindow(h).as_bool() && window_pid(h) == w.pid }
}

struct Candidate {
    gw: GameWindow,
    area: i64,
}

unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> windows::Win32::Foundation::BOOL {
    let out = &mut *(lparam.0 as *mut Vec<Candidate>);
    if !usable_window(hwnd) {
        return true.into();
    }
    let title = window_text(hwnd);
    if title.is_empty() {
        return true.into();
    }
    let pid = window_pid(hwnd);
    let Some(path) = process_path(pid) else {
        return true.into();
    };
    let area = window_rect(hwnd).map_or(0, |r| {
        (r.right - r.left).max(0) as i64 * (r.bottom - r.top).max(0) as i64
    });
    out.push(Candidate {
        gw: GameWindow {
            hwnd: hwnd.0 as isize,
            pid,
            exe: exe_name_of(&path),
            title,
        },
        area,
    });
    true.into()
}

/// Open programs with a window, by title, for picking one in the settings.
pub fn open_programs() -> Vec<(String, String)> {
    let mut cands: Vec<Candidate> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut cands as *mut Vec<Candidate> as isize));
    }
    cands.sort_by_key(|c| -c.area);
    let mut seen = HashSet::new();
    let mut out: Vec<(String, String)> = cands
        .into_iter()
        .filter(|c| c.area > 0 && !is_shell_class(&window_class(c.gw.hwnd())) && seen.insert(c.gw.exe.clone()))
        .map(|c| (c.gw.exe, c.gw.title))
        .collect();
    out.sort_by_key(|(_, t)| t.to_lowercase());
    out
}

fn pick_match(cands: Vec<Candidate>, query: &str) -> Option<GameWindow> {
    let q = norm_name(query);
    if q.is_empty() {
        return None;
    }
    let qb = q.strip_suffix(".exe").unwrap_or(&q).to_string();
    let by_exe: Vec<&Candidate> = cands
        .iter()
        .filter(|c| c.gw.exe.strip_suffix(".exe").unwrap_or(&c.gw.exe) == qb)
        .collect();
    if let Some(c) = by_exe.iter().max_by_key(|c| c.area) {
        return Some(c.gw.clone());
    }
    cands
        .iter()
        .filter(|c| c.gw.title.to_lowercase().contains(&q))
        .max_by_key(|c| c.area)
        .map(|c| c.gw.clone())
}

/// For `capture = "window"`: find a visible top-level window whose exe name or title matches `query`.
pub fn find_window(query: &str) -> Option<GameWindow> {
    let mut cands: Vec<Candidate> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut cands as *mut Vec<Candidate> as isize));
    }
    pick_match(cands, query)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(games: &[&str], ignore: &[&str]) -> VideoSettings {
        VideoSettings {
            games: games.iter().map(|s| s.to_string()).collect(),
            ignore: ignore.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn vdf_new_format() {
        let text = r#"
"libraryfolders"
{
	"0"
	{
		"path"		"C:\\Program Files (x86)\\Steam"
		"label"		""
		"apps"
		{
			"228980"		"123"
		}
	}
	"1"
	{
		"path"		"D:\\SteamLibrary"
	}
}
"#;
        assert_eq!(
            parse_library_vdf(text),
            vec!["C:\\Program Files (x86)\\Steam", "D:\\SteamLibrary"]
        );
    }

    #[test]
    fn vdf_old_format() {
        let text = "\"LibraryFolders\"\n{\n\t\"TimeNextStatsReport\"\t\"123\"\n\t\"1\"\t\t\"E:\\\\Games\\\\Steam\"\n}\n";
        assert_eq!(parse_library_vdf(text), vec!["E:\\Games\\Steam"]);
    }

    #[test]
    fn windows_folder_is_system() {
        assert!(in_windows_dir("c:\\windows\\system32\\pickerhost.exe"));
        assert!(in_windows_dir("c:\\windows\\systemapps\\foo\\bar.exe"));
        assert!(!in_windows_dir("c:\\windowsapps\\game.exe"));
        assert!(!in_windows_dir("d:\\steamlibrary\\steamapps\\common\\webfpv\\webfpv.exe"));
    }

    #[test]
    fn ignore_beats_games() {
        let s = settings(&["foo.exe"], &["foo"]);
        assert_eq!(list_rules("foo.exe", &s), Some((false, "ignore list")));
    }

    #[test]
    fn games_list_and_never_list() {
        let s = settings(&["MyGame", "other.EXE"], &[]);
        assert_eq!(list_rules("mygame.exe", &s), Some((true, "games list")));
        assert_eq!(list_rules("other.exe", &s), Some((true, "games list")));
        assert_eq!(list_rules("chrome.exe", &s), Some((false, "never list")));
        assert_eq!(list_rules("explorer.exe", &s), Some((false, "never list")));
        assert_eq!(list_rules("cs2.exe", &s), None);
    }

    #[test]
    fn never_beats_games_list_only_by_order() {
        // rule 1 (never) comes before rule 2 (games)
        let s = settings(&["chrome.exe"], &[]);
        assert_eq!(list_rules("chrome.exe", &s), Some((false, "never list")));
    }

    #[test]
    fn library_paths() {
        let libs = vec!["D:\\SteamLibrary".to_string()];
        assert_eq!(
            path_in_library("C:\\Program Files (x86)\\Steam\\steamapps\\common\\Counter-Strike\\cs2.exe", &[]),
            Some("steam library")
        );
        assert_eq!(
            path_in_library("D:/SteamLibrary/steamapps/common/X/x.exe", &libs),
            Some("steam library")
        );
        assert_eq!(
            path_in_library("C:\\Program Files\\Epic Games\\Fortnite\\FortniteClient.exe", &[]),
            Some("epic library")
        );
        assert_eq!(
            path_in_library("C:\\Program Files (x86)\\World of Warcraft\\_retail_\\Wow.exe", &[]),
            Some("blizzard install")
        );
        assert_eq!(path_in_library("C:\\Windows\\notepad.exe", &libs), None);
        assert_eq!(path_in_library("D:\\SteamLibrary\\tools\\a.exe", &libs), None);
    }

    #[test]
    fn names_and_classes() {
        assert_eq!(exe_name_of("C:\\Games\\Foo\\Bar.EXE"), "bar.exe");
        assert!(is_shell_class("Progman"));
        assert!(is_shell_class("WorkerW"));
        assert!(!is_shell_class("UnrealWindow"));
    }

    #[test]
    fn matching_prefers_exe_then_largest() {
        let mk = |exe: &str, title: &str, area: i64| Candidate {
            gw: GameWindow {
                hwnd: area as isize,
                pid: 1,
                exe: exe.into(),
                title: title.into(),
            },
            area,
        };
        let c = vec![
            mk("a.exe", "cs2 notes", 500),
            mk("cs2.exe", "Counter", 100),
            mk("cs2.exe", "Counter 2", 200),
        ];
        assert_eq!(pick_match(c, "CS2").unwrap().hwnd, 200);
        let c = vec![mk("a.exe", "my Game", 5), mk("b.exe", "Game two", 9)];
        assert_eq!(pick_match(c, "game").unwrap().hwnd, 9);
    }

    #[test]
    #[ignore]
    fn live_probe() {
        println!("find_window(explorer) = {:?}", find_window("explorer"));
        println!(
            "foreground_game = {:?}",
            foreground_game(&VideoSettings::default())
        );
        let store = game_config_store_entries();
        println!("GameConfigStore entries ({}):", store.len());
        for e in &store {
            println!("  {e}");
        }
        let libs = steam_libraries();
        println!("Steam libraries ({}):", libs.len());
        for l in &libs {
            println!("  {l}");
        }
    }
}
