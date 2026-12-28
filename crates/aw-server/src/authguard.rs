//! Wrong-password protection: after too many wrong passwords from one address, answer 429 for a while.
//!
//! How it works: a middleware around the whole router. Before the request reaches the real handler it checks
//! whether the caller's address is locked (-> 429 with a Retry-After header, no password work is done at all).
//! After the handler it looks at the answer: 401 = wrong password -> counted.
//! Failures are forgotten after 10 minutes of quiet. (A successful request does NOT clear them: some endpoints
//! such as /version are public, so a success there would let an attacker reset the counter.)
//!
//! Defaults (change with environment variables / application.yml):
//!   AW_AUTH_MAX_FAILS  5     wrong passwords allowed within 10 minutes
//!   AW_AUTH_LOCK_SECS  300   first lock = 5 minutes; every repeat doubles it, up to 1 hour
//!
//! Address of the caller: the LAST entry of X-Forwarded-For (the one the platform's own proxy added, so a client
//! cannot dodge the limit by sending a fake header), else the peer address, else one shared bucket.
use aw_engine::say;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(600);
const MAX_LOCK: Duration = Duration::from_secs(3600);
const MAX_TRACKED: usize = 10_000;

struct Entry {
    fails: u32,
    first: Instant,
    last: Instant,
    strikes: u32,
    locked_until: Option<Instant>,
}

pub struct LoginGuard {
    max_fails: u32,
    base_lock: Duration,
    map: Mutex<HashMap<String, Entry>>,
}

fn env_num(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok()).filter(|n| *n > 0).unwrap_or(default)
}

impl LoginGuard {
    pub fn from_env() -> Self {
        LoginGuard {
            max_fails: env_num("AW_AUTH_MAX_FAILS", 5).min(1000) as u32,
            base_lock: Duration::from_secs(env_num("AW_AUTH_LOCK_SECS", 300).min(MAX_LOCK.as_secs())),
            map: Mutex::new(HashMap::new()),
        }
    }

    /// Err(seconds to wait) while the address is locked
    pub fn check(&self, ip: &str) -> Result<(), u64> {
        let now = Instant::now();
        let g = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(until) = g.get(ip).and_then(|e| e.locked_until) {
            let rem = until.saturating_duration_since(now);
            if !rem.is_zero() {
                return Err(rem.as_secs() + if rem.subsec_nanos() > 0 { 1 } else { 0 });
            }
        }
        Ok(())
    }

    /// a wrong password
    pub fn fail(&self, ip: &str) {
        let now = Instant::now();
        let mut g = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if g.len() >= MAX_TRACKED {
            // forget quiet addresses so the table cannot grow without limit
            g.retain(|_, e| e.locked_until.map(|u| u > now).unwrap_or(false) || now.saturating_duration_since(e.last) < WINDOW);
            if g.len() >= MAX_TRACKED { return; }
        }
        let e = g.entry(ip.to_string()).or_insert(Entry { fails: 0, first: now, last: now, strikes: 0, locked_until: None });
        if now.saturating_duration_since(e.last) > MAX_LOCK { e.strikes = 0; }
        if now.saturating_duration_since(e.first) > WINDOW { e.fails = 0; e.first = now; }
        e.last = now;
        e.fails += 1;
        if e.fails >= self.max_fails {
            e.strikes = e.strikes.saturating_add(1);
            let shift = e.strikes.saturating_sub(1).min(10);
            let lock = self.base_lock.saturating_mul(1u32 << shift).min(MAX_LOCK);
            e.locked_until = Some(now + lock);
            e.fails = 0;
            e.first = now;
            tracing::warn!(icon = "🔒", easy = %say!(en: "{ip} is locked out for {s} seconds after {n} wrong passwords", th: "ล็อก {ip} ไว้ {s} วินาที เพราะใส่รหัสผ่านผิด {n} ครั้ง", es: "{ip} queda bloqueada {s} segundos tras {n} contraseñas incorrectas", s = lock.as_secs(), n = self.max_fails), "auth: {ip} locked for {} s after {} wrong passwords", lock.as_secs(), self.max_fails);
        }
    }
}

fn guard() -> &'static LoginGuard {
    static G: OnceLock<LoginGuard> = OnceLock::new();
    G.get_or_init(LoginGuard::from_env)
}

/// one line for the startup checklist
pub fn describe() -> String {
    let g = guard();
    format!("{} wrong passwords in 10 min -> HTTP 429 for {} s (doubles each time, max 1 h)", g.max_fails, g.base_lock.as_secs())
}

/// X-Forwarded-For is only trusted when the peer is on a private network (= a reverse proxy),
/// otherwise a direct client could send a fake header and dodge the limit.
fn client_ip(req: &Request) -> String {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
    if !peer.is_some_and(aw_engine::sources::net::is_public) {
        if let Some(last) = req.headers().get("x-forwarded-for").and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit(',').next()).map(str::trim).filter(|s| !s.is_empty()) {
            return last.to_string();
        }
    }
    peer.map(|p| p.to_string()).unwrap_or_else(|| "unknown".to_string())
}

fn too_many(wait: u64) -> Response {
    let body = format!(r#"{{"status":429,"error":"Too Many Requests","message":"Too many wrong passwords. Try again in {wait} seconds."}}"#);
    let mut r = Response::new(Body::from(body));
    *r.status_mut() = StatusCode::TOO_MANY_REQUESTS;
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Ok(v) = HeaderValue::from_str(&wait.to_string()) {
        r.headers_mut().insert(header::RETRY_AFTER, v);
    }
    r
}

/// the middleware: `.layer(axum::middleware::from_fn(authguard::login_guard))`
pub async fn login_guard(req: Request, next: Next) -> Response {
    let ip = client_ip(&req);
    let g = guard();
    if let Err(wait) = g.check(&ip) {
        return too_many(wait);
    }
    let res = next.run(req).await;
    if res.status() == StatusCode::UNAUTHORIZED {
        g.fail(&ip);
    }
    res
}
