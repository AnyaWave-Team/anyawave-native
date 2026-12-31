//! Hi-Fi output path. NOT sent to Discord (Discord voice only carries Opus @ 48 kHz) - this feeds a web player / any HTTP client.
//!
//!   tier        Apple Music name                  what we produce
//!   efficient   High Efficiency (HE-AAC)          HE-AAC 64 kbps when libfdk_aac exists, otherwise AAC-LC 96 kbps (reported honestly)
//!   high        High Quality (AAC 256 kbps)       AAC-LC 256 kbps (ADTS); AAC sources go out unchanged
//!   lossless    Lossless (ALAC, up to 24/48)      FLAC (default) | ALAC (fMP4) | WAV, 24-bit, rate = min(source, 48 kHz)
//!   hires       Hi-Res Lossless (up to 24/192)    same, rate = min(source, 192 kHz)
//!   studio      -                                 WAV (default) with all bits of the source: 32-bit integer or 32/64-bit float,
//!                                                 FLAC | ALAC with 24-bit; rate = min(source, 768 kHz)
//!
//! The decoder keeps the SOURCE sample rate / bit depth (no forced 48 kHz). With no filter active the samples are
//! passed untouched (f32 holds every 24-bit integer exactly, for `studio` f64 every 32-bit one), so lossless tiers are bit-perfect w.r.t. the source.
//! Encoding is done by an ffmpeg subprocess fed with raw f32le on stdin.
//!
//! MQA: sources are checked for the MQA sync word (see `mqa.rs`). Detection only - an MQA file is passed through as
//! the ordinary 24-bit "core" it contains; there is no MQA unfold/render.
use crate::downmix;
use crate::dsp::FilterChain;
use crate::mqa;
use crate::resample::AnyRate;
use crate::sources::{open_found, open_original, open_track, open_url, Opened, Part};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use symphonia::core::audio::{AudioBufferRef, SampleBuffer};
use symphonia::core::codecs::{CodecType, CODEC_TYPE_PCM_F32BE, CODEC_TYPE_PCM_F32LE, CODEC_TYPE_PCM_F64BE, CODEC_TYPE_PCM_F64LE};
use symphonia::core::conv::ConvertibleSample;
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_AAC, CODEC_TYPE_NULL, CODEC_TYPE_OPUS};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, Track};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions, MediaSource, ReadOnlySource};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tier { Efficient, High, Lossless, HiRes, Studio }
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fmt { Auto, Flac, Alac, Wav }

pub struct Caps { pub ffmpeg: bool, pub version: String, pub aac: bool, pub fdk_aac: bool, pub flac: bool, pub alac: bool }

pub fn capabilities() -> &'static Caps {
    static C: OnceLock<Caps> = OnceLock::new();
    C.get_or_init(|| {
        match Command::new("ffmpeg").args(["-hide_banner", "-encoders"]).output() {
            Ok(o) if o.status.success() => {
                let t = String::from_utf8_lossy(&o.stdout).to_string();
                let has = |n: &str| t.lines().any(|l| l.split_whitespace().nth(1) == Some(n));
                let version = Command::new("ffmpeg").arg("-version").output().ok()
                    .and_then(|v| String::from_utf8_lossy(&v.stdout).lines().next().map(|s| s.to_string())).unwrap_or_default();
                Caps { ffmpeg: true, version, aac: has("aac"), fdk_aac: has("libfdk_aac"), flac: has("flac"), alac: has("alac") }
            }
            _ => Caps { ffmpeg: false, version: String::new(), aac: false, fdk_aac: false, flac: false, alac: false },
        }
    })
}

/// (Content-Type, human label) - known before the source is opened
pub fn content_type(tier: Tier, fmt: Fmt) -> (&'static str, String) {
    let c = capabilities();
    match tier {
        Tier::Efficient => ("audio/aac", if c.fdk_aac { "HE-AAC 64 kbps".to_string() } else { "AAC-LC 96 kbps (HE-AAC encoder not available on this server)".to_string() }),
        Tier::High => ("audio/aac", "AAC-LC up to 256 kbps".to_string()),
        Tier::Lossless | Tier::HiRes | Tier::Studio => {
            let cap = match tier { Tier::Lossless => "24-bit up to 48 kHz", Tier::HiRes => "24-bit up to 192 kHz", _ => "24-bit up to 768 kHz" };
            match fmt {
                Fmt::Auto | Fmt::Wav if tier == Tier::Studio => ("audio/wav", "PCM 32-bit (64-bit float when the source has it) up to 768 kHz".to_string()),
                Fmt::Alac => ("audio/mp4", format!("ALAC {cap}")),
                Fmt::Wav => ("audio/wav", format!("PCM {cap}")),
                _ => ("audio/flac", format!("FLAC {cap}")),
            }
        }
    }
}

struct Plan { args: Vec<String>, out_rate: u32 }

fn s(v: &[&str]) -> Vec<String> { v.iter().map(|x| x.to_string()).collect() }

/// `codec`: of the source
fn plan(tier: Tier, fmt: Fmt, in_rate: u32, codec: CodecType) -> Result<Plan, String> {
    let c = capabilities();
    match tier {
        Tier::Efficient | Tier::High => {
            let out = if in_rate == 44100 { 44100 } else { 48000 };
            let mut a = if tier == Tier::Efficient && c.fdk_aac {
                s(&["-c:a", "libfdk_aac", "-profile:a", "aac_he", "-b:a", "64k"])
            } else if c.aac && tier == Tier::High {
                // The slow search and the tricks for low bitrates (noise and one side made up, not kept) do harm at this one.
                // Measured on nine songs: half the CPU time, and less noise in eight; in the ninth it stays far below what is heard
                s(&["-c:a", "aac", "-b:a", "256k", "-aac_coder", "fast", "-aac_pns", "0", "-aac_is", "0", "-aac_tns", "0"])
            } else if c.aac {
                s(&["-c:a", "aac", "-b:a", "96k"])
            } else {
                return Err("this server's ffmpeg has no AAC encoder".into());
            };
            a.extend(s(&["-ar", &out.to_string(), "-f", "adts"]));
            Ok(Plan { args: a, out_rate: out })
        }
        Tier::Lossless | Tier::HiRes | Tier::Studio => {
            let cap = match tier { Tier::Lossless => 48_000, Tier::HiRes => 192_000, _ => 768_000 };
            let out = in_rate.min(cap);
            let o = out.to_string();
            let a = match fmt {
                Fmt::Auto | Fmt::Wav if tier == Tier::Studio => {
                    let pcm = match codec {
                        CODEC_TYPE_PCM_F64LE | CODEC_TYPE_PCM_F64BE => "pcm_f64le",
                        CODEC_TYPE_PCM_F32LE | CODEC_TYPE_PCM_F32BE => "pcm_f32le",
                        _ => "pcm_s32le",
                    };
                    s(&["-c:a", pcm, "-ar", &o, "-f", "wav"])
                }
                Fmt::Wav => s(&["-c:a", "pcm_s24le", "-ar", &o, "-f", "wav"]),
                Fmt::Alac => {
                    if !c.alac { return Err("this server's ffmpeg has no ALAC encoder".into()); }
                    s(&["-c:a", "alac", "-sample_fmt", "s32p", "-bits_per_raw_sample", "24", "-ar", &o, "-f", "mp4", "-movflags", "frag_keyframe+empty_moov+default_base_moof"])
                }
                _ => {
                    if !c.flac { return Err("this server's ffmpeg has no FLAC encoder".into()); }
                    s(&["-c:a", "flac", "-compression_level", "4", "-sample_fmt", "s32", "-bits_per_raw_sample", "24", "-ar", &o, "-f", "flac"])
                }
            };
            Ok(Plan { args: a, out_rate: out })
        }
    }
}

/// `Tier::High` sends an MP3 source as MP3: that saves the work, and nothing is lost by encoding it again. Normally it does
/// not, a player may count on AAC.
pub fn mp3_as_it_is() -> bool { crate::cpushare::light() || crate::cpushare::max() }

/// sets the filters of a stream
pub type Configure = Box<dyn Fn(&mut FilterChain) + Send>;

pub struct Opts {
    pub tier: Tier,
    pub fmt: Fmt,
    pub start_ms: i64,
    /// called once the real sample rate is known; set filters here (None = bit-perfect passthrough)
    pub configure: Option<Configure>,
    /// Some: called with the (Content-Type, human label) before the first byte is written. For who is told `Tier::High` is the
    /// least work: MP3 stays MP3, and AAC in an MP4 file is only unpacked. Without it that is always AAC, as `content_type` says.
    pub told: Option<Told>,
}
pub type Told = Box<dyn FnOnce(&'static str, String) + Send>;

#[derive(Debug, Clone)]
pub struct Info {
    pub in_rate: u32,
    pub out_rate: u32,
    pub channels: usize,
    pub bytes_out: u64,
    pub filtered: bool,
    /// MQA sync-word scan of the source (None when the source was not stereo / was not scanned)
    pub mqa: Option<mqa::Report>,
}

type Block<S> = (Vec<S>, u32, usize);

/// Decoded samples: f64 for `Tier::Studio`, which keeps more than 24 bits
enum Wave { Usual(Vec<f32>), Wide(Vec<f64>) }

impl Wave {
    fn len(&self) -> usize { match self { Wave::Usual(v) => v.len(), Wave::Wide(v) => v.len() } }
    fn f32(&self) -> Cow<'_, [f32]> { match self { Wave::Usual(v) => Cow::Borrowed(v), Wave::Wide(v) => Cow::Owned(v.iter().map(|x| *x as f32).collect()) } }
}

struct Reader { format: Box<dyn FormatReader>, dec: Box<dyn Decoder>, track_id: u32, usual: Option<SampleBuffer<f32>>, wide: Option<SampleBuffer<f64>>, is_wide: bool,
    /// how the sound is at the start: (rate, channels). ffmpeg was told so, all that follows is brought to it
    first: Option<(u32, usize)>,
    /// what does that, and the rate it is for
    other: Option<(u32, AnyRate)> }

impl Reader {
    /// One block after the other, all of the same rate and number of channels (one or two)
    fn next(&mut self) -> Result<Option<(Wave, u32, usize)>, String> {
        loop {
            let Some((wave, rate, ch)) = self.block()? else {
                let v = self.other.take().map(|(_, mut r)| r.rest()).unwrap_or_default();
                return Ok(if v.is_empty() { None } else { self.as_first(v) });
            };
            let (first_rate, first_ch) = *self.first.get_or_insert((rate, ch));
            if (rate, ch) == (first_rate, first_ch) && self.other.is_none() { return Ok(Some((wave, rate, ch))); }
            // files that were put together can go on in another way
            let mut out = Vec::new();
            if let Some((_, mut r)) = self.other.take_if(|(r, _)| *r != rate) { out = r.rest(); }
            let st = stereo(&wave.f32(), ch);
            if rate == first_rate { out.extend(st); } else {
                let (l, r): (Vec<f32>, Vec<f32>) = st.as_chunks::<2>().0.iter().map(|f| (f[0], f[1])).unzip();
                if self.other.is_none() { self.other = Some((rate, AnyRate::new(rate, first_rate)?)); }
                if let Some((_, c)) = self.other.as_mut() { out.extend(c.process(&l, &r)); }
            }
            if !out.is_empty() { return Ok(self.as_first(out)); }
        }
    }
    fn as_first(&self, stereo: Vec<f32>) -> Option<(Wave, u32, usize)> {
        let (rate, ch) = self.first?;
        let v = if ch == 1 { stereo.as_chunks::<2>().0.iter().map(|f| (f[0] + f[1]) * 0.5).collect() } else { stereo };
        Some((if self.is_wide { Wave::Wide(v.into_iter().map(f64::from).collect()) } else { Wave::Usual(v) }, rate, ch))
    }
    fn block(&mut self) -> Result<Option<(Wave, u32, usize)>, String> {
        Ok(if self.is_wide { next_block(&mut self.format, &mut self.dec, self.track_id, &mut self.wide)?.map(|(v, r, c)| (Wave::Wide(v), r, c)) }
           else { next_block(&mut self.format, &mut self.dec, self.track_id, &mut self.usual)?.map(|(v, r, c)| (Wave::Usual(v), r, c)) })
    }
}

/// surround comes as stereo
pub(crate) fn next_block<S: ConvertibleSample>(format: &mut Box<dyn FormatReader>, dec: &mut Box<dyn Decoder>, track_id: u32, sbuf: &mut Option<SampleBuffer<S>>) -> Result<Option<Block<S>>, String> {
    next_decoded(format, dec, track_id, |decoded| {
        let (rate, channels) = (decoded.spec().rate, decoded.spec().channels);
        if channels.count() <= 2 { return (interleaved(decoded, sbuf).to_vec(), rate, channels.count()); }
        let mut st = Vec::new();
        downmix::to_stereo(interleaved::<f64>(decoded, &mut None), channels, &mut st);
        (st.into_iter().map(S::from_sample).collect(), rate, 2)
    })
}

pub(crate) fn interleaved<'a, S: ConvertibleSample>(decoded: AudioBufferRef, sbuf: &'a mut Option<SampleBuffer<S>>) -> &'a [S] {
    let spec = *decoded.spec();
    let need = decoded.frames() * spec.channels.count();
    if sbuf.as_ref().map(|b| b.capacity() < need).unwrap_or(true) {
        *sbuf = Some(SampleBuffer::<S>::new(decoded.capacity() as u64, spec));
    }
    let sb = sbuf.as_mut().unwrap();
    sb.copy_interleaved_ref(decoded);
    sb.samples()
}

/// `take` gets the next block as the decoder has it. None: the end.
pub(crate) fn next_decoded<R>(format: &mut Box<dyn FormatReader>, dec: &mut Box<dyn Decoder>, track_id: u32, take: impl FnOnce(AudioBufferRef) -> R) -> Result<Option<R>, String> {
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(SymError::ResetRequired) => return Ok(None),
            Err(e) => return Err(format!("demux: {e}")),
        };
        if packet.track_id() != track_id { continue; }
        match dec.decode(&packet) {
            Ok(decoded) => return Ok(Some(take(decoded))),
            Err(SymError::DecodeError(_)) => continue,
            Err(e) => return Err(format!("decode: {e}")),
        }
    }
}

fn stereo(samples: &[f32], ch: usize) -> Vec<f32> { if ch == 1 { samples.iter().flat_map(|x| [*x; 2]).collect() } else { samples.to_vec() } }

fn process_block(samples: &[f32], ch: usize, filtered: bool, chain: &mut FilterChain, tmp: &mut Vec<f32>) -> Vec<f32> {
    if !filtered { return samples.to_vec(); }
    let mut st = stereo(samples, ch);
    tmp.clear();
    if chain.timescale(&st, tmp) { chain.process(tmp); tmp.clone() } else { chain.process(&mut st); st }
}

/// a source that has given its first sound
struct Started { reader: Reader, first: Wave, rate: u32, ch: usize, codec: CodecType, from_ms: u64, part: Part }

/// a source that was recognized, at the place where playing begins
struct Probed { format: Box<dyn FormatReader>, track: Track, from_ms: u64, part: Part }

fn probe((src, ext, part): Opened, opts: &Opts) -> Result<Probed, String> {
    let mut hint = Hint::new();
    if let Some(e) = ext { hint.with_extension(&e); }
    let mss = MediaSourceStream::new(src, MediaSourceStreamOptions::default());
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|e| format!("probe: {e}"))?;
    let mut format = probed.format;
    let track = format.tracks().iter().find(|t| t.codec_params.codec != CODEC_TYPE_NULL).ok_or("no audio track")?.clone();
    if track.codec_params.codec == CODEC_TYPE_OPUS { return Err("Opus sources are not supported by the hi-fi path yet".into()); }
    let from_ms = (opts.start_ms.max(0) as f64 * part.speed) as u64 + part.skip_ms;
    if from_ms > 0 {
        let time = Time::new(from_ms / 1000, (from_ms % 1000) as f64 / 1000.0);
        let _ = format.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(track.id) });
    }
    Ok(Probed { format, track, from_ms, part })
}

fn begin(Probed { format, track, from_ms, part }: Probed, opts: &Opts) -> Result<Started, String> {
    let dec = symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("decoder: {e}"))?;

    // decode one block first: gives the real sample rate / channel count before ffmpeg is configured
    let mut reader = Reader { format, dec, track_id: track.id, usual: None, wide: None, is_wide: opts.tier == Tier::Studio, first: None, other: None };
    let (first, rate, ch) = reader.next()?.ok_or("empty audio")?;
    Ok(Started { reader, first, rate, ch, codec: track.codec_params.codec, from_ms, part })
}

struct Frame { len: usize, samples: u64, rate: u32, channels: usize }

/// one AAC-LC frame (every player knows that kind) from its ADTS header on
fn adts_frame(h: &[u8]) -> Option<Frame> {
    const RATES: [u32; 13] = [96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000, 7_350];
    if h.len() < 7 || h[0] != 0xFF || h[1] & 0xF6 != 0xF0 || h[2] >> 6 != 1 { return None; }
    let len = (h[3] as usize & 3) << 11 | (h[4] as usize) << 3 | h[5] as usize >> 5;
    let channels = (h[2] as usize & 1) << 2 | h[3] as usize >> 6;
    (len > 7).then_some(Frame { len, samples: 1024 * (h[6] as u64 % 4 + 1), rate: *RATES.get(h[2] as usize >> 2 & 15)?, channels })
}

/// one MP3 frame from its header on
/// what the header of an MP3 frame says; `len` counts the header
pub(crate) struct Mp3Head { pub len: usize, pub rate: u32, pub kbps: usize, v1: bool }

pub(crate) fn mp3_head(h: &[u8]) -> Option<Mp3Head> {
    const V1: [usize; 15] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
    const V2: [usize; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    // layer III
    if h.len() < 4 || h[0] != 0xFF || h[1] & 0xE6 != 0xE2 { return None; }
    let (v1, half) = match h[1] >> 3 & 3 { 3 => (true, 0), 2 => (false, 1), 0 => (false, 2), _ => return None };
    let kbps = *(if v1 { V1 } else { V2 }).get(h[2] as usize >> 4).filter(|&&k| k > 0)?;
    let rate = [44_100u32, 48_000, 32_000].get(h[2] as usize >> 2 & 3)? >> half;
    let len = (if v1 { 144_000 } else { 72_000 }) * kbps / rate as usize + (h[2] as usize >> 1 & 1);
    Some(Mp3Head { len, rate, kbps, v1 })
}

fn mp3_frame(h: &[u8]) -> Option<Frame> {
    let Mp3Head { len, rate, v1, .. } = mp3_head(h)?;
    Some(Frame { len, samples: if v1 { 1152 } else { 576 }, rate, channels: if h[3] >> 6 == 3 { 1 } else { 2 } })
}

/// Many MP3 files begin with a frame without sound that says how long the file is.
fn tells_the_length(frame: &[u8]) -> bool {
    [13, 21, 36].iter().any(|&i| frame.get(i..i + 4).is_some_and(|t| t == b"Xing" || t == b"Info" || t == b"VBRI"))
}

/// a source with a look at what comes next. `keep`: what was passed over may still be needed
struct Ahead { src: Box<dyn MediaSource>, buf: Vec<u8>, at: usize, keep: bool }

impl Ahead {
    /// true if `n` more bytes are there; false: the source ends before
    fn has(&mut self, n: usize) -> Result<bool, String> {
        const READ: usize = 16 * 1024;
        while self.buf.len() - self.at < n {
            if self.at >= READ && !self.keep { self.buf.drain(..self.at); self.at = 0; }
            let old = self.buf.len();
            self.buf.resize(old + READ, 0);
            let r = self.src.read(&mut self.buf[old..]);
            self.buf.truncate(old + *r.as_ref().unwrap_or(&0));
            match r {
                Ok(0) => return Ok(false),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(format!("read: {e}")),
            }
        }
        Ok(true)
    }
    fn rest(&self) -> &[u8] { &self.buf[self.at..] }

    /// the tag before the sound of an MP3 file (title, a picture)
    fn skip_tag(&mut self) -> Result<(), String> {
        while self.has(10)? && self.rest().starts_with(b"ID3") {
            let h = self.rest();
            let mut left = 10 + h[6..10].iter().fold(0usize, |n, b| n << 7 | (b & 127) as usize) + if h[5] & 16 != 0 { 10 } else { 0 };
            while left > 0 && self.has(1)? { let n = left.min(self.rest().len()); self.at += n; left -= n; }
        }
        Ok(())
    }

    /// An MP3 frame, and another one like it (or nothing) after it: four bytes in the middle of something else can look like one.
    fn mp3(&mut self) -> Result<Option<Frame>, String> {
        let Some(f) = mp3_frame(self.rest()) else { return Ok(None) };
        if !self.has(f.len + 4)? { return Ok(Some(f)); }
        Ok(mp3_frame(&self.rest()[f.len..]).is_some_and(|n| n.rate == f.rate).then_some(f))
    }
}

/// Sound that is wanted as it is goes out as it came: nothing is lost a second time, and it takes next to no CPU time (to
/// make AAC of AAC again took 15 s for a song of 3:26). MP3 only for who is told what comes. Err: this source must be encoded.
fn as_it_is((src, ext, part): Opened, opts: &mut Opts, sink: &mut dyn Write) -> Result<Result<Info, Opened>, String> {
    const PIECE: usize = 16 * 1024;
    /// this much of something else may come before the first MP3 frame
    const SEARCH: usize = 64 * 1024;
    let mp3 = ext.as_deref() == Some("mp3") && opts.told.is_some();
    if !(mp3 || ext.as_deref() == Some("aac")) || part.speed != 1.0 { return Ok(Err((src, ext, part))); }
    let head = if mp3 { 4 } else { 7 };
    let mut a = Ahead { src, buf: Vec::new(), at: 0, keep: false };
    let mut first = None;
    if mp3 {
        a.skip_tag()?;
        a.keep = true;
        let from = a.at;
        while first.is_none() && a.at - from < SEARCH && a.has(head)? {
            first = a.mp3()?;
            if first.is_none() { a.at += 1; }
        }
        if first.is_none() { a.at = from; }
        a.keep = false;
    } else if a.has(head)? { first = adts_frame(a.rest()); }
    let Some(Frame { rate, channels, .. }) = first else {
        let whole = std::io::Cursor::new(a.buf.split_off(a.at)).chain(a.src);
        return Ok(Err((Box::new(ReadOnlySource::new(whole)), ext, part)));
    };
    if let Some(tell) = opts.told.take() { if mp3 { tell("audio/mpeg", "MP3 as it came".into()) } else { tell("audio/aac", "AAC as it came".into()) } }
    let samples = |ms: u64| ms.saturating_mul(rate as u64) / 1000;
    let from = samples(opts.start_ms.max(0) as u64 + part.skip_ms);
    let until = from.saturating_add(samples(longest_ms(part, opts)));
    let (mut at, mut out, mut sent, mut last) = (0u64, Vec::with_capacity(PIECE + 8192), 0u64, Instant::now());
    let (mut lost, mut begun) = (false, false);
    while a.has(head)? {
        let f = if !mp3 { adts_frame(a.rest()) } else if lost { a.mp3()? } else { mp3_frame(a.rest()).filter(|f| f.rate == rate) };
        // something else between two frames: on to the next one
        let Some(f) = f else { a.at += 1; lost = true; continue };
        lost = false;
        // a frame that was cut off is of no use
        if at >= until || !a.has(f.len)? { break; }
        let frame = &a.rest()[..f.len];
        if mp3 && !begun && tells_the_length(frame) {
            if from == 0 && part.len_ms.is_none() { out.extend_from_slice(frame); }
        } else {
            if at + f.samples > from { out.extend_from_slice(frame); }
            at += f.samples;
        }
        begun = true;
        a.at += f.len;
        // a radio station sends no faster than it plays
        if out.len() >= PIECE || !out.is_empty() && last.elapsed().as_millis() >= 200 {
            if sink.write_all(&out).is_err() { out.clear(); break; }
            sent += out.len() as u64;
            out.clear();
            last = Instant::now();
        }
    }
    if sink.write_all(&out).is_ok() { sent += out.len() as u64; }
    Ok(Ok(Info { in_rate: rate, out_rate: rate, channels, bytes_out: sent, filtered: false, mqa: None }))
}

/// The settings of AAC-LC with frames of 1024 samples, as an MP4 file has them: (number of the sample rate, channels)
fn plain_aac(asc: &[u8]) -> Option<(u8, u8)> {
    let (a, b) = (*asc.first()?, *asc.get(1)?);
    let (kind, rate, channels, long) = (a >> 3, (a & 7) << 1 | b >> 7, b >> 3 & 15, b >> 2 & 1);
    (kind == 2 && rate < 13 && (1..8).contains(&channels) && long == 0).then_some((rate, channels))
}

/// AAC in an MP4 file, which nobody can play from the middle of a stream: its frames go out as they are, each with the small
/// header that AAC alone has. None: something else is in the file, and nothing was read.
fn aac_of_mp4(p: &mut Probed, opts: &mut Opts, sink: &mut dyn Write) -> Result<Option<Info>, String> {
    const PIECE: usize = 16 * 1024;
    let c = &p.track.codec_params;
    let Some((rate_nr, channels)) = c.extra_data.as_deref().filter(|_| c.codec == CODEC_TYPE_AAC && p.part.speed == 1.0).and_then(plain_aac) else { return Ok(None) };
    let Some(rate) = c.sample_rate else { return Ok(None) };
    if let Some(tell) = opts.told.take() { tell("audio/aac", "AAC as it came".into()); }
    let mut left = longest_ms(p.part, opts).saturating_mul(rate as u64) / 1000;
    let (mut out, mut sent) = (Vec::with_capacity(PIECE + 8192), 0u64);
    while left > 0 {
        let packet = match p.format.next_packet() {
            Ok(x) if x.track_id() != p.track.id => continue,
            Ok(x) => x,
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(SymError::ResetRequired) => break,
            Err(e) => return Err(format!("demux: {e}")),
        };
        let len = packet.data.len() + 7;
        if len > 0x1FFF { continue; }
        out.extend_from_slice(&[0xFF, 0xF1, 1 << 6 | rate_nr << 2 | channels >> 2, (channels & 3) << 6 | (len >> 11) as u8, (len >> 3) as u8, (len as u8 & 7) << 5 | 0x1F, 0xFC]);
        out.extend_from_slice(&packet.data);
        left = left.saturating_sub(1024);
        if out.len() >= PIECE {
            if sink.write_all(&out).is_err() { out.clear(); break; }
            sent += out.len() as u64;
            out.clear();
        }
    }
    if sink.write_all(&out).is_ok() { sent += out.len() as u64; }
    Ok(Some(Info { in_rate: rate, out_rate: rate, channels: channels as usize, bytes_out: sent, filtered: false, mqa: None }))
}

/// how much of the track is sent. AW_HIFI_MAX_SECS (default 3600): an endless source must not hold a slot forever
fn longest_ms(part: Part, opts: &Opts) -> u64 {
    let max_secs: u64 = std::env::var("AW_HIFI_MAX_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(3600);
    part.len_ms.map_or(u64::MAX, |l| l.saturating_sub(opts.start_ms.max(0) as u64)).min(max_secs.saturating_mul(1000))
}

/// Blocking. Decodes `url` at its native rate, optionally filters, encodes with ffmpeg, writes the encoded bytes to `sink`.
/// Returns when the source ends or the sink fails (client disconnected).
pub fn stream(url: &str, mut opts: Opts, mut sink: Box<dyn Write + Send>) -> Result<Info, String> {
    if !capabilities().ffmpeg { return Err("ffmpeg is not installed on this server".into()); }
    // the original takes a second or two and more traffic: not for the tier that is there to save traffic
    let started = if opts.tier == Tier::Efficient { begin(probe(open_track(url)?, &opts)?, &opts)? } else {
        // to make AAC of an original is work, and who takes MP3 can do without. The max mode does not mind the work
        let (original, real) = open_original(url, opts.start_ms <= 0 && !(opts.tier == Tier::High && opts.told.is_some() && !crate::cpushare::max()))?;
        match original.and_then(|o| probe(o, &opts).and_then(|p| begin(p, &opts)).ok()) {
            Some(s) => s,
            None => {
                let mut found = open_found(url, &real)?;
                let as_it_came = opts.tier == Tier::High && { let mut c = FilterChain::new(48_000); if let Some(cfg) = &opts.configure { cfg(&mut c); } c.is_identity() };
                if as_it_came {
                    found = match as_it_is(found, &mut opts, &mut sink)? { Ok(info) => return Ok(info), Err(f) => f };
                }
                let mut p = probe(found, &opts)?;
                if as_it_came && opts.told.is_some() {
                    if let Some(info) = aac_of_mp4(&mut p, &mut opts, &mut sink)? { return Ok(info); }
                }
                begin(p, &opts)?
            }
        }
    };
    let Started { mut reader, first, rate, ch, codec, from_ms, part } = started;
    if let Some(tell) = opts.told.take() { let (kind, label) = content_type(opts.tier, opts.fmt); tell(kind, label); }
    let mut chain = FilterChain::new(rate);
    if let Some(cfg) = &opts.configure { cfg(&mut chain); }
    let filtered = !chain.is_identity();
    let ch_out = if filtered { 2 } else { ch.clamp(1, 2) };
    let plan = plan(opts.tier, opts.fmt, rate, codec)?;

    // MQA sync-word scan on the RAW decoded samples (before any filter). Only meaningful for stereo sources.
    // Skipped when seeking (the sync word is near the start of the file). Finishes as soon as it has an answer.
    let mut det = (ch == 2 && from_ms == 0).then(mqa::Detector::new);
    let mut mqa_report: Option<mqa::Report> = None;
    if let Some(d) = det.as_mut() {
        if d.push(&first.f32(), ch) { mqa_report = det.take().map(|d| d.finish()); }
    }

    let mut args = s(&["-hide_banner", "-loglevel", "error", "-f", if reader.is_wide && !filtered { "f64le" } else { "f32le" }]);
    // an upload at another speed is put right by reading it at another rate
    args.extend(s(&["-ar", &((rate as f64 * part.speed).round() as u32).to_string(), "-ac", &ch_out.to_string(), "-i", "pipe:0"]));
    args.extend(plan.args.iter().cloned());
    // In pieces of 32 KB. To a pipe ffmpeg sends each AAC frame on its own unless told not to: a second or two of CPU time a song
    args.extend(s(&["-flush_packets", "0", "pipe:1"]));
    let mut child = Command::new("ffmpeg").args(&args)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|e| format!("ffmpeg: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("ffmpeg stdin")?;
    let mut stdout = child.stdout.take().ok_or("ffmpeg stdout")?;
    let stderr = child.stderr.take();

    // pump ffmpeg -> sink. After a sink error keep DRAINING (never block ffmpeg => no deadlock with the stdin writer).
    let dead = Arc::new(AtomicBool::new(false));
    let dead2 = dead.clone();
    let pump = std::thread::spawn(move || -> u64 {
        let mut buf = vec![0u8; 32 * 1024];
        let mut total = 0u64;
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if !dead2.load(Relaxed) {
                        if sink.write_all(&buf[..n]).is_err() { dead2.store(true, Relaxed); } else { total += n as u64; }
                    }
                }
            }
        }
        total
    });
    let err_thread = stderr.map(|mut e| std::thread::spawn(move || { let mut t = String::new(); let _ = e.read_to_string(&mut t); t }));

    let mut bytes: Vec<u8> = Vec::with_capacity(1 << 16);
    let mut tmp: Vec<f32> = Vec::new();
    let mut pending = Some(first);
    let mut failure: Option<String> = None;
    let mut ffmpeg_died = false;
    let max_samples = (longest_ms(part, &opts).saturating_mul(rate as u64) / 1000).saturating_mul(ch.max(1) as u64);
    let mut seen = 0u64;
    loop {
        let samples = match pending.take() {
            Some(x) => x,
            None => match reader.next() {
                Ok(Some((x, _, _))) => {
                    if let Some(d) = det.as_mut() {
                        if d.push(&x.f32(), ch) { mqa_report = det.take().map(|d| d.finish()); }
                    }
                    x
                }
                Ok(None) => break,
                Err(e) => { failure = Some(e); break; }
            },
        };
        seen += samples.len() as u64;
        if dead.load(Relaxed) || seen > max_samples { break; }
        bytes.clear();
        match &samples {
            Wave::Wide(v) if !filtered => for f in v { bytes.extend_from_slice(&f.to_le_bytes()); },
            v => for f in process_block(&v.f32(), ch, filtered, &mut chain, &mut tmp) { bytes.extend_from_slice(&f.to_le_bytes()); },
        }
        if stdin.write_all(&bytes).is_err() { ffmpeg_died = true; break; }
    }
    // the end of the song that the speed filter still holds
    if filtered && failure.is_none() && !ffmpeg_died && !dead.load(Relaxed) && chain.timescale_rest(&mut tmp) {
        chain.process(&mut tmp);
        let bytes: Vec<u8> = tmp.iter().flat_map(|f| f.to_le_bytes()).collect();
        ffmpeg_died = stdin.write_all(&bytes).is_err();
    }
    drop(stdin);
    if dead.load(Relaxed) || failure.is_some() { let _ = child.kill(); }
    let total = pump.join().unwrap_or(0);
    let _ = child.wait();
    let errtxt = err_thread.and_then(|t| t.join().ok()).unwrap_or_default();
    if let Some(e) = failure { return Err(e); }
    if ffmpeg_died && !dead.load(Relaxed) { return Err(format!("ffmpeg stopped: {}", errtxt.trim())); }
    // short tracks: the scan may not have reached a verdict yet - report what it saw
    let mqa_report = mqa_report.or_else(|| det.take().map(|d| d.finish()));
    Ok(Info { in_rate: rate, out_rate: plan.out_rate, channels: ch_out, bytes_out: total, filtered, mqa: mqa_report })
}

/// Decode just enough of `url` (at most ~30 s of audio) to look for the MQA sync word. Blocking.
/// Use for a cheap "is this file MQA?" check without encoding anything.
pub fn probe_mqa(url: &str) -> Result<mqa::Report, String> {
    let (src, ext) = open_url(url)?;
    let mut hint = Hint::new();
    if let Some(e) = ext { hint.with_extension(&e); }
    let mss = MediaSourceStream::new(src, MediaSourceStreamOptions::default());
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|e| format!("probe: {e}"))?;
    let mut format = probed.format;
    let track = format.tracks().iter().find(|t| t.codec_params.codec != CODEC_TYPE_NULL).ok_or("no audio track")?.clone();
    let mut dec = symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("decoder: {e}"))?;
    let track_id = track.id;
    let mut sbuf: Option<SampleBuffer<f32>> = None;
    let mut det = mqa::Detector::new();
    while let Some((x, _rate, ch)) = next_block(&mut format, &mut dec, track_id, &mut sbuf)? {
        if det.push(&x, ch) { break; }
    }
    Ok(det.finish())
}

/// JSON view of a Report for the HTTP API
pub fn mqa_json(r: &mqa::Report) -> Value {
    json!({
        "mqa": r.is_mqa,
        "stereo": r.stereo,
        "syncBit": r.bit_pos,
        "syncFrame": r.sync_frame,
        "rawAfterSync": r.raw_after_sync.map(|v| format!("{v:#010x}")),
        "framesScanned": r.frames_scanned,
        "note": "detection only: MQA unfold/render is not implemented; the file plays as its normal 24-bit core"
    })
}

/// capability report for GET /hifi/tiers
pub fn describe() -> Value {
    let c = capabilities();
    let l = |t, f| content_type(t, f).1;
    json!({
      "ffmpeg": c.ffmpeg, "ffmpegVersion": c.version,
      "tiers": [
        {"id":"efficient","appleName":"High Efficiency (HE-AAC)","output": l(Tier::Efficient, Fmt::Auto),"container":"ADTS (audio/aac)"},
        {"id":"high","appleName":"High Quality (AAC 256 kbps)","output": l(Tier::High, Fmt::Auto),
         "container": if mp3_as_it_is() { "ADTS (audio/aac), or MP3 (audio/mpeg) when the source is MP3: see Content-Type" } else { "ADTS (audio/aac)" }},
        {"id":"lossless","appleName":"Lossless (ALAC up to 24-bit/48 kHz)","output": l(Tier::Lossless, Fmt::Auto),"formats":["flac","alac","wav"],"bitPerfect":"yes when no filter is active and the source is lossless"},
        {"id":"hires","appleName":"Hi-Res Lossless (ALAC up to 24-bit/192 kHz)","output": l(Tier::HiRes, Fmt::Auto),"formats":["flac","alac","wav"],"bitPerfect":"yes when no filter is active and the source is lossless"},
        {"id":"studio","appleName":null,"output": l(Tier::Studio, Fmt::Auto),"formats":["wav","flac","alac"],"bitPerfect":"yes when no filter is active and the source is lossless (flac and alac: up to 24-bit)"}
      ],
      "mqa": {"detect": true, "decode": false},
      "notes": [
        "Not carried by Discord voice (Opus only); this is the web/HTTP output.",
        "A lossy source (MP3, SoundCloud, ...) cannot become better than it is; lossless tiers only preserve what the source has.",
        "Opus sources are not supported on this path yet.",
        "MQA: sources are scanned for the MQA sync word and reported; there is no MQA unfold, the file is passed through as its 24-bit core."
      ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 0.3 s of stereo noise that uses all bits. `tag`: 1 = integer, 3 = float
    fn wav(rate: u32, tag: u16, bytes: u16, sample: impl Fn(u64) -> Vec<u8>) -> (Vec<u8>, Vec<u8>) {
        let (mut data, mut x) = (Vec::new(), 1u64);
        for _ in 0..rate / 10 * 3 * 2 { x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); data.extend(sample(x >> 16)); }
        let mut w = b"RIFF".to_vec();
        w.extend((36 + data.len() as u32).to_le_bytes()); w.extend(b"WAVEfmt "); w.extend(16u32.to_le_bytes());
        w.extend(tag.to_le_bytes()); w.extend(2u16.to_le_bytes()); w.extend(rate.to_le_bytes()); w.extend((rate * bytes as u32 * 2).to_le_bytes());
        w.extend((bytes * 2).to_le_bytes()); w.extend((bytes * 8).to_le_bytes()); w.extend(b"data"); w.extend((data.len() as u32).to_le_bytes());
        w.extend(&data);
        (w, data)
    }

    #[derive(Clone, Default)]
    struct Kept(Arc<Mutex<Vec<u8>>>);
    impl Write for Kept {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> { self.0.lock().unwrap().extend(b); Ok(b.len()) }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }

    fn played(file: Vec<u8>, tier: Tier, fmt: Fmt) -> (Info, Vec<u8>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || while let Ok((mut s, _)) = l.accept() {
            let _ = s.read(&mut [0u8; 4096]);
            let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", file.len()).as_bytes());
            let _ = s.write_all(&file);
        });
        let out = Kept::default();
        let i = stream(&format!("http://127.0.0.1:{port}/a.wav"), Opts { tier, fmt, start_ms: 0, configure: None, told: None }, Box::new(out.clone())).unwrap();
        let v = out.0.lock().unwrap().clone();
        (i, v)
    }

    /// (format tag, rate, bits, samples) of a WAV that was written to a pipe
    fn parts(w: &[u8]) -> (u16, u32, u16, &[u8]) {
        let at = |id: &[u8]| w.windows(4).position(|x| x == id).unwrap() + 8;
        let (f, d) = (at(b"fmt "), at(b"data"));
        let n16 = |i: usize| u16::from_le_bytes([w[i], w[i + 1]]);
        // "extensible": the real tag comes later
        let tag = if n16(f) == 0xFFFE { n16(f + 24) } else { n16(f) };
        (tag, u32::from_le_bytes(w[f + 4..f + 8].try_into().unwrap()), n16(f + 14), &w[d..])
    }

    #[test]
    fn studio_changes_not_a_single_bit() {
        if !capabilities().ffmpeg { eprintln!("no ffmpeg here: not tested"); return; }
        for (rate, tag, bytes, sample) in [
            (768_000, 1, 4, (|x| (x as i32).to_le_bytes().to_vec()) as fn(u64) -> Vec<u8>),
            (384_000, 1, 4, |x| (x as i32).to_le_bytes().to_vec()),
            // louder than full scale, and very quiet: a float file can hold both
            (192_000, 3, 4, |x| ((x as i32 as f32 / 1e9) * if x & 1 == 0 { 1.0 } else { 1e-9 }).to_le_bytes().to_vec()),
            (96_000, 3, 8, |x| (x as i32 as f64 / 1.0e9 / 3.0).to_le_bytes().to_vec()),
        ] {
            let (file, data) = wav(rate, tag, bytes, sample);
            let (i, out) = played(file, Tier::Studio, Fmt::Wav);
            assert_eq!((i.in_rate, i.out_rate, i.filtered), (rate, rate, false));
            let (t, r, bits, got) = parts(&out);
            assert_eq!((t, r, bits), (tag, rate, bytes * 8));
            assert!(got == &data[..], "{rate} Hz, {} bit: samples differ", bytes * 8);
        }
    }

    #[test]
    fn a_song_in_two_parts_of_another_kind_keeps_its_length() {
        if !capabilities().ffmpeg { eprintln!("no ffmpeg here: not tested"); return; }
        let part = |rate: &str, ch: &str| Command::new("ffmpeg").args(["-v", "error", "-f", "lavfi", "-i", &format!("sine=440:r={rate}:d=2"), "-ac", ch, "-c:a", "libmp3lame", "-b:a", "64k", "-write_xing", "0", "-id3v2_version", "0", "-f", "mp3", "-"]).output().unwrap().stdout;
        for (first, then) in [(("44100", "2"), ("44100", "1")), (("44100", "1"), ("48000", "2")), (("48000", "2"), ("32000", "1"))] {
            let (a, b) = (part(first.0, first.1), part(then.0, then.1));
            if a.is_empty() { eprintln!("no MP3 encoder here: not tested"); return; }
            for tier in [Tier::Lossless, Tier::Studio] {
                let (i, out) = played([a.clone(), b.clone()].concat(), tier, Fmt::Wav);
                let (tag, rate, bits, got) = parts(&out);
                assert_eq!((rate.to_string().as_str(), i.channels.to_string().as_str()), first);
                let ms = got.len() as u64 * 8 / bits as u64 / i.channels as u64 * 1000 / rate as u64;
                assert!((3_950..4_150).contains(&ms), "{first:?} then {then:?}: {ms} ms");
                // the tone goes on in the second part, as high as before
                if (tag, bits) != (1, 16) { continue; }
                let v: Vec<i16> = got.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).step_by(i.channels).collect();
                let sec = &v[rate as usize * 5 / 2..rate as usize * 7 / 2];
                let waves = sec.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
                assert!((435..=445).contains(&waves), "{first:?} then {then:?}: {waves} Hz");
            }
        }
    }

    #[test]
    fn the_lossless_original_is_played_when_there_is_one() {
        if !capabilities().ffmpeg { eprintln!("no ffmpeg here: not tested"); return; }
        crate::sources::set_original(|u| u.strip_suffix("/made.wav").map(|b| (format!("{b}/original.wav"), 576_000)));
        let made = wav(48_000, 1, 2, |x| (x as i16).to_le_bytes().to_vec()).0;
        let (fine, data) = wav(96_000, 1, 3, |x| (x as u32).to_le_bytes()[..3].to_vec());
        for (original, stuck, tier, start_ms, rate, why) in [
            (Some(fine.clone()), false, Tier::HiRes, 0, 96_000, "the original"),
            (Some(fine.clone()), false, Tier::Efficient, 0, 48_000, "this tier saves traffic"),
            (Some(fine.clone()), false, Tier::HiRes, 100, 48_000, "a place in the original is found too slowly"),
            (Some(b"<html>not a sound at all</html>".repeat(99)), false, Tier::HiRes, 0, 48_000, "the original is broken"),
            (None, false, Tier::HiRes, 0, 48_000, "the original is gone"),
            (Some(fine.clone()), true, Tier::HiRes, 0, 48_000, "the original is too slow"),
            (Some(fine), false, Tier::HiRes, 0, 48_000, "one was too slow a moment ago"),
        ] {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = l.local_addr().unwrap().port();
            let made = made.clone();
            std::thread::spawn(move || while let Ok((mut s, _)) = l.accept() {
                let mut b = [0u8; 4096];
                let n = s.read(&mut b).unwrap_or(0);
                let file = if b[..n].starts_with(b"GET /original") { original.as_ref() } else { Some(&made) };
                let slow = stuck && file.is_some_and(|f| f.len() != made.len());
                let _ = match file {
                    Some(f) if slow => s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", f.len()).as_bytes()).and_then(|_| s.write_all(&f[..9_000])).map(|_| std::thread::sleep(std::time::Duration::from_secs(6))),
                    Some(f) => s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", f.len()).as_bytes()).and_then(|_| s.write_all(f)),
                    None => s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                };
            });
            let out = Kept::default();
            let i = stream(&format!("http://127.0.0.1:{port}/made.wav"), Opts { tier, fmt: Fmt::Wav, start_ms, told: None, configure: None }, Box::new(out.clone())).unwrap();
            assert_eq!(i.in_rate, rate, "{why}");
            if rate == 96_000 { assert!(parts(&out.0.lock().unwrap()).3 == &data[..]); }
        }
    }

    #[test]
    fn aac_is_not_made_into_aac_again() {
        if !capabilities().ffmpeg { eprintln!("no ffmpeg here: not tested"); return; }
        let aac = Command::new("ffmpeg").args(["-v", "error", "-f", "lavfi", "-i", "sine=440:r=44100:d=3", "-ac", "2", "-c:a", "aac", "-b:a", "128k", "-f", "adts", "-"]).output().unwrap().stdout;
        let frames = |b: &[u8]| { let (mut i, mut v) = (0, Vec::new()); while i + 7 <= b.len() { let n = adts_frame(&b[i..]).unwrap().len; v.push(b[i..i + n].to_vec()); i += n; } v };
        let all = frames(&aac);
        let play = |file: Vec<u8>, mark: &str, tier, start_ms, configure: Option<Configure>| {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = l.local_addr().unwrap().port();
            std::thread::spawn(move || while let Ok((mut s, _)) = l.accept() {
                let _ = s.read(&mut [0u8; 4096]);
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", file.len()).as_bytes()).and_then(|_| s.write_all(&file));
            });
            let out = Kept::default();
            let i = stream(&format!("http://127.0.0.1:{port}/a.aac{mark}"), Opts { tier, fmt: Fmt::Auto, start_ms, configure, told: None }, Box::new(out.clone())).unwrap();
            let v = out.0.lock().unwrap().clone();
            assert_eq!(i.bytes_out, v.len() as u64);
            (i, v)
        };
        let (i, same) = play(aac.clone(), "", Tier::High, 0, None);
        assert!(same == aac && (i.in_rate, i.out_rate, i.channels) == (44_100, 44_100, 2));
        // entered at 1 s, 1 s of a longer file, and a piece of rubbish in the middle and a cut end
        assert!(frames(&play(aac.clone(), "", Tier::High, 1000, None).1) == all[43..]);
        assert!(frames(&play(aac.clone(), "#aw-skip=1000+1000", Tier::High, 0, None).1) == all[43..87]);
        let mut odd = all[..50].concat(); odd.extend(b"rubbish"); odd.extend(all[50..].concat()); odd.truncate(odd.len() - 5);
        assert!(frames(&play(odd, "", Tier::High, 0, None).1) == all[..all.len() - 1]);
        // these need the encoder
        let mut tagged = b"ID3\x04\0\0\0\0\0\x0a\0\0\0\0\0\0\0\0\0\0".to_vec(); tagged.extend(&aac);
        assert!(play(tagged, "", Tier::High, 0, None).1.len() > 10_000);
        assert!(play(aac.clone(), "#aw-skip=0*1.1", Tier::High, 0, None).1 != aac);
        assert!(play(aac.clone(), "", Tier::Efficient, 0, None).1 != aac);
        let (i, louder) = play(aac.clone(), "", Tier::High, 0, Some(Box::new(|c: &mut FilterChain| { c.set("gain.volume", 0.5); c.commit(); })));
        assert!(i.filtered && louder != aac);
    }

    #[test]
    fn who_is_told_gets_mp3_as_it_came() {
        if !capabilities().ffmpeg { eprintln!("no ffmpeg here: not tested"); return; }
        // only a file gets the frame that tells the length
        let f = std::env::temp_dir().join(format!("aw-hifi-{}.mp3", std::process::id()));
        let _ = Command::new("ffmpeg").args(["-nostdin", "-y", "-v", "quiet", "-f", "lavfi", "-i", "sine=440:r=44100:d=3", "-ac", "2", "-c:a", "libmp3lame", "-b:a", "128k", "-id3v2_version", "0"]).arg(&f).status();
        let made = std::fs::read(&f).unwrap_or_default();
        let _ = std::fs::remove_file(&f);
        if made.is_empty() { eprintln!("this ffmpeg makes no MP3: not tested"); return; }
        let frames = |b: &[u8]| { let (mut i, mut v) = (0, Vec::new()); while i + 4 <= b.len() { let n = mp3_frame(&b[i..]).unwrap().len; v.push(b[i..i + n].to_vec()); i += n; } v };
        let all = frames(&made);
        assert!(tells_the_length(&all[0]) && !tells_the_length(&all[1]) && all.len() > 110);
        let play = |file: Vec<u8>, name: &str, start_ms, told: bool, quiet: bool| {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = l.local_addr().unwrap().port();
            std::thread::spawn(move || while let Ok((mut s, _)) = l.accept() {
                let mut b = [0u8; 4096];
                let n = s.read(&mut b).unwrap_or(0);
                // an MP4 file is not read from one end to the other
                let from = String::from_utf8_lossy(&b[..n]).to_ascii_lowercase().split("range: bytes=").nth(1).and_then(|r| r.split('-').next()?.parse().ok()).unwrap_or(0usize).min(file.len());
                let head = format!("206 Partial Content\r\nContent-Range: bytes {from}-{}/{}", file.len() - 1, file.len());
                let _ = s.write_all(format!("HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", file.len() - from).as_bytes()).and_then(|_| s.write_all(&file[from..]));
            });
            let (out, kind) = (Kept::default(), Arc::new(Mutex::new("")));
            let k = kind.clone();
            let opts = Opts { tier: Tier::High, fmt: Fmt::Auto, start_ms, told: told.then(|| Box::new(move |c, _| *k.lock().unwrap() = c) as Told),
                              configure: quiet.then(|| Box::new(|c: &mut FilterChain| { c.set("gain.volume", 0.5); c.commit(); }) as Box<dyn Fn(&mut FilterChain) + Send>) };
            stream(&format!("http://127.0.0.1:{port}/{name}"), opts, Box::new(out.clone())).unwrap();
            let v = out.0.lock().unwrap().clone();
            let kind = *kind.lock().unwrap();
            (kind, v)
        };
        assert!(play(made.clone(), "a.mp3", 0, true, false) == ("audio/mpeg", made.clone()));
        // a tag with a picture in which there is something like a frame, and rubbish and a cut end
        let picture = [&all[5][..60], &[0xFF; 300_000]].concat();
        let n = picture.len();
        let mut odd = [b"ID3\x04\0\0", &[(n >> 21) as u8 & 127, (n >> 14) as u8 & 127, (n >> 7) as u8 & 127, n as u8 & 127][..], &picture, b"\0\0"].concat();
        odd.extend(all[..50].concat()); odd.extend(&all[7][4..44]); odd.extend(all[50..].concat()); odd.truncate(odd.len() - 5);
        assert!(frames(&play(odd, "a.mp3", 0, true, false).1) == all[..all.len() - 1]);
        // entered at 1 s, and 1 s of a longer file: the frame about the whole file would be wrong
        assert!(frames(&play(made.clone(), "a.mp3", 1000, true, false).1) == all[39..]);
        assert!(frames(&play(made.clone(), "a.mp3#aw-skip=1000+1000", 0, true, false).1) == all[39..78]);
        // AAC in an MP4 file, with its index at the start, and in fragments
        let aac = Command::new("ffmpeg").args(["-v", "error", "-f", "lavfi", "-i", "sine=440:r=44100:d=3", "-ac", "2", "-c:a", "aac", "-b:a", "128k", "-f", "adts", "-"]).output().unwrap().stdout;
        let plain = |b: &[u8]| { let (mut i, mut v) = (0, Vec::new()); while i + 7 <= b.len() { let n = adts_frame(&b[i..]).unwrap().len; v.push(b[i + 7..i + n].to_vec()); i += n; } v };
        // the second is made of the first: the settings of the AAC have to be known when the head of a file in fragments is written
        let mut before = aac.clone();
        for flags in ["faststart", "frag_keyframe+empty_moov"] {
            let (a, m) = (f.with_extension("before"), f.with_extension("m4a"));
            std::fs::write(&a, &before).unwrap();
            let _ = Command::new("ffmpeg").args(["-nostdin", "-y", "-v", "quiet", "-i"]).arg(&a).args(["-c", "copy", "-bsf:a", "aac_adtstoasc", "-movflags", flags]).arg(&m).status();
            let file = std::fs::read(&m).unwrap();
            for p in [a, m] { let _ = std::fs::remove_file(p); }
            assert_eq!(file.windows(4).any(|w| w == b"moof"), flags != "faststart");
            before = file.clone();
            let (kind, b) = play(file.clone(), "a.m4a", 0, true, false);
            assert!(kind == "audio/aac" && plain(&b) == plain(&aac), "{flags}");
            assert_eq!(adts_frame(&b).map(|f| (f.samples, f.rate, f.channels)), Some((1024, 44_100, 2)));
            // nobody was told: as always
            assert!(plain(&play(file, "a.m4a", 0, false, false).1) != plain(&aac));
        }
        // these are encoded, and that is what is said
        let aac = |b: &[u8]| adts_frame(b).is_some();
        let (kind, b) = play(made.clone(), "a.mp3", 0, false, false);
        assert!(kind.is_empty() && aac(&b), "nobody was told: AAC, as always");
        let (kind, b) = play(made.clone(), "a.mp3", 0, true, true);
        assert!(kind == "audio/aac" && aac(&b), "with a filter");
        let (kind, b) = play(wav(44_100, 1, 2, |x| (x as i16 / 4).to_le_bytes().to_vec()).0, "a.mp3", 0, true, false);
        assert!(kind == "audio/aac" && aac(&b), "it only said it was MP3");
    }

    #[test]
    fn the_other_tiers_are_as_they_were() {
        if !capabilities().ffmpeg { eprintln!("no ffmpeg here: not tested"); return; }
        let s24 = |x: u64| (x as u32).to_le_bytes()[..3].to_vec();
        let (file, data) = wav(192_000, 1, 3, s24);
        let (_, out) = played(file, Tier::HiRes, Fmt::Wav);
        let (t, r, bits, got) = parts(&out);
        assert_eq!((t, r, bits), (1, 192_000, 24));
        assert!(got == &data[..]);
        let (file, _) = wav(384_000, 1, 3, s24);
        assert_eq!(played(file.clone(), Tier::HiRes, Fmt::Flac).0.out_rate, 192_000);
        assert_eq!(played(file.clone(), Tier::Lossless, Fmt::Flac).0.out_rate, 48_000);
        let (i, flac) = played(file, Tier::Studio, Fmt::Flac);
        assert!(i.out_rate == 384_000 && flac.starts_with(b"fLaC"));
        // STREAMINFO: 20 bits of rate, 3 of channels, 5 of depth
        assert_eq!((flac[18] as u32) << 12 | (flac[19] as u32) << 4 | flac[20] as u32 >> 4, 384_000);
        assert_eq!(((flac[20] & 1) << 4 | flac[21] >> 4) + 1, 24);
    }
}
