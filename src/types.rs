//! Types shared between the capture, buffer and mux modules.
//!
//! Timestamps everywhere are in **100-nanosecond units on the QueryPerformanceCounter clock**
//! (same clock as Windows.Graphics.Capture `SystemRelativeTime` and the QPC position returned by
//! WASAPI `IAudioCaptureClient::GetBuffer`). Use [`now_100ns`] to read it. Because video and audio
//! share this clock, A/V sync is just "subtract the clip start time".

use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    Video,
    Audio,
}

/// One encoded unit.
/// * Video: one H.264 access unit in **Annex-B** form (start codes), exactly as the encoder emits it.
///   Keyframes (IDR) must have `keyframe = true`. SPS/PPS may or may not be repeated in-band.
/// * Audio: one raw AAC-LC frame (**no ADTS header**), normally 1024 samples.
#[derive(Debug, Clone)]
pub struct Packet {
    pub kind: StreamKind,
    /// Presentation time, 100ns QPC units (absolute, not relative to anything).
    pub pts: i64,
    /// Duration in 100ns units (best effort; muxer may recompute from next pts).
    pub duration: i64,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

/// Published by the video module once the encoder is configured (and again if it restarts,
/// e.g. after a resolution change; the buffer clears itself when the format changes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// SPS NAL unit payload WITHOUT start code (first byte is the NAL header 0x67 / 0x27).
    pub sps: Vec<u8>,
    /// PPS NAL unit payload WITHOUT start code (first byte 0x68 / 0x28).
    pub pps: Vec<u8>,
}

/// Published by the audio module once the AAC encoder is configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub bitrate: u32,
    /// AudioSpecificConfig bytes (usually 2 bytes for AAC-LC).
    pub asc: Vec<u8>,
}

/// What the buffer hands to the muxer when a clip is saved.
#[derive(Debug, Clone)]
pub struct Clip {
    pub video_format: VideoFormat,
    pub audio_format: Option<AudioFormat>,
    /// Video packets in decode order, first one is a keyframe.
    pub video: Vec<Packet>,
    /// Audio packets in pts order, starting at or after the first video packet's pts.
    pub audio: Vec<Packet>,
}

/// Where encoders push packets. Implemented by `buffer::ReplayBuffer`.
pub trait PacketSink: Send + Sync {
    fn push(&self, packet: Packet);
    fn set_video_format(&self, fmt: VideoFormat);
    fn set_audio_format(&self, fmt: AudioFormat);
}

/// Current QPC time in 100ns units.
pub fn now_100ns() -> i64 {
    let mut c = 0i64;
    let mut f = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
        let _ = QueryPerformanceFrequency(&mut f);
    }
    if f == 0 {
        return 0;
    }
    ((c as i128 * 10_000_000i128) / f as i128) as i64
}
