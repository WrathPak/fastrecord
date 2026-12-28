//! Global hotkeys: tolerant string parser + registration with `global-hotkey`.
//! The manager must be created on (and the message loop pumped by) the same thread: the main thread.

use crate::config::{Action, HotkeyBinding};
use anyhow::anyhow;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::GlobalHotKeyManager;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Arc;
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, SetWindowsHookExW, UnhookWindowsHookEx, HHOOK, MSLLHOOKSTRUCT, WH_MOUSE_LL, WM_MBUTTONDOWN, WM_XBUTTONDOWN,
};

/// Parse strings like "Alt+F9", "ctrl+shift+s", "F13", "Win+Alt+1", "Ctrl+Numpad5".
pub fn parse_hotkey(s: &str) -> Result<(Modifiers, Code), String> {
    let mut mods = Modifiers::empty();
    let mut key: Option<Code> = None;
    let mut any = false;
    for raw in s.split('+') {
        let t = raw.trim().to_ascii_lowercase();
        if t.is_empty() {
            continue;
        }
        any = true;
        match t.as_str() {
            "ctrl" | "control" | "ctl" => mods |= Modifiers::CONTROL,
            "alt" | "option" | "opt" => mods |= Modifiers::ALT,
            "shift" => mods |= Modifiers::SHIFT,
            "win" | "windows" | "super" | "meta" | "cmd" | "command" => mods |= Modifiers::SUPER,
            _ => {
                let code = parse_key(&t).ok_or_else(|| format!("unknown key '{}' in \"{}\"", raw.trim(), s))?;
                if key.replace(code).is_some() {
                    return Err(format!("more than one non-modifier key in \"{}\"", s));
                }
            }
        }
    }
    if !any {
        return Err("empty hotkey string".into());
    }
    match key {
        Some(k) => Ok((mods, k)),
        None => Err(format!("no key (only modifiers) in \"{}\"", s)),
    }
}

fn parse_key(t: &str) -> Option<Code> {
    let name: String = if t.len() == 1 {
        let c = t.chars().next()?;
        if c.is_ascii_alphabetic() {
            format!("Key{}", c.to_ascii_uppercase())
        } else if c.is_ascii_digit() {
            format!("Digit{c}")
        } else {
            match c {
                '-' => "Minus".into(),
                '=' => "Equal".into(),
                ',' => "Comma".into(),
                '.' => "Period".into(),
                '/' => "Slash".into(),
                '\\' => "Backslash".into(),
                ';' => "Semicolon".into(),
                '\'' => "Quote".into(),
                '`' => "Backquote".into(),
                '[' => "BracketLeft".into(),
                ']' => "BracketRight".into(),
                _ => return None,
            }
        }
    } else if let Some(n) = t.strip_prefix('f').and_then(|r| r.parse::<u32>().ok()) {
        if !(1..=24).contains(&n) {
            return None;
        }
        format!("F{n}")
    } else if let Some(d) = t.strip_prefix("numpad").or_else(|| t.strip_prefix("num")).or_else(|| t.strip_prefix("kp")) {
        match d {
            "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" => format!("Numpad{d}"),
            "add" | "plus" | "+" => "NumpadAdd".into(),
            "subtract" | "minus" | "sub" | "-" => "NumpadSubtract".into(),
            "multiply" | "mul" | "*" | "asterisk" => "NumpadMultiply".into(),
            "divide" | "div" | "/" => "NumpadDivide".into(),
            "decimal" | "dot" | "." => "NumpadDecimal".into(),
            "enter" => "NumpadEnter".into(),
            "lock" => "NumLock".into(),
            _ => return None,
        }
    } else {
        match t {
            "pageup" | "pgup" | "prior" => "PageUp",
            "pagedown" | "pgdn" | "pgdown" | "next" => "PageDown",
            "home" => "Home",
            "end" => "End",
            "insert" | "ins" => "Insert",
            "delete" | "del" => "Delete",
            "up" | "arrowup" => "ArrowUp",
            "down" | "arrowdown" => "ArrowDown",
            "left" | "arrowleft" => "ArrowLeft",
            "right" | "arrowright" => "ArrowRight",
            "space" | "spacebar" => "Space",
            "enter" | "return" => "Enter",
            "tab" => "Tab",
            "esc" | "escape" => "Escape",
            "backspace" | "back" => "Backspace",
            "pause" | "break" => "Pause",
            "printscreen" | "prtsc" | "prtscr" | "snapshot" => "PrintScreen",
            "scrolllock" | "scroll" => "ScrollLock",
            "numlock" => "NumLock",
            "capslock" | "caps" => "CapsLock",
            "minus" | "dash" => "Minus",
            "equal" | "equals" => "Equal",
            "comma" => "Comma",
            "period" | "dot" => "Period",
            "slash" => "Slash",
            "backslash" => "Backslash",
            "semicolon" => "Semicolon",
            "quote" | "apostrophe" => "Quote",
            "backquote" | "grave" | "tilde" => "Backquote",
            "bracketleft" => "BracketLeft",
            "bracketright" => "BracketRight",
            _ => return None,
        }
        .into()
    };
    Code::from_str(&name).ok()
}

/// Mouse buttons usable as hotkeys (left and right are deliberately not allowed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Middle,
    X1,
    X2,
}

fn mouse_button(t: &str) -> Option<MouseButton> {
    match t {
        "mouse3" | "mousemiddle" | "middle" | "middlemouse" | "mmb" => Some(MouseButton::Middle),
        "mouse4" | "xbutton1" | "back" | "mouseback" => Some(MouseButton::X1),
        "mouse5" | "xbutton2" | "forward" | "mouseforward" => Some(MouseButton::X2),
        _ => None,
    }
}

/// Parse strings like "Mouse4", "Ctrl+Mouse5", "Alt+Shift+MouseMiddle".
/// Returns None when the string names no mouse button (so it is a keyboard hotkey).
pub fn parse_mouse_hotkey(s: &str) -> Option<Result<(Modifiers, MouseButton), String>> {
    let mut mods = Modifiers::empty();
    let mut btn: Option<MouseButton> = None;
    let mut other_key = false;
    for raw in s.split('+') {
        let t = raw.trim().to_ascii_lowercase();
        if t.is_empty() {
            continue;
        }
        match t.as_str() {
            "ctrl" | "control" | "ctl" => mods |= Modifiers::CONTROL,
            "alt" | "option" | "opt" => mods |= Modifiers::ALT,
            "shift" => mods |= Modifiers::SHIFT,
            "win" | "windows" | "super" | "meta" | "cmd" | "command" => mods |= Modifiers::SUPER,
            _ => match mouse_button(&t) {
                Some(b) => {
                    if btn.replace(b).is_some() {
                        return Some(Err(format!("more than one mouse button in \"{s}\"")));
                    }
                }
                None => other_key = true,
            },
        }
    }
    let b = btn?;
    if other_key {
        return Some(Err(format!("cannot combine a mouse button with a keyboard key in \"{s}\"")));
    }
    Some(Ok((mods, b)))
}

// ---- Low-level mouse hook ----

type MouseSink = Box<dyn Fn(Action) + Send + Sync>;

struct MouseState {
    bindings: Vec<(Modifiers, MouseButton, Action)>,
    sink: Option<MouseSink>,
}

static MOUSE: Mutex<MouseState> = Mutex::new(MouseState { bindings: Vec::new(), sink: None });
static HOOK: AtomicIsize = AtomicIsize::new(0);

fn held(vk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY) -> bool {
    unsafe { (GetAsyncKeyState(vk.0 as i32) as u16) & 0x8000 != 0 }
}

fn current_mods() -> Modifiers {
    let mut m = Modifiers::empty();
    if held(VK_CONTROL) {
        m |= Modifiers::CONTROL;
    }
    if held(VK_MENU) {
        m |= Modifiers::ALT;
    }
    if held(VK_SHIFT) {
        m |= Modifiers::SHIFT;
    }
    if held(VK_LWIN) || held(VK_RWIN) {
        m |= Modifiers::SUPER;
    }
    m
}

/// Must stay fast and non-blocking: look up, hand off, pass the event on.
unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let btn = match wparam.0 as u32 {
            WM_MBUTTONDOWN => Some(MouseButton::Middle),
            WM_XBUTTONDOWN => {
                let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
                match (info.mouseData >> 16) & 0xFFFF {
                    1 => Some(MouseButton::X1),
                    2 => Some(MouseButton::X2),
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some(b) = btn {
            if let Some(st) = MOUSE.try_lock() {
                if !st.bindings.is_empty() {
                    let mods = current_mods();
                    if let (Some((_, _, a)), Some(sink)) = (st.bindings.iter().find(|(m, bb, _)| *bb == b && *m == mods), st.sink.as_ref()) {
                        sink(a.clone());
                    }
                }
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

fn install_hook() {
    if HOOK.load(Ordering::Relaxed) != 0 {
        return;
    }
    unsafe {
        let hmod = GetModuleHandleW(None).map(|h| HINSTANCE(h.0)).unwrap_or_default();
        match SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), hmod, 0) {
            Ok(h) => HOOK.store(h.0 as isize, Ordering::Relaxed),
            Err(e) => log::error!("could not install mouse hook: {e}"),
        }
    }
}

fn uninstall_hook() {
    let h = HOOK.swap(0, Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(h as *mut _));
        }
    }
}

static FAILED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Hotkeys from the last registration that another program already has.
pub fn failed() -> Vec<String> {
    FAILED.lock().clone()
}

/// Owns the OS registration. Not Send: keep it on the main thread.
pub struct Hotkeys {
    manager: GlobalHotKeyManager,
    registered: Vec<HotKey>,
    map: Arc<Mutex<HashMap<u32, Action>>>,
}

impl Hotkeys {
    pub fn new() -> anyhow::Result<Self> {
        let manager = GlobalHotKeyManager::new().map_err(|e| anyhow!("creating hotkey manager: {e}"))?;
        Ok(Self { manager, registered: Vec::new(), map: Arc::new(Mutex::new(HashMap::new())) })
    }

    /// id -> Action table shared with the event handler.
    pub fn map(&self) -> Arc<Mutex<HashMap<u32, Action>>> {
        self.map.clone()
    }

    /// Where mouse-button bindings send their action. Called from the hook, so it must not block.
    pub fn set_mouse_sink(&self, f: impl Fn(Action) + Send + Sync + 'static) {
        MOUSE.lock().sink = Some(Box::new(f));
    }

    /// (Re-)register the given bindings, replacing any previous registration.
    pub fn register(&mut self, bindings: &[HotkeyBinding]) {
        for hk in self.registered.drain(..) {
            let _ = self.manager.unregister(hk);
        }
        let mut map = self.map.lock();
        map.clear();
        let mut mouse = Vec::new();
        let mut failed = Vec::new();
        for b in bindings {
            match parse_mouse_hotkey(&b.keys) {
                Some(Ok((m, btn))) => {
                    log::info!("mouse hotkey {} -> {:?}", b.keys, b.action);
                    mouse.push((m, btn, b.action.clone()));
                    continue;
                }
                Some(Err(e)) => {
                    log::error!("invalid hotkey {:?}: {e}; skipping", b.keys);
                    continue;
                }
                None => {}
            }
            let (mods, code) = match parse_hotkey(&b.keys) {
                Ok(x) => x,
                Err(e) => {
                    log::error!("invalid hotkey {:?}: {e}; skipping", b.keys);
                    continue;
                }
            };
            let hk = HotKey::new(if mods.is_empty() { None } else { Some(mods) }, code);
            match self.manager.register(hk) {
                Ok(()) => {
                    log::info!("hotkey {} -> {:?}", b.keys, b.action);
                    map.insert(hk.id(), b.action.clone());
                    self.registered.push(hk);
                }
                Err(e) => {
                    log::error!("could not register hotkey {:?} (already in use?): {e}", b.keys);
                    failed.push(b.keys.clone());
                }
            }
        }
        *FAILED.lock() = failed;
        let any_mouse = !mouse.is_empty();
        MOUSE.lock().bindings = mouse;
        if any_mouse {
            install_hook();
        } else {
            uninstall_hook();
        }
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        uninstall_hook();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic() {
        assert_eq!(parse_hotkey("Alt+F9").unwrap(), (Modifiers::ALT, Code::F9));
        assert_eq!(parse_hotkey("ctrl+shift+s").unwrap(), (Modifiers::CONTROL | Modifiers::SHIFT, Code::KeyS));
        assert_eq!(parse_hotkey("F13").unwrap(), (Modifiers::empty(), Code::F13));
        assert_eq!(parse_hotkey("f24").unwrap(), (Modifiers::empty(), Code::F24));
        assert_eq!(parse_hotkey("Win+Alt+1").unwrap(), (Modifiers::SUPER | Modifiers::ALT, Code::Digit1));
        assert_eq!(parse_hotkey("Ctrl+Numpad5").unwrap(), (Modifiers::CONTROL, Code::Numpad5));
    }

    #[test]
    fn tolerant() {
        assert_eq!(parse_hotkey("  CTRL + Alt + PageUp ").unwrap(), (Modifiers::CONTROL | Modifiers::ALT, Code::PageUp));
        assert_eq!(parse_hotkey("Control+Home").unwrap(), (Modifiers::CONTROL, Code::Home));
        assert_eq!(parse_hotkey("shift+Del").unwrap(), (Modifiers::SHIFT, Code::Delete));
        assert_eq!(parse_hotkey("Super+Space").unwrap(), (Modifiers::SUPER, Code::Space));
        assert_eq!(parse_hotkey("Alt+Up").unwrap(), (Modifiers::ALT, Code::ArrowUp));
    }

    #[test]
    fn mouse() {
        let m = |s: &str| parse_mouse_hotkey(s).unwrap().unwrap();
        assert_eq!(m("Mouse4"), (Modifiers::empty(), MouseButton::X1));
        assert_eq!(m("mouse5"), (Modifiers::empty(), MouseButton::X2));
        assert_eq!(m("MouseMiddle"), (Modifiers::empty(), MouseButton::Middle));
        assert_eq!(m("Ctrl+Mouse4"), (Modifiers::CONTROL, MouseButton::X1));
        assert_eq!(m(" alt + shift + Mouse5 "), (Modifiers::ALT | Modifiers::SHIFT, MouseButton::X2));
        assert_eq!(m("XButton1"), (Modifiers::empty(), MouseButton::X1));
        assert_eq!(m("Back"), (Modifiers::empty(), MouseButton::X1));
        assert_eq!(m("Win+XButton2"), (Modifiers::SUPER, MouseButton::X2));
        assert_eq!(m("Forward"), (Modifiers::empty(), MouseButton::X2));
    }

    #[test]
    fn mouse_not_keyboard_and_errors() {
        assert!(parse_mouse_hotkey("Alt+F9").is_none());
        assert!(parse_mouse_hotkey("Ctrl+S").is_none());
        assert!(parse_mouse_hotkey("Mouse4+Mouse5").unwrap().is_err());
        assert!(parse_mouse_hotkey("Mouse4+F9").unwrap().is_err());
        // Modifier-only strings are not mouse bindings.
        assert!(parse_mouse_hotkey("Ctrl+Alt").is_none());
    }

    #[test]
    fn invalid() {
        assert!(parse_hotkey("").is_err());
        assert!(parse_hotkey("Ctrl+").is_err());
        assert!(parse_hotkey("Ctrl+Alt").is_err());
        assert!(parse_hotkey("Alt+F25").is_err());
        assert!(parse_hotkey("Alt+Banana").is_err());
        assert!(parse_hotkey("A+B").is_err());
    }
}
