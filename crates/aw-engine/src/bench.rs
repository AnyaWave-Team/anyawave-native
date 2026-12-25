//! Antutu benchmark room: the SAME audio path a real player runs, packaged so thousands of rooms can share a
//! few worker threads (the production path uses one OS thread per playing track, which cannot reach 100,000).
//!
//! Per 20 ms (or 10 / 5 ms, AW_FRAME_MS) packet every room really does:
//!   1. decode      Opus source -> libopus decoder        |  44.1 kHz WAV source -> symphonia + rubato resampler
//!   2. crossfade   two sources decoded and mixed with the production `crossfade::mix_block` near the end of a track
//!   3. DSP         time-scale pre-stage + the C++ filter chain (EQ, reverb, echo, compressor, limiter ...)
//!   4. encode      libopus, same settings as the production producer (`producer::cfg()`)
//! Nothing is cached or replayed: every packet comes out of a live decoder + live filters + a live encoder.
//!
//! The audio itself is synthesised once at start-up (a musical loop: chords, bass, kick, hats, arpeggio) and
//! compressed with libopus / written as WAV, so the benchmark needs no audio files and no network.
use crate::{crossfade, dsp::FilterChain, framemode, producer};
use audiopus_sys as opus;
use rubato::{FftFixedIn, Resampler};
use std::io::Cursor;
use std::sync::Arc;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

pub const MAX_PACKET: usize = producer::MAX_PACKET;
/// frames (per channel, 48 kHz) pulled from the sources per step: one 20 ms Opus packet
const CHUNK: usize = 960;

// libopus ctl numbers (same constants as producer.rs)
const OPUS_APPLICATION_AUDIO: i32 = 2049;
const OPUS_APPLICATION_RESTRICTED_LOWDELAY: i32 = 2051;
const OPUS_SET_BITRATE: i32 = 4002;
const OPUS_SET_VBR: i32 = 4006;
const OPUS_SET_COMPLEXITY: i32 = 4010;
const OPUS_SET_SIGNAL: i32 = 4024;
const OPUS_SET_MAX_BANDWIDTH: i32 = 4004;
const OPUS_SET_VBR_CONSTRAINT: i32 = 4020;
const OPUS_SET_LSB_DEPTH: i32 = 4036;
const OPUS_BANDWIDTH_FULLBAND: i32 = 1105;
const OPUS_SIGNAL_MUSIC: i32 = 3002;

// ---------------------------------------------------------------- libopus wrappers
struct OpusEnc(*mut opus::OpusEncoder);
unsafe impl Send for OpusEnc {}
impl OpusEnc {
    /// identical settings to the production producer (bitrate / complexity / VBR / fullband / music)
    fn new() -> Result<Self, String> {
        let cfg = producer::cfg();
        let mut err: i32 = 0;
        let app = if framemode::lowdelay() { OPUS_APPLICATION_RESTRICTED_LOWDELAY } else { OPUS_APPLICATION_AUDIO };
        let p = unsafe { opus::opus_encoder_create(48000, 2, app, &mut err) };
        if p.is_null() || err != 0 { return Err(format!("opus_encoder_create failed ({err})")); }
        unsafe {
            opus::opus_encoder_ctl(p, OPUS_SET_BITRATE, cfg.bitrate);
            opus::opus_encoder_ctl(p, OPUS_SET_VBR, 1i32);
            opus::opus_encoder_ctl(p, OPUS_SET_COMPLEXITY, cfg.complexity);
            opus::opus_encoder_ctl(p, OPUS_SET_MAX_BANDWIDTH, OPUS_BANDWIDTH_FULLBAND);
            opus::opus_encoder_ctl(p, OPUS_SET_LSB_DEPTH, 24i32);
            if cfg.unconstrained_vbr { opus::opus_encoder_ctl(p, OPUS_SET_VBR_CONSTRAINT, 0i32); }
            opus::opus_encoder_ctl(p, OPUS_SET_SIGNAL, OPUS_SIGNAL_MUSIC);
        }
        Ok(Self(p))
    }
    fn encode(&mut self, pcm: &[f32], frame: usize, out: &mut [u8]) -> i32 {
        unsafe { opus::opus_encode_float(self.0, pcm.as_ptr(), frame as i32, out.as_mut_ptr(), out.len() as i32) }
    }
}
impl Drop for OpusEnc { fn drop(&mut self) { unsafe { opus::opus_encoder_destroy(self.0) } } }

struct OpusDec(*mut opus::OpusDecoder);
unsafe impl Send for OpusDec {}
impl OpusDec {
    fn new() -> Result<Self, String> {
        let mut err: i32 = 0;
        let p = unsafe { opus::opus_decoder_create(48000, 2, &mut err) };
        if p.is_null() || err != 0 { return Err(format!("opus_decoder_create failed ({err})")); }
        Ok(Self(p))
    }
    fn decode(&mut self, pkt: &[u8], out: &mut [f32]) -> i32 {
        unsafe { opus::opus_decode_float(self.0, pkt.as_ptr(), pkt.len() as i32, out.as_mut_ptr(), (out.len() / 2) as i32, 0) }
    }
}
impl Drop for OpusDec { fn drop(&mut self) { unsafe { opus::opus_decoder_destroy(self.0) } } }

/// Number of 48 kHz samples per channel one Opus packet holds (negative = not a valid Opus packet).
/// The benchmark receiver uses it to prove every datagram carries a real, decodable Opus packet.
pub fn opus_packet_samples(pkt: &[u8]) -> i32 {
    if pkt.is_empty() { return -1; }
    unsafe { opus::opus_packet_get_nb_samples(pkt.as_ptr(), pkt.len() as i32, 48000) }
}

// ---------------------------------------------------------------- resampler (same as producer.rs)
struct Resamp { r: FftFixedIn<f32>, planar: [Vec<f32>; 2] }
impl Resamp {
    fn new(rate: u32) -> Result<Self, String> {
        let r = FftFixedIn::<f32>::new(rate as usize, 48000, 1024, 2, 2).map_err(|e| e.to_string())?;
        Ok(Self { r, planar: [Vec::new(), Vec::new()] })
    }
    fn process(&mut self, stereo: &[f32], out: &mut Vec<f32>) {
        for f in stereo.chunks_exact(2) { self.planar[0].push(f[0]); self.planar[1].push(f[1]); }
        loop {
            let need = self.r.input_frames_next();
            if self.planar[0].len() < need { break; }
            let chunk = [self.planar[0][..need].to_vec(), self.planar[1][..need].to_vec()];
            self.planar[0].drain(..need);
            self.planar[1].drain(..need);
            if let Ok(o) = self.r.process(&chunk[..], None) {
                for i in 0..o[0].len() { out.push(o[0][i]); out.push(o[1][i]); }
            }
        }
    }
}

// ---------------------------------------------------------------- the test music
/// Deterministic musical loop (chords + bass + kick + hats + arpeggio), interleaved stereo, peak 0.8.
fn synth(rate: u32, secs: u32) -> Vec<f32> {
    let n = rate as usize * secs as usize;
    let sr = rate as f32;
    let mut out = vec![0f32; n * 2];
    let bpm = 124.0f32;
    let beat = sr * 60.0 / bpm;
    // A minor, F, C, G (root, third, fifth in Hz)
    let chords: [[f32; 3]; 4] = [[220.0, 261.63, 329.63], [174.61, 220.0, 261.63], [261.63, 329.63, 392.0], [196.0, 246.94, 293.66]];
    let arp: [f32; 8] = [1.0, 1.5, 2.0, 1.5, 1.25, 1.875, 2.5, 1.875];
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
    let tau = std::f32::consts::TAU;
    for i in 0..n {
        let t = i as f32 / sr;
        let bp = i as f32 / beat;                       // position in beats
        let bar = (bp / 4.0) as usize;
        let ch = &chords[bar % 4];
        let in_beat = bp.fract();
        // pad: 3 detuned voices with 3 harmonics, slow tremolo
        let trem = 0.85 + 0.15 * (tau * 0.25 * t).sin();
        let (mut l, mut r) = (0.0f32, 0.0f32);
        for &f in ch {
            for (h, a) in [(1.0f32, 1.0f32), (2.0, 0.45), (3.0, 0.25)] {
                l += a * (tau * f * h * 0.997 * t).sin();
                r += a * (tau * f * h * 1.003 * t).sin();
            }
        }
        l *= 0.045 * trem;
        r *= 0.045 * trem;
        // bass: sub sine with a decay each beat
        let bass = (tau * ch[0] * 0.5 * t).sin() * (0.30 * (-in_beat * 2.2).exp());
        l += bass;
        r += bass;
        // kick on every beat: pitch sweep 130 -> 45 Hz
        let kt = in_beat * 60.0 / bpm;
        let kick = (tau * (45.0 * kt + 85.0 * (1.0 - (-kt * 30.0).exp()) / 30.0)).sin() * (-kt * 16.0).exp() * 0.55;
        l += kick;
        r += kick;
        // hats on the off-beat: highpassed noise
        rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17;
        let noise = ((rng >> 40) as f32 / 8_388_608.0) - 1.0;
        let off = (bp + 0.5).fract() * 60.0 / bpm;
        let hat = noise * (-off * 55.0).exp() * 0.12;
        l += hat * 0.8;
        r += hat * 1.2;
        // arpeggio on 8th notes, saw-ish (6 harmonics), alternating pan
        let e = (bp * 2.0) as usize;
        let ef = (bp * 2.0).fract() * 30.0 / bpm;
        let f0 = ch[0] * 2.0 * arp[e % 8];
        let mut lead = 0.0f32;
        for h in 1..=6 { lead += (tau * f0 * h as f32 * t).sin() / h as f32; }
        lead *= (-ef * 9.0).exp() * 0.07;
        if e % 2 == 0 { l += lead * 1.3; r += lead * 0.7; } else { l += lead * 0.7; r += lead * 1.3; }
        out[2 * i] = l;
        out[2 * i + 1] = r;
    }
    let peak = out.iter().fold(0.0f32, |m, &v| m.max(v.abs())).max(1e-6);
    let g = 0.8 / peak;
    for v in out.iter_mut() { *v *= g; }
    out
}

/// The shared, read-only audio every room plays (built once per benchmark run).
pub struct Clips {
    /// 20 ms Opus packets (48 kHz stereo, 128 kbps, complexity 10)
    opus: Vec<Vec<u8>>,
    /// 16-bit stereo 44.1 kHz WAV file (needs the resampler)
    wav: Arc<[u8]>,
    pub secs: u32,
}

impl Clips {
    pub fn generate(secs: u32) -> Result<Self, String> {
        let secs = secs.clamp(10, 120);
        // --- Opus clip: encode the 48 kHz synth with libopus
        let pcm = synth(48_000, secs);
        let mut enc_err = 0i32;
        let enc = unsafe { opus::opus_encoder_create(48000, 2, OPUS_APPLICATION_AUDIO, &mut enc_err) };
        if enc.is_null() || enc_err != 0 { return Err(format!("opus_encoder_create failed ({enc_err})")); }
        unsafe {
            opus::opus_encoder_ctl(enc, OPUS_SET_BITRATE, 128_000i32);
            opus::opus_encoder_ctl(enc, OPUS_SET_COMPLEXITY, 10i32);
            opus::opus_encoder_ctl(enc, OPUS_SET_SIGNAL, OPUS_SIGNAL_MUSIC);
        }
        let mut packets = Vec::with_capacity(pcm.len() / (CHUNK * 2));
        let mut buf = [0u8; MAX_PACKET];
        for fr in pcm.chunks_exact(CHUNK * 2) {
            let n = unsafe { opus::opus_encode_float(enc, fr.as_ptr(), CHUNK as i32, buf.as_mut_ptr(), buf.len() as i32) };
            if n <= 0 { unsafe { opus::opus_encoder_destroy(enc) }; return Err(format!("opus_encode_float failed ({n})")); }
            packets.push(buf[..n as usize].to_vec());
        }
        unsafe { opus::opus_encoder_destroy(enc) };

        // --- WAV clip: 44.1 kHz, 16-bit
        let pcm44 = synth(44_100, secs);
        let data_len = (pcm44.len() * 2) as u32;
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());          // PCM
        wav.extend_from_slice(&2u16.to_le_bytes());          // channels
        wav.extend_from_slice(&44_100u32.to_le_bytes());
        wav.extend_from_slice(&(44_100u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for &s in &pcm44 { wav.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes()); }
        Ok(Self { opus: packets, wav: wav.into(), secs })
    }

    /// bytes of compressed audio kept in memory (for the report)
    pub fn bytes(&self) -> usize { self.opus.iter().map(|p| p.len()).sum::<usize>() + self.wav.len() }
}

// ---------------------------------------------------------------- one audio source (a track being played)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SrcKind { Opus, Wav }
impl SrcKind { fn other(self) -> Self { match self { SrcKind::Opus => SrcKind::Wav, SrcKind::Wav => SrcKind::Opus } } }

enum Inner {
    Opus { clips: Arc<Clips>, dec: OpusDec, idx: usize },
    Wav { fmt: Box<dyn FormatReader>, dec: Box<dyn Decoder>, track_id: u32, rs: Resamp, sb: Option<SampleBuffer<f32>> },
}

struct Src {
    inner: Inner,
    fifo: Vec<f32>,   // decoded stereo 48 kHz waiting to be used
    pulled: u64,      // frames handed out (48 kHz) = position in the track
    limit: u64,       // track length in frames
    eof: bool,
}

impl Src {
    fn new(kind: SrcKind, clips: &Arc<Clips>, limit_frames: u64, already_played: u64) -> Result<Self, String> {
        let inner = match kind {
            SrcKind::Opus => Inner::Opus { clips: clips.clone(), dec: OpusDec::new()?, idx: 0 },
            SrcKind::Wav => {
                let mss = MediaSourceStream::new(Box::new(Cursor::new(clips.wav.clone())), Default::default());
                let mut hint = Hint::new();
                hint.with_extension("wav");
                let probed = symphonia::default::get_probe()
                    .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
                    .map_err(|e| format!("wav probe: {e}"))?;
                let fmt = probed.format;
                let track = fmt.tracks().iter().find(|t| t.codec_params.codec != CODEC_TYPE_NULL).ok_or("wav: no audio track")?;
                let rate = track.codec_params.sample_rate.unwrap_or(44_100);
                let track_id = track.id;
                let dec = symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default()).map_err(|e| format!("wav decoder: {e}"))?;
                Inner::Wav { fmt, dec, track_id, rs: Resamp::new(rate)?, sb: None }
            }
        };
        Ok(Self { inner, fifo: Vec::with_capacity(CHUNK * 8), pulled: already_played, limit: limit_frames, eof: false })
    }

    /// decode one more packet into `fifo`; false when the source is exhausted
    fn decode_more(&mut self) -> bool {
        match &mut self.inner {
            Inner::Opus { clips, dec, idx } => {
                if *idx >= clips.opus.len() { return false; }
                let mut pcm = [0f32; CHUNK * 2];
                let n = dec.decode(&clips.opus[*idx], &mut pcm);
                *idx += 1;
                if n > 0 { self.fifo.extend_from_slice(&pcm[..n as usize * 2]); }
                true
            }
            Inner::Wav { fmt, dec, track_id, rs, sb } => loop {
                let packet = match fmt.next_packet() { Ok(p) => p, Err(_) => return false };
                if packet.track_id() != *track_id { continue; }
                let decoded = match dec.decode(&packet) { Ok(d) => d, Err(_) => continue };
                let s = sb.get_or_insert_with(|| SampleBuffer::<f32>::new(decoded.capacity() as u64, *decoded.spec()));
                s.copy_interleaved_ref(decoded);
                rs.process(s.samples(), &mut self.fifo);
                return true;
            },
        }
    }

    /// hand out exactly `n` frames (zero padded if the source ended early)
    fn take(&mut self, n: usize, out: &mut [f32]) {
        while self.fifo.len() < n * 2 && !self.eof {
            if !self.decode_more() { self.eof = true; }
        }
        let have = (self.fifo.len() / 2).min(n);
        out[..have * 2].copy_from_slice(&self.fifo[..have * 2]);
        for v in &mut out[have * 2..n * 2] { *v = 0.0; }
        self.fifo.drain(..have * 2);
        self.pulled += n as u64;
    }

    fn remaining(&self) -> u64 { self.limit.saturating_sub(self.pulled) }
}

// ---------------------------------------------------------------- scratch buffers shared by the rooms of one worker
pub struct Scratch {
    a: Vec<f32>,
    b: Vec<f32>,
    mixed: Vec<f32>,
    ts: Vec<f32>,
    frame: Vec<f32>,
}
impl Scratch {
    pub fn new() -> Self {
        Self { a: vec![0.0; CHUNK * 2], b: vec![0.0; CHUNK * 2], mixed: vec![0.0; CHUNK * 2], ts: Vec::new(), frame: vec![0.0; CHUNK * 2] }
    }
}
impl Default for Scratch { fn default() -> Self { Self::new() } }

// ---------------------------------------------------------------- the room
pub struct RoomSpec {
    /// kind of the first track; the next one is always the other kind (so both decode paths keep running)
    pub first: SrcKind,
    /// length of a track in ms (the first one is shortened by `phase_ms` so rooms do not fade at the same moment)
    pub track_ms: u32,
    pub phase_ms: u32,
    /// crossfade length in ms (0 = gapless hand-over without mixing)
    pub fade_ms: u32,
}

#[derive(Default, Clone, Copy, Debug)]
pub struct RoomCounters { pub packets: u64, pub crossfades: u32, pub handoffs: u32 }

pub struct RoomPipe {
    clips: Arc<Clips>,
    chain: FilterChain,
    enc: OpusEnc,
    acc: Vec<f32>,
    fs: usize,
    cur: Src,
    cur_kind: SrcKind,
    next: Option<Src>,
    fade_pos: u64,
    fade_frames: u64,
    track_frames: u64,
    pub counters: RoomCounters,
}

impl RoomPipe {
    pub fn new(clips: &Arc<Clips>, chain: FilterChain, spec: &RoomSpec) -> Result<Self, String> {
        let track_frames = spec.track_ms as u64 * 48;
        let first_len = track_frames.saturating_sub(spec.phase_ms as u64 * 48).max(CHUNK as u64 * 4);
        let fs = framemode::frame_samples();
        Ok(Self {
            clips: clips.clone(),
            chain,
            enc: OpusEnc::new()?,
            acc: Vec::with_capacity(CHUNK * 6),
            fs,
            cur: Src::new(spec.first, clips, first_len, 0)?,
            cur_kind: spec.first,
            next: None,
            fade_pos: 0,
            fade_frames: spec.fade_ms as u64 * 48,
            track_frames,
            counters: RoomCounters::default(),
        })
    }

    /// 48 kHz stereo audio of the room, CHUNK frames, with the crossfade / gapless hand-over applied
    fn read_chunk(&mut self, sc: &mut Scratch) -> Result<(), String> {
        if self.next.is_none() && self.cur.remaining() <= self.fade_frames.max(CHUNK as u64) {
            self.next = Some(Src::new(self.cur_kind.other(), &self.clips, self.track_frames, 0)?);
            self.fade_pos = 0;
        }
        match self.next.as_mut() {
            Some(nx) if self.fade_frames > 0 => {
                self.cur.take(CHUNK, &mut sc.a);
                nx.take(CHUNK, &mut sc.b);
                crossfade::mix_block(&sc.a[..CHUNK * 2], &sc.b[..CHUNK * 2], &mut sc.mixed[..CHUNK * 2], self.fade_pos as usize, self.fade_frames as usize, 1.0);
                self.fade_pos += CHUNK as u64;
                if self.fade_pos >= self.fade_frames {
                    self.cur = self.next.take().expect("next exists");
                    self.cur_kind = self.cur_kind.other();
                    self.counters.crossfades += 1;
                }
            }
            Some(_) => {
                // no mixing: hard gapless hand-over when the current track is used up
                if self.cur.remaining() <= CHUNK as u64 {
                    self.cur.take(CHUNK, &mut sc.mixed);
                    self.cur = self.next.take().expect("next exists");
                    self.cur_kind = self.cur_kind.other();
                    self.counters.handoffs += 1;
                } else {
                    self.cur.take(CHUNK, &mut sc.mixed);
                }
            }
            None => self.cur.take(CHUNK, &mut sc.mixed),
        }
        Ok(())
    }

    /// Produce the next Opus packet (`framemode::frame_ms()` of audio). Returns (bytes, samples per channel).
    pub fn next_packet(&mut self, sc: &mut Scratch, out: &mut [u8]) -> Result<(usize, u16), String> {
        let n = self.fs * 2;
        while self.acc.len() < n {
            self.read_chunk(sc)?;
            // variable-length pre-stage (speed / pitch / rate), bypassed when inactive: same as the production Pipe::feed
            if self.chain.timescale(&sc.mixed[..CHUNK * 2], &mut sc.ts) {
                self.acc.extend_from_slice(&sc.ts);
            } else {
                self.acc.extend_from_slice(&sc.mixed[..CHUNK * 2]);
            }
        }
        sc.frame[..n].copy_from_slice(&self.acc[..n]);
        self.acc.drain(..n);
        self.chain.process(&mut sc.frame[..n]);
        let len = self.enc.encode(&sc.frame[..n], self.fs, out);
        if len <= 0 { return Err(format!("opus encode failed ({len})")); }
        self.counters.packets += 1;
        Ok((len as usize, self.fs as u16))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clips() -> Arc<Clips> { Arc::new(Clips::generate(10).expect("clips")) }

    #[test]
    fn synth_is_loud_and_not_silent() {
        let s = synth(48_000, 2);
        let rms = (s.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / s.len() as f64).sqrt();
        assert!(rms > 0.05 && rms < 0.8, "rms {rms}");
    }

    #[test]
    fn both_source_kinds_decode_to_real_audio() {
        let c = clips();
        for kind in [SrcKind::Opus, SrcKind::Wav] {
            let mut s = Src::new(kind, &c, 48_000 * 8, 0).unwrap();
            let mut buf = vec![0f32; CHUNK * 2];
            let mut energy = 0f64;
            for _ in 0..100 { s.take(CHUNK, &mut buf); energy += buf.iter().map(|v| (*v as f64).powi(2)).sum::<f64>(); }
            assert!(energy > 1.0, "{kind:?} decoded silence");
        }
    }

    #[test]
    fn room_makes_valid_opus_packets_and_crosses_over() {
        let c = clips();
        let mut chain = FilterChain::new(48_000);
        chain.set("gain.volume", 1.0);
        chain.commit();
        let spec = RoomSpec { first: SrcKind::Opus, track_ms: 4_000, phase_ms: 0, fade_ms: 1_000 };
        let mut room = RoomPipe::new(&c, chain, &spec).unwrap();
        let mut sc = Scratch::new();
        let mut out = [0u8; MAX_PACKET];
        for _ in 0..(12_000 / crate::framemode::frame_ms()) {   // 12 s of audio: several crossfades
            let (len, samples) = room.next_packet(&mut sc, &mut out).unwrap();
            assert!(len > 0);
            assert_eq!(opus_packet_samples(&out[..len]), samples as i32);
        }
        assert!(room.counters.crossfades >= 2, "crossfades {}", room.counters.crossfades);
    }
}
