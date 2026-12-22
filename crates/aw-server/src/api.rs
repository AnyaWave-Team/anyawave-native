//! Lavalink v4.2.x REST parity helpers: error body format, decodetracks, batch loadtracks,
//! route planner stubs and node statistics.
use axum::{body::Body, extract::{Query, Request}, http::{header, StatusCode}, middleware::Next, response::{IntoResponse, Response}, Json};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Mutex, time::Instant};

const MAX_DECODE: usize = 1000;
const MAX_BATCH: usize = 50;
const BATCH_PARALLEL: usize = 4;

/// Every 4xx / 5xx answer gets the same JSON shape Lavalink uses:
/// {timestamp, status, error, message, path}. Status and Retry-After are kept.
pub async fn error_format(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let res = next.run(req).await;
    let status = res.status();
    // remote plugin answers are passed through untouched
    if !(status.is_client_error() || status.is_server_error()) || path.starts_with("/v4/plugins/") { return res; }
    let (mut parts, body) = res.into_parts();
    let bytes = axum::body::to_bytes(body, 64 * 1024).await.unwrap_or_default();
    let message = match serde_json::from_slice::<Value>(&bytes) {
        Ok(v) => v["message"].as_str().or_else(|| v["error"].as_str()).unwrap_or("").to_string(),
        Err(_) => String::from_utf8_lossy(&bytes).into_owned(),
    };
    let reason = status.canonical_reason().unwrap_or("Error");
    let out = json!({"timestamp": crate::now_ms(), "status": status.as_u16(), "error": reason,
        "message": if message.is_empty() { reason } else { &message }, "path": path});
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/json"));
    Response::from_parts(parts, Body::from(out.to_string()))
}

pub fn decode_info(encoded: &str) -> Option<Value> {
    B64.decode(encoded.as_bytes()).ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .filter(|v| v.is_object() && v["uri"].is_string())
}

/// POST /v4/decodetracks  ["<encoded>", ...]
pub async fn decode_tracks(Json(list): Json<Vec<String>>) -> Response {
    if list.len() > MAX_DECODE { return (StatusCode::BAD_REQUEST, format!("at most {MAX_DECODE} tracks per request")).into_response(); }
    let mut out = Vec::with_capacity(list.len());
    for (i, enc) in list.iter().enumerate() {
        match decode_info(enc) {
            Some(info) => out.push(crate::make_track(info, json!({}))),
            None => return (StatusCode::BAD_REQUEST, format!("invalid encoded track at index {i}")).into_response(),
        }
    }
    Json(out).into_response()
}

/// AnyaWave extra: POST /v4/loadtracks  ["<identifier>", ...] -> results in the same order
pub async fn load_batch(Json(ids): Json<Vec<String>>) -> Response {
    use futures_util::StreamExt;
    if ids.is_empty() || ids.len() > MAX_BATCH { return (StatusCode::BAD_REQUEST, format!("send 1 to {MAX_BATCH} identifiers")).into_response(); }
    let out: Vec<Value> = futures_util::stream::iter(ids.into_iter().map(|id| async move {
        tokio::task::spawn_blocking(move || crate::load_identifier(&id)).await.unwrap_or_else(|e| crate::load_error(e.to_string()))
    })).buffered(BATCH_PARALLEL).collect().await;
    Json(out).into_response()
}

// AnyaWave has no IP rotation: answer exactly like a Lavalink node without a route planner.
pub async fn routeplanner_status() -> StatusCode { StatusCode::NO_CONTENT }
pub async fn routeplanner_free(Query(_q): Query<HashMap<String, String>>) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, "Can't access disabled route planner").into_response()
}

// ------------------------------------------------------------------ node statistics
fn proc_kb(file: &str, key: &str) -> u64 {
    std::fs::read_to_string(file).ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix(key).and_then(|r| r.split_whitespace().next()?.parse::<u64>().ok())))
        .unwrap_or(0)
}

pub fn memory() -> Value {
    let used = proc_kb("/proc/self/status", "VmRSS:") * 1024;
    let total = proc_kb("/proc/meminfo", "MemTotal:") * 1024;
    let free = proc_kb("/proc/meminfo", "MemAvailable:") * 1024;
    json!({"free": free, "used": used, "allocated": used, "reservable": total})
}

/// system load and this process's load, both 0..1
pub fn cpu() -> Value {
    static LAST: Mutex<Option<(Instant, u64, f64)>> = Mutex::new(None);
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let load1 = std::fs::read_to_string("/proc/loadavg").ok().and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok()).unwrap_or(0.0);
    // utime + stime are fields 14 and 15; count from after the ")" because the name may contain spaces
    let ticks = std::fs::read_to_string("/proc/self/stat").ok().and_then(|s| {
        let mut f = s.rsplit_once(')')?.1.split_whitespace().skip(11);
        Some(f.next()?.parse::<u64>().ok()? + f.next()?.parse::<u64>().ok()?)
    }).unwrap_or(0);
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let load = match *last {
        Some((t, _, v)) if t.elapsed().as_secs_f64() < 1.0 => v,
        Some((t, old, _)) => {
            let v = (ticks.saturating_sub(old) as f64 / hz / t.elapsed().as_secs_f64() / cores as f64).clamp(0.0, 1.0);
            *last = Some((Instant::now(), ticks, v));
            v
        }
        None => { *last = Some((Instant::now(), ticks, 0.0)); 0.0 }
    };
    json!({"cores": cores, "systemLoad": (load1 / cores as f64).clamp(0.0, 1.0), "lavalinkLoad": load})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decode_rejects_garbage() {
        assert!(decode_info("!!!").is_none());
        assert!(decode_info(&B64.encode("5")).is_none());
        assert!(decode_info(&B64.encode(r#"{"uri":"https://a.example/x.mp3"}"#)).is_some());
    }
}
