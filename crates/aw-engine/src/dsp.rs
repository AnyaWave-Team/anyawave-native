//! Safe wrapper over the C++ filter chain (cpp/dsp.cpp). Control plane = string keys, data plane = two calls.
use std::ffi::{c_char, c_void, CString};

extern "C" {
    fn aw_dsp_new(sr: u32) -> *mut c_void;
    fn aw_dsp_free(p: *mut c_void);
    fn aw_dsp_reset_params(p: *mut c_void);
    fn aw_dsp_set(p: *mut c_void, key: *const c_char, v: f64) -> i32;
    fn aw_dsp_commit(p: *mut c_void);
    fn aw_dsp_is_identity(p: *mut c_void) -> i32;
    fn aw_dsp_timescale_active(p: *mut c_void) -> i32;
    fn aw_dsp_tempo(p: *mut c_void) -> f64;
    fn aw_dsp_reset_state(p: *mut c_void);
    fn aw_dsp_process(p: *mut c_void, pcm: *mut f32, frames: u32);
    fn aw_dsp_timescale(p: *mut c_void, input: *const f32, frames: u32, out: *mut f32, cap: u32) -> u32;
}

pub struct FilterChain { p: *mut c_void, sr: u32, volume: f64, more: bool }
unsafe impl Send for FilterChain {}

impl FilterChain {
    pub fn new(sr: u32) -> Self {
        let p = unsafe { aw_dsp_new(sr) };
        assert!(!p.is_null(), "dsp allocation failed");
        Self { p, sr, volume: 1.0, more: false }
    }
    /// back to "no filters" (delay lines / biquad memory are kept, so changes do not click)
    pub fn reset_params(&mut self) { (self.volume, self.more) = (1.0, false); unsafe { aw_dsp_reset_params(self.p) } }
    /// returns false for an unknown key
    pub fn set(&mut self, key: &str, v: f64) -> bool {
        // an equalizer band at 0 changes nothing
        if key == "gain.volume" { self.volume = v; } else if !(key.starts_with("geq.") && v == 0.0) { self.more = true; }
        match CString::new(key) { Ok(c) => unsafe { aw_dsp_set(self.p, c.as_ptr(), v) == 0 }, Err(_) => false }
    }
    /// recompute coefficients; call once after a batch of `set`
    pub fn commit(&mut self) { unsafe { aw_dsp_commit(self.p) } }
    /// clear filter memory (call on seek)
    pub fn reset_state(&mut self) { unsafe { aw_dsp_reset_state(self.p) } }
    /// fixed-size stage, interleaved stereo f32, in place
    pub fn process(&mut self, pcm: &mut [f32]) { unsafe { aw_dsp_process(self.p, pcm.as_mut_ptr(), (pcm.len() / 2) as u32) } }
    /// true => no filter at all is active, Opus passthrough is allowed (zero decode/encode cost)
    pub fn is_identity(&self) -> bool { unsafe { aw_dsp_is_identity(self.p) != 0 } }
    /// Some(volume) when nothing but the volume is changed (1.0 = nothing at all), None with any other filter
    pub fn only_volume(&self) -> Option<f64> { if self.is_identity() { Some(1.0) } else { (!self.more).then_some(self.volume) } }
    /// media seconds that pass per second of output (speed*rate); 1.0 without timescale
    pub fn tempo(&self) -> f64 { unsafe { aw_dsp_tempo(self.p) } }
    /// variable-length pre-stage (speed / pitch / rate). Returns false when inactive: use `input` unchanged.
    pub fn timescale(&mut self, input: &[f32], out: &mut Vec<f32>) -> bool {
        if unsafe { aw_dsp_timescale_active(self.p) } == 0 { return false; }
        let frames = input.len() / 2;
        // output length is input / tempo (tempo can be far below 1)
        let cap = (frames as f64 / self.tempo().max(0.01) * 2.0) as usize + 8192;
        out.resize(cap * 2, 0.0);
        let n = unsafe { aw_dsp_timescale(self.p, input.as_ptr(), frames as u32, out.as_mut_ptr(), cap as u32) };
        out.truncate(n as usize * 2);
        true
    }
    /// The end of the song: what the pre-stage still holds (up to a tenth of a second). Returns false when it is inactive.
    pub fn timescale_rest(&mut self, out: &mut Vec<f32>) -> bool {
        // it lets go of a moment only when enough follows. The silence behind it is cut off again
        let silence = vec![0f32; self.sr as usize / 4 * 2];
        if !self.timescale(&silence, out) { return false; }
        let end = out.iter().rposition(|x| x.abs() > 1e-6).map_or(0, |i| (i / 2 + 1) * 2);
        out.truncate(end);
        true
    }
}
impl Drop for FilterChain { fn drop(&mut self) { unsafe { aw_dsp_free(self.p) } } }
