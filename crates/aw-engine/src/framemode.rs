//! Voice frame mode = how long each Opus packet is that AnyaWave sends to Discord.
//!
//!   AW_FRAME_MS=20   BASIC (default). One 20 ms packet every 20 ms. This is the format Discord documents.
//!   AW_FRAME_MS=10   LOW-LATENCY. One 10 ms packet every 10 ms (RTP timestamp +480 per packet).
//!
//! Extra knobs, they only matter in 10 ms mode:
//!   AW_10MS_BOOST        percent added to the Opus bitrate of the quality preset (default 15, 0..100).
//!                        10 ms frames carry twice as much side information per second, so the same bitrate
//!                        sounds a little worse; the boost pays that back. An explicit AW_BITRATE is never boosted.
//!   AW_10MS_PASSTHROUGH  1 = keep the zero-CPU "forward the original Opus packet" shortcut. Those packets are the
//!                        source's own 20 ms packets, so they go out as 20 ms (nothing is re-encoded, no quality
//!                        loss, no CPU). 0 (default) = always decode + re-encode so that EVERY packet is 10 ms.
//!   AW_10MS_LOWDELAY     1 = libopus "restricted low-delay" application (CELT only, 2.5 ms less encoder look-ahead).
//!                        Default 0: the normal audio application, best for music.
//!
//! The values are read once, when first needed, and never change while the server runs.
use std::sync::OnceLock;

/// packets the producer -> sender ring can hold: about 1.3 s in both modes (the fill target AW_BUFFER_MS is 1 s)
pub const RING_20: usize = 64;
pub const RING_10: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// 20 or 10
    pub frame_ms: u32,
    pub passthrough_10: bool,
    pub boost_pct: u32,
    pub lowdelay_10: bool,
    /// set when a value could not be understood and a default was used instead
    pub warning: Option<String>,
}

fn flag(v: Option<&str>, default: bool, name: &str, warn: &mut Vec<String>) -> bool {
    match v.map(|s| s.trim().to_ascii_lowercase()) {
        None => default,
        Some(s) if s.is_empty() => default,
        Some(s) => match s.as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => { warn.push(format!("{name}='{s}' is not 0 or 1, using {}", if default { 1 } else { 0 })); default }
        },
    }
}

/// Pure parser (the environment is read by `settings()`), so it can be tested.
pub fn parse(frame: Option<&str>, passthrough: Option<&str>, boost: Option<&str>, lowdelay: Option<&str>) -> Settings {
    let mut warn: Vec<String> = Vec::new();
    let frame_ms = match frame.map(|s| s.trim().to_ascii_lowercase()) {
        None => 20,
        Some(s) if s.is_empty() => 20,
        Some(s) => match s.as_str() {
            "20" | "20ms" | "basic" => 20,
            "10" | "10ms" | "lowlatency" | "low-latency" => 10,
            _ => { warn.push(format!("AW_FRAME_MS='{s}' is not 20 or 10, using 20")); 20 }
        },
    };
    let boost_pct = match boost.map(|s| s.trim()) {
        None | Some("") => 15,
        Some(s) => match s.parse::<u32>() {
            Ok(v) if v <= 100 => v,
            _ => { warn.push(format!("AW_10MS_BOOST='{s}' is not a number from 0 to 100, using 15")); 15 }
        },
    };
    let passthrough_10 = flag(passthrough, false, "AW_10MS_PASSTHROUGH", &mut warn);
    let lowdelay_10 = flag(lowdelay, false, "AW_10MS_LOWDELAY", &mut warn);
    Settings { frame_ms, passthrough_10, boost_pct, lowdelay_10, warning: if warn.is_empty() { None } else { Some(warn.join("; ")) } }
}

pub fn settings() -> &'static Settings {
    static S: OnceLock<Settings> = OnceLock::new();
    S.get_or_init(|| {
        let g = |k: &str| std::env::var(k).ok();
        parse(g("AW_FRAME_MS").as_deref(), g("AW_10MS_PASSTHROUGH").as_deref(), g("AW_10MS_BOOST").as_deref(), g("AW_10MS_LOWDELAY").as_deref())
    })
}

/// 20 or 10
pub fn frame_ms() -> u32 { settings().frame_ms }
pub fn is_10ms() -> bool { frame_ms() == 10 }
/// samples per channel in one encoded packet at 48 kHz: 960 or 480
pub fn frame_samples() -> usize { frame_ms() as usize * 48 }
pub fn ring_frames() -> usize { if is_10ms() { RING_10 } else { RING_20 } }
/// may the producer forward the source's own (20 ms) Opus packets untouched?
pub fn allow_passthrough() -> bool { !is_10ms() || settings().passthrough_10 }
/// libopus restricted low-delay application (only in 10 ms mode)
pub fn lowdelay() -> bool { is_10ms() && settings().lowdelay_10 }

/// (is everything fine, text for the startup log)
pub fn describe() -> (bool, String) {
    let s = settings();
    let text = if s.frame_ms == 10 {
        format!("10 ms low-latency mode (+{}% bitrate, passthrough {}, low-delay {})",
                s.boost_pct, if s.passthrough_10 { "on: untouched source packets stay 20 ms" } else { "off: every packet is 10 ms" },
                if s.lowdelay_10 { "on" } else { "off" })
    } else {
        "20 ms basic mode (Discord's documented format)".to_string()
    };
    match &s.warning {
        None => (true, text),
        Some(w) => (false, format!("{text}. Problem: {w}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_basic_20ms() {
        let s = parse(None, None, None, None);
        assert_eq!((s.frame_ms, s.passthrough_10, s.boost_pct, s.lowdelay_10), (20, false, 15, false));
        assert!(s.warning.is_none());
        assert_eq!(parse(Some(""), Some(""), Some(""), Some("")), s);
    }

    #[test]
    fn accepts_10ms_spellings() {
        for v in ["10", " 10 ", "10ms", "10MS", "low-latency", "lowlatency"] {
            assert_eq!(parse(Some(v), None, None, None).frame_ms, 10, "{v}");
        }
        for v in ["20", "20ms", "basic"] {
            assert_eq!(parse(Some(v), None, None, None).frame_ms, 20, "{v}");
        }
    }

    #[test]
    fn bad_values_fall_back_with_a_warning() {
        let s = parse(Some("15"), Some("maybe"), Some("500"), Some("2"));
        assert_eq!((s.frame_ms, s.passthrough_10, s.boost_pct, s.lowdelay_10), (20, false, 15, false));
        let w = s.warning.unwrap();
        assert!(w.contains("AW_FRAME_MS") && w.contains("AW_10MS_PASSTHROUGH") && w.contains("AW_10MS_BOOST") && w.contains("AW_10MS_LOWDELAY"), "{w}");
    }

    #[test]
    fn flags_and_boost() {
        let s = parse(Some("10"), Some("yes"), Some("0"), Some("on"));
        assert!(s.passthrough_10 && s.lowdelay_10 && s.boost_pct == 0 && s.warning.is_none());
    }
}
