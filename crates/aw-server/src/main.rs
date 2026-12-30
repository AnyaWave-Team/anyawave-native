//! Lavalink v4-compatible server.
//!   GET    /v4/websocket                      (Authorization, User-Id, Client-Name)
//!   PATCH  /v4/sessions/{sid}/players/{gid}   {track{encoded|identifier}, position, volume, paused, filters, voice{...},
//!                                              crossfade{durationMs, mode}, nextTrack{encoded}|null}   (last two are AnyaWave extras)
//!   GET    /v4/sessions/{sid}/players[/{gid}] DELETE /v4/sessions/{sid}/players/{gid}
//!   PATCH  /v4/sessions/{sid}                                  {resuming, timeout}  (reconnect with header Session-Id)
//!   GET    /v4/loadtracks?identifier=                          POST /v4/loadtracks ["id",...] (AnyaWave extra)
//!   GET    /v4/decodetrack?encodedTrack=                       POST /v4/decodetracks ["enc",...]
//!   GET    /v4/routeplanner/status   POST /v4/routeplanner/free/{address,all}
//!   GET    /v4/info  /v4/stats  /version      GET /debug/probe?url=&secs=
use aw_engine::say;
use axum::{
    extract::{ws::{Message, WebSocket, WebSocketUpgrade}, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, patch},
    Json, Router,
};
use axum::body::{Body, Bytes};
use aw_engine::hifi::{self, Fmt, Opts, Tier};
use aw_engine::{
    dsp::FilterChain,
    producer::{self, packet_ring, run, Control, Input},
    scheduler::{spawn_shard, Tickable},
};
use aw_voice::{
    connection::{connect, VoiceHandle, VoiceParams},
    sender::{Active, PlayerSlot, VoiceEvent},
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed}, mpsc::Sender, Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

mod antutu;
mod api;
mod loader;
mod queue;
mod v5;
mod auth;
mod authguard;
mod bootlog;
mod codec;
mod eventlog;
mod filters;
mod hifilink;
mod hifiout;
mod logging;
mod plugins;
mod serve;
mod xfade;
#[cfg(test)]
mod playtests;

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Defaults that cost much memory and gave no measurable speed:
/// * With transparent huge pages set to "always" (Debian's default) the kernel backs the small heap of every thread
///   with 2 MB pages: a room took 5-7 MB instead of about 1. Children (ffmpeg, yt-dlp) inherit the setting.
/// * glibc keeps separate free memory for up to 8 threads per core, and here threads come and go with every song. Two such
///   heaps are enough: 30 rooms took 28 to 37 MB at most, and 36 to 54 MB with mimalloc, which was used before, at the same CPU time.
///   Memory goes back in pieces of 1 MB: with less the system has to hand out the same pages again and again.
///   MALLOC_ARENA_MAX, MALLOC_TRIM_THRESHOLD_ and MALLOC_MMAP_THRESHOLD_ still override this.
/// * mimalloc (systems without glibc) gives freed memory back after a second, and only if it is called again then. After
///   a burst (a playlist whose audio is looked up) nobody calls, and the memory stayed. 10 ms costs less CPU time than 0
///   and returns nearly as much. MIMALLOC_PURGE_DELAY still overrides this.
fn use_little_memory() {
    #[cfg(target_os = "linux")]
    unsafe { libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0); }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    for (name, option, value) in [("MALLOC_ARENA_MAX", libc::M_ARENA_MAX, 2), ("MALLOC_TRIM_THRESHOLD_", libc::M_TRIM_THRESHOLD, 1 << 20),
                                  ("MALLOC_MMAP_THRESHOLD_", libc::M_MMAP_THRESHOLD, 1 << 20)] {
        // SAFETY: called before any other thread is started
        if std::env::var_os(name).is_none() { unsafe { libc::mallopt(option, value); } }
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    mimalloc_gives_back_soon();
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn mimalloc_gives_back_soon() {
    extern "C" {
        fn mi_option_get(option: i32) -> std::ffi::c_long;
        fn mi_option_set(option: i32, value: std::ffi::c_long);
    }
    const PURGE_DELAY: i32 = 15;   // mi_option_purge_delay
    // the known default also proves that the number still means this option
    unsafe { if mi_option_get(PURGE_DELAY) == 1000 { mi_option_set(PURGE_DELAY, 10); } }
}

/// Once a minute songs that are not needed any more go. And glibc gives back only what is free at the end of a heap: the
/// pages in between go back too.
async fn give_memory_back() {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        aw_engine::songs::forget_old();
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        // SAFETY: may be called at any time, from any thread
        unsafe { libc::malloc_trim(0); }
    }
}

/// Lavalink protocol level this server speaks (REST + WebSocket v4, voice with DAVE).
/// Shown by /version and /v4/info so clients do not warn about "older than 4.2.0".
const API_VERSION: &str = "4.2.2";
/// Lavalink default: a playing track that does not advance for this long is "stuck"
const STUCK_MS: u64 = 10_000;

// ------------------------------------------------------------------ state
struct Shards { tx: Vec<Sender<Box<dyn Tickable>>>, next: AtomicUsize }
impl Shards {
    fn pick(&self) -> Sender<Box<dyn Tickable>> { self.tx[self.next.fetch_add(1, Relaxed) % self.tx.len()].clone() }
}

struct App {
    auth: auth::Auth,
    hifi_max: usize,                            // AW_HIFI_MAX (default 2): concurrent /hifi/stream encodes
    hifi_slots: Arc<tokio::sync::Semaphore>,
    hifi_wanted: Arc<hifiout::Wanted>,
    hifi_links: hifilink::Links,
    hifi_url_key: bool,                         // AW_HIFI_URL_KEY: /hifi/stream takes the password as ?key= too
    max_players: usize,                         // AW_MAX_PLAYERS (0 = no limit)
    shards: Shards,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    started: Instant,
}

struct Session {
    #[allow(dead_code)]
    id: String,
    user_id: u64,
    events: UnboundedSender<String>,
    /// taken by the connected socket; put back on disconnect so events queue up for a resume
    inbox: Mutex<Option<UnboundedReceiver<String>>>,
    resume: Mutex<(bool, u64)>,   // (resuming, timeout seconds)
    generation: AtomicUsize,      // bumps on every (re)connect; cancels a pending expiry
    /// gid -> (sent, nulled, deficit) at the previous stats message
    frames: Mutex<HashMap<String, (u64, u64, u64)>>,
    players: Mutex<HashMap<String, Player>>,
}

struct Player {
    gid: u64,
    voice: Option<VoiceHandle>,
    voice_info: Option<Value>,
    slot: Arc<PlayerSlot>,
    chain: Arc<Mutex<FilterChain>>,
    ctl: Option<Arc<Control>>,
    track: Option<Value>,
    volume: u32,
    paused: bool,
    filters: Value,
    vtx: UnboundedSender<VoiceEvent>,
    // crossfade
    next: Option<queue::Next>,       // what follows (sent to the producer via Control::set_next)
    incoming: Option<queue::Next>,   // the producer is already fading into this one, whatever `next` became since
    then: Option<queue::Next>,       // the client's nextTrack while `next` is a track that it asked for right now
    track_no: u32,               // which of the tracks its producer has played `track` is (Control::track_seq)
    xfade_ms: u32,               // 0 = off
    xfade_smart: bool,
    end_time: Option<u64>,        // Lavalink endTime (ms)
    queue: queue::Queue,
    /// v5 sleep timer
    sleep: Option<v5::Sleep>,
    // TrackStuckEvent detection
    last_pos: u64,
    last_move: Instant,
    stuck_sent: bool,
}

fn now_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0) }
fn emit(s: &Session, v: Value) {
    eventlog::log(&v);
    plugins::publish_event(&v);   // remote plugins that asked for this event (never blocks)
    let _ = s.events.send(v.to_string());
}
fn presented(h: &HeaderMap) -> &str { h.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("") }
fn authed(app: &App, h: &HeaderMap) -> bool { app.auth.check(presented(h)) }
/// too many wait for the first login: neither right nor wrong, and not counted by the wrong-password lock
fn login_busy() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, [("Retry-After", "2")], Json(json!({"error": "too many logins at once, try again in a moment"}))).into_response()
}
fn unauthorized() -> (StatusCode, Json<Value>) { (StatusCode::UNAUTHORIZED, Json(json!({"error":"Unauthorized"}))) }

fn main() {
    use_little_memory();
    // before any other thread is started
    let core = aw_engine::cpushare::stay_on_one_core();
    let mut b = tokio::runtime::Builder::new_multi_thread();
    // one for each core of the machine is of no use on a single one
    if core.is_some() { b.worker_threads(2); }
    b.enable_all().build().expect("the async runtime cannot start").block_on(serve(core));
}

async fn serve(core: Option<String>) {
    // `aw-server --make-hash` (password on stdin) prints the value for AW_PASSWORD_HASH and exits.
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--make-hash") {
        match auth::make_hash_from_stdin() {
            Ok(h) => println!("{h}"),
            Err(e) => { eprintln!("{e}"); std::process::exit(1); }
        }
        return;
    }
    if args.iter().any(|a| a == "--make-digest") {
        eprintln!("--make-digest was replaced by --make-hash (Argon2id). Use: printf '%s' 'PASSWORD' | aw-server --make-hash   (optional: AW_PEPPER=... in front)");
        std::process::exit(1);
    }
    logging::init();
    bootlog::banner();

    // Setup helper for hosts without a shell (e.g. a phone + Render free plan):
    // set AW_SETUP_PASSWORD (and AW_PEPPER if you use one), deploy, copy the printed hash into
    // AW_PASSWORD_HASH, then DELETE AW_SETUP_PASSWORD. The server does not start in this mode.
    // (Even easier: set nothing, and the server makes a password for you on start - see auth.rs.)
    if let Ok(pw) = std::env::var("AW_SETUP_PASSWORD") {
        match auth::make_hash_for(&pw) {
            Ok(h) if logging::easy() => {
                println!("{}", logging::line("✅", &say!(en: "Your password hash is ready. Put this whole line in AW_PASSWORD_HASH:", th: "สร้างแฮชรหัสผ่านแล้ว นำทั้งบรรทัดนี้ไปใส่ใน AW_PASSWORD_HASH:", es: "Tu hash está listo. Pon esta línea completa en AW_PASSWORD_HASH:")));
                println!("\n{h}\n");
                println!("{}", logging::line("🔧", &say!(en: "Then delete AW_SETUP_PASSWORD and start again. The server does not start while it is set", th: "จากนั้นลบ AW_SETUP_PASSWORD แล้วเปิดใหม่ เซิร์ฟเวอร์จะไม่เริ่มทำงานถ้ายังตั้งค่านี้อยู่", es: "Después borra AW_SETUP_PASSWORD y reinicia. El servidor no arranca mientras esté puesta")));
            }
            Ok(h) => {
                println!(" [ OK ] Setup mode: hash created. Put the line below in AW_PASSWORD_HASH (the whole line, starting with $argon2id$):");
                println!();
                println!("{h}");
                println!();
                println!(" NEXT: 1) set AW_PASSWORD_HASH to the line above  2) DELETE AW_SETUP_PASSWORD  3) redeploy.");
                println!(" The server does not start while AW_SETUP_PASSWORD is set.");
            }
            Err(e) => bootlog::fatal("Setup (AW_SETUP_PASSWORD)", &e, "use a password of at least 20 characters (and AW_PEPPER of 16+ characters, or unset).",
                &say!(en: "AW_SETUP_PASSWORD cannot be used ({e})", th: "ใช้ AW_SETUP_PASSWORD ไม่ได้ ({e})", es: "AW_SETUP_PASSWORD no sirve ({e})"),
                &say!(en: "use a password of 20 characters or more", th: "ใช้รหัสผ่าน 20 ตัวอักษรขึ้นไป", es: "usa una contraseña de 20 caracteres o más")),
        }
        std::process::exit(0);
    }

    // 1) AW_PASSWORD_HASH (AW_PEPPER is optional). Not set = a password is made and printed once.
    //    Every problem is printed before giving up.
    let auth = auth::from_env_checked();

    // 2) Optional settings
    let hifi_max: usize = match std::env::var("AW_HIFI_MAX") {
        Err(_) => { bootlog::ok("Hi-fi stream limit (AW_HIFI_MAX)", "not set, using default: 2 at once"); 2 }
        Ok(v) => match v.trim().parse::<usize>() {
            Ok(n) if n > 0 => { bootlog::ok("Hi-fi stream limit (AW_HIFI_MAX)", &format!("{n} at once")); n }
            _ => { bootlog::warn("Hi-fi stream limit (AW_HIFI_MAX)", &format!("invalid value '{v}', using default: 2 at once"), &bootlog::bad_value("AW_HIFI_MAX", &v)); 2 }
        },
    };
    let hifi_url_key = std::env::var("AW_HIFI_URL_KEY").is_ok_and(|v| aw_engine::cpushare::is_on(&v));
    if hifi_url_key {
        bootlog::warn("Password in hi-fi links (AW_HIFI_URL_KEY)", "on: /hifi/stream takes ?key=<password>, which proxies and browsers write down; /hifi/link makes links without it",
            &say!(en: "Hi-fi links may carry the password (AW_HIFI_URL_KEY), others can read it in logs", th: "ลิงก์ hi-fi ใส่รหัสผ่านได้ (AW_HIFI_URL_KEY) คนอื่นอาจเห็นรหัสในล็อก", es: "Los enlaces hi-fi pueden llevar la contraseña (AW_HIFI_URL_KEY), otros pueden leerla en los registros"));
    }
    let max_players: usize = match std::env::var("AW_MAX_PLAYERS") {
        Err(_) => { bootlog::ok("Player limit (AW_MAX_PLAYERS)", "not set, no limit"); 0 }
        Ok(v) => match v.trim().parse::<usize>() {
            Ok(0) => { bootlog::ok("Player limit (AW_MAX_PLAYERS)", "0 = no limit"); 0 }
            Ok(n) => { bootlog::ok("Player limit (AW_MAX_PLAYERS)", &format!("{n} players at most")); n }
            Err(_) => { bootlog::warn("Player limit (AW_MAX_PLAYERS)", &format!("invalid value '{v}', using no limit"), &bootlog::bad_value("AW_MAX_PLAYERS", &v)); 0 }
        },
    };
    let port = std::env::var("PORT").unwrap_or("2333".into());
    let addr = format!("0.0.0.0:{port}");
    bootlog::ok("Wrong-password lock", &authguard::describe());

    // 3) Missing/invalid secret => stop here. No audio threads and no network port are opened.
    bootlog::abort_if_failed();
    let Some(auth) = auth else { std::process::exit(1) };

    bootlog::ok("CPU share (AW_CPU_LIMIT)", &aw_engine::cpushare::describe());
    if aw_engine::cpushare::light() {
        let kbps = aw_engine::producer::cfg().bitrate / 1000;
        bootlog::ok_say("Light mode (AW_LIGHT)", &format!("on: {kbps} kbit/s with the least work (AW_QUALITY is not used), one core, fewer searches ahead"),
            &say!(en: "Light mode is on: {kbps} kbit/s to Discord, as little CPU as possible", th: "เปิดโหมดเบา: ส่งเข้า Discord {kbps} kbps ใช้ CPU น้อยที่สุด", es: "Modo ligero activado: {kbps} kbit/s a Discord, con la menor CPU posible"));
    }
    if aw_engine::cpushare::max() {
        let c = aw_engine::producer::cfg();
        let kbps = c.bitrate / 1000;
        bootlog::ok_say("Max mode (AW_MAX)", &format!("on: {kbps} kbit/s at complexity {}, lossless originals, no peak is cut off, whole songs in memory (AW_QUALITY and AW_SONG_CACHE_MB are not used)", c.complexity),
            &say!(en: "Max mode is on: the best sound there is, {kbps} kbit/s to Discord. It takes more CPU, memory and traffic", th: "เปิดโหมด max: เสียงดีที่สุดเท่าที่ทำได้ ส่งเข้า Discord {kbps} kbps ใช้ CPU แรม และเน็ตมากขึ้น", es: "Modo max activado: el mejor sonido posible, {kbps} kbit/s a Discord. Usa más CPU, memoria y tráfico"));
    } else if aw_engine::cpushare::max_wanted() {
        let light = aw_engine::cpushare::light();
        bootlog::warn("Max mode (AW_MAX)", if light { "not used: the light mode is on (AW_LIGHT)" } else { "not used: this host has less than half a core" },
            &if light { say!(en: "Max mode stays off because light mode is on: choose one of them", th: "ไม่ได้เปิดโหมด max เพราะเปิดโหมดเบาอยู่ เลือกได้อย่างเดียว", es: "El modo max queda apagado porque el modo ligero está activado: elige uno") }
             else { say!(en: "Max mode stays off: this host has too little CPU for it", th: "ไม่ได้เปิดโหมด max เพราะเครื่องนี้มี CPU น้อยเกินไป", es: "El modo max queda apagado: este servidor tiene muy poca CPU") });
    }
    if let Some(c) = &core { bootlog::ok("All threads on one core (AW_ONE_CORE)", c); }
    let stop = Arc::new(AtomicBool::new(false));
    let n = if aw_engine::cpushare::thrifty() { 1 } else { std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 4) };
    bootlog::ok("Audio shards", &format!("{n} thread(s)"));
    {
        let (fine, text) = aw_engine::framemode::describe();
        if fine { bootlog::ok("Voice frame mode (AW_FRAME_MS)", &text); } else { bootlog::warn("Voice frame mode (AW_FRAME_MS)", &text, &say!(en: "A setting of the sound packets has a problem: {text}", th: "การตั้งค่าแพ็กเก็ตเสียงมีปัญหา: {text}", es: "Un ajuste de los paquetes de audio tiene un problema: {text}")); }
    }
    let shards = Shards { tx: (0..n).map(|i| spawn_shard(&format!("aw-shard-{i}"), stop.clone()).tx).collect(), next: AtomicUsize::new(0) };
    plugins::init();
    let app = Arc::new(App {
        auth,
        hifi_max,
        hifi_slots: Arc::new(tokio::sync::Semaphore::new(hifi_max)),
        hifi_wanted: Arc::default(),
        hifi_links: hifilink::Links::new(),
        hifi_url_key,
        max_players,
        shards, sessions: Mutex::new(HashMap::new()), started: Instant::now(),
    });
    let app_for_shutdown = app.clone();
    let r = Router::new()
        .route("/version", get(|| async { format!("{API_VERSION}-anyawave") }))
        .route("/health", get(|| async { "ok" }))   // no login, no details: for Render health checks / uptime monitors
        // the password first, for all of them: before anything that was sent along is read
        .merge(Router::new()
            .route("/v4/info", get(info))
            .route("/v4/stats", get(stats))
            .route("/v4/loadtracks", get(load_tracks).post(api::load_batch))
            .route("/v4/decodetrack", get(decode_track))
            .route("/v4/decodetracks", axum::routing::post(api::decode_tracks))
            .route("/v4/routeplanner/status", get(api::routeplanner_status))
            .route("/v4/routeplanner/free/address", axum::routing::post(api::routeplanner_free))
            .route("/v4/routeplanner/free/all", axum::routing::post(api::routeplanner_free))
            .route("/metrics", get(metrics))
            .route("/v4/filters", get(|| async { Json(filters::schema()) }))
            .route("/v4/websocket", get(ws))
            .route("/v4/plugins/:name/*rest", axum::routing::any(plugin_proxy))   // custom REST of remote plugins (docs/plugin-protocol.md)
            .route("/v4/sessions/:sid", patch(patch_session))
            .route("/v4/sessions/:sid/players", get(list_players))
            .route("/v4/sessions/:sid/players/:gid", get(get_player).patch(update_player).delete(delete_player))
            .route("/v4/sessions/:sid/players/:gid/queue", get(queue::get).post(queue::add).patch(queue::patch).delete(queue::clear))
            .route("/v4/sessions/:sid/players/:gid/queue/:item", axum::routing::delete(queue_remove).post(queue::action))
            .route("/hifi/tiers", get(hifi_tiers))
            .route("/hifi/link", get(hifi_link))
            .merge(diagnostics())
            .route_layer(axum::middleware::from_fn_with_state(app.clone(), require_auth)))
        .route("/hifi/stream", get(hifi_stream))   // or with a signed link: see may_stream
        .merge(v5::router(app.clone()))
        .with_state(app.clone())
        // wrong passwords (any 401) are counted per address; too many -> 429 for a while
        .layer(axum::middleware::from_fn(authguard::login_guard))
        .layer(axum::middleware::from_fn(api::error_format));
    let l = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => bootlog::fatal("Network port", &format!("cannot listen on {addr}: {e}"), "make sure PORT is a free, valid port number.",
            &say!(en: "Port {port} cannot be used ({e})", th: "ใช้พอร์ต {port} ไม่ได้ ({e})", es: "No se puede usar el puerto {port} ({e})"),
            &say!(en: "close the other program on this port, or set PORT to another number", th: "ปิดโปรแกรมอื่นที่ใช้พอร์ตนี้ หรือตั้ง PORT เป็นเลขอื่น", es: "cierra el otro programa en ese puerto o pon otro número en PORT")),
    };
    let limits = serve::limits();
    bootlog::ok("Connections", &format!("{} at once, closed after {} s without a first request", limits.most, limits.first.as_secs()));
    bootlog::ready(&addr);
    tokio::spawn(give_memory_back());
    // Render stops the old instance with SIGTERM on every deploy: close voice connections and stop the audio
    // threads first, otherwise Discord keeps the bot "in the channel" for a while.
    {
        let app = app_for_shutdown;
        let stop = stop.clone();
        tokio::spawn(async move {
            shutdown_signal().await;
            tracing::info!(icon = "👋", easy = %say!(en: "The server is stopping, leaving all voice channels", th: "กำลังปิดเซิร์ฟเวอร์ ออกจากห้องเสียงทั้งหมด", es: "El servidor se está cerrando, sale de todos los canales de voz"), "shutdown signal received: closing voice connections");
            shutdown_all(&app);
            stop.store(true, Relaxed);
            plugins::shutdown();
            tokio::time::sleep(Duration::from_millis(500)).await;
            std::process::exit(0);
        });
    }
    serve::run(l, r, limits).await;
}

async fn require_auth(State(app): State<Arc<App>>, req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    match app.auth.login(presented(req.headers())) {
        auth::Login::Right => next.run(req).await,
        auth::Login::Wrong => unauthorized().into_response(),
        auth::Login::Busy => login_busy(),
    }
}

// ------------------------------------------------------------------ simple endpoints
async fn info(State(app): State<Arc<App>>, h: HeaderMap) -> (StatusCode, Json<Value>) {
    if !authed(&app, &h) { return unauthorized(); }
    let mut parts = API_VERSION.split('.').map(|s| s.parse::<u64>().unwrap_or(0));
    let (major, minor, patch_n) = (parts.next().unwrap_or(4), parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    (StatusCode::OK, Json(json!({"version":{"semver":API_VERSION,"major":major,"minor":minor,"patch":patch_n,"preRelease":null,"build":null},
        "buildTime":0,"git":{"branch":"New-Update","commit":option_env!("AW_COMMIT").unwrap_or("unknown"),"commitTime":0},"jvm":"n/a","lavaplayer":"n/a",
        "sourceManagers":plugins::source_managers(),"filters":["volume","equalizer","karaoke","timescale","tremolo","vibrato","distortion","rotation","channelMix","lowPass","preamp","parametricEq","stereo","echo","reverb","compressor","limiter","preset"],"plugins":plugins::describe(),
        "features":{"crossfade":true,"gapless":true,"batchLoad":true,"hifi":true}})))
}

fn stats_json(app: &App) -> Value {
    let sessions: Vec<Arc<Session>> = app.sessions.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
    let (mut players, mut playing, mut sent, mut nulled, mut deficit) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for s in sessions {
        let ps = s.players.lock().unwrap_or_else(|e| e.into_inner());
        for p in ps.values() {
            players += 1;
            if p.track.is_some() && !p.paused { playing += 1; }
            if let Some(v) = &p.voice {
                sent += v.stats.sent.load(Relaxed); nulled += v.stats.nulled.load(Relaxed); deficit += v.stats.deficit.load(Relaxed);
            }
        }
    }
    json!({"players":players,"playingPlayers":playing,"uptime":app.started.elapsed().as_millis() as u64,
        "memory":api::memory(),
        "cpu":api::cpu(),
        "frameStats":null,   // per-minute values are only sent over the WebSocket, like Lavalink
        "anyawave":{"frames":{"sent":sent,"nulled":nulled,"deficit":deficit,"frameMs":aw_engine::framemode::frame_ms()}},
        "hifi":{"active":app.hifi_max.saturating_sub(app.hifi_slots.available_permits()),"max":app.hifi_max}})   // deficit = underruns = stutter KPI
}
async fn stats(State(app): State<Arc<App>>, h: HeaderMap) -> (StatusCode, Json<Value>) {
    if !authed(&app, &h) { return unauthorized(); }
    (StatusCode::OK, Json(stats_json(&app)))
}

fn make_info(url: &str) -> Value {
    let title = url.split('?').next().and_then(|u| u.rsplit('/').next()).filter(|s| !s.is_empty()).unwrap_or("Unknown title");
    json!({"identifier":url,"isSeekable":true,"author":"Unknown","length":0,"isStream":false,"position":0,
           "title":title,"uri":url,"artworkUrl":null,"isrc":null,"sourceName":"http"})
}
fn make_track(info: Value, user_data: Value) -> Value {
    // plugin tracks carry a hidden `aw` object (real playable URL); it stays inside `encoded` only
    let mut shown = info.clone();
    let aw = shown.as_object_mut().and_then(|o| o.remove("aw"));
    let user_data = if user_data.is_null() { json!({}) } else { user_data };
    let plugin_info = match &aw { Some(a) => json!({"source": a["src"], "audioFrom": a["via"]}), None => json!({}) };
    json!({"encoded": codec::encode(&info), "info": shown, "pluginInfo": plugin_info, "userData": user_data})
}

/// a SoundCloud track as clients see it
fn sc_info(t: &aw_engine::sources::soundcloud::ScTrack) -> Value {
    let title = if t.preview_only { format!("{} (30 s preview)", t.title) } else { t.title.clone() };
    json!({"identifier": t.id.to_string(), "isSeekable": true, "author": t.author, "length": t.plays_ms,
           "isStream": false, "position": 0, "title": title,
           "uri": t.permalink, "artworkUrl": t.artwork, "isrc": null, "sourceName": "soundcloud"})
}

/// All four fields are required: clients built on Lavalink's own protocol library refuse the whole message without one of them
pub(crate) fn exception(message: &str, cause: &str) -> Value { json!({"message":message,"severity":"common","cause":cause,"causeStackTrace":cause}) }
fn load_error(msg: String) -> Value { json!({"loadType":"error","data":exception(&msg, "")}) }
/// `data` is null, as Lavalink sends it: its own protocol library cannot read an empty object there
pub(crate) fn load_empty() -> Value { json!({"loadType":"empty","data":null}) }

/// blocking (network): runs on the blocking pool
fn load_identifier(id: &str) -> Value {
    if let Some(v) = plugins::load(id) { return v; }   // plugins first (soundcloud, youtube, spotify, applemusic)
    use aw_engine::sources::soundcloud as sc;
    if let Some(q) = id.strip_prefix("scsearch:") {
        return match sc::search(q.trim(), 15) {
            Ok(v) if v.is_empty() => load_empty(),
            Ok(v) => json!({"loadType":"search","data": v.iter().map(|t| make_track(sc_info(t), json!({}))).collect::<Vec<_>>()}),
            Err(e) => load_error(e),
        };
    }
    if sc::is_soundcloud(id) {
        return match sc::resolve(id) {
            Ok(sc::Resolved::Track(t)) => json!({"loadType":"track","data": make_track(sc_info(&t), json!({}))}),
            Ok(sc::Resolved::Playlist { name, tracks }) => json!({"loadType":"playlist","data":{
                "info":{"name":name,"selectedTrack":-1},"pluginInfo":{},
                "tracks": tracks.iter().map(|t| make_track(sc_info(t), json!({}))).collect::<Vec<_>>()}}),
            Err(e) => load_error(e),
        };
    }
    if id.starts_with("http://") || id.starts_with("https://") {
        return json!({"loadType":"track","data": make_track(make_info(id), json!({}))});
    }
    load_empty()   // ytsearch: etc. are not implemented
}

async fn load_tracks(Query(q): Query<HashMap<String, String>>) -> (StatusCode, Json<Value>) {
    let id = q.get("identifier").cloned().unwrap_or_default();
    (StatusCode::OK, Json(loader::load(id).await))
}

async fn decode_track(State(app): State<Arc<App>>, h: HeaderMap, Query(q): Query<HashMap<String, String>>) -> (StatusCode, Json<Value>) {
    if !authed(&app, &h) { return unauthorized(); }
    let enc = q.get("encodedTrack").cloned().unwrap_or_default();
    match codec::decode(&enc) {
        Some(info) => (StatusCode::OK, Json(make_track(info, json!({})))),
        None => (StatusCode::BAD_REQUEST, Json(json!({"error":"invalid encodedTrack"}))),
    }
}

async fn patch_session(State(app): State<Arc<App>>, h: HeaderMap, Path(sid): Path<String>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    if !authed(&app, &h) { return unauthorized(); }
    let Some(s) = get_session(&app, &sid) else { return (StatusCode::NOT_FOUND, Json(json!({"error":"session not found"}))) };
    let bad = |m: &str| (StatusCode::BAD_REQUEST, Json(json!({"error": m})));
    if !body.is_object() { return bad("the body must be a JSON object"); }
    if !body["resuming"].is_null() && !body["resuming"].is_boolean() { return bad("resuming must be true or false"); }
    if !body["timeout"].is_null() && !body["timeout"].is_u64() { return bad("timeout must be a whole number of seconds"); }
    let mut r = s.resume.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(b) = body["resuming"].as_bool() { r.0 = b; }
    if let Some(t) = body["timeout"].as_u64() { r.1 = t.min(3600); }
    (StatusCode::OK, Json(json!({"resuming":r.0,"timeout":r.1})))
}

// ------------------------------------------------------------------ players
/// A field of the wrong type is an error, not something to skip silently. `null` means "not sent", except where
/// it has a meaning (`track.encoded`, `endTime`, `nextTrack`). Decimal numbers are rounded.
fn check_update(body: &mut Value) -> Result<(), String> {
    let Some(o) = body.as_object_mut() else { return Err("the body must be a JSON object".into()) };
    for key in ["volume", "position", "endTime"] {
        match o.get(key) {
            None | Some(Value::Null) => {}
            Some(v) => {
                let Some(n) = v.as_f64() else { return Err(format!("{key} must be a number")) };
                if v.is_f64() {
                    if n < 0.0 { return Err(format!("{key} must not be negative")); }
                    o.insert(key.into(), json!(n.round() as u64));
                }
            }
        }
    }
    if o.get("paused").is_some_and(|v| !v.is_boolean() && !v.is_null()) { return Err("paused must be true or false".into()); }
    for key in ["track", "filters", "voice", "crossfade"] {
        if o.get(key).is_some_and(|v| !v.is_object() && !v.is_null()) { return Err(format!("{key} must be an object")); }
    }
    for key in ["paused", "track", "filters", "voice", "crossfade"] {
        if o.get(key).is_some_and(Value::is_null) { o.remove(key); }
    }
    if let Some(v) = o.get("voice") {
        if ["token", "endpoint", "sessionId"].iter().any(|k| v[*k].as_str().unwrap_or("").is_empty()) {
            return Err("voice needs token, endpoint and sessionId".into());
        }
    }
    Ok(())
}

/// the one track a load result stands for (a search: its first hit), as `encoded`
fn playable(result: &Value) -> Result<Value, String> {
    let track = match result["loadType"].as_str() {
        Some("track") => &result["data"],
        Some("search") => &result["data"][0],
        // a video link that opened its playlist: play that video
        Some("playlist") if result["data"]["info"]["selectedTrack"].as_u64().is_some() =>
            &result["data"]["tracks"][result["data"]["info"]["selectedTrack"].as_u64().unwrap_or(0) as usize],
        Some("playlist") => return Err("identifier is a playlist: add it with the queue endpoint".into()),
        Some("error") => return Err(result["data"]["message"].as_str().unwrap_or("loading failed").to_string()),
        _ => return Err("nothing found for this identifier".into()),
    };
    match &track["encoded"] { Value::String(e) => Ok(Value::String(e.clone())), _ => Err("nothing found for this identifier".into()) }
}

/// where the listener is in the current track, in ms
fn position(p: &Player) -> u64 { p.ctl.as_ref().map_or(0, |c| c.position_of(p.track_no)) }

fn player_json(p: &Player) -> Value {
    let (connected, ping) = p.voice.as_ref().map(|v| (v.connected.load(Relaxed), v.ping_ms.load(Relaxed))).unwrap_or((false, -1));
    let pos = position(p);
    let vi = p.voice_info.clone().unwrap_or(json!({}));
    json!({"guildId":p.gid.to_string(),"track":p.track,"volume":p.volume,"paused":p.paused,
        "state":{"time":now_ms(),"position":pos,"connected":connected,"ping":ping},
        // texts, never null: before the bot has joined a channel they are empty, as with Lavalink
        "voice":{"token":"","endpoint":vi["endpoint"].as_str().unwrap_or(""),"sessionId":vi["sessionId"].as_str().unwrap_or(""),"channelId":vi["channelId"]},"filters":p.filters,
        "crossfade":{"durationMs":p.xfade_ms,"mode":xfade::mode_name(p)},"nextTrack":p.incoming.as_ref().or(p.next.as_ref()).map(|n| &n.track)})
}

fn new_player(sess: &Arc<Session>, gid: u64) -> Player {
    let (vtx, vrx) = unbounded_channel::<VoiceEvent>();
    spawn_forwarder(sess.clone(), gid.to_string(), vrx);
    Player { gid, voice: None, voice_info: None, slot: Arc::new(PlayerSlot::default()),
        chain: Arc::new(Mutex::new(FilterChain::new(48000))), ctl: None, track: None, volume: 100, paused: false,
        filters: json!({}), vtx,
        next: None, incoming: None, then: None, track_no: 0, xfade_ms: xfade::default_ms(), xfade_smart: xfade::default_smart(),
        end_time: None, queue: Default::default(), sleep: None, last_pos: 0, last_move: Instant::now(), stuck_sent: false }
}

/// voice-thread events -> Lavalink WebSocket events
fn spawn_forwarder(sess: Arc<Session>, gid: String, mut vrx: UnboundedReceiver<VoiceEvent>) {
    tokio::spawn(async move {
        while let Some(ev) = vrx.recv().await {
            match ev {
                VoiceEvent::Connected => tracing::info!(icon = "🔊", easy = %say!(en: "{room}: joined the voice channel", th: "{room}: เข้าห้องเสียงแล้ว", es: "{room}: entró al canal de voz", room = say::room(&gid)), "guild {gid}: voice connected"),
                VoiceEvent::TrackEnded { ctl, error } => {
                    let mut ps = sess.players.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(p) = ps.get_mut(&gid) else { continue };
                    // a request replaced or stopped that track before this event was read
                    if !p.ctl.as_ref().is_some_and(|c| Arc::ptr_eq(c, &ctl)) { continue; }
                    p.ctl = None;
                    p.end_time = None;
                    let Some(t) = p.track.take() else { queue::release(p); continue };
                    let reason = if error.is_some() { "loadFailed" } else { "finished" };
                    if let Some(e) = &error {
                        emit(&sess, json!({"op":"event","type":"TrackExceptionEvent","guildId":gid,"track":t,
                            "exception":exception(e, e)}));
                    }
                    emit(&sess, json!({"op":"event","type":"TrackEndEvent","guildId":gid,"track":t,"reason":reason}));
                    queue::after_end(p, &sess, t, error.is_some());
                }
                VoiceEvent::Closed { code, reason } => {
                    emit(&sess, json!({"op":"event","type":"WebSocketClosedEvent","guildId":gid,"code":code,"reason":reason,"byRemote":true}));
                }
            }
        }
    });
}

fn stop_track(p: &mut Player, sess: &Session, reason: &str) {
    if let Some(c) = p.ctl.take() { c.stop_now(); }
    *p.slot.inner.lock().unwrap_or_else(|e| e.into_inner()) = None;
    queue::release(p);
    p.end_time = None;
    // what is played after a stop is not paused because the track before it was
    if reason == "stopped" { p.paused = false; }
    if let Some(t) = p.track.take() {
        if reason != "cleanup" { p.queue.remember(t.clone()); }
        emit(sess, json!({"op":"event","type":"TrackEndEvent","guildId":p.gid.to_string(),"track":t,"reason":reason}));
    }
}

fn start_track(p: &mut Player, sess: &Arc<Session>, url: String, track: Value, start_ms: i64) {
    stop_track(p, sess, "replaced");
    let (tx, rx) = packet_ring();
    let ctl = Control::new();
    ctl.paused.store(p.paused, Relaxed);
    ctl.begin_at(start_ms.max(0) as u64);
    (p.track_no, p.queue.gone) = (0, false);
    xfade::attach(p, sess, &ctl, &track);   // crossfade settings + hand-off events, BEFORE the producer starts
    producer::spawn(Input::Url(url), p.chain.clone(), tx, ctl.clone(), start_ms);
    *p.slot.inner.lock().unwrap_or_else(|e| e.into_inner()) = Some(Active { cons: rx, ctl: ctl.clone() });
    p.ctl = Some(ctl);
    p.track = Some(track.clone());
    (p.last_pos, p.last_move, p.stuck_sent) = (0, Instant::now(), false);
    emit(sess, json!({"op":"event","type":"TrackStartEvent","guildId":p.gid.to_string(),"track":track}));
}

fn refresh_chain(p: &Player) {
    if let Ok(mut c) = p.chain.lock() { filters::apply(&mut c, &p.filters, p.volume); }
}

/// False once the session was closed. A request can outlive it (a slow lookup): check this while holding the
/// session's player lock before creating a player, or the player would play on with nobody left to stop it.
fn is_open(app: &App, sid: &str) -> bool { app.sessions.lock().unwrap_or_else(|e| e.into_inner()).contains_key(sid) }
fn get_session(app: &App, sid: &str) -> Option<Arc<Session>> { app.sessions.lock().unwrap_or_else(|e| e.into_inner()).get(sid).cloned() }

async fn list_players(State(app): State<Arc<App>>, h: HeaderMap, Path(sid): Path<String>) -> (StatusCode, Json<Value>) {
    if !authed(&app, &h) { return unauthorized(); }
    let Some(s) = get_session(&app, &sid) else { return (StatusCode::NOT_FOUND, Json(json!({"error":"session not found"}))) };
    let ps = s.players.lock().unwrap_or_else(|e| e.into_inner());
    (StatusCode::OK, Json(Value::Array(ps.values().map(player_json).collect())))
}

async fn get_player(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Path<(String, String)>) -> (StatusCode, Json<Value>) {
    if !authed(&app, &h) { return unauthorized(); }
    let Some(s) = get_session(&app, &sid) else { return (StatusCode::NOT_FOUND, Json(json!({"error":"session not found"}))) };
    let ps = s.players.lock().unwrap_or_else(|e| e.into_inner());
    match ps.get(&gid) { Some(p) => (StatusCode::OK, Json(player_json(p))), None => (StatusCode::NOT_FOUND, Json(json!({"error":"player not found"}))) }
}

async fn delete_player(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Path<(String, String)>) -> StatusCode {
    if !authed(&app, &h) { return StatusCode::UNAUTHORIZED; }
    let Some(s) = get_session(&app, &sid) else { return StatusCode::NOT_FOUND };
    let removed = s.players.lock().unwrap_or_else(|e| e.into_inner()).remove(&gid);
    if let Some(mut p) = removed {
        tracing::info!(icon = "👋", easy = %say!(en: "{room}: the bot left", th: "{room}: บอทออกจากห้องแล้ว", es: "{room}: el bot salió", room = say::room(&gid)), "guild {gid}: player removed");
        stop_track(&mut p, &s, "cleanup");
        if let Some(v) = p.voice.take() { v.close(); }
    }
    StatusCode::NO_CONTENT
}

async fn update_player(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Path<(String, String)>,
                       Query(q): Query<HashMap<String, String>>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    if !authed(&app, &h) { return unauthorized(); }
    let Some(sess) = get_session(&app, &sid) else { return (StatusCode::NOT_FOUND, Json(json!({"error":"session not found"}))) };
    let Ok(gid_n) = gid.parse::<u64>() else { return (StatusCode::BAD_REQUEST, Json(json!({"error":"bad guildId"}))) };
    let no_replace = q.get("noReplace").map(|v| v == "true").unwrap_or(false);

    let mut body = body;
    if let Err(m) = check_update(&mut body) { return (StatusCode::BAD_REQUEST, Json(json!({"error": m}))); }
    // deprecated top-level `encodedTrack` / `identifier` -> `track`
    if body.get("track").is_none() {
        if let Some(e) = body.get("encodedTrack").cloned() { body["track"] = json!({"encoded": e}); }
        else if let Some(i) = body.get("identifier").cloned() { body["track"] = json!({"identifier": i}); }
    }
    // reject bad requests before touching the player
    let bad = |m: &str| (StatusCode::BAD_REQUEST, Json(json!({"error": m})));
    if let Some(t) = body.get("track") {
        if t.get("encoded").is_some() && t.get("identifier").is_some() { return bad("cannot specify both encoded and identifier"); }
        if let Some(Value::String(e)) = t.get("encoded") { if codec::decode(e).is_none() { return bad("invalid track.encoded"); } }
    }
    if body["volume"].as_u64().is_some_and(|v| v > 1000) || body["volume"].as_i64().is_some_and(|v| v < 0) { return bad("volume must be 0 to 1000"); }
    if body["position"].as_i64().is_some_and(|v| v < 0) { return bad("position must not be negative"); }
    if body["endTime"].as_i64().is_some_and(|v| v <= 0) { return bad("endTime must be positive"); }
    // an identifier is looked up like /v4/loadtracks does (searches, service links) before it is played
    if let Some(id) = body["track"]["identifier"].as_str().map(str::to_string) {
        let keeps_current = no_replace && sess.players.lock().unwrap_or_else(|e| e.into_inner()).get(&gid).is_some_and(|p| p.track.is_some());
        if !keeps_current {
            let encoded = match playable(&loader::load(id).await) { Ok(e) => e, Err(m) => return bad(&m) };
            if let Some(t) = body["track"].as_object_mut() {
                t.remove("identifier");
                t.insert("encoded".into(), encoded);
            }
        }
    }
    let body = body;

    // optional cap (AW_MAX_PLAYERS): a full node refuses NEW players, existing ones keep working
    if app.max_players > 0 {
        let exists = sess.players.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&gid);
        if !exists && count_players(&app) >= app.max_players {
            return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": format!("node is full (AW_MAX_PLAYERS={})", app.max_players)})));
        }
    }

    let mut ps = sess.players.lock().unwrap_or_else(|e| e.into_inner());
    if !is_open(&app, &sid) { return (StatusCode::NOT_FOUND, Json(json!({"error":"session not found"}))); }
    let p = ps.entry(gid.clone()).or_insert_with(|| new_player(&sess, gid_n));

    // 1) voice server info -> (re)connect voice gateway
    if let Some(v) = body.get("voice") {
        let token = v["token"].as_str().unwrap_or("");
        let endpoint = v["endpoint"].as_str().unwrap_or("");
        let session_id = v["sessionId"].as_str().unwrap_or("");
        let channel = v["channelId"].as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| v["channelId"].as_u64()).unwrap_or(0);
        if !token.is_empty() && !endpoint.is_empty() && !session_id.is_empty() && (p.voice_info.as_ref() != Some(v) || p.voice.as_ref().map(|h| h.is_closed()).unwrap_or(true)) {
            if let Some(old) = p.voice.take() { old.close(); }
            let params = VoiceParams { guild_id: gid_n, user_id: sess.user_id, channel_id: channel,
                session_id: session_id.into(), token: token.into(), endpoint: endpoint.into() };
            p.voice = Some(connect(params, app.shards.pick(), p.slot.clone(), p.vtx.clone()));
            p.voice_info = Some(v.clone());
        }
    }
    // 2) volume / filters (before the track starts so the chain is configured)
    if let Some(v) = body["volume"].as_u64() { p.volume = v.min(1000) as u32; }
    if let Some(f) = body.get("filters") { if f.is_object() { p.filters = f.clone(); } }
    if body.get("volume").is_some() || body.get("filters").is_some() { refresh_chain(p); }
    // `paused`, `position` and `endTime` sent with a track are about that track. As with Lavalink a new one plays unless
    // the request says otherwise, and with `noReplace` they do not touch the one that plays on.
    let names_track = body.get("track").is_some_and(|t| t.get("encoded").is_some() || t.get("identifier").is_some());
    let kept = names_track && no_replace && p.track.is_some();
    let was_paused = p.paused;
    match body["paused"].as_bool() {
        _ if kept => {}
        Some(b) => { p.paused = b; if let Some(c) = p.ctl.as_ref().filter(|_| !names_track || b) { c.set_paused(b); } }
        None if names_track => p.paused = false,
        None => {}
    }
    // 2b) crossfade settings (before the track so a track in this request already uses them)
    if let Some(c) = body.get("crossfade") {
        if let Some((ms, smart)) = xfade::parse(c) { p.xfade_ms = ms; p.xfade_smart = smart; xfade::apply(p); }
    }

    // 3) track (the prepared queue item steps aside while the request changes things)
    if body.get("track").is_some() || body.get("nextTrack").is_some() { queue::disarm(p); }
    let mut started = false;
    if let Some(t) = body.get("track") {
        let user_data = t.get("userData").cloned().unwrap_or(json!({}));
        // userData without a new track updates the current one
        if t.get("encoded").is_none() && t.get("identifier").is_none() && t.get("userData").is_some() {
            if let Some(cur) = p.track.as_mut() { cur["userData"] = if user_data.is_null() { json!({}) } else { user_data.clone() }; }
        }
        let start_ms = body["position"].as_i64().unwrap_or(0);
        match t.get("encoded") {
            Some(Value::Null) => if !kept {
                let paused = p.paused;
                stop_track(p, &sess, "stopped");
                p.paused = paused;
            },
            Some(Value::String(enc)) => {
                if !kept {
                    match codec::decode(enc) {
                        Some(info) => {
                            let url = plugins::play_url(&info);
                            let tv = make_track(info, user_data);
                            // playing + crossfade on => fade into it; otherwise hard replace as before
                            // (a track that was paused is not faded out of: that would let it be heard again)
                            if was_paused || !xfade::try_crossfade(p, &sess, &tv, start_ms, None) { start_track(p, &sess, url, tv, start_ms); }
                            started = true;
                        }
                        None => return (StatusCode::BAD_REQUEST, Json(json!({"error":"invalid track.encoded"}))),
                    }
                }
            }
            _ => {
                if let Some(id) = t["identifier"].as_str() {
                    if !kept {
                        let tv = make_track(make_info(id), user_data);
                        if was_paused || !xfade::try_crossfade(p, &sess, &tv, start_ms, None) { start_track(p, &sess, id.to_string(), tv, start_ms); }
                        started = true;
                    }
                }
            }
        }
    }
    // 3b) queue / clear the track that follows the current one (after `track`, which clears the queue)
    if body.get("nextTrack").is_some() { xfade::queue_next(p, &sess, &body["nextTrack"]); }
    queue::arm(p, &sess);
    // 3c) endTime (null clears it): of the track in this request, which may still have to fade in
    if let Some(e) = body.get("endTime").filter(|_| !kept).map(Value::as_u64) {
        match p.next.as_mut().filter(|n| n.manual).or(p.incoming.as_mut().filter(|n| n.manual)).filter(|_| started) {
            Some(n) => n.end_ms = e,
            None => xfade::set_end(p, e),
        }
    }
    // 4) seek (only if no new track was started in this request)
    if !started && !kept {
        if let (Some(pos), Some(c)) = (body["position"].as_i64(), &p.ctl) { c.seek_to(pos); }
    }
    (StatusCode::OK, Json(player_json(p)))
}

/// TrackStuckEvent: connected, not paused, but the position stopped moving
fn check_stuck(sess: &Session, p: &mut Player) {
    let pos = position(p);
    let listening = !p.paused && p.voice.as_ref().is_some_and(|v| v.connected.load(Relaxed));
    let Some(track) = p.track.clone() else { return };
    if !listening || pos != p.last_pos {
        (p.last_pos, p.last_move, p.stuck_sent) = (pos, Instant::now(), false);
    } else if !p.stuck_sent && p.last_move.elapsed() >= Duration::from_millis(STUCK_MS) {
        p.stuck_sent = true;
        emit(sess, json!({"op":"event","type":"TrackStuckEvent","guildId":p.gid.to_string(),"track":track,"thresholdMs":STUCK_MS}));
    }
}

/// Lavalink frameStats: per-player average over the last minute, expressed in 20 ms frames
fn minute_frames(sess: &Session) -> Value {
    let k = aw_engine::framemode::frame_ms() as f64 / 20.0;
    let ps = sess.players.lock().unwrap_or_else(|e| e.into_inner());
    let mut last = sess.frames.lock().unwrap_or_else(|e| e.into_inner());
    last.retain(|g, _| ps.contains_key(g));
    let (mut n, mut sum) = (0u64, [0u64; 3]);
    for (gid, p) in ps.iter() {
        let Some(v) = &p.voice else { continue };
        let now = (v.stats.sent.load(Relaxed), v.stats.nulled.load(Relaxed), v.stats.deficit.load(Relaxed));
        if let Some(old) = last.insert(gid.clone(), now) {
            n += 1;
            sum[0] += now.0.saturating_sub(old.0);
            sum[1] += now.1.saturating_sub(old.1);
            sum[2] += now.2.saturating_sub(old.2);
        }
    }
    if n == 0 { return Value::Null; }
    let avg = |x: u64| (x as f64 * k / n as f64).round() as u64;
    json!({"sent": avg(sum[0]), "nulled": avg(sum[1]), "deficit": avg(sum[2])})
}

/// Prometheus text format (needs the password, like the rest of the API)
async fn metrics(State(app): State<Arc<App>>) -> String {
    let st = stats_json(&app);
    let f = &st["anyawave"]["frames"];
    let rows = [
        ("players", "gauge", st["players"].as_u64()),
        ("playing_players", "gauge", st["playingPlayers"].as_u64()),
        ("uptime_milliseconds", "counter", st["uptime"].as_u64()),
        ("memory_used_bytes", "gauge", st["memory"]["used"].as_u64()),
        ("frames_sent", "gauge", f["sent"].as_u64()),
        ("frames_nulled", "gauge", f["nulled"].as_u64()),
        ("frames_deficit", "gauge", f["deficit"].as_u64()),
        ("load_cache_hits_total", "counter", Some(loader::HITS.load(Relaxed))),
        ("load_cache_misses_total", "counter", Some(loader::MISSES.load(Relaxed))),
        ("load_timeouts_total", "counter", Some(loader::TIMEOUTS.load(Relaxed))),
    ];
    rows.iter().map(|(n, kind, v)| format!("# TYPE anyawave_{n} {kind}\nanyawave_{n} {}\n", v.unwrap_or(0))).collect()
}

async fn queue_remove(st: State<Arc<App>>, h: HeaderMap, Path((sid, gid, item)): Path<(String, String, String)>) -> (StatusCode, Json<Value>) {
    if !authed(&st.0, &h) { return unauthorized(); }
    match item.parse::<usize>() {
        Ok(i) => queue::remove(st, h, Path((sid, gid, i))).await,
        Err(_) => (StatusCode::BAD_REQUEST, Json(json!({"error":"index must be a number"}))),
    }
}

// ------------------------------------------------------------------ remote plugins (aw-plugin/1)
/// /v4/plugins/{name}/{path}: needs the server password (like every /v4 endpoint); the request goes to the plugin
/// with the PLUGIN's token, the server password is never passed on.
async fn plugin_proxy(State(app): State<Arc<App>>, h: HeaderMap, method: axum::http::Method,
                      Path((name, rest)): Path<(String, String)>, axum::extract::RawQuery(query): axum::extract::RawQuery,
                      body: Bytes) -> Response {
    if !authed(&app, &h) { return unauthorized().into_response(); }
    let content_type = h.get("content-type").and_then(|v| v.to_str().ok()).map(|s| s.to_string());
    let method = method.as_str().to_string();
    let done = tokio::task::spawn_blocking(move || plugins::proxy(&name, &method, &rest, query.as_deref(), &body, content_type.as_deref())).await;
    match done {
        Ok(Ok(r)) => Response::builder()
            .status(r.status)
            .header("Content-Type", r.content_type)
            .body(Body::from(r.body))
            .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response()),
        Ok(Err((code, msg))) => (StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY), Json(json!({"error": msg}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

// ------------------------------------------------------------------ websocket
async fn ws(State(app): State<Arc<App>>, up: WebSocketUpgrade, h: HeaderMap) -> Response {
    if !authed(&app, &h) { return unauthorized().into_response(); }
    let Some(uid) = h.get("user-id").and_then(|v| v.to_str().ok()).and_then(|s| s.parse::<u64>().ok()) else {
        return (StatusCode::BAD_REQUEST, "User-Id header required").into_response();
    };
    let resume = h.get("session-id").and_then(|v| v.to_str().ok()).map(str::to_string);
    up.on_upgrade(move |sock| ws_loop(app, uid, resume, sock)).into_response()
}

fn new_session_id() -> String {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).expect("the OS random generator failed");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// resume the requested session (same bot, currently disconnected) or create a new one
fn attach_session(app: &App, uid: u64, wanted: Option<String>) -> (Arc<Session>, UnboundedReceiver<String>, bool) {
    let mut all = app.sessions.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = wanted.and_then(|id| all.get(&id).cloned()).filter(|s| s.user_id == uid) {
        let rx = s.inbox.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(rx) = rx {
            s.generation.fetch_add(1, Relaxed);
            tracing::info!(icon = "🤖", easy = %say!(en: "Bot {id} is back, its music played on", th: "บอท {id} กลับมาแล้ว เพลงเล่นต่อเนื่อง", es: "El bot {id} volvió, su música siguió sonando", id = say::last4(uid)), "bot {uid}: session resumed");
            return (s, rx, true);
        }
    }
    let id = new_session_id();
    let (etx, erx) = unbounded_channel::<String>();
    let sess = Arc::new(Session { id: id.clone(), user_id: uid, events: etx, inbox: Mutex::new(None),
        resume: Mutex::new((false, 60)), generation: AtomicUsize::new(0), frames: Mutex::new(HashMap::new()),
        players: Mutex::new(HashMap::new()) });
    all.insert(id, sess.clone());
    tracing::info!(icon = "🤖", easy = %say!(en: "Bot {id} connected", th: "บอท {id} เชื่อมต่อแล้ว", es: "Bot {id} conectado", id = say::last4(uid)), "bot {uid}: connected");
    (sess, erx, false)
}

fn destroy_players(sess: &Session) {
    let players: Vec<Player> = sess.players.lock().unwrap_or_else(|e| e.into_inner()).drain().map(|(_, p)| p).collect();
    for mut p in players {
        if let Some(c) = p.ctl.take() { c.stop_now(); }
        *p.slot.inner.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(v) = p.voice.take() { v.close(); }
    }
}

/// socket gone: destroy now, or keep the players running until the resume timeout
fn detach_session(app: Arc<App>, sess: Arc<Session>, rx: UnboundedReceiver<String>) {
    let (resuming, timeout) = *sess.resume.lock().unwrap_or_else(|e| e.into_inner());
    let (uid, id) = (sess.user_id, say::last4(sess.user_id));
    if !resuming {
        tracing::info!(icon = "🔌", easy = %say!(en: "Bot {id} disconnected, its music ends", th: "บอท {id} ตัดการเชื่อมต่อ หยุดเพลงของบอทนี้แล้ว", es: "Bot {id} desconectado, su música termina"), "bot {uid}: disconnected");
        app.sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(&sess.id);
        destroy_players(&sess);
        return;
    }
    tracing::info!(icon = "🔌", easy = %say!(en: "Bot {id} disconnected, its music plays on for {timeout} seconds", th: "บอท {id} หลุด เพลงยังเล่นต่ออีก {timeout} วินาทีระหว่างรอ", es: "Bot {id} desconectado, su música sigue {timeout} segundos"), "bot {uid}: disconnected, waiting {timeout} s for a resume");
    let generation = sess.generation.load(Relaxed);
    *sess.inbox.lock().unwrap_or_else(|e| e.into_inner()) = Some(rx);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(timeout)).await;
        {
            // same lock as attach_session: a resume and an expiry cannot both win
            let mut all = app.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if sess.generation.load(Relaxed) != generation { return; }
            all.remove(&sess.id);
        }
        tracing::info!(icon = "🔌", easy = %say!(en: "Bot {id} did not come back, its music ends", th: "บอท {id} ไม่กลับมา หยุดเพลงของบอทนี้แล้ว", es: "El bot {id} no volvió, su música termina"), "bot {uid}: no resume within {timeout} s");
        destroy_players(&sess);
    });
}

/// a client that does not take a message for this long is dropped: it holds its players and all that waits for it
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
async fn push(s: &mut WebSocket, m: Message) -> bool { matches!(tokio::time::timeout(SEND_TIMEOUT, s.send(m)).await, Ok(Ok(()))) }

async fn ws_loop(app: Arc<App>, uid: u64, wanted: Option<String>, mut s: WebSocket) {
    let (sess, mut erx, resumed) = attach_session(&app, uid, wanted);
    let ready = json!({"op":"ready","resumed":resumed,"sessionId":sess.id}).to_string();
    let mut alive = push(&mut s, Message::Text(ready)).await;

    let mut pu = tokio::time::interval(Duration::from_secs(5));
    let mut st = tokio::time::interval(Duration::from_secs(60));
    let mut heard = Instant::now();
    while alive {
        tokio::select! {
            m = s.recv() => match m { Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break, _ => heard = Instant::now() },
            e = erx.recv() => match e { Some(t) => { if !push(&mut s, Message::Text(t)).await { break; } } None => break },
            _ = pu.tick() => {
                // a client that vanished without closing answers no ping
                if heard.elapsed() > Duration::from_secs(60) || !push(&mut s, Message::Ping(Vec::new())).await { break; }
                let msgs: Vec<String> = {
                    let mut ps = sess.players.lock().unwrap_or_else(|e| e.into_inner());
                    ps.values_mut().filter(|p| p.voice.is_some()).map(|p| {
                        check_stuck(&sess, p);
                        let pj = player_json(p);
                        json!({"op":"playerUpdate","guildId":p.gid.to_string(),"state":pj["state"]}).to_string()
                    }).collect()
                };
                for m in msgs { if !push(&mut s, Message::Text(m)).await { alive = false; break; } }
            }
            _ = st.tick() => {
                let mut v = stats_json(&app);
                v["op"] = json!("stats");
                v["frameStats"] = minute_frames(&sess);
                if !push(&mut s, Message::Text(v.to_string())).await { break; }
            }
        }
    }
    detach_session(app, sess, erx);
}

// ------------------------------------------------------------------ diagnostics
/// Benchmark and debug endpoints cost CPU and fetch arbitrary links: off unless AW_DEBUG_ENDPOINTS=1.
fn diagnostics() -> Router<Arc<App>> {
    if std::env::var("AW_DEBUG_ENDPOINTS").map(|v| v != "1").unwrap_or(true) { return Router::new(); }
    bootlog::warn("Debug endpoints (AW_DEBUG_ENDPOINTS)", "on: /debug/* and /antutu/* are reachable with the password",
        &say!(en: "The debug pages are on (AW_DEBUG_ENDPOINTS), switch them off when you do not need them", th: "เปิดหน้าดีบักอยู่ (AW_DEBUG_ENDPOINTS) ปิดได้ถ้าไม่ใช้", es: "Las páginas de depuración están activas (AW_DEBUG_ENDPOINTS), apágalas si no las necesitas"));
    Router::new()
        .route("/antutu/start", axum::routing::post(antutu_start))
        .route("/antutu/status", get(antutu_status))
        .route("/antutu/stop", axum::routing::post(antutu_stop))
        .route("/antutu/report", get(antutu_report))
        .route("/debug/probe", get(debug_probe))
        .route("/debug/sc", get(debug_sc))
}

// ------------------------------------------------------------------ shutdown, player limit, memory
fn count_players(app: &App) -> usize {
    let sessions: Vec<Arc<Session>> = app.sessions.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
    sessions.iter().map(|s| s.players.lock().unwrap_or_else(|e| e.into_inner()).len()).sum()
}

/// resolves on Ctrl-C or (Linux/macOS) SIGTERM
async fn shutdown_signal() {
    let ctrl_c = async { let _ = tokio::signal::ctrl_c().await; };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => { s.recv().await; }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
}

/// stop every track and close every voice connection of every session
fn shutdown_all(app: &App) {
    let sessions: Vec<Arc<Session>> = app.sessions.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
    for s in sessions {
        let players: Vec<Player> = s.players.lock().unwrap_or_else(|e| e.into_inner()).drain().map(|(_, p)| p).collect();
        for mut p in players {
            if let Some(c) = p.ctl.take() { c.stop_now(); }
            *p.slot.inner.lock().unwrap_or_else(|e| e.into_inner()) = None;
            if let Some(v) = p.voice.take() { v.close(); }
        }
    }
}

// ------------------------------------------------------------------ pipeline self-test
// A wrong key answers 401 (not 200) so the wrong-password lock in authguard.rs counts it.
// ------------------------------------------------------------------ antutu benchmark (see antutu.rs)
async fn antutu_start(State(app): State<Arc<App>>, h: HeaderMap, body: Bytes) -> (StatusCode, Json<Value>) {
    if !authed(&app, &h) { return unauthorized(); }
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let req = antutu::StartReq {
        max_rooms: v.get("maxRooms").and_then(|x| x.as_u64()).unwrap_or(antutu::HARD_MAX_ROOMS as u64).min(u32::MAX as u64) as u32,
        duration_secs: v.get("durationSecs").and_then(|x| x.as_u64()).unwrap_or(antutu::DEFAULT_DURATION_SECS),
        force: v.get("force").and_then(|x| x.as_bool()).unwrap_or(false),
    };
    let playing = stats_json(&app)["playingPlayers"].as_u64().unwrap_or(0);
    match antutu::start(req, playing) {
        Ok(j) => (StatusCode::OK, Json(j)),
        Err((code, msg)) => (StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST), Json(json!({"error": msg}))),
    }
}
async fn antutu_status(State(app): State<Arc<App>>, h: HeaderMap) -> (StatusCode, Json<Value>) {
    if !authed(&app, &h) { return unauthorized(); }
    (StatusCode::OK, Json(antutu::status()))
}
async fn antutu_stop(State(app): State<Arc<App>>, h: HeaderMap) -> (StatusCode, Json<Value>) {
    if !authed(&app, &h) { return unauthorized(); }
    (StatusCode::OK, Json(antutu::stop()))
}
async fn antutu_report(State(app): State<Arc<App>>, h: HeaderMap) -> (StatusCode, Json<Value>) {
    if !authed(&app, &h) { return unauthorized(); }
    match antutu::report() {
        Some(r) => (StatusCode::OK, Json(r)),
        None => (StatusCode::NOT_FOUND, Json(json!({"error": "no antutu report yet: run /antutu/start first"}))),
    }
}

async fn debug_probe(State(app): State<Arc<App>>, h: HeaderMap, Query(q): Query<HashMap<String, String>>) -> (StatusCode, Json<Value>) {
    if !authed(&app, &h) { return unauthorized(); }
    let Some(url) = q.get("url").cloned() else { return (StatusCode::BAD_REQUEST, Json(json!({"error":"missing &url="}))) };
    let secs: u64 = q.get("secs").and_then(|s| s.parse().ok()).unwrap_or(10).clamp(1, 60);
    (StatusCode::OK, Json(tokio::task::spawn_blocking(move || probe(url, secs)).await.unwrap_or_else(|e| json!({"error": e.to_string()}))))
}

fn probe(url: String, secs: u64) -> Value {
    let chain = Arc::new(Mutex::new(FilterChain::new(48000)));
    let (tx, mut rx) = packet_ring();
    let ctl = Control::new();
    let c2 = ctl.clone();
    let t0 = Instant::now();
    let h = std::thread::spawn(move || run(Input::Url(url), chain, tx, c2, 0, false));
    let want_ms = secs * 1000;
    let (mut frames, mut pass, mut bytes, mut audio_ms) = (0u64, 0u64, 0u64, 0u64);
    loop {
        match rx.pop() {
            Ok(p) => { frames += 1; bytes += p.len as u64; audio_ms += p.samples as u64 / 48; if p.passthrough { pass += 1; }
                if audio_ms >= want_ms { ctl.stop.store(true, Relaxed); } }
            Err(_) => { if h.is_finished() { break; } std::thread::sleep(Duration::from_millis(1)); }
        }
    }
    let elapsed = t0.elapsed().as_secs_f64().max(0.001);
    let audio_s = audio_ms as f64 / 1000.0;   // packets are 20, 10 or 5 ms: add up what each one says
    match h.join() {
        Ok(Ok(st)) => json!({"ok":true,"codec":st.codec,"source_rate":st.source_rate,"frames":frames,"audio_seconds":audio_s,
            "passthrough_frames":pass,"avg_kbps": if audio_s > 0.0 { bytes as f64 * 8.0 / audio_s / 1000.0 } else { 0.0 },
            "wall_seconds":elapsed,"realtime_factor":audio_s / elapsed}),
        Ok(Err(e)) => json!({"ok":false,"error":e,"frames":frames}),
        Err(_) => json!({"ok":false,"error":"producer thread panicked"}),
    }
}

// ------------------------------------------------------------------ hi-fi output (HTTP, not Discord)
async fn hifi_tiers() -> Json<Value> {
    Json(tokio::task::spawn_blocking(hifi::describe).await.unwrap_or_else(|e| json!({"error": e.to_string()})))
}

fn tier_of(q: &HashMap<String, String>) -> Option<Tier> {
    Some(match q.get("tier").map(|s| s.as_str()).unwrap_or("lossless") {
        "efficient" => Tier::Efficient, "high" => Tier::High, "lossless" => Tier::Lossless, "hires" => Tier::HiRes, "studio" => Tier::Studio,
        _ => return None,
    })
}
const BAD_TIER: (StatusCode, &str) = (StatusCode::BAD_REQUEST, "tier must be efficient|high|lossless|hires|studio");

/// GET /hifi/link?url=<audio url> [&tier=] [&format=] [&t=] [&filters=] [&ttl=<seconds>]   -> {"path", "expiresAt"}
/// `path` opens without the password (see hifilink.rs)
async fn hifi_link(State(app): State<Arc<App>>, Query(q): Query<HashMap<String, String>>) -> Response {
    if !q.contains_key("url") { return (StatusCode::BAD_REQUEST, "missing &url=").into_response(); }
    if tier_of(&q).is_none() { return BAD_TIER.into_response(); }
    let (path, until) = app.hifi_links.make(&q, now_ms() / 1000);
    Json(json!({"path": path, "expiresAt": until * 1000})).into_response()
}

/// Who may open /hifi/stream: the Authorization header, or a link from /hifi/link. A link that does not work answers 403,
/// not 401: nobody guesses a password with it, so it must not count for the wrong-password lock.
fn may_stream(app: &App, h: &HeaderMap, q: &HashMap<String, String>) -> Result<(), Response> {
    const HOW: &str = "send the password in the Authorization header, or open a link from /hifi/link";
    let password = if h.contains_key("authorization") { presented(h) }
        else if q.contains_key("sig") {
            if app.hifi_links.good(q, now_ms() / 1000) { return Ok(()); }
            return Err((StatusCode::FORBIDDEN, "this link has run out, was changed, or is from before a restart: get a new one from /hifi/link").into_response());
        }
        else if let Some(key) = q.get("key") {
            if !app.hifi_url_key { return Err((StatusCode::FORBIDDEN, "the password is not accepted in the URL (?key=): use the Authorization header or a link from /hifi/link").into_response()); }
            key
        }
        else { "" };
    match app.auth.login(password) {
        auth::Login::Right => Ok(()),
        auth::Login::Wrong => Err((StatusCode::UNAUTHORIZED, HOW).into_response()),
        auth::Login::Busy => Err(login_busy()),
    }
}

/// GET /hifi/stream?url=<audio url>&tier=efficient|high|lossless|hires|studio
///                 [&format=flac|alac|wav] [&t=<start seconds>] [&filters=<url-encoded filters JSON>]
async fn hifi_stream(State(app): State<Arc<App>>, h: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Err(no) = may_stream(&app, &h, &q) { return no; }
    let Some(url) = q.get("url").cloned() else { return (StatusCode::BAD_REQUEST, "missing &url=").into_response() };
    let Some(tier) = tier_of(&q) else { return BAD_TIER.into_response() };
    let fmt = match q.get("format").map(|s| s.as_str()) {
        Some("alac") => Fmt::Alac, Some("wav") => Fmt::Wav, None if tier == Tier::Studio => Fmt::Wav, _ => Fmt::Flac,
    };
    let start_ms = q.get("t").and_then(|s| s.parse::<f64>().ok()).map(|s| (s * 1000.0) as i64).unwrap_or(0);
    let filters: Option<Value> = q.get("filters").and_then(|s| serde_json::from_str(s).ok());

    let ffmpeg_ok = tokio::task::spawn_blocking(|| hifi::capabilities().ffmpeg).await.unwrap_or(false);
    if !ffmpeg_ok { return (StatusCode::SERVICE_UNAVAILABLE, "ffmpeg is not installed on this server").into_response(); }
    let (mut ct, mut label) = hifi::content_type(tier, fmt);

    // Each stream = 1 decoder thread + 1 ffmpeg process. Cap them so a few listeners cannot starve the Discord audio shards.
    // The slot is held until the encode finishes (including when the client disconnects, which ends the write loop).
    let permit = match app.hifi_slots.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            app.hifi_wanted.note();   // a listener that takes nothing any more makes room, see hifiout.rs
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header("Retry-After", "5")
                .body(Body::from(format!("hi-fi streams busy (max {} at once), retry shortly", app.hifi_max)))
                .unwrap();
        }
    };

    let (tx, rx) = tokio::sync::mpsc::channel::<hifiout::Piece>(8);
    let out = hifiout::Out::new(tx, app.hifi_wanted.clone(), ct);
    let cut = out.cut();
    // The light and the max mode send MP3 as it is too. So they have to see the source before they can say what comes
    let (told, kind) = if hifi::mp3_as_it_is() && tier == Tier::High {
        let (t, k) = tokio::sync::oneshot::channel();
        (Some(Box::new(move |c, l| { let _ = t.send((c, l)); }) as hifi::Told), Some(k))
    } else { (None, None) };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;   // dropped when this closure ends
        let configure: Option<hifi::Configure> = filters.map(|f| {
            Box::new(move |c: &mut FilterChain| filters::apply(c, &f, 100)) as hifi::Configure
        });
        let opts = Opts { tier, fmt, start_ms, configure, told };
        match hifi::stream(&url, opts, Box::new(out.clone())) {
            Ok(i) => tracing::info!(icon = "🎧", easy = %say!(en: "Hi-fi stream finished ({size})", th: "ส่งเสียง Hi-fi จบแล้ว ({size})", es: "Transmisión hi-fi terminada ({size})", size = aw_engine::vlog::bytes(i.bytes_out)), "hifi done: {}->{} Hz, {} ch, {} bytes, filtered={}", i.in_rate, i.out_rate, i.channels, i.bytes_out, i.filtered),
            Err(e) => { tracing::warn!(icon = "❌", easy = %say!(en: "Hi-fi stream failed: {why}", th: "ส่งเสียง Hi-fi ไม่สำเร็จ: {why}", es: "Falló la transmisión hi-fi: {why}", why = say::why(&e.to_string())), "hifi failed: {e}"); out.send(Err(std::io::Error::other(e))); }
        }
    });
    if let Some(k) = kind { if let Ok(k) = k.await { (ct, label) = k; } }
    let body = hifiout::body(rx, cut);
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", ct)
        .header("X-AW-Codec", label)
        .header("Cache-Control", "no-store")
        .body(body)
        .unwrap()
}

// ------------------------------------------------------------------ SoundCloud diagnostics
/// GET /debug/sc?url=<soundcloud link>  -> which step works / fails
async fn debug_sc(State(app): State<Arc<App>>, h: HeaderMap, Query(q): Query<HashMap<String, String>>) -> (StatusCode, Json<Value>) {
    if !authed(&app, &h) { return unauthorized(); }
    let Some(url) = q.get("url").cloned() else { return (StatusCode::BAD_REQUEST, Json(json!({"error": "missing &url="}))) };
    (StatusCode::OK, Json(tokio::task::spawn_blocking(move || aw_engine::sources::soundcloud::diagnose(&url)).await
        .unwrap_or_else(|e| json!({"error": e.to_string()}))))
}
