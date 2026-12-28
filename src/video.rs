//! Screen capture (Windows.Graphics.Capture) + H.264 hardware encode (Media Foundation).
//!
//! Pipeline (all on the GPU on the hardware path):
//! WGC frame pool -> copy into `latest` BGRA texture -> D3D11 video processor (BGRA->NV12, optional
//! downscale) -> ring of NV12 textures -> MF H.264 encoder MFT (NVENC when available) -> Annex-B packets.
//! A waitable timer drives a constant frame rate; the most recent captured frame is re-encoded when the
//! screen is static.
#![allow(dead_code)]

use crate::config::{CaptureMode, EncoderChoice, VideoSettings};
use crate::games::{self, GameWindow};
use crate::types::{now_100ns, Packet, PacketSink, StreamKind, VideoFormat};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashSet;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::{factory, Interface, GUID, PCWSTR, VARIANT};
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{BOOL, HMODULE, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{CreateWaitableTimerExW, SetWaitableTimer, WaitForSingleObject};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

static TARGET: parking_lot::Mutex<Option<String>> = parking_lot::const_mutex(None);

/// What's being recorded right now, for status/tray. e.g. "monitor 0" or "game: cs2.exe". None if not running.
pub fn current_target() -> Option<String> {
    TARGET.lock().clone()
}

fn set_target_label(s: Option<String>) {
    *TARGET.lock() = s;
}

/// Start capturing + encoding on background thread(s). Pushes packets into `sink` and calls
/// `sink.set_video_format` once the encoder is ready. Runs until `stop` is set to true.
pub fn start(settings: VideoSettings, sink: Arc<dyn PacketSink>, stop: Arc<AtomicBool>) -> anyhow::Result<JoinHandle<()>> {
    let h = std::thread::Builder::new()
        .name("fastrecord-video".into())
        .spawn(move || thread_main(settings, sink, stop))
        .context("spawning video thread")?;
    Ok(h)
}

fn thread_main(settings: VideoSettings, sink: Arc<dyn PacketSink>, stop: Arc<AtomicBool>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
            log::error!("video: MFStartup failed: {e}");
            return;
        }
    }
    while !stop.load(Ordering::Relaxed) {
        match run_session(&settings, &sink, &stop) {
            Ok(SessionEnd::Stopped) => break,
            Ok(SessionEnd::Restart) => log::info!("video: capture size changed, restarting pipeline"),
            Err(e) => {
                log::error!("video: session failed: {e:#}; retrying in 2s");
                let until = std::time::Instant::now() + Duration::from_secs(2);
                while std::time::Instant::now() < until && !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }
    set_target_label(None);
    unsafe {
        let _ = MFShutdown();
        CoUninitialize();
    }
}

enum SessionEnd {
    Stopped,
    Restart,
}

// ---------------------------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------------------------

#[derive(Clone)]
enum Target {
    Monitor,
    /// bool: picked automatically as a game (as opposed to a configured window).
    Window(GameWindow, bool),
}

impl Target {
    fn label(&self, monitor: u32) -> String {
        match self {
            Target::Monitor => format!("monitor {monitor}"),
            Target::Window(w, true) => format!("game: {}", w.exe),
            Target::Window(w, false) => format!("window: {}", w.exe),
        }
    }
    fn hwnd(&self) -> Option<isize> {
        match self {
            Target::Monitor => None,
            Target::Window(w, _) => Some(w.hwnd),
        }
    }
}

struct Capture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    /// Current frame pool size.
    size: SizeInt32,
    target: Target,
    opened: Instant,
    got_frame: bool,
}

impl Capture {
    fn open(winrt_dev: &IDirect3DDevice, hmon: HMONITOR, target: Target, cursor: bool) -> Result<Self> {
        let item = match &target {
            Target::Monitor => create_item(hmon)?,
            Target::Window(w, _) => create_window_item(w.hwnd())?,
        };
        let size = item.Size()?;
        let size = SizeInt32 { Width: size.Width.max(2), Height: size.Height.max(2) };
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(winrt_dev, DirectXPixelFormat::B8G8R8A8UIntNormalized, 3, size)?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(cursor);
        if let Err(e) = session.StartCapture() {
            let _ = pool.Close();
            return Err(e.into());
        }
        Ok(Self { pool, session, size, target, opened: Instant::now(), got_frame: false })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// Decide whether the capture target should change. `None` = keep the current one.
fn desired_target(settings: &VideoSettings, cur: &Target, failed: &HashSet<isize>) -> Option<Target> {
    match settings.capture {
        CaptureMode::Monitor => None,
        CaptureMode::Window => {
            if settings.window.trim().is_empty() {
                return None;
            }
            match cur {
                Target::Window(g, _) => (!games::is_alive(g)).then_some(Target::Monitor),
                Target::Monitor => games::find_window(&settings.window).filter(|w| !failed.contains(&w.hwnd)).map(|w| Target::Window(w, false)),
            }
        }
        CaptureMode::Auto => {
            let fg = games::foreground_game(settings).filter(|g| !failed.contains(&g.hwnd));
            match cur {
                Target::Window(g, _) => {
                    if !games::is_alive(g) {
                        Some(fg.map(|g| Target::Window(g, true)).unwrap_or(Target::Monitor))
                    } else {
                        fg.filter(|f| f.hwnd != g.hwnd).map(|f| Target::Window(f, true))
                    }
                }
                Target::Monitor => fg.map(|g| Target::Window(g, true)),
            }
        }
    }
}

fn poll_interval(settings: &VideoSettings) -> Duration {
    match settings.capture {
        CaptureMode::Window => Duration::from_secs(2),
        _ => Duration::from_millis(500),
    }
}

fn run_session(settings: &VideoSettings, sink: &Arc<dyn PacketSink>, stop: &AtomicBool) -> Result<SessionEnd> {
    let fps = settings.fps.clamp(1, 240);
    let hmon = pick_monitor(settings.monitor)?;
    let (device, context) = create_device(hmon)?;
    let winrt_dev: IDirect3DDevice = {
        let dxgi: IDXGIDevice = device.cast()?;
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()? }
    };
    let msize = create_item(hmon)?.Size()?;
    let (sw, sh) = (msize.Width.max(2) as u32, msize.Height.max(2) as u32);
    // The output canvas is fixed for the whole session; sources are scaled into it.
    let (dw, dh) = dst_size(sw, sh, settings.max_width);
    log::info!("video: monitor {sw}x{sh} -> encoding canvas {dw}x{dh} @ {fps} fps");

    let mut conv = Converter::new(&device, &context, sw, sh, dw, dh)?;
    let mut enc = Encoder::new(&device, dw, dh, fps, settings)?;
    let mut publisher = Publisher { sink: sink.clone(), sent: false, fps, w: dw, h: dh };

    // Initial target.
    let mut failed: HashSet<isize> = HashSet::new();
    let mut cap: Option<Capture> = None;
    if let Some(t) = desired_target(settings, &Target::Monitor, &failed) {
        match Capture::open(&winrt_dev, hmon, t.clone(), settings.capture_cursor) {
            Ok(c) => {
                log::info!("video: capturing {}", t.label(settings.monitor));
                cap = Some(c);
            }
            Err(e) => {
                log::warn!("video: cannot capture {} ({e:#}); using monitor", t.label(settings.monitor));
                if let Some(h) = t.hwnd() {
                    failed.insert(h);
                }
            }
        }
    }
    let mut cap = match cap {
        Some(c) => c,
        None => Capture::open(&winrt_dev, hmon, Target::Monitor, settings.capture_cursor)?,
    };
    set_target_label(Some(cap.target.label(settings.monitor)));
    let mut next_poll = Instant::now() + poll_interval(settings);

    let timer = unsafe { CreateWaitableTimerExW(None, PCWSTR::null(), 0x2 /* HIGH_RESOLUTION */, 0x1F0003)? };
    let period = 10_000_000i64 / fps as i64;
    let mut next = now_100ns();
    let mut have_frame = false;
    let mut frames_in = 0u64;
    let mut frames_dropped = 0u64;

    let result = (|| -> Result<SessionEnd> {
        loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(SessionEnd::Stopped);
            }
            // Sleep until `next`.
            let now = now_100ns();
            if next < now - period * 4 {
                next = now; // fell far behind; resync rather than burst
            }
            let wait = (next - now).max(0);
            if wait > 0 {
                let due = -wait;
                unsafe {
                    SetWaitableTimer(timer, &due, 0, None, None, false)?;
                    // Cap the wait so stop is noticed promptly.
                    WaitForSingleObject(timer, 500);
                }
                if now_100ns() < next - 20_000 {
                    continue; // woke early (cap hit); loop re-checks stop and re-arms
                }
            }
            let pts = now_100ns();
            next += period;

            // Target selection.
            let mut new_target: Option<Target> = None;
            if Instant::now() >= next_poll {
                next_poll = Instant::now() + poll_interval(settings);
                new_target = desired_target(settings, &cap.target, &failed);
                // A window that never delivers a frame is treated like one that can't be captured.
                if new_target.is_none() && !cap.got_frame && cap.opened.elapsed() > Duration::from_secs(5) {
                    if let Some(h) = cap.target.hwnd() {
                        log::warn!("video: no frames from {}; falling back to monitor", cap.target.label(settings.monitor));
                        failed.insert(h);
                        new_target = Some(Target::Monitor);
                    }
                }
            }
            if let Some(t) = new_target {
                match Capture::open(&winrt_dev, hmon, t.clone(), settings.capture_cursor) {
                    Ok(c) => {
                        log::info!("video: switching capture {} -> {}", cap.target.label(settings.monitor), t.label(settings.monitor));
                        cap = c;
                        set_target_label(Some(cap.target.label(settings.monitor)));
                    }
                    Err(e) => {
                        log::warn!("video: cannot capture {} ({e:#}); staying on {}", t.label(settings.monitor), cap.target.label(settings.monitor));
                        if let Some(h) = t.hwnd() {
                            failed.insert(h);
                        }
                        // The current window may be dead as well; go back to the monitor then.
                        if let Target::Window(g, _) = &cap.target {
                            if !games::is_alive(g) {
                                if let Ok(c) = Capture::open(&winrt_dev, hmon, Target::Monitor, settings.capture_cursor) {
                                    cap = c;
                                    set_target_label(Some(cap.target.label(settings.monitor)));
                                }
                            }
                        }
                    }
                }
            }

            // Drain the frame pool, keep only the newest frame.
            let mut newest = None;
            while let Ok(f) = cap.pool.TryGetNextFrame() {
                if let Some(old) = newest.replace(f) {
                    let _ = old.Close();
                }
            }
            if let Some(f) = newest {
                let cs = f.ContentSize()?;
                let is_monitor = matches!(cap.target, Target::Monitor);
                if is_monitor && (cs.Width != msize.Width || cs.Height != msize.Height) {
                    let _ = f.Close();
                    return Ok(SessionEnd::Restart);
                }
                let surf = f.Surface()?;
                let access: IDirect3DDxgiInterfaceAccess = surf.cast()?;
                let tex: ID3D11Texture2D = unsafe { access.GetInterface()? };
                let mut td = D3D11_TEXTURE2D_DESC::default();
                unsafe { tex.GetDesc(&mut td) };
                conv.update_source(td.Width, td.Height)?;
                conv.copy_from(&context, &tex);
                conv.set_content((cs.Width.max(2) as u32).min(td.Width), (cs.Height.max(2) as u32).min(td.Height));
                let _ = f.Close();
                if !is_monitor && (cs.Width != cap.size.Width || cs.Height != cap.size.Height) && cs.Width > 0 && cs.Height > 0 {
                    // Window resized: make later frames match the new size.
                    if cap.pool.Recreate(&winrt_dev, DirectXPixelFormat::B8G8R8A8UIntNormalized, 3, cs).is_ok() {
                        cap.size = cs;
                    }
                }
                cap.got_frame = true;
                have_frame = true;
            }
            if !have_frame {
                continue;
            }

            // Encode.
            enc.pump(&mut |p, d| publisher.handle(p, d))?;
            if enc.can_accept() {
                let out = conv.convert()?;
                enc.submit(&context, &out, pts, &mut |p, d| publisher.handle(p, d))?;
                frames_in += 1;
            } else {
                frames_dropped += 1;
                if frames_dropped % 60 == 1 {
                    log::warn!("video: encoder busy, dropped {frames_dropped} frame(s) so far");
                }
            }
            enc.pump(&mut |p, d| publisher.handle(p, d))?;
        }
    })();
    unsafe {
        let _ = windows::Win32::Foundation::CloseHandle(timer);
    }
    drop(cap);
    enc.shutdown();
    log::debug!("video: session ended after {frames_in} frames ({frames_dropped} dropped)");
    result
}

fn dst_size(sw: u32, sh: u32, max_width: u32) -> (u32, u32) {
    if max_width >= 16 && sw > max_width {
        let dw = max_width & !1;
        let dh = ((sh as u64 * dw as u64 / sw as u64) as u32) & !1;
        (dw, dh.max(2))
    } else {
        ((sw & !1).max(2), (sh & !1).max(2))
    }
}

// ---------------------------------------------------------------------------------------------
// Packet publishing
// ---------------------------------------------------------------------------------------------

struct Publisher {
    sink: Arc<dyn PacketSink>,
    sent: bool,
    fps: u32,
    w: u32,
    h: u32,
}

impl Publisher {
    fn handle(&mut self, pts: i64, data: Vec<u8>) {
        let mut keyframe = false;
        let mut sps = None;
        let mut pps = None;
        for_each_nal(&data, |n| match n[0] & 0x1f {
            5 => keyframe = true,
            7 if sps.is_none() => sps = Some(n.to_vec()),
            8 if pps.is_none() => pps = Some(n.to_vec()),
            _ => {}
        });
        if !self.sent {
            if !keyframe {
                return;
            }
            let (Some(sps), Some(pps)) = (sps, pps) else {
                log::error!("video: first IDR has no SPS/PPS; dropping");
                return;
            };
            self.sink.set_video_format(VideoFormat { width: self.w, height: self.h, fps: self.fps, sps, pps });
            self.sent = true;
        }
        self.sink.push(Packet { kind: StreamKind::Video, pts, duration: 10_000_000 / self.fps as i64, keyframe, data });
    }
}

/// Calls `f` with every NAL unit payload (no start code) of an Annex-B stream.
fn for_each_nal(data: &[u8], mut f: impl FnMut(&[u8])) {
    let n = data.len();
    let mut i = 0;
    let mut start: Option<usize> = None;
    while i + 2 < n {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if let Some(s) = start {
                let mut e = i;
                while e > s && data[e - 1] == 0 {
                    e -= 1;
                }
                if e > s {
                    f(&data[s..e]);
                }
            }
            start = Some(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    if let Some(s) = start {
        let mut e = n;
        while e > s && data[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            f(&data[s..e]);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Device / monitor / capture item
// ---------------------------------------------------------------------------------------------

unsafe extern "system" fn monitor_enum_proc(m: HMONITOR, _: HDC, _: *mut RECT, lp: LPARAM) -> BOOL {
    let v = &mut *(lp.0 as *mut Vec<HMONITOR>);
    v.push(m);
    BOOL(1)
}

/// Every monitor with its size, the main one first.
fn ordered_monitors() -> Vec<(HMONITOR, MONITORINFO)> {
    let mut mons: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(monitor_enum_proc), LPARAM(&mut mons as *mut _ as isize));
    }
    let mut out: Vec<_> = mons
        .into_iter()
        .map(|m| {
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = unsafe { GetMonitorInfoW(m, &mut mi) };
            (m, mi)
        })
        .collect();
    out.sort_by_key(|(_, mi)| mi.dwFlags & 1 == 0);
    out
}

/// "2560 x 1440" for each monitor; the position is the `monitor` setting.
pub fn monitors() -> Vec<String> {
    ordered_monitors().iter().map(|(_, mi)| format!("{} x {}", mi.rcMonitor.right - mi.rcMonitor.left, mi.rcMonitor.bottom - mi.rcMonitor.top)).collect()
}

fn pick_monitor(index: u32) -> Result<HMONITOR> {
    let mons = ordered_monitors();
    if mons.is_empty() {
        bail!("no monitors found");
    }
    Ok(mons.get(index as usize).unwrap_or_else(|| {
        log::warn!("video: monitor {index} not found, using the main one");
        &mons[0]
    }).0)
}

fn find_adapter(hmon: HMONITOR) -> Option<IDXGIAdapter1> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut i = 0;
        while let Ok(a) = factory.EnumAdapters1(i) {
            let mut j = 0;
            while let Ok(o) = a.EnumOutputs(j) {
                if let Ok(d) = o.GetDesc() {
                    if d.Monitor == hmon {
                        return Some(a);
                    }
                }
                j += 1;
            }
            i += 1;
        }
    }
    None
}

fn create_device(hmon: HMONITOR) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let adapter = find_adapter(hmon);
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let mut dev: Option<ID3D11Device> = None;
    let mut ctx: Option<ID3D11DeviceContext> = None;
    unsafe {
        match &adapter {
            Some(a) => D3D11CreateDevice(a, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), flags, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx))?,
            None => D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )?,
        }
    }
    let dev = dev.ok_or_else(|| anyhow!("no D3D11 device"))?;
    let ctx = ctx.ok_or_else(|| anyhow!("no D3D11 context"))?;
    if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    Ok((dev, ctx))
}

fn create_item(hmon: HMONITOR) -> Result<GraphicsCaptureItem> {
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(hmon)? };
    Ok(item)
}

fn create_window_item(hwnd: windows::Win32::Foundation::HWND) -> Result<GraphicsCaptureItem> {
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd).context("CreateForWindow")? };
    Ok(item)
}

// ---------------------------------------------------------------------------------------------
// BGRA -> NV12 (+scale) with the D3D11 video processor
// ---------------------------------------------------------------------------------------------

const RING: usize = 8;

struct Source {
    tex: ID3D11Texture2D,
    view: ID3D11VideoProcessorInputView,
    w: u32,
    h: u32,
}

struct Converter {
    device: ID3D11Device,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    venum: ID3D11VideoProcessorEnumerator,
    vproc: ID3D11VideoProcessor,
    /// Output canvas size.
    dw: u32,
    dh: u32,
    src: Option<Source>,
    /// Content size currently applied to the processor (None = not applied yet).
    content: Option<(u32, u32)>,
    ring: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    idx: std::cell::Cell<usize>,
}

/// Largest even-sized rect with the source aspect ratio that fits the canvas, centered.
fn fit_rect(cw: u32, ch: u32, dw: u32, dh: u32) -> RECT {
    let s = (dw as f64 / cw as f64).min(dh as f64 / ch as f64);
    let w = (((cw as f64 * s).round() as u32) & !1).clamp(2, dw);
    let h = (((ch as f64 * s).round() as u32) & !1).clamp(2, dh);
    let x = ((dw - w) / 2) & !1;
    let y = ((dh - h) / 2) & !1;
    RECT { left: x as i32, top: y as i32, right: (x + w) as i32, bottom: (y + h) as i32 }
}

impl Converter {
    fn new(device: &ID3D11Device, context: &ID3D11DeviceContext, sw: u32, sh: u32, dw: u32, dh: u32) -> Result<Self> {
        unsafe {
            let vdev: ID3D11VideoDevice = device.cast()?;
            let vctx: ID3D11VideoContext = context.cast()?;
            let cd = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                InputWidth: sw,
                InputHeight: sh,
                OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                OutputWidth: dw,
                OutputHeight: dh,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let venum = vdev.CreateVideoProcessorEnumerator(&cd).context("CreateVideoProcessorEnumerator")?;
            let vproc = vdev.CreateVideoProcessor(&venum, 0).context("CreateVideoProcessor")?;

            let desc = D3D11_TEXTURE2D_DESC {
                Width: dw,
                Height: dh,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let ovd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut ring = Vec::with_capacity(RING);
            for _ in 0..RING {
                let mut t = None;
                device.CreateTexture2D(&desc, None, Some(&mut t)).context("nv12 tex")?;
                let t = t.ok_or_else(|| anyhow!("CreateTexture2D nv12"))?;
                let mut v = None;
                vdev.CreateVideoProcessorOutputView(&t, &venum, &ovd, Some(&mut v)).context("output view")?;
                ring.push((t, v.ok_or_else(|| anyhow!("output view"))?));
            }

            // Color space (RGB full range -> BT.709 limited range) and black letterbox background.
            let full = RECT { left: 0, top: 0, right: dw as i32, bottom: dh as i32 };
            vctx.VideoProcessorSetStreamFrameFormat(&vproc, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            vctx.VideoProcessorSetOutputTargetRect(&vproc, true, Some(&full));
            let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 }; // RGB, full range
            let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) }; // BT.709, 16-235
            vctx.VideoProcessorSetStreamColorSpace(&vproc, 0, &in_cs);
            vctx.VideoProcessorSetOutputColorSpace(&vproc, &out_cs);
            vctx.VideoProcessorSetStreamOutputRate(&vproc, 0, D3D11_VIDEO_PROCESSOR_OUTPUT_RATE_NORMAL, true, None);
            let black = D3D11_VIDEO_COLOR { Anonymous: D3D11_VIDEO_COLOR_0 { RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 } } };
            vctx.VideoProcessorSetOutputBackgroundColor(&vproc, false, &black);

            Ok(Self { device: device.clone(), vdev, vctx, venum, vproc, dw, dh, src: None, content: None, ring, idx: std::cell::Cell::new(0) })
        }
    }

    /// Make sure the BGRA source texture matches the capture texture size.
    fn update_source(&mut self, w: u32, h: u32) -> Result<()> {
        if let Some(s) = &self.src {
            if s.w == w && s.h == h {
                return Ok(());
            }
        }
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex = None;
            self.device.CreateTexture2D(&desc, None, Some(&mut tex)).context("source tex")?;
            let tex = tex.ok_or_else(|| anyhow!("CreateTexture2D"))?;
            let ivd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
            };
            let mut view = None;
            self.vdev.CreateVideoProcessorInputView(&tex, &self.venum, &ivd, Some(&mut view)).context("input view")?;
            let view = view.ok_or_else(|| anyhow!("input view"))?;
            self.src = Some(Source { tex, view, w, h });
            self.content = None;
        }
        Ok(())
    }

    fn copy_from(&self, ctx: &ID3D11DeviceContext, tex: &ID3D11Texture2D) {
        if let Some(s) = &self.src {
            unsafe { ctx.CopyResource(&s.tex, tex) };
        }
    }

    /// Set the used part of the source; it is scaled into the canvas keeping its aspect ratio.
    fn set_content(&mut self, cw: u32, ch: u32) {
        if self.content == Some((cw, ch)) {
            return;
        }
        self.content = Some((cw, ch));
        let src = RECT { left: 0, top: 0, right: cw as i32, bottom: ch as i32 };
        let dst = fit_rect(cw, ch, self.dw, self.dh);
        unsafe {
            self.vctx.VideoProcessorSetStreamSourceRect(&self.vproc, 0, true, Some(&src));
            self.vctx.VideoProcessorSetStreamDestRect(&self.vproc, 0, true, Some(&dst));
        }
    }

    /// Convert the source into the next NV12 ring texture and return it.
    fn convert(&self) -> Result<ID3D11Texture2D> {
        let s = self.src.as_ref().ok_or_else(|| anyhow!("no source frame"))?;
        let i = self.idx.get();
        self.idx.set((i + 1) % RING);
        let (tex, view) = &self.ring[i];
        unsafe {
            let mut stream: D3D11_VIDEO_PROCESSOR_STREAM = std::mem::zeroed();
            stream.Enable = BOOL(1);
            stream.pInputSurface = ManuallyDrop::new(Some(s.view.clone()));
            let r = self.vctx.VideoProcessorBlt(&self.vproc, view, 0, &[stream.clone()]);
            drop(ManuallyDrop::into_inner(stream.pInputSurface));
            r.context("VideoProcessorBlt")?;
        }
        Ok(tex.clone())
    }
}

// ---------------------------------------------------------------------------------------------
// Encoder (MF H.264 MFT)
// ---------------------------------------------------------------------------------------------

struct Encoder {
    mft: IMFTransform,
    events: Option<IMFMediaEventGenerator>,
    activate: Option<IMFActivate>,
    _mgr: Option<IMFDXGIDeviceManager>,
    hardware: bool,
    need_input: u32,
    provides_samples: bool,
    out_size: u32,
    w: u32,
    h: u32,
    duration: i64,
    /// Software path only.
    staging: Option<ID3D11Texture2D>,
    device: ID3D11Device,
}

fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

impl Encoder {
    fn new(device: &ID3D11Device, w: u32, h: u32, fps: u32, s: &VideoSettings) -> Result<Self> {
        match s.encoder {
            EncoderChoice::Hardware => Self::new_hardware(device, w, h, fps, s),
            EncoderChoice::Software => Self::new_software(device, w, h, fps, s),
            EncoderChoice::Auto => match Self::new_hardware(device, w, h, fps, s) {
                Ok(e) => Ok(e),
                Err(e) => {
                    log::warn!("video: hardware H.264 encoder unavailable ({e:#}); falling back to software encoder (slow, higher CPU)");
                    Self::new_software(device, w, h, fps, s)
                }
            },
        }
    }

    fn adapter_luid(device: &ID3D11Device) -> Result<[u8; 8]> {
        let dxgi: IDXGIDevice = device.cast()?;
        let ad = unsafe { dxgi.GetAdapter()?.GetDesc()? };
        let mut b = [0u8; 8];
        b[..4].copy_from_slice(&ad.AdapterLuid.LowPart.to_le_bytes());
        b[4..].copy_from_slice(&ad.AdapterLuid.HighPart.to_le_bytes());
        Ok(b)
    }

    fn new_hardware(device: &ID3D11Device, w: u32, h: u32, fps: u32, s: &VideoSettings) -> Result<Self> {
        unsafe {
            let out_info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
            let attrs = {
                let mut a = None;
                MFCreateAttributes(&mut a, 1)?;
                let a = a.ok_or_else(|| anyhow!("MFCreateAttributes"))?;
                a.SetBlob(&MFT_ENUM_ADAPTER_LUID, &Self::adapter_luid(device)?)?;
                a
            };
            let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, None, Some(&out_info), &attrs, &mut list, &mut count)?;
            let mut acts: Vec<IMFActivate> = Vec::new();
            if !list.is_null() {
                for i in 0..count as usize {
                    if let Some(a) = (*list.add(i)).take() {
                        acts.push(a);
                    }
                }
                CoTaskMemFree(Some(list as *const _));
            }
            if acts.is_empty() {
                bail!("no hardware H.264 encoder MFT for this adapter");
            }
            let mut last_err = anyhow!("no candidates");
            for act in acts {
                match Self::setup_hardware(device, &act, w, h, fps, s) {
                    Ok(e) => return Ok(e),
                    Err(e) => {
                        log::warn!("video: hardware encoder candidate failed: {e:#}");
                        let _ = act.ShutdownObject();
                        last_err = e;
                    }
                }
            }
            Err(last_err)
        }
    }

    fn setup_hardware(device: &ID3D11Device, act: &IMFActivate, w: u32, h: u32, fps: u32, s: &VideoSettings) -> Result<Self> {
        unsafe {
            let mut name = [0u16; 128];
            let mut len = 0u32;
            let _ = act.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut name, Some(&mut len));
            let name = String::from_utf16_lossy(&name[..(len as usize).min(127)]);

            let mft: IMFTransform = act.ActivateObject()?;
            let attrs = mft.GetAttributes()?;
            if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 1 {
                attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            } else {
                bail!("{name}: not an async MFT");
            }
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);

            // D3D manager.
            let mut token = 0u32;
            let mut mgr: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
            let mgr = mgr.ok_or_else(|| anyhow!("MFCreateDXGIDeviceManager"))?;
            mgr.ResetDevice(device, token)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize).context("SET_D3D_MANAGER")?;

            Self::configure(&mft, w, h, fps, s, false).with_context(|| name.clone())?;

            let events: IMFMediaEventGenerator = mft.cast()?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let info = mft.GetOutputStreamInfo(0)?;
            log::info!("video: using hardware H.264 encoder \"{name}\"");
            Ok(Self {
                mft,
                events: Some(events),
                activate: Some(act.clone()),
                _mgr: Some(mgr),
                hardware: true,
                need_input: 0,
                provides_samples: info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0,
                out_size: info.cbSize,
                w,
                h,
                duration: 10_000_000 / fps as i64,
                staging: None,
                device: device.clone(),
            })
        }
    }

    fn new_software(device: &ID3D11Device, w: u32, h: u32, fps: u32, s: &VideoSettings) -> Result<Self> {
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER).context("software H.264 MFT")?;
            Self::configure(&mft, w, h, fps, s, true)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let info = mft.GetOutputStreamInfo(0)?;

            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut st = None;
            device.CreateTexture2D(&desc, None, Some(&mut st))?;
            log::warn!("video: using SOFTWARE H.264 encoder (Microsoft)");
            Ok(Self {
                mft,
                events: None,
                activate: None,
                _mgr: None,
                hardware: false,
                need_input: 0,
                provides_samples: info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0,
                out_size: info.cbSize.max(w * h),
                w,
                h,
                duration: 10_000_000 / fps as i64,
                staging: st,
                device: device.clone(),
            })
        }
    }

    /// Codec API properties (best effort individually).
    unsafe fn set_props(mft: &IMFTransform, fps: u32, bitrate: u32, s: &VideoSettings) {
        if let Ok(api) = mft.cast::<ICodecAPI>() {
            let set = |g: &GUID, v: VARIANT, n: &str| {
                if let Err(e) = api.SetValue(g, &v) {
                    log::warn!("video: codec property {n} not accepted: {e}");
                }
            };
            set(&CODECAPI_AVLowLatencyMode, VARIANT::from(true), "LowLatencyMode");
            set(&CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32), "RateControlMode");
            set(&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bitrate), "MeanBitRate");
            set(&CODECAPI_AVEncMPVGOPSize, VARIANT::from((fps * s.keyframe_interval_s.max(1)).max(1)), "GOPSize");
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32), "BPictureCount");
        }
    }

    /// Media types + codec API properties (shared by hardware and software paths).
    unsafe fn configure(mft: &IMFTransform, w: u32, h: u32, fps: u32, s: &VideoSettings, early_props: bool) -> Result<()> {
        let bitrate = s.bitrate_kbps.max(100) * 1000;
        if early_props {
            Self::set_props(mft, fps, bitrate, s);
        }
        let out = MFCreateMediaType()?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        out.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
        out.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
        out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        out.SetUINT32(&MF_MT_MPEG2_PROFILE, 100)?; // eAVEncH264VProfile_High
        out.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        out.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        mft.SetOutputType(0, &out, 0).context("SetOutputType")?;

        if !early_props {
            Self::set_props(mft, fps, bitrate, s);
        }

        let inp = MFCreateMediaType()?;
        inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        inp.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
        inp.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
        inp.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        inp.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        inp.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        mft.SetInputType(0, &inp, 0).context("SetInputType")?;
        Ok(())
    }

    /// Whether `submit` can take a frame right now.
    fn can_accept(&self) -> bool {
        !self.hardware || self.need_input > 0
    }

    /// Hardware path: process pending MFT events (need-input / have-output).
    fn pump(&mut self, emit: &mut dyn FnMut(i64, Vec<u8>)) -> Result<()> {
        let Some(ev) = self.events.clone() else { return Ok(()) };
        loop {
            let e = match unsafe { ev.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => e,
                Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(err) => return Err(err.into()),
            };
            let t = unsafe { e.GetType()? };
            if t == METransformNeedInput.0 as u32 {
                self.need_input += 1;
            } else if t == METransformHaveOutput.0 as u32 {
                self.process_output(emit)?;
            } else if t == MEError.0 as u32 {
                let st = unsafe { e.GetStatus() };
                bail!("encoder reported error event: {st:?}");
            }
        }
    }

    fn submit(&mut self, ctx: &ID3D11DeviceContext, tex: &ID3D11Texture2D, pts: i64, emit: &mut dyn FnMut(i64, Vec<u8>)) -> Result<()> {
        unsafe {
            let sample = MFCreateSample()?;
            if self.hardware {
                let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)?;
                let _ = buf.SetCurrentLength(self.w * self.h * 3 / 2);
                sample.AddBuffer(&buf)?;
            } else {
                let st = self.staging.as_ref().ok_or_else(|| anyhow!("no staging texture"))?;
                ctx.CopyResource(st, tex);
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(st, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
                let total = self.w * self.h * 3 / 2;
                let buf = MFCreateMemoryBuffer(total)?;
                let mut dst = std::ptr::null_mut();
                buf.Lock(&mut dst, None, None)?;
                let pitch = m.RowPitch as usize;
                let src = m.pData as *const u8;
                let (w, h) = (self.w as usize, self.h as usize);
                for r in 0..h {
                    std::ptr::copy_nonoverlapping(src.add(r * pitch), dst.add(r * w), w);
                }
                for r in 0..h / 2 {
                    std::ptr::copy_nonoverlapping(src.add((h + r) * pitch), dst.add(w * h + r * w), w);
                }
                buf.Unlock()?;
                ctx.Unmap(st, 0);
                buf.SetCurrentLength(total)?;
                sample.AddBuffer(&buf)?;
            }
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration(self.duration)?;
            self.mft.ProcessInput(0, &sample, 0).context("ProcessInput")?;
            if self.hardware {
                self.need_input -= 1;
            }
        }
        if !self.hardware {
            while self.process_output(emit)? {}
        }
        Ok(())
    }

    /// Returns Ok(true) if an output sample was produced.
    fn process_output(&mut self, emit: &mut dyn FnMut(i64, Vec<u8>)) -> Result<bool> {
        unsafe {
            let pre = if self.provides_samples {
                None
            } else {
                let s = MFCreateSample()?;
                s.AddBuffer(&MFCreateMemoryBuffer(self.out_size)?)?;
                Some(s)
            };
            let mut bufs = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: ManuallyDrop::new(pre), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
            let mut status = 0u32;
            let r = self.mft.ProcessOutput(0, &mut bufs, &mut status);
            let sample = ManuallyDrop::take(&mut bufs[0].pSample);
            let _ev = ManuallyDrop::take(&mut bufs[0].pEvents);
            match r {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let t = self.mft.GetOutputAvailableType(0, 0)?;
                    self.mft.SetOutputType(0, &t, 0)?;
                    return Ok(false);
                }
                Err(e) => return Err(e).context("ProcessOutput"),
            }
            let Some(sample) = sample else { return Ok(false) };
            let pts = sample.GetSampleTime().unwrap_or(0);
            let buf = sample.ConvertToContiguousBuffer()?;
            let mut p = std::ptr::null_mut();
            let mut len = 0u32;
            buf.Lock(&mut p, None, Some(&mut len))?;
            let data = std::slice::from_raw_parts(p, len as usize).to_vec();
            buf.Unlock()?;
            if data.len() < 4 || !(data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1])) {
                log::warn!("video: encoder output is not Annex-B; dropping");
                return Ok(true);
            }
            emit(pts, data);
            Ok(true)
        }
    }

    fn shutdown(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if self.hardware {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            }
            if let Some(a) = self.activate.take() {
                let _ = a.ShutdownObject();
            }
        }
        self.events = None;
    }
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::AudioFormat;
    use parking_lot::Mutex;

    #[derive(Default)]
    struct TestSink {
        packets: Mutex<Vec<Packet>>,
        fmt: Mutex<Option<VideoFormat>>,
    }
    impl PacketSink for TestSink {
        fn push(&self, p: Packet) {
            assert!(self.fmt.lock().is_some(), "packet pushed before format");
            self.packets.lock().push(p);
        }
        fn set_video_format(&self, f: VideoFormat) {
            *self.fmt.lock() = Some(f);
        }
        fn set_audio_format(&self, _f: AudioFormat) {}
    }

    #[test]
    fn nal_split() {
        let d = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9];
        let mut v = Vec::new();
        for_each_nal(&d, |n| v.push(n.to_vec()));
        assert_eq!(v, vec![vec![0x67, 1, 2], vec![0x68, 3], vec![0x65, 9]]);
    }

    /// Records for `secs`, prints stats, writes Annex-B to `target/<name>`. Returns (width, height, packets).
    fn record(settings: VideoSettings, secs: u64, name: &str) -> (u32, u32, usize) {
        let _ = simplelog::SimpleLogger::init(log::LevelFilter::Debug, simplelog::Config::default());
        let sink = Arc::new(TestSink::default());
        let stop = Arc::new(AtomicBool::new(false));
        let fps = settings.fps;
        let h = start(settings, sink.clone(), stop.clone()).unwrap();
        let cpu0 = process_cpu_100ns();
        let t0 = std::time::Instant::now();
        std::thread::sleep(Duration::from_secs(secs));
        let cpu1 = process_cpu_100ns();
        let wall = t0.elapsed().as_secs_f64();
        println!("target: {:?}", current_target());
        stop.store(true, Ordering::Relaxed);
        let t = std::time::Instant::now();
        h.join().unwrap();
        println!("join took {:?}", t.elapsed());
        println!("process CPU: {:.1}% of one core over {wall:.1}s", (cpu1 - cpu0) as f64 / 1e7 / wall * 100.0);

        let pk = sink.packets.lock();
        let fmt = sink.fmt.lock().clone().expect("format never published");
        println!("format: {}x{} @{} sps={} pps={}", fmt.width, fmt.height, fmt.fps, fmt.sps.len(), fmt.pps.len());
        println!("packets: {} (expected ~{}), keyframes: {}", pk.len(), fps as u64 * secs, pk.iter().filter(|p| p.keyframe).count());
        let gaps: Vec<i64> = pk.windows(2).map(|w| w[1].pts - w[0].pts).collect();
        println!("pts span {:.2}s, gap ms min/max: {:.1}/{:.1}", (pk.last().unwrap().pts - pk[0].pts) as f64 / 1e7, *gaps.iter().min().unwrap() as f64 / 1e4, *gaps.iter().max().unwrap() as f64 / 1e4);
        assert!(pk[0].keyframe);
        let mut out = Vec::new();
        for p in pk.iter() {
            out.extend_from_slice(&p.data);
        }
        std::fs::create_dir_all("target").unwrap();
        std::fs::write(format!("target/{name}"), &out).unwrap();
        println!("wrote {} bytes", out.len());
        (fmt.width, fmt.height, pk.len())
    }

    #[test]
    #[ignore]
    fn capture_four_seconds() {
        let settings = VideoSettings { capture: CaptureMode::Monitor, ..VideoSettings::default() };
        let fps = settings.fps;
        let (_, _, n) = record(settings, 4, "video_test.h264");
        assert!(n as u32 >= fps * 3);
    }

    #[test]
    #[ignore]
    fn capture_software_encoder() {
        let settings = VideoSettings { capture: CaptureMode::Monitor, encoder: EncoderChoice::Software, max_width: 1920, ..VideoSettings::default() };
        let fps = settings.fps;
        let (_, _, n) = record(settings, 4, "video_sw_test.h264");
        assert!(n as u32 >= fps * 2);
    }

    #[test]
    #[ignore]
    fn capture_window_notepad() {
        let mut child = std::process::Command::new("notepad.exe").spawn().expect("launch notepad");
        std::thread::sleep(Duration::from_secs(3));
        let settings = VideoSettings { capture: CaptureMode::Window, window: "notepad".into(), ..VideoSettings::default() };
        let fps = settings.fps;
        let r = std::panic::catch_unwind(|| record(settings, 4, "video_win_test.h264"));
        let _ = child.kill();
        let _ = std::process::Command::new("taskkill").args(["/IM", "notepad.exe", "/F"]).output();
        let (_, _, n) = r.unwrap();
        assert!(n as u32 >= fps * 3);
    }

    fn process_cpu_100ns() -> i64 {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        unsafe {
            let _ = GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
        }
        let f = |t: FILETIME| ((t.dwHighDateTime as i64) << 32) | t.dwLowDateTime as i64;
        f(k) + f(u)
    }
}
