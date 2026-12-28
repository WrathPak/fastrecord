//! App controller: owns the replay buffer + capture threads + live config. Thread-safe, shared as `Arc<App>`.

use crate::api::{ClipInfo, Controller};
use crate::buffer::ReplayBuffer;
use crate::config::{Action, Config};
use crate::types::*;
use crate::{audio, mux, video};
use anyhow::{anyhow, Context};
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub running: bool,
    pub buffered_seconds: f64,
    pub max_seconds: u32,
    pub resolution: Option<String>,
    pub fps: Option<u32>,
    pub audio: bool,
    pub clips_saved: u32,
    pub last_clip: Option<String>,
    pub version: String,
    pub target: Option<String>,
}


/// Wraps the buffer so we can remember the formats the encoders announce (for status reporting).
struct Proxy {
    buf: Arc<ReplayBuffer>,
    video: Mutex<Option<(u32, u32, u32)>>,
    audio: AtomicBool,
}

impl PacketSink for Proxy {
    fn push(&self, packet: Packet) {
        self.buf.push(packet);
    }
    fn set_video_format(&self, fmt: VideoFormat) {
        *self.video.lock() = Some((fmt.width, fmt.height, fmt.fps));
        self.buf.set_video_format(fmt);
    }
    fn set_audio_format(&self, fmt: AudioFormat) {
        self.audio.store(true, Ordering::Relaxed);
        self.buf.set_audio_format(fmt);
    }
}

struct Capture {
    buffer: Arc<ReplayBuffer>,
    proxy: Arc<Proxy>,
    stop: Arc<AtomicBool>,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

pub struct App {
    cfg: RwLock<Config>,
    capture: RwLock<Option<Arc<Capture>>>,
    /// Serialises start/stop/reload so they never interleave.
    lifecycle: Mutex<()>,
    /// Held for the duration of a save (serialises saves, implements debounce).
    last_save: Mutex<Option<(Instant, PathBuf)>>,
    last_clip: Mutex<Option<String>>,
    clips_saved: AtomicU32,
}

impl App {
    pub fn new(cfg: Config) -> Self {
        Self {
            cfg: RwLock::new(cfg),
            capture: RwLock::new(None),
            lifecycle: Mutex::new(()),
            last_save: Mutex::new(None),
            last_clip: Mutex::new(None),
            clips_saved: AtomicU32::new(0),
        }
    }

    pub fn config(&self) -> Config {
        self.cfg.read().clone()
    }

    pub fn is_running(&self) -> bool {
        self.capture.read().is_some()
    }

    pub fn start(&self) -> anyhow::Result<()> {
        let _g = self.lifecycle.lock();
        self.start_locked()
    }

    fn start_locked(&self) -> anyhow::Result<()> {
        if self.is_running() {
            return Ok(());
        }
        let cfg = self.cfg.read().clone();
        let buffer = Arc::new(ReplayBuffer::new(cfg.buffer_seconds));
        let proxy = Arc::new(Proxy { buf: buffer.clone(), video: Mutex::new(None), audio: AtomicBool::new(false) });
        let stop = Arc::new(AtomicBool::new(false));
        let sink: Arc<dyn PacketSink> = proxy.clone();

        let vh = video::start(cfg.video.clone(), sink.clone(), stop.clone()).context("starting video capture")?;
        let mut handles = vec![vh];
        if cfg.audio.system_audio {
            match audio::start(cfg.audio.clone(), sink, stop.clone()) {
                Ok(h) => handles.push(h),
                Err(e) => log::warn!("audio capture failed to start, continuing video-only: {e:#}"),
            }
        }
        *self.capture.write() = Some(Arc::new(Capture { buffer, proxy, stop, handles: Mutex::new(handles) }));
        log::info!("replay buffer started ({} s)", cfg.buffer_seconds);
        Ok(())
    }

    pub fn stop(&self) {
        let _g = self.lifecycle.lock();
        self.stop_locked();
    }

    fn stop_locked(&self) {
        let cap = self.capture.write().take();
        if let Some(cap) = cap {
            cap.stop.store(true, Ordering::SeqCst);
            for h in cap.handles.lock().drain(..) {
                let _ = h.join();
            }
            cap.buffer.clear();
            log::info!("replay buffer stopped");
        }
    }

    /// Returns the new running state.
    pub fn toggle(&self) -> anyhow::Result<bool> {
        let _g = self.lifecycle.lock();
        if self.is_running() {
            self.stop_locked();
            Ok(false)
        } else {
            self.start_locked()?;
            Ok(true)
        }
    }

    /// Save a clip, then show the toast and flash the tray dot.
    pub fn save(&self, seconds: Option<u32>) -> anyhow::Result<PathBuf> {
        match self.save_inner(seconds) {
            Ok((path, secs, fresh)) => {
                if fresh {
                    crate::notify::request_flash();
                    if self.cfg.read().notify {
                        crate::notify::clip_saved(&path, secs);
                    }
                }
                Ok(path)
            }
            Err(e) => {
                if self.cfg.read().notify {
                    let reason: String = e.root_cause().to_string().chars().take(120).collect();
                    crate::notify::save_failed(&reason);
                }
                Err(e)
            }
        }
    }

    /// Returns (path, clip seconds, false if this was a debounced repeat).
    fn save_inner(&self, seconds: Option<u32>) -> anyhow::Result<(PathBuf, f64, bool)> {
        let mut last = self.last_save.lock();
        if let Some((t, p)) = last.as_ref() {
            if t.elapsed() < Duration::from_secs(1) {
                return Ok((p.clone(), 0.0, false));
            }
        }
        let cap = self.capture.read().clone().ok_or_else(|| anyhow!("replay buffer is not running"))?;
        let cfg = self.cfg.read().clone();
        let clip = cap
            .buffer
            .snapshot(seconds)
            .ok_or_else(|| anyhow!("nothing buffered yet (no video keyframe)"))?;
        let secs = match (clip.video.first(), clip.video.last()) {
            (Some(f), Some(l)) => (l.pts + l.duration.max(0) - f.pts) as f64 / 10_000_000.0,
            _ => 0.0,
        };
        std::fs::create_dir_all(&cfg.save_dir).with_context(|| format!("creating {}", cfg.save_dir.display()))?;
        let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
        let mut path = cfg.save_dir.join(format!("{}_{}.mp4", cfg.file_prefix, stamp));
        let mut n = 1;
        while path.exists() {
            path = cfg.save_dir.join(format!("{}_{}_{}.mp4", cfg.file_prefix, stamp, n));
            n += 1;
        }
        if let Err(e) = mux::write_mp4(&clip, &path) {
            let _ = std::fs::remove_file(&path);
            return Err(e.context(format!("writing {}", path.display())));
        }
        self.clips_saved.fetch_add(1, Ordering::Relaxed);
        *self.last_clip.lock() = Some(path.display().to_string());
        *last = Some((Instant::now(), path.clone()));
        log::info!("saved clip {}", path.display());
        if cfg.save_sound {
            play_save_sound();
        }
        Ok((path, secs, true))
    }

    pub fn status(&self) -> Status {
        let cfg = self.cfg.read();
        let mut st = Status {
            running: false,
            buffered_seconds: 0.0,
            max_seconds: cfg.buffer_seconds,
            resolution: None,
            fps: None,
            audio: false,
            clips_saved: self.clips_saved.load(Ordering::Relaxed),
            last_clip: self.last_clip.lock().clone(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            target: None,
        };
        if let Some(cap) = self.capture.read().as_ref() {
            st.running = true;
            st.buffered_seconds = (cap.buffer.stats().seconds * 10.0).round() / 10.0;
            if let Some((w, h, f)) = *cap.proxy.video.lock() {
                st.resolution = Some(format!("{w}x{h}"));
                st.fps = Some(f);
            }
            st.audio = cap.proxy.audio.load(Ordering::Relaxed);
            st.target = crate::video::current_target();
        }
        st
    }

    pub fn execute(&self, action: &Action) {
        let r = match action {
            Action::Save { seconds } => self.save(*seconds).map(|_| ()),
            Action::Toggle => self.toggle().map(|_| ()),
            Action::Start => self.start(),
            Action::Stop => {
                self.stop();
                Ok(())
            }
        };
        if let Err(e) = r {
            log::error!("action {action:?} failed: {e:#}");
        }
    }

    /// Re-read the config file; restart capture if capture-relevant settings changed.
    pub fn reload_config(&self) -> anyhow::Result<Config> {
        let new = Config::load_or_create()?;
        let _g = self.lifecycle.lock();
        let key = |c: &Config| serde_json::to_string(&(&c.video, &c.audio, c.buffer_seconds)).unwrap_or_default();
        let changed = key(&new) != key(&self.cfg.read());
        let was_running = self.is_running();
        if changed && was_running {
            self.stop_locked();
        }
        *self.cfg.write() = new.clone();
        if changed && was_running {
            if let Err(e) = self.start_locked() {
                log::error!("restarting capture after config reload failed: {e:#}");
            }
        }
        log::info!("config reloaded (capture restarted: {})", changed && was_running);
        Ok(new)
    }

    pub fn recent_clips(&self, limit: usize) -> Vec<ClipInfo> {
        let dir = self.cfg.read().save_dir.clone();
        let mut v: Vec<(std::time::SystemTime, ClipInfo)> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if !p.extension().map_or(false, |x| x.eq_ignore_ascii_case("mp4")) {
                    return None;
                }
                let md = e.metadata().ok()?;
                let mt = md.modified().ok()?;
                let dt: chrono::DateTime<chrono::Local> = mt.into();
                Some((
                    mt,
                    ClipInfo {
                        name: p.file_name()?.to_string_lossy().into_owned(),
                        size: md.len(),
                        modified: dt.to_rfc3339(),
                    },
                ))
            })
            .collect();
        v.sort_by(|a, b| b.0.cmp(&a.0));
        v.into_iter().take(limit).map(|x| x.1).collect()
    }
}

impl Controller for App {
    fn status(&self) -> Status {
        App::status(self)
    }
    fn save(&self, seconds: Option<u32>) -> anyhow::Result<PathBuf> {
        App::save(self, seconds)
    }
    fn start(&self) -> anyhow::Result<()> {
        App::start(self)
    }
    fn stop(&self) -> anyhow::Result<()> {
        App::stop(self);
        Ok(())
    }
    fn toggle(&self) -> anyhow::Result<bool> {
        App::toggle(self)
    }
    fn clips(&self) -> Vec<ClipInfo> {
        self.recent_clips(20)
    }
    fn api_token(&self) -> String {
        self.cfg.read().api.token.clone()
    }
}

fn play_save_sound() {
    use windows::core::w;
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ALIAS, SND_ASYNC};
    unsafe {
        let _ = PlaySoundW(w!("SystemAsterisk"), None, SND_ALIAS | SND_ASYNC);
    }
}
