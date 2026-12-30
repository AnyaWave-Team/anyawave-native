//! The HTTP connections. `axum::serve` waits without end for a request that does not come, and takes as many connections
//! as there are. Each of them holds a file descriptor, and the songs need those too. So here a connection has to ask for
//! something soon, may rest only for a while between two requests, and there is a limit to how many there are.
use aw_engine::say;
use axum::{body::Body, extract::ConnectInfo, http::Request, Router};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{
    net::SocketAddr,
    pin::pin,
    sync::{atomic::{AtomicBool, Ordering::Relaxed}, Arc},
    time::{Duration, Instant},
};
use tokio::{net::{TcpListener, TcpStream}, sync::{OwnedSemaphorePermit, Semaphore}};
use tower::ServiceExt;

#[derive(Clone, Copy)]
pub struct Limits {
    /// the first request has to be here by then, all of its header
    pub first: Duration,
    /// and the next one. Proxies keep a connection open for up to two minutes and are surprised when it is closed before.
    pub next: Duration,
    /// connections at once. A WebSocket is not counted once it is open: who has one knows the password.
    pub most: usize,
}

/// Lets this process open as many files as the system allows it to, and keeps half of them for the music.
pub fn limits() -> Limits {
    let files = open_files().unwrap_or(1024);
    Limits { first: Duration::from_secs(20), next: Duration::from_secs(150), most: (files / 2).clamp(64, 10_000) as usize }
}

/// the most files this process can have open, after asking for more
#[cfg(unix)]
fn open_files() -> Option<u64> {
    let mut l = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) } != 0 { return None; }
    let before = l.rlim_cur;
    l.rlim_cur = l.rlim_max.min(65_536).max(before);
    let now = if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &l) } == 0 { l.rlim_cur } else { before };
    #[allow(clippy::useless_conversion)]   // not the same type everywhere
    now.try_into().ok()
}
#[cfg(not(unix))]
fn open_files() -> Option<u64> { None }

/// Serve `app` until the program ends.
pub async fn run(listener: TcpListener, app: Router, limits: Limits) {
    let slots = Arc::new(Semaphore::new(limits.most));
    let mut told: Option<Instant> = None;
    loop {
        let (stream, from) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                use std::io::ErrorKind::{ConnectionAborted, ConnectionRefused, ConnectionReset};
                // that one is gone, the next can be fine. Anything else (no file descriptor left) needs a moment
                if !matches!(e.kind(), ConnectionAborted | ConnectionRefused | ConnectionReset) {
                    tracing::warn!(easy = %say!(en: "New connections have to wait: {e}", th: "การเชื่อมต่อใหม่ต้องรอก่อน: {e}", es: "Las conexiones nuevas tienen que esperar: {e}"), "http: accept failed: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                continue;
            }
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            if told.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                told = Some(Instant::now());
                tracing::warn!(easy = %say!(en: "Too many connections ({n}), new ones are refused for now", th: "มีการเชื่อมต่อมากเกินไป ({n}) ขอปฏิเสธรายใหม่ชั่วคราว", es: "Demasiadas conexiones ({n}), por ahora se rechazan las nuevas", n = limits.most), "http: {} connections are open, new ones are refused", limits.most);
            }
            continue;
        };
        tokio::spawn(connection(stream, from, app.clone(), limits, slot));
    }
}

async fn connection(stream: TcpStream, from: SocketAddr, app: Router, limits: Limits, _slot: OwnedSemaphorePermit) {
    let asked = Arc::new(AtomicBool::new(false));
    let seen = asked.clone();
    let service = service_fn(move |req: Request<Incoming>| {
        seen.store(true, Relaxed);
        let mut req = req.map(Body::new);
        req.extensions_mut().insert(ConnectInfo(from));
        app.clone().oneshot(req)
    });
    let mut conn = pin!(http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.next)
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades());   // the WebSockets
    // an error only says that the other side left in the middle of something
    if tokio::time::timeout(limits.first, conn.as_mut()).await.is_err() && asked.load(Relaxed) { let _ = conn.await; }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const ASK: &[u8] = b"GET /who HTTP/1.1\r\nHost: a\r\n\r\n";
    fn ms(n: u64) -> Duration { Duration::from_millis(n) }

    async fn start(limits: Limits) -> SocketAddr {
        let app = Router::new()
            .route("/who", get(|ConnectInfo(a): ConnectInfo<SocketAddr>| async move { a.ip().to_string() }))
            .route("/long", get(|| async {
                let parts = futures_util::stream::unfold(0, |i| async move {
                    tokio::time::sleep(ms(100)).await;
                    (i < 8).then(|| (Ok::<_, std::io::Error>("part "), i + 1))
                });
                Body::from_stream(parts)
            }));
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = l.local_addr().unwrap();
        tokio::spawn(run(l, app, limits));
        at
    }

    /// what comes until the server closes the connection, and after how long that was
    async fn rest(c: &mut TcpStream) -> (String, Duration) {
        let (t, mut v) = (Instant::now(), Vec::new());
        let _ = tokio::time::timeout(Duration::from_secs(10), c.read_to_end(&mut v)).await.expect("still open");
        (String::from_utf8_lossy(&v).into_owned(), t.elapsed())
    }

    async fn answer(c: &mut TcpStream) -> String {
        c.write_all(ASK).await.unwrap();
        let mut b = [0u8; 1024];
        let n = tokio::time::timeout(Duration::from_secs(5), c.read(&mut b)).await.expect("no answer").unwrap();
        String::from_utf8_lossy(&b[..n]).into_owned()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn who_does_not_ask_in_time_is_let_go() {
        let at = start(Limits { first: ms(300), next: ms(5000), most: 10 }).await;
        for said in [&b""[..], &ASK[..20]] {
            let mut c = TcpStream::connect(at).await.unwrap();
            c.write_all(said).await.unwrap();
            let (_, took) = rest(&mut c).await;
            assert!(took >= ms(200) && took < ms(3000), "{took:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_may_rest_between_two_requests_but_not_for_ever() {
        let at = start(Limits { first: ms(200), next: ms(1200), most: 10 }).await;
        let mut c = TcpStream::connect(at).await.unwrap();
        let a = answer(&mut c).await;
        assert!(a.starts_with("HTTP/1.1 200") && a.ends_with("127.0.0.1"), "{a}");
        tokio::time::sleep(ms(600)).await;   // longer than the first request may take
        assert!(answer(&mut c).await.starts_with("HTTP/1.1 200"));
        let (_, took) = rest(&mut c).await;
        assert!(took >= ms(900) && took < ms(4000), "{took:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_long_answer_is_not_cut_off() {
        let at = start(Limits { first: ms(200), next: ms(300), most: 10 }).await;
        let mut c = TcpStream::connect(at).await.unwrap();
        c.write_all(b"GET /long HTTP/1.1\r\nHost: a\r\n\r\n").await.unwrap();
        let (text, _) = rest(&mut c).await;
        assert_eq!(text.matches("part ").count(), 8, "{text}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn there_is_a_limit_and_a_free_place_is_used_again() {
        let at = start(Limits { first: ms(5000), next: ms(5000), most: 1 }).await;
        let mut one = TcpStream::connect(at).await.unwrap();
        assert!(answer(&mut one).await.starts_with("HTTP/1.1 200"));
        let mut two = TcpStream::connect(at).await.unwrap();
        assert!(rest(&mut two).await.0.is_empty());
        drop(one);
        tokio::time::sleep(ms(200)).await;
        let mut three = TcpStream::connect(at).await.unwrap();
        assert!(answer(&mut three).await.starts_with("HTTP/1.1 200"));
    }
}
