//! Log set-up, driven only by environment variables (nothing to recompile, nothing to change in the code):
//!
//!   AW_LOG_LANG=en|th|es   language of the easy log (default: the language of the system, else English)
//!   AW_LOG_FORMAT=easy     (default) one short line for each thing that happens, for people: time, sign, text.
//!                          What only helps a developer is left out: AW_LOG_FORMAT=full shows it.
//!
//!   AW_LOG_VERBOSE=1   VERY detailed: every AnyaWave crate at TRACE, libraries that log through the `log` crate
//!                      (symphonia, ureq, rustls, ...) at DEBUG, thread names + file:line on every line, a stats line every
//!                      10 s (players, buffers, late ticks, source speed). Use this when a problem is hard to find.
//!   AW_LOG_VERBOSE=2   as 1 but libraries at TRACE and tokio/hyper/tungstenite/... at DEBUG. Extremely noisy.
//!   (unset / 0)        normal logging.
//!   Asking for details (AW_LOG_VERBOSE, or debug / trace in a level or filter) switches to the format "full".
//!
//! Fine tuning (all optional):
//!   AW_LOG_LEVEL=error|warn|info|debug|trace   level of AnyaWave's own crates (default info; verbose = trace)
//!   AW_LOG_DEPS=...                            level of every other library (default info, easy format: error; verbose 2 = debug)
//!   AW_LOG_FILTER="aw_engine::producer=trace,aw_voice=debug,symphonia_core=trace"
//!                                              per-module levels, they win over everything above (RUST_LOG is read when this is unset)
//!   AW_LOG_FORMAT=easy|full|compact|pretty     layout of a line
//!   AW_LOG_LOCATION=0|1   file:line   (default: on when verbose)
//!   AW_LOG_THREADS=0|1    thread name (default: on when verbose)
//!   AW_LOG_COLOR=0|1      colours (default: only when stdout is a terminal)
//!   AW_LOG_FILE=/path/aw.log   ALSO append every line to this file (no colours; remember to clean it up)
//!   AW_LOG_STATS_SECS=N / AW_LOG_URLS=full   see aw_engine::vlog
//! Secrets (voice token, session keys, passwords) are never logged, whatever the level.
use std::collections::HashMap;
use std::io::IsTerminal;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Mutex;
use aw_engine::say;
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::fmt::format::{debug_fn, FormatEvent, FormatFields, Writer};
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::fmt::FmtContext;
use tracing_subscriber::layer::{Context, Filter, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, Layer, Registry};

const OURS: [&str; 3] = ["aw_server", "aw_engine", "aw_voice"];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format { Easy, Full, Compact, Pretty }

#[derive(Debug)]
pub struct Settings {
    pub verbose: u8,
    pub ours: LevelFilter,
    pub deps: LevelFilter,
    pub logcrate: LevelFilter,
    pub custom: Option<Targets>,
    pub format: Format,
    pub location: bool,
    pub threads: bool,
    pub ansi: bool,
    pub file: Option<String>,
}

fn flag(v: Option<String>, default: bool) -> bool {
    match v.as_deref().map(|s| s.trim().to_ascii_lowercase()) {
        Some(s) if matches!(s.as_str(), "1" | "true" | "on" | "yes") => true,
        Some(s) if matches!(s.as_str(), "0" | "false" | "off" | "no") => false,
        _ => default,
    }
}

impl Settings {
    /// `get` reads one environment variable. Returns the settings and the complaints about values that were ignored.
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>, stdout_is_tty: bool) -> (Settings, Vec<String>) {
        let (mut warn, mut levels) = (Vec::new(), Vec::new());
        let mut level = |name: &str, default: LevelFilter| -> LevelFilter {
            match get(name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
                None => default,
                Some(v) => LevelFilter::from_str(&v).unwrap_or_else(|_| {
                    levels.push(format!("{name}={v:?} is not a level (error, warn, info, debug, trace, off): using {default}"));
                    default
                }),
            }
        };
        let verbose = get("AW_LOG_VERBOSE").map(|v| aw_engine::vlog::parse_level(&v)).unwrap_or(0);
        let (d_ours, d_deps, d_log) = match verbose {
            0 => (LevelFilter::INFO, LevelFilter::INFO, LevelFilter::INFO),
            1 => (LevelFilter::TRACE, LevelFilter::INFO, LevelFilter::DEBUG),
            _ => (LevelFilter::TRACE, LevelFilter::DEBUG, LevelFilter::TRACE),
        };
        let ours = level("AW_LOG_LEVEL", d_ours);

        let raw = get("AW_LOG_FILTER").filter(|v| !v.trim().is_empty()).map(|v| ("AW_LOG_FILTER", v))
            .or_else(|| get("RUST_LOG").filter(|v| !v.trim().is_empty()).map(|v| ("RUST_LOG", v)));
        let custom = raw.and_then(|(name, v)| match Targets::from_str(v.trim()) {
            Ok(t) => Some(t),
            Err(e) => { warn.push(format!("{name}={v:?} ignored: {e} (write it like aw_engine::producer=trace,aw_voice=debug)")); None }
        });
        // who asks for details wants the technical texts
        let details = verbose > 0 || ours > LevelFilter::INFO || custom.as_ref().is_some_and(|t| max_of(t) > LevelFilter::INFO);
        let usual = if details { Format::Full } else { Format::Easy };
        let mut odd = None;
        let format = match get("AW_LOG_FORMAT").map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("easy") => Format::Easy,
            Some("compact") => Format::Compact,
            Some("pretty") => Format::Pretty,
            Some("full") => Format::Full,
            Some("") | None => usual,
            Some(other) => { odd = Some(format!("AW_LOG_FORMAT={other:?} is not easy, full, compact or pretty: using {usual:?}")); usual }
        };
        // libraries tell about broken frames and guessed lengths, thousands of times
        let quiet = format == Format::Easy && verbose == 0;
        let deps = level("AW_LOG_DEPS", if quiet { LevelFilter::ERROR } else { d_deps });
        // events of libraries that use the `log` crate follow AW_LOG_DEPS when it is set, else the preset
        let logcrate = if quiet || get("AW_LOG_DEPS").map(|v| !v.trim().is_empty()).unwrap_or(false) { deps } else { d_log };
        warn.extend(levels);
        warn.extend(odd);
        warn.extend(say::choose(get).1);
        let s = Settings {
            verbose, ours, deps, logcrate, custom, format,
            location: flag(get("AW_LOG_LOCATION"), verbose > 0),
            threads: flag(get("AW_LOG_THREADS"), verbose > 0),
            ansi: flag(get("AW_LOG_COLOR"), stdout_is_tty),
            file: get("AW_LOG_FILE").map(|v| v.trim().to_string()).filter(|v| !v.is_empty()),
        };
        (s, warn)
    }

    /// directives for one kind of event: `default` applies to every module that has no directive of its own
    fn targets(&self, default: LevelFilter) -> Targets {
        let mut t = Targets::new().with_default(default);
        for c in OURS { t = t.with_target(c, self.ours); }
        // symphonia prints a line for every 4 KB it scans while looking for the format: a damaged 200 KB file = 50 lines.
        // The result of the probe is logged by aw_engine anyway; AW_LOG_VERBOSE=2 or AW_LOG_FILTER=symphonia_core::probe=debug brings them back.
        if self.verbose == 1 { t = t.with_target("symphonia_core::probe", LevelFilter::INFO); }
        // a song that cannot be read is told by our own line
        if self.format == Format::Easy && self.verbose == 0 { t = t.with_target("symphonia", LevelFilter::OFF); }
        if let Some(custom) = &self.custom {
            // RUST_LOG=info, as many hosts set it, does not ask for the chatter of the libraries
            let plain = self.format == Format::Easy && self.verbose == 0 && custom.default_level() >= Some(LevelFilter::ERROR);
            if let Some(d) = custom.default_level().filter(|_| !plain) { t = t.with_default(d); }
            t.extend(custom.iter().map(|(name, l)| (name.to_string(), l)));
        }
        t
    }

    fn describe(&self) -> String {
        format!("verbose={} ours={} libraries={} log-crate={} format={:?}{}{}",
            self.verbose, self.ours, self.deps, self.logcrate, self.format,
            if self.custom.is_some() { " custom-filter=yes" } else { "" },
            self.file.as_deref().map(|f| format!(" file={f}")).unwrap_or_default())
    }
}

/// Events that come from the `log` crate (symphonia, ureq, rustls, ...) all carry the target "log"; the real module
/// is in the field `log.target`. This filter looks it up, so `AW_LOG_FILTER=symphonia_core=trace` works as expected.
struct AwFilter { normal: Targets, from_log: Targets, max: LevelFilter, log_max: LevelFilter }

fn max_of(t: &Targets) -> LevelFilter {
    let mut m = t.default_level().unwrap_or(LevelFilter::OFF);
    for (_, l) in t.iter() { if l > m { m = l; } }
    m
}

struct LogTarget(Option<String>);
impl Visit for LogTarget {
    fn record_str(&mut self, f: &Field, v: &str) { if f.name() == "log.target" { self.0 = Some(v.to_string()); } }
    fn record_debug(&mut self, f: &Field, v: &dyn std::fmt::Debug) { if f.name() == "log.target" && self.0.is_none() { self.0 = Some(format!("{v:?}").trim_matches('"').to_string()); } }
}

impl AwFilter {
    fn new(s: &Settings) -> Self {
        let normal = s.targets(s.deps);
        let from_log = s.targets(s.logcrate);
        let (max_n, max_l) = (max_of(&normal), max_of(&from_log));
        AwFilter { max: if max_n > max_l { max_n } else { max_l }, log_max: max_l, normal, from_log }
    }
}

impl<S: Subscriber> Filter<S> for AwFilter {
    fn enabled(&self, m: &Metadata<'_>, _: &Context<'_, S>) -> bool {
        // 1) the `log` bridge first asks "would you take a record of this module?" with the REAL module as target
        //    (its metadata is named "log record"): answer with the log-crate directives
        if m.name() == "log record" { return self.from_log.would_enable(m.target(), m.level()); }
        // 2) the event itself then arrives with the target "log": let everything the log directives could allow through
        //    here, the exact decision is made per event in event_enabled
        if m.target() == "log" { return *m.level() <= self.log_max; }
        self.normal.would_enable(m.target(), m.level())
    }
    fn event_enabled(&self, e: &Event<'_>, _: &Context<'_, S>) -> bool {
        if e.metadata().target() != "log" { return true; }
        let mut v = LogTarget(None);
        e.record(&mut v);
        match v.0 { Some(t) => self.from_log.would_enable(&t, e.metadata().level()), None => self.from_log.would_enable("log", e.metadata().level()) }
    }
    fn max_level_hint(&self) -> Option<LevelFilter> { Some(self.max) }
}

/// what an event says to people, and what it says anyway
#[derive(Default)]
struct Said { easy: Option<String>, icon: Option<String>, message: String }
impl Said {
    fn put(&mut self, name: &str, v: String) {
        match name { "easy" => self.easy = Some(v), "icon" => self.icon = Some(v), "message" => self.message = v, _ => {} }
    }
}
impl Visit for Said {
    fn record_str(&mut self, f: &Field, v: &str) { self.put(f.name(), v.to_string()); }
    fn record_debug(&mut self, f: &Field, v: &dyn std::fmt::Debug) { if matches!(f.name(), "easy" | "icon" | "message") { self.put(f.name(), format!("{v:?}")); } }
}

/// Titles come from strangers: no line breaks, no colour codes, nothing that turns the direction of the text.
fn clean(s: &str) -> String {
    s.chars().map(|c| if c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{2028}' | '\u{2029}') { ' ' } else { c }).collect()
}

/// the time of day where the server is (TZ)
#[cfg(unix)]
fn clock() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as libc::time_t;
    let mut t: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&now, &mut t) }.is_null() { return "--:--:--".into(); }
    format!("{:02}:{:02}:{:02}", t.tm_hour, t.tm_min, t.tm_sec)
}
#[cfg(not(unix))]
fn clock() -> String {
    let s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) % 86_400;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// one line of the easy log
pub fn line(icon: &str, text: &str) -> String { format!("{}  {icon} {text}", clock()) }

struct Easy;
impl<S, N> FormatEvent<S, N> for Easy where S: Subscriber + for<'a> LookupSpan<'a>, N: for<'a> FormatFields<'a> + 'static {
    fn format_event(&self, _: &FmtContext<'_, S, N>, mut w: Writer<'_>, e: &Event<'_>) -> std::fmt::Result {
        let mut said = Said::default();
        e.record(&mut said);
        let text = said.easy.unwrap_or(said.message);
        if text.is_empty() { return Ok(()); }
        let (icon, colour) = match *e.metadata().level() { Level::ERROR => ("❌", "31"), Level::WARN => ("🟡", "33"), Level::INFO => ("🔹", ""), _ => ("▫️", "2") };
        let l = line(said.icon.as_deref().unwrap_or(icon), &clean(&text));
        if w.has_ansi_escapes() && !colour.is_empty() { writeln!(w, "\x1b[{colour}m{l}\x1b[0m") } else { writeln!(w, "{l}") }
    }
}

fn layer_for(s: &Settings, writer: BoxMakeWriter, ansi: bool) -> Box<dyn Layer<Registry> + Send + Sync> {
    if s.format == Format::Easy { return Box::new(fmt::layer().with_writer(writer).with_ansi(ansi).event_format(Easy).with_filter(AwFilter::new(s))); }
    // the texts for people stay out of the technical line
    let fields = debug_fn(|w, f, v| match f.name() {
        "message" => write!(w, "{v:?}"),
        "easy" | "icon" => Ok(()),
        n if n.starts_with("log.") => Ok(()),
        n => write!(w, " {n}={v:?}"),
    });
    let base = fmt::layer().fmt_fields(fields).with_writer(writer).with_ansi(ansi)
        .with_target(true).with_thread_names(s.threads).with_file(s.location).with_line_number(s.location);
    let l: Box<dyn Layer<Registry> + Send + Sync> = match s.format {
        Format::Easy | Format::Full => Box::new(base),
        Format::Compact => Box::new(base.compact()),
        Format::Pretty => Box::new(base.pretty()),
    };
    Box::new(l.with_filter(AwFilter::new(s)))
}

/// Builds the layers (stdout, plus the file when AW_LOG_FILE is set) and installs them as the global logger.
/// `stdout` is replaceable for tests.
pub fn install(s: &Settings, stdout: Option<BoxMakeWriter>) -> Result<(), String> {
    let mut layers: Vec<Box<dyn Layer<Registry> + Send + Sync>> =
        vec![layer_for(s, stdout.unwrap_or_else(|| BoxMakeWriter::new(std::io::stdout)), s.ansi)];
    let mut file_err = None;
    if let Some(path) = &s.file {
        match std::fs::OpenOptions::new().create(true).append(true).open(path) {
            Ok(f) => layers.push(layer_for(s, BoxMakeWriter::new(Mutex::new(f)), false)),
            Err(e) => file_err = Some(format!("AW_LOG_FILE={path:?} cannot be opened ({e}): logging to the console only")),
        }
    }
    tracing_subscriber::registry().with(layers).try_init().map_err(|e| e.to_string())?;
    if let Some(e) = file_err { tracing::warn!(easy = %say!(en: "The log file cannot be opened: {e}", th: "เปิดไฟล์ log ไม่ได้: {e}", es: "No se puede abrir el archivo de log: {e}"), "{e}"); }
    Ok(())
}

/// A panic message is worth nothing if it only goes to stderr: put it in the log (and the log file) with its place and thread.
fn install_panic_hook(verbose: bool) {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let th = std::thread::current();
        let place = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_else(|| "?".into());
        let msg = info.payload().downcast_ref::<&str>().map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned()).unwrap_or_else(|| "(no message)".into());
        let bt = if verbose { std::backtrace::Backtrace::force_capture() } else { std::backtrace::Backtrace::capture() };
        let easy = say!(en: "Something broke inside the server ({place}): {msg}. Please send this line to the developers", th: "เกิดข้อผิดพลาดภายในเซิร์ฟเวอร์ ({place}): {msg} กรุณาส่งบรรทัดนี้ให้ผู้พัฒนา", es: "Algo falló dentro del servidor ({place}): {msg}. Envía esta línea a los desarrolladores");
        if bt.status() == std::backtrace::BacktraceStatus::Captured {
            tracing::error!(easy = %easy, "PANIC in thread {:?} at {place}: {msg}\n{bt}", th.name().unwrap_or("?"));
        } else {
            tracing::error!(easy = %easy, "PANIC in thread {:?} at {place}: {msg} (AW_LOG_VERBOSE=1 adds a backtrace)", th.name().unwrap_or("?"));
        }
        prev(info);
    }));
}

static EASY: AtomicBool = AtomicBool::new(false);
/// the log is the easy one: the start-up report follows it
pub fn easy() -> bool { EASY.load(Relaxed) }

/// Call once, first thing in `main`.
pub fn init() {
    let env: HashMap<String, String> = std::env::vars().collect();
    let (s, warnings) = Settings::from_env(&|k| env.get(k).cloned(), std::io::stdout().is_terminal());
    if let Err(e) = install(&s, None) { eprintln!("logging: could not start the logger: {e}"); return; }
    EASY.store(s.format == Format::Easy, Relaxed);
    install_panic_hook(s.verbose > 0);
    tracing::info!(easy = "", "logging: {}", s.describe());
    for w in warnings { tracing::warn!(easy = %say!(en: "A log setting is wrong and was ignored: {w}", th: "ตั้งค่า log ไม่ถูกต้อง ระบบข้ามค่านี้ไป: {w}", es: "Un ajuste del log no es válido y se ignoró: {w}"), "logging: {w}"); }
    if s.verbose > 0 {
        tracing::info!(easy = "", "VERBOSE LOGGING IS ON (AW_LOG_VERBOSE={}): expect a lot of output. Secrets are still never printed. Switch off with AW_LOG_VERBOSE=0", s.verbose);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn settings(pairs: &[(&str, &str)]) -> (Settings, Vec<String>) {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Settings::from_env(&|k| m.get(k).cloned(), false)
    }

    #[derive(Clone, Default)]
    struct Cap(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Cap {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> { self.0.lock().unwrap().extend_from_slice(b); Ok(b.len()) }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }

    /// runs `f` with a logger built from `s` and returns what it printed
    fn captured(s: &Settings, f: impl FnOnce()) -> String {
        let cap = Cap::default();
        let c2 = cap.clone();
        let layer = layer_for(s, BoxMakeWriter::new(move || c2.clone()), false);
        tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), f);
        let out = String::from_utf8(cap.0.lock().unwrap().clone()).unwrap();
        out
    }

    fn emit() {
        tracing::info!(target: "aw_engine::producer", "ours-info");
        tracing::debug!(target: "aw_engine::producer", "ours-debug");
        tracing::trace!(target: "aw_voice::connection", "ours-trace");
        tracing::info!(target: "hyper::proto", "dep-info");
        tracing::debug!(target: "hyper::proto", "dep-debug");
    }

    #[test]
    fn level_ordering_is_what_the_filter_assumes() {
        assert!(Level::DEBUG <= LevelFilter::TRACE);
        assert!(!(Level::TRACE <= LevelFilter::INFO));
        assert!(LevelFilter::TRACE > LevelFilter::INFO && LevelFilter::INFO > LevelFilter::OFF);
    }

    #[test]
    fn full_is_the_technical_log() {
        let (s, w) = settings(&[("AW_LOG_FORMAT", "full")]);
        assert!(w.is_empty());
        assert_eq!((s.verbose, s.ours, s.deps, s.logcrate), (0, LevelFilter::INFO, LevelFilter::INFO, LevelFilter::INFO));
        assert!(!s.location && !s.threads && !s.ansi && s.file.is_none());
        let out = captured(&s, emit);
        assert!(out.contains("ours-info") && out.contains("dep-info"));
        assert!(!out.contains("ours-debug") && !out.contains("ours-trace") && !out.contains("dep-debug"), "{out}");
    }

    #[test]
    fn verbose_1_traces_our_crates_but_not_the_libraries() {
        let (s, w) = settings(&[("AW_LOG_VERBOSE", "1")]);
        assert!(w.is_empty());
        assert_eq!((s.ours, s.deps, s.logcrate), (LevelFilter::TRACE, LevelFilter::INFO, LevelFilter::DEBUG));
        assert!(s.location && s.threads);
        let out = captured(&s, emit);
        assert!(out.contains("ours-debug") && out.contains("ours-trace") && out.contains("dep-info"));
        assert!(!out.contains("dep-debug"), "{out}");
    }

    #[test]
    fn probe_scan_noise_is_hidden_at_verbose_1_but_can_be_brought_back() {
        let emit_probe = || {
            tracing::debug!(target: "symphonia_core::probe", "scanning-noise");
            tracing::error!(target: "symphonia_core::probe", "probe reach EOF");
        };
        let (s, _) = settings(&[("AW_LOG_VERBOSE", "1")]);
        let out = captured(&s, emit_probe);
        assert!(!out.contains("scanning-noise") && out.contains("probe reach EOF"), "{out}");
        let (s, _) = settings(&[("AW_LOG_VERBOSE", "1"), ("AW_LOG_FILTER", "symphonia_core::probe=debug")]);
        assert!(captured(&s, emit_probe).contains("scanning-noise"));
        let (s, _) = settings(&[("AW_LOG_VERBOSE", "2")]);
        assert!(captured(&s, emit_probe).contains("scanning-noise"));
    }

    #[test]
    fn verbose_2_opens_the_libraries_too() {
        let (s, _) = settings(&[("AW_LOG_VERBOSE", "max")]);
        let out = captured(&s, emit);
        assert!(out.contains("dep-debug") && out.contains("ours-trace"));
    }

    #[test]
    fn verbose_off_words_mean_off() {
        for v in ["0", "off", "false", ""] { assert_eq!(settings(&[("AW_LOG_VERBOSE", v)]).0.verbose, 0, "{v}"); }
    }

    #[test]
    fn explicit_levels_beat_the_preset() {
        let (s, _) = settings(&[("AW_LOG_VERBOSE", "1"), ("AW_LOG_LEVEL", "warn"), ("AW_LOG_DEPS", "error")]);
        assert_eq!((s.ours, s.deps, s.logcrate), (LevelFilter::WARN, LevelFilter::ERROR, LevelFilter::ERROR));
        let out = captured(&s, emit);
        assert!(!out.contains("ours-info") && !out.contains("dep-info"), "{out}");
    }

    #[test]
    fn custom_filter_wins_for_its_modules() {
        let (s, w) = settings(&[("AW_LOG_FILTER", "aw_engine::producer=error,hyper=trace")]);
        assert!(w.is_empty() && s.format == Format::Full);
        let out = captured(&s, emit);
        assert!(!out.contains("ours-info"), "{out}");          // producer silenced
        assert!(out.contains("dep-debug"));                    // hyper opened
    }

    #[test]
    fn rust_log_is_still_understood_and_aw_log_filter_wins_over_it() {
        let (s, _) = settings(&[("RUST_LOG", "debug")]);
        assert!(captured(&s, emit).contains("dep-debug"));
        let (s, _) = settings(&[("RUST_LOG", "debug"), ("AW_LOG_FILTER", "warn")]);
        assert!(!captured(&s, emit).contains("dep-info"));
    }

    #[test]
    fn bad_values_are_reported_and_ignored() {
        let (s, w) = settings(&[("AW_LOG_LEVEL", "loud"), ("AW_LOG_FORMAT", "xml"), ("AW_LOG_FILTER", "a=nonsense")]);
        assert_eq!(w.len(), 3, "{w:?}");
        assert_eq!((s.ours, s.format), (LevelFilter::INFO, Format::Easy));
        assert!(s.custom.is_none());
    }

    #[test]
    fn switches() {
        let (s, _) = settings(&[("AW_LOG_VERBOSE", "1"), ("AW_LOG_THREADS", "0"), ("AW_LOG_COLOR", "1"), ("AW_LOG_FORMAT", "Compact"), ("AW_LOG_FILE", " /tmp/x.log ")]);
        assert!(!s.threads && s.location && s.ansi);
        assert_eq!(s.format, Format::Compact);
        assert_eq!(s.file.as_deref(), Some("/tmp/x.log"));
    }

    #[test]
    fn every_format_builds_a_layer() {
        for f in [Format::Easy, Format::Full, Format::Compact, Format::Pretty] {
            let (mut s, _) = settings(&[]);
            s.format = f;
            let _ = layer_for(&s, BoxMakeWriter::new(std::io::sink), false);
        }
    }

    #[test]
    fn the_easy_log_is_for_people() {
        let events = || {
            tracing::info!(icon = "🎵", easy = %format!("Room 1: playing {}", "\"a\nb\x1b[31m\u{202e}c\""), "guild 1: playing");
            tracing::warn!(easy = "", "the same again, for developers");
            tracing::warn!(easy = "stutters", "voice[1] underrun");
            tracing::warn!("nobody wrote a text for this");
            tracing::warn!(target: "symphonia_bundle_mp3::layer3", "invalid main_data_begin");
            tracing::error!(target: "symphonia_core::probe", "probe reach EOF");
            tracing::info!(target: "hyper::proto", "dep-info");
            tracing::error!(target: "hyper::proto", "dep-error");
        };
        for env in [&[][..], &[("RUST_LOG", "info")], &[("AW_LOG_FORMAT", "easy"), ("RUST_LOG", "warn,aw_server=info")]] {
            let (s, w) = settings(env);
            assert!(w.is_empty() && s.format == Format::Easy);
            let out = captured(&s, events);
            let lines: Vec<&str> = out.lines().map(|l| l.split_once("  ").unwrap().1).collect();
            assert_eq!(lines, ["🎵 Room 1: playing \"a b [31m c\"", "🟡 stutters", "🟡 nobody wrote a text for this", "❌ dep-error"], "{env:?}");
            assert!(out.lines().all(|l| l.as_bytes()[2] == b':' && l.as_bytes()[5] == b':'), "{out}");
        }
        // the technical log says what it always said
        let out = captured(&settings(&[("AW_LOG_FORMAT", "full")]).0, events);
        assert!(out.contains("guild 1: playing\n") && out.contains("the same again") && out.contains("invalid main_data_begin") && !out.contains("stutters") && !out.contains("🎵"), "{out}");
    }

    #[test]
    fn what_happens_to_a_player_is_one_line_each() {
        use serde_json::json;
        let ev = |kind: &str, more: serde_json::Value| {
            let mut v = json!({"op": "event", "type": kind, "guildId": "1579840363227779105", "track": {"info": {"title": "Into You", "author": "Altare", "length": 277_000}}});
            v.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            crate::eventlog::log(&v);
        };
        let out = captured(&settings(&[]).0, || {
            ev("TrackStartEvent", json!({}));
            ev("TrackEndEvent", json!({"reason": "finished"}));
            ev("TrackExceptionEvent", json!({"exception": {"message": "no playable SoundCloud match found for \"x\" (also tried Audius)"}}));
            ev("TrackEndEvent", json!({"reason": "loadFailed"}));
            ev("TrackStuckEvent", json!({"thresholdMs": 10_000}));
            ev("QueueEndEvent", json!({}));
        });
        // the language is that of the computer the tests run on
        let icons: Vec<&str> = out.lines().map(|l| l.split_whitespace().nth(1).unwrap()).collect();
        assert_eq!(icons, ["🎵", "❌", "🟡", "🏁"], "{out}");
        assert!(out.lines().all(|l| l.contains("9105")) && out.contains("\"Into You\" - Altare (4:37)") && !out.contains("SoundCloud"), "{out}");
    }

    #[test]
    fn who_asks_for_details_gets_the_technical_log() {
        for env in [("AW_LOG_VERBOSE", "1"), ("AW_LOG_LEVEL", "debug"), ("RUST_LOG", "aw_voice=trace"), ("RUST_LOG", "debug")] { assert_eq!(settings(&[env]).0.format, Format::Full, "{env:?}"); }
        assert_eq!(settings(&[("AW_LOG_VERBOSE", "1"), ("AW_LOG_FORMAT", "easy")]).0.format, Format::Easy);
        assert!(settings(&[("AW_LOG_LANG", "xx")]).1[0].contains("AW_LOG_LANG"));
    }

    /// `say!` asks for every language; this asks for `say!`
    #[test]
    fn every_message_has_a_text_for_people() {
        fn walk(d: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(d).unwrap().flatten() { let p = e.path(); if p.is_dir() { walk(&p, out) } else if p.extension().is_some_and(|x| x == "rs") { out.push(p) } }
        }
        let (mut files, mut missing, mut n) = (Vec::new(), Vec::new(), 0);
        for c in ["aw-engine", "aw-voice", "aw-server"] { walk(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(c).join("src"), &mut files); }
        for f in &files {
            let text = std::fs::read_to_string(f).unwrap();
            let code = text.split("#[cfg(test)]\nmod ").next().unwrap();
            for call in ["info", "warn", "error"].map(|l| format!("tracing::{l}!(")) {
                for (i, _) in code.match_indices(&call) {
                    n += 1;
                    let args = code[i + call.len()..].trim_start();
                    let args = args.strip_prefix("icon = ").and_then(|a| a.split_once(", ")).map_or(args, |(_, a)| a);
                    if !args.starts_with("easy = ") { missing.push(format!("{}:{}", f.display(), code[..i].lines().count())); }
                }
            }
        }
        assert!(n > 60, "only {n} messages were found");
        assert!(missing.is_empty(), "without `easy`: {missing:#?}");
    }
}
