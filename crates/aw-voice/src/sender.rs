//! Runs on a scheduler shard thread, once per shard tick (20 ms basic mode, 10 or 5 ms in the short modes) per voice connection:
//! pop Opus packet -> DAVE E2EE -> RTP header -> AEAD transport -> UDP.
//!
//! Every packet carries its own length (`Packet::samples`: 960 = 20 ms, 480 = 10 ms, 240 = 5 ms). The RTP timestamp moves on by
//! exactly that length and the sender waits that many ticks before the next pop, so a short shard can also carry
//! 20 ms packets (untouched source Opus, the 20 ms end-of-track silence) with perfect timing.
//!
//! With AW_PACKET_MS=40 or 60 two or three packets that are ready go out as one (see pack.rs), and the next ticks are idle.
//!
//! Stall watchdog: if the producer delivers NO audio for AW_STALL_SECS seconds in a row while the player is
//! playing (network hang, crashed decoder thread, ...), the track is ended with an error instead of leaving the
//! player frozen forever. The client then gets TrackExceptionEvent + TrackEndEvent and can move on.
//! AW_STALL_SECS default 30, 0 = off (counted in real seconds, whatever the tick length). While a source is being opened
//! the limit is LOADING_SECS: looking for a song may take a minute on a slow host.
//!
//! Logging (see aw_engine::vlog): an empty buffer of 250 ms or more (audible stutter) always warns, with how long it lasted;
//! with AW_LOG_VERBOSE every underrun, pause/resume, seek-drop, first packet of a track and the end of a track is logged,
//! plus a stats line every AW_LOG_STATS_SECS seconds (packets sent, buffer fill, stutter ticks, position).
use aw_engine::say;
use crate::{crypto::Transport, dave::DaveCtx, pack, rtp::Rtp, udp};
use aw_engine::player::OPUS_SILENCE;
use aw_engine::producer::{Control, Packet};
use aw_engine::scheduler::Tickable;
use rtrb::Consumer;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

const SAMPLES_20MS: u32 = 960;
/// a source has this long to open (the slowest lookup, yt-dlp when nothing else has the song, gives up after about 60)
const LOADING_SECS: u32 = 90;

pub enum VoiceEvent {
    Connected,
    /// `ctl` tells which producer ended: a new track may have started before this event is read
    TrackEnded { ctl: Arc<Control>, error: Option<String> },
    Closed { code: u16, reason: String },
}

pub struct Active { pub cons: Consumer<Packet>, pub ctl: Arc<Control> }

/// Hand-over point between the player (control plane) and the voice sender (tick thread).
#[derive(Default)]
pub struct PlayerSlot { pub inner: Mutex<Option<Active>> }

/// `deficit` = ticks where the buffer was empty mid-track (your stutter KPI; the wait before a track's first packet is not counted). `nulled` = silence frames sent.
#[derive(Default)]
pub struct FrameStats { pub sent: AtomicU64, pub nulled: AtomicU64, pub deficit: AtomicU64, pub encrypt_failed: AtomicU64 }

/// AW_STALL_SECS in ticks of `tick_ms` (0 = watchdog off)
fn stall_limit_ticks(tick_ms: u32) -> u32 {
    static SECS: OnceLock<u64> = OnceLock::new();
    let secs = *SECS.get_or_init(|| std::env::var("AW_STALL_SECS").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(30));
    (secs.min(3600) * 1000 / tick_ms.max(1) as u64) as u32
}

/// how many ticks one packet of `samples` samples occupies (at least 1)
fn ticks_for(samples: u32, tick_ms: u32) -> u32 { (samples / (48 * tick_ms.max(1))).max(1) }

pub struct VoiceSender {
    sock: UdpSocket,
    transport: Transport,
    rtp: Rtp,
    dave: Arc<Mutex<DaveCtx>>,
    slot: Arc<PlayerSlot>,
    events: UnboundedSender<VoiceEvent>,
    stats: Arc<FrameStats>,
    closed: Arc<AtomicBool>,
    buf: Vec<u8>,
    kept: Vec<u8>,       // a packet that waits for the next one of the same go
    in_pairs: bool,      // the shard makes two ticks at once
    enc: Vec<u8>,
    joined: Vec<u8>,
    at_once: usize,      // packets of 20 ms that may go out as one (AW_PACKET_MS)
    first_tick: u64,     // number of the shard's tick at which this sender's first one is
    tick_ms: u32,        // shard tick: 20 (basic), 10 or 5
    stall_limit: u32,    // AW_STALL_SECS in ticks
    wait: u32,           // ticks still to skip because the last packet was longer than one tick
    playing: bool,
    silence_left: u8,
    stall: u32,   // consecutive ticks with an empty buffer mid-track
    loading: u32, // the same while a source is being opened
    waits_for: Weak<Control>, // the producer that these two are about
    enc_fail: u64, // consecutive frames dropped because DAVE encryption failed
    // ---- logging only
    label: String,          // e.g. the guild id, set by the connection
    ticks: u64,
    stat_ticks: u64,        // ticks between two stats lines (0 = off)
    under_ticks: u32,       // length of the underrun that is going on, in ticks
    was_paused: bool,
    last_fill: usize,       // packets waiting in the buffer at the last real tick
    last_pos: u64,
    long_under: aw_engine::vlog::Throttle,
    heard: Weak<Control>,   // the producer whose audio was sent last
}

impl VoiceSender {
    #[allow(clippy::too_many_arguments)]
    pub fn new(sock: UdpSocket, transport: Transport, rtp: Rtp, dave: Arc<Mutex<DaveCtx>>, slot: Arc<PlayerSlot>,
               events: UnboundedSender<VoiceEvent>, stats: Arc<FrameStats>, closed: Arc<AtomicBool>) -> Self {
        Self::with_tick(sock, transport, rtp, dave, slot, events, stats, closed, aw_engine::framemode::frame_ms())
    }

    /// `tick_ms` must be the period of the shard this sender runs on (20, 10 or 5)
    #[allow(clippy::too_many_arguments)]
    pub fn with_tick(sock: UdpSocket, transport: Transport, rtp: Rtp, dave: Arc<Mutex<DaveCtx>>, slot: Arc<PlayerSlot>,
               events: UnboundedSender<VoiceEvent>, stats: Arc<FrameStats>, closed: Arc<AtomicBool>, tick_ms: u32) -> Self {
        let tick_ms = tick_ms.clamp(1, 20);
        Self { sock, transport, rtp, dave, slot, events, stats, closed,
               buf: Vec::with_capacity(1500), kept: Vec::new(), in_pairs: aw_engine::scheduler::ticks_at_once() == 2, enc: Vec::with_capacity(1500), joined: Vec::new(), at_once: (aw_engine::framemode::packet_ms() / 20) as usize, first_tick: 0, tick_ms, stall_limit: stall_limit_ticks(tick_ms), wait: 0,
               playing: false, silence_left: 0, stall: 0, loading: 0, waits_for: Weak::new(), enc_fail: 0,
               label: String::new(), ticks: 0,
               stat_ticks: aw_engine::vlog::stats_interval().map(|d| (d.as_millis() as u64 / tick_ms as u64).max(1)).unwrap_or(0),
               under_ticks: 0, was_paused: false, last_fill: 0, last_pos: 0, long_under: aw_engine::vlog::Throttle::new(), heard: Weak::new() }
    }

    /// name used in the log lines of this sender (the connection passes the guild id)
    pub fn set_label(&mut self, label: impl Into<String>) { self.label = label.into(); }
    fn who(&self) -> &str { if self.label.is_empty() { "?" } else { &self.label } }

    /// `samples` = length of this packet per channel (960 = 20 ms, 480 = 10 ms, 240 = 5 ms): the RTP timestamp moves by that much
    fn send_opus(&mut self, opus: &[u8], samples: u32) {
        let res = self.dave.lock().unwrap_or_else(|e| e.into_inner()).encrypt(opus, &mut self.enc);
        let header = self.rtp.header_n(samples);
        let res = res.and_then(|()| if self.transport.seal(&header, &self.enc, &mut self.buf) { Ok(()) } else { Err("transport encryption failed".to_string()) });
        if let Err(e) = res {
            // never silent: the player would look "playing" while no sound leaves the server
            self.enc_fail += 1;
            self.stats.encrypt_failed.fetch_add(1, Relaxed);
            if self.enc_fail == 1 || self.enc_fail.is_multiple_of(500) {
                let easy = if self.enc_fail < 500 { String::new() } else { say!(en: "{room}: no sound is sent, there is no encryption key yet (normal while the bot is alone in the channel)", th: "{room}: ยังไม่ส่งเสียง เพราะยังไม่ได้กุญแจเข้ารหัส (ปกติถ้าบอทอยู่คนเดียวในห้อง)", es: "{room}: no se envía audio, aún no hay clave de cifrado (normal si el bot está solo en el canal)", room = say::room(self.who())) };
                tracing::warn!(easy = %easy, "voice sender: an audio frame was not sent: {e} ({} frames dropped in a row)", self.enc_fail);
            }
            return;
        }
        if self.enc_fail > 0 {
            let easy = if self.enc_fail < 500 { String::new() } else { say!(en: "{room}: the sound is back", th: "{room}: เสียงกลับมาแล้ว", es: "{room}: el audio ha vuelto", room = say::room(self.who())) };
            tracing::info!(icon = "✅", easy = %easy, "voice sender: sending works again after {} dropped frames", self.enc_fail);
            self.enc_fail = 0;
        }
        if !self.in_pairs { let _ = self.sock.send(&self.buf); }
        else if self.kept.is_empty() { std::mem::swap(&mut self.kept, &mut self.buf); }
        else { udp::send_two(&self.sock, &mut self.kept, &self.buf); self.kept.clear(); }
        // clients expect 50 frames a second, however many go out as one
        self.stats.sent.fetch_add((samples / SAMPLES_20MS).max(1) as u64, Relaxed);
    }
}

impl Tickable for VoiceSender {
    fn joined(&mut self, next_tick: u64) { self.first_tick = next_tick; }

    fn before_sleep(&mut self) {
        if !self.kept.is_empty() { let _ = self.sock.send(&self.kept); self.kept.clear(); }
    }

    fn on_panic(&mut self) {
        self.closed.store(true, Relaxed);
        let _ = self.events.send(VoiceEvent::Closed { code: 4000, reason: "internal audio error, please reconnect".into() });
    }

    fn tick(&mut self, _now: Instant) -> bool {
        if self.closed.load(Relaxed) { return false; }
        self.ticks += 1;
        if self.stat_ticks > 0 && self.ticks.is_multiple_of(self.stat_ticks) {
            tracing::debug!("voice[{}] stats: {} packets sent ({} silence), {} stutter tick(s), {} encrypt failure(s); buffer {} packets (~{} ms), position {} ms, playing={}",
                self.who(), self.stats.sent.load(Relaxed), self.stats.nulled.load(Relaxed), self.stats.deficit.load(Relaxed), self.stats.encrypt_failed.load(Relaxed),
                self.last_fill, self.last_fill as u32 * self.tick_ms, self.last_pos, self.playing);
        }
        // the packet sent a moment ago still covers this tick (a 20 ms packet in a 10 or 5 ms shard)
        if self.wait > 0 { self.wait -= 1; return true; }

        let limit = self.stall_limit;
        let (mut stall, mut loading) = (self.stall, self.loading);
        let mut gave_up = 0;   // after so many seconds without audio
        let mut frame: Option<Packet> = None;
        let mut more: [Option<Packet>; 2] = [None, None];   // what goes out together with `frame`
        let mut ended: Option<(Arc<Control>, Option<String>)> = None;
        let mut started = true;   // false = still waiting for the first packet of this track, or of the next one
        let mut underrun = false;
        let mut stale = 0u32;
        let mut paused_now: Option<bool> = None;
        let mut fill_now: Option<usize> = None;
        {
            let mut g = self.slot.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(a) = g.as_mut() {
                // another track: it has all of the time for itself
                if !std::ptr::eq(self.waits_for.as_ptr(), Arc::as_ptr(&a.ctl)) {
                    self.waits_for = Arc::downgrade(&a.ctl);
                    (stall, loading) = (0, 0);
                }
                let paused = a.ctl.paused.load(Relaxed);
                paused_now = Some(paused);
                fill_now = Some(a.cons.slots());
                if !paused {
                    started = std::ptr::eq(self.heard.as_ptr(), Arc::as_ptr(&a.ctl));
                    let ep = a.ctl.epoch.load(Relaxed);
                    while let Ok(p) = a.cons.pop() {
                        if p.epoch == ep && !a.ctl.is_past_end(&p) {
                            a.ctl.hear(&p);
                            frame = Some(p);
                            break;
                        } // else: stale packet from before a seek, or behind the end that was set since -> drop
                        stale += 1;
                    }
                    // all senders of a shard send at the same tick (every third for 60 ms): one that is out of step
                    // gets there with a shorter packet
                    let phase = (self.first_tick + self.ticks - 1) % self.at_once as u64;
                    if let Some(first) = frame.as_ref().filter(|_| self.at_once > 1) {
                        let mut have = first.len as usize;
                        for (i, slot) in more.iter_mut().enumerate().take(self.at_once - 1 - phase as usize) {
                            if !a.cons.peek().is_ok_and(|p| pack::fits(first, have, i + 1, p) && !a.ctl.is_past_end(p)) { break; }
                            *slot = a.cons.pop().ok();
                            have += slot.as_ref().map_or(0, |p| p.len as usize);
                        }
                    }
                    if frame.is_some() && !started { self.heard = Arc::downgrade(&a.ctl); }
                    if frame.is_none() {
                        if a.cons.is_empty() && a.ctl.is_over() && a.cons.is_empty() {
                            ended = Some((a.ctl.clone(), a.ctl.error.lock().ok().and_then(|e| e.clone())));
                        } else {
                            underrun = true;
                            // opening a source has its own, longer limit: it ends by itself, with a better reason than this one
                            let (n, limit) = if a.ctl.is_opening() { started = false; loading += 1; (loading, limit.max(LOADING_SECS * 1000 / self.tick_ms)) } else { stall += 1; (stall, limit) };
                            if self.stall_limit > 0 && n >= limit {
                                // nothing arrived for too long: give up on this track and tell the producer to stop
                                a.ctl.stop_now();
                                gave_up = limit * self.tick_ms / 1000;
                                ended = Some((a.ctl.clone(), Some(format!("stream stalled: no audio data for {gave_up} seconds"))));
                            }
                        }
                    }
                } else {
                    // a seek while paused: what was before it makes room, or the producer could not go there (nor to the next place)
                    let ep = a.ctl.epoch.load(Relaxed);
                    while a.cons.peek().is_ok_and(|p| p.epoch != ep) { stale += a.cons.pop().is_ok() as u32; }
                }
            }
            if ended.is_some() { *g = None; }
        }
        (self.stall, self.loading) = if underrun && ended.is_none() { (stall, loading) } else { (0, 0) };

        // ---- logging only: state changes the operator wants to see
        if let Some(f) = fill_now { self.last_fill = f; }
        if let Some(p) = frame.as_ref() { self.last_pos = p.pos_ms; }
        if stale > 0 { tracing::debug!("voice[{}] dropped {stale} packet(s) from before a seek", self.who()); }
        if let Some(pz) = paused_now {
            if pz != self.was_paused {
                self.was_paused = pz;
                tracing::debug!("voice[{}] {} at {} ms", self.who(), if pz { "paused" } else { "resumed" }, self.last_pos);
            }
        }
        if underrun && ended.is_none() {
            if self.under_ticks == 0 && started {
                tracing::debug!("voice[{}] buffer ran empty at {} ms: the producer is not keeping up (network, CPU?)", self.who(), self.last_pos);
            }
            self.under_ticks += 1;
        } else if self.under_ticks > 0 {
            let ms = self.under_ticks * self.tick_ms;
            self.under_ticks = 0;
            if frame.is_some() {
                if !started {
                    tracing::debug!("voice[{}] the track took {ms} ms to load", self.who());
                } else if ms >= 250 && self.long_under.ready(Duration::from_secs(2)) {
                    tracing::warn!(easy = %say!(en: "{room}: the music stopped for {s:.1} seconds (slow network or computer)", th: "{room}: เสียงสะดุด {s:.1} วินาที (เน็ตหรือเครื่องช้า)", es: "{room}: la música se cortó {s:.1} segundos (red o equipo lento)", room = say::room(self.who()), s = ms as f64 / 1000.0), "voice[{}] audio stuttered: the buffer was empty for {ms} ms at {} ms (network or CPU too slow? AW_LOG_VERBOSE=1 shows the source and shard timings)", self.who(), self.last_pos);
                } else {
                    tracing::debug!("voice[{}] buffer filled again after {ms} ms", self.who());
                }
            }
        }
        if gave_up > 0 {
            tracing::warn!(easy = %say!(en: "{room}: no sound came for {s} seconds, this song ends here", th: "{room}: ไม่มีเสียงมา {s} วินาที จบเพลงนี้", es: "{room}: no llegó audio en {s} segundos, la canción termina aquí", room = say::room(self.who()), s = gave_up), "voice sender: no audio for {gave_up} s, ending the track (AW_STALL_SECS changes this, 0 = off)");
        }

        if let Some(p) = frame {
            if !self.playing {
                tracing::debug!("voice[{}] first audio packet of this track: position {} ms, epoch {}, {} bytes, {} ms, passthrough={}, buffer holds {} packets",
                    self.who(), p.pos_ms, p.epoch, p.len, if p.samples == 0 { 20 } else { p.samples as u32 / 48 }, p.passthrough, self.last_fill);
            }
            self.playing = true;
            self.silence_left = 0;
            let n = p.len as usize;
            let samples = if p.samples == 0 { SAMPLES_20MS } else { p.samples as u32 };   // 0 = packet from an old producer
            let samples = if let Some(second) = &more[0] {
                let mut joined = std::mem::take(&mut self.joined);
                let k = if let Some(third) = &more[1] { pack::join(&[&p, second, third], &mut joined); 3 } else { pack::join(&[&p, second], &mut joined); 2 };
                self.send_opus(&joined, samples * k);
                self.joined = joined;
                samples * k
            } else {
                self.send_opus(&p.data[..n], samples);
                samples
            };
            self.wait = ticks_for(samples, self.tick_ms) - 1;
        } else {
            // track ended / paused / stopped: 5 silence frames so Discord does not interpolate on resume
            if self.playing && !underrun {
                self.playing = false;
                self.silence_left = 5;
            }
            if self.silence_left > 0 {
                // the standard 20 ms silence frame in every mode (DAVE leaves exactly this frame unencrypted)
                self.silence_left -= 1;
                self.send_opus(&OPUS_SILENCE, SAMPLES_20MS);
                self.wait = ticks_for(SAMPLES_20MS, self.tick_ms) - 1;
                self.stats.nulled.fetch_add(1, Relaxed);
            } else if underrun {
                self.rtp.skip_n(self.tick_ms * 48);   // one tick of time passes without audio
                if started { self.stats.deficit.fetch_add(1, Relaxed); }
            }
        }

        if let Some((ctl, err)) = ended {
            match &err {
                Some(e) => tracing::debug!("voice[{}] track ended with an error at {} ms: {e}", self.who(), self.last_pos),
                None => tracing::debug!("voice[{}] track ended normally at {} ms ({} packets sent in total)", self.who(), self.last_pos, self.stats.sent.load(Relaxed)),
            }
            let _ = self.events.send(VoiceEvent::TrackEnded { ctl, error: err });
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aw_engine::producer::{packet_ring, Control, Packet, MAX_PACKET};
    use std::net::UdpSocket;

    struct Rig {
        sender: VoiceSender,
        prod: rtrb::Producer<Packet>,
        ctl: Arc<Control>,
        rx: UdpSocket,
        events: tokio::sync::mpsc::UnboundedReceiver<VoiceEvent>,
        stats: Arc<FrameStats>,
    }

    fn rig(tick_ms: u32) -> Rig {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_nonblocking(true).unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        tx.connect(rx.local_addr().unwrap()).unwrap();
        let transport = Transport::new("aead_aes256_gcm_rtpsize", &[9u8; 32]).unwrap();
        let rtp = Rtp { seq: 100, ts: 5000, ssrc: 77 };
        let dave = Arc::new(Mutex::new(DaveCtx::new(1, 2)));
        let slot = Arc::new(PlayerSlot::default());
        let (prod, cons) = packet_ring();
        let ctl = Control::new();
        *slot.inner.lock().unwrap() = Some(Active { cons, ctl: ctl.clone() });
        let (etx, events) = tokio::sync::mpsc::unbounded_channel();
        let stats = Arc::new(FrameStats::default());
        let sender = VoiceSender::with_tick(tx, transport, rtp, dave, slot, etx, stats.clone(), Arc::new(AtomicBool::new(false)), tick_ms);
        Rig { sender, prod, ctl, rx, events, stats }
    }

    fn pkt(samples: u16) -> Packet {
        let mut data = [0u8; MAX_PACKET];
        data[..3].copy_from_slice(&[0xF0, 0x01, 0x02]);
        Packet { epoch: 0, len: 3, passthrough: false, mixed: false, track: 0, samples, pos_ms: 0, data: data.into() }
    }

    /// (sequence, timestamp) of every datagram that arrived since the last call
    fn drain(rx: &UdpSocket) -> Vec<(u16, u32)> {
        let mut out = Vec::new();
        let mut b = [0u8; 2048];
        while let Ok(n) = rx.recv(&mut b) {
            assert!(n >= 12 + 16 + 4, "datagram too short: {n}");
            assert_eq!((b[0], b[1]), (0x80, 0x78));
            out.push((u16::from_be_bytes([b[2], b[3]]), u32::from_be_bytes([b[4], b[5], b[6], b[7]])));
        }
        out
    }

    fn tick(r: &mut Rig) -> usize {
        assert!(r.sender.tick(Instant::now()));
        drain(&r.rx).len()
    }

    #[test]
    fn packets_of_one_go_leave_together_and_none_stays_behind() {
        let mut r = rig(20);
        r.sender.in_pairs = true;
        for (i, len) in [100usize, 100, 100, 90, 90, 120, 100].into_iter().enumerate() {
            let p = Packet { epoch: 0, len: len as u16, passthrough: false, mixed: false, track: 0, samples: 960, pos_ms: i as u64 * 20, data: vec![i as u8 + 1; len].into() };
            assert!(r.prod.push(p).is_ok());
        }
        let mut buf = [0u8; 2000];
        let mut seqs = Vec::new();
        for go in 0..4 {
            for _ in 0..if go < 3 { 2 } else { 1 } { assert!(r.sender.tick(Instant::now())); }
            r.sender.before_sleep();
            while let Ok(n) = r.rx.recv(&mut buf) { seqs.push((u16::from_be_bytes([buf[2], buf[3]]), n - 32)); }
            assert_eq!(seqs.len(), if go < 3 { go * 2 + 2 } else { 7 }, "after go {go}");
        }
        assert_eq!(seqs, [(100, 100), (101, 100), (102, 100), (103, 90), (104, 90), (105, 120), (106, 100)]);
    }

    #[test]
    fn ten_ms_shard_sends_one_480_sample_packet_per_tick() {
        let mut r = rig(10);
        for _ in 0..20 { r.prod.push(pkt(480)).ok().unwrap(); }
        let mut got = Vec::new();
        for _ in 0..20 { assert!(r.sender.tick(Instant::now())); got.extend(drain(&r.rx)); }
        assert_eq!(got.len(), 20);
        assert_eq!(got[0], (100, 5000));
        for w in got.windows(2) {
            assert_eq!(w[1].0, w[0].0 + 1);
            assert_eq!(w[1].1 - w[0].1, 480);
        }
        assert_eq!(r.stats.sent.load(Relaxed), 20);
        assert_eq!(r.stats.deficit.load(Relaxed), 0);
    }

    #[test]
    fn twenty_ms_shard_is_unchanged() {
        let mut r = rig(20);
        for _ in 0..10 { r.prod.push(pkt(960)).ok().unwrap(); }
        let mut got = Vec::new();
        for _ in 0..10 { assert!(r.sender.tick(Instant::now())); got.extend(drain(&r.rx)); }
        assert_eq!(got.len(), 10);
        for w in got.windows(2) { assert_eq!(w[1].1 - w[0].1, 960); assert_eq!(w[1].0, w[0].0 + 1); }
    }

    #[test]
    fn three_packets_go_out_as_one() {
        let mut r = rig(20);
        r.sender.at_once = 3;
        for i in 0..8 {
            // after 5 packets a seek: those of before and after it are not joined
            let mut p = pkt(960);
            if i >= 5 { p.epoch = 1; }
            r.prod.push(p).ok().unwrap();
        }
        r.ctl.epoch.store(0, Relaxed);
        let mut got: Vec<Vec<(u16, u32)>> = Vec::new();
        for t in 0..12 {
            if t == 5 { r.ctl.epoch.store(1, Relaxed); }
            assert!(r.sender.tick(Instant::now()));
            got.push(drain(&r.rx));
        }
        let times: Vec<(usize, u32)> = got.iter().enumerate().flat_map(|(t, d)| d.iter().map(move |x| (t, x.1))).collect();
        // three, two, one to be in step again, two; the clock in the packets agrees with the tick they went out in
        assert_eq!(times, [0, 3, 5, 6].map(|t| (t, 5000 + t as u32 * 960)));
        assert_eq!(got.concat().iter().map(|x| x.0).collect::<Vec<_>>(), [100, 101, 102, 103]);
        assert_eq!(r.stats.sent.load(Relaxed), 8, "frames of 20 ms");
    }

    #[test]
    fn long_packets_in_a_ten_ms_shard_occupy_two_ticks() {
        let mut r = rig(10);
        for s in [480u16, 480, 960, 480, 960, 960] { r.prod.push(pkt(s)).ok().unwrap(); }
        let pattern: Vec<bool> = (0..9).map(|_| tick(&mut r) == 1).collect();
        // 480 | 480 | 960 . | 480 | 960 . | 960 .
        assert_eq!(pattern, vec![true, true, true, false, true, true, false, true, false]);
        assert_eq!(r.stats.sent.load(Relaxed), 6);
        assert_eq!(r.stats.deficit.load(Relaxed), 0); // the waiting ticks are not underruns
    }

    #[test]
    fn five_ms_shard_sends_a_240_sample_packet_per_tick_and_waits_out_long_ones() {
        let mut r = rig(5);
        for s in [240u16, 240, 960, 240] { r.prod.push(pkt(s)).ok().unwrap(); }
        r.ctl.finished.store(true, std::sync::atomic::Ordering::Release);
        let (mut got, mut at) = (Vec::new(), Vec::new());
        for t in 0..40 {
            assert!(r.sender.tick(Instant::now()));
            let d = drain(&r.rx);
            assert!(d.len() <= 1, "never two packets in one tick");
            if !d.is_empty() { at.push(t); }
            got.extend(d);
        }
        // 240 | 240 | 960 . . . | 240 | then five silence frames of 20 ms
        assert_eq!(at, [0, 1, 2, 6, 7, 11, 15, 19, 23]);
        // the RTP clock (48 samples per ms) agrees with the tick every packet went out in
        for (t, g) in at.iter().zip(&got) { assert_eq!(g.1, 5000 + t * 240); }
        for w in got.windows(2) { assert_eq!(w[1].0, w[0].0 + 1); }
        assert_eq!(r.stats.deficit.load(Relaxed), 0);
        assert_eq!(stall_limit_ticks(5), 30 * 200);
    }

    #[test]
    fn timestamps_follow_the_length_of_the_previous_packet() {
        let mut r = rig(10);
        for s in [480u16, 960, 480] { r.prod.push(pkt(s)).ok().unwrap(); }
        let mut got = Vec::new();
        for _ in 0..6 { assert!(r.sender.tick(Instant::now())); got.extend(drain(&r.rx)); }
        let ts: Vec<u32> = got.iter().map(|g| g.1).collect();
        assert_eq!(ts, vec![5000, 5480, 6440]);
    }

    #[test]
    fn end_of_track_gives_five_silence_frames_and_one_event() {
        let mut r = rig(10);
        for _ in 0..2 { r.prod.push(pkt(480)).ok().unwrap(); }
        r.ctl.finished.store(true, std::sync::atomic::Ordering::Release);
        let mut got = Vec::new();
        let mut spacing = Vec::new();
        for t in 0..40 {
            assert!(r.sender.tick(Instant::now()));
            let d = drain(&r.rx);
            if !d.is_empty() { spacing.push(t); }
            got.extend(d);
        }
        assert_eq!(got.len(), 2 + 5, "2 audio packets + 5 silence frames");
        let deltas: Vec<u32> = got.windows(2).map(|w| w[1].1 - w[0].1).collect();
        // audio->audio 480, audio->silence 480, then silence frames are 20 ms each
        assert_eq!(deltas, vec![480, 480, 960, 960, 960, 960]);
        // silence frames are one every 2 ticks (they last 20 ms)
        assert_eq!(&spacing[2..], &[spacing[2], spacing[2] + 2, spacing[2] + 4, spacing[2] + 6, spacing[2] + 8]);
        assert_eq!(r.stats.nulled.load(Relaxed), 5);
        let mut ended = 0;
        while let Ok(e) = r.events.try_recv() { if matches!(e, VoiceEvent::TrackEnded { error: None, .. }) { ended += 1; } }
        assert_eq!(ended, 1);
    }

    #[test]
    fn underrun_keeps_rtp_time_moving_one_tick_at_a_time() {
        let mut r = rig(10);
        r.ctl.open_with(|| ());   // the source is open
        r.prod.push(pkt(480)).ok().unwrap();
        assert_eq!(tick(&mut r), 1);
        for _ in 0..3 { assert_eq!(tick(&mut r), 0); }          // nothing to send: 3 underrun ticks
        assert_eq!(r.stats.deficit.load(Relaxed), 3);
        r.prod.push(pkt(480)).ok().unwrap();
        assert!(r.sender.tick(Instant::now()));
        let d = drain(&r.rx);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0], (100 + 1 + 3, 5000 + 480 + 3 * 480));   // time passed, Discord's jitter buffer stays in sync
    }

    #[test]
    fn loading_a_track_is_not_a_stutter() {
        let mut r = rig(20);
        for _ in 0..5 { tick(&mut r); }
        assert_eq!(r.stats.deficit.load(Relaxed), 0, "nothing was playing yet");
        r.ctl.open_with(|| ());
        r.prod.push(pkt(960)).ok().unwrap();
        assert_eq!(tick(&mut r), 1);
        tick(&mut r);
        assert_eq!(r.stats.deficit.load(Relaxed), 1);
        // the next track has its own loading time
        let (mut prod, cons) = packet_ring();
        *r.sender.slot.inner.lock().unwrap() = Some(Active { cons, ctl: Control::new() });
        for _ in 0..5 { tick(&mut r); }
        assert_eq!(r.stats.deficit.load(Relaxed), 1);
        prod.push(pkt(960)).ok().unwrap();
        assert_eq!(tick(&mut r), 1);
    }

    #[test]
    fn every_track_has_the_whole_time_to_load() {
        // three are skipped while they load, 40 s each: that is more than one may take
        let mut r = rig(20);
        for n in 0..3 {
            let (_prod, cons) = packet_ring();
            *r.sender.slot.inner.lock().unwrap() = Some(Active { cons, ctl: Control::new() });
            for t in 0..40 * 50 {
                assert!(r.sender.tick(Instant::now()));
                if let Ok(VoiceEvent::TrackEnded { error, .. }) = r.events.try_recv() { panic!("track {n} given up after {} s: {error:?}", t / 50); }
            }
        }
    }

    #[test]
    fn stall_limit_is_counted_in_real_seconds() {
        assert_eq!(stall_limit_ticks(20), 30 * 50);
        assert_eq!(stall_limit_ticks(10), 30 * 100);
        assert_eq!(ticks_for(960, 20), 1);
        assert_eq!(ticks_for(960, 10), 2);
        assert_eq!(ticks_for(480, 10), 1);
        assert_eq!(ticks_for(480, 20), 1); // never less than one tick
    }

    fn ended(r: &mut Rig) -> Option<String> {
        match r.events.try_recv() { Ok(VoiceEvent::TrackEnded { error, .. }) => Some(error.unwrap_or_default()), _ => None }
    }

    #[test]
    fn a_source_may_take_longer_to_open_than_audio_may_stay_away() {
        let mut r = rig(20);
        for _ in 0..80 * 50 { tick(&mut r); }
        assert_eq!((ended(&mut r), r.stats.deficit.load(Relaxed)), (None, 0), "80 s, the source is still being opened");
        r.ctl.open_with(|| ());
        r.prod.push(pkt(960)).ok().unwrap();
        tick(&mut r);
        for _ in 0..29 * 50 { tick(&mut r); }
        assert_eq!(ended(&mut r), None);
        for _ in 0..2 * 50 { tick(&mut r); }
        assert_eq!(ended(&mut r).as_deref(), Some("stream stalled: no audio data for 30 seconds"));
        // but not for ever
        let mut r = rig(20);
        for _ in 0..91 * 50 { tick(&mut r); }
        assert_eq!(ended(&mut r).as_deref(), Some("stream stalled: no audio data for 90 seconds"));
    }

    #[test]
    fn what_lies_behind_the_end_of_a_track_is_not_sent() {
        let mut r = rig(20);
        for i in 0..10u32 {
            let mut p = pkt(960);
            (p.track, p.pos_ms) = if i < 6 { (0, i as u64 * 20) } else { (1, (i as u64 - 6) * 20) };
            r.prod.push(p).ok().unwrap();
        }
        tick(&mut r);
        assert_eq!((r.ctl.position_of(0), r.ctl.position_of(1)), (0, 0));
        r.ctl.set_end(0, Some(60));
        for _ in 0..2 { assert_eq!(tick(&mut r), 1); }
        assert_eq!(r.ctl.position_of(0), 40);
        r.ctl.set_end(1, None);   // the producer is there already: the end of the one before still counts
        for i in 0..4 { assert_eq!(tick(&mut r), 1); assert_eq!(r.ctl.position_of(1), i * 20); }
        assert_eq!(tick(&mut r), 0);
    }

    #[test]
    fn a_seek_while_paused_makes_room_for_what_comes_after_it() {
        let mut r = rig(20);
        r.ctl.paused.store(true, Relaxed);
        while r.prod.push(pkt(960)).is_ok() {}
        tick(&mut r);
        assert_eq!(r.prod.slots(), 0, "a pause alone drops nothing");
        r.ctl.epoch.store(1, Relaxed);
        tick(&mut r);
        assert!(r.prod.slots() > 40);
        let mut p = pkt(960);
        (p.epoch, p.pos_ms) = (1, 5_000);
        r.prod.push(p).ok().unwrap();
        for _ in 0..10 { tick(&mut r); }
        r.ctl.paused.store(false, Relaxed);
        assert_eq!(tick(&mut r), 1);
        assert_eq!(r.ctl.position_of(0), 5_000);
    }
}
