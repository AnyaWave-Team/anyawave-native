//! Plain-text startup checklist. Readable in any log viewer (Render, Docker, journald).
//! Secrets are never printed here: only whether they are set, and their length/parameters.
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

static FAILS: AtomicUsize = AtomicUsize::new(0);
const LINE: &str = "==============================================================";
const DASH: &str = "--------------------------------------------------------------";

pub fn banner() {
    println!("{LINE}");
    println!(" AnyaWave server {} - starting up", env!("CARGO_PKG_VERSION"));
    println!("{LINE}");
}

pub fn ok(label: &str, detail: &str) {
    println!(" [ OK ] {label:<36} {detail}");
}

pub fn warn(label: &str, detail: &str) {
    println!(" [WARN] {label:<36} {detail}");
}

pub fn fail(label: &str, detail: &str, fix: &str) {
    FAILS.fetch_add(1, Relaxed);
    println!(" [FAIL] {label:<36} {detail}");
    println!("        -> How to fix: {fix}");
}

/// Exit with code 1 if any `fail()` was reported. Call this once, after all checks have run,
/// so the operator sees every problem at once instead of one per restart.
pub fn abort_if_failed() {
    let n = FAILS.load(Relaxed);
    if n > 0 {
        println!("{DASH}");
        println!(" STARTUP ABORTED: {n} problem(s) found. The server did NOT start.");
        println!(" Fix the [FAIL] lines above, then restart / redeploy.");
        println!("{DASH}");
        std::process::exit(1);
    }
}

/// Report one fatal problem and exit immediately.
pub fn fatal(label: &str, detail: &str, fix: &str) -> ! {
    fail(label, detail, fix);
    abort_if_failed();
    std::process::exit(1)
}

pub fn ready(addr: &str) {
    println!("{DASH}");
    println!(" READY: listening on {addr}");
    println!(" Lavalink clients: connect to this address and send your password.");
    println!("{DASH}");
}
