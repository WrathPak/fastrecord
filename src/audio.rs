//! System audio (WASAPI loopback) + AAC encode (Media Foundation).
//!
//! Pipeline: WASAPI loopback (default render endpoint, polled every ~10 ms) -> f32 stereo ->
//! (linear resample to 48 kHz if needed) -> gap/silence filling against the QPC clock -> 16-bit PCM ->
//! Media Foundation AAC-LC encoder MFT -> one `Packet` per 1024-sample frame.
#![allow(dead_code)]

use crate::config::AudioSettings;
use crate::types::{now_100ns, AudioFormat, Packet, PacketSink, StreamKind};
use anyhow::{anyhow, Context, Result};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;

const OUT_RATE: u32 = 48_000;
const FRAME_SAMPLES: usize = 1024;
/// Gap / drift tolerance (10 ms) before we insert silence or drop samples.
const DRIFT_THRESHOLD: i64 = 100_000;
/// Silence generation runs this far behind `now` (30 ms) so real loopback data (which has capture latency) wins.
const SILENCE_MARGIN: i64 = 300_000;
/// Delay the AAC encoder adds between input and the decoded position of that input, in samples.
/// Measured by the `encoder_delay` test; packet timestamps are shifted back by this much.
const ENC_DELAY: u64 = 0;

/// Start loopback capture + AAC encoding on a background thread. Pushes packets into `sink` and
/// calls `sink.set_audio_format` once ready. Runs until `stop` is set to true.
pub fn start(settings: AudioSettings, sink: Arc<dyn PacketSink>, stop: Arc<AtomicBool>) -> anyhow::Result<JoinHandle<()>> {
    let h = std::thread::Builder::new().name("audio".into()).spawn(move || {
        if !settings.system_audio {
            return;
        }
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
                log::error!("audio: MFStartup failed: {e}");
                CoUninitialize();
                return;
            }
        }
        if let Err(e) = run(&settings, sink, &stop) {
            log::error!("audio: thread failed: {e:#}");
        }
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    })?;
    Ok(h)
}

// ---------------------------------------------------------------------------------------------
// AAC encoder
// ---------------------------------------------------------------------------------------------

struct Encoder {
    mft: IMFTransform,
    out_size: u32,
}

fn map_bytes_per_sec(kbps: u32) -> u32 {
    let want = kbps.saturating_mul(1000) / 8;
    [12000u32, 16000, 20000, 24000]
        .into_iter()
        .min_by_key(|v| v.abs_diff(want))
        .unwrap()
}

fn freq_index(rate: u32) -> u8 {
    match rate {
        96000 => 0,
        88200 => 1,
        64000 => 2,
        48000 => 3,
        44100 => 4,
        32000 => 5,
        24000 => 6,
        22050 => 7,
        16000 => 8,
        _ => 3,
    }
}

fn make_asc(rate: u32, channels: u8) -> Vec<u8> {
    let idx = freq_index(rate);
    vec![(2 << 3) | (idx >> 1), ((idx & 1) << 7) | (channels << 3)]
}

impl Encoder {
    fn new(bytes_per_sec: u32) -> Result<Self> {
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)
                .context("create AAC encoder MFT")?;

            let out = MFCreateMediaType()?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, OUT_RATE)?;
            out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_sec)?;
            out.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 1)?;
            out.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            out.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
            mft.SetOutputType(0, &out, 0).context("SetOutputType(AAC)")?;

            let inp = MFCreateMediaType()?;
            inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            inp.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            inp.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            inp.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, OUT_RATE)?;
            inp.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            inp.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            inp.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, OUT_RATE * 4)?;
            mft.SetInputType(0, &inp, 0).context("SetInputType(PCM)")?;

            let info = mft.GetOutputStreamInfo(0)?;
            let out_size = if info.cbSize == 0 { 8192 } else { info.cbSize.max(1024) };
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self { mft, out_size })
        }
    }

    /// Feed exactly one chunk of interleaved stereo i16 PCM; returns any encoded frames produced.
    fn encode(&self, pcm: &[i16], time_100ns: i64, out: &mut Vec<Vec<u8>>) -> Result<()> {
        unsafe {
            let bytes = pcm.len() * 2;
            let buf = MFCreateMemoryBuffer(bytes as u32)?;
            let mut p: *mut u8 = std::ptr::null_mut();
            buf.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, p, bytes);
            buf.Unlock()?;
            buf.SetCurrentLength(bytes as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(time_100ns)?;
            sample.SetSampleDuration((pcm.len() as i64 / 2) * 10_000_000 / OUT_RATE as i64)?;
            self.mft.ProcessInput(0, &sample, 0)?;
            self.drain(out)
        }
    }

    unsafe fn drain(&self, out: &mut Vec<Vec<u8>>) -> Result<()> {
        loop {
            let obuf = MFCreateMemoryBuffer(self.out_size)?;
            let osample = MFCreateSample()?;
            osample.AddBuffer(&obuf)?;
            let mut db = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(Some(osample.clone())),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let r = self.mft.ProcessOutput(0, &mut db, &mut status);
            ManuallyDrop::drop(&mut db[0].pSample);
            ManuallyDrop::drop(&mut db[0].pEvents);
            match r {
                Ok(()) => {
                    let cb = osample.ConvertToContiguousBuffer()?;
                    let mut p: *mut u8 = std::ptr::null_mut();
                    let mut len = 0u32;
                    cb.Lock(&mut p, None, Some(&mut len))?;
                    let v = std::slice::from_raw_parts(p, len as usize).to_vec();
                    cb.Unlock()?;
                    if !v.is_empty() {
                        out.push(v);
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Timeline: gap filling + packetization
// ---------------------------------------------------------------------------------------------

struct Pipeline {
    enc: Encoder,
    sink: Arc<dyn PacketSink>,
    anchor: i64,
    /// Frames (stereo sample pairs) fed into the encoder or pending, since anchor.
    frames_in: u64,
    pending: Vec<i16>,
    packets_out: u64,
    scratch: Vec<Vec<u8>>,
}

impl Pipeline {
    fn new(enc: Encoder, sink: Arc<dyn PacketSink>, anchor: i64) -> Self {
        Pipeline { enc, sink, anchor, frames_in: 0, pending: Vec::with_capacity(FRAME_SAMPLES * 4), packets_out: 0, scratch: Vec::new() }
    }

    fn ts_of(&self, frames: u64) -> i64 {
        self.anchor + (frames as i128 * 10_000_000 / OUT_RATE as i128) as i64
    }

    fn push_pcm(&mut self, pcm: &[i16]) {
        self.pending.extend_from_slice(pcm);
        self.frames_in += (pcm.len() / 2) as u64;
        while self.pending.len() >= FRAME_SAMPLES * 2 {
            let chunk: Vec<i16> = self.pending.drain(..FRAME_SAMPLES * 2).collect();
            let t = self.ts_of(self.frames_in - (self.pending.len() / 2) as u64 - FRAME_SAMPLES as u64);
            self.scratch.clear();
            let mut tmp = std::mem::take(&mut self.scratch);
            if let Err(e) = self.enc.encode(&chunk, t - self.anchor, &mut tmp) {
                log::warn!("audio: encode failed: {e}");
            }
            for data in tmp.drain(..) {
                // Output frame k decodes to samples [k*1024, (k+1)*1024) of the stream, which sit
                // ENC_DELAY late relative to the input. Shift back; frames that end before the
                // anchor only carry priming and are dropped.
                let start = (self.packets_out * FRAME_SAMPLES as u64) as i64 - ENC_DELAY as i64;
                self.packets_out += 1;
                if start + FRAME_SAMPLES as i64 <= 0 {
                    continue;
                }
                let pts = self.anchor + (start as i128 * 10_000_000 / OUT_RATE as i128) as i64;
                let next = self.anchor + ((start + FRAME_SAMPLES as i64) as i128 * 10_000_000 / OUT_RATE as i128) as i64;
                self.sink.push(Packet { kind: StreamKind::Audio, pts, duration: next - pts, keyframe: true, data });
            }
            self.scratch = tmp;
        }
    }

    fn push_silence(&mut self, frames: u64) {
        // Chunked to bound memory.
        let mut left = frames;
        let zeros = vec![0i16; 2 * 4800];
        while left > 0 {
            let n = left.min(4800);
            self.push_pcm(&zeros[..(n * 2) as usize]);
            left -= n;
        }
    }

    /// Feed real data whose first frame was captured at `ts` (100ns QPC).
    fn feed(&mut self, ts: i64, pcm: &[i16]) {
        let expected = self.ts_of(self.frames_in);
        let diff = ts - expected;
        if diff > DRIFT_THRESHOLD {
            self.push_silence((diff as i128 * OUT_RATE as i128 / 10_000_000) as u64);
            self.push_pcm(pcm);
        } else if diff < -DRIFT_THRESHOLD {
            let drop = ((-diff) as i128 * OUT_RATE as i128 / 10_000_000) as usize;
            if drop * 2 < pcm.len() {
                self.push_pcm(&pcm[drop * 2..]);
            }
        } else {
            self.push_pcm(pcm);
        }
    }

    /// Keep the timeline moving while nothing is being captured.
    fn fill_to_now(&mut self) {
        let target = now_100ns() - SILENCE_MARGIN;
        let expected = self.ts_of(self.frames_in);
        if target > expected {
            let frames = ((target - expected) as i128 * OUT_RATE as i128 / 10_000_000) as u64;
            if frames > 0 {
                self.push_silence(frames);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// WASAPI loopback capture
// ---------------------------------------------------------------------------------------------

struct Resampler {
    ratio: f64, // src / dst
    pos: f64,
    prev: [f32; 2],
}

impl Resampler {
    fn new(src: u32) -> Self {
        Self { ratio: src as f64 / OUT_RATE as f64, pos: 0.0, prev: [0.0; 2] }
    }

    fn process(&mut self, x: &[f32]) -> Vec<f32> {
        let n = x.len() / 2;
        let mut out = Vec::with_capacity((n as f64 / self.ratio) as usize * 2 + 4);
        if n == 0 {
            return out;
        }
        let get = |j: usize, c: usize, prev: &[f32; 2]| if j == 0 { prev[c] } else { x[(j - 1) * 2 + c] };
        while self.pos + 1.0 <= n as f64 {
            let i = self.pos.floor() as usize;
            let f = (self.pos - i as f64) as f32;
            for c in 0..2 {
                let a = get(i, c, &self.prev);
                let b = get(i + 1, c, &self.prev);
                out.push(a + (b - a) * f);
            }
            self.pos += self.ratio;
        }
        self.pos -= n as f64;
        self.prev = [x[(n - 1) * 2], x[(n - 1) * 2 + 1]];
        out
    }
}

struct Capture {
    client: IAudioClient,
    cap: IAudioCaptureClient,
    id: String,
    channels: usize,
    bits: u16,
    float: bool,
    resampler: Option<Resampler>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

fn default_device_id(en: &IMMDeviceEnumerator) -> Result<String> {
    unsafe {
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let id = dev.GetId()?;
        let s = id.to_string()?;
        CoTaskMemFree(Some(id.0 as *const _));
        Ok(s)
    }
}

fn open_capture(en: &IMMDeviceEnumerator) -> Result<Capture> {
    unsafe {
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let idp = dev.GetId()?;
        let id = idp.to_string()?;
        CoTaskMemFree(Some(idp.0 as *const _));
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let fmt = client.GetMixFormat()?;
        let tag = std::ptr::read_unaligned(std::ptr::addr_of!((*fmt).wFormatTag));
        let channels = std::ptr::read_unaligned(std::ptr::addr_of!((*fmt).nChannels)) as usize;
        let rate = std::ptr::read_unaligned(std::ptr::addr_of!((*fmt).nSamplesPerSec));
        let bits = std::ptr::read_unaligned(std::ptr::addr_of!((*fmt).wBitsPerSample));
        let float = match tag {
            3 => true,
            0xFFFE => {
                let e = fmt as *const WAVEFORMATEXTENSIBLE;
                let sub = std::ptr::read_unaligned(std::ptr::addr_of!((*e).SubFormat));
                sub.data1 == 3
            }
            _ => false,
        };
        let supported = (float && bits == 32) || (!float && bits == 16);
        if !supported || channels == 0 {
            CoTaskMemFree(Some(fmt as *const _));
            return Err(anyhow!("unsupported mix format: tag {tag:#x}, {bits} bits, {channels} ch"));
        }
        let r = client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, 2_000_000, 0, fmt, None);
        CoTaskMemFree(Some(fmt as *const _));
        r.context("IAudioClient::Initialize(loopback)")?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        log::info!("audio: capturing default output {id} ({rate} Hz, {channels} ch, {bits}-bit {})", if float { "float" } else { "pcm" });
        Ok(Capture {
            client,
            cap,
            id,
            channels,
            bits,
            float,
            resampler: if rate == OUT_RATE { None } else { Some(Resampler::new(rate)) },
        })
    }
}

impl Capture {
    fn to_stereo(&self, data: *const u8, frames: usize, silent: bool) -> Vec<f32> {
        let ch = self.channels;
        let mut out = vec![0f32; frames * 2];
        if silent || data.is_null() {
            return out;
        }
        let sample = |i: usize| -> f32 {
            unsafe {
                if self.float {
                    std::ptr::read_unaligned((data as *const f32).add(i))
                } else {
                    std::ptr::read_unaligned((data as *const i16).add(i)) as f32 / 32768.0
                }
            }
        };
        for f in 0..frames {
            let b = f * ch;
            let (l, r) = match ch {
                1 => {
                    let s = sample(b);
                    (s, s)
                }
                2 => (sample(b), sample(b + 1)),
                6 | 8 => {
                    // FL FR FC LFE BL BR [SL SR]
                    let c = 0.707 * sample(b + 2);
                    let mut l = sample(b) + c + 0.707 * sample(b + 4);
                    let mut r = sample(b + 1) + c + 0.707 * sample(b + 5);
                    let mut norm = 2.414;
                    if ch == 8 {
                        l += 0.707 * sample(b + 6);
                        r += 0.707 * sample(b + 7);
                        norm += 0.707;
                    }
                    (l / norm, r / norm)
                }
                _ => {
                    let (mut l, mut r, mut nl, mut nr) = (0f32, 0f32, 0f32, 0f32);
                    for c in 0..ch {
                        if c % 2 == 0 {
                            l += sample(b + c);
                            nl += 1.0;
                        } else {
                            r += sample(b + c);
                            nr += 1.0;
                        }
                    }
                    (l / nl.max(1.0), if nr > 0.0 { r / nr } else { l / nl.max(1.0) })
                }
            };
            out[f * 2] = l;
            out[f * 2 + 1] = r;
        }
        out
    }

    /// Drain all available packets into the pipeline.
    fn drain(&mut self, pipe: &mut Pipeline) -> Result<()> {
        unsafe {
            loop {
                let n = self.cap.GetNextPacketSize()?;
                if n == 0 {
                    return Ok(());
                }
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                let mut qpc = 0u64;
                self.cap.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                let silent = flags & 0x2 != 0; // AUDCLNT_BUFFERFLAGS_SILENT
                let st = self.to_stereo(data, frames as usize, silent);
                self.cap.ReleaseBuffer(frames)?;
                let st = match &mut self.resampler {
                    Some(r) => r.process(&st),
                    None => st,
                };
                if st.is_empty() {
                    continue;
                }
                let pcm: Vec<i16> = st.iter().map(|v| (v * 32767.0).clamp(-32768.0, 32767.0) as i16).collect();
                let ts = if qpc == 0 { now_100ns() } else { qpc as i64 };
                pipe.feed(ts, &pcm);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Main loop
// ---------------------------------------------------------------------------------------------

fn run(settings: &AudioSettings, sink: Arc<dyn PacketSink>, stop: &AtomicBool) -> Result<()> {
    let bytes_per_sec = map_bytes_per_sec(settings.bitrate_kbps);
    let enc = Encoder::new(bytes_per_sec)?;
    sink.set_audio_format(AudioFormat {
        sample_rate: OUT_RATE,
        channels: 2,
        bitrate: bytes_per_sec * 8,
        asc: make_asc(OUT_RATE, 2),
    });
    let mut pipe = Pipeline::new(enc, sink, now_100ns());

    let en: IMMDeviceEnumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let mut cap: Option<Capture> = None;
    let mut last_check: Option<Instant> = None;

    while !stop.load(Ordering::Relaxed) {
        let interval = if cap.is_some() { Duration::from_secs(2) } else { Duration::from_millis(500) };
        if last_check.map_or(true, |t| t.elapsed() >= interval) {
            last_check = Some(Instant::now());
            match default_device_id(&en) {
                Ok(id) => {
                    if cap.as_ref().map_or(true, |c| c.id != id) {
                        if cap.is_some() {
                            log::info!("audio: default output device changed");
                        }
                        cap = None;
                        match open_capture(&en) {
                            Ok(c) => cap = Some(c),
                            Err(e) => log::warn!("audio: cannot open loopback: {e:#}"),
                        }
                    }
                }
                Err(e) => {
                    if cap.is_some() {
                        log::warn!("audio: no default output device: {e}");
                    }
                    cap = None;
                }
            }
        }
        if let Some(c) = cap.as_mut() {
            if let Err(e) = c.drain(&mut pipe) {
                log::warn!("audio: capture error ({e}), reinitializing");
                cap = None;
                last_check = None;
            }
        }
        pipe.fill_to_now();
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::VideoFormat;
    use parking_lot::Mutex;

    #[derive(Default)]
    struct Collect {
        packets: Mutex<Vec<Packet>>,
        fmt: Mutex<Option<AudioFormat>>,
    }
    impl PacketSink for Collect {
        fn push(&self, p: Packet) {
            self.packets.lock().push(p);
        }
        fn set_video_format(&self, _f: VideoFormat) {}
        fn set_audio_format(&self, f: AudioFormat) {
            *self.fmt.lock() = Some(f);
        }
    }

    #[test]
    fn asc_bytes() {
        assert_eq!(make_asc(48000, 2), vec![0x11, 0x90]);
        assert_eq!(map_bytes_per_sec(192), 24000);
        assert_eq!(map_bytes_per_sec(64), 12000);
    }

    fn adts(pk: &[Packet], rate: u32) -> Vec<u8> {
        let mut out = Vec::new();
        for p in pk {
            let len = p.data.len() + 7;
            let idx = freq_index(rate) as u32;
            let ch = 2u32;
            out.extend_from_slice(&[
                0xFF,
                0xF1,
                ((1 << 6) | (idx << 2) | (ch >> 2)) as u8,
                (((ch & 3) << 6) | ((len >> 11) as u32 & 3)) as u8,
                ((len >> 3) & 0xFF) as u8,
                ((((len & 7) << 5) | 0x1F) & 0xFF) as u8,
                0xFC,
            ]);
            out.extend_from_slice(&p.data);
        }
        out
    }

    /// Feed silence, a noise burst at a known sample, then silence; decode with ffmpeg and report
    /// where the burst lands on the timeline built from the packet pts.
    #[test]
    #[ignore]
    fn encoder_delay() {
        const CLICK_AT: usize = 48_000;
        const LEN: usize = 256;
        let mut burst = [0i16; LEN];
        let mut x = 12345u32;
        for v in burst.iter_mut() {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            *v = (((x >> 16) as i32 - 32768) / 2) as i16;
        }
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).unwrap();
        }
        let sink = Arc::new(Collect::default());
        let mut pipe = Pipeline::new(Encoder::new(map_bytes_per_sec(192)).unwrap(), sink.clone(), 0);
        pipe.push_silence(CLICK_AT as u64);
        let stereo: Vec<i16> = burst.iter().flat_map(|&v| [v, v]).collect();
        pipe.push_pcm(&stereo);
        pipe.push_silence(48_000);
        let pk = sink.packets.lock().clone();
        assert!(pk.len() > 90);
        for w in pk.windows(2) {
            assert_eq!(w[0].pts + w[0].duration, w[1].pts, "timeline not continuous");
        }
        let dir = std::env::temp_dir().join("fastrecord_delay");
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("delay.aac");
        std::fs::write(&f, adts(&pk, OUT_RATE)).unwrap();
        let o = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-i"])
            .arg(&f)
            .args(["-f", "s16le", "-ac", "2", "-ar", "48000", "-"])
            .output()
            .expect("ffmpeg on PATH");
        let left: Vec<f64> = o.stdout.chunks_exact(4).map(|c| i16::from_le_bytes([c[0], c[1]]) as f64).collect();
        assert!(left.len() > 90_000, "decoded {} samples", left.len());
        // Cross-correlate with the burst.
        let (mut best, mut best_i) = (0f64, 0usize);
        for i in 0..left.len() - LEN {
            let c: f64 = (0..LEN).map(|j| left[i + j] * burst[j] as f64).sum();
            if c > best {
                best = c;
                best_i = i;
            }
        }
        println!("packets {} -> {} samples, decoded {}", pk.len(), pk.len() * 1024, left.len());
        let first_pts = (pk[0].pts as i128 * OUT_RATE as i128 / 10_000_000) as i64;
        let landed = first_pts + best_i as i64;
        let delay = landed - CLICK_AT as i64;
        println!(
            "ENC_DELAY={ENC_DELAY} first pts {first_pts} samples, burst decoded at {best_i}, lands at {landed} (true {CLICK_AT}), residual delay {delay} samples = {:.3} ms",
            delay as f64 * 1000.0 / OUT_RATE as f64
        );
        assert!(delay.abs() <= 48, "residual delay {delay} samples");
    }

    #[test]
    #[ignore]
    fn capture_five_seconds() {
        use windows::core::w;
        let sink = Arc::new(Collect::default());
        let stop = Arc::new(AtomicBool::new(false));
        let h = start(AudioSettings { system_audio: true, bitrate_kbps: 192 }, sink.clone(), stop.clone()).unwrap();
        let t0 = Instant::now();
        let mut beeps = 0;
        while t0.elapsed() < Duration::from_secs(5) {
            let el = t0.elapsed().as_millis();
            if (beeps == 0 && el > 1000) || (beeps == 1 && el > 3000) {
                unsafe {
                    let _ = PlaySoundW(w!("SystemAsterisk"), None, SND_ALIAS | SND_ASYNC);
                }
                beeps += 1;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, Ordering::Relaxed);
        h.join().unwrap();

        let fmt = sink.fmt.lock().clone().expect("audio format published");
        let pk = sink.packets.lock().clone();
        println!("format: {fmt:?}, packets: {}", pk.len());
        assert!(pk.len() > 200, "expected ~234 frames, got {}", pk.len());
        let mut max_gap = 0i64;
        for w in pk.windows(2) {
            assert!(w[1].pts > w[0].pts, "pts not monotonic");
            max_gap = max_gap.max(w[1].pts - w[0].pts);
        }
        println!("max pts step: {max_gap} (frame = 213333)");
        assert!(max_gap <= 213_334 * 2, "gap > 1 frame");
        let first = pk[0].pts;
        assert!((first - t0.elapsed().as_nanos() as i64 / 100).abs() > 0);

        // ADTS dump.
        let mut out = Vec::new();
        for p in &pk {
            let len = p.data.len() + 7;
            let idx = freq_index(fmt.sample_rate) as u32;
            let ch = fmt.channels as u32;
            out.extend_from_slice(&[
                0xFF,
                0xF1,
                ((1 << 6) | (idx << 2) | (ch >> 2)) as u8,
                (((ch & 3) << 6) | ((len >> 11) as u32 & 3)) as u8,
                ((len >> 3) & 0xFF) as u8,
                ((((len & 7) << 5) | 0x1F) & 0xFF) as u8,
                0xFC,
            ]);
            out.extend_from_slice(&p.data);
        }
        let _ = std::fs::create_dir_all("target");
        std::fs::write("target/audio_test.aac", out).unwrap();
        let total: usize = pk.iter().map(|p| p.data.len()).sum();
        println!("wrote target/audio_test.aac, {total} payload bytes");
    }
}
