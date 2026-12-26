//! Voice frame mode = how long each Opus packet is that AnyaWave sends to Discord.
//!
//!   AW_FRAME_MS=20   BASIC (default). One 20 ms packet every 20 ms. This is the format Discord documents.
//!   AW_FRAME_MS=10   LOW-LATENCY. One 10 ms packet every 10 ms (RTP timestamp +480 per packet).
//!   AW_FRAME_MS=5    ULTRA-LOW-LATENCY. One 5 ms packet every 5 ms (RTP timestamp +240 per packet). A lost packet
//!                    costs only 5 ms of sound, but there are 200 packets a second, each with its own headers.
//!
//!   AW_PACKET_MS=20  (default) One packet every 20 ms. 40 or 60: two or three of the 20 ms packets go out as one. Same audio,
//!                    but a third (60) of the datagrams, and those are most of the work once the audio is encoded: for a host
//!                    with a tenth of a core and many rooms. A lost datagram then costs 60 ms of sound. Only in 20 ms mode.
//!
//! Extra knobs of the short modes. Each mode has its own: AW_10MS_... count in 10 ms mode, AW_5MS_... in 5 ms mode.
//!   AW_10MS_BOOST, AW_5MS_BOOST
//!       percent added to the Opus bitrate of the quality preset (0..100, default 15 and 40). Short frames carry more side
//!       information per second and compress tones less well, so the same bitrate sounds a little worse; the boost pays that
//!       back (40: measured on music, the piece that suffers most from 5 ms frames is then as clean as with 20 ms frames).
//!       An explicit AW_BITRATE is never boosted.
//!   AW_10MS_PASSTHROUGH, AW_5MS_PASSTHROUGH
//!       1 = keep the zero-CPU "forward the original Opus packet" shortcut. Those packets are the source's own 20 ms
//!       packets, so they go out as 20 ms (nothing is re-encoded, no quality loss, no CPU). 0 (default) = always decode +
//!       re-encode so that EVERY packet is short.
//!   AW_10MS_LOWDELAY, AW_5MS_LOWDELAY
//!       1 = libopus "restricted low-delay" application (CELT only, 4 ms less encoder look-ahead). Default 0 in 10 ms mode:
//!       the normal audio application, best for music. Default 1 in 5 ms mode: libopus only uses CELT for frames this short,
//!       so it sounds the same and only the delay is gone.
//!
//! The values are read once, when first needed, and never change while the server runs.
use std::sync::OnceLock;

/// packets the producer -> sender ring can hold: about 1.3 s in every mode (the fill target AW_BUFFER_MS is 1 s)
pub const RING_20: usize = 64;
pub const RING_10: usize = 128;
pub const RING_5: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// 20, 10 or 5
    pub frame_ms: u32,
    /// the knobs of the chosen short mode; without effect in 20 ms mode
    pub passthrough: bool,
    pub boost_pct: u32,
    pub lowdelay: bool,
    /// 20, 40 or 60: how much audio goes into one datagram (more than 20 only in 20 ms mode)
    pub packet_ms: u32,
    /// set when a value could not be understood and a default was used instead
    pub warning: Option<String>,
}

fn flag(v: Option<String>, default: bool, name: &str, warn: &mut Vec<String>) -> bool {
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

/// Pure parser: `get` looks a variable up (`settings()` passes the environment), so it can be tested.
pub fn parse(get: impl Fn(&str) -> Option<String>) -> Settings {
    let mut warn: Vec<String> = Vec::new();
    let frame_ms = match get("AW_FRAME_MS").map(|s| s.trim().to_ascii_lowercase()) {
        None => 20,
        Some(s) if s.is_empty() => 20,
        Some(s) => match s.as_str() {
            "20" | "20ms" | "basic" => 20,
            "10" | "10ms" | "lowlatency" | "low-latency" => 10,
            "5" | "5ms" | "ultra" | "ultra-low-latency" => 5,
            _ => { warn.push(format!("AW_FRAME_MS='{s}' is not 20, 10 or 5, using 20")); 20 }
        },
    };
    let (mode, boost_default, lowdelay_default) = if frame_ms == 5 { ("AW_5MS", 40, true) } else { ("AW_10MS", 15, false) };
    let name = |knob: &str| format!("{mode}_{knob}");
    let boost_pct = match get(&name("BOOST")).as_deref().map(str::trim) {
        None | Some("") => boost_default,
        Some(s) => match s.parse::<u32>() {
            Ok(v) if v <= 100 => v,
            _ => { warn.push(format!("{}='{s}' is not a number from 0 to 100, using {boost_default}", name("BOOST"))); boost_default }
        },
    };
    let passthrough = flag(get(&name("PASSTHROUGH")), false, &name("PASSTHROUGH"), &mut warn);
    let lowdelay = flag(get(&name("LOWDELAY")), lowdelay_default, &name("LOWDELAY"), &mut warn);
    let packet_ms = match get("AW_PACKET_MS").as_deref().map(|s| s.trim().trim_end_matches("ms")) {
        None | Some("" | "20") => 20,
        Some("40") if frame_ms == 20 => 40,
        Some("60") if frame_ms == 20 => 60,
        Some("40" | "60") => { warn.push("AW_PACKET_MS works with AW_FRAME_MS=20 only".into()); 20 }
        Some(s) => { warn.push(format!("AW_PACKET_MS='{s}' is not 20, 40 or 60, using 20")); 20 }
    };
    Settings { frame_ms, passthrough, boost_pct, lowdelay, packet_ms, warning: if warn.is_empty() { None } else { Some(warn.join("; ")) } }
}

pub fn settings() -> &'static Settings {
    static S: OnceLock<Settings> = OnceLock::new();
    S.get_or_init(|| parse(|k| std::env::var(k).ok()))
}

/// 20, 10 or 5
pub fn frame_ms() -> u32 { settings().frame_ms }
/// 20, 40 or 60: how much audio the voice sender puts into one datagram
pub fn packet_ms() -> u32 { settings().packet_ms }
/// 10 or 5 ms: packets shorter than the ones Discord documents
pub fn is_short() -> bool { frame_ms() < 20 }
/// samples per channel in one encoded packet at 48 kHz: 960, 480 or 240
pub fn frame_samples() -> usize { frame_ms() as usize * 48 }
pub fn ring_frames() -> usize { match frame_ms() { 5 => RING_5, 10 => RING_10, _ => RING_20 } }
/// may the producer forward the source's own (20 ms) Opus packets untouched?
pub fn allow_passthrough() -> bool { !is_short() || settings().passthrough }
/// libopus restricted low-delay application (only in the short modes)
pub fn lowdelay() -> bool { is_short() && settings().lowdelay }
/// percent added to the bitrate of a quality preset
pub fn boost_pct() -> u32 { if is_short() { settings().boost_pct } else { 0 } }

/// (is everything fine, text for the startup log)
pub fn describe() -> (bool, String) { describe_settings(settings()) }

fn describe_settings(s: &Settings) -> (bool, String) {
    let ms = s.frame_ms;
    let text = if ms < 20 {
        format!("{ms} ms {} mode (+{}% bitrate, passthrough {}, low-delay {}){}",
                if ms == 5 { "ultra-low-latency" } else { "low-latency" }, s.boost_pct,
                if s.passthrough { "on: untouched source packets stay 20 ms".to_string() } else { format!("off: every packet is {ms} ms") },
                if s.lowdelay { "on" } else { "off" },
                if ms == 5 { ", 200 packets/s per player: experimental, Discord documents 20 ms" } else { "" })
    } else if s.packet_ms > 20 {
        format!("20 ms basic mode, {} packets at a time (AW_PACKET_MS={}): fewer datagrams, less CPU", s.packet_ms / 20, s.packet_ms)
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

    fn with(vars: &[(&str, &str)]) -> Settings {
        parse(|k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string()))
    }

    #[test]
    fn defaults_are_basic_20ms() {
        let s = with(&[]);
        assert_eq!((s.frame_ms, s.passthrough, s.boost_pct, s.lowdelay), (20, false, 15, false));
        assert!(s.warning.is_none());
        assert_eq!(with(&[("AW_FRAME_MS", ""), ("AW_10MS_PASSTHROUGH", ""), ("AW_10MS_BOOST", ""), ("AW_10MS_LOWDELAY", "")]), s);
    }

    #[test]
    fn accepts_the_spellings_of_every_mode() {
        for (ms, names) in [(10, vec!["10", " 10 ", "10ms", "10MS", "low-latency", "lowlatency"]), (20, vec!["20", "20ms", "basic"]), (5, vec!["5", " 5 ", "5ms", "5MS", "ultra"])] {
            for v in names { assert_eq!(with(&[("AW_FRAME_MS", v)]).frame_ms, ms, "{v}"); }
        }
    }

    #[test]
    fn bad_values_fall_back_with_a_warning() {
        let s = with(&[("AW_FRAME_MS", "15"), ("AW_10MS_PASSTHROUGH", "maybe"), ("AW_10MS_BOOST", "500"), ("AW_10MS_LOWDELAY", "2")]);
        assert_eq!((s.frame_ms, s.passthrough, s.boost_pct, s.lowdelay), (20, false, 15, false));
        let w = s.warning.unwrap();
        assert!(w.contains("AW_FRAME_MS") && w.contains("AW_10MS_PASSTHROUGH") && w.contains("AW_10MS_BOOST") && w.contains("AW_10MS_LOWDELAY"), "{w}");
        let s = with(&[("AW_FRAME_MS", "5"), ("AW_5MS_BOOST", "-1")]);
        assert_eq!(s.boost_pct, 40);
        assert!(s.warning.unwrap().contains("AW_5MS_BOOST"));
    }

    #[test]
    fn packets_can_go_out_together_in_20ms_mode_only() {
        assert_eq!(with(&[]).packet_ms, 20);
        for (v, want) in [("20", 20), ("40", 40), (" 60ms ", 60)] { let s = with(&[("AW_PACKET_MS", v)]); assert_eq!((s.packet_ms, s.warning), (want, None)); }
        assert!(describe_settings(&with(&[("AW_PACKET_MS", "60")])).1.contains("3 packets at a time"));
        for vars in [vec![("AW_PACKET_MS", "80")], vec![("AW_PACKET_MS", "60"), ("AW_FRAME_MS", "10")]] {
            let s = with(&vars);
            assert!(s.packet_ms == 20 && s.warning.unwrap().contains("AW_PACKET_MS"));
        }
    }

    #[test]
    fn flags_and_boost() {
        let s = with(&[("AW_FRAME_MS", "10"), ("AW_10MS_PASSTHROUGH", "yes"), ("AW_10MS_BOOST", "0"), ("AW_10MS_LOWDELAY", "on")]);
        assert!(s.passthrough && s.lowdelay && s.boost_pct == 0 && s.warning.is_none());
    }

    #[test]
    fn each_short_mode_has_its_own_knobs() {
        let s = with(&[("AW_FRAME_MS", "5"), ("AW_10MS_BOOST", "3"), ("AW_10MS_PASSTHROUGH", "1"), ("AW_10MS_LOWDELAY", "0")]);
        assert_eq!((s.passthrough, s.boost_pct, s.lowdelay), (false, 40, true), "the 10 ms knobs do not count in 5 ms mode");
        let s = with(&[("AW_FRAME_MS", "5"), ("AW_5MS_BOOST", "60"), ("AW_5MS_PASSTHROUGH", "1"), ("AW_5MS_LOWDELAY", "0")]);
        assert_eq!((s.passthrough, s.boost_pct, s.lowdelay), (true, 60, false));
        let (fine, text) = describe_settings(&s);
        assert!(fine && text.contains("5 ms ultra") && text.contains("+60%") && text.contains("200 packets/s"), "{text}");
    }
}
