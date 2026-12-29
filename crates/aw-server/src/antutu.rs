//! AnyaWave Antutu: a 30 minute benchmark that plays up to 100,000 REAL rooms at once.
//!
//! What "real" means here (nothing is replayed, cached or faked):
//!   * every room runs the production audio path for every packet: live decoder (libopus, or symphonia + rubato for a
//!     44.1 kHz WAV), the production crossfade mixer, the C++ DSP filter chain built by the production `filters::apply`
//!     (EQ, time-stretch, reverb, echo, compressor, limiter ...), and a live libopus encoder with the production settings;
//!   * the packet is then RTP-framed and sealed with the production AEAD transport (AES-256-GCM, XChaCha20-Poly1305 for 1 room in 8)
//!     and sent through a real kernel UDP socket to a real receiver thread;
//!   * the receiver opens (authenticates + decrypts) EVERY datagram, checks that the payload is a valid Opus packet of the right
//!     length, follows RTP sequence numbers (loss / reorder / duplicates) and measures how late each packet arrived compared with
//!     the room's own 20 ms schedule. Only packets that pass all of this count as "verified datagrams per second" (DPS).
//!
//! Why not the production one-thread-per-room path: 100,000 OS threads (each with a 170 KB packet ring) cannot exist. The rooms are
//! scheduled on a pool of worker threads instead; the audio, DSP, encode, encrypt and network work per packet is the same.
//! Not included: Discord itself (a bot cannot open 100,000 voice sessions) and DAVE end-to-end encryption (it needs a live Discord MLS group).
//!
//! The run: ramp the number of rooms in steps, each step must pass (no missed frames, low jitter, no loss, no bad packet, memory safe),
//! refine around the first failure, then hold the best level until the 30 minutes are over. The score is what the host really sustained.
use aw_engine::bench::{self, Clips, RoomPipe, RoomSpec, Scratch, SrcKind, MAX_PACKET};
use aw_engine::{dsp::FilterChain, framemode};
use aw_voice::{crypto::Transport, rtp::Rtp, udp};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::filters;

pub const HARD_MAX_ROOMS: u32 = 100_000;
pub const DEFAULT_DURATION_SECS: u64 = 1800;
const VERSION: &str = "1.0";

/// receiver lateness histogram: bucket upper edges in microseconds (the 12th bucket is "slower than the last edge")
const EDGES_US: [u64; 11] = [500, 1_000, 2_000, 5_000, 10_000, 20_000, 40_000, 80_000, 160_000, 320_000, 640_000];
const NB: usize = EDGES_US.len() + 1;

// pass / fail rules for one measurement window
const PASS_P99_MS: f64 = 40.0;        // 99% of packets arrive within 40 ms of their schedule
const PASS_P50_MS: f64 = 10.0;        // and the typical packet within 10 ms: a room that is always ~30 ms late has no headroom left
const PASS_MISSING: f64 = 0.001;      // at most 0.1% of the packets missing (lost in transit or dropped by an overloaded worker)
const PASS_DPS_RATIO: f64 = 0.97;     // at least 97% of the expected datagrams per second were verified
const SHED_AFTER_MS: u64 = 100;       // a room that is 100 ms behind drops frames instead of running further behind (like the production catch-up limit)
const MEM_SAFE_FRACTION: f64 = 0.85;  // never plan to use more than this part of the memory limit

// ---------------------------------------------------------------- request / state
#[derive(Clone, Debug)]
pub struct StartReq { pub max_rooms: u32, pub duration_secs: u64, pub force: bool }

pub struct Run {
    stop: Arc<AtomicBool>,
    status: Mutex<Value>,
    report: Mutex<Option<Value>>,
    finished: AtomicBool,
}

fn current() -> &'static Mutex<Option<Arc<Run>>> {
    static C: OnceLock<Mutex<Option<Arc<Run>>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}
fn last_report() -> &'static Mutex<Option<Value>> {
    static C: OnceLock<Mutex<Option<Value>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}

fn unix_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0) }

// ---------------------------------------------------------------- host facts
fn read(path: &str) -> Option<String> { std::fs::read_to_string(path).ok() }

fn rss_bytes() -> u64 {
    read("/proc/self/statm").and_then(|s| s.split_whitespace().nth(1).and_then(|v| v.parse::<u64>().ok())).map(|p| p * 4096).unwrap_or(0)
}

/// memory the process may really use: cgroup limit (Docker / Render) or the machine's RAM
fn mem_limit_bytes() -> u64 {
    let mut best = u64::MAX;
    if let Some(s) = read("/sys/fs/cgroup/memory.max") { if let Ok(v) = s.trim().parse::<u64>() { best = best.min(v); } }
    if let Some(s) = read("/sys/fs/cgroup/memory/memory.limit_in_bytes") { if let Ok(v) = s.trim().parse::<u64>() { best = best.min(v); } }
    if let Some(s) = read("/proc/meminfo") {
        for l in s.lines() {
            if let Some(r) = l.strip_prefix("MemTotal:") {
                if let Some(kb) = r.split_whitespace().next().and_then(|v| v.parse::<u64>().ok()) { best = best.min(kb * 1024); }
            }
        }
    }
    if best == u64::MAX { best = 2 << 30; }
    // AW_ANTUTU_MEM_MB: lets you keep the benchmark inside a smaller budget than the machine has
    if let Some(mb) = std::env::var("AW_ANTUTU_MEM_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).filter(|v| *v >= 64) { best = best.min(mb << 20); }
    best
}

/// CPU quota of the container in cores (0.1 on a Render free instance); None = no quota
fn cpu_quota() -> Option<f64> {
    if let Some(s) = read("/sys/fs/cgroup/cpu.max") {
        let mut it = s.split_whitespace();
        if let (Some(q), Some(p)) = (it.next(), it.next()) {
            if let (Ok(q), Ok(p)) = (q.parse::<f64>(), p.parse::<f64>()) { if p > 0.0 { return Some(q / p); } }
        }
    }
    let q = read("/sys/fs/cgroup/cpu/cpu.cfs_quota_us").and_then(|s| s.trim().parse::<f64>().ok());
    let p = read("/sys/fs/cgroup/cpu/cpu.cfs_period_us").and_then(|s| s.trim().parse::<f64>().ok());
    match (q, p) { (Some(q), Some(p)) if q > 0.0 && p > 0.0 => Some(q / p), _ => None }
}

fn cpu_model() -> String {
    read("/proc/cpuinfo").and_then(|s| s.lines().find(|l| l.starts_with("model name")).and_then(|l| l.split(':').nth(1)).map(|v| v.trim().to_string()))
        .unwrap_or_else(|| "unknown".into())
}

/// UDP datagrams the kernel dropped because a receive buffer of the benchmark was full (so it can tell its own receiver from
/// the server). Only those of its own sockets: any other program on the machine, and the voice connections, lose some too.
fn udp_drops(ports: &[u16]) -> u64 { read("/proc/net/udp").map_or(0, |s| drops_of(&s, ports)) }

/// "  12: 0100007F:4A38 00000000:0000 07 ... <drops>"
fn drops_of(table: &str, ports: &[u16]) -> u64 {
    table.lines().skip(1).filter_map(|l| {
        let mut f = l.split_whitespace();
        let port = u16::from_str_radix(f.nth(1)?.rsplit_once(':')?.1, 16).ok()?;
        if ports.contains(&port) { f.next_back()?.parse::<u64>().ok() } else { None }
    }).sum()
}

// ---------------------------------------------------------------- shared counters
struct Shared {
    stop: Arc<AtomicBool>,
    t0: Instant,
    period_ns: u64,
    nw: usize,
    nrx: usize,
    target: AtomicU32,
    active: Vec<AtomicU32>,
    epochs: Vec<AtomicU64>,
    start_ns: Vec<AtomicU64>,
    master: [u8; 32],
    gen: AtomicU32,
    build_err: AtomicU64,
    build_err_text: Mutex<String>,
    // sender side
    sent: AtomicU64, send_err: AtomicU64, deficit: AtomicU64, enc_err: AtomicU64, busy_ns: AtomicU64, crossfades: AtomicU64,
    // receiver side
    rx_ok: AtomicU64, rx_missing: AtomicU64, rx_reorder: AtomicU64, rx_dup: AtomicU64, rx_bad_auth: AtomicU64,
    rx_bad_opus: AtomicU64, rx_unknown: AtomicU64, rx_bytes: AtomicU64,
    hist: [AtomicU64; NB],
    rx_ports: std::sync::OnceLock<Vec<u16>>,
}

#[derive(Clone, Copy, Default)]
struct Snap {
    sent: u64, send_err: u64, deficit: u64, enc_err: u64, busy_ns: u64, crossfades: u64,
    rx_ok: u64, rx_missing: u64, rx_reorder: u64, rx_dup: u64, rx_bad_auth: u64, rx_bad_opus: u64, rx_unknown: u64, rx_bytes: u64,
    hist: [u64; NB],
    rcvbuf_err: u64,
    at_ns: u64,
}

impl Shared {
    fn snap(&self) -> Snap {
        let mut hist = [0u64; NB];
        for (i, h) in self.hist.iter().enumerate() { hist[i] = h.load(Relaxed); }
        Snap {
            sent: self.sent.load(Relaxed), send_err: self.send_err.load(Relaxed), deficit: self.deficit.load(Relaxed),
            enc_err: self.enc_err.load(Relaxed), busy_ns: self.busy_ns.load(Relaxed), crossfades: self.crossfades.load(Relaxed),
            rx_ok: self.rx_ok.load(Relaxed), rx_missing: self.rx_missing.load(Relaxed), rx_reorder: self.rx_reorder.load(Relaxed),
            rx_dup: self.rx_dup.load(Relaxed), rx_bad_auth: self.rx_bad_auth.load(Relaxed), rx_bad_opus: self.rx_bad_opus.load(Relaxed),
            rx_unknown: self.rx_unknown.load(Relaxed), rx_bytes: self.rx_bytes.load(Relaxed), hist,
            rcvbuf_err: udp_drops(self.rx_ports.get().map_or(&[], |p| p)), at_ns: self.t0.elapsed().as_nanos() as u64,
        }
    }
    fn active_total(&self) -> u32 { self.active.iter().map(|a| a.load(Relaxed)).sum() }
    fn now_ns(&self) -> u64 { self.t0.elapsed().as_nanos() as u64 }
}

fn sub(a: &Snap, b: &Snap) -> Snap {
    let mut hist = [0u64; NB];
    for i in 0..NB { hist[i] = a.hist[i].saturating_sub(b.hist[i]); }
    Snap {
        sent: a.sent.saturating_sub(b.sent), send_err: a.send_err.saturating_sub(b.send_err), deficit: a.deficit.saturating_sub(b.deficit),
        enc_err: a.enc_err.saturating_sub(b.enc_err), busy_ns: a.busy_ns.saturating_sub(b.busy_ns), crossfades: a.crossfades.saturating_sub(b.crossfades),
        rx_ok: a.rx_ok.saturating_sub(b.rx_ok), rx_missing: a.rx_missing.saturating_sub(b.rx_missing), rx_reorder: a.rx_reorder.saturating_sub(b.rx_reorder),
        rx_dup: a.rx_dup.saturating_sub(b.rx_dup), rx_bad_auth: a.rx_bad_auth.saturating_sub(b.rx_bad_auth), rx_bad_opus: a.rx_bad_opus.saturating_sub(b.rx_bad_opus),
        rx_unknown: a.rx_unknown.saturating_sub(b.rx_unknown), rx_bytes: a.rx_bytes.saturating_sub(b.rx_bytes), hist,
        rcvbuf_err: a.rcvbuf_err.saturating_sub(b.rcvbuf_err), at_ns: a.at_ns.saturating_sub(b.at_ns),
    }
}

/// upper edge (ms) of the histogram bucket that holds the q-quantile
fn pct_ms(h: &[u64; NB], q: f64) -> f64 {
    let total: u64 = h.iter().sum();
    if total == 0 { return 0.0; }
    let want = (total as f64 * q).ceil() as u64;
    let mut acc = 0u64;
    for (i, c) in h.iter().enumerate() {
        acc += c;
        if acc >= want { return if i < EDGES_US.len() { EDGES_US[i] as f64 / 1000.0 } else { 1000.0 }; }
    }
    1000.0
}

// ---------------------------------------------------------------- one room
struct Room {
    id: u32,
    pipe: RoomPipe,
    tr: Transport,
    rtp: Rtp,
    pkt: [u8; MAX_PACKET],
    buf: Vec<u8>,
    sock: usize,
    next_due: Instant,
    xf_seen: u32,
}

struct Req { k: usize, epoch: u64 }
struct Built { k: usize, epoch: u64, room: Result<Room, String> }

const FRAME_TIME_RTP: u32 = 48;   // samples per ms at 48 kHz

fn ssrc_of(id: u32, gen: u32) -> u32 { ((gen & 0x7FFF) << 17) | (id + 1) }
fn id_of(ssrc: u32) -> u32 { (ssrc & 0x1_FFFF).wrapping_sub(1) }

fn derive_key(master: &[u8; 32], ssrc: u32) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(master);
    h.update(ssrc.to_le_bytes());
    h.finalize().into()
}
fn mode_of(id: u32) -> &'static str {
    if id % 8 == 7 { "aead_xchacha20_poly1305_rtpsize" } else { "aead_aes256_gcm_rtpsize" }
}

/// the 10 filter sets rooms rotate through. Every one of them keeps the DSP busy (none is the zero-cost "no filter" passthrough).
fn filter_set(id: u32) -> Value {
    match id % 10 {
        0 => json!({"preset":"bassboost"}),
        1 => json!({"preset":"nightcore"}),
        2 => json!({"preset":"slowed"}),
        3 => json!({"preset":"8d"}),
        4 => json!({"equalizer":[{"band":0,"gain":0.2},{"band":1,"gain":0.15},{"band":3,"gain":-0.05},{"band":6,"gain":0.1},{"band":9,"gain":0.12},{"band":12,"gain":0.2}],
                    "pluginFilters":{"compressor":{"threshold":-18,"ratio":4,"attack":10,"release":120,"makeup":3},"limiter":{"enabled":true,"ceiling":-1}}}),
        5 => json!({"preset":"vocal","pluginFilters":{"reverb":{"room":0.6,"damping":0.4,"wet":0.2,"dry":0.8}}}),
        6 => json!({"volume":1.1,"pluginFilters":{"parametricEq":[
                    {"type":"lowshelf","frequency":90,"gain":5,"q":0.7},{"type":"peaking","frequency":400,"gain":-2,"q":1.0},
                    {"type":"peaking","frequency":2500,"gain":3,"q":1.2},{"type":"peaking","frequency":6000,"gain":-2,"q":2.0},
                    {"type":"highshelf","frequency":10000,"gain":3,"q":0.7}]}}),
        7 => json!({"tremolo":{"frequency":4.0,"depth":0.3},"vibrato":{"frequency":5.0,"depth":0.2},
                    "pluginFilters":{"echo":{"delay":350,"feedback":0.35,"mix":0.3}}}),
        8 => json!({"preset":"vaporwave"}),
        _ => json!({"karaoke":{"level":0.8,"monoLevel":1.0,"filterBand":220,"filterWidth":100},"lowPass":{"smoothing":8},
                    "pluginFilters":{"stereo":{"width":1.4}}}),
    }
}

fn make_room(id: u32, sh: &Shared, clips: &Arc<Clips>, nsock: usize) -> Result<Room, String> {
    let mut chain = FilterChain::new(48_000);
    filters::apply(&mut chain, &filter_set(id), 100);
    let spec = RoomSpec {
        first: if id % 5 < 3 { SrcKind::Opus } else { SrcKind::Wav },
        track_ms: 14_000 + (id % 6) * 1_000,
        phase_ms: ((id as u64 * 7919) % 9_000) as u32,
        fade_ms: 3_000,
    };
    let pipe = RoomPipe::new(clips, chain, &spec)?;
    let gen = sh.gen.fetch_add(1, Relaxed);
    let ssrc = ssrc_of(id, gen);
    let tr = Transport::new(mode_of(id), &derive_key(&sh.master, ssrc)).ok_or("transport mode")?;
    Ok(Room {
        id, pipe, tr, rtp: Rtp { seq: 0, ts: 0, ssrc }, pkt: [0u8; MAX_PACKET], buf: Vec::with_capacity(1500),
        sock: id as usize % nsock.max(1), next_due: Instant::now(), xf_seen: 0,
    })
}

// ---------------------------------------------------------------- builder thread (creates rooms off the audio threads)
fn nice_down() {
    #[cfg(target_os = "linux")]
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10); }
}

fn builder_main(w: usize, sh: Arc<Shared>, clips: Arc<Clips>, req_rx: Receiver<Req>, resp_tx: Sender<Built>, grave_rx: Receiver<Room>) {
    nice_down();
    while !sh.stop.load(Relaxed) {
        while let Ok(dead) = grave_rx.try_recv() { drop(dead); }
        match req_rx.recv_timeout(Duration::from_millis(5)) {
            Ok(req) => {
                if req.epoch != sh.epochs[w].load(Relaxed) { continue; }   // the worker shrank since: this request is stale
                let id = (w + req.k * sh.nw) as u32;
                let room = make_room(id, &sh, &clips, sh.nrx);
                if resp_tx.send(Built { k: req.k, epoch: req.epoch, room }).is_err() { break; }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => break,
        }
    }
}

// ---------------------------------------------------------------- worker thread (the audio clock of its rooms)
struct WorkerLink { req_tx: Sender<Req>, resp_rx: Receiver<Built>, grave_tx: Sender<Room> }

/// How many whole frames a room is behind the clock of its worker.
fn frames_behind(clock: Instant, room: Instant, period: Duration) -> u64 {
    ((clock.saturating_duration_since(room) + period / 2).as_nanos() / period.as_nanos()) as u64
}

fn worker_main(w: usize, sh: Arc<Shared>, socks: Vec<UdpSocket>, link: WorkerLink) {
    let period = Duration::from_nanos(sh.period_ns);
    let fs_rtp = (sh.period_ns / 1_000_000) as u32 * FRAME_TIME_RTP;
    let nb = ((sh.period_ns / 1_000_000) as usize).clamp(1, 20);
    let slot = period / nb as u32;
    let shed = Duration::from_millis(SHED_AFTER_MS);
    let mut buckets: Vec<Vec<Room>> = (0..nb).map(|_| Vec::new()).collect();
    let (mut have, mut inflight, mut epoch) = (0usize, 0usize, 0u64);
    let mut sc = Scratch::new();
    let mut period_start = Instant::now() + Duration::from_millis(5);

    while !sh.stop.load(Relaxed) {
        // ---- housekeeping once per period: grow / shrink towards the controller's target
        let target = sh.target.load(Relaxed) as usize;
        let want = if target > w { (target - w).div_ceil(sh.nw) } else { 0 };
        if have > want {
            let mut n = 0;
            while have > want && n < 64 {
                if let Some(room) = buckets[(have - 1) % nb].pop() { let _ = link.grave_tx.send(room); }
                have -= 1;
                n += 1;
            }
            epoch += 1;
            sh.epochs[w].store(epoch, Relaxed);
            inflight = 0;
        } else {
            let mut adopted = 0;
            while adopted < 64 {
                let Ok(b) = link.resp_rx.try_recv() else { break };
                adopted += 1;
                if b.epoch != epoch { if let Ok(r) = b.room { let _ = link.grave_tx.send(r); } continue; }
                inflight = inflight.saturating_sub(1);
                match b.room {
                    Ok(mut room) if b.k == have && have < want => {
                        let slot_idx = have % nb;
                        room.next_due = period_start + slot * slot_idx as u32;
                        sh.start_ns[room.id as usize].store(room.next_due.saturating_duration_since(sh.t0).as_nanos() as u64, Relaxed);
                        buckets[slot_idx].push(room);
                        have += 1;
                    }
                    Ok(room) => { let _ = link.grave_tx.send(room); }
                    Err(e) => {
                        sh.build_err.fetch_add(1, Relaxed);
                        if let Ok(mut t) = sh.build_err_text.lock() { if t.is_empty() { *t = e; } }
                    }
                }
            }
            let need = want.saturating_sub(have + inflight);
            let n = need.min(128usize.saturating_sub(inflight));
            for j in 0..n { let _ = link.req_tx.send(Req { k: have + inflight + j, epoch }); }
            inflight += n;
        }
        sh.active[w].store(have as u32, Relaxed);

        // ---- one pass over the buckets (1 ms slots)
        let (mut sent, mut send_err, mut deficit, mut enc_err, mut xf, mut busy) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
        for (b, bucket) in buckets.iter_mut().enumerate() {
            let due_b = period_start + slot * b as u32;
            let now = Instant::now();
            if now < due_b { std::thread::sleep(due_b - now); }
            if bucket.is_empty() { continue; }
            let t_bucket = Instant::now();
            for room in bucket.iter_mut() {
                // the pass clock went on without this room (see below): it drops the same frames (RTP time moves on). It would
                // be late for the rest of the run otherwise, from one short stall of the machine.
                let missed = frames_behind(due_b, room.next_due, period);
                if missed > 0 {
                    for _ in 0..missed.min(5_000) { room.rtp.skip_n(fs_rtp); }
                    room.next_due += period * missed.min(u32::MAX as u64) as u32;
                    deficit += missed;
                }
                match room.pipe.next_packet(&mut sc, &mut room.pkt) {
                    Ok((len, samples)) => {
                        let hdr = room.rtp.header_n(samples as u32);
                        room.tr.seal(&hdr, &room.pkt[..len], &mut room.buf);
                        match socks[room.sock].send(&room.buf) { Ok(_) => sent += 1, Err(_) => send_err += 1 }
                    }
                    Err(_) => { enc_err += 1; room.rtp.skip_n(fs_rtp); }
                }
                let x = room.pipe.counters.crossfades;
                if x != room.xf_seen { xf += (x - room.xf_seen) as u64; room.xf_seen = x; }
                room.next_due += period;
            }
            busy += t_bucket.elapsed().as_nanos() as u64;
        }
        period_start += period;
        // a short stall is caught up with; when hopelessly behind, whole periods are left out instead of falling further back
        let now = Instant::now();
        if now > period_start + shed.max(period * 3) {
            let skip = ((now - period_start).as_nanos() as u64 / sh.period_ns).saturating_sub(1);
            period_start += period * skip.min(u32::MAX as u64) as u32;
        }
        sh.sent.fetch_add(sent, Relaxed);
        sh.send_err.fetch_add(send_err, Relaxed);
        sh.deficit.fetch_add(deficit, Relaxed);
        sh.enc_err.fetch_add(enc_err, Relaxed);
        sh.crossfades.fetch_add(xf, Relaxed);
        sh.busy_ns.fetch_add(busy, Relaxed);
    }
    sh.active[w].store(0, Relaxed);
    // rooms (decoders, encoders, DSP) are freed here, off the other threads
    drop(buckets);
}

// ---------------------------------------------------------------- receiver thread (the "Discord side": verifies every datagram)
struct RxRoom { ssrc: u32, tr: Transport, last_seq: u16, n: u64, started: bool }

fn receiver_main(r: usize, sh: Arc<Shared>, sock: UdpSocket) {
    let mut rooms: Vec<Option<RxRoom>> = Vec::new();
    let mut buf = [0u8; 2048];
    let mut plain: Vec<u8> = Vec::with_capacity(1500);
    let expect_samples = framemode::frame_samples() as i32;
    let mut hist = [0u64; NB];
    let (mut ok, mut missing, mut reorder, mut dup, mut bad_auth, mut bad_opus, mut unknown, mut bytes) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let mut last_flush = Instant::now();
    let flush = |hist: &mut [u64; NB], ok: &mut u64, missing: &mut u64, reorder: &mut u64, dup: &mut u64, bad_auth: &mut u64, bad_opus: &mut u64, unknown: &mut u64, bytes: &mut u64| {
        sh.rx_ok.fetch_add(*ok, Relaxed); sh.rx_missing.fetch_add(*missing, Relaxed); sh.rx_reorder.fetch_add(*reorder, Relaxed);
        sh.rx_dup.fetch_add(*dup, Relaxed); sh.rx_bad_auth.fetch_add(*bad_auth, Relaxed); sh.rx_bad_opus.fetch_add(*bad_opus, Relaxed);
        sh.rx_unknown.fetch_add(*unknown, Relaxed); sh.rx_bytes.fetch_add(*bytes, Relaxed);
        for (i, c) in hist.iter_mut().enumerate() { if *c > 0 { sh.hist[i].fetch_add(*c, Relaxed); *c = 0; } }
        *ok = 0; *missing = 0; *reorder = 0; *dup = 0; *bad_auth = 0; *bad_opus = 0; *unknown = 0; *bytes = 0;
    };
    while !sh.stop.load(Relaxed) {
        let n = match sock.recv(&mut buf) {
            Ok(n) => n,
            Err(_) => { flush(&mut hist, &mut ok, &mut missing, &mut reorder, &mut dup, &mut bad_auth, &mut bad_opus, &mut unknown, &mut bytes); continue; }
        };
        let now_ns = sh.now_ns();
        let d = &buf[..n];
        if n < 12 + 16 + 4 || d[0] != 0x80 || d[1] != 0x78 { unknown += 1; continue; }
        let seq = u16::from_be_bytes([d[2], d[3]]);
        let ssrc = u32::from_be_bytes([d[8], d[9], d[10], d[11]]);
        let id = id_of(ssrc) as usize;
        if id >= sh.start_ns.len() || id % sh.nrx != r { unknown += 1; continue; }
        let li = id / sh.nrx;
        if rooms.len() <= li { rooms.resize_with(li + 1, || None); }
        let fresh = match &rooms[li] { Some(x) => x.ssrc != ssrc, None => true };
        if fresh {
            // first packet of this room (or the room was rebuilt: new SSRC) -> new state
            match Transport::new(mode_of(id as u32), &derive_key(&sh.master, ssrc)) {
                Some(tr) => rooms[li] = Some(RxRoom { ssrc, tr, last_seq: 0, n: 0, started: false }),
                None => { unknown += 1; continue; }
            }
        }
        let st = rooms[li].as_mut().expect("room state");
        if !st.tr.open(d, &mut plain) { bad_auth += 1; continue; }
        if bench::opus_packet_samples(&plain) != expect_samples { bad_opus += 1; continue; }
        if !st.started {
            st.started = true;
            st.n = seq as u64;
        } else {
            let delta = seq.wrapping_sub(st.last_seq);
            if delta == 0 { dup += 1; continue; }
            if delta >= 0x8000 { reorder += 1; continue; }
            missing += (delta - 1) as u64;
            st.n += delta as u64;
        }
        st.last_seq = seq;
        ok += 1;
        bytes += n as u64;
        let due = sh.start_ns[id].load(Relaxed) + st.n * sh.period_ns;
        let late_us = now_ns.saturating_sub(due) / 1000;
        hist[EDGES_US.partition_point(|&e| e < late_us)] += 1;
        if last_flush.elapsed() >= Duration::from_millis(20) {
            flush(&mut hist, &mut ok, &mut missing, &mut reorder, &mut dup, &mut bad_auth, &mut bad_opus, &mut unknown, &mut bytes);
            last_flush = Instant::now();
        }
    }
    flush(&mut hist, &mut ok, &mut missing, &mut reorder, &mut dup, &mut bad_auth, &mut bad_opus, &mut unknown, &mut bytes);
}

// ---------------------------------------------------------------- window evaluation
#[derive(Clone, Debug)]
struct Eval {
    pass: bool,
    reason: String,
    level: u32,
    rooms: u32,
    secs: f64,
    dps: f64,
    expected_dps: f64,
    p50_ms: f64,
    p99_ms: f64,
    missing_ratio: f64,
    deficit: u64,
    load_pct: f64,
    rss_mb: f64,
    bad: u64,
    rcvbuf_err: u64,
    ok_pkts: u64,
    bad_pkts: u64,
}

impl Eval {
    fn to_json(&self, name: &str) -> Value {
        json!({"step": name, "rooms": self.level, "pass": self.pass, "reason": self.reason, "seconds": round1(self.secs),
               "dps": self.dps.round(), "expectedDps": self.expected_dps.round(), "p50Ms": self.p50_ms, "p99Ms": self.p99_ms,
               "missingPct": round3(self.missing_ratio * 100.0), "droppedFrames": self.deficit, "workerLoadPct": round1(self.load_pct),
               "rssMB": round1(self.rss_mb), "badPackets": self.bad, "roomsRunning": self.rooms, "kernelDrops": self.rcvbuf_err})
    }
}
fn round1(v: f64) -> f64 { (v * 10.0).round() / 10.0 }
fn round3(v: f64) -> f64 { (v * 1000.0).round() / 1000.0 }

fn evaluate(d: &Snap, level: u32, rooms: u32, nw: usize, period_ns: u64, rss: u64, mem_limit: u64) -> Eval {
    let secs = (d.at_ns as f64 / 1e9).max(0.001);
    let dps = d.rx_ok as f64 / secs;
    let expected = rooms as f64 * 1e9 / period_ns as f64;
    let seen = d.rx_ok + d.rx_missing;
    let missing_ratio = if seen == 0 { 1.0 } else { d.rx_missing as f64 / seen as f64 };
    let p50 = pct_ms(&d.hist, 0.50);
    let p99 = pct_ms(&d.hist, 0.99);
    let load = d.busy_ns as f64 / (d.at_ns.max(1) as f64 * nw as f64) * 100.0;
    let bad = d.rx_bad_auth + d.rx_bad_opus + d.enc_err;
    let mut fails: Vec<String> = Vec::new();
    if rooms != level { fails.push(format!("only {rooms} of {level} rooms were running")); }
    if bad > 0 { fails.push(format!("{bad} bad packets (authentication / Opus / encoder errors)")); }
    if missing_ratio > PASS_MISSING { fails.push(format!("{:.2}% of the packets missing (limit {:.1}%)", missing_ratio * 100.0, PASS_MISSING * 100.0)); }
    if p50 > PASS_P50_MS { fails.push(format!("median lateness {p50} ms (limit {PASS_P50_MS} ms): no headroom left")); }
    if p99 > PASS_P99_MS { fails.push(format!("p99 lateness {p99} ms (limit {PASS_P99_MS} ms)")); }
    if expected > 0.0 && dps < expected * PASS_DPS_RATIO { fails.push(format!("only {:.0} of {:.0} datagrams/s verified", dps, expected)); }
    if mem_limit > 0 && rss as f64 > mem_limit as f64 * 0.92 { fails.push("memory almost full".into()); }
    if d.rcvbuf_err > 0 { fails.push(format!("{} datagrams were dropped by the kernel receive buffer (the benchmark receiver was too slow, not the audio engine)", d.rcvbuf_err)); }
    Eval { pass: fails.is_empty(), reason: if fails.is_empty() { "ok".into() } else { fails.join("; ") }, level, rooms, secs, dps, expected_dps: expected,
           p50_ms: p50, p99_ms: p99, missing_ratio, deficit: d.deficit, load_pct: load, rss_mb: rss as f64 / 1048576.0, bad, rcvbuf_err: d.rcvbuf_err,
           ok_pkts: d.rx_ok, bad_pkts: d.rx_missing + d.rx_bad_auth + d.rx_bad_opus + d.enc_err }
}

// ---------------------------------------------------------------- the controller (ramp -> refine -> sustain -> report)
struct Ctl {
    sh: Arc<Shared>,
    run: Arc<Run>,
    max_rooms: u32,
    duration: Duration,
    started: Instant,
    started_ms: u64,
    mem_limit: u64,
    per_room: f64,          // measured bytes per room
    rss_base: u64,          // memory with zero rooms (threads, test audio, sockets)
    held_ok: u64,           // packets verified / bad in the windows that held a level (for the stability score)
    held_bad: u64,
    log: Vec<String>,
    steps: Vec<Value>,
    timeline: Vec<Value>,
    last: Snap,
    last_tick: Instant,
    last_timeline: Instant,
    best: u32,
    best_eval: Option<Eval>,
    peak_dps: f64,
    peak_load: f64,
    peak_rss: u64,
    limit_kind: &'static str,
    limit_text: String,
    sustain_pass: u32,
    sustain_total: u32,
    last_window_pass: bool,
    phase: String,
    last_eval: Option<Eval>,
    rcvbuf_seen: u64,
}

impl Ctl {
    fn log(&mut self, s: impl Into<String>) {
        let s = s.into();
        tracing::info!(easy = %format!("antutu: {s}"), "antutu: {s}");
        let t = self.started.elapsed().as_secs();
        self.log.push(format!("[{:02}:{:02}] {}", t / 60, t % 60, s));
        if self.log.len() > 40 { self.log.remove(0); }
    }

    fn stopping(&self) -> bool { self.sh.stop.load(Relaxed) }

    /// refresh the public status once per second and sample the timeline
    fn tick(&mut self) {
        let now = Instant::now();
        let s = self.sh.snap();
        let d = sub(&s, &self.last);
        let secs = (now - self.last_tick).as_secs_f64().max(0.001);
        let dps = d.rx_ok as f64 / secs;
        let rooms = self.sh.active_total();
        let rss = rss_bytes();
        let load = d.busy_ns as f64 / (d.at_ns.max(1) as f64 * self.sh.nw as f64) * 100.0;
        self.peak_rss = self.peak_rss.max(rss);
        self.rcvbuf_seen += d.rcvbuf_err;
        let p99 = pct_ms(&d.hist, 0.99);
        if now.duration_since(self.last_timeline) >= Duration::from_secs(5) {
            self.last_timeline = now;
            if self.timeline.len() < 600 {
                self.timeline.push(json!({"t": self.started.elapsed().as_secs(), "rooms": rooms, "dps": dps.round(), "p99Ms": p99, "loadPct": round1(load), "rssMB": round1(rss as f64 / 1048576.0)}));
            }
        }
        let status = json!({
            "state": "running", "version": VERSION, "phase": self.phase, "startedAt": self.started_ms,
            "elapsedSecs": self.started.elapsed().as_secs(), "durationSecs": self.duration.as_secs(),
            "maxRooms": self.max_rooms, "targetRooms": self.sh.target.load(Relaxed), "activeRooms": rooms, "bestStableRooms": self.best,
            "dps": dps.round(), "expectedDps": (rooms as f64 * 1e9 / self.sh.period_ns as f64).round(), "p99Ms": p99,
            "workerLoadPct": round1(load), "rssMB": round1(rss as f64 / 1048576.0), "memLimitMB": (self.mem_limit / 1048576),
            "bytesPerRoom": self.per_room.round(), "stepsDone": self.steps.len(),
            "lastStep": self.last_eval.as_ref().map(|e| e.to_json("last")), "log": self.log,
        });
        if let Ok(mut g) = self.run.status.lock() { *g = status; }
        self.last = s;
        self.last_tick = now;
    }

    /// sleep `secs`, ticking every second. false = stop requested
    fn wait(&mut self, secs: f64) -> bool {
        let end = Instant::now() + Duration::from_secs_f64(secs.max(0.0));
        while Instant::now() < end {
            if self.stopping() { return false; }
            std::thread::sleep(Duration::from_millis(250).min(end.saturating_duration_since(Instant::now())));
            if self.last_tick.elapsed() >= Duration::from_secs(1) { self.tick(); }
        }
        !self.stopping()
    }

    /// set the room target and wait until every room is running (or fail). Err(reason) = could not.
    fn build_to(&mut self, level: u32) -> Result<(), String> {
        let before_rooms = self.sh.active_total();
        let rss_before = rss_bytes();
        self.sh.target.store(level, Relaxed);
        let deadline = Instant::now() + Duration::from_secs(40 + (level as u64) / 300);
        loop {
            if self.stopping() { return Err("stopped".into()); }
            let a = self.sh.active_total();
            if a == level { break; }
            if self.sh.build_err.load(Relaxed) > 0 {
                let t = self.sh.build_err_text.lock().map(|t| t.clone()).unwrap_or_default();
                return Err(format!("room creation failed: {t}"));
            }
            if rss_bytes() as f64 > self.mem_limit as f64 * 0.93 { return Err("out of memory while creating rooms".into()); }
            if Instant::now() > deadline { return Err(format!("could not create the rooms in time ({a} of {level})")); }
            self.wait(0.25);
        }
        let _ = (before_rooms, rss_before);
        if level >= 8 {
            // memory with all rooms running minus memory with none, per room (rooms touch their buffers during the first packets)
            let est = rss_bytes().saturating_sub(self.rss_base) as f64 / level as f64;
            if est > 0.0 { self.per_room = est; }
        }
        Ok(())
    }

    /// one test step: build, settle, measure. Always leaves the rooms running.
    fn step(&mut self, level: u32, hold: f64, name: &str) -> Option<Eval> {
        self.phase = format!("{name}: {level} rooms");
        self.log(format!("{name}: {level} rooms"));
        if let Err(e) = self.build_to(level) {
            if self.stopping() { return None; }
            let ev = Eval { pass: false, reason: e, level, rooms: self.sh.active_total(), secs: 0.0, dps: 0.0, expected_dps: 0.0, p50_ms: 0.0, p99_ms: 0.0,
                            missing_ratio: 0.0, deficit: 0, load_pct: 0.0, rss_mb: rss_bytes() as f64 / 1048576.0, bad: 0, rcvbuf_err: 0, ok_pkts: 0, bad_pkts: 0 };
            self.steps.push(ev.to_json(name));
            self.last_eval = Some(ev.clone());
            return Some(ev);
        }
        let settle = (hold * 0.3).clamp(4.0, 10.0);
        if !self.wait(settle) { return None; }
        if level >= 8 { let est = rss_bytes().saturating_sub(self.rss_base) as f64 / level as f64; if est > 0.0 { self.per_room = est; } }
        let s0 = self.sh.snap();
        if !self.wait((hold - settle).max(4.0)) { return None; }
        let s1 = self.sh.snap();
        let ev = evaluate(&sub(&s1, &s0), level, self.sh.active_total(), self.sh.nw, self.sh.period_ns, rss_bytes(), self.mem_limit);
        self.log(format!("  {} -> {:.0} DPS, p99 {} ms, load {:.0}%, missing {:.2}%{}", if ev.pass { "PASS" } else { "FAIL" }, ev.dps, ev.p99_ms, ev.load_pct,
                         ev.missing_ratio * 100.0, if ev.pass { String::new() } else { format!(" ({})", ev.reason) }));
        self.steps.push(ev.to_json(name));
        self.last_eval = Some(ev.clone());
        Some(ev)
    }

    fn record_pass(&mut self, ev: &Eval) {
        self.held_ok += ev.ok_pkts;
        self.held_bad += ev.bad_pkts;
        self.best = ev.level;
        self.peak_dps = self.peak_dps.max(ev.dps);
        self.peak_load = self.peak_load.max(ev.load_pct);
        self.best_eval = Some(ev.clone());
    }

    /// largest level that fits in memory given what a room really costs (never plan to fill the machine)
    fn memory_fit(&self, want: u32) -> u32 {
        if self.per_room <= 0.0 { return want; }
        let free = (self.mem_limit as f64 * MEM_SAFE_FRACTION) - rss_bytes() as f64;
        let cur = self.sh.active_total();
        let extra = (free / (self.per_room * 1.15)).floor().max(0.0) as u64;
        want.min((cur as u64 + extra).min(u32::MAX as u64) as u32)
    }

    fn run(&mut self) {
        let total = self.duration.as_secs_f64();
        let ramp_end = total * 0.60;
        let cooldown = 20.0f64.min(total * 0.05);
        let sustain_end = total - cooldown;

        // memory with zero rooms: wait until the allocator has given back the transient test-audio buffers, then measure
        self.phase = "warming up".into();
        if !self.wait(2.0) { return; }
        self.rss_base = rss_bytes();

        // ---------------- ramp: geometric steps up to the cap
        let first = 2u32.min(self.max_rooms).max(1);
        let n_steps = (((self.max_rooms.max(first) as f64 / first as f64).ln() / 1.35f64.ln()).ceil() + 1.0).max(1.0);
        let hold = (ramp_end / (n_steps + 4.0)).clamp(10.0, 40.0);
        let mut level = first;
        let mut fail_level: Option<u32> = None;
        self.log(format!("ramp: {} steps of {:.0} s, from {} to {} rooms", n_steps as u32, hold, first, self.max_rooms));
        while !self.stopping() && self.started.elapsed().as_secs_f64() < ramp_end {
            let allowed = self.memory_fit(level);
            if allowed <= self.best && self.best > 0 && level > self.best {
                self.limit_kind = "memory";
                self.limit_text = format!("memory: a room costs about {:.0} KB and the next step would not fit in {} MB", self.per_room / 1024.0, self.mem_limit / 1048576);
                self.log(self.limit_text.clone());
                break;
            }
            let level_now = allowed.max(1);
            let Some(ev) = self.step(level_now, hold, "ramp") else { return };
            if ev.pass {
                self.record_pass(&ev);
                if level_now >= self.max_rooms { self.limit_kind = "cap"; self.limit_text = format!("reached the {} room cap", self.max_rooms); break; }
                let next = ((level_now as f64 * 1.35).ceil() as u32).max(level_now + 1).min(self.max_rooms);
                if allowed < level { self.limit_kind = "memory"; self.limit_text = format!("memory: stopped at {level_now} rooms to stay under {:.0}% of {} MB", MEM_SAFE_FRACTION * 100.0, self.mem_limit / 1048576); break; }
                level = next;
            } else {
                fail_level = Some(level_now);
                self.limit_kind = if ev.reason.contains("memory") { "memory" } else if ev.reason.contains("creat") { "build" } else { "cpu" };
                self.limit_text = ev.reason.clone();
                break;
            }
        }

        if fail_level.is_none() && self.limit_kind == "none" && self.best < self.max_rooms && !self.stopping() {
            self.limit_kind = "time";
            self.limit_text = format!("the {:.0} s ramp budget ended at {} rooms before the host's limit was found: run again with a longer duration or a lower step count", ramp_end, self.best);
            self.log(self.limit_text.clone());
        }

        // ---------------- refine between the best pass and the first failure
        if let Some(f) = fail_level {
            let mut lo = self.best;
            let mut hi = f;
            for i in 0..3 {
                if self.stopping() || self.started.elapsed().as_secs_f64() > ramp_end + hold * 4.0 { break; }
                if hi <= lo + 1 { break; }
                let mid = lo + (hi - lo) / 2;
                if mid == lo { break; }
                let Some(ev) = self.step(mid, hold, &format!("refine {}", i + 1)) else { return };
                if ev.pass { self.record_pass(&ev); lo = mid; } else { hi = mid; }
            }
        }

        // ---------------- sustain: hold the best level until the end
        if self.stopping() { return; }
        let hold_level = if self.best > 0 { self.best } else { 1 };
        if self.best == 0 { self.log("no level passed: holding 1 room for the stability check"); }
        let mut level = hold_level;
        self.phase = format!("sustain {level} rooms");
        while !self.stopping() && self.started.elapsed().as_secs_f64() + 30.0 <= sustain_end {
            let Some(ev) = self.step(level, 30.0, "sustain") else { return };
            self.sustain_total += 1;
            self.held_ok += ev.ok_pkts;
            self.held_bad += ev.bad_pkts;
            self.last_window_pass = ev.pass;
            if ev.pass {
                // only a level that really held for a window counts as the result
                self.sustain_pass += 1;
                self.peak_dps = self.peak_dps.max(ev.dps);
                self.peak_load = self.peak_load.max(ev.load_pct);
                self.best = ev.level;
                self.best_eval = Some(ev.clone());
            } else {
                let lowered = ((level as f64 * 0.92).floor() as u32).max(1);
                self.limit_kind = if ev.reason.contains("memory") { "memory" } else { "cpu" };
                self.limit_text = format!("{} (found during the long hold)", ev.reason);
                if lowered < level {
                    self.log(format!("hold window failed: lowering {level} -> {lowered} rooms"));
                    level = lowered;
                }
            }
        }
        if !self.stopping() {
            let rest = sustain_end - self.started.elapsed().as_secs_f64();
            if rest > 1.0 { self.wait(rest); }
        }
    }
}

fn controller(run: Arc<Run>, req: StartReq) {
    // the light mode keeps to one core as long as that is enough; senders and receivers of a benchmark would share it
    let _all = (!aw_engine::cpushare::small()).then(aw_engine::cpushare::all_cores);
    let started = Instant::now();
    let started_ms = unix_ms();
    let set_status = |v: Value| { if let Ok(mut g) = run.status.lock() { *g = v; } };
    set_status(json!({"state":"running","version":VERSION,"phase":"preparing the test audio","startedAt":started_ms,"elapsedSecs":0,"durationSecs":req.duration_secs,"maxRooms":req.max_rooms}));

    // ---- shared audio (synthesised + compressed once, about a second)
    let clips = match Clips::generate(24) {
        Ok(c) => Arc::new(c),
        Err(e) => { finish_failed(&run, format!("could not create the test audio: {e}")); return; }
    };

    // ---- threads: workers + receivers sized from the CPU the container really has
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 512);
    let nrx = cores.div_ceil(16).clamp(1, 32);
    let nw = cores.saturating_sub(nrx).clamp(1, 256);
    let frame_ms = framemode::frame_ms() as u64;
    let mut master = [0u8; 32];
    if getrandom::getrandom(&mut master).is_err() { master = [0x5A; 32]; }
    let max_rooms = req.max_rooms.clamp(1, HARD_MAX_ROOMS);
    let stop = run.stop.clone();
    let sh = Arc::new(Shared {
        stop: stop.clone(), t0: Instant::now(), period_ns: frame_ms * 1_000_000, nw, nrx,
        target: AtomicU32::new(0),
        active: (0..nw).map(|_| AtomicU32::new(0)).collect(),
        epochs: (0..nw).map(|_| AtomicU64::new(0)).collect(),
        start_ns: (0..HARD_MAX_ROOMS as usize + 1).map(|_| AtomicU64::new(0)).collect(),
        master, gen: AtomicU32::new(1), build_err: AtomicU64::new(0), build_err_text: Mutex::new(String::new()),
        sent: AtomicU64::new(0), send_err: AtomicU64::new(0), deficit: AtomicU64::new(0), enc_err: AtomicU64::new(0), busy_ns: AtomicU64::new(0), crossfades: AtomicU64::new(0),
        rx_ok: AtomicU64::new(0), rx_missing: AtomicU64::new(0), rx_reorder: AtomicU64::new(0), rx_dup: AtomicU64::new(0), rx_bad_auth: AtomicU64::new(0),
        rx_bad_opus: AtomicU64::new(0), rx_unknown: AtomicU64::new(0), rx_bytes: AtomicU64::new(0),
        hist: std::array::from_fn(|_| AtomicU64::new(0)),
        rx_ports: std::sync::OnceLock::new(),
    });

    let mut handles: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let mut rx_addrs: Vec<SocketAddr> = Vec::new();
    for r in 0..nrx {
        let (sock, addr) = match udp::bind_loopback_rx(64 << 20) {
            Ok(x) => x,
            Err(e) => { sh.stop.store(true, Relaxed); finish_failed(&run, format!("could not open the receiver socket: {e}")); return; }
        };
        rx_addrs.push(addr);
        let shc = sh.clone();
        handles.push(std::thread::Builder::new().name(format!("aw-antutu-rx{r}")).stack_size(1 << 20).spawn(move || receiver_main(r, shc, sock)).expect("spawn receiver"));
    }
    let _ = sh.rx_ports.set(rx_addrs.iter().map(|a| a.port()).collect());
    for w in 0..nw {
        let socks: Result<Vec<UdpSocket>, _> = rx_addrs.iter().map(|a| udp::bind_loopback_tx(*a)).collect();
        let socks = match socks {
            Ok(s) => s,
            Err(e) => { sh.stop.store(true, Relaxed); finish_failed(&run, format!("could not open a sender socket: {e}")); return; }
        };
        let (req_tx, req_rx) = channel::<Req>();
        let (resp_tx, resp_rx) = channel::<Built>();
        let (grave_tx, grave_rx) = channel::<Room>();
        let (shb, cb) = (sh.clone(), clips.clone());
        handles.push(std::thread::Builder::new().name(format!("aw-antutu-b{w}")).stack_size(1 << 20).spawn(move || builder_main(w, shb, cb, req_rx, resp_tx, grave_rx)).expect("spawn builder"));
        let shw = sh.clone();
        handles.push(std::thread::Builder::new().name(format!("aw-antutu-w{w}")).stack_size(1 << 20).spawn(move || worker_main(w, shw, socks, WorkerLink { req_tx, resp_rx, grave_tx })).expect("spawn worker"));
    }

    let mem_limit = mem_limit_bytes();
    let mut ctl = Ctl {
        sh: sh.clone(), run: run.clone(), max_rooms, duration: Duration::from_secs(req.duration_secs), started, started_ms, mem_limit, per_room: 0.0, rss_base: rss_bytes(), held_ok: 0, held_bad: 0,
        log: Vec::new(), steps: Vec::new(), timeline: Vec::new(), last: sh.snap(), last_tick: Instant::now(), last_timeline: Instant::now(),
        best: 0, best_eval: None, peak_dps: 0.0, peak_load: 0.0, peak_rss: rss_bytes(), limit_kind: "none", limit_text: String::new(),
        sustain_pass: 0, sustain_total: 0, last_window_pass: false, phase: "starting".into(), last_eval: None, rcvbuf_seen: 0,
    };
    let quota = cpu_quota();
    ctl.log(format!("host: {cores} CPU threads{} · {} MB memory · {} sender workers + {} receivers · {} ms frames",
                    quota.map(|q| format!(" (container quota {q:.2} cores)")).unwrap_or_default(), mem_limit / 1048576, nw, nrx, frame_ms));
    ctl.run();
    let stopped_early = ctl.stopping();

    // ---- wind down: remove the rooms, stop the threads, build the report
    ctl.phase = "finishing".into();
    sh.target.store(0, Relaxed);
    let final_snap = sh.snap();
    sh.stop.store(true, Relaxed);
    for h in handles { let _ = h.join(); }

    if stopped_early && ctl.best == 0 && ctl.steps.is_empty() {
        finish_failed(&run, "stopped before the first step finished".into());
        return;
    }
    let report = build_report(&ctl, &final_snap, cores, nw, nrx, quota, clips.bytes(), stopped_early);
    if let Ok(mut g) = last_report().lock() { *g = Some(report.clone()); }
    if let Ok(mut g) = run.report.lock() { *g = Some(report.clone()); }
    set_status(json!({"state":"finished","version":VERSION,"elapsedSecs":started.elapsed().as_secs(),"durationSecs":req.duration_secs,
                      "bestStableRooms":ctl.best,"score":report["score"].clone(),"log":ctl.log}));
    run.finished.store(true, Relaxed);
}

fn finish_failed(run: &Arc<Run>, why: String) {
    if let Ok(mut g) = run.status.lock() { *g = json!({"state":"failed","version":VERSION,"error":why}); }
    run.finished.store(true, Relaxed);
}

// ---------------------------------------------------------------- report + score
fn tier(best: u32, cap: u32) -> &'static str {
    if best >= cap && cap >= HARD_MAX_ROOMS { "SSS (100,000 rooms)" }
    else if best >= 50_000 { "S" } else if best >= 10_000 { "A" } else if best >= 2_000 { "B" } else if best >= 500 { "C" } else if best >= 50 { "D" } else if best > 0 { "E" } else { "F" }
}

#[allow(clippy::too_many_arguments)]
fn build_report(c: &Ctl, fin: &Snap, cores: usize, nw: usize, nrx: usize, quota: Option<f64>, clip_bytes: usize, stopped_early: bool) -> Value {
    let best = c.best;
    let be = c.best_eval.clone();
    let p99 = be.as_ref().map(|e| e.p99_ms).unwrap_or(0.0);
    let p50 = be.as_ref().map(|e| e.p50_ms).unwrap_or(0.0);
    let verified = c.held_ok.max(1);
    let bad_total = c.held_bad;
    let rooms_score = best as u64 * 100;
    let dps_score = (c.peak_dps / 10.0).round() as u64;
    let latency_score = if best == 0 || be.is_none() { 0 } else { (2000.0 - p99 * 25.0).max(0.0).round() as u64 };
    let stability_score = if best == 0 { 0 } else { (1000.0 * (1.0 - ((bad_total as f64 / verified as f64) * 1000.0).min(1.0))).round() as u64 };
    let total = rooms_score + dps_score + latency_score + stability_score;
    let frame_ms = framemode::frame_ms() as f64;
    let sustained_ok = c.sustain_total > 0 && c.sustain_pass == c.sustain_total;
    json!({
        "tool": "AnyaWave Antutu", "version": VERSION, "finishedAt": unix_ms(), "startedAt": c.started_ms,
        "durationSecs": c.started.elapsed().as_secs(), "requestedSecs": c.duration.as_secs(), "stoppedEarly": stopped_early,
        "score": { "total": total, "rooms": rooms_score, "throughput": dps_score, "latency": latency_score, "stability": stability_score,
                   "tier": tier(best, c.max_rooms),
                   "note": "score = 100 x stable rooms + peak verified datagrams/s / 10 + latency (2000 - 25 x p99 ms) + stability (1000 minus 1000 x bad-packet ratio x 1000, measured while holding a level). Only comparable between runs of the same test version." },
        "result": {
            "maxRoomsRequested": c.max_rooms, "bestStableRooms": best, "capReached": best >= c.max_rooms,
            "limit": c.limit_kind, "limitReason": c.limit_text,
            "sustainWindowsPassed": c.sustain_pass, "sustainWindowsTotal": c.sustain_total, "sustainedAllWindows": sustained_ok,
            "lastWindowPassed": c.last_window_pass, "verifiedByHold": c.sustain_pass > 0,
        },
        "peak": { "verifiedDatagramsPerSec": c.peak_dps.round(), "workerLoadPct": round1(c.peak_load), "rssMB": round1(c.peak_rss as f64 / 1048576.0),
                  "bytesPerRoom": c.per_room.round() },
        "latencyAtBest": if be.is_some() { json!({ "p50Ms": p50, "p99Ms": p99, "rule": format!("median within {PASS_P50_MS} ms and p99 within {PASS_P99_MS} ms of each packet's schedule") }) } else { Value::Null },
        "totals": {
            "packetsSent": fin.sent, "datagramsVerified": fin.rx_ok, "missing": fin.rx_missing, "reordered": fin.rx_reorder, "duplicates": fin.rx_dup,
            "badAuth": fin.rx_bad_auth, "badOpus": fin.rx_bad_opus, "encoderErrors": fin.enc_err, "sendErrors": fin.send_err, "droppedFrames": fin.deficit,
            "kernelReceiveBufferDrops": c.rcvbuf_seen, "crossfadesCompleted": fin.crossfades,
            "audioHoursProcessed": round3(fin.rx_ok as f64 * frame_ms / 1000.0 / 3600.0), "megabytesVerified": (fin.rx_bytes as f64 / 1048576.0).round(),
        },
        "host": {
            "cpuModel": cpu_model(), "cpuThreads": cores, "containerCpuQuota": quota, "workers": nw, "receivers": nrx,
            "memoryLimitMB": c.mem_limit / 1048576, "frameMs": framemode::frame_ms(),
            "opusBitrate": aw_engine::producer::cfg().bitrate, "opusComplexity": aw_engine::producer::cfg().complexity,
            "build": if cfg!(debug_assertions) { "debug (results are meaningless, build with --release)" } else { "release" },
        },
        "workload": {
            "perPacket": ["decode (libopus or symphonia WAV 44.1 kHz + rubato resampler)", "crossfade mix (3 s, production mixer)", "DSP filter chain (C++, 10 different filter sets)",
                          "libopus encode (production settings)", "RTP header + AEAD seal (AES-256-GCM / XChaCha20-Poly1305)", "UDP send (kernel socket)",
                          "receiver: authenticate + decrypt + Opus validity + sequence + lateness check"],
            "sources": "60% of rooms start on a 128 kbps Opus track, 40% on a 44.1 kHz WAV track; tracks alternate with a 3 s crossfade",
            "notIncluded": ["Discord itself (a bot cannot open 100,000 voice sessions)", "DAVE end-to-end encryption (needs a live Discord MLS group)"],
            "audioBytesInMemory": clip_bytes,
        },
        "steps": c.steps, "timeline": c.timeline, "log": c.log,
    })
}

// ---------------------------------------------------------------- public API for the HTTP handlers
pub fn start(req: StartReq, real_players_playing: u64) -> Result<Value, (u16, String)> {
    if req.max_rooms == 0 || req.max_rooms > HARD_MAX_ROOMS { return Err((400, format!("maxRooms must be 1..{HARD_MAX_ROOMS}"))); }
    if !(60..=7200).contains(&req.duration_secs) { return Err((400, "durationSecs must be 60..7200".into())); }
    if cfg!(debug_assertions) { return Err((500, "this is a debug build: antutu results would be meaningless, build with --release".into())); }
    if real_players_playing > 0 && !req.force {
        return Err((409, format!("{real_players_playing} real players are playing right now and antutu uses every CPU core. Send force=true to run anyway.")));
    }
    let mut g = current().lock().map_err(|_| (500, "state lock poisoned".to_string()))?;
    if let Some(r) = g.as_ref() { if !r.finished.load(Relaxed) { return Err((409, "an antutu run is already in progress (stop it first)".into())); } }
    let run = Arc::new(Run { stop: Arc::new(AtomicBool::new(false)), status: Mutex::new(json!({"state":"running"})), report: Mutex::new(None), finished: AtomicBool::new(false) });
    *g = Some(run.clone());
    drop(g);
    let r2 = run.clone();
    let r3 = req.clone();
    if std::thread::Builder::new().name("aw-antutu".into()).spawn(move || controller(r2, r3)).is_err() {
        finish_failed(&run, "could not start the controller thread".into());
        return Err((500, "could not start the controller thread".into()));
    }
    Ok(json!({"started": true, "maxRooms": req.max_rooms, "durationSecs": req.duration_secs, "version": VERSION}))
}

pub fn status() -> Value {
    match current().lock().ok().and_then(|g| g.clone()) {
        Some(r) => r.status.lock().map(|s| s.clone()).unwrap_or_else(|_| json!({"state":"unknown"})),
        None => json!({"state":"idle","hasReport": last_report().lock().map(|g| g.is_some()).unwrap_or(false)}),
    }
}

pub fn stop() -> Value {
    match current().lock().ok().and_then(|g| g.clone()) {
        Some(r) if !r.finished.load(Relaxed) => { r.stop.store(true, Relaxed); json!({"stopping": true}) }
        _ => json!({"stopping": false, "reason": "no antutu run is in progress"}),
    }
}

pub fn report() -> Option<Value> { last_report().lock().ok().and_then(|g| g.clone()) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_room_goes_on_with_the_clock_of_its_worker() {
        let (t, p) = (Instant::now(), Duration::from_millis(20));
        let behind = |clock: u32, room: u32| frames_behind(t + p * clock + p / 20, t + p * room + p / 20, p);
        assert_eq!([behind(5, 5), behind(6, 5), behind(9, 5), behind(4, 5)], [0, 1, 4, 0]);
    }

    #[test]
    fn only_drops_of_the_benchmarks_own_sockets_count() {
        let t = "   sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops            \n\
                  412: 00000000:14EB 00000000:0000 07 00000000:00000000 00:00000000 00000000   990        0 15256 2 00000000e5e16deb 9000       \n\
                 3302: 0100007F:4A38 00000000:0000 07 00000000:00000000 00:00000000 00000000     0        0 15272 2 00000000222f9771 12         \n\
                 3303: 0100007F:4A39 0100007F:4A38 01 00000000:00000000 00:00000000 00000000     0        0 15273 2 00000000222f9772 5          \n";
        assert_eq!(drops_of(t, &[0x4A38]), 12);
        assert_eq!(drops_of(t, &[0x4A38, 0x4A39]), 17);
        assert_eq!((drops_of(t, &[]), drops_of("", &[1])), (0, 0));
        // the table of this machine is read the same way
        #[cfg(target_os = "linux")]
        {
            let (rx, to) = udp::bind_loopback_rx(4096).unwrap();
            let tx = udp::bind_loopback_tx(to).unwrap();
            for _ in 0..200 { let _ = tx.send(&[0; 1000]); }
            let got = std::iter::from_fn(|| rx.recv(&mut [0; 1000]).ok()).count() as u64;
            assert!(got < 200);
            assert_eq!(udp_drops(&[to.port()]), 200 - got);
        }
    }

    #[test]
    fn ssrc_roundtrip_covers_every_room() {
        for id in [0u32, 1, 7, 99_999, HARD_MAX_ROOMS - 1] {
            for gen in [0u32, 1, 0x7FFF, 0x8000, 123_456] {
                assert_eq!(id_of(ssrc_of(id, gen)), id);
            }
        }
    }

    #[test]
    fn percentile_uses_bucket_upper_edge() {
        let mut h = [0u64; NB];
        h[0] = 90; h[3] = 9; h[6] = 1;       // 90 under 0.5 ms, 9 under 5 ms, 1 under 40 ms
        assert_eq!(pct_ms(&h, 0.50), 0.5);
        assert_eq!(pct_ms(&h, 0.95), 5.0);
        assert_eq!(pct_ms(&h, 1.0), 40.0);
        assert_eq!(pct_ms(&[0u64; NB], 0.99), 0.0);
    }

    #[test]
    fn evaluate_fails_on_loss_lateness_and_bad_packets() {
        let mut d = Snap { at_ns: 10_000_000_000, rx_ok: 10_000, ..Snap::default() };
        d.hist[0] = 10_000;
        let ok = evaluate(&d, 20, 20, 1, 20_000_000, 100 << 20, 1 << 30);
        assert!(ok.pass, "{}", ok.reason);
        let mut lossy = d; lossy.rx_missing = 100;
        assert!(!evaluate(&lossy, 20, 20, 1, 20_000_000, 100 << 20, 1 << 30).pass);
        let mut late = d; late.hist[0] = 0; late.hist[8] = 10_000;
        assert!(!evaluate(&late, 20, 20, 1, 20_000_000, 100 << 20, 1 << 30).pass);
        let mut bad = d; bad.rx_bad_auth = 1;
        assert!(!evaluate(&bad, 20, 20, 1, 20_000_000, 100 << 20, 1 << 30).pass);
        assert!(!evaluate(&d, 20, 19, 1, 20_000_000, 100 << 20, 1 << 30).pass, "not all rooms running");
    }

    #[test]
    fn filter_sets_all_keep_the_dsp_busy() {
        for id in 0..10 {
            let mut chain = FilterChain::new(48_000);
            filters::apply(&mut chain, &filter_set(id), 100);
            assert!(!chain.is_identity(), "filter set {id} is a no-op");
        }
    }
}
