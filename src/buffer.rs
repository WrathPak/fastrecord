//! RAM ring buffer of encoded packets.
//!
//! Two deques (video, audio) behind one `parking_lot::Mutex`. Packet payloads are stored as
//! `Arc<[u8]>` so `snapshot` only clones pointers while holding the lock; the (large) byte copies
//! into the `Clip` happen after the lock is released.
#![allow(dead_code)]

use crate::types::*;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;

/// Audio kept this far before the first retained video packet (100ns units).
const AUDIO_MARGIN: i64 = 500_000; // 50 ms
/// Extra audio history allowed when video is stalled / absent (100ns units).
const AUDIO_SLACK: i64 = 100_000_000; // 10 s
const SEC: i64 = 10_000_000;

pub struct BufferStats {
    pub video_packets: usize,
    pub audio_packets: usize,
    pub bytes: usize,
    /// Seconds of video currently held.
    pub seconds: f64,
}

#[derive(Clone)]
struct Stored {
    pts: i64,
    duration: i64,
    keyframe: bool,
    data: Arc<[u8]>,
}

impl Stored {
    fn to_packet(&self, kind: StreamKind) -> Packet {
        Packet {
            kind,
            pts: self.pts,
            duration: self.duration,
            keyframe: self.keyframe,
            data: self.data.to_vec(),
        }
    }
}

struct Inner {
    max: i64,
    vfmt: Option<VideoFormat>,
    afmt: Option<AudioFormat>,
    video: VecDeque<Stored>,
    audio: VecDeque<Stored>,
    /// Absolute sequence numbers (see `video_base`) of the keyframes currently in `video`.
    keyframes: VecDeque<u64>,
    /// Sequence number of `video[0]`.
    video_base: u64,
    bytes: usize,
}

impl Inner {
    fn clear_all(&mut self) {
        self.video.clear();
        self.audio.clear();
        self.keyframes.clear();
        self.video_base = 0;
        self.bytes = 0;
    }

    fn clear_audio(&mut self) {
        for p in self.audio.drain(..) {
            self.bytes -= p.data.len();
        }
    }

    fn trim_video(&mut self) {
        let Some(newest) = self.video.back().map(|p| p.pts) else {
            return;
        };
        let cutoff = newest - self.max;
        // Drop whole GOPs: while the *second* keyframe is already at/before the cutoff, the first
        // GOP is entirely outside the window.
        while self.keyframes.len() >= 2 {
            let k1 = self.keyframes[1];
            let idx = (k1 - self.video_base) as usize;
            if self.video[idx].pts > cutoff {
                break;
            }
            for _ in 0..idx {
                if let Some(p) = self.video.pop_front() {
                    self.bytes -= p.data.len();
                }
            }
            self.video_base = k1;
            self.keyframes.pop_front();
        }
        self.trim_audio();
    }

    fn trim_audio(&mut self) {
        let Some(newest) = self.audio.back().map(|p| p.pts) else {
            return;
        };
        let mut cut = match self.video.front() {
            Some(v) => v.pts - AUDIO_MARGIN,
            None => newest - self.max,
        };
        cut = cut.max(newest - self.max - AUDIO_SLACK);
        while let Some(f) = self.audio.front() {
            if f.pts >= cut {
                break;
            }
            self.bytes -= f.data.len();
            self.audio.pop_front();
        }
    }
}

pub struct ReplayBuffer {
    inner: Mutex<Inner>,
}

impl ReplayBuffer {
    /// `max_seconds`: history to keep (trim older packets, always keeping the buffer starting on a video keyframe).
    pub fn new(max_seconds: u32) -> Self {
        ReplayBuffer {
            inner: Mutex::new(Inner {
                max: max_seconds as i64 * SEC,
                vfmt: None,
                afmt: None,
                video: VecDeque::new(),
                audio: VecDeque::new(),
                keyframes: VecDeque::new(),
                video_base: 0,
                bytes: 0,
            }),
        }
    }

    /// Copy out the last `seconds` (None = everything) as a Clip, starting on a video keyframe.
    /// Returns None if no video format / no keyframe yet.
    pub fn snapshot(&self, seconds: Option<u32>) -> Option<Clip> {
        let (vfmt, afmt, video, audio) = {
            let g = self.inner.lock();
            let vfmt = g.vfmt.clone()?;
            if g.keyframes.is_empty() {
                return None;
            }
            let newest = g.video.back()?.pts;
            let start_idx = match seconds {
                None => 0,
                Some(s) => {
                    let cutoff = newest - s as i64 * SEC;
                    let mut start = g.keyframes[0];
                    for &k in g.keyframes.iter().rev() {
                        if g.video[(k - g.video_base) as usize].pts <= cutoff {
                            start = k;
                            break;
                        }
                    }
                    (start - g.video_base) as usize
                }
            };
            let first_pts = g.video[start_idx].pts;
            let last = g.video.back().unwrap();
            let end_pts = last.pts + last.duration.max(0);
            let video: Vec<Stored> = g.video.iter().skip(start_idx).cloned().collect();
            let a0 = g.audio.partition_point(|p| p.pts < first_pts);
            let audio: Vec<Stored> = if g.afmt.is_some() {
                g.audio
                    .iter()
                    .skip(a0)
                    .take_while(|p| p.pts < end_pts)
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            (vfmt, g.afmt.clone(), video, audio)
        };
        // Lock released: do the big copies now.
        let audio_format = if audio.is_empty() { None } else { afmt };
        Some(Clip {
            video_format: vfmt,
            audio_format,
            video: video.iter().map(|p| p.to_packet(StreamKind::Video)).collect(),
            audio: audio.iter().map(|p| p.to_packet(StreamKind::Audio)).collect(),
        })
    }

    pub fn clear(&self) {
        self.inner.lock().clear_all();
    }

    pub fn stats(&self) -> BufferStats {
        let g = self.inner.lock();
        let seconds = match (g.video.front(), g.video.back()) {
            (Some(f), Some(l)) => (l.pts + l.duration.max(0) - f.pts) as f64 / SEC as f64,
            _ => 0.0,
        };
        BufferStats {
            video_packets: g.video.len(),
            audio_packets: g.audio.len(),
            bytes: g.bytes,
            seconds,
        }
    }
}

impl PacketSink for ReplayBuffer {
    fn push(&self, packet: Packet) {
        // Copy into an Arc before taking the lock.
        let stored = Stored {
            pts: packet.pts,
            duration: packet.duration,
            keyframe: packet.keyframe,
            data: Arc::from(packet.data),
        };
        let mut g = self.inner.lock();
        match packet.kind {
            StreamKind::Video => {
                if g.video.is_empty() && !stored.keyframe {
                    return; // must start on a keyframe
                }
                g.bytes += stored.data.len();
                if stored.keyframe {
                    let seq = g.video_base + g.video.len() as u64;
                    g.keyframes.push_back(seq);
                }
                g.video.push_back(stored);
                g.trim_video();
            }
            StreamKind::Audio => {
                g.bytes += stored.data.len();
                g.audio.push_back(stored);
                g.trim_audio();
            }
        }
    }

    fn set_video_format(&self, fmt: VideoFormat) {
        let mut g = self.inner.lock();
        if let Some(cur) = &g.vfmt {
            if *cur != fmt {
                // Timeline restarts: nothing old is usable.
                g.clear_all();
            }
        }
        g.vfmt = Some(fmt);
    }

    fn set_audio_format(&self, fmt: AudioFormat) {
        let mut g = self.inner.lock();
        if let Some(cur) = &g.afmt {
            if *cur != fmt {
                g.clear_audio();
            }
        }
        g.afmt = Some(fmt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vfmt() -> VideoFormat {
        VideoFormat { width: 1280, height: 720, fps: 10, sps: vec![0x67, 0x64, 0, 0x1f], pps: vec![0x68, 0xee] }
    }
    fn afmt() -> AudioFormat {
        AudioFormat { sample_rate: 48000, channels: 2, bitrate: 192000, asc: vec![0x11, 0x90] }
    }
    fn vp(i: i64, kf: bool) -> Packet {
        Packet { kind: StreamKind::Video, pts: i * SEC / 10, duration: SEC / 10, keyframe: kf, data: vec![1; 100] }
    }
    fn ap(pts: i64) -> Packet {
        Packet { kind: StreamKind::Audio, pts, duration: 213_333, keyframe: true, data: vec![2; 10] }
    }
    /// 10 fps video, keyframe every 10 frames (1 s); audio every ~21.3 ms.
    fn fill(buf: &ReplayBuffer, seconds: i64) {
        buf.set_video_format(vfmt());
        buf.set_audio_format(afmt());
        let n = seconds * 10;
        let mut a = 0i64;
        for i in 0..n {
            buf.push(vp(i, i % 10 == 0));
            while a <= i * SEC / 10 + SEC / 10 {
                buf.push(ap(a));
                a += 213_333;
            }
        }
    }

    #[test]
    fn trimming_keeps_keyframe_start() {
        let buf = ReplayBuffer::new(5);
        fill(&buf, 30);
        let g = buf.inner.lock();
        assert!(g.video.front().unwrap().keyframe);
        let span = g.video.back().unwrap().pts - g.video.front().unwrap().pts;
        assert!(span >= 5 * SEC - SEC / 10, "span {span}");
        assert!(span <= 6 * SEC, "span {span}");
        let vstart = g.video.front().unwrap().pts;
        assert!(g.audio.front().unwrap().pts >= vstart - AUDIO_MARGIN);
        assert_eq!(g.keyframes.len() as i64, g.video.iter().filter(|p| p.keyframe).count() as i64);
        drop(g);
        let s = buf.stats();
        assert!(s.seconds >= 5.0 && s.seconds <= 6.1);
        assert_eq!(s.bytes, s.video_packets * 100 + s.audio_packets * 10);
    }

    #[test]
    fn snapshot_window() {
        let buf = ReplayBuffer::new(60);
        fill(&buf, 20);
        let clip = buf.snapshot(Some(5)).unwrap();
        // newest pts = 19.9 s, cutoff 14.9 s -> last keyframe at 14.0 s
        assert_eq!(clip.video[0].pts, 14 * SEC);
        assert!(clip.video[0].keyframe);
        assert_eq!(clip.video.len(), 60);
        assert!(clip.audio[0].pts >= 14 * SEC);
        assert!(clip.audio.last().unwrap().pts < 20 * SEC);
        assert!(clip.audio_format.is_some());
        let all = buf.snapshot(None).unwrap();
        assert_eq!(all.video[0].pts, 0);
        assert_eq!(all.video.len(), 200);
        // window larger than history -> first keyframe
        let big = buf.snapshot(Some(1000)).unwrap();
        assert_eq!(big.video.len(), 200);
    }

    #[test]
    fn snapshot_none_without_format_or_keyframe() {
        let buf = ReplayBuffer::new(10);
        assert!(buf.snapshot(None).is_none());
        buf.push(vp(0, false)); // dropped: not a keyframe
        buf.set_video_format(vfmt());
        assert!(buf.snapshot(None).is_none());
        assert_eq!(buf.stats().video_packets, 0);
        buf.push(vp(1, true));
        assert!(buf.snapshot(None).is_some());
    }

    #[test]
    fn format_change_clears() {
        let buf = ReplayBuffer::new(10);
        fill(&buf, 3);
        buf.set_video_format(vfmt()); // same: keeps
        buf.set_audio_format(afmt());
        assert!(buf.stats().video_packets > 0);
        let a = buf.stats().audio_packets;
        assert!(a > 0);
        let mut f2 = afmt();
        f2.sample_rate = 44100;
        buf.set_audio_format(f2);
        let s = buf.stats();
        assert_eq!(s.audio_packets, 0);
        assert!(s.video_packets > 0);
        let mut v2 = vfmt();
        v2.width = 1920;
        buf.set_video_format(v2);
        let s = buf.stats();
        assert_eq!((s.video_packets, s.audio_packets, s.bytes), (0, 0, 0));
    }
}
