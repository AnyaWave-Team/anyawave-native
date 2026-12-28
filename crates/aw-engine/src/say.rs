//! The log as people read it, in English, Thai and Spanish: `AW_LOG_LANG=en|th|es`.
//!
//! A log line carries two texts: the technical one, and `easy`, the same for everybody else:
//!
//!   tracing::warn!(icon = "❌", easy = %say!(en: "{room}: ...", th: "{room}: ...", es: "{room}: ..."), "voice[{gid}] ...");
//!
//! `say!` asks for all three languages, so none can be forgotten. `easy = ""` leaves the line out of the easy log: another
//! line tells the same, or it helps nobody but a developer. Which of the two is printed: `aw-server`'s logging.rs.
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang { En, Th, Es }

impl Lang {
    pub const ALL: [Lang; 3] = [Lang::En, Lang::Th, Lang::Es];
    /// "th", "Thai", "th_TH.UTF-8"
    pub fn parse(v: &str) -> Option<Lang> {
        let v = v.trim().to_lowercase();
        match v.split(['_', '-', '.', '@']).next().unwrap_or("") {
            "en" | "eng" | "english" => Some(Lang::En),
            "th" | "tha" | "thai" | "ไทย" => Some(Lang::Th),
            "es" | "spa" | "spanish" | "español" | "espanol" => Some(Lang::Es),
            _ => None,
        }
    }
}

/// AW_LOG_LANG, else the language of the system, else English. The text is a complaint about a value nobody understands.
pub fn choose(get: &dyn Fn(&str) -> Option<String>) -> (Lang, Option<String>) {
    let set = |k: &str| get(k).filter(|v| !v.trim().is_empty());
    let system = || ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|k| set(k)).and_then(|v| Lang::parse(&v)).unwrap_or(Lang::En);
    match set("AW_LOG_LANG") {
        None => (system(), None),
        Some(v) => match Lang::parse(&v) {
            Some(l) => (l, None),
            None => { let l = system(); (l, Some(format!("AW_LOG_LANG={v:?} is not en, th or es: using {}", format!("{l:?}").to_lowercase()))) }
        },
    }
}

pub fn lang() -> Lang {
    static L: OnceLock<Lang> = OnceLock::new();
    *L.get_or_init(|| choose(&|k| std::env::var(k).ok()).0)
}

/// The text in the language of the log. Values: `{name}` of a variable, or `name = value` after the texts.
#[macro_export]
macro_rules! say {
    (en: $en:literal, th: $th:literal, es: $es:literal $(, $k:ident = $v:expr)* $(,)?) => {
        $crate::say_in!($crate::say::lang(), en: $en, th: $th, es: $es $(, $k = $v)*)
    };
}
/// the same in a given language
#[macro_export]
macro_rules! say_in {
    ($l:expr, en: $en:literal, th: $th:literal, es: $es:literal $(, $k:ident = $v:expr)* $(,)?) => {
        match $l {
            $crate::say::Lang::En => format!($en $(, $k = $v)*),
            $crate::say::Lang::Th => format!($th $(, $k = $v)*),
            $crate::say::Lang::Es => format!($es $(, $k = $v)*),
        }
    };
}

/// A Discord server by the last four digits of its id: enough to tell a few rooms apart.
pub fn room(guild: impl std::fmt::Display) -> String {
    let id = last4(guild);
    say!(en: "Room {id}", th: "ห้อง {id}", es: "Sala {id}")
}
pub fn last4(id: impl std::fmt::Display) -> String {
    let s = id.to_string();
    s.chars().skip(s.chars().count().saturating_sub(4)).collect()
}

/// "3:07", "1:02:03"
pub fn length(ms: u64) -> String {
    let s = ms / 1000;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// the three digits after "HTTP ", or in front of " from"
fn http_code(t: &str) -> Option<u16> {
    let digits = |s: &str| s.get(..3).filter(|d| d.bytes().all(|b| b.is_ascii_digit())).and_then(|d| d.parse().ok());
    t.match_indices("http ").find_map(|(i, m)| digits(&t[i + m.len()..]))
        .or_else(|| t.find(" from").and_then(|i| t.get(i.checked_sub(3)?..i)).and_then(digits))
}

/// Why a song does not play. What is not known here is told as it is.
pub fn why(e: &str) -> String { why_in(lang(), e) }
pub fn why_in(l: Lang, e: &str) -> String {
    let t = e.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
    if has(&["no playable soundcloud match", "nothing found for this identifier"]) {
        return say_in!(l, en: "this song was not found anywhere it could be played from", th: "หาเพลงนี้ไม่เจอในแหล่งที่เล่นได้", es: "no se encontró esta canción en ninguna fuente que se pueda reproducir");
    }
    if has(&["only other versions of this song"]) {
        return say_in!(l, en: "only other versions of this song were found, not the original", th: "เจอแต่เวอร์ชันอื่น ไม่เจอต้นฉบับ", es: "solo se encontraron otras versiones, no la original");
    }
    if has(&["drm", "encrypted stream"]) {
        return say_in!(l, en: "this song is copy-protected (DRM)", th: "เพลงนี้ติดการป้องกันลิขสิทธิ์ (DRM)", es: "esta canción está protegida (DRM)");
    }
    if has(&["not a bot", "cookie consent"]) {
        return say_in!(l, en: "YouTube blocks this server", th: "YouTube บล็อกเซิร์ฟเวอร์เครื่องนี้", es: "YouTube bloquea este servidor");
    }
    match http_code(&t) {
        Some(c @ (401 | 403 | 451)) => return say_in!(l, en: "the website does not allow it (HTTP {c})", th: "เว็บต้นทางไม่อนุญาต (HTTP {c})", es: "el sitio web no lo permite (HTTP {c})"),
        Some(c @ (404 | 410)) => return say_in!(l, en: "it was deleted, or the link is wrong (HTTP {c})", th: "ถูกลบไปแล้วหรือลิงก์ผิด (HTTP {c})", es: "fue eliminada o el enlace es incorrecto (HTTP {c})"),
        Some(c @ 429) => return say_in!(l, en: "the website is asked too often, try again later (HTTP {c})", th: "ขอข้อมูลจากเว็บต้นทางถี่เกินไป ลองใหม่ภายหลัง (HTTP {c})", es: "demasiadas peticiones al sitio web, inténtalo más tarde (HTTP {c})"),
        Some(c @ 500..=599) => return say_in!(l, en: "the website has a problem (HTTP {c})", th: "เว็บต้นทางขัดข้อง (HTTP {c})", es: "el sitio web tiene un problema (HTTP {c})"),
        _ => {}
    }
    if has(&["too many requests"]) {
        return say_in!(l, en: "the website is asked too often, try again later", th: "ขอข้อมูลจากเว็บต้นทางถี่เกินไป ลองใหม่ภายหลัง", es: "demasiadas peticiones al sitio web, inténtalo más tarde");
    }
    if has(&["timed out", "timeout", "took longer", "too slowly", "no answer"]) {
        return say_in!(l, en: "the website took too long to answer", th: "เว็บต้นทางตอบช้าเกินไป", es: "el sitio web tardó demasiado en responder");
    }
    if has(&["dns", "connect failed", "connection failed", "connection refused", "connection reset", "network error", "no address for", "cannot resolve", "network is unreachable"]) {
        return say_in!(l, en: "the website cannot be reached", th: "ต่อเว็บต้นทางไม่ได้", es: "no se puede conectar con el sitio web");
    }
    if has(&["crashed", "decode: ", "demux: ", "decoder: "]) {
        return say_in!(l, en: "the audio file is damaged", th: "ไฟล์เสียงเสียหาย", es: "el archivo de audio está dañado");
    }
    if has(&["probe: ", "no decoder", "a web page", "json, not audio", "not a direct audio stream", "a video stream", "no playable stream", "not supported", "unsupported"]) {
        return say_in!(l, en: "this is not a sound file that can be played", th: "ไม่ใช่ไฟล์เสียงที่เล่นได้", es: "no es un archivo de audio que se pueda reproducir");
    }
    e.to_string()
}

/// why Discord ended a voice connection
pub fn voice_closed(l: Lang, code: u16) -> String {
    match code {
        4014 => say_in!(l, en: "left the voice channel (kicked, moved, or the channel is gone)", th: "ออกจากห้องเสียงแล้ว (ถูกเตะ ถูกย้าย หรือห้องถูกลบ)", es: "salió del canal de voz (expulsado, movido o canal eliminado)"),
        4022 => say_in!(l, en: "the call was ended", th: "การโทรจบแล้ว", es: "la llamada terminó"),
        1000 | 1001 => say_in!(l, en: "voice connection closed", th: "ปิดการเชื่อมต่อเสียงแล้ว", es: "conexión de voz cerrada"),
        4004 | 4006 | 4009 => say_in!(l, en: "the voice connection is no longer valid, the bot has to join again ({code})", th: "การเชื่อมต่อเสียงหมดอายุ บอทต้องเข้าห้องใหม่ ({code})", es: "la conexión de voz ya no es válida, el bot debe volver a entrar ({code})"),
        1011 => say_in!(l, en: "voice stopped because of an error in this server ({code})", th: "เสียงหยุดเพราะเซิร์ฟเวอร์นี้ผิดพลาด ({code})", es: "la voz se detuvo por un error de este servidor ({code})"),
        _ => say_in!(l, en: "lost the voice connection to Discord ({code})", th: "การเชื่อมต่อเสียงกับ Discord หลุด ({code})", es: "se perdió la conexión de voz con Discord ({code})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_are_understood_as_people_write_them() {
        for v in ["th", " TH ", "Thai", "th_TH.UTF-8", "th-TH", "ไทย"] { assert_eq!(Lang::parse(v), Some(Lang::Th), "{v}"); }
        for v in ["es", "es_MX.UTF-8", "Español", "spanish"] { assert_eq!(Lang::parse(v), Some(Lang::Es), "{v}"); }
        for v in ["en", "en_US.UTF-8", "English"] { assert_eq!(Lang::parse(v), Some(Lang::En), "{v}"); }
        for v in ["", "fr", "C", "the"] { assert_eq!(Lang::parse(v), None, "{v}"); }
        let env = |set: &'static [(&str, &str)]| choose(&move |k| set.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string()));
        assert_eq!(env(&[]), (Lang::En, None));
        assert_eq!(env(&[("LANG", "es_ES.UTF-8")]), (Lang::Es, None));
        assert_eq!(env(&[("LANG", "fr_FR.UTF-8")]), (Lang::En, None));
        assert_eq!(env(&[("AW_LOG_LANG", "th"), ("LANG", "es_ES")]), (Lang::Th, None));
        assert_eq!(env(&[("AW_LOG_LANG", ""), ("LANG", "th_TH")]), (Lang::Th, None));
        let (l, w) = env(&[("AW_LOG_LANG", "klingon"), ("LANG", "th_TH")]);
        let w = w.unwrap();
        assert!(l == Lang::Th && w.contains("klingon") && w.ends_with("using th"), "{w}");
    }

    #[test]
    fn a_text_exists_in_every_language_and_takes_its_values() {
        let who = "A";
        let all = Lang::ALL.map(|l| say_in!(l, en: "{who} has {n}", th: "{who} มี {n}", es: "{who} tiene {n}", n = 1 + 1));
        assert_eq!(all, ["A has 2", "A มี 2", "A tiene 2"]);
    }

    #[test]
    fn reasons_are_told_in_plain_words() {
        let is = |e: &str, en: &str| assert!(why_in(Lang::En, e).contains(en), "{e} -> {}", why_in(Lang::En, e));
        is("no playable SoundCloud match found for \"Karu DRM timeout\" (also tried Audius)", "not found");
        is("soundcloud: HTTP 403 from media", "does not allow");
        is("GET https://x/y: HTTP 404", "deleted");
        is("soundcloud: not found (404 from resolve)", "deleted");
        is("http: HTTP 503", "has a problem (HTTP 503)");
        is("http: timed out reading response", "too long");
        is("https://x: Dns Failed: resolve dns name 'x:443'", "cannot be reached");
        is("decoder crashed on this track", "damaged");
        is("probe: unsupported feature - the source delivered 9 bytes and this is JSON, not audio", "not a sound file");
        is("http://127.0.0.1:1/x: Connection Failed: Connect error: Connection refused", "cannot be reached");
        for l in Lang::ALL { assert_eq!(why_in(l, "something new"), "something new"); }
        // no language is left in another one
        for e in ["no playable SoundCloud match", "drm", "HTTP 404", "timeout", "dns", "crashed"] {
            let [en, th, es] = Lang::ALL.map(|l| why_in(l, e));
            assert!(en != th && en != es && th.chars().any(|c| ('\u{e00}'..'\u{e7f}').contains(&c)), "{e}");
        }
        for c in [4014, 4022, 1000, 4006, 1011, 1006] { let [en, th, es] = Lang::ALL.map(|l| voice_closed(l, c)); assert!(en != th && en != es, "{c}"); }
    }

    #[test]
    fn short_forms() {
        assert_eq!(last4(1579840363227779105u64), "9105");
        assert_eq!((last4(7), last4("")), ("7".to_string(), String::new()));
        assert_eq!((length(187_400), length(3_723_000), length(0)), ("3:07".into(), "1:02:03".into(), "0:00".into()));
    }
}
