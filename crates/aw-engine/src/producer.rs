//! Producer: source -> demux/decode -> stereo f32 48 kHz -> filters -> Opus 20 ms packets -> SPSC ring.
//!
//! * Frame mode (see `framemode.rs`): packets are 20 ms (basic, default), 10 ms or 5 ms (AW_FRAME_MS). In the short modes
//!   the encoder is fed 480- or 240-sample blocks. Every `Packet` says how long it is (`samples`) so the voice
//!   sender can keep RTP time exact even when 20 ms passthrough packets and short packets are mixed.
//! * Opus sources (webm/ogg) with NO active filter and 20 ms stereo packets are forwarded untouched
//!   (`passthrough = true`): zero decode, zero encode, zero resample. In the short modes this shortcut is off
//!   unless AW_10MS_PASSTHROUGH=1 / AW_5MS_PASSTHROUGH=1 (otherwise the packets would not be short).
//! * Everything else: symphonia decode (or libopus decode for Opus) -> rubato resample -> C++ filter
//!   chain -> libopus encode (128 kbps VBR, music).
//! * Seek: producer bumps `Control::epoch`; the consumer drops packets whose epoch is stale, so the
//!   SPSC ring never needs to be flushed from the wrong side.
//!
//! Crossfade / gapless (see `crossfade.rs` for the maths):
//! * The owner queues the NEXT track with `Control::set_next`. One producer thread then plays both tracks
//!   back to back through the SAME encoder + ring, so there is never a gap and never a second encoder.
//! * ~15 s + fade length before the end a tiny loader thread opens the next track and decodes its first
//!   seconds (trims leading silence, measures loudness). Nothing is decoded twice and nothing runs earlier.
//! * Only during the fade (default 6 s) two tracks are decoded and mixed; Opus passthrough pauses for that
//!   window (the Opus decoder is warmed up 2 s earlier so the switch is clean) and resumes afterwards.
//! * `Control::request_skip` = manual skip: quick fade (<= 2.5 s) into the queued track.
//! * Hand-offs are reported through `Control::on_handoff`, and `Control::track_seq` counts them.
use crate::say;
use crate::cpushare;
use crate::downmix;
use crate::framemode;
use crate::lightenc::{self, LightEnc};
use crate::resample::{AnyRate, Care};
use crate::songs;
use crate::sources::Part;
use crate::vlog;
use crate::crossfade::{self, apply_fade_in, leading_silence_frames, mix_block, plan, rms_db, Level, PlanIn, Silence};
use audiopus_sys as opus;
use rtrb::{Consumer, Producer, RingBuffer};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering::{Acquire, Relaxed, Release, SeqCst}};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use symphonia::core::audio::{AudioBufferRef, SampleBuffer, Signal};
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL, CODEC_TYPE_OPUS};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

pub const MAX_PACKET: usize = 1275;
pub const FRAME_SAMPLES: usize = 960; // per channel, 20 ms @ 48 kHz
pub const RING_FRAMES: usize = framemode::RING_20; // capacity in 20 ms mode (about 1.3 s); the short modes have more slots (same duration). Actual fill target = AW_BUFFER_MS
/// What a host that cannot keep up writes, whatever the preset
const HURRIED_BITRATE: i64 = 128_000;
/// the same in the max mode: complexity 0 takes little time at any bitrate
const HURRIED_BITRATE_MAX: i64 = 320_000;

/// Runtime tuning (env vars) so one binary fits both a 0.1-vCPU free host and a big VPS.
///   AW_FRAME_MS   20 (default, basic), 10 (low-latency) or 5 (ultra-low-latency): length of every Opus packet sent to Discord
///   AW_BITRATE    Opus bitrate in bit/s, 6000..510000 (default 192000, 144000 on a small host). Opus is the ONLY codec Discord voice accepts.
///                 In the short modes the preset bitrate gets AW_10MS_BOOST / AW_5MS_BOOST percent more (default 15 / 40); an explicit AW_BITRATE is used as is.
///   AW_BUFFER_MS  how far ahead the producer fills the ring (default 1000). Bigger = survives CPU throttling.
///   AW_ADAPTIVE   1 (default) = lower Opus complexity, and at last the bitrate of a preset, automatically while the buffer is draining.
///   AW_CROSSFADE_MS    default crossfade length for new players, 0 = off (default 0). Max 12000.
///   AW_CROSSFADE_MODE  smart (default) | fixed   (fixed = plain equal-power fade, no silence/loudness logic)
///   AW_XF_HANDBACK     1 (default) = go back to Opus passthrough after a fade, 0 = keep re-encoding that track
pub struct Config {
    pub bitrate: i32, pub hurried_bitrate: i32, pub complexity: i32, pub target_ahead: usize, pub burst: usize, pub adaptive: bool,
    /// the light mode's own encoder instead of libopus
    pub own: bool,
}
fn env_i(k: &str, d: i64) -> i64 { std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d) }
pub fn cfg() -> &'static Config {
    static C: OnceLock<Config> = OnceLock::new();
    C.get_or_init(|| {
      // AW_QUALITY: eco | balanced (default) | high | max   (AW_BITRATE overrides the bitrate)
      // Bits are cheap and complexity is dear. Noise above what the ear masks, and time of the encoder, 6 songs:
      //   128 kbit/s, complexity 4: 17.9 % of the bands, 0.66 % of a core     192 kbit/s, complexity 1: 3.8 %, 0.62 %
      //   192 kbit/s, complexity 9:  3.7 %,              1.42 %               256 kbit/s, complexity 5: 1.2 %, 0.94 %
      //   320 kbit/s, complexity 1:  0.8 %,              0.64 %               510 kbit/s, complexity 1: 0.04 %, 0.81 %
      //   192 kbit/s, complexity 0:  3.8 %,              0.49 %               128 kbit/s, complexity 0: 22 %, 0.40 %
      let (br, cx) = match std::env::var("AW_QUALITY").unwrap_or_default().as_str() {
          // one switch for all of it, whatever AW_QUALITY says
          _ if cpushare::max() => (510_000, 10),
          _ if cpushare::light() => (if cpushare::small() { 144_000 } else { 192_000 }, 0),
          "eco" => (64_000, 1),
          "high" => (320_000, 1),
          // all that Opus can: 1275 bytes in 20 ms. There is nothing left for a higher complexity to improve
          "max" => (510_000, 1),
          // a small host: three packets of this size still fit into one datagram (AW_PACKET_MS=60)
          _ if cpushare::small() => (144_000, 1),
          _ => (192_000, 1),
      };
      let fm = framemode::settings();
      let boosted = |b: i64| b * (100 + framemode::boost_pct() as i64) / 100;   // short frames: pay back the extra side info
      let (bitrate, hurried) = match std::env::var("AW_BITRATE").ok().and_then(|v| v.parse::<i64>().ok()) {
          Some(b) => (b, b),                                              // explicit: used exactly as given
          None => (boosted(br), boosted(br.min(if cpushare::max() { HURRIED_BITRATE_MAX } else { HURRIED_BITRATE }))),
      };
      let ta = ((env_i("AW_BUFFER_MS", 1000) / fm.frame_ms as i64).clamp(5, (framemode::ring_frames() - 2) as i64)) as usize;
      Config {
        bitrate: bitrate.clamp(6_000, 510_000) as i32,
        hurried_bitrate: hurried.clamp(6_000, 510_000) as i32,
        complexity: env_i("AW_COMPLEXITY", cx).clamp(0, 10) as i32,
        target_ahead: ta,
        // refill when ~160 ms have drained. In the light mode ~480: every time the CPU caches have to be filled again first
        burst: if cpushare::light() && !cpushare::small() { (480 / fm.frame_ms as usize).min(ta / 2) } else { (160 / fm.frame_ms as usize).min(ta / 3) },
        adaptive: env_i("AW_ADAPTIVE", 1) != 0,
        own: cpushare::light() && fm.frame_ms == 20 && [bitrate, hurried].iter().all(|b| lightenc::RATES.contains(b)) && std::env::var_os("AW_COMPLEXITY").is_none(),
      }
    })
}

/// Below the complexity that is set, down to 0. Where 0 is what is set (the light mode) there is a step below it, or its
/// bitrate would never be used.
fn last_step(complexity: i32) -> i32 { if complexity > 0 { 0 } else { -1 } }

// libopus ctl numbers (stable ABI constants from opus_defines.h)
const OPUS_APPLICATION_AUDIO: i32 = 2049;
const OPUS_APPLICATION_RESTRICTED_LOWDELAY: i32 = 2051;
const OPUS_SET_BITRATE: i32 = 4002;
const OPUS_SET_VBR: i32 = 4006;
const OPUS_SET_COMPLEXITY: i32 = 4010;
const OPUS_SET_SIGNAL: i32 = 4024;
const OPUS_SET_MAX_BANDWIDTH: i32 = 4004;
const OPUS_SET_PREDICTION_DISABLED: i32 = 4046;
const OPUS_SET_LSB_DEPTH: i32 = 4036;
const OPUS_BANDWIDTH_FULLBAND: i32 = 1105;
const OPUS_SIGNAL_MUSIC: i32 = 3002;

// crossfade timing (ms)
const PREFETCH_LEAD_MS: u64 = 15_000;   // open + analyse the next track this long before the fade window
const WARM_MS: u64 = 2_000;             // warm the Opus decoder / measure level this long before the fade
const LEAD_SCAN_MS: usize = 4_500;      // decode this much of the next track up front, at most
const LEVEL_MS: usize = 2_000;          // its level is that of its first sound, for so long
const MAX_TRIM_MS: usize = 3_000;       // never trim more than this of leading silence
const SILENCE_WINDOW_MS: u64 = 15_000;  // trailing-silence trigger only inside the last N ms of a known-length track
const SILENCE_CUT_MS: u64 = 400;        // this much continuous silence at the end => start the next track now
const BROKE_OFF_MS: u64 = 1_000;        // an original that ends this much too early was cut off
const PART_FADE_MS: u64 = 1_200;        // a track that ends before its file does gets quieter in this time

#[derive(Clone)]
pub struct Packet {
    pub epoch: u32,
    pub len: u16,
    pub passthrough: bool,
    pub mixed: bool,             // two tracks are in it (a crossfade)
    pub samples: u16,            // length of this packet in samples per channel @ 48 kHz: 960 = 20 ms, 480 = 10 ms, 240 = 5 ms
    pub track: u32,              // `Control::track_seq` when it was made: which track this is
    pub pos_ms: u64,             // media position of this packet (for playerUpdate)
    pub data: Box<[u8]>,         // at most MAX_PACKET bytes; a quarter of that is usual
}

pub fn packet_ring() -> (Producer<Packet>, Consumer<Packet>) { RingBuffer::new(framemode::ring_frames()) }

#[derive(Clone)]
pub enum Input { Url(String), File(PathBuf) }

/// the track that should follow the current one
#[derive(Clone)]
pub struct NextTrack {
    pub input: Input,
    pub start_ms: i64,
    /// track length if the container does not say (e.g. HLS); lets the fade start on time
    pub len_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub enum Handoff {
    /// the next track became the audible one by itself (end of track / crossfade)
    Natural,
    /// the same, but because `request_skip` was used
    Manual,
    /// the queued track could not be opened; it was dropped, the current track keeps playing
    Failed(String),
    /// a seek ended the fade into a track that the owner had already taken back: it will not play now
    Dropped,
}
pub type HandoffCb = Arc<dyn Fn(Handoff) + Send + Sync>;

/// Shared control block (producer <-> player/consumer).
pub struct Control {
    pub stop: AtomicBool,
    pub paused: AtomicBool,      // consumer side stops popping; kept here so one Arc carries all state
    pub seek_ms: AtomicI64,      // -1 = none
    pub epoch: AtomicU32,        // consumer drops packets with a different epoch
    pub position_ms: AtomicU64,  // producer-side position (ahead of playback by the buffer)
    pub played_ms: AtomicU64,    // consumer-side position (what listeners actually hear)
    pub finished: AtomicBool,
    tail: AtomicU8,              // OPEN, or all is written and only the buffer is left (DRAINING), or that is over too (OVER)
    opening: AtomicBool,         // a source is being opened: that may take much longer than audio may stay away later
    from_ms: AtomicU64,          // where the track began, or was moved to: its position until something of it is heard
    heard: AtomicU64,            // (track, epoch) of the packet that `played_ms` is about
    ends: [AtomicU64; 2],        // (track, position) where the owner wants a track to end, 0 = nowhere. Even and odd tracks: the one before counts until it was heard
    pub error: Mutex<Option<String>>,
    // ---- crossfade / gapless
    pub next: Mutex<Option<NextTrack>>,
    pub next_id: AtomicU32,        // bumped on every change of `next`
    held: AtomicBool,              // the owner is editing: `next` may not be claimed right now (changed under `next`'s lock)
    pub xfade_ms: AtomicU32,       // 0 = no mixing (still gapless)
    pub xfade_smart: AtomicBool,
    pub skip_fade: AtomicBool,     // crossfade into `next` right now
    pub track_seq: AtomicU32,      // +1 every time the audible track changes inside this producer
    pub len_hint_ms: AtomicU64,    // owner may set the length of the FIRST track (0 = unknown)
    pub cur_len_ms: AtomicU64,     // length of the track currently being produced (0 = unknown)
    pub on_handoff: Mutex<Option<HandoffCb>>,
    worker: OnceLock<std::thread::Thread>,   // the producer: it sleeps while the buffer is full
}
const OPEN: u8 = 0;
const DRAINING: u8 = 1;
const OVER: u8 = 2;
const END_BITS: u32 = 48;   // of `Control::ends` for the position, the rest says which track

impl Control {
    pub fn new() -> Arc<Self> {
        let ms = env_i("AW_CROSSFADE_MS", 0).clamp(0, crossfade::MAX_FADE_MS as i64) as u32;
        let smart = std::env::var("AW_CROSSFADE_MODE").map(|v| v != "fixed").unwrap_or(true);
        Arc::new(Self {
            stop: AtomicBool::new(false), paused: AtomicBool::new(false), seek_ms: AtomicI64::new(-1),
            epoch: AtomicU32::new(0), position_ms: AtomicU64::new(0), played_ms: AtomicU64::new(0), finished: AtomicBool::new(false),
            tail: AtomicU8::new(OPEN), opening: AtomicBool::new(true), from_ms: AtomicU64::new(0), heard: AtomicU64::new(u64::MAX), ends: Default::default(),
            error: Mutex::new(None),
            next: Mutex::new(None), next_id: AtomicU32::new(0), held: AtomicBool::new(false), xfade_ms: AtomicU32::new(ms), xfade_smart: AtomicBool::new(smart),
            skip_fade: AtomicBool::new(false), track_seq: AtomicU32::new(0), len_hint_ms: AtomicU64::new(0),
            cur_len_ms: AtomicU64::new(0), on_handoff: Mutex::new(None), worker: OnceLock::new(),
        })
    }
    // The producer sleeps for as long as the buffer lasts: what cannot wait wakes it.
    fn wake(&self) { if let Some(t) = self.worker.get() { t.unpark(); } }
    pub fn stop_now(&self) { self.stop.store(true, SeqCst); self.wake(); }
    pub fn seek_to(&self, ms: i64) { self.seek_ms.store(ms.max(0), SeqCst); self.wake(); }
    pub fn set_paused(&self, on: bool) { self.paused.store(on, SeqCst); self.wake(); }

    // ---- what is heard. The producer is about a second ahead of it, so after a hand-off or a seek the packets that go
    // out are still those from before it for a while.
    fn mark(track: u32, epoch: u32) -> u64 { (track as u64) << 32 | epoch as u64 }
    /// consumer: this packet goes out now
    pub fn hear(&self, p: &Packet) {
        self.played_ms.store(p.pos_ms, Relaxed);
        self.heard.store(Self::mark(p.track, p.epoch), Release);
    }
    /// Position of track number `track` (see `track_seq`) as the listener has it. While nothing of it was heard, or nothing
    /// since a seek: where it is going to go on.
    pub fn position_of(&self, track: u32) -> u64 {
        let asked = self.seek_ms.load(SeqCst);
        if asked >= 0 { return asked as u64; }
        if self.heard.load(Acquire) == Self::mark(track, self.epoch.load(SeqCst)) { self.played_ms.load(Relaxed) } else { self.from_ms.load(Relaxed) }
    }
    /// the track begins there (call it before the producer starts)
    pub fn begin_at(&self, ms: u64) { self.from_ms.store(ms, Relaxed); }
    /// End track number `track` at this position, as if it were no longer than that. None = play all of it.
    pub fn set_end(&self, track: u32, ms: Option<u64>) {
        let most = (1u64 << END_BITS) - 1;
        self.ends[track as usize & 1].store(ms.map_or(0, |ms| ((track & 0xFFFF) as u64) << END_BITS | ms.clamp(1, most)), SeqCst);
        self.wake();
    }
    fn end_of(&self, track: u32) -> Option<u64> {
        let e = self.ends[track as usize & 1].load(Relaxed);
        (e != 0 && (e >> END_BITS) as u32 == track & 0xFFFF).then_some(e & ((1u64 << END_BITS) - 1))
    }
    /// consumer: the packet was made before the owner said where the track ends, and lies behind that
    pub fn is_past_end(&self, p: &Packet) -> bool { !p.mixed && self.end_of(p.track).is_some_and(|e| p.pos_ms >= e) }
    pub fn is_opening(&self) -> bool { self.opening.load(Relaxed) }
    /// a source is being opened for as long as `f` runs
    pub fn open_with<T>(&self, f: impl FnOnce() -> T) -> T {
        self.opening.store(true, Relaxed);
        let r = f();
        self.opening.store(false, Relaxed);
        r
    }
    /// everything is written, what is left is in the buffer
    pub fn is_draining(&self) -> bool { self.tail.load(SeqCst) != OPEN }
    /// consumer: the buffer is empty. true = that was all of it: from now on the producer cannot go on any more
    pub fn is_over(&self) -> bool { self.finished.load(Acquire) || matches!(self.tail.compare_exchange(DRAINING, OVER, SeqCst, SeqCst), Ok(_) | Err(OVER)) }

    /// queue (Some) or clear (None) the track that follows the current one
    pub fn set_next(&self, n: Option<NextTrack>) {
        let mut g = self.next_slot();
        if n.is_none() { self.skip_fade.store(false, SeqCst); }
        *g = n;
        self.held.store(false, SeqCst);
        self.next_id.fetch_add(1, SeqCst);
        drop(g);
        self.wake();
    }
    fn next_slot(&self) -> std::sync::MutexGuard<'_, Option<NextTrack>> { self.next.lock().unwrap_or_else(|e| e.into_inner()) }

    // The producer CLAIMS the queued track before it becomes audible (or is given up on). From then on it cannot be
    // taken back, and exactly one `on_handoff` call about it follows (unless the producer is stopped).
    /// false = nothing is waiting: the queued track was claimed already
    pub fn has_next(&self) -> bool { self.next_slot().is_some() }
    /// Take the queued track back. false = too late, it was claimed.
    pub fn take_back(&self) -> bool {
        let mut g = self.next_slot();
        self.skip_fade.store(false, SeqCst);
        self.held.store(false, SeqCst);
        self.next_id.fetch_add(1, SeqCst);
        g.take().is_some()
    }
    /// Keep the queued track from being claimed for a moment, without disturbing its loading. false = too late.
    /// End it with `release_next`, `set_next` or `take_back`, and never wait for the producer in between.
    pub fn hold_next(&self) -> bool {
        let g = self.next_slot();
        self.held.store(g.is_some(), SeqCst);
        g.is_some()
    }
    pub fn release_next(&self) { let _g = self.next_slot(); self.held.store(false, SeqCst); }
    /// producer: claim the track it saw under `id`. None = it was replaced or taken back meanwhile.
    pub fn claim_next(&self, id: u32) -> Option<u32> {
        for _ in 0..1000 {
            {
                let mut g = self.next_slot();
                if self.next_id.load(SeqCst) != id || self.stop.load(Relaxed) { return None; }
                if !self.held.load(SeqCst) {
                    g.take()?;
                    self.skip_fade.store(false, SeqCst);
                    return Some(self.next_id.fetch_add(1, SeqCst).wrapping_add(1));
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        None
    }
    /// producer: undo a claim. false = the owner moved on since then.
    fn unclaim_next(&self, n: NextTrack, claimed: u32, skip: bool) -> bool {
        let mut g = self.next_slot();
        if self.next_id.load(SeqCst) != claimed || g.is_some() { return false; }
        *g = Some(n);
        self.skip_fade.store(skip, SeqCst);
        self.next_id.fetch_add(1, SeqCst);
        true
    }
    /// crossfade into the queued track now (manual skip). Call `set_next` first; does nothing when no track waits.
    pub fn request_skip(&self) {
        let g = self.next_slot();
        if g.is_some() { self.skip_fade.store(true, SeqCst); }
        drop(g);
        self.wake();
    }
    /// ms = 0 turns mixing off; `smart` = silence trimming + loudness match + adaptive length
    pub fn set_crossfade(&self, ms: u32, smart: bool) {
        self.xfade_ms.store(ms.min(crossfade::MAX_FADE_MS), Relaxed);
        self.xfade_smart.store(smart, Relaxed);
    }
    pub fn set_on_handoff(&self, cb: Option<HandoffCb>) { if let Ok(mut g) = self.on_handoff.lock() { *g = cb; } }
    fn handoff_cb(&self) -> Option<HandoffCb> { self.on_handoff.lock().ok().and_then(|g| g.clone()) }
}

#[derive(Default, Debug, Clone)]
pub struct Stats { pub frames: u64, pub passthrough_frames: u64, pub codec: String, pub source_rate: u32, pub crossfades: u32, pub handoffs: u32 }

// ---------------------------------------------------------------- encoder
/// The light mode writes its packets itself (see lightenc.rs); anything else, and whoever sets AW_COMPLEXITY, gets libopus.
enum Opus { Lib(*mut opus::OpusEncoder), Light(Box<LightEnc>) }
struct OpusEnc { e: Opus, stereo: bool, complexity: i32, bitrate: i32 }
// SAFETY: libopus keeps nothing outside of the encoder it was given
unsafe impl Send for OpusEnc {}
impl OpusEnc {
    fn new() -> Result<Self, String> { Self::with(true) }
    /// An encoder made for mono takes a fifth less time than one for stereo that is told to write mono.
    fn with(stereo: bool) -> Result<Self, String> {
        let (complexity, bitrate) = (cfg().complexity, cfg().bitrate);
        if stereo && cfg().own {
            if let Some(l) = LightEnc::new(bitrate) { return Ok(Self { e: Opus::Light(Box::new(l)), stereo, complexity, bitrate }); }
        }
        let mut err: i32 = 0;
        let app = if framemode::lowdelay() { OPUS_APPLICATION_RESTRICTED_LOWDELAY } else { OPUS_APPLICATION_AUDIO };
        let p = unsafe { opus::opus_encoder_create(48000, if stereo { 2 } else { 1 }, app, &mut err) };
        if p.is_null() || err != 0 { return Err(format!("opus_encoder_create failed ({err})")); }
        let e = Self { e: Opus::Lib(p), stereo, complexity, bitrate };
        e.ctl(OPUS_SET_BITRATE, bitrate);
        e.ctl(OPUS_SET_VBR, 1);
        e.ctl(OPUS_SET_COMPLEXITY, complexity);
        e.ctl(OPUS_SET_MAX_BANDWIDTH, OPUS_BANDWIDTH_FULLBAND); // keep everything up to 20 kHz
        e.ctl(OPUS_SET_LSB_DEPTH, 24);                          // our input is float, treat as 24-bit
        e.ctl(OPUS_SET_SIGNAL, OPUS_SIGNAL_MUSIC);
        Ok(e)
    }
    /// SAFETY of the call: a valid encoder, and only settings that take one whole number
    fn ctl(&self, what: i32, v: i32) { if let Opus::Lib(p) = self.e { unsafe { opus::opus_encoder_ctl(p, what, v); } } }
    fn set_complexity(&mut self, c: i32) { self.complexity = c; self.ctl(OPUS_SET_COMPLEXITY, c); }
    fn set_bitrate(&mut self, b: i32) {
        self.bitrate = b;
        self.ctl(OPUS_SET_BITRATE, b);
        if let Opus::Light(l) = &mut self.e { l.set_bitrate(b); }
    }
    /// The next packets do not refer to those before them (until it is set back).
    fn stand_alone(&mut self, on: bool) {
        self.ctl(OPUS_SET_PREDICTION_DISABLED, on as i32);
        if let (Opus::Light(l), true) = (&mut self.e, on) { l.stand_alone(); }
    }
    /// `pcm` holds exactly `frame` stereo frames (960 = 20 ms, 480 = 10 ms, 240 = 5 ms)
    fn encode(&mut self, pcm: &[f32], frame: usize, out: &mut [u8]) -> i32 {
        assert_eq!(pcm.len(), frame * if self.stereo { 2 } else { 1 });
        match &mut self.e {
            // SAFETY: `pcm` has as many samples as the encoder reads
            Opus::Lib(p) => unsafe { opus::opus_encode_float(*p, pcm.as_ptr(), frame as i32, out.as_mut_ptr(), out.len() as i32) },
            Opus::Light(l) => l.encode(pcm, out) as i32,
        }
    }
}
impl Drop for OpusEnc { fn drop(&mut self) { if let Opus::Lib(p) = self.e { unsafe { opus::opus_encoder_destroy(p) } } } }

/// Made by the first `decode`: a track that is only forwarded never needs one (150 KB).
struct OpusDec(*mut opus::OpusDecoder);
unsafe impl Send for OpusDec {}
impl OpusDec {
    /// returns samples per channel, or negative error. `out` is made large enough for the longest packet.
    fn decode(&mut self, pkt: &[u8], out: &mut Vec<f32>) -> i32 {
        if self.0.is_null() {
            let mut err: i32 = 0;
            self.0 = unsafe { opus::opus_decoder_create(48000, 2, &mut err) };
            if self.0.is_null() { tracing::error!(easy = %say!(en: "The sound decoder cannot start ({err})", th: "เริ่มตัวถอดเสียงไม่ได้ ({err})", es: "El decodificador de audio no arranca ({err})"), "opus_decoder_create failed ({err})"); return err.min(-1); }
        }
        out.resize(5760 * 2, 0.0);
        unsafe { opus::opus_decode_float(self.0, pkt.as_ptr(), pkt.len() as i32, out.as_mut_ptr(), (out.len() / 2) as i32, 0) }
    }
}
impl Drop for OpusDec { fn drop(&mut self) { if !self.0.is_null() { unsafe { opus::opus_decoder_destroy(self.0) } } } }

// ---------------------------------------------------------------- resampler
/// to 48 kHz: 44.1 kHz has its own way (resample.rs), it is what nearly all songs have
enum Resamp { Usual(crate::resample::To48), Other(Box<AnyRate>) }
impl Resamp {
    fn new(rate: u32) -> Result<Self, String> {
        Ok(if rate == 44_100 { Resamp::Usual(crate::resample::To48::with(if cfg().own { Care::Light } else if cpushare::max() { Care::Max } else { Care::Usual })) } else { Resamp::Other(Box::new(AnyRate::new(rate, 48_000)?)) })
    }
    fn process(&mut self, left: &[f32], right: &[f32]) -> Vec<f32> { match self { Resamp::Usual(r) => r.process(left, right), Resamp::Other(r) => r.process(left, right) } }
    fn process_mono(&mut self, left: &[f32], right: &[f32]) -> Vec<f32> { match self { Resamp::Usual(r) => r.process_mono(left, right), Resamp::Other(r) => r.process(left, right) } }
    fn rest(&mut self) -> Vec<f32> { match self { Resamp::Usual(r) => r.rest(), Resamp::Other(r) => r.rest() } }
    fn reset(&mut self) { match self { Resamp::Usual(r) => r.reset(), Resamp::Other(r) => r.reset() } }
}
/// The rate to play audio of `rate` at so that it is `speed` times as fast. In steps of 60 Hz (one cent at most): the
/// conversion to 48 kHz works in pieces, and those are short when both rates have a large common divisor.
fn played_rate(rate: u32, speed: f64) -> u32 { if speed == 1.0 { rate } else { (rate as f64 * speed / 60.0).round().max(1.0) as u32 * 60 } }

// ---------------------------------------------------------------- pipeline core
struct Pipe {
    chain: Arc<Mutex<crate::dsp::FilterChain>>,
    enc: OpusEnc,
    acc: Vec<f32>,                 // pending interleaved stereo 48 kHz
    fs: usize,                     // encoder frame in samples per channel: 960 (20 ms), 480 (10 ms) or 240 (5 ms)
    fbuf: [f32; FRAME_SAMPLES * 2],   // big enough for every frame size; only the first fs*2 values are used
    peaks: Option<crossfade::Ceiling>, // the max mode: no peak is cut off where it is played. Holds one packet back
    tx: Producer<Packet>,
    ctl: Arc<Control>,
    throttle: bool,
    stats: Stats,
    cx: i32,        // current Opus complexity (adaptive)
    tsbuf: Vec<f32>,   // scratch for the time-scale pre-stage
    owed: bool,        // the time-scale pre-stage still holds the last sound of the song
    tempo: f64,        // media seconds per output second (speed*rate)
    pos_frac: f64,
    healthy: u32,   // consecutive frames with a full buffer
    primed: bool,   // buffer has been full since the last start/seek
    idle: bool,     // buffer was full: refill only after `burst` frames have drained
    fresh: usize,   // packets since the start or the last seek
    mixed: bool,    // a crossfade is going on
    cx_log: vlog::Throttle,   // complexity changes can come in bursts: log at most one per second
}

impl Pipe {
    /// false => stop requested
    fn push(&mut self, pkt: Packet) -> bool {
        let mut pkt = pkt;
        loop {
            if self.ctl.stop.load(Relaxed) { return false; }
            // Once the buffer is full, wait until a few frames have drained, then refill them in one go.
            // Same buffer, same audio: but the room's decoder/encoder state stays hot in the CPU cache for
            // several frames instead of being cold for every single one (many rooms => noticeably less CPU).
            let (free, limit, ahead) = (self.tx.slots(), framemode::ring_frames() - cfg().target_ahead, cfg().target_ahead);
            // after a seek the buffer is full of packets that nobody will hear
            let refilling = self.fresh < ahead;
            // a seek or a skip is seen when this packet is out of the way
            let seek = self.ctl.seek_ms.load(Relaxed) >= 0;
            let room = if !self.throttle || refilling || seek { free > 0 }
                       else if self.idle && !self.ctl.skip_fade.load(Relaxed) { free > limit + cfg().burst } else { free > limit };
            if room {
                self.idle = false;
                match self.tx.push(pkt) {
                    Ok(()) => { self.fresh = self.fresh.saturating_add(1); return true }
                    Err(rtrb::PushError::Full(p)) => pkt = p,
                }
            } else {
                self.idle = true;
            }
            // Sleep until there is room for the next burst, nothing can be done before: looking 25 times a second only
            // to find the buffer full took a tenth of the CPU time. `Control::wake` ends it.
            let frame = framemode::frame_ms() as u64;
            let nap = if !self.throttle || ahead < 10 { 5 }
                      else if self.ctl.paused.load(Relaxed) { (ahead as u64 * frame / 2).min(400) }
                      else if refilling { frame }
                      else { ((limit + cfg().burst + 1).saturating_sub(free) as u64 * frame + 2).clamp(20, if cpushare::light() { 500 } else { 200 }) };
            std::thread::park_timeout(Duration::from_millis(nap));
        }
    }

    /// `samples` = length of this packet per channel: 960 (20 ms), 480 (10 ms) or 240 (5 ms)
    fn emit(&mut self, data: Box<[u8]>, passthrough: bool, samples: usize) -> bool {
        let p = Packet { epoch: self.ctl.epoch.load(Relaxed), len: data.len() as u16, passthrough, mixed: self.mixed, samples: samples as u16, track: self.ctl.track_seq.load(Relaxed), pos_ms: self.ctl.position_ms.load(Relaxed), data };
        self.stats.frames += 1;
        if passthrough { self.stats.passthrough_frames += 1; }
        // what is forwarded as it came has the speed of the song, whatever a filter did before
        self.pos_frac += (samples as f64 / 48.0) * if passthrough { 1.0 } else { self.tempo };
        let whole = self.pos_frac as u64;
        self.pos_frac -= whole as f64;
        self.ctl.position_ms.fetch_add(whole, Relaxed);
        self.push(p)
    }

    /// On a small host: with enough audio in the buffer there is no hurry (see cpushare.rs).
    fn let_others_go_first(&self) {
        if !self.throttle { return; }
        while (framemode::ring_frames() - self.tx.slots()) * 2 >= cfg().target_ahead && !self.ctl.stop.load(Relaxed) {
            match cpushare::producer_waits() { Some(d) => std::thread::sleep(d), None => return }
        }
    }

    /// The last step is for a host that cannot keep up. More bits take more time too: a preset gives up some of them there.
    fn effort(&mut self, cx: i32) {
        self.cx = cx;
        self.enc.set_complexity(cx.max(0));
        self.enc.set_bitrate(if cx <= last_step(cfg().complexity) { cfg().hurried_bitrate } else { cfg().bitrate });
    }

    /// CPU-pressure feedback: buffer draining => cheaper encode; buffer full for a while => restore quality.
    fn adapt(&mut self) {
        if !self.throttle || !cfg().adaptive { return; }
        let t = cfg().target_ahead;
        let top = if cpushare::crowded(framemode::frame_ms()) { last_step(cfg().complexity) } else { cfg().complexity };
        if self.cx > top { self.effort(top); self.healthy = 0; }
        let occ = framemode::ring_frames() - self.tx.slots();
        // An empty buffer right after a start or seek is normal (we produce faster than real time), not
        // overload: only react once the buffer has been full since then and now runs low.
        if occ + cfg().burst + 1 >= t { self.primed = true; }
        if occ * 3 < t && self.primed {
            self.healthy = 0;
            if self.cx > last_step(cfg().complexity) {
                self.effort(self.cx - 1);
                if self.cx_log.ready(Duration::from_secs(1)) { tracing::debug!("adaptive quality: buffer low ({occ}/{t} frames), Opus complexity lowered to {} (CPU too busy?)", self.cx); }
            }
        } else if occ + cfg().burst + 1 >= t {
            self.healthy += 1;
            // 3 seconds of a full buffer (150 packets at 20 ms, 600 at 5 ms)
            if self.healthy >= 3000 / framemode::frame_ms() && self.cx < top {
                self.effort(self.cx + 1); self.healthy = 0;
                tracing::debug!("adaptive quality: buffer healthy again, Opus complexity raised to {} (max {})", self.cx, cfg().complexity);
            }
        }
    }

    /// Some(volume) when the room changes nothing but the volume
    fn volume(&self) -> Option<f64> { self.chain.lock().ok()?.only_volume() }

    /// feed stereo 48 kHz PCM; encodes as many whole frames as available
    fn feed(&mut self, stereo48: &[f32]) -> bool {
        // variable-length pre-stage (speed / pitch / rate); bypassed when inactive
        let mut tmp = std::mem::take(&mut self.tsbuf);
        tmp.clear();
        let used = match self.chain.lock() {
            Ok(mut c) => { let u = c.timescale(stereo48, &mut tmp); self.tempo = c.tempo(); u }
            Err(_) => false,
        };
        self.owed = used;
        let ok = self.encode(if used { &tmp } else { stereo48 });
        self.tsbuf = tmp;
        ok
    }

    /// what comes out of the pre-stage. false => stop requested
    fn encode(&mut self, mut rest: &[f32]) -> bool {
        let n = self.fs * 2;
        let mut ok = true;
        // what was left over the last time comes first
        let have = self.acc.len();
        if have > 0 && have + rest.len() >= n {
            self.fbuf[..have].copy_from_slice(&self.acc);
            self.acc.clear();
            let (head, tail) = rest.split_at(n - have);
            self.fbuf[have..n].copy_from_slice(head);
            rest = tail;
            ok = self.frame(None);
        }
        while ok && self.acc.is_empty() && rest.len() >= n {
            let (pcm, tail) = rest.split_at(n);
            rest = tail;
            ok = self.frame(Some(pcm));
        }
        if ok { self.acc.extend_from_slice(rest); }
        ok
    }

    /// One packet from `pcm`, or from what is in `fbuf`. false => stop requested
    fn frame(&mut self, pcm: Option<&[f32]>) -> bool {
        let n = self.fs * 2;
        let mut plain = None;   // no filter: as it is
        if let Ok(mut c) = self.chain.lock() {
            if c.is_identity() { plain = pcm; } else {
                if let Some(p) = pcm { self.fbuf[..n].copy_from_slice(p); }
                c.process(&mut self.fbuf[..n]);
            }
        } else if let Some(p) = pcm { self.fbuf[..n].copy_from_slice(p); }
        if let Some(p) = &mut self.peaks {
            let before = p.pass(plain.unwrap_or(&self.fbuf[..n]));
            return before.is_empty() || self.write(Some(&before));
        }
        self.write(plain)
    }

    /// One packet from `pcm`, or from what is in `fbuf`, as it is. false => stop requested
    fn write(&mut self, pcm: Option<&[f32]>) -> bool {
        self.let_others_go_first();
        self.adapt();
        let mut out = [0u8; MAX_PACKET];
        let len = self.enc.encode(pcm.unwrap_or(&self.fbuf[..self.fs * 2]), self.fs, &mut out);
        len <= 0 || self.emit(out[..len as usize].into(), false, self.fs)
    }

    /// The packet that is held back goes out: what follows is not encoded, or nothing follows. false => stop requested
    fn let_go(&mut self) -> bool {
        let last = self.peaks.as_mut().map(|p| p.let_go()).unwrap_or_default();
        last.is_empty() || self.write(Some(&last))
    }

    /// the last sound of what is played
    fn flush_tail(&mut self) {
        if std::mem::take(&mut self.owed) {
            let mut tmp = std::mem::take(&mut self.tsbuf);
            let some = self.chain.lock().is_ok_and(|mut c| c.timescale_rest(&mut tmp));
            let ok = !some || self.encode(&tmp);
            self.tsbuf = tmp;
            if !ok { return; }
        }
        self.fill_packet();
    }

    /// Less than one packet is left: it is filled up with silence, and the one that is held back goes out.
    fn fill_packet(&mut self) {
        if !self.acc.is_empty() {
            let mut tail = std::mem::take(&mut self.acc);
            tail.resize(self.fs * 2, 0.0);
            if !self.encode(&tail) { return; }
        }
        self.let_go();
    }

    /// The track is over and nothing follows, but the listener has up to a second of it left: who asks for something in that
    /// time (another place, a next track, a later end) is not too late. true = go on, false = it was heard to its end.
    fn wait_for_more(&mut self, next_id: u32) -> bool {
        self.flush_tail();
        if !self.throttle { return false; }
        let track = self.ctl.track_seq.load(Relaxed);
        let end = self.ctl.end_of(track);
        self.ctl.tail.store(DRAINING, SeqCst);
        loop {
            if self.ctl.stop.load(Relaxed) { return false; }
            if self.ctl.seek_ms.load(SeqCst) >= 0 || self.ctl.next_id.load(SeqCst) != next_id || self.ctl.end_of(track) != end {
                return self.ctl.tail.compare_exchange(DRAINING, OPEN, SeqCst, SeqCst).is_ok();
            }
            let left = framemode::ring_frames() - self.tx.slots();
            if left == 0 || self.tx.is_abandoned() { return false; }
            let nap = if self.ctl.paused.load(Relaxed) { 500 } else { (left as u64 * framemode::frame_ms() as u64).clamp(5, 500) };
            std::thread::park_timeout(Duration::from_millis(nap));
        }
    }
}

fn ext_of(s: &str) -> Option<String> {
    std::path::Path::new(s).extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase())
}

/// what was opened; true: it is the lossless original of what was asked for
type Source = (Box<dyn MediaSource>, Hint, Part, bool);

/// `best`: the original will do, if there is one. It can only be played from its start.
fn open(input: &Input, best: bool) -> Result<Source, String> {
    let t0 = Instant::now();
    let mut hint = Hint::new();
    let (shown, ext) = match input {
        Input::Url(u) => (vlog::url(u), None::<String>),
        Input::File(p) => (p.display().to_string(), p.to_str().and_then(ext_of)),
    };
    tracing::debug!("open: opening {shown}");
    let mut original = false;
    let res: Result<crate::sources::Opened, String> = match input {
        Input::Url(u) if best => crate::sources::open_original(u, true).and_then(|(o, real)| match o {
            Some(o) => { original = true; Ok(o) }
            None => crate::sources::open_found(u, &real),
        }),
        Input::Url(u) => crate::sources::open_track(u),
        Input::File(p) => std::fs::File::open(p).map(|f| (Box::new(f) as Box<dyn MediaSource>, ext.clone(), Part::default())).map_err(|e| format!("file: {e}")),
    };
    match res {
        Ok((src, ext, part)) => {
            tracing::debug!("open: source ready in {} ms (format hint {:?}, seekable={}, size {}{})", t0.elapsed().as_millis(), ext, src.is_seekable(),
                src.byte_len().map(vlog::bytes).unwrap_or_else(|| "unknown".into()), if original { ", the lossless original" } else { "" });
            if let Some(e) = ext { hint.with_extension(&e); }
            Ok((src, hint, part, original))
        }
        Err(e) => { tracing::debug!("open: {shown} failed after {} ms: {e}", t0.elapsed().as_millis()); Err(e) }
    }
}

/// "mp3", "aac", "flac", ... instead of CodecType(4097), for the log
fn codec_name(c: symphonia::core::codecs::CodecType) -> String {
    if c == CODEC_TYPE_OPUS { return "opus".into(); }
    symphonia::default::get_codecs().get_codec(c).map(|d| d.short_name.to_string()).unwrap_or_else(|| format!("{c:?}"))
}

// ---------------------------------------------------------------- source sniffing (clear errors for "probe reach EOF")
/// how many leading bytes of a source are remembered for diagnostics
const HEAD_KEEP: usize = 512;

struct Head {
    buf: Vec<u8>,   // first bytes of the stream (only filled while reads are sequential from byte 0)
    pos: u64,       // current read position
    max_pos: u64,   // furthest position reached = how many bytes the source really delivered
    born: Instant,
    first_byte_ms: Option<u64>,
    reads: u64,
    read_ms_total: u64,
    slowest_ms: u64,
    slow_reads: u32,        // reads that took 250 ms or more
    seeks: u32,
    eof_at: Option<u64>,
    read_error: Option<String>,
    report_at: Instant,
    report_bytes: u64,
}
impl Head {
    fn new() -> Self {
        let now = Instant::now();
        Head { buf: Vec::new(), pos: 0, max_pos: 0, born: now, first_byte_ms: None, reads: 0, read_ms_total: 0, slowest_ms: 0, slow_reads: 0,
               seeks: 0, eof_at: None, read_error: None, report_at: now, report_bytes: 0 }
    }
}

/// Wraps any byte source. It remembers the first bytes and times every read:
///  * when symphonia cannot recognise the format ("probe reach EOF at N bytes") the first bytes tell WHY
///    (HTML/JSON error page, MP4 it cannot read, cut-off file...)
///  * slow reads (a stalling server) are reported, and with AW_LOG_VERBOSE a summary of the whole transfer is logged when the source is closed.
struct SniffSource { inner: Box<dyn MediaSource>, head: Arc<Mutex<Head>>, label: String, slow: vlog::Throttle }

impl std::io::Read for SniffSource {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let t = Instant::now();
        let r = self.inner.read(out);
        let dt = t.elapsed().as_millis() as u64;
        let mut progress: Option<String> = None;
        let n = match r {
            Ok(n) => n,
            Err(e) => {
                if let Ok(mut h) = self.head.lock() { h.read_error = Some(e.to_string()); }
                tracing::debug!("source {}: read failed after {} ms at byte {}: {e}", self.label, dt, self.head.lock().map(|h| h.pos).unwrap_or(0));
                return Err(e);
            }
        };
        if let Ok(mut h) = self.head.lock() {
            if h.buf.len() < HEAD_KEEP && h.pos == h.buf.len() as u64 {
                let take = (HEAD_KEEP - h.buf.len()).min(n);
                h.buf.extend_from_slice(&out[..take]);
            }
            h.reads += 1;
            h.read_ms_total += dt;
            if dt > h.slowest_ms { h.slowest_ms = dt; }
            if dt >= 250 { h.slow_reads += 1; }
            if n > 0 && h.first_byte_ms.is_none() { h.first_byte_ms = Some(h.born.elapsed().as_millis() as u64); }
            if n == 0 && !out.is_empty() && h.eof_at.is_none() { h.eof_at = Some(h.pos); }
            h.pos += n as u64;
            if h.pos > h.max_pos { h.max_pos = h.pos; }
            let since = h.report_at.elapsed();
            if since >= Duration::from_secs(5) {
                let got = h.max_pos - h.report_bytes;
                progress = Some(format!("source {}: {} so far, {} KB/s over the last {} s, slowest read {} ms",
                    self.label, vlog::bytes(h.max_pos), (got as f64 / 1024.0 / since.as_secs_f64()) as u64, since.as_secs(), h.slowest_ms));
                h.report_at = Instant::now();
                h.report_bytes = h.max_pos;
            }
        }
        if let Some(m) = progress { tracing::trace!("{m}"); }
        if dt >= 1000 {
            if self.slow.ready(Duration::from_secs(5)) { tracing::warn!(easy = %say!(en: "The music website is slow: waited {s:.1} seconds for sound", th: "เว็บต้นทางส่งเสียงมาช้า ต้องรอ {s:.1} วินาที", es: "El sitio de música va lento: {s:.1} segundos de espera", s = dt as f64 / 1000.0), "source {}: one read took {dt} ms (slow network or server?)", self.label); }
        } else if dt >= 250 && self.slow.ready(Duration::from_secs(1)) {
            tracing::debug!("source {}: a read took {dt} ms", self.label);
        }
        Ok(n)
    }
}
impl std::io::Seek for SniffSource {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        let r = self.inner.seek(to);
        match &r {
            Ok(p) => {
                if let Ok(mut h) = self.head.lock() { h.pos = *p; h.seeks += 1; }
                tracing::trace!("source {}: seek {:?} -> byte {p}", self.label, to);
            }
            Err(e) => tracing::debug!("source {}: seek {:?} failed: {e}", self.label, to),
        }
        r
    }
}
impl MediaSource for SniffSource {
    fn is_seekable(&self) -> bool { self.inner.is_seekable() }
    fn byte_len(&self) -> Option<u64> { self.inner.byte_len() }
}
impl Drop for SniffSource {
    fn drop(&mut self) {
        let Ok(h) = self.head.lock() else { return };
        let secs = h.born.elapsed().as_secs_f64().max(0.001);
        tracing::debug!("source {}: closed after {:.1} s: {} read in {} reads (avg {} ms, slowest {} ms, {} slow), first byte after {} ms, {} seeks{}{}",
            self.label, secs, vlog::bytes(h.max_pos), h.reads, h.read_ms_total / h.reads.max(1), h.slowest_ms, h.slow_reads,
            h.first_byte_ms.map(|v| v.to_string()).unwrap_or_else(|| "-".into()), h.seeks,
            h.eof_at.map(|p| format!(", source ended at byte {p}")).unwrap_or_default(),
            h.read_error.as_deref().map(|e| format!(", last read error: {e}")).unwrap_or_default());
    }
}

/// printable start of a text body, for the error message
fn text_peek(h: &[u8]) -> String {
    let s: String = String::from_utf8_lossy(&h[..h.len().min(80)]).chars()
        .map(|c| if c.is_control() { ' ' } else { c }).collect();
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// (what the bytes look like, is it worth opening the source once more)
/// Retrying makes sense when the data looks like real audio that was cut short or when nothing arrived;
/// an HTML / JSON page or an unsupported container will be exactly the same the second time.
fn classify_head(h: &[u8]) -> (String, bool) {
    if h.is_empty() { return ("the server sent no data at all".to_string(), true); }
    let start = h.iter().position(|b| !b.is_ascii_whitespace() && *b != 0xEF && *b != 0xBB && *b != 0xBF).unwrap_or(0);
    let t = &h[start..];
    if t.starts_with(b"#EXTM3U") { return ("this is an HLS playlist (.m3u8), not an audio file".to_string(), false); }
    if t.starts_with(b"<") { return (format!("this is a web page / XML, not audio: \"{}\" (blocked, expired or wrong link?)", text_peek(t)), false); }
    if t.starts_with(b"{") || t.starts_with(b"[") { return (format!("this is JSON, not audio: \"{}\" (usually an API error)", text_peek(t)), false); }
    if h.len() >= 12 && &h[4..8] == b"ftyp" {
        return (format!("MP4/M4A container (brand \"{}\") that symphonia cannot read (fragmented MP4 or damaged)", String::from_utf8_lossy(&h[8..12])), false);
    }
    if h.starts_with(b"ID3") || (h.len() >= 2 && h[0] == 0xFF && (h[1] & 0xE0) == 0xE0) {
        let adts = h.len() >= 2 && h[0] == 0xFF && (h[1] & 0xF6) == 0xF0;
        return (format!("{} data was found but it is unreadable (cut off or corrupt)", if adts { "AAC (ADTS)" } else { "MP3" }), true);
    }
    if h.starts_with(b"OggS") { return ("Ogg data was found but it is unreadable (cut off or corrupt)".to_string(), true); }
    if h.starts_with(b"fLaC") { return ("FLAC data was found but it is unreadable (cut off or corrupt)".to_string(), true); }
    if h.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) { return ("WebM/Matroska data was found but it is unreadable (cut off or corrupt)".to_string(), true); }
    if h.len() >= 12 && h.starts_with(b"RIFF") && &h[8..12] == b"WAVE" { return ("WAV data was found but it is unreadable (cut off or corrupt)".to_string(), true); }
    let hex: Vec<String> = h.iter().take(12).map(|b| format!("{b:02x}")).collect();
    (format!("unknown data, first bytes: {}", hex.join(" ")), false)
}

/// one-line summary of a failed probe, built from what the source delivered
fn probe_failure(e: &SymError, head: &Arc<Mutex<Head>>) -> (String, bool) {
    let (bytes, buf) = head.lock().map(|h| (h.max_pos, h.buf.clone())).unwrap_or((0, Vec::new()));
    let (what, retry) = classify_head(&buf);
    (format!("probe: {e} - the source delivered {bytes} bytes and {what}"), retry)
}

/// takes a volume out again that a song was written with: the room has another one now, or a filter
fn without(gain: f32, pcm: &mut [f32]) { if gain != 1.0 { for s in pcm { *s /= gain; } } }

// ---------------------------------------------------------------- one track (decoder state)
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Pass,   // Opus 20 ms stereo packets are forwarded untouched
    Warm,   // like Pass, but the packet is also decoded (decoder stays warm, level can be measured)
    Decode, // always return PCM
}

enum Item {
    Pcm(Vec<f32>),   // stereo 48 kHz
    Opus(Box<[u8]>), // passthrough packet
    Eof,
}

struct Track {
    format: Box<dyn FormatReader>,
    track_id: u32,
    sym_dec: Option<Box<dyn Decoder>>,
    opus_dec: Option<OpusDec>,
    resamp: Option<Resamp>,   // to 48 kHz, when the sound has another rate
    rate: u32,                // which one it has now
    over: bool,               // all of it is decoded
    sbuf: Option<SampleBuffer<f32>>,
    pcm_opus: Vec<f32>,
    codec: String,
    source_rate: u32,
    len_ms: Option<u64>,
    skip_ms: u64,         // this much at the start of the file is not part of the track (every time here is without it)
    end_ms: Option<u64>,  // the track is over by then, whatever follows in the file
    speed: f64,           // played this much faster than it was recorded (every time here is as it is heard)
    start_ms: u64,
    frames: u64,          // 48 kHz frames decoded so far (source time)
    pre: Vec<f32>,        // already-decoded lead-in (incoming tracks only)
    pre_pos: usize,
    eof: bool,
    rms_in_db: f32,       // level of the first seconds (incoming tracks)
    warm_frames: usize,   // set by next(Mode::Warm): frames available in pcm_opus
    force_decode: bool,   // AW_XF_HANDBACK=0 after a fade
    label: String,        // redacted source name, for log lines
    decode_errors: u32,   // packets the decoder refused (skipped)
    inelig_logged: bool,  // 'opus packet not eligible for passthrough' is logged once per track
    mono: bool,           // both sides may be the same: what is encoded is mono (a writer that has no time for more)
    gain: f32,            // the volume is in the packets already (a song written for rooms with this volume)
    /// The track is a song of the store (see songs.rs) or the lossless original of what was asked for: this is what to open
    /// for a place that cannot be reached in it.
    alone: Option<Input>,
}

/// `v`: stereo, its first frame is number `from` of the track, which is over at frame `end`
fn fade_to_end(v: &mut [f32], from: u64, end: u64) {
    let fade = PART_FADE_MS * 48;
    if from + (v.len() / 2) as u64 + fade <= end { return; }
    for (i, f) in v.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let left = end.saturating_sub(from + i as u64);
        if left < fade { let g = left as f32 / fade as f32; f[0] *= g; f[1] *= g; }
    }
}

impl Track {
    /// Opens a track. A source that delivers audio-looking bytes which cannot be read (cut-off download, expired
    /// link answered half-way) or nothing at all is tried once more; web pages / JSON / unsupported containers are not
    /// (they would be the same again) and fail at once with a message that says what the source really sent.
    fn open(input: &Input, start_ms: i64, len_hint: Option<u64>) -> Result<Track, String> {
        // the second time without the original: it may be what is broken
        match Track::open_once(input, start_ms, len_hint, cpushare::max() && start_ms <= 0) {
            Ok(t) => Ok(t),
            Err((e, true)) => {
                tracing::warn!(easy = "", "track open failed ({e}); trying once more");
                std::thread::sleep(Duration::from_millis(400));
                Track::open_once(input, start_ms, len_hint, false).map_err(|(e2, _)| {
                    tracing::warn!(easy = "", "track open failed again for {}: {e2}", Track::shown(input));
                    e2
                })
            }
            Err((e, false)) => { tracing::warn!(easy = "", "track open failed for {}: {e}", Track::shown(input)); Err(e) }
        }
    }

    /// Like `open`, for a room: a song that another room plays, or that was played a while ago, is not encoded again.
    /// `volume`: Some = the room changes nothing but the volume. Rooms with the same volume share the song with that volume
    /// in it: with it applied later, each of them would have to encode the song again.
    fn open_shared(input: &Input, start_ms: i64, len_hint: Option<u64>, volume: Option<f64>) -> Result<Track, String> {
        let (Input::Url(u), Some(gain)) = (input, volume.filter(|v| (0.05..=1.0).contains(v))) else { return Track::open(input, start_ms, len_hint) };
        if !songs::on() { return Track::open(input, start_ms, len_hint); }
        let (real, key) = match crate::sources::look_up(u) {
            Some(r) => r?,
            None => return Track::open(input, start_ms, len_hint),
        };
        let key = key.map(|k| if gain == 1.0 { k } else { format!("{k} {gain:.3}") });
        let gain = gain as f32;
        let from = start_ms.max(0) as u64;
        let real_input = Input::Url(real.clone());
        if let Some(r) = key.as_ref().and_then(|k| songs::find(k, from)) { return Ok(Track::of_song(r, real_input, from, len_hint, gain)); }
        let t = Track::open(&real_input, start_ms, len_hint).inspect_err(|_| crate::sources::open_failed(u, &real))?;
        // Opus needs no encoding; a song that is begun in the middle would only be written in part
        let Some(key) = key.filter(|_| from == 0 && t.opus_dec.is_none()) else { return Ok(t) };
        match songs::begin(&key, t.len_ms, cfg().bitrate) {
            songs::Begin::No => Ok(t),
            songs::Begin::Read(r) => Ok(Track::of_song(r, real_input, 0, len_hint, gain)),
            songs::Begin::Write(song, r) => {
                let (len, codec, rate) = (t.len_ms, t.codec.clone(), t.source_rate);
                let s2 = song.clone();
                let w = std::thread::Builder::new().name("aw-song".into()).stack_size(1 << 20).spawn(move || write_song(t, s2, gain));
                if let Err(e) = w { song.finish(Err(format!("cannot start decoder: {e}"))); }
                Ok(Track { codec, source_rate: rate, ..Track::of_song(r, real_input, 0, len, gain) })
            }
        }
    }

    /// a song of the store looks like an Opus file
    fn of_song(r: songs::Reader, alone: Input, start_ms: u64, len_hint: Option<u64>, gain: f32) -> Track {
        let label = Track::shown(&alone);
        tracing::debug!("track ready: {label}: from the song store, at {start_ms} ms");
        Track {
            len_ms: r.len_ms().or(len_hint), format: Box::new(r), track_id: 0, sym_dec: None, opus_dec: Some(OpusDec(std::ptr::null_mut())), resamp: None, rate: 48_000, over: false, sbuf: None,
            pcm_opus: Vec::new(), codec: "opus".into(), source_rate: 48_000, skip_ms: 0, end_ms: None, speed: 1.0, start_ms, frames: 0, pre: Vec::new(), pre_pos: 0, eof: false,
            rms_in_db: -120.0, warm_frames: 0, force_decode: false, label, decode_errors: 0, inelig_logged: false, mono: false, gain, alone: Some(alone),
        }
    }

    fn shown(input: &Input) -> String { match input { Input::Url(u) => vlog::url(u), Input::File(p) => p.display().to_string() } }

    /// Err((message, worth_retrying))
    fn open_once(input: &Input, start_ms: i64, len_hint: Option<u64>, best: bool) -> Result<Track, (String, bool)> {
        let t_open = Instant::now();
        let label = Track::shown(input);
        let (src, hint, Part { skip_ms, len_ms: end_ms, speed, file_ms }, original) = open(input, best).map_err(|e| (e, false))?;
        let head = Arc::new(Mutex::new(Head::new()));
        let src: Box<dyn MediaSource> = Box::new(SniffSource { inner: src, head: head.clone(), label: label.clone(), slow: vlog::Throttle::new() });
        let mss = MediaSourceStream::new(src, MediaSourceStreamOptions::default());
        let t_probe = Instant::now();
        let probed = symphonia::default::get_probe()
            .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
            .map_err(|e| {
                let r = probe_failure(&e, &head);
                tracing::debug!("probe of {label} failed after {} ms: {}", t_probe.elapsed().as_millis(), r.0);
                (r.0, r.1 || original)
            })?;
        let format = probed.format;
        tracing::debug!("probe of {label} ok in {} ms: {} stream(s) in the container", t_probe.elapsed().as_millis(), format.tracks().len());
        for t in format.tracks() {
            let cp = &t.codec_params;
            tracing::debug!("  container stream #{}: codec={} rate={:?} channels={:?} frames={:?} delay={:?} padding={:?}", t.id, codec_name(cp.codec), cp.sample_rate,
                cp.channels.map(|c| c.count()), cp.n_frames, cp.delay, cp.padding);
        }
        let track = format.tracks().iter().find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| ("no audio track".to_string(), false))?.clone();
        let is_opus = track.codec_params.codec == CODEC_TYPE_OPUS;
        let mut opus_dec: Option<OpusDec> = None;
        let mut sym_dec: Option<Box<dyn Decoder>> = None;
        if is_opus { opus_dec = Some(OpusDec(std::ptr::null_mut())); }
        else {
            sym_dec = Some(symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default())
                .map_err(|e| (format!("decoder: {e}"), false))?);
        }
        // Opus is forwarded as it is
        let speed = match track.codec_params.sample_rate { Some(sr) if sr > 0 && !is_opus => played_rate(sr, speed) as f64 / sr as f64, _ => 1.0 };
        // an MP4 file in fragments says 0 here: not known. As a length it would end the song at once with a crossfade
        let len_ms = match (track.codec_params.n_frames, track.codec_params.sample_rate) {
            (Some(n), Some(sr)) if n > 0 && sr > 0 => Some(((n * 1000 / sr as u64).saturating_sub(skip_ms) as f64 / speed) as u64),
            _ => None,
        };
        // its playlist knows better than whoever queued the song
        let len_ms = len_ms.or_else(|| file_ms.map(|ms| (ms.saturating_sub(skip_ms) as f64 / speed) as u64));
        // a part cannot be longer than the file
        let len_ms = match (len_ms, end_ms) { (Some(l), Some(e)) => Some(l.min(e)), (None, Some(e)) => Some(e), (l, None) => l.or(len_hint) };
        let mut t = Track {
            format, track_id: track.id, sym_dec, opus_dec, resamp: None, rate: 48_000, over: false, sbuf: None,
            pcm_opus: Vec::new(),
            codec: if is_opus { "opus".into() } else { format!("{:?}", track.codec_params.codec) },
            source_rate: track.codec_params.sample_rate.unwrap_or(0),
            len_ms, skip_ms, end_ms, speed, start_ms: start_ms.max(0) as u64, frames: 0, pre: Vec::new(), pre_pos: 0, eof: false,
            rms_in_db: -120.0, warm_frames: 0, force_decode: false,
            label: label.clone(), decode_errors: 0, inelig_logged: false, mono: false, gain: 1.0, alone: original.then(|| input.clone()),
        };
        tracing::debug!("track ready: {label}: codec={} source_rate={} Hz length={:?} ms, opened in {} ms", codec_name(track.codec_params.codec), t.source_rate, t.len_ms, t_open.elapsed().as_millis());
        if start_ms > 0 || skip_ms > 0 {
            let t_seek = Instant::now();
            match t.seek_to(start_ms.max(0)) {
                Ok(()) => tracing::debug!("track {label}: start offset {start_ms} ms reached in {} ms", t_seek.elapsed().as_millis()),
                Err(e) => {
                    tracing::warn!(easy = %say!(en: "Cannot start in the middle of this song, playing it from the beginning", th: "เริ่มกลางเพลงไม่ได้ จะเล่นตั้งแต่ต้น", es: "No se puede empezar a mitad de esta canción, suena desde el principio"), "cannot start at {start_ms} ms, playing from the beginning: {e}");
                    t.start_ms = 0;
                }
            }
            if let Some(d) = t.sym_dec.as_mut() { d.reset(); }
        }
        Ok(t)
    }

    fn seek_to(&mut self, ms: i64) -> Result<(), String> {
        let ms = (ms.max(0) as f64 * self.speed) as u64 + self.skip_ms;
        let time = Time::new(ms / 1000, (ms % 1000) as f64 / 1000.0);
        self.format.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(self.track_id) }).map(|_| ()).map_err(|e| format!("seek: {e}"))
    }

    fn seek(&mut self, ms: i64) -> Result<(), String> {
        if let Err(e) = self.seek_to(ms) {
            // that part of the song is not encoded yet, or an original cannot go back: from here on this room plays by itself
            let Some(input) = self.alone.take() else { return Err(e) };
            let force_decode = self.force_decode;
            tracing::debug!("track {}: {ms} ms cannot be reached in the song store or the original, opening the source", self.label);
            match Track::open(&input, ms, self.len_ms) {
                Ok(t) => { *self = Track { force_decode, ..t }; return Ok(()) }
                Err(e) => { self.alone = Some(input); return Err(e) }
            }
        }
        self.start_ms = ms.max(0) as u64;
        self.frames = 0;
        self.pre.clear();
        self.pre_pos = 0;
        (self.eof, self.over) = (false, false);
        if let Some(r) = self.resamp.as_mut() { r.reset(); }
        if let Some(d) = self.sym_dec.as_mut() { d.reset(); }
        Ok(())
    }

    /// A lossless original that broke off: the usual file goes on from there. false: it is none, it is over, or that cannot
    /// be opened either.
    fn goes_on_without_original(&mut self) -> bool {
        let (Some(input), None) = (&self.alone, &self.opus_dec) else { return false };
        // everything that was decoded has been taken by now
        let at = self.start_ms + self.frames * 1000 / 48_000;
        if self.len_ms.is_none_or(|l| at + BROKE_OFF_MS > l) { return false; }
        tracing::debug!("track {}: the original broke off at {at} ms of {:?}, opening the usual file", self.label, self.len_ms);
        let Ok(t) = Track::open(input, at.max(1) as i64, self.len_ms) else { return false };
        // it could only be played from the start again
        if t.start_ms == 0 { return false; }
        // the count goes on: a lead-in may be decoded just now
        *self = Track { force_decode: self.force_decode, rms_in_db: self.rms_in_db, start_ms: self.start_ms, frames: self.frames, ..t };
        true
    }

    /// position in the source in ms (decoded frames minus lead-in that has not been delivered yet)
    fn pos_ms(&self) -> u64 {
        let pending = ((self.pre.len() - self.pre_pos) / 2) as u64;
        self.start_ms + (self.frames.saturating_sub(pending)) * 1000 / 48_000
    }

    /// The file is at its end: what the resampler still holds. Of a short sound at a low rate that is most of it.
    fn last(&mut self) -> Item {
        self.over = true;
        let v = self.resamp.as_mut().map(|r| r.rest()).unwrap_or_default();
        if v.is_empty() { return Item::Eof; }
        self.frames += v.len() as u64 / 2;
        Item::Pcm(v)
    }

    /// next chunk of audio of the track
    fn next(&mut self, mode: Mode) -> Result<Item, String> {
        let Some(end_ms) = self.end_ms else { return self.next_of_file(mode) };
        let lead_in = self.pre_pos < self.pre.len();
        if !lead_in && self.pos_ms() >= end_ms { return Ok(Item::Eof); }
        let from = self.start_ms * 48 + self.frames;
        let mut item = self.next_of_file(mode)?;
        // the lead-in went through here when it was decoded
        if let (Item::Pcm(v), false) = (&mut item, lead_in) { fade_to_end(v, from, end_ms * 48); }
        Ok(item)
    }

    fn next_of_file(&mut self, mode: Mode) -> Result<Item, String> {
        self.warm_frames = 0;
        // the lead-in was taken from the container already: it comes first (in small pieces, a seek may be waiting)
        if self.pre_pos < self.pre.len() {
            let end = (self.pre_pos + FRAME_SAMPLES * 2 * 5).min(self.pre.len());
            let v = self.pre[self.pre_pos..end].to_vec();
            self.pre_pos = end;
            if end == self.pre.len() { self.pre = Vec::new(); self.pre_pos = 0; }
            return Ok(Item::Pcm(v));
        }
        if self.over { return Ok(Item::Eof); }
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => { if self.goes_on_without_original() { continue; } return Ok(self.last()) }
                Err(SymError::ResetRequired) => return Ok(self.last()),
                Err(e) => {
                    tracing::debug!("track {}: demux error at {} ms ({} frames): {e}", self.label, self.pos_ms(), self.frames);
                    if self.goes_on_without_original() { continue; }
                    return Err(format!("demux: {e}"));
                }
            };
            if packet.track_id() != self.track_id { continue; }

            if let Some(od) = self.opus_dec.as_mut() {
                let buf = packet.buf();
                if buf.is_empty() { continue; }
                let nb = unsafe { opus::opus_packet_get_nb_samples(buf.as_ptr(), buf.len() as i32, 48000) };
                let st = unsafe { opus::opus_packet_get_nb_channels(buf.as_ptr()) };
                // our own songs are mono only when there was no time for more
                let eligible = nb == FRAME_SAMPLES as i32 && (st == 2 || self.alone.is_some()) && buf.len() <= MAX_PACKET;
                if !eligible && !self.inelig_logged {
                    self.inelig_logged = true;
                    tracing::debug!("track {}: opus packet not eligible for passthrough (samples={nb}, channels={st}, {} bytes; needs {} samples, 2 channels, <= {MAX_PACKET} bytes): this track is decoded and re-encoded",
                        self.label, buf.len(), FRAME_SAMPLES);
                }
                if eligible && mode != Mode::Decode {
                    if mode == Mode::Warm {
                        let n = od.decode(buf, &mut self.pcm_opus);
                        if n > 0 { self.warm_frames = n as usize; without(self.gain, &mut self.pcm_opus[..n as usize * 2]); }
                    }
                    self.frames += FRAME_SAMPLES as u64;
                    return Ok(Item::Opus(buf.into()));
                }
                let n = od.decode(buf, &mut self.pcm_opus);
                if n <= 0 { tracing::trace!("track {}: opus decoder returned {n} for a {} byte packet", self.label, buf.len()); continue; }
                self.frames += n as u64;
                without(self.gain, &mut self.pcm_opus[..n as usize * 2]);
                return Ok(Item::Pcm(self.pcm_opus[..(n as usize) * 2].to_vec()));
            } else if let Some(d) = self.sym_dec.as_mut() {
                match d.decode(&packet) {
                    Ok(decoded) => {
                        let spec = *decoded.spec();
                        let ch = spec.channels.count();
                        let need = decoded.frames() * ch;
                        if self.sbuf.as_ref().map(|b| b.capacity() < need).unwrap_or(true) {
                            self.sbuf = Some(SampleBuffer::<f32>::new(decoded.capacity() as u64, spec));
                        }
                        if need == 0 { continue; }
                        let n = decoded.frames();
                        let rate = played_rate(spec.rate, self.speed);
                        // files that were put together can go on at another rate
                        let mut out = Vec::new();
                        if rate != self.rate {
                            if let Some(mut r) = self.resamp.take() { out = r.rest(); }
                            if rate != 48000 { self.resamp = Some(Resamp::new(rate)?); }
                            self.rate = rate;
                        }
                        let sb = self.sbuf.as_mut().unwrap();
                        let now = if ch > 2 {
                            sb.copy_interleaved_ref(decoded);
                            let mut st = Vec::with_capacity(n * 2);
                            downmix::to_stereo(sb.samples(), spec.channels, &mut st);
                            match self.resamp.as_mut() {
                                Some(r) => { let (l, right): (Vec<f32>, Vec<f32>) = st.as_chunks::<2>().0.iter().map(|f| (f[0], f[1])).unzip(); r.process(&l, &right) }
                                None => st,
                            }
                        } else if let (Some(r), AudioBufferRef::F32(b)) = (self.resamp.as_mut().filter(|_| rate != 48000), &decoded) {
                            // MP3, AAC: straight from the decoder's own buffer
                            let (l, right) = (b.chan(0), b.chan(if ch > 1 { 1 } else { 0 }));
                            if self.mono { r.process_mono(l, right) } else { r.process(l, right) }
                        } else if rate != 48000 {
                            // one channel after the other: left, right (mono: the same one twice)
                            sb.copy_planar_ref(decoded);
                            let right = if ch > 1 { n } else { 0 };
                            self.resamp.as_mut().unwrap().process(&sb.samples()[..n], &sb.samples()[right..right + n])
                        } else {
                            sb.copy_interleaved_ref(decoded);
                            let mut st = Vec::with_capacity(n * 2);
                            downmix::to_stereo(sb.samples(), spec.channels, &mut st);
                            st
                        };
                        if out.is_empty() { out = now; } else { out.extend(now); }
                        if out.is_empty() { continue; }
                        self.frames += (out.len() / 2) as u64;
                        return Ok(Item::Pcm(out));
                    }
                    Err(SymError::DecodeError(e)) => {
                        self.decode_errors += 1;
                        if self.decode_errors <= 3 || self.decode_errors.is_multiple_of(100) {
                            tracing::debug!("track {}: skipped an undecodable packet (#{} in this track, at {} ms): {e}", self.label, self.decode_errors, self.pos_ms());
                        }
                        continue;
                    }
                    Err(e) => return Err(format!("decode: {e}")),
                }
            } else {
                return Err("no decoder".into());
            }
        }
    }

    /// append decoded PCM (lead-in first) to `q` until it holds `frames` frames. Returns true when the track is over.
    fn fill(&mut self, q: &mut VecDeque<f32>, frames: usize) -> Result<bool, String> {
        let need = frames * 2;
        while q.len() < need {
            if self.pre_pos < self.pre.len() {
                let take = ((self.pre.len() - self.pre_pos).min(need - q.len())) & !1;
                q.extend(self.pre[self.pre_pos..self.pre_pos + take].iter().copied());
                self.pre_pos += take;
                if self.pre_pos >= self.pre.len() { self.pre.clear(); self.pre_pos = 0; }
                continue;
            }
            if self.eof { return Ok(true); }
            match self.next(Mode::Decode)? {
                Item::Pcm(v) => q.extend(v),
                Item::Eof => { self.eof = true; return Ok(true); }
                Item::Opus(_) => {}
            }
        }
        Ok(false)
    }

    /// incoming track: decode the first seconds now (in the loader thread), drop leading silence, measure level
    fn prepare_lead(&mut self) -> Result<(), String> {
        let want = LEAD_SCAN_MS * 48;
        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut pre = Vec::new();
        // somebody may be waiting for it (a skip): no more than what is looked at below
        let enough = |pre: &[f32]| pre.len() / 2 >= LEVEL_MS * 48 && pre.len() / 2 >= leading_silence_frames(pre, crossfade::SILENCE_DB, MAX_TRIM_MS * 48) + LEVEL_MS * 48;
        while pre.len() / 2 < want && !enough(&pre) && !self.eof {
            if std::time::Instant::now() > until { return Err("next track is loading too slowly".into()); }
            match self.next(Mode::Decode)? {
                Item::Pcm(v) => pre.extend_from_slice(&v),
                Item::Eof => self.eof = true,
                Item::Opus(_) => {}
            }
        }
        self.pre = pre;
        let mut skip = leading_silence_frames(&self.pre, crossfade::SILENCE_DB, MAX_TRIM_MS * 48);
        // whole packets only: what follows the lead-in can then be forwarded untouched again
        if self.opus_dec.is_some() { skip -= skip % FRAME_SAMPLES; }
        tracing::debug!("track {}: lead-in analysed: {} ms decoded, {} ms of leading silence {}", self.label, self.pre.len() / 96, skip / 48, if skip > 0 { "trimmed" } else { "(nothing to trim)" });
        if skip > 0 {
            self.pre.drain(..skip * 2);
            apply_fade_in(&mut self.pre, 96);   // 2 ms, hides the cut
        }
        let n = self.pre.len().min(LEVEL_MS * 48 * 2);
        self.rms_in_db = rms_db(&self.pre[..n]);
        Ok(())
    }
}

// ---------------------------------------------------------------- a song for all rooms
/// packets: a room that has heard this much is past the start of the song (2 s)
const HURRY: usize = 100;
/// packets that are written without waiting for a turn when a song starts
const AT_ONCE: u32 = 15;
/// packets a writer may write in one go, however much the others need the turn (1 s)
const TURN: u32 = 50;
/// this much a writer has ready at most: more would be for nothing when the song is skipped. It grows as the song is played.
const AHEAD: std::ops::RangeInclusive<usize> = 250..=1500;
/// packets between two looks at how things stand (half a millisecond of work)
const PIECE: usize = 6;

/// The encoder of a song. It can go from stereo to mono and back within the song.
struct SongEnc { enc: OpusEnc, last: Vec<f32> }

impl SongEnc {
    /// complexity, bit/s, stereo
    fn set(&mut self, (complexity, bitrate, stereo): (i32, i32, bool)) -> Result<(), String> {
        if stereo != self.enc.stereo {
            self.enc = OpusEnc::with(stereo)?;
            // it has heard what came just before, and its first packet does not refer to packets the listener never got
            let last = std::mem::take(&mut self.last);
            if !last.is_empty() { self.encode(&last, &mut [0u8; MAX_PACKET]); }
            self.enc.stand_alone(true);
        }
        if complexity != self.enc.complexity { self.enc.set_complexity(complexity); }
        if bitrate != self.enc.bitrate { self.enc.set_bitrate(bitrate); }
        Ok(())
    }
    /// 20 ms of interleaved stereo
    fn encode(&mut self, pcm: &[f32], out: &mut [u8]) -> i32 {
        let fresh = self.last.is_empty();
        let n = if self.enc.stereo { self.enc.encode(pcm, FRAME_SAMPLES, out) } else {
            let mut mono = [0f32; FRAME_SAMPLES];
            for (m, f) in mono.iter_mut().zip(pcm.as_chunks::<2>().0) { *m = (f[0] + f[1]) * 0.5; }
            self.enc.encode(&mono, FRAME_SAMPLES, out)
        };
        if fresh { self.enc.stand_alone(false); }
        self.last.clear();
        self.last.extend_from_slice(pcm);
        n
    }
}

/// May a writer rest that is `lead` packets ahead, and at `most` that many? Until less than the answer are ready. That is never
/// more than there are now: the writer would not sleep but ask again and again, and use up the CPU time that is short.
fn rest(lead: usize, most: usize, at_it: bool, short: impl Fn() -> bool) -> Option<usize> {
    let enough = most * 2 / 3;
    if lead >= if at_it { most } else { enough } { return Some(enough); }
    (lead >= *AHEAD.start() && short()).then_some(*AHEAD.start() * 4 / 5)
}

/// Encodes a song into the store, some seconds ahead of the rooms that play it. Runs on a thread of its own.
fn write_song(mut t: Track, song: Arc<songs::Song>, gain: f32) {
    static WRITERS: AtomicU32 = AtomicU32::new(0);
    let label = t.label.clone();
    cpushare::step_back();
    WRITERS.fetch_add(1, SeqCst);
    let t0 = Instant::now();
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<u32, String> {
        let mut enc = SongEnc { enc: OpusEnc::new()?, last: Vec::new() };
        let mut acc: Vec<f32> = Vec::new();
        let mut out = [0u8; MAX_PACKET];
        let (mut written, mut ends) = (Vec::new(), Vec::new());
        let (mut n, mut in_turn) = (0u32, 0);
        let (mut told, mut used_then) = (0, cpushare::thread_ms());
        let mut turn: Option<songs::Turn> = None;
        let time = |packets: usize| Duration::from_millis(packets.min(100_000) as u64 * songs::PACKET_MS);
        loop {
            // ---- is it time?
            let (lead, played) = match song.need() { (songs::Need::Lead(l), p) => (l, p), _ => return Err("nobody listens any more".into()) };
            let most = (played / 2).clamp(*AHEAD.start(), *AHEAD.end());
            // once a writer is at it, it fills up all of it. More than the first seconds only when the host has nothing
            // better to do
            if let Some(less) = rest(lead, most, turn.is_some(), cpushare::is_short) {
                turn = None;
                song.wait_for_less(less);
                continue;
            }
            // the very first packets are waited for: at once
            if cpushare::small() && n >= AT_ONCE {
                if !turn.as_ref().is_some_and(|t| t.keep(time(lead), in_turn >= TURN)) {
                    drop(turn.take());
                    turn = Some(songs::Turn::take(time(lead)));
                    in_turn = 0;
                    continue;
                }
                cpushare::work_in_one_go(lead < songs::LOW);
            }
            enc.set(songs::quality(lead, played > HURRY, cfg().complexity, cfg().bitrate, cpushare::crowded_with(WRITERS.load(Relaxed) as usize)))?;
            t.mono = !enc.enc.stereo;
            if t.mono || enc.enc.bitrate < cfg().bitrate { song.is_poor(); }
            // ---- a few packets
            let mut over = false;
            let loud = acc.len();   // from here on the volume is not applied yet
            while acc.len() < PIECE * FRAME_SAMPLES * 2 && !over {
                match t.next(Mode::Decode)? {
                    Item::Pcm(v) => if acc.is_empty() { acc = v } else { acc.extend_from_slice(&v) },
                    Item::Eof => over = true,
                    Item::Opus(_) => {}
                }
            }
            if gain != 1.0 { for s in &mut acc[loud..] { *s *= gain; } }
            if over { acc.resize(acc.len().next_multiple_of(FRAME_SAMPLES * 2), 0.0); }
            let whole = acc.len() - acc.len() % (FRAME_SAMPLES * 2);
            for pcm in acc[..whole].as_chunks::<{ FRAME_SAMPLES * 2 }>().0 {
                let len = enc.encode(pcm, &mut out);
                if len <= 0 { return Err(format!("the Opus encoder failed ({len})")); }
                written.extend_from_slice(&out[..len as usize]);
                ends.push(written.len());
            }
            song.push(&written, &ends);
            n += ends.len() as u32;
            in_turn += ends.len() as u32;
            written.clear();
            ends.clear();
            acc.drain(..whole);
            if n - told >= 500 {
                let used = cpushare::thread_ms();
                tracing::debug!("song {label}: {n} packets written, {lead} ready, complexity {}, {} bit/s, {}, {:.2} % of a core", enc.enc.complexity, enc.enc.bitrate, if enc.enc.stereo { "stereo" } else { "mono" }, (used - used_then) / ((n - told) as f64 * 0.2));
                (told, used_then) = (n, used);
            }
            if over { return Ok(n); }
        }
    })).unwrap_or_else(|_| Err("decoder crashed on this track".into()));
    WRITERS.fetch_sub(1, SeqCst);
    tracing::debug!("song {label}: {} after {:.1} s ({} songs, {} MB in the store)", match &res { Ok(n) => format!("complete, {n} packets"), Err(e) => format!("ended: {e}") },
        t0.elapsed().as_secs_f64(), songs::holds().0, songs::holds().1 >> 20);
    song.finish(res.map(|_| ()));
}

/// open + analyse the next track off the producer thread, so a slow network never starves the ring
fn spawn_prefetch(nt: NextTrack, smart: bool, volume: Option<f64>) -> mpsc::Receiver<Result<Track, String>> {
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("aw-prefetch".into()).stack_size(1 << 20).spawn(move || {
        let res = Track::open_shared(&nt.input, nt.start_ms, nt.len_ms, volume).and_then(|mut t| {
            if smart && nt.start_ms == 0 { t.prepare_lead()?; }
            Ok(t)
        });
        let _ = tx.send(res);
    });
    let _ = spawned; // on failure the closure (and its Sender) is dropped => receiver sees Disconnected
    rx
}

// ---------------------------------------------------------------- the fade
#[allow(clippy::large_enum_variant)]   // one at a time, taken apart at once
enum FadeEnd {
    Done(Track),   // the incoming track, ready to continue
    Stopped,
    Aborted,       // a seek arrived in the first half: abandon the fade, the current track carries on
    Broken(String),   // the incoming track cannot be read any more, and it was not the current one yet: that one carries on
}

fn run_fade(out: &mut Track, mut inc: Track, pl: crossfade::Plan, manual: bool, pipe: &mut Pipe, ctl: &Arc<Control>) -> Result<FadeEnd, String> {
    let total = pl.frames.max(FRAME_SAMPLES);
    let mut qo: VecDeque<f32> = VecDeque::with_capacity(FRAME_SAMPLES * 6);
    let mut qi: VecDeque<f32> = VecDeque::with_capacity(FRAME_SAMPLES * 6);
    let mut bo = vec![0f32; FRAME_SAMPLES * 2];
    let mut bi = vec![0f32; FRAME_SAMPLES * 2];
    let mut bm = vec![0f32; FRAME_SAMPLES * 2];
    let (mut o_eof, mut i_eof) = (false, false);
    let mut done = 0usize;
    let mut switched = false;
    let mut ceiling = crossfade::Ceiling::default();
    let take = |q: &mut VecDeque<f32>, buf: &mut [f32]| { for s in buf.iter_mut() { *s = q.pop_front().unwrap_or(0.0); } };

    while done < total {
        if ctl.stop.load(Relaxed) { return Ok(FadeEnd::Stopped); }
        // past the halfway point the new track is the one being played, so the seek is meant for that one
        if ctl.seek_ms.load(Relaxed) >= 0 { return Ok(if switched { FadeEnd::Done(inc) } else { FadeEnd::Aborted }); }
        let n = FRAME_SAMPLES.min(total - done);
        if !o_eof && qo.len() < n * 2 {
            // it is on its way out: the new track does not end because the old one breaks off
            o_eof = out.fill(&mut qo, n).unwrap_or_else(|e| {
                tracing::warn!(easy = "", "crossfade: the old track broke off, the new one goes on: {e}");
                true
            });
        }
        if !i_eof && qi.len() < n * 2 {
            i_eof = match inc.fill(&mut qi, n) {
                Ok(end) => end,
                Err(e) if switched => return Err(e),
                Err(e) => {
                    let rest: Vec<f32> = ceiling.end().into_iter().chain(qo).collect();
                    return Ok(if pipe.feed(&rest) { FadeEnd::Broken(e) } else { FadeEnd::Stopped });
                }
            };
        }
        take(&mut qo, &mut bo[..n * 2]);
        take(&mut qi, &mut bi[..n * 2]);
        mix_block(&bo[..n * 2], &bi[..n * 2], &mut bm[..n * 2], done, total, pl.in_gain);
        if !pipe.feed(&ceiling.pass(&bm[..n * 2])) { return Ok(FadeEnd::Stopped); }
        done += n;

        // halfway: from here on the listener hears mostly the new track -> switch position / events
        if !switched && done * 2 >= total {
            switched = true;
            let ahead_ms = (qi.len() / 2 + ceiling.held_frames()) as u64 * 1000 / 48_000;
            let at = inc.pos_ms().saturating_sub(ahead_ms);
            ctl.position_ms.store(at, Relaxed);
            ctl.from_ms.store(at, Relaxed);
            ctl.cur_len_ms.store(inc.len_ms.unwrap_or(0), Relaxed);
            pipe.pos_frac = 0.0;
            ctl.track_seq.fetch_add(1, SeqCst);
            tracing::debug!("crossfade: halfway, the player now reports the new track (position {} ms)", ctl.position_ms.load(Relaxed));
            if let Some(cb) = ctl.handoff_cb() { cb(if manual { Handoff::Manual } else { Handoff::Natural }); }
        }
        // the incoming track is shorter than the fade: nothing left to fade into
        if i_eof && qi.is_empty() { tracing::debug!("crossfade: the new track ended before the fade did ({done}/{total} frames)"); break; }
    }
    if !pipe.feed(&ceiling.end()) { return Ok(FadeEnd::Stopped); }
    if !qi.is_empty() {
        let rest: Vec<f32> = qi.drain(..).collect();
        if !pipe.feed(&rest) { return Ok(FadeEnd::Stopped); }
    }
    Ok(FadeEnd::Done(inc))
}

// ---------------------------------------------------------------- main loop
/// Blocking. Run on a dedicated thread (see `spawn`). `throttle=false` decodes as fast as possible (benchmarks).
pub fn run(input: Input, chain: Arc<Mutex<crate::dsp::FilterChain>>, tx: Producer<Packet>, ctl: Arc<Control>, start_ms: i64, throttle: bool) -> Result<Stats, String> {
    let (c2, c3) = (chain.clone(), ctl.clone());
    let shown = Track::shown(&input);
    let t0 = Instant::now();
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || run_inner(input, c2, tx, c3, start_ms, throttle)))
        .unwrap_or_else(|p| {
            // the reason used to be thrown away: it is the first thing needed to find a crash
            let why = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "(no message)".into());
            tracing::error!(easy = %say!(en: "The player broke on this song ({shown}): {why}", th: "ตัวเล่นเพลงผิดพลาดกับเพลงนี้ ({shown}): {why}", es: "El reproductor falló con esta canción ({shown}): {why}"), "producer panicked while playing {shown}: {why}");
            chain.clear_poison();
            Err("decoder crashed on this track".to_string())
        });
    match &res {
        Ok(st) => tracing::debug!("producer: {shown} finished after {:.1} s: {} frames ({} passthrough), {} crossfades, {} gapless hand-offs, source {} Hz",
            t0.elapsed().as_secs_f64(), st.frames, st.passthrough_frames, st.crossfades, st.handoffs, st.source_rate),
        Err(e) => tracing::warn!(easy = "", "producer: {shown} ended with an error after {:.1} s: {e}", t0.elapsed().as_secs_f64()),
    }
    if let Err(e) = &res { if let Ok(mut g) = ctl.error.lock() { *g = Some(e.clone()); } }
    ctl.finished.store(true, SeqCst);
    res
}

fn run_inner(input: Input, chain: Arc<Mutex<crate::dsp::FilterChain>>, tx: Producer<Packet>, ctl: Arc<Control>, start_ms: i64, throttle: bool) -> Result<Stats, String> {
    let _ = ctl.worker.set(std::thread::current());
    let hint0 = ctl.len_hint_ms.load(Relaxed);
    let hint0 = (hint0 > 0).then_some(hint0);
    // on a line of its own: the lock must be free while the track is looked for and opened, or a new volume, a filter and with
    // them a skip would wait for that
    let volume = chain.lock().unwrap_or_else(|e| e.into_inner()).only_volume();
    // as fast as possible = a benchmark: that measures the encoder
    let mut cur = ctl.open_with(|| if throttle { Track::open_shared(&input, start_ms, hint0, volume) } else { Track::open(&input, start_ms, hint0) })?;
    ctl.cur_len_ms.store(cur.len_ms.unwrap_or(0), Relaxed);

    let mut pipe = Pipe {
        chain, enc: OpusEnc::new()?, acc: Vec::with_capacity(FRAME_SAMPLES * 8), fs: framemode::frame_samples(), fbuf: [0.0; FRAME_SAMPLES * 2],
        tx, ctl: ctl.clone(), throttle, peaks: cpushare::max().then(crossfade::Ceiling::of_songs), stats: Stats::default(), cx: cfg().complexity, healthy: 0, tsbuf: Vec::new(), owed: false, tempo: 1.0, pos_frac: 0.0, idle: false, fresh: 0, mixed: false, primed: false, cx_log: vlog::Throttle::new(),
    };
    pipe.stats.codec = cur.codec.clone();
    pipe.stats.source_rate = cur.source_rate;
    tracing::debug!("producer: playing {} from {} ms: frame {} ms, ring {} frames (keeps {} ahead, refill burst {}), Opus complexity {}, adaptive={}, throttle={}, passthrough allowed={}",
        cur.label, start_ms.max(0), framemode::frame_ms(), framemode::ring_frames(), cfg().target_ahead, cfg().burst, cfg().complexity, cfg().adaptive, throttle, framemode::allow_passthrough());
    if start_ms > 0 { ctl.position_ms.store(start_ms as u64, Relaxed); }

    let hand_back = env_i("AW_XF_HANDBACK", 1) != 0;
    let mut cached_id = u32::MAX;
    let mut cached_next: Option<NextTrack> = None;
    let mut pref: Option<mpsc::Receiver<Result<Track, String>>> = None;
    let mut ready: Option<Track> = None;
    let mut level = Level::new(2 * 48_000);              // ~2 s of the current track, only kept while a next track is queued
    let mut quiet = Silence::new(crossfade::SILENCE_DB);
    let stat_every = vlog::stats_interval();
    let mut stat_at = Instant::now();
    let mut last_mode: Option<Mode> = None;
    let mut ran_out = false;   // `cur` has nothing more to read

    'play: loop {
        if ctl.stop.load(Relaxed) { break; }
        if let Some(iv) = stat_every {
            if stat_at.elapsed() >= iv {
                stat_at = Instant::now();
                let occ = framemode::ring_frames().saturating_sub(pipe.tx.slots());
                let (f, pf) = (pipe.stats.frames, pipe.stats.passthrough_frames);
                tracing::debug!("producer stats: {} at {} / {:?} ms, buffer {occ}/{} frames, sent {f} frames ({}% passthrough), Opus complexity {}, tempo {:.3}, next queued={}, loading={}, loaded={}",
                    cur.label, ctl.position_ms.load(Relaxed), cur.len_ms, framemode::ring_frames(), (pf * 100).checked_div(f).unwrap_or(0), pipe.cx, pipe.tempo,
                    cached_next.is_some(), pref.is_some(), ready.is_some());
            }
        }
        let s = ctl.seek_ms.load(SeqCst);
        if s >= 0 {
            let t_seek = Instant::now();
            tracing::debug!("seek requested: {} ms -> {s} ms", ctl.position_ms.load(Relaxed));
            match ctl.open_with(|| cur.seek(s)) {
                Ok(()) => {
                    tracing::debug!("seek to {s} ms done in {} ms", t_seek.elapsed().as_millis());
                    ran_out = false;
                    ctl.from_ms.store(s as u64, Relaxed);
                    ctl.epoch.fetch_add(1, SeqCst);
                    ctl.position_ms.store(s as u64, Relaxed);
                    pipe.acc.clear();
                    if let Some(p) = &mut pipe.peaks { p.clear(); }
                    pipe.primed = false;
                    pipe.fresh = 0;
                    pipe.chain.lock().unwrap_or_else(|e| e.into_inner()).reset_state();
                    pref = None; ready = None; level.reset(); quiet.reset();
                }
                Err(e) => tracing::warn!(easy = %say!(en: "Cannot jump to {to} in this song, it plays on", th: "เลื่อนไปที่ {to} ไม่ได้ จะเล่นต่อจากเดิม", es: "No se puede saltar a {to}, la canción sigue donde estaba", to = crate::say::length(s.max(0) as u64)), "seek to {s} ms refused, still playing from the old position: {e}"),
            }
            // only now: until here the player says that it is on its way there. Asked for another place meanwhile: that is next
            let _ = ctl.seek_ms.compare_exchange(s, -1, SeqCst, SeqCst);
            continue;
        }

        // ---- what is queued next?
        let nid = ctl.next_id.load(SeqCst);
        if nid != cached_id {
            cached_id = nid;
            cached_next = ctl.next.lock().ok().and_then(|g| g.clone());
            match &cached_next {
                Some(n) => tracing::debug!("next track queued (id {nid}): {} start {} ms, length {:?} ms", Track::shown(&n.input), n.start_ms, n.len_ms),
                None if nid == 0 => {}   // nothing has ever been queued: not worth a line
                None => tracing::debug!("next track cleared (id {nid})"),
            }
            pref = None; ready = None;
        }
        let xf = ctl.xfade_ms.load(Relaxed);
        let smart = ctl.xfade_smart.load(Relaxed);
        let manual = ctl.skip_fade.load(SeqCst) && cached_next.is_some();
        let xf_eff = if manual { xf.max(crossfade::MIN_FADE_MS) } else { xf };
        // on a small host and in the light mode the first seconds are not decoded only to cut off some silence
        let analyse = smart && (xf_eff > 0 || !cpushare::thrifty());
        // the owner may want it to end sooner (`set_end`)
        let end_ms = ctl.end_of(ctl.track_seq.load(Relaxed));
        let len_ms = match (cur.len_ms, end_ms) { (Some(l), Some(e)) => Some(l.min(e)), (l, e) => l.or(e) };
        let remaining_ms = len_ms.map(|l| l.saturating_sub(cur.pos_ms()));

        // ---- start the loader shortly before it is needed
        if let Some(nt) = cached_next.as_ref() {
            if pref.is_none() && ready.is_none() {
                let soon = manual || remaining_ms.map(|r| r <= xf as u64 + PREFETCH_LEAD_MS).unwrap_or(false);
                if soon {
                    tracing::debug!("prefetch: loading the next track {} now (remaining {:?} ms, fade {} ms, manual skip={manual})", Track::shown(&nt.input), remaining_ms, xf);
                    pref = Some(spawn_prefetch(nt.clone(), analyse, pipe.volume()));
                }
            }
        }
        let polled = pref.as_ref().map(|r| r.try_recv());
        let mut failed: Option<String> = None;
        match polled {
            Some(Ok(Ok(t))) => {
                tracing::debug!("prefetch: next track {} is ready (lead-in level {:.1} dB, length {:?} ms)", t.label, t.rms_in_db, t.len_ms);
                ready = Some(t); pref = None;
            }
            Some(Ok(Err(e))) => { failed = Some(e); }
            Some(Err(mpsc::TryRecvError::Disconnected)) => { failed = Some("next-track loader stopped".into()); }
            _ => {}
        }
        if let Some(e) = failed {
            tracing::warn!(easy = "", "next track could not be loaded: {e}");
            // replaced meanwhile: the failure is about a track nobody waits for any more
            if ctl.claim_next(cached_id).is_some() { if let Some(cb) = ctl.handoff_cb() { cb(Handoff::Failed(e)); } }
            continue;
        }

        // ---- plan the fade (cheap arithmetic) and decide whether it is time
        let tracking = xf_eff > 0 && cached_next.is_some();
        let mut pl_ms = 0u64;
        let mut warm = false;
        if tracking {
            let len_in = ready.as_ref().and_then(|r| r.len_ms).or(cached_next.as_ref().and_then(|n| n.len_ms));
            let pl = plan(&PlanIn { requested_ms: xf_eff, smart, manual: false, silence_cut: false, len_out_ms: len_ms, len_in_ms: len_in,
                                    rms_out_db: level.db(), rms_in_db: ready.as_ref().map(|r| r.rms_in_db).unwrap_or(-120.0) });
            pl_ms = pl.frames as u64 / 48;
            warm = remaining_ms.map(|r| r <= pl_ms + WARM_MS).unwrap_or(false);
        }
        let mut go: Option<(bool, bool)> = None;   // (manual, silence_cut)
        if ready.is_some() && tracking {
            if manual { go = Some((true, false)); }
            else if remaining_ms.map(|r| r <= pl_ms).unwrap_or(false) { go = Some((false, false)); }
            else if smart && quiet.run_ms() >= SILENCE_CUT_MS && remaining_ms.map(|r| r <= SILENCE_WINDOW_MS).unwrap_or(false) { go = Some((false, true)); }
        }
        if let Some((man, sil)) = go {
            if let (Some(inc), Some(nt)) = (ready.take(), cached_next.clone()) {
                let Some(claimed) = ctl.claim_next(cached_id) else { continue };   // replaced just now: look again
                let pl = plan(&PlanIn { requested_ms: xf_eff, smart, manual: man, silence_cut: sil, len_out_ms: len_ms, len_in_ms: inc.len_ms,
                                        rms_out_db: level.db(), rms_in_db: inc.rms_in_db });
                tracing::debug!("crossfade: {} -> {}: {} ms (manual={man}, silence cut={sil}), {:?} ms of the old track left, levels old {:.1} dB / new {:.1} dB, new track gain {:.2}",
                    cur.label, inc.label, pl.frames / 48, remaining_ms, level.db(), inc.rms_in_db, pl.in_gain);
                let t_fade = Instant::now();
                pipe.mixed = true;
                let ended = run_fade(&mut cur, inc, pl, man, &mut pipe, &ctl);
                pipe.mixed = false;
                match ended? {
                    FadeEnd::Done(mut t) => {
                        ran_out = false;
                        tracing::debug!("crossfade finished in {} ms, now playing {}", t_fade.elapsed().as_millis(), t.label);
                        last_mode = None;
                        pipe.stats.crossfades += 1;
                        t.force_decode = !hand_back;
                        cur = t;
                        level.reset(); quiet.reset(); pref = None;
                    }
                    FadeEnd::Stopped => { tracing::debug!("crossfade: stopped after {} ms", t_fade.elapsed().as_millis()); break }
                    // seek pending: handled at the top of the loop, the next track is loaded again later
                    FadeEnd::Aborted => {
                        tracing::debug!("crossfade: aborted after {} ms by a seek", t_fade.elapsed().as_millis());
                        if !ctl.unclaim_next(nt, claimed, man) { if let Some(cb) = ctl.handoff_cb() { cb(Handoff::Dropped); } }
                    }
                    FadeEnd::Broken(e) => {
                        tracing::warn!(easy = "", "crossfade: the next track broke off after {} ms, the current one goes on: {e}", t_fade.elapsed().as_millis());
                        last_mode = None;
                        if let Some(cb) = ctl.handoff_cb() { cb(Handoff::Failed(e)); }
                    }
                }
                continue;
            }
        }

        // ---- normal playback of the current track
        let mode = if cur.force_decode || !framemode::allow_passthrough() || !(pipe.acc.is_empty() && pipe.volume().is_some_and(|v| v as f32 == cur.gain)) { Mode::Decode }
                   else if warm { Mode::Warm } else { Mode::Pass };
        if cur.opus_dec.is_some() && mode != Mode::Decode && !pipe.let_go() { break; }
        if cur.opus_dec.is_some() && last_mode != Some(mode) {
            last_mode = Some(mode);
            let why = match mode {
                Mode::Pass => "source packets are forwarded untouched",
                Mode::Warm => "forwarding untouched, decoder kept warm for the coming crossfade",
                Mode::Decode if cur.force_decode => "decoding after a crossfade (AW_XF_HANDBACK=0)",
                Mode::Decode if !framemode::allow_passthrough() => "passthrough is off in this frame mode",
                Mode::Decode if !pipe.acc.is_empty() => "the encoder still holds samples",
                Mode::Decode => "filters / effects are active",
            };
            tracing::debug!("track {}: opus {}: {why}", cur.label, match mode { Mode::Pass => "PASSTHROUGH", Mode::Warm => "WARM passthrough", Mode::Decode => "DECODE + re-encode" });
        }
        let at = cur.pos_ms();
        let mut item = if ran_out || end_ms.is_some_and(|e| at >= e) { Item::Eof } else { cur.next(mode)? };
        if let (Item::Pcm(v), Some(e)) = (&mut item, end_ms) { v.truncate((e - at).saturating_mul(96) as usize); }
        match item {
            Item::Pcm(v) => {
                if tracking { level.push(&v); quiet.push(&v); }
                if !pipe.feed(&v) { break; }
            }
            Item::Opus(b) => {
                if tracking && cur.warm_frames > 0 {
                    let n = cur.warm_frames * 2;
                    level.push(&cur.pcm_opus[..n]);
                    quiet.push(&cur.pcm_opus[..n]);
                }
                if !pipe.emit(b, true, FRAME_SAMPLES) { break; }       // PASSTHROUGH: no decode / encode (source packets are 20 ms)
            }
            Item::Eof => {
                // end of this track: gapless hand-off if something is queued, otherwise we are done
                tracing::debug!("end of {} at {} ms ({} frames decoded), next queued={}, next ready={}", cur.label, cur.pos_ms(), cur.frames, cached_next.is_some(), ready.is_some());
                // Not a moment of sound came out of it. That is a broken track, not one that was played: as one to repeat it would
                // go round without a pause, asking its host again each time
                if cur.frames == 0 && cur.start_ms == 0 && end_ms.is_none() { return Err("there is no sound in this file".into()); }
                // an end that the owner has set can still be moved
                ran_out = !end_ms.is_some_and(|e| cur.pos_ms() >= e);
                let loaded = loop {
                    let Some(nt) = cached_next.clone() else { if pipe.wait_for_more(cached_id) { continue 'play } else { break 'play } };
                    // what is heard is still this track: a seek is meant for it
                    if ctl.seek_ms.load(SeqCst) >= 0 { continue 'play; }
                    ctl.opening.store(true, Relaxed);
                    let loaded = match (ready.take(), pref.take()) {
                        (Some(t), _) => Ok(t),
                        // it is being loaded already: that is done sooner than to begin again
                        (None, Some(rx)) => {
                            let current = || !ctl.stop.load(Relaxed) && ctl.next_id.load(SeqCst) == cached_id && ctl.seek_ms.load(SeqCst) < 0;
                            loop {
                                match rx.recv_timeout(Duration::from_millis(50)) {
                                    Ok(r) => break r,
                                    Err(mpsc::RecvTimeoutError::Timeout) if current() => {}
                                    Err(mpsc::RecvTimeoutError::Timeout) => break Err("not wanted any more".into()),
                                    Err(mpsc::RecvTimeoutError::Disconnected) => break Err("next-track loader stopped".into()),
                                }
                            }
                        }
                        (None, None) => Track::open_shared(&nt.input, nt.start_ms, nt.len_ms, pipe.volume()).and_then(|mut t| {
                            if analyse && nt.start_ms == 0 { t.prepare_lead()?; }
                            Ok(t)
                        }),
                    };
                    ctl.opening.store(false, Relaxed);
                    if ctl.seek_ms.load(SeqCst) >= 0 { continue 'play; }
                    if ctl.claim_next(cached_id).is_some() { break loaded; }
                    // opening takes a while: the owner stopped us or queued something else meanwhile
                    if ctl.stop.load(Relaxed) { break 'play; }
                    let g = ctl.next_slot();
                    (cached_id, cached_next) = (ctl.next_id.load(SeqCst), g.clone());
                };
                match loaded {
                    Ok(t) => {
                        tracing::debug!("gapless hand-off to {}", t.label);
                        last_mode = None;
                        // less than one packet of the old track is left: fill it up, or the encoder would hold samples
                        // for ever and the packets of the new track could never be forwarded
                        if t.opus_dec.is_some() && framemode::allow_passthrough() { pipe.fill_packet(); }
                        cur = t;
                        ran_out = false;
                        pipe.stats.handoffs += 1;
                        pipe.pos_frac = 0.0;
                        ctl.position_ms.store(cur.pos_ms(), Relaxed);
                        ctl.from_ms.store(cur.pos_ms(), Relaxed);
                        ctl.cur_len_ms.store(cur.len_ms.unwrap_or(0), Relaxed);
                        ctl.track_seq.fetch_add(1, SeqCst);
                        if let Some(cb) = ctl.handoff_cb() { cb(Handoff::Natural); }
                        level.reset(); quiet.reset(); pref = None;
                    }
                    Err(e) => {
                        tracing::warn!(easy = "", "hand-off to the next track failed: {e}");
                        if let Some(cb) = ctl.handoff_cb() { cb(Handoff::Failed(e)); }
                        // the owner may have put another one in its place
                        continue;
                    }
                }
            }
        }
    }
    if !ctl.stop.load(Relaxed) { pipe.flush_tail(); }
    Ok(pipe.stats.clone())
}

/// One OS thread per *playing* track (mostly parked while the ring is full). A bounded pool is a later optimisation.
pub fn spawn(input: Input, chain: Arc<Mutex<crate::dsp::FilterChain>>, tx: Producer<Packet>, ctl: Arc<Control>, start_ms: i64) {
    let c = ctl.clone();
    let spawned = std::thread::Builder::new().name("aw-producer".into()).stack_size(1 << 20)
        .spawn(move || run(input, chain, tx, ctl, start_ms, true));
    if let Err(e) = spawned {
        // out of threads: fail this track only
        *c.error.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("cannot start decoder: {e}"));
        c.finished.store(true, SeqCst);
    }
}

#[cfg(test)]
mod skip_tests {
    use super::*;
    use std::io::{Read, Write};

    /// a file that cannot be read any further after so many packets
    struct Breaks(Box<dyn FormatReader>, u32);
    impl FormatReader for Breaks {
        fn try_new(_: MediaSourceStream, _: &FormatOptions) -> symphonia::core::errors::Result<Self> { unimplemented!() }
        fn cues(&self) -> &[symphonia::core::formats::Cue] { self.0.cues() }
        fn metadata(&mut self) -> symphonia::core::meta::Metadata<'_> { self.0.metadata() }
        fn seek(&mut self, m: SeekMode, to: SeekTo) -> symphonia::core::errors::Result<symphonia::core::formats::SeekedTo> { self.0.seek(m, to) }
        fn tracks(&self) -> &[symphonia::core::formats::Track] { self.0.tracks() }
        fn next_packet(&mut self) -> symphonia::core::errors::Result<symphonia::core::formats::Packet> {
            if self.1 == 0 { return Err(SymError::IoError(std::io::Error::other("reset by peer"))); }
            self.1 -= 1;
            self.0.next_packet()
        }
        fn into_inner(self: Box<Self>) -> MediaSourceStream { unimplemented!() }
    }

    /// A 2 s fade from one track into another. One of them breaks off after so many ms. (how the fade ended, ms of sound, hand-offs)
    fn fade_with_a_break(old_ms: Option<u32>, new_ms: Option<u32>) -> (String, u64, u32) {
        let url = serve(4);
        let open = |breaks: Option<u32>| {
            let mut t = Track::open(&Input::Url(url.clone()), 0, None).unwrap();
            let frames = match t.format.next_packet() { Ok(p) => p.dur() as u32, Err(e) => panic!("{e}") };
            if let Some(ms) = breaks { t.format = Box::new(Breaks(std::mem::replace(&mut t.format, Box::new(Breaks(Track::open(&Input::Url(url.clone()), 0, None).unwrap().format, 0))), ms * 48 / frames)); }
            t
        };
        let (mut a, b) = (open(old_ms), open(new_ms));
        let ctl = Control::new();
        let (tx, mut rx) = packet_ring();
        let mut pipe = Pipe {
            chain: Arc::new(Mutex::new(crate::dsp::FilterChain::new(48000))), enc: OpusEnc::new().unwrap(), acc: Vec::new(), fs: FRAME_SAMPLES, fbuf: [0.0; FRAME_SAMPLES * 2],
            tx, ctl: ctl.clone(), throttle: false, peaks: None, stats: Stats::default(), cx: 0, healthy: 0, tsbuf: Vec::new(), owed: false, tempo: 1.0, pos_frac: 0.0, idle: false, fresh: 0, mixed: true, primed: false, cx_log: vlog::Throttle::new(),
        };
        let done = Arc::new(AtomicBool::new(false));
        let d = done.clone();
        let sound = std::thread::spawn(move || {
            let mut ms = 0;
            loop { match rx.pop() { Ok(p) => ms += p.samples as u64 / 48, Err(_) if d.load(SeqCst) => return ms, Err(_) => std::thread::sleep(Duration::from_millis(1)) } }
        });
        let pl = plan(&PlanIn { requested_ms: 2_000, smart: false, manual: false, silence_cut: false, len_out_ms: None, len_in_ms: None, rms_out_db: -20.0, rms_in_db: -20.0 });
        let end = match run_fade(&mut a, b, pl, false, &mut pipe, &ctl) {
            Ok(FadeEnd::Done(_)) => "done".to_string(), Ok(FadeEnd::Broken(e)) => format!("new one broken: {e}"), Err(e) => format!("error: {e}"), Ok(_) => "stopped".into(),
        };
        done.store(true, SeqCst);
        (end, sound.join().unwrap(), ctl.track_seq.load(SeqCst))
    }

    #[test]
    fn a_track_that_breaks_off_in_a_fade_takes_only_itself_along() {
        // the old one is on its way out: before and after the hand-off the new one goes on
        for ms in [500, 1_500] { assert_eq!(fade_with_a_break(Some(ms), None), ("done".into(), 2_000, 1), "the old one after {ms} ms"); }
        // the new one before it is the current one: that stays what it is
        let (end, ms, n) = fade_with_a_break(None, Some(500));
        assert!(end.starts_with("new one broken: demux") && (400..=600).contains(&ms) && n == 0, "{end} {ms} {n}");
        let (end, _, n) = fade_with_a_break(None, Some(1_500));
        assert!(end.starts_with("error: demux") && n == 1, "{end} {n}");
    }

    /// a mono WAV whose sample value says in which second it lies, served with range requests
    fn serve(seconds: u32) -> String {
        const RATE: u32 = 48_000;
        let n = seconds * RATE * 2;
        let mut f = b"RIFF".to_vec();
        f.extend((36 + n).to_le_bytes());
        f.extend(b"WAVEfmt ");
        for v in [16u32, 0x0001_0001, RATE, RATE * 2, 0x0010_0002] { f.extend(v.to_le_bytes()); }
        f.extend(b"data");
        f.extend(n.to_le_bytes());
        for i in 0..seconds * RATE { f.extend(((i / RATE) as i16 * 1000).to_le_bytes()); }
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || while let Ok((mut s, _)) = l.accept() {
            let mut b = [0u8; 4096];
            let k = s.read(&mut b).unwrap_or(0);
            let req = String::from_utf8_lossy(&b[..k]).to_ascii_lowercase();
            let from = req.split("bytes=").nth(1).and_then(|r| r.split('-').next()?.parse::<usize>().ok()).unwrap_or(0).min(f.len() - 1);
            let _ = write!(s, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", f.len() - 1, f.len(), f.len() - from);
            let _ = s.write_all(&f[from..]);
        });
        format!("http://127.0.0.1:{port}/x.wav")
    }

    fn second_heard(t: &mut Track) -> i32 {
        let Ok(Item::Pcm(v)) = t.next(Mode::Decode) else { panic!("no audio") };
        (v[v.len() - 1] * 32.768).round() as i32
    }

    #[test]
    fn a_writer_that_rests_really_sleeps() {
        for most in [250, 375, 750, 1500] { for lead in 0..1600 { for at_it in [false, true] { for short in [false, true] {
            let r = rest(lead, most, at_it, || short);
            // `wait_for_less` returns at once if less than that are ready
            assert!(r.is_none_or(|less| less <= lead), "lead {lead}, most {most}: waits for less than {r:?}");
            assert_eq!(r.is_some(), lead >= if at_it { most } else { most * 2 / 3 } || (short && lead >= 250), "lead {lead}, most {most}");
        } } } }
    }

    #[test]
    fn the_track_begins_after_the_part_left_out() {
        let url = serve(12);
        let mut t = Track::open(&Input::Url(format!("{url}{}4000", crate::sources::SKIP_MARK)), 0, None).unwrap();
        assert_eq!((second_heard(&mut t), t.len_ms), (4, Some(8_000)));
        assert!(t.pos_ms() < 500, "the position does not count it: {}", t.pos_ms());
        t.seek(3_000).unwrap();
        assert_eq!(second_heard(&mut t), 7);
        assert!((3_000..3_500).contains(&t.pos_ms()));
        t.seek(0).unwrap();
        assert_eq!(second_heard(&mut t), 4);
        let mut t = Track::open(&Input::Url(format!("{url}{}4000", crate::sources::SKIP_MARK)), 2_000, None).unwrap();
        assert_eq!(second_heard(&mut t), 6);
        let mut t = Track::open(&Input::Url(url), 0, None).unwrap();
        assert_eq!((second_heard(&mut t), t.len_ms), (0, Some(12_000)));
    }

    /// the same file, but every answer takes `wait`; and how often it was asked for
    fn slowly(url: &str, wait: Duration) -> (String, Arc<AtomicU32>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (port, to, asked) = (l.local_addr().unwrap().port(), url["http://".len()..].split('/').next().unwrap().to_string(), Arc::new(AtomicU32::new(0)));
        let count = asked.clone();
        std::thread::spawn(move || while let Ok((mut s, _)) = l.accept() {
            count.fetch_add(1, SeqCst);
            let to = to.clone();
            std::thread::spawn(move || {
                let mut b = [0u8; 4096];
                let k = s.read(&mut b).unwrap_or(0);
                std::thread::sleep(wait);
                let mut from = std::net::TcpStream::connect(to).unwrap();
                from.write_all(&b[..k]).unwrap();
                let _ = std::io::copy(&mut from, &mut s);
            });
        });
        (format!("http://127.0.0.1:{port}/x.wav"), asked)
    }

    /// A short song ends while the next one is still being loaded: that load is waited for, it is not begun again.
    #[test]
    fn a_song_that_is_being_loaded_is_not_loaded_a_second_time() {
        let (next, asked) = slowly(&serve(6), Duration::from_millis(2_500));
        let (ctl, seen) = (Control::new(), Arc::new(Mutex::new(Vec::new())));
        let s = seen.clone();
        ctl.set_on_handoff(Some(Arc::new(move |h| s.lock().unwrap().push(format!("{h:?}")))));
        ctl.set_crossfade(0, true);
        ctl.set_next(Some(NextTrack { input: Input::Url(next), start_ms: 0, len_ms: Some(6_000) }));
        let (tx, mut rx) = packet_ring();
        let t = Instant::now();
        spawn(Input::Url(serve(2)), Arc::new(Mutex::new(crate::dsp::FilterChain::new(48_000))), tx, ctl.clone(), 0);
        // one room listens
        while ctl.track_seq.load(SeqCst) == 0 {
            let _ = rx.pop();
            assert!(t.elapsed() < Duration::from_secs(12), "{:?}", seen.lock().unwrap());
            std::thread::sleep(Duration::from_millis(19));
        }
        ctl.stop_now();
        assert_eq!((asked.load(SeqCst), seen.lock().unwrap().clone()), (1, vec!["Natural".to_string()]));
        assert!(t.elapsed() < Duration::from_millis(4_000), "it would be 5 s: {:?}", t.elapsed());
    }

    #[test]
    fn a_slowed_upload_is_played_at_its_first_speed() {
        // 12 s in the file, 10 s as it is heard: second 6 of the file comes after 5 s
        let input = Input::Url(format!("{}{}0*1.2", serve(12), crate::sources::SKIP_MARK));
        let mut t = Track::open(&input, 0, None).unwrap();
        assert_eq!((second_heard(&mut t), t.len_ms), (0, Some(10_000)));
        let mut q = VecDeque::new();
        while !t.fill(&mut q, 48_000 * 20).unwrap() {}
        assert!((q.len() as i32 / 2 - 480_000).abs() < 2_000, "{} frames", q.len() / 2);
        let at = |s: f64| (q[(s * 48_000.0) as usize * 2] * 32.768).round() as i32;
        assert_eq!([0.4, 1.0, 5.1, 9.5].map(at), [0, 1, 6, 11]);
        t.seek(5_100).unwrap();
        assert_eq!(second_heard(&mut t), 6);
        assert!((5_100..5_300).contains(&t.pos_ms()), "{}", t.pos_ms());
        // a part, slower
        let mut t = Track::open(&Input::Url(format!("{}{}4000+7000*0.8", serve(12), crate::sources::SKIP_MARK)), 0, None).unwrap();
        assert_eq!(t.len_ms, Some(7_000));
        let mut soon = |t: &mut Track| { q.clear(); t.fill(&mut q, 9_600).unwrap(); (q[9_600 * 2 - 1] * 32.768).round() as i32 };
        assert_eq!(soon(&mut t), 4);
        t.seek(5_100).unwrap();
        assert_eq!(soon(&mut t), 8);
        assert_eq!((played_rate(44_100, 1.0), played_rate(44_100, 1.1107), played_rate(48_000, 0.9)), (44_100, 48_960, 43_200));
    }

    #[test]
    fn a_part_of_a_file_ends_where_the_track_ends() {
        let url = serve(20);
        let input = Input::Url(format!("{url}{}4000+7000", crate::sources::SKIP_MARK));
        let mut t = Track::open(&input, 0, None).unwrap();
        assert_eq!(t.len_ms, Some(7_000));
        let rest = |t: &mut Track| { let mut q = VecDeque::new(); while !t.fill(&mut q, 48_000).unwrap() { q.reserve(1); if q.len() >= 96_000 { q.drain(..q.len() - 4_800); } } q };
        let q = rest(&mut t);
        assert!((7_000..7_150).contains(&t.pos_ms()), "{}", t.pos_ms());
        assert!(q.iter().rev().take(200).all(|v| v.abs() < 0.001) && q[0].abs() < 0.1, "it fades: {:?}", q[0]);
        t.seek(5_000).unwrap();
        assert_eq!(second_heard(&mut t), 9, "not faded yet");
        t.seek(9_000).unwrap();
        assert!(matches!(t.next(Mode::Decode), Ok(Item::Eof)), "past its end");
        // longer than the file: the file decides
        assert_eq!(Track::open(&Input::Url(format!("{url}{}0+70000", crate::sources::SKIP_MARK)), 0, None).unwrap().len_ms, Some(20_000));
        let mut v = vec![1.0f32; 8];
        fade_to_end(&mut v, 0, 1_000_000);
        assert_eq!(v, [1.0; 8]);
    }
}

#[cfg(test)]
mod sniff_tests {
    use super::*;
    use std::io::{Cursor, Read, Seek, SeekFrom};
    use symphonia::core::io::ReadOnlySource;

    fn wrap(data: Vec<u8>, seekable: bool) -> (SniffSource, Arc<Mutex<Head>>) {
        let head = Arc::new(Mutex::new(Head::new()));
        let inner: Box<dyn MediaSource> = if seekable { Box::new(Cursor::new(data)) } else { Box::new(ReadOnlySource::new(Cursor::new(data))) };
        (SniffSource { inner, head: head.clone(), label: "test".into(), slow: vlog::Throttle::new() }, head)
    }

    fn probe_bytes(data: Vec<u8>, seekable: bool) -> (String, bool) {
        let (src, head) = wrap(data, seekable);
        let mss = MediaSourceStream::new(Box::new(src), MediaSourceStreamOptions::default());
        let mut hint = Hint::new();
        hint.with_extension("mp3");
        match symphonia::default::get_probe().format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default()) {
            Ok(_) => ("OK".to_string(), false),
            Err(e) => probe_failure(&e, &head),
        }
    }

    #[test]
    fn html_error_page_is_named() {
        let mut page = b"<!DOCTYPE html><html><head><title>Access Denied</title></head>".to_vec();
        page.extend(std::iter::repeat_n(b'x', 190_000));
        for seekable in [true, false] {
            let (m, retry) = probe_bytes(page.clone(), seekable);
            assert!(m.contains("web page") && m.contains("bytes") && m.contains("Access Denied"), "{m}");
            assert!(!retry);
        }
    }

    #[test]
    fn json_error_is_named() {
        let (m, retry) = probe_bytes(br#"{"error":"forbidden","message":"token expired"}"#.to_vec(), true);
        assert!(m.contains("JSON") && m.contains("token expired")); assert!(!retry);
    }

    #[test]
    fn mp4_is_named() {
        let mut d = vec![0, 0, 0, 24];
        d.extend_from_slice(b"ftypiso5");
        d.extend(std::iter::repeat_n(0u8, 2000));
        let (m, retry) = probe_bytes(d, true);
        assert!(m.contains("MP4/M4A") && m.contains("iso5")); assert!(!retry);
    }

    #[test]
    fn empty_and_cut_audio_are_retried() {
        let (m, r) = probe_bytes(Vec::new(), true);
        assert!(m.contains("no data") && r);
        let (m, r) = probe_bytes(b"ID3\x04\x00\x00\x00\x00\x00\x05abcde".to_vec(), true);
        assert!(m.contains("MP3") && r);
    }

    #[test]
    fn unknown_shows_hex() {
        let (m, r) = probe_bytes(vec![0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 1, 2, 3, 4, 5, 6, 7, 8], true);
        assert!(m.contains("12 34 56") && !r);
    }

    #[test]
    fn head_is_only_taken_from_the_start() {
        let (mut s, head) = wrap((0u8..=255).collect(), true);
        let mut b = [0u8; 4];
        s.seek(SeekFrom::Start(100)).unwrap();
        s.read_exact(&mut b).unwrap();
        assert!(head.lock().unwrap().buf.is_empty());          // a read from the middle is not the head
        s.seek(SeekFrom::Start(0)).unwrap();
        s.read_exact(&mut b).unwrap();
        let h = head.lock().unwrap();
        assert_eq!(h.buf, vec![0, 1, 2, 3]);
        assert_eq!(h.max_pos, 104);
        assert_eq!(h.seeks, 2);
    }

    #[test]
    fn transfer_statistics_are_kept_for_the_verbose_log() {
        let (mut s, head) = wrap(vec![7u8; 5000], true);
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        let h = head.lock().unwrap();
        assert_eq!(h.max_pos, 5000);
        assert!(h.reads >= 2, "a read that returns 0 bytes marks the end: {}", h.reads);
        assert!(h.first_byte_ms.is_some());
        assert_eq!(h.eof_at, Some(5000));
        assert!(h.read_error.is_none());
    }

    #[test]
    fn a_failing_source_is_remembered() {
        struct Broken;
        impl Read for Broken { fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> { Err(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset by peer")) } }
        impl Seek for Broken { fn seek(&mut self, _: SeekFrom) -> std::io::Result<u64> { Ok(0) } }
        impl MediaSource for Broken { fn is_seekable(&self) -> bool { false } fn byte_len(&self) -> Option<u64> { None } }
        let head = Arc::new(Mutex::new(Head::new()));
        let mut s = SniffSource { inner: Box::new(Broken), head: head.clone(), label: "broken".into(), slow: vlog::Throttle::new() };
        assert!(s.read(&mut [0u8; 8]).is_err());
        assert!(head.lock().unwrap().read_error.as_deref().unwrap().contains("reset by peer"));
        drop(s);   // the closing summary must not panic
    }

    #[test]
    fn valid_wav_still_probes() {
        let n = 8000u32;
        let mut w = Vec::new();
        w.extend_from_slice(b"RIFF"); w.extend_from_slice(&(36 + n).to_le_bytes()); w.extend_from_slice(b"WAVEfmt ");
        w.extend_from_slice(&16u32.to_le_bytes()); w.extend_from_slice(&1u16.to_le_bytes()); w.extend_from_slice(&1u16.to_le_bytes());
        w.extend_from_slice(&8000u32.to_le_bytes()); w.extend_from_slice(&8000u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes()); w.extend_from_slice(&8u16.to_le_bytes());
        w.extend_from_slice(b"data"); w.extend_from_slice(&n.to_le_bytes()); w.extend(std::iter::repeat_n(128u8, n as usize));
        for seekable in [true, false] { assert_eq!(probe_bytes(w.clone(), seekable).0, "OK"); }
    }
}
