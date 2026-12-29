//! Intelligent crossfade - pure signal + planning code (no I/O, no unsafe, no extra dependencies).
//! `producer.rs` owns the threads/decoders; this file owns the maths so it can be unit-tested alone.
//!
//! What makes it "intelligent" (all of it is cheap: a few multiplies per sample, only during the fade):
//!  * equal-power curve (sin/cos table): no loudness dip or bump in the middle of the fade
//!  * skips dead air: leading silence of the incoming track is trimmed; trailing silence of the outgoing track
//!    triggers the transition early
//!  * boundary loudness match: the incoming track is nudged (max +-6 dB, eased back to 0 dB by the end of the
//!    fade) toward the level of the outgoing track, so a quiet song after a loud one does not jump
//!  * two loud songs together do not go over full scale (`Ceiling`)
//!  * fade length adapts: never more than 40 % of the shorter track, short when the user skips manually
//!    (<= 2.5 s) or when the outgoing track is already silent (<= 0.8 s)
//!
//! All audio here is interleaved stereo f32 @ 48 kHz.
use std::collections::VecDeque;
use std::sync::OnceLock;

pub const SR: usize = 48_000;
pub const MIN_FADE_MS: u32 = 300;
pub const MAX_FADE_MS: u32 = 12_000;
/// RMS below this (dBFS) counts as silence
pub const SILENCE_DB: f32 = -60.0;

// ---------------------------------------------------------------- curve
const TAB_N: usize = 1024;

fn sin_table() -> &'static [f32; TAB_N + 1] {
    static T: OnceLock<[f32; TAB_N + 1]> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = [0f32; TAB_N + 1];
        for (i, v) in t.iter_mut().enumerate() {
            *v = ((i as f64 / TAB_N as f64) * std::f64::consts::FRAC_PI_2).sin() as f32;
        }
        t
    })
}

/// sin(x * pi/2) for x in 0..=1 via the table + linear interpolation (error < 3e-7)
#[inline]
fn qsin(x: f32, t: &[f32; TAB_N + 1]) -> f32 {
    let p = x.clamp(0.0, 1.0) * TAB_N as f32;
    let i = (p as usize).min(TAB_N - 1);
    let f = p - i as f32;
    t[i] + (t[i + 1] - t[i]) * f
}

/// equal-power gains at fade position t (0 = start, 1 = end): (outgoing, incoming).  out^2 + in^2 = 1
pub fn gains(t: f32) -> (f32, f32) {
    let tab = sin_table();
    (qsin(1.0 - t, tab), qsin(t, tab))
}

/// dst = out * g_out(t) + inn * g_in(t) * trim(t)   for frames f0.. of a fade that is `total` frames long.
/// `norm` is the loudness trim for the incoming track at the START of the fade; it eases to 1.0 at the end.
/// `out`, `inn`, `dst` are equal-length interleaved stereo slices.
pub fn mix_block(out: &[f32], inn: &[f32], dst: &mut [f32], f0: usize, total: usize, norm: f32) {
    let tab = sin_table();
    let frames = dst.len().min(out.len()).min(inn.len()) / 2;
    let inv = 1.0 / total.max(1) as f32;
    for i in 0..frames {
        let t = (f0 + i) as f32 * inv;
        let go = qsin(1.0 - t, tab);
        let trim = 1.0 + (norm - 1.0) * (1.0 - t.min(1.0));
        let gi = qsin(t, tab) * trim;
        dst[2 * i] = out[2 * i] * go + inn[2 * i] * gi;
        dst[2 * i + 1] = out[2 * i + 1] * go + inn[2 * i + 1] * gi;
    }
}

// ---------------------------------------------------------------- peaks of the mix
/// Two loud songs together reach 1.4 times full scale in the middle of a fade, which would be cut off where it is played.
/// The mix is turned down in time for such a peak and back up after it. It looks one block (20 ms) ahead, so the level
/// never jumps and no peak gets through.
pub struct Ceiling { held: Vec<f32>, gain: f32, recover: f32 }
/// a little below full scale: Opus gives back peaks that are somewhat higher than what went in
const CEILING: f32 = 0.96;
/// how much louder it may get again within one block (13 dB a second)
const RECOVER: f32 = 1.03;
/// The same for a whole song (a tenth of a dB a second): after its first loud place it plays on at one level, instead of
/// going down and up with every beat.
const RECOVER_SONG: f32 = 1.000_23;

impl Default for Ceiling { fn default() -> Self { Self { held: Vec::new(), gain: 1.0, recover: RECOVER } } }

impl Ceiling {
    /// For all that a room plays (the max mode). Many songs go over full scale once they are decoded, and a voice client cuts
    /// that off: of eight songs four, one of them in every other packet, 28 dB below the music at worst.
    pub fn of_songs() -> Self { Self { recover: RECOVER_SONG, ..Self::default() } }
    /// The last block, when what follows does not come through here. The level stays.
    pub fn let_go(&mut self) -> Vec<f32> {
        let mut out = std::mem::take(&mut self.held);
        let to = Self::allowed(&out).min(self.gain);
        self.ramp(&mut out, to);
        out
    }
    /// what is held is not wanted any more (a seek)
    pub fn clear(&mut self) { self.held.clear(); }
    fn allowed(pcm: &[f32]) -> f32 {
        let peak = pcm.iter().fold(0f32, |m, s| m.max(s.abs()));
        if peak > CEILING { CEILING / peak } else { 1.0 }
    }
    /// Frames that were put in and have not come out yet
    pub fn held_frames(&self) -> usize { self.held.len() / 2 }
    /// Takes a block and gives the one before it (nothing the first time).
    pub fn pass(&mut self, next: &[f32]) -> Vec<f32> {
        let mut out = std::mem::replace(&mut self.held, next.to_vec());
        let to = Self::allowed(&out).min(Self::allowed(next)).min((self.gain * self.recover).min(1.0));
        self.ramp(&mut out, to);
        out
    }
    /// The last block. What follows it is not turned down any more.
    pub fn end(&mut self) -> Vec<f32> {
        let mut out = std::mem::take(&mut self.held);
        self.ramp(&mut out, 1.0);
        out
    }
    fn ramp(&mut self, pcm: &mut [f32], to: f32) {
        if pcm.is_empty() { return; }
        let from = std::mem::replace(&mut self.gain, to);
        if from == 1.0 && to == 1.0 { return; }
        let step = (to - from) / (pcm.len() / 2).max(1) as f32;
        for (i, f) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let g = from + step * (i + 1) as f32;
            f[0] *= g;
            f[1] *= g;
        }
    }
}

// ---------------------------------------------------------------- level / silence
pub fn rms_db(pcm: &[f32]) -> f32 {
    if pcm.is_empty() { return -120.0; }
    let s: f64 = pcm.iter().map(|&x| (x as f64) * (x as f64)).sum();
    let ms = s / pcm.len() as f64;
    if ms <= 1e-12 { -120.0 } else { (10.0 * ms.log10()) as f32 }
}

/// frames of leading silence (10 ms resolution), at most `max_frames`
pub fn leading_silence_frames(pcm: &[f32], thresh_db: f32, max_frames: usize) -> usize {
    const W: usize = 480; // 10 ms
    let mut skipped = 0usize;
    for w in pcm.as_chunks::<{ W * 2 }>().0 {
        if skipped >= max_frames || rms_db(w) > thresh_db { break; }
        skipped += W;
    }
    skipped.min(max_frames)
}

/// short linear fade-in on the first `frames` frames (hides the cut after trimming silence)
pub fn apply_fade_in(pcm: &mut [f32], frames: usize) {
    let n = frames.min(pcm.len() / 2);
    for i in 0..n {
        let g = i as f32 / n as f32;
        pcm[2 * i] *= g;
        pcm[2 * i + 1] *= g;
    }
}

/// running RMS over the most recent `cap` frames
pub struct Level { win: VecDeque<(f64, usize)>, sum: f64, frames: usize, cap: usize }
impl Level {
    pub fn new(cap_frames: usize) -> Self { Self { win: VecDeque::new(), sum: 0.0, frames: 0, cap: cap_frames } }
    pub fn reset(&mut self) { self.win.clear(); self.sum = 0.0; self.frames = 0; }
    pub fn push(&mut self, pcm: &[f32]) {
        let frames = pcm.len() / 2;
        if frames == 0 { return; }
        let e: f64 = pcm.iter().map(|&x| (x as f64) * (x as f64)).sum();
        self.win.push_back((e, frames));
        self.sum += e;
        self.frames += frames;
        while self.frames > self.cap {
            match self.win.pop_front() {
                Some((e0, f0)) => { self.sum -= e0; self.frames -= f0; }
                None => break,
            }
        }
    }
    pub fn db(&self) -> f32 {
        if self.frames == 0 { return -120.0; }
        let ms = self.sum / (self.frames * 2) as f64;
        if ms <= 1e-12 { -120.0 } else { (10.0 * ms.log10()) as f32 }
    }
}

/// how long the signal has been continuously below `thresh_db`
pub struct Silence { run: usize, thresh_db: f32 }
impl Silence {
    pub fn new(thresh_db: f32) -> Self { Self { run: 0, thresh_db } }
    pub fn reset(&mut self) { self.run = 0; }
    pub fn push(&mut self, pcm: &[f32]) {
        let f = pcm.len() / 2;
        if f == 0 { return; }
        if rms_db(pcm) < self.thresh_db { self.run += f; } else { self.run = 0; }
    }
    pub fn run_ms(&self) -> u64 { (self.run * 1000 / SR) as u64 }
}

// ---------------------------------------------------------------- planning
pub struct PlanIn {
    pub requested_ms: u32,
    pub smart: bool,
    pub manual: bool,       // user pressed skip / replaced the track
    pub silence_cut: bool,  // outgoing track already went silent
    pub len_out_ms: Option<u64>,
    pub len_in_ms: Option<u64>,
    pub rms_out_db: f32,    // recent level of the outgoing track
    pub rms_in_db: f32,     // level of the first seconds of the incoming track
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Plan { pub frames: usize, pub in_gain: f32 }

pub fn plan(p: &PlanIn) -> Plan {
    let mut ms = p.requested_ms.clamp(MIN_FADE_MS, MAX_FADE_MS) as f64;
    let mut gain = 1.0f32;
    if p.smart {
        if p.manual { ms = ms.min(2500.0); }
        if p.silence_cut { ms = ms.min(800.0); }
        if let Some(l) = p.len_out_ms { ms = ms.min(l as f64 * 0.4); }
        if let Some(l) = p.len_in_ms { ms = ms.min(l as f64 * 0.4); }
        if p.rms_out_db > SILENCE_DB && p.rms_in_db > SILENCE_DB {
            let d = (p.rms_out_db - p.rms_in_db).clamp(-6.0, 6.0) * 0.7;
            gain = 10f32.powf(d / 20.0);
        }
    }
    let ms = ms.max(MIN_FADE_MS as f64);
    Plan { frames: (ms * 48.0) as usize, in_gain: gain }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_power_everywhere() {
        for i in 0..=1000 {
            let t = i as f32 / 1000.0;
            let (o, n) = gains(t);
            assert!((o * o + n * n - 1.0).abs() < 1e-5, "t={t}");
        }
        let (o, n) = gains(0.0);
        assert!((o - 1.0).abs() < 1e-6 && n.abs() < 1e-6);
        let (o, n) = gains(1.0);
        assert!(o.abs() < 1e-6 && (n - 1.0).abs() < 1e-6);
    }

    #[test]
    fn mix_keeps_constant_power_for_uncorrelated_input() {
        // two orthogonal square-ish signals of equal level: output power must stay ~ constant
        let total = 48_000;
        let mut worst = 0f32;
        let blk = 960;
        for b in 0..(total / blk) {
            let out: Vec<f32> = (0..blk * 2).map(|i| if (b * blk + i / 2) % 2 == 0 { 0.5 } else { -0.5 }).collect();
            let inn: Vec<f32> = (0..blk * 2).map(|i| if ((b * blk + i / 2) / 2) % 2 == 0 { 0.5 } else { -0.5 }).collect();
            let mut dst = vec![0f32; blk * 2];
            mix_block(&out, &inn, &mut dst, b * blk, total, 1.0);
            let p = dst.iter().map(|x| x * x).sum::<f32>() / dst.len() as f32;
            worst = worst.max((p - 0.25).abs());
        }
        assert!(worst < 0.05, "power drift {worst}");
    }

    #[test]
    fn two_loud_songs_stay_below_full_scale_without_jumps() {
        const N: usize = 960;
        let fade = |a: f32, b: f32, blocks: usize| {
            let (mut c, mut raw, mut out) = (Ceiling::default(), Vec::new(), Vec::new());
            for k in 0..blocks {
                let s = |hz: f32, amp: f32| (0..N * 2).map(|i| ((k * N + i / 2) as f32 * hz * std::f32::consts::TAU / 48_000.0).sin() * amp).collect::<Vec<f32>>();
                let mut m = vec![0f32; N * 2];
                mix_block(&s(100.0, a), &s(150.0, b), &mut m, k * N, blocks * N, 1.0);
                out.extend(c.pass(&m));
                raw.extend(m);
            }
            assert_eq!(c.held_frames(), N);
            out.extend(c.end());
            (raw, out)
        };
        let peak = |x: &[f32]| x.iter().fold(0f32, |m, s| m.max(s.abs()));
        for blocks in [15, 125, 300] {
            let (raw, out) = fade(1.0, 1.0, blocks);
            assert_eq!(raw.len(), out.len());
            assert!(peak(&raw) > 1.2 && peak(&out) <= 1.0, "{} -> {}", peak(&raw), peak(&out));
            // away from both ends the ceiling holds
            assert!(peak(&out[N * 2..out.len() - N * 2]) <= CEILING + 1e-4, "{}", peak(&out[N * 2..out.len() - N * 2]));
            // the level moves by less than 0.5 % of full scale from one sample to the next more than the songs themselves do
            let jump = |x: &[f32]| (2..x.len()).map(|i| (x[i] - x[i - 2]).abs()).fold(0f32, f32::max);
            assert!(jump(&out) <= jump(&raw) + 0.005, "{} {}", jump(&out), jump(&raw));
        }
        // nothing to do: to the last bit the same
        let (raw, out) = fade(0.5, 0.5, 50);
        assert!(raw == out);
    }

    #[test]
    fn loudness_trim_eases_to_unity() {
        let one = vec![1.0f32; 2];
        let mut d = vec![0f32; 2];
        // at the very end of the fade the trim must be 1.0 -> gain of incoming = 1
        mix_block(&[0.0, 0.0], &one, &mut d, 959, 960, 2.0);
        assert!((d[0] - 1.0).abs() < 0.01);
    }

    #[test]
    fn trims_leading_silence_only() {
        let mut pcm = vec![0f32; 480 * 2 * 20];             // 200 ms of silence
        pcm.extend(std::iter::repeat_n(0.3, 480 * 2 * 10)); // then audio
        assert_eq!(leading_silence_frames(&pcm, SILENCE_DB, 48_000), 480 * 20);
        assert_eq!(leading_silence_frames(&pcm, SILENCE_DB, 480 * 5), 480 * 5); // capped
        let loud = vec![0.3f32; 480 * 2 * 5];
        assert_eq!(leading_silence_frames(&loud, SILENCE_DB, 48_000), 0);
    }

    #[test]
    fn level_window_forgets_old_audio() {
        let mut l = Level::new(1000);
        l.push(&vec![0.5f32; 2000]); // 1000 frames loud
        let loud = l.db();
        l.push(&vec![0.0f32; 2000]); // 1000 frames silent -> loud block falls out of the window
        assert!(loud > -7.0 && loud < -5.9);
        assert!(l.db() <= -100.0);
    }

    #[test]
    fn silence_run_counts_and_resets() {
        let mut s = Silence::new(SILENCE_DB);
        s.push(&vec![0.0f32; 2 * 9600]);
        assert_eq!(s.run_ms(), 200);
        s.push(&vec![0.2f32; 2 * 960]);
        assert_eq!(s.run_ms(), 0);
    }

    fn base() -> PlanIn {
        PlanIn { requested_ms: 6000, smart: true, manual: false, silence_cut: false,
                 len_out_ms: Some(200_000), len_in_ms: Some(200_000), rms_out_db: -14.0, rms_in_db: -14.0 }
    }

    #[test]
    fn plan_adapts_length() {
        assert_eq!(plan(&base()).frames, 6000 * 48);
        let mut p = base(); p.manual = true;
        assert_eq!(plan(&p).frames, 2500 * 48);
        let mut p = base(); p.silence_cut = true;
        assert_eq!(plan(&p).frames, 800 * 48);
        let mut p = base(); p.len_in_ms = Some(10_000);
        assert_eq!(plan(&p).frames, 4000 * 48);
        let mut p = base(); p.smart = false; p.manual = true; p.len_in_ms = Some(10_000);
        assert_eq!(plan(&p).frames, 6000 * 48); // fixed mode ignores all of it
        let mut p = base(); p.requested_ms = 50;
        assert_eq!(plan(&p).frames, 300 * 48);  // floor
    }

    #[test]
    fn plan_matches_loudness_within_limits() {
        let mut p = base(); p.rms_out_db = -10.0; p.rms_in_db = -20.0; // incoming 10 dB quieter
        let g = plan(&p).in_gain;
        let db = 20.0 * g.log10();
        assert!((db - 4.2).abs() < 0.05, "{db}");                      // 6 dB cap * 0.7
        let mut p = base(); p.rms_out_db = -80.0; p.rms_in_db = -20.0; // outgoing is silent -> no trim
        assert_eq!(plan(&p).in_gain, 1.0);
        let mut p = base(); p.smart = false; p.rms_out_db = -10.0; p.rms_in_db = -20.0;
        assert_eq!(plan(&p).in_gain, 1.0);
    }
}
