//! Windows toast notifications and the signal that makes the tray dot flash.

use crate::config;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use windows::core::{w, HSTRING};
use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_NULL};

const AUMID: &str = "Fastrecord.Replay";

static MAIN_TID: AtomicU32 = AtomicU32::new(0);
static FLASH: AtomicBool = AtomicBool::new(false);

/// Remember the UI thread so we can wake it.
pub fn set_main_thread(tid: u32) {
    MAIN_TID.store(tid, Ordering::SeqCst);
}

/// Ask the tray to flash green. Safe from any thread.
pub fn request_flash() {
    FLASH.store(true, Ordering::SeqCst);
    let tid = MAIN_TID.load(Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_NULL, WPARAM(0), LPARAM(0));
        }
    }
}

/// True once per request_flash().
pub fn take_flash() -> bool {
    FLASH.swap(false, Ordering::SeqCst)
}

/// Register the app id so toasts show a name and icon, then use it for this process.
/// Failures are logged and ignored.
pub fn init() {
    if config::custom_dir().is_some() {
        return; // don't point the installed copy's notifications at this one's icon
    }
    if let Err(e) = register_app_id() {
        log::warn!("toast setup failed (notifications may not show): {e:#}");
    }
}

fn register_app_id() -> anyhow::Result<()> {
    let icon = config::config_dir().join("icon.png");
    write_icon_png(&icon)?;
    let key = format!(r"Software\Classes\AppUserModelId\{AUMID}");
    crate::winreg::set_string(&key, "DisplayName", "fastrecord")?;
    crate::winreg::set_string(&key, "IconUri", &icon.display().to_string())?;
    unsafe { SetCurrentProcessExplicitAppUserModelID(w!("Fastrecord.Replay"))? };
    Ok(())
}

fn write_icon_png(path: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(config::config_dir())?;
    let n = crate::tray::ICON_SIZE;
    let png = encode_png(n, n, &crate::tray::dot_rgba((225, 35, 35)));
    if std::fs::read(path).map_or(true, |old| old != png) {
        std::fs::write(path, png)?;
    }
    Ok(())
}

pub fn clip_saved(path: &Path, seconds: f64) {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let body = format!("{} \u{b7} {}", format_duration(seconds), name);
    show(&toast_xml("Clip saved", &body, Some(&file_url(path))));
}

pub fn save_failed(reason: &str) {
    show(&toast_xml("Couldn't save clip", reason, None));
}

fn show(xml: &str) {
    if let Err(e) = try_show(xml) {
        log::warn!("toast failed: {e:#}");
    }
}

fn try_show(xml: &str) -> anyhow::Result<()> {
    thread_local!(static INIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if !INIT.with(|i| i.replace(true)) {
        // Already-initialised threads return an error we can ignore.
        let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    }
    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(xml))?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(AUMID))?;
    notifier.Show(&toast)?;
    Ok(())
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // control chars are not valid in XML 1.0
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            c => out.push(c),
        }
    }
    out
}

/// Toast XML. With `launch`, clicking the toast opens that URL via the shell.
pub fn toast_xml(title: &str, body: &str, launch: Option<&str>) -> String {
    let launch_attr = match launch {
        Some(u) => format!(" launch=\"{}\" activationType=\"protocol\"", xml_escape(u)),
        None => String::new(),
    };
    format!(
        "<toast{launch_attr}><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual><audio silent=\"true\"/></toast>",
        xml_escape(title),
        xml_escape(body)
    )
}

/// file:/// URL for a local path (spaces and non-ASCII are percent-encoded).
pub fn file_url(path: &Path) -> String {
    let p: PathBuf = path.into();
    let s = p.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file:///");
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' | b':' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 120.0 -> "2:00", 3725 -> "1:02:05"
pub fn format_duration(seconds: f64) -> String {
    let t = seconds.max(0.0).round() as u64;
    let (h, m, s) = (t / 3600, (t / 60) % 60, t % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

// Minimal PNG writer (RGBA, no compression) so we don't need a dependency for one icon.

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let mut body = kind.to_vec();
    body.extend_from_slice(data);
    out.extend_from_slice(&body);
    out.extend_from_slice(&crc32(&body).to_be_bytes());
}

pub fn encode_png(w: u32, h: u32, rgba: &[u8]) -> Vec<u8> {
    assert_eq!(rgba.len(), (w * h * 4) as usize);
    let mut raw = Vec::with_capacity(rgba.len() + h as usize);
    for row in rgba.chunks((w * 4) as usize) {
        raw.push(0); // filter: none
        raw.extend_from_slice(row);
    }
    // zlib stream made of stored (uncompressed) deflate blocks
    let mut z = vec![0x78, 0x01];
    let mut blocks = raw.chunks(65535).peekable();
    while let Some(b) = blocks.next() {
        z.push(if blocks.peek().is_none() { 1 } else { 0 });
        z.extend_from_slice(&(b.len() as u16).to_le_bytes());
        z.extend_from_slice(&(!(b.len() as u16)).to_le_bytes());
        z.extend_from_slice(b);
    }
    z.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_escapes_everything() {
        let x = toast_xml("a<b", "x & \"y\" 'z' >", Some("file:///C:/a&b.mp4"));
        assert!(x.contains("<text>a&lt;b</text>"));
        assert!(x.contains("<text>x &amp; &quot;y&quot; &apos;z&apos; &gt;</text>"));
        assert!(x.contains("launch=\"file:///C:/a&amp;b.mp4\""));
        assert!(x.contains("activationType=\"protocol\""));
    }

    #[test]
    fn xml_drops_control_chars() {
        assert_eq!(xml_escape("a\u{1}b\nc"), "ab\nc");
    }

    #[test]
    fn no_launch_attr_on_failure() {
        assert!(toast_xml("t", "b", None).starts_with("<toast><visual>"));
    }

    #[test]
    fn urls() {
        let u = file_url(Path::new(r"C:\Users\Bob Smith\Videos\clip_1.mp4"));
        assert_eq!(u, "file:///C:/Users/Bob%20Smith/Videos/clip_1.mp4");
        assert_eq!(file_url(Path::new(r"D:\é#.mp4")), "file:///D:/%C3%A9%23.mp4");
    }

    #[test]
    fn durations() {
        assert_eq!(format_duration(120.0), "2:00");
        assert_eq!(format_duration(59.6), "1:00");
        assert_eq!(format_duration(5.0), "0:05");
        assert_eq!(format_duration(3725.0), "1:02:05");
    }

    #[test]
    fn checksums() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
    }

    #[test]
    fn png_shape() {
        let px = vec![255u8; 4 * 4 * 4];
        let p = encode_png(4, 4, &px);
        assert_eq!(&p[..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        assert_eq!(&p[12..16], b"IHDR");
        assert_eq!(&p[p.len() - 8..p.len() - 4], b"IEND");
    }
}
