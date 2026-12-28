//! MP4 writer for a Clip.
//!
//! Hand-rolled ISO-BMFF writer: `ftyp`, `moov` (faststart), then one `mdat` with audio/video
//! chunks interleaved in ~0.5 s slices. H.264 is converted from Annex-B to 4-byte length-prefixed
//! NALs on the fly (AUD / SPS / PPS / filler NALs dropped; parameter sets live in `avcC`).
//! Video has no B-frames, so dts == pts and there is no `ctts`.
//! The audio start offset is expressed with an `elst` empty edit.
#![allow(dead_code)]

use crate::types::{AudioFormat, Clip, Packet, VideoFormat};
use anyhow::{bail, Context, Result};
use std::io::{BufWriter, Write};
use std::path::Path;

const MOVIE_TS: u32 = 90_000;
const VIDEO_TS: u32 = 90_000;
const AAC_FRAME: i64 = 1024;
/// Jitter (in audio samples) tolerated before the audio timeline is re-synced to the pts.
const AUDIO_TOLERANCE: i64 = 512;
/// Interleave granularity, 100ns units.
const CHUNK_TARGET: i128 = 5_000_000;

/// Write `clip` to an .mp4 at `path` (H.264 video track + optional AAC track), no re-encoding.
/// The data is written to `<path>.part` first and renamed when complete.
pub fn write_mp4(clip: &Clip, path: &Path) -> anyhow::Result<()> {
    let part = path.with_extension("mp4.part");
    match write_inner(clip, &part) {
        Ok(()) => std::fs::rename(&part, path)
            .with_context(|| format!("renaming {} to {}", part.display(), path.display())),
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(e)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Annex-B handling
// ---------------------------------------------------------------------------------------------

/// Calls `f` for each NAL unit (without start code, trailing zero bytes trimmed).
fn for_each_nal<'a>(data: &'a [u8], mut f: impl FnMut(&'a [u8])) {
    let mut starts: Vec<(usize, usize)> = Vec::new(); // (start code pos, nal start)
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i + 2] > 1 {
            i += 3;
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push((i, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    if starts.is_empty() {
        if !data.is_empty() {
            f(data);
        }
        return;
    }
    for (k, &(_, s)) in starts.iter().enumerate() {
        let mut e = if k + 1 < starts.len() { starts[k + 1].0 } else { data.len() };
        while e > s && data[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            f(&data[s..e]);
        }
    }
}

fn keep_nal(nal: &[u8]) -> bool {
    !matches!(nal[0] & 0x1f, 7 | 8 | 9 | 12)
}

fn avcc_size(data: &[u8]) -> u32 {
    let mut n = 0u32;
    for_each_nal(data, |nal| {
        if keep_nal(nal) {
            n += 4 + nal.len() as u32;
        }
    });
    n
}

fn write_avcc_sample<W: Write>(w: &mut W, data: &[u8]) -> std::io::Result<()> {
    let mut res = Ok(());
    for_each_nal(data, |nal| {
        if res.is_ok() && keep_nal(nal) {
            res = w.write_all(&(nal.len() as u32).to_be_bytes()).and_then(|_| w.write_all(nal));
        }
    });
    res
}

// ---------------------------------------------------------------------------------------------
// Box writer
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct B {
    v: Vec<u8>,
}

impl B {
    fn u8(&mut self, x: u8) {
        self.v.push(x);
    }
    fn u16(&mut self, x: u16) {
        self.v.extend_from_slice(&x.to_be_bytes());
    }
    fn u32(&mut self, x: u32) {
        self.v.extend_from_slice(&x.to_be_bytes());
    }
    fn i32(&mut self, x: i32) {
        self.v.extend_from_slice(&x.to_be_bytes());
    }
    fn u64(&mut self, x: u64) {
        self.v.extend_from_slice(&x.to_be_bytes());
    }
    fn bytes(&mut self, x: &[u8]) {
        self.v.extend_from_slice(x);
    }
    fn zeros(&mut self, n: usize) {
        self.v.resize(self.v.len() + n, 0);
    }
    fn open(&mut self, t: &[u8; 4]) -> usize {
        let p = self.v.len();
        self.u32(0);
        self.bytes(t);
        p
    }
    fn full(&mut self, t: &[u8; 4], version: u8, flags: u32) -> usize {
        let p = self.open(t);
        self.u32(((version as u32) << 24) | (flags & 0xff_ffff));
        p
    }
    fn close(&mut self, p: usize) {
        let n = (self.v.len() - p) as u32;
        self.v[p..p + 4].copy_from_slice(&n.to_be_bytes());
    }
    fn matrix(&mut self) {
        for x in [0x10000u32, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000] {
            self.u32(x);
        }
    }
}

fn mp4_now() -> u32 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    (unix + 2_082_844_800) as u32
}

// ---------------------------------------------------------------------------------------------
// SPS parsing (only for avcC high-profile extension fields)
// ---------------------------------------------------------------------------------------------

fn unescape(d: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(d.len());
    let mut zeros = 0;
    for &b in d {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
}
impl Bits<'_> {
    fn bit(&mut self) -> Option<u32> {
        let byte = *self.d.get(self.pos / 8)?;
        let b = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(b as u32)
    }
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let mut v = 0u32;
        for _ in 0..zeros {
            v = (v << 1) | self.bit()?;
        }
        Some((1u32 << zeros) - 1 + v)
    }
}

/// (chroma_format_idc, bit_depth_luma_minus8, bit_depth_chroma_minus8) for high profiles.
fn sps_high_fields(sps: &[u8]) -> (u8, u8, u8) {
    let parse = || {
        let rbsp = unescape(&sps[1..]);
        let mut b = Bits { d: &rbsp, pos: 24 };
        b.ue()?; // sps id
        let chroma = b.ue()?;
        if chroma == 3 {
            b.bit()?;
        }
        let luma = b.ue()?;
        let chroma_d = b.ue()?;
        Some((chroma as u8, luma as u8, chroma_d as u8))
    };
    parse().unwrap_or((1, 0, 0))
}

fn write_avcc(b: &mut B, v: &VideoFormat) -> Result<()> {
    if v.sps.len() < 4 || v.pps.is_empty() {
        bail!("invalid SPS/PPS in video format");
    }
    let p = b.open(b"avcC");
    b.u8(1);
    b.u8(v.sps[1]);
    b.u8(v.sps[2]);
    b.u8(v.sps[3]);
    b.u8(0xff); // 4-byte NAL lengths
    b.u8(0xe1);
    b.u16(v.sps.len() as u16);
    b.bytes(&v.sps);
    b.u8(1);
    b.u16(v.pps.len() as u16);
    b.bytes(&v.pps);
    if matches!(v.sps[1], 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        let (c, l, cd) = sps_high_fields(&v.sps);
        b.u8(0xfc | c);
        b.u8(0xf8 | l);
        b.u8(0xf8 | cd);
        b.u8(0);
    }
    b.close(p);
    Ok(())
}

fn write_desc_len(b: &mut B, n: usize) {
    // Expandable size, minimal encoding.
    if n < 0x80 {
        b.u8(n as u8);
    } else if n < 0x4000 {
        b.u8(0x80 | (n >> 7) as u8);
        b.u8((n & 0x7f) as u8);
    } else {
        b.u8(0x80 | (n >> 14) as u8);
        b.u8(0x80 | ((n >> 7) & 0x7f) as u8);
        b.u8((n & 0x7f) as u8);
    }
}

fn write_mp4a(b: &mut B, a: &AudioFormat) {
    let p = b.open(b"mp4a");
    b.zeros(6);
    b.u16(1);
    b.zeros(8);
    b.u16(a.channels);
    b.u16(16);
    b.u16(0);
    b.u16(0);
    b.u32(a.sample_rate.min(0xffff) << 16);
    let e = b.full(b"esds", 0, 0);
    let asc = a.asc.len();
    let dec_len = 13 + 1 + len_size(asc) + asc;
    let es_len = 3 + 1 + len_size(dec_len) + dec_len + 3;
    b.u8(0x03);
    write_desc_len(b, es_len);
    b.u16(0);
    b.u8(0);
    b.u8(0x04);
    write_desc_len(b, dec_len);
    b.u8(0x40);
    b.u8(0x15);
    b.bytes(&[0, 0, 0]);
    let br = a.bitrate;
    b.u32(br);
    b.u32(br);
    b.u8(0x05);
    write_desc_len(b, asc);
    b.bytes(&a.asc);
    b.u8(0x06);
    b.u8(1);
    b.u8(0x02);
    b.close(e);
    b.close(p);
}

fn len_size(n: usize) -> usize {
    if n < 0x80 {
        1
    } else if n < 0x4000 {
        2
    } else {
        3
    }
}

// ---------------------------------------------------------------------------------------------
// Track planning
// ---------------------------------------------------------------------------------------------

struct Track {
    id: u32,
    video: bool,
    ts: u32,
    sizes: Vec<u32>,
    durs: Vec<u32>,
    sync: Vec<u32>,
    /// (first sample, sample count)
    chunks: Vec<(usize, usize)>,
    /// Offsets relative to the mdat payload start.
    offsets: Vec<u64>,
    /// (segment duration in movie timescale, media time or -1)
    elst: Vec<(u64, i64)>,
    /// Track duration in movie timescale (tkhd).
    dur_movie: u64,
    /// Start of the track in 100ns relative to the clip start (used for interleaving).
    start_100ns: i128,
}

impl Track {
    fn media_dur(&self) -> u64 {
        self.durs.iter().map(|&d| d as u64).sum()
    }
}

fn round_div(n: i128, d: i128) -> i128 {
    (n * 2 + d).div_euclid(2 * d)
}

fn plan_chunks(durs: &[u32], ts: u32) -> Vec<(usize, usize)> {
    let mut chunks = Vec::new();
    let (mut first, mut acc) = (0usize, 0i128);
    for (i, &d) in durs.iter().enumerate() {
        acc += d as i128;
        if acc * 10_000_000 >= CHUNK_TARGET * ts as i128 {
            chunks.push((first, i + 1 - first));
            first = i + 1;
            acc = 0;
        }
    }
    if first < durs.len() {
        chunks.push((first, durs.len() - first));
    }
    chunks
}

fn plan_video(clip: &Clip, t0: i64) -> Track {
    let v = &clip.video;
    let ticks = |pts: i64| round_div((pts - t0) as i128 * 9, 1000);
    let n = v.len();
    let mut durs = Vec::with_capacity(n);
    for i in 0..n {
        let d = if i + 1 < n {
            ticks(v[i + 1].pts) - ticks(v[i].pts)
        } else {
            let own = round_div(v[i].duration as i128 * 9, 1000);
            if own > 0 {
                own
            } else {
                (VIDEO_TS / clip.video_format.fps.max(1)) as i128
            }
        };
        durs.push(d.clamp(1, u32::MAX as i128) as u32);
    }
    let sizes: Vec<u32> = v.iter().map(|p| avcc_size(&p.data)).collect();
    let sync: Vec<u32> = v
        .iter()
        .enumerate()
        .filter(|(_, p)| p.keyframe)
        .map(|(i, _)| i as u32 + 1)
        .collect();
    let chunks = plan_chunks(&durs, VIDEO_TS);
    let total: u64 = durs.iter().map(|&d| d as u64).sum();
    Track {
        id: 1,
        video: true,
        ts: VIDEO_TS,
        sizes,
        durs,
        sync,
        chunks,
        offsets: Vec::new(),
        elst: Vec::new(),
        dur_movie: total * MOVIE_TS as u64 / VIDEO_TS as u64,
        start_100ns: 0,
    }
}

fn plan_audio(audio: &[Packet], fmt: &AudioFormat, t0: i64) -> Track {
    let rate = fmt.sample_rate.max(1) as i128;
    let first = audio[0].pts;
    let target = |pts: i64| round_div((pts - first) as i128 * rate, 10_000_000) as i64;
    let n = audio.len();
    let mut durs = Vec::with_capacity(n);
    let mut dts = 0i64;
    for i in 0..n {
        let nominal = AAC_FRAME;
        let d = if i + 1 < n {
            let t = target(audio[i + 1].pts);
            if (t - (dts + nominal)).abs() > AUDIO_TOLERANCE {
                // Gap (or accumulated drift): re-sync to the packet timestamps.
                (t - dts).max(nominal / 2)
            } else {
                nominal
            }
        } else {
            nominal
        };
        durs.push(d as u32);
        dts += d;
    }
    let sizes: Vec<u32> = audio.iter().map(|p| p.data.len() as u32).collect();
    let sync: Vec<u32> = Vec::new(); // all samples are sync: no stss
    let chunks = plan_chunks(&durs, fmt.sample_rate.max(1));
    let media_dur: u64 = durs.iter().map(|&d| d as u64).sum();
    let to_movie = |x: i128| round_div(x * MOVIE_TS as i128, rate).max(0) as u64;
    // Offset of the first audio sample relative to the first video sample.
    let off_100ns = (first - t0) as i128;
    let mut elst = Vec::new();
    let dur_movie;
    if off_100ns >= 0 {
        let off_movie = round_div(off_100ns * MOVIE_TS as i128, 10_000_000).max(0) as u64;
        let seg = to_movie(media_dur as i128);
        if off_movie > 0 {
            elst.push((off_movie, -1));
        }
        elst.push((seg, 0));
        dur_movie = off_movie + seg;
    } else {
        // Audio begins before the video: skip into the media.
        let skip = round_div(-off_100ns * rate, 10_000_000).min(media_dur as i128);
        let seg = to_movie(media_dur as i128 - skip);
        elst.push((seg, skip as i64));
        dur_movie = seg;
    }
    Track {
        id: 2,
        video: false,
        ts: fmt.sample_rate.max(1),
        sizes,
        durs,
        sync,
        chunks,
        offsets: Vec::new(),
        elst,
        dur_movie,
        start_100ns: off_100ns.max(0),
    }
}

// ---------------------------------------------------------------------------------------------
// moov
// ---------------------------------------------------------------------------------------------

fn build_ftyp() -> Vec<u8> {
    let mut b = B::default();
    let p = b.open(b"ftyp");
    b.bytes(b"isom");
    b.u32(512);
    for c in [b"isom", b"iso2", b"avc1", b"mp41"] {
        b.bytes(c);
    }
    b.close(p);
    b.v
}

fn build_moov(clip: &Clip, tracks: &[Track], base: u64, co64: bool) -> Result<Vec<u8>> {
    let now = mp4_now();
    let mut b = B::default();
    let moov = b.open(b"moov");

    let mvhd = b.full(b"mvhd", 0, 0);
    b.u32(now);
    b.u32(now);
    b.u32(MOVIE_TS);
    let dur = tracks.iter().map(|t| t.dur_movie).max().unwrap_or(0);
    b.u32(dur.min(u32::MAX as u64) as u32);
    b.u32(0x0001_0000);
    b.u16(0x0100);
    b.zeros(10);
    b.matrix();
    b.zeros(24);
    b.u32(tracks.len() as u32 + 1);
    b.close(mvhd);

    for t in tracks {
        write_trak(&mut b, clip, t, now, base, co64)?;
    }
    b.close(moov);
    Ok(b.v)
}

fn write_trak(b: &mut B, clip: &Clip, t: &Track, now: u32, base: u64, co64: bool) -> Result<()> {
    let trak = b.open(b"trak");

    let tkhd = b.full(b"tkhd", 0, 3);
    b.u32(now);
    b.u32(now);
    b.u32(t.id);
    b.u32(0);
    b.u32(t.dur_movie.min(u32::MAX as u64) as u32);
    b.zeros(8);
    b.u16(0);
    b.u16(0);
    b.u16(if t.video { 0 } else { 0x0100 });
    b.u16(0);
    b.matrix();
    if t.video {
        b.u32(clip.video_format.width << 16);
        b.u32(clip.video_format.height << 16);
    } else {
        b.u32(0);
        b.u32(0);
    }
    b.close(tkhd);

    if !t.elst.is_empty() {
        let edts = b.open(b"edts");
        let elst = b.full(b"elst", 0, 0);
        b.u32(t.elst.len() as u32);
        for &(seg, mt) in &t.elst {
            b.u32(seg.min(u32::MAX as u64) as u32);
            b.i32(mt as i32);
            b.u16(1);
            b.u16(0);
        }
        b.close(elst);
        b.close(edts);
    }

    let mdia = b.open(b"mdia");
    let mdhd = b.full(b"mdhd", 0, 0);
    b.u32(now);
    b.u32(now);
    b.u32(t.ts);
    b.u32(t.media_dur().min(u32::MAX as u64) as u32);
    b.u16(0x55c4);
    b.u16(0);
    b.close(mdhd);

    let hdlr = b.full(b"hdlr", 0, 0);
    b.u32(0);
    b.bytes(if t.video { b"vide" } else { b"soun" });
    b.zeros(12);
    b.bytes(if t.video { b"VideoHandler\0" } else { b"SoundHandler\0" });
    b.close(hdlr);

    let minf = b.open(b"minf");
    if t.video {
        let vmhd = b.full(b"vmhd", 0, 1);
        b.zeros(8);
        b.close(vmhd);
    } else {
        let smhd = b.full(b"smhd", 0, 0);
        b.u32(0);
        b.close(smhd);
    }
    let dinf = b.open(b"dinf");
    let dref = b.full(b"dref", 0, 0);
    b.u32(1);
    let url = b.full(b"url ", 0, 1);
    b.close(url);
    b.close(dref);
    b.close(dinf);

    let stbl = b.open(b"stbl");

    let stsd = b.full(b"stsd", 0, 0);
    b.u32(1);
    if t.video {
        let v = &clip.video_format;
        let avc1 = b.open(b"avc1");
        b.zeros(6);
        b.u16(1);
        b.zeros(16);
        b.u16(v.width as u16);
        b.u16(v.height as u16);
        b.u32(0x0048_0000);
        b.u32(0x0048_0000);
        b.u32(0);
        b.u16(1);
        b.zeros(32);
        b.u16(0x18);
        b.u16(0xffff); // pre_defined = -1
        write_avcc(b, v)?;
        b.close(avc1);
    } else {
        let a = clip.audio_format.as_ref().context("audio track without audio format")?;
        write_mp4a(b, a);
    }
    b.close(stsd);

    // stts (run-length)
    let stts = b.full(b"stts", 0, 0);
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &d in &t.durs {
        match runs.last_mut() {
            Some((c, rd)) if *rd == d => *c += 1,
            _ => runs.push((1, d)),
        }
    }
    b.u32(runs.len() as u32);
    for (c, d) in runs {
        b.u32(c);
        b.u32(d);
    }
    b.close(stts);

    if t.video && !t.sync.is_empty() && t.sync.len() != t.sizes.len() {
        let stss = b.full(b"stss", 0, 0);
        b.u32(t.sync.len() as u32);
        for &s in &t.sync {
            b.u32(s);
        }
        b.close(stss);
    }

    let stsc = b.full(b"stsc", 0, 0);
    let mut ents: Vec<(u32, u32)> = Vec::new(); // (first chunk 1-based, samples per chunk)
    for (i, &(_, n)) in t.chunks.iter().enumerate() {
        if ents.last().map(|e| e.1) != Some(n as u32) {
            ents.push((i as u32 + 1, n as u32));
        }
    }
    b.u32(ents.len() as u32);
    for (f, n) in ents {
        b.u32(f);
        b.u32(n);
        b.u32(1);
    }
    b.close(stsc);

    let stsz = b.full(b"stsz", 0, 0);
    b.u32(0);
    b.u32(t.sizes.len() as u32);
    for &s in &t.sizes {
        b.u32(s);
    }
    b.close(stsz);

    if co64 {
        let c = b.full(b"co64", 0, 0);
        b.u32(t.offsets.len() as u32);
        for &o in &t.offsets {
            b.u64(base + o);
        }
        b.close(c);
    } else {
        let c = b.full(b"stco", 0, 0);
        b.u32(t.offsets.len() as u32);
        for &o in &t.offsets {
            b.u32((base + o) as u32);
        }
        b.close(c);
    }

    b.close(stbl);
    b.close(minf);
    b.close(mdia);
    b.close(trak);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Top level
// ---------------------------------------------------------------------------------------------

fn write_inner(clip: &Clip, path: &Path) -> Result<()> {
    if clip.video.is_empty() {
        bail!("clip has no video");
    }
    let t0 = clip.video[0].pts;

    let mut tracks = vec![plan_video(clip, t0)];
    if let (Some(af), false) = (&clip.audio_format, clip.audio.is_empty()) {
        tracks.push(plan_audio(&clip.audio, af, t0));
    }

    // Interleave chunks by start time.
    let mut order: Vec<(i128, usize, usize)> = Vec::new(); // (time, track, chunk)
    for (ti, t) in tracks.iter().enumerate() {
        let mut dts = 0i128;
        let mut idx = 0usize;
        for (ci, &(first, n)) in t.chunks.iter().enumerate() {
            debug_assert_eq!(first, idx);
            order.push((t.start_100ns + dts * 10_000_000 / t.ts as i128, ti, ci));
            for d in &t.durs[first..first + n] {
                dts += *d as i128;
            }
            idx += n;
        }
    }
    order.sort();

    let mut pos = 0u64;
    for t in tracks.iter_mut() {
        t.offsets = vec![0; t.chunks.len()];
    }
    for &(_, ti, ci) in &order {
        let t = &mut tracks[ti];
        let (first, n) = t.chunks[ci];
        t.offsets[ci] = pos;
        pos += t.sizes[first..first + n].iter().map(|&s| s as u64).sum::<u64>();
    }
    let mdat_payload = pos;
    let large_mdat = mdat_payload + 8 > u32::MAX as u64;
    let co64 = mdat_payload > 3_900_000_000;

    let ftyp = build_ftyp();
    let moov_len = build_moov(clip, &tracks, 0, co64)?.len() as u64;
    let hdr_len = if large_mdat { 16 } else { 8 };
    let base = ftyp.len() as u64 + moov_len + hdr_len;
    let moov = build_moov(clip, &tracks, base, co64)?;
    debug_assert_eq!(moov.len() as u64, moov_len);

    let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut w = BufWriter::with_capacity(1 << 20, file);
    w.write_all(&ftyp)?;
    w.write_all(&moov)?;
    if large_mdat {
        w.write_all(&1u32.to_be_bytes())?;
        w.write_all(b"mdat")?;
        w.write_all(&(mdat_payload + 16).to_be_bytes())?;
    } else {
        w.write_all(&((mdat_payload + 8) as u32).to_be_bytes())?;
        w.write_all(b"mdat")?;
    }
    for &(_, ti, ci) in &order {
        let t = &tracks[ti];
        let (first, n) = t.chunks[ci];
        let pkts = if t.video { &clip.video } else { &clip.audio };
        for p in &pkts[first..first + n] {
            if t.video {
                write_avcc_sample(&mut w, &p.data)?;
            } else {
                w.write_all(&p.data)?;
            }
        }
    }
    w.flush()?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Tests (ffmpeg / ffprobe required; run with `cargo test --bin fastrecord -- --ignored mux`)
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::ReplayBuffer;
    use crate::types::{PacketSink, StreamKind};
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Once;

    const SEC: i64 = 10_000_000;
    const BASE_PTS: i64 = 123_456_789_000;
    const AUDIO_OFFSET: i64 = 300_000; // 30 ms

    fn dir() -> PathBuf {
        let d = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn gen_inputs() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let d = dir();
            let ok = Command::new("ffmpeg")
                .args(["-y", "-v", "error", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=60", "-t", "5",
                    "-c:v", "libx264", "-bf", "0", "-g", "60", "-bsf:v", "h264_mp4toannexb", "-f", "h264"])
                .arg(d.join("mux_in.h264"))
                .status()
                .unwrap()
                .success();
            assert!(ok, "ffmpeg video gen failed");
            let ok = Command::new("ffmpeg")
                .args(["-y", "-v", "error", "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000", "-ac", "2",
                    "-t", "5", "-c:a", "aac", "-b:a", "192k", "-f", "adts"])
                .arg(d.join("mux_in.aac"))
                .status()
                .unwrap()
                .success();
            assert!(ok, "ffmpeg audio gen failed");
        });
    }

    fn load_video() -> (VideoFormat, Vec<Packet>) {
        let data = std::fs::read(dir().join("mux_in.h264")).unwrap();
        let mut sps = Vec::new();
        let mut pps = Vec::new();
        // Group NALs into access units.
        let mut aus: Vec<Vec<u8>> = Vec::new();
        let mut key: Vec<bool> = Vec::new();
        let mut cur: Vec<u8> = Vec::new();
        let (mut cur_vcl, mut cur_key) = (false, false);
        for_each_nal(&data, |nal| {
            let t = nal[0] & 0x1f;
            let is_vcl = t == 1 || t == 5;
            if (is_vcl && cur_vcl) || (matches!(t, 6 | 7 | 8 | 9) && cur_vcl) {
                aus.push(std::mem::take(&mut cur));
                key.push(cur_key);
                cur_vcl = false;
                cur_key = false;
            }
            if t == 7 && sps.is_empty() {
                sps = nal.to_vec();
            }
            if t == 8 && pps.is_empty() {
                pps = nal.to_vec();
            }
            cur.extend_from_slice(&[0, 0, 0, 1]);
            cur.extend_from_slice(nal);
            if is_vcl {
                cur_vcl = true;
                cur_key |= t == 5;
            }
        });
        aus.push(cur);
        key.push(cur_key);
        let pkts = aus
            .into_iter()
            .zip(key)
            .enumerate()
            .map(|(i, (data, keyframe))| Packet {
                kind: StreamKind::Video,
                pts: BASE_PTS + i as i64 * SEC / 60,
                duration: SEC / 60,
                keyframe,
                data,
            })
            .collect();
        (VideoFormat { width: 1280, height: 720, fps: 60, sps, pps }, pkts)
    }

    fn load_audio() -> (AudioFormat, Vec<Packet>) {
        let d = std::fs::read(dir().join("mux_in.aac")).unwrap();
        let mut pkts = Vec::new();
        let mut asc = Vec::new();
        let mut i = 0;
        while i + 7 <= d.len() {
            assert!(d[i] == 0xff && d[i + 1] & 0xf0 == 0xf0, "bad ADTS sync");
            let protection_absent = d[i + 1] & 1 == 1;
            let hdr = if protection_absent { 7 } else { 9 };
            let len = (((d[i + 3] & 3) as usize) << 11) | ((d[i + 4] as usize) << 3) | ((d[i + 5] as usize) >> 5);
            if asc.is_empty() {
                let aot = ((d[i + 2] >> 6) & 3) as u16 + 1;
                let sfi = ((d[i + 2] >> 2) & 15) as u16;
                let ch = (((d[i + 2] & 1) << 2) | (d[i + 3] >> 6)) as u16;
                let v = (aot << 11) | (sfi << 7) | (ch << 3);
                asc = v.to_be_bytes().to_vec();
            }
            if i + len > d.len() {
                break;
            }
            let k = pkts.len() as i64;
            pkts.push(Packet {
                kind: StreamKind::Audio,
                pts: BASE_PTS + AUDIO_OFFSET + k * 1024 * SEC / 48000,
                duration: 1024 * SEC / 48000,
                keyframe: true,
                data: d[i + hdr..i + len].to_vec(),
            });
            i += len;
        }
        (AudioFormat { sample_rate: 48000, channels: 2, bitrate: 192_000, asc }, pkts)
    }

    fn probe(path: &Path) -> serde_json::Value {
        let out = Command::new("ffprobe")
            .args(["-v", "error", "-show_streams", "-show_format", "-of", "json"])
            .arg(path)
            .output()
            .unwrap();
        assert!(out.stderr.is_empty(), "ffprobe stderr: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn decode_clean(path: &Path) {
        let out = Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(path).args(["-f", "null", "-"]).output().unwrap();
        assert!(out.status.success());
        assert!(out.stderr.is_empty(), "ffmpeg stderr: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn f(v: &serde_json::Value, k: &str) -> f64 {
        v[k].as_str().unwrap().parse().unwrap()
    }

    fn print_streams(j: &serde_json::Value) {
        for s in j["streams"].as_array().unwrap() {
            println!(
                "{} {}x{} ch={} rate={} start={} dur={} nb_frames={} codec={}",
                s["codec_type"], s["width"], s["height"], s["channels"], s["sample_rate"],
                s["start_time"], s["duration"], s["nb_frames"], s["codec_name"]
            );
        }
        println!("format duration={} start={}", j["format"]["duration"], j["format"]["start_time"]);
    }

    #[test]
    #[ignore]
    fn mux_full_clip() {
        gen_inputs();
        let (vf, video) = load_video();
        let (af, audio) = load_audio();
        assert_eq!(video.len(), 300);
        assert!(video[0].keyframe);
        let clip = Clip { video_format: vf, audio_format: Some(af), video, audio };
        let out = dir().join("mux_out.mp4");
        write_mp4(&clip, &out).unwrap();
        assert!(!dir().join("mux_out.mp4.part").exists());

        let j = probe(&out);
        print_streams(&j);
        let streams = j["streams"].as_array().unwrap();
        assert_eq!(streams.len(), 2);
        let v = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
        let a = streams.iter().find(|s| s["codec_type"] == "audio").unwrap();
        assert_eq!(v["codec_name"], "h264");
        assert_eq!(v["width"], 1280);
        assert_eq!(v["height"], 720);
        assert_eq!(v["nb_frames"], "300");
        assert!((f(v, "duration") - 5.0).abs() < 0.05);
        assert!(f(v, "start_time").abs() < 0.001);
        assert_eq!(a["codec_name"], "aac");
        assert_eq!(a["sample_rate"], "48000");
        assert_eq!(a["channels"], 2);
        assert!((f(a, "start_time") - 0.03).abs() < 0.005, "audio start {}", a["start_time"]);
        let a_end = f(a, "start_time") + f(a, "duration");
        assert!((a_end - 5.03).abs() < 0.08, "audio end {a_end}");
        assert!((f(&j["format"], "duration") - 5.03).abs() < 0.1);
        decode_clean(&out);
    }

    #[test]
    #[ignore]
    fn mux_buffer_snapshot_roundtrip() {
        gen_inputs();
        let (vf, video) = load_video();
        let (af, audio) = load_audio();
        let buf = ReplayBuffer::new(3);
        buf.set_video_format(vf);
        buf.set_audio_format(af);
        // Feed roughly in time order, as the live encoders would.
        let (mut vi, mut ai) = (video.into_iter().peekable(), audio.into_iter().peekable());
        loop {
            match (vi.peek(), ai.peek()) {
                (Some(v), Some(a)) if a.pts < v.pts => buf.push(ai.next().unwrap()),
                (Some(_), _) => buf.push(vi.next().unwrap()),
                (None, Some(_)) => buf.push(ai.next().unwrap()),
                (None, None) => break,
            }
        }
        let clip = buf.snapshot(Some(2)).unwrap();
        // newest video 4.983 s, cutoff 2.983 -> keyframe at 2.0 s -> 180 frames
        assert_eq!(clip.video.len(), 180);
        assert!(clip.video[0].keyframe);
        assert!(clip.audio[0].pts >= clip.video[0].pts);
        let out = dir().join("mux_out_snap.mp4");
        write_mp4(&clip, &out).unwrap();
        let j = probe(&out);
        print_streams(&j);
        let streams = j["streams"].as_array().unwrap();
        assert_eq!(streams.len(), 2);
        let v = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
        let a = streams.iter().find(|s| s["codec_type"] == "audio").unwrap();
        assert_eq!(v["nb_frames"], "180");
        assert!((f(v, "duration") - 3.0).abs() < 0.05);
        assert!(f(v, "start_time").abs() < 0.001);
        // Audio starts within one AAC frame of the video.
        assert!(f(a, "start_time") >= 0.0 && f(a, "start_time") < 0.025, "audio start {}", a["start_time"]);
        assert!((f(a, "start_time") + f(a, "duration") - 3.0).abs() < 0.1);
        decode_clean(&out);
    }

    #[test]
    #[ignore]
    fn mux_video_only() {
        gen_inputs();
        let (vf, video) = load_video();
        let clip = Clip { video_format: vf, audio_format: None, video, audio: vec![] };
        let out = dir().join("mux_out_vonly.mp4");
        write_mp4(&clip, &out).unwrap();
        let j = probe(&out);
        assert_eq!(j["streams"].as_array().unwrap().len(), 1);
        decode_clean(&out);
    }

    #[test]
    fn nal_split_and_convert() {
        let au = [0, 0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x65, 1, 2, 3, 0, 0, 0, 1, 0x41, 9];
        let mut out = Vec::new();
        write_avcc_sample(&mut out, &au).unwrap();
        assert_eq!(out, vec![0, 0, 0, 4, 0x65, 1, 2, 3, 0, 0, 0, 2, 0x41, 9]);
        assert_eq!(avcc_size(&au), out.len() as u32);
    }
}
