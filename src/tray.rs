//! System tray icon + menu. Create and update on the thread that runs the message loop.

use crate::app::Status;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tray_icon::menu::{CheckMenuItem, Menu, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCmd {
    Save,
    Toggle,
    OpenFolder,
    OpenConfig,
    Reload,
    CopyUrl,
    ToggleStartup,
    Quit,
}

pub struct Tray {
    icon: TrayIcon,
    toggle: CheckMenuItem,
    startup: CheckMenuItem,
    last_running: Option<bool>,
    last_tip: String,
    flash_until: Option<Instant>,
}

const FLASH_FOR: Duration = Duration::from_millis(1500);
const RED: (u8, u8, u8) = (225, 35, 35);
const GREEN: (u8, u8, u8) = (40, 190, 80);
const GREY: (u8, u8, u8) = (140, 140, 140);
pub const ICON_SIZE: u32 = 32;

/// A 32x32 anti-aliased dot with a darker rim, as RGBA bytes.
pub fn dot_rgba((r, g, b): (u8, u8, u8)) -> Vec<u8> {
    let n = ICON_SIZE;
    let mut px = Vec::with_capacity((n * n * 4) as usize);
    let c = (n as f32 - 1.0) / 2.0;
    for y in 0..n {
        for x in 0..n {
            let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
            let alpha = (14.5 - d).clamp(0.0, 1.0);
            // dark rim on the outer 2px for contrast on light taskbars
            let rim = d > 11.5;
            let (cr, cg, cb) = if rim { (r / 2, g / 2, b / 2) } else { (r, g, b) };
            px.extend_from_slice(&[cr, cg, cb, (alpha * 255.0) as u8]);
        }
    }
    px
}

/// red = buffering, green = just saved, grey = stopped.
fn make_icon(running: bool, flashing: bool) -> Icon {
    let color = if flashing {
        GREEN
    } else if running {
        RED
    } else {
        GREY
    };
    Icon::from_rgba(dot_rgba(color), ICON_SIZE, ICON_SIZE).expect("valid icon buffer")
}

pub fn tooltip(st: &Status, url: &str) -> String {
    let s = if st.running {
        match &st.target {
            Some(t) => format!("fastrecord: buffering {:.0}/{} s ({t})", st.buffered_seconds, st.max_seconds),
            None => format!("fastrecord: buffering {:.0}/{} s", st.buffered_seconds, st.max_seconds),
        }
    } else {
        "fastrecord: stopped".to_string()
    };
    // Windows tooltips are capped at 127 chars.
    let full = format!("{s}\n{url}");
    full.chars().take(120).collect()
}

impl Tray {
    pub fn new(running: bool) -> anyhow::Result<(Tray, HashMap<MenuId, TrayCmd>)> {
        let menu = Menu::new();
        let save = MenuItem::new("Save clip", true, None);
        let toggle = CheckMenuItem::new("Replay buffer on", true, running, None);
        let folder = MenuItem::new("Open clips folder", true, None);
        let config = MenuItem::new("Open config file", true, None);
        let reload = MenuItem::new("Reload config", true, None);
        let copy = MenuItem::new("Copy API URL (with token)", true, None);
        let startup = CheckMenuItem::new("Start with Windows", true, crate::startup::is_enabled(), None);
        let quit = MenuItem::new("Quit", true, None);
        menu.append(&save)?;
        menu.append(&toggle)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&folder)?;
        menu.append(&config)?;
        menu.append(&reload)?;
        menu.append(&copy)?;
        menu.append(&startup)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&quit)?;

        let mut ids = HashMap::new();
        ids.insert(save.id().clone(), TrayCmd::Save);
        ids.insert(toggle.id().clone(), TrayCmd::Toggle);
        ids.insert(folder.id().clone(), TrayCmd::OpenFolder);
        ids.insert(config.id().clone(), TrayCmd::OpenConfig);
        ids.insert(reload.id().clone(), TrayCmd::Reload);
        ids.insert(copy.id().clone(), TrayCmd::CopyUrl);
        ids.insert(startup.id().clone(), TrayCmd::ToggleStartup);
        ids.insert(quit.id().clone(), TrayCmd::Quit);

        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("fastrecord")
            .with_icon(make_icon(running, false))
            .build()?;
        Ok((Tray { icon, toggle, startup, last_running: Some(running), last_tip: String::new(), flash_until: None }, ids))
    }

    /// Cheap to call often; only touches the shell when something changed.
    pub fn update(&mut self, st: &Status, url: &str) {
        if self.last_running != Some(st.running) {
            self.last_running = Some(st.running);
            self.draw();
        }
        if self.toggle.is_checked() != st.running {
            self.toggle.set_checked(st.running);
        }
        let tip = tooltip(st, url);
        if tip != self.last_tip {
            let _ = self.icon.set_tooltip(Some(&tip));
            self.last_tip = tip;
        }
    }

    fn draw(&self) {
        let flashing = self.flash_until.is_some();
        let _ = self.icon.set_icon(Some(make_icon(self.last_running.unwrap_or(false), flashing)));
    }

    /// Turn the dot green for a moment.
    pub fn flash(&mut self) {
        self.flash_until = Some(Instant::now() + FLASH_FOR);
        self.draw();
    }

    pub fn is_flashing(&self) -> bool {
        self.flash_until.is_some()
    }

    /// Call every loop pass; puts the normal dot back once the flash is over.
    pub fn poll_flash(&mut self) {
        if self.flash_until.map_or(false, |t| Instant::now() >= t) {
            self.flash_until = None;
            self.draw();
        }
    }

    pub fn set_startup_checked(&self, on: bool) {
        self.startup.set_checked(on);
    }
}
