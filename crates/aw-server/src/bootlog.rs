//! The startup checklist. Readable in any log viewer (Render, Docker, journald).
//! Secrets are never printed here: only whether they are set, and their length/parameters.
//!
//! Two forms: every setting with its value (technical log), or only what somebody has to know, in their language (easy log,
//! see logging.rs). `easy` texts that are "" leave a line out of the second form.
use crate::logging::{easy, line};
use aw_engine::say;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

static FAILS: AtomicUsize = AtomicUsize::new(0);
const LINE: &str = "==============================================================";
const DASH: &str = "--------------------------------------------------------------";

pub fn banner() {
    let v = env!("CARGO_PKG_VERSION");
    if easy() { return println!("{}", line("🚀", &say!(en: "AnyaWave {v} is starting", th: "AnyaWave {v} กำลังเริ่มทำงาน", es: "AnyaWave {v} está arrancando"))); }
    println!("{LINE}");
    println!(" AnyaWave server {v} - starting up");
    println!("{LINE}");
}

/// a setting that is as it should be: nothing to read about in the easy log
pub fn ok(label: &str, detail: &str) { ok_say(label, detail, ""); }

pub fn ok_say(label: &str, detail: &str, say: &str) {
    if !easy() { println!(" [ OK ] {label:<36} {detail}"); } else if !say.is_empty() { println!("{}", line("✅", say)); }
}

pub fn warn(label: &str, detail: &str, say: &str) {
    if !easy() { println!(" [WARN] {label:<36} {detail}"); } else if !say.is_empty() { println!("{}", line("🟡", say)); }
}

/// the easy text for a setting that cannot be used
pub fn bad_value(name: &str, v: &str) -> String {
    say!(en: "{name}={v} is not valid, the usual value is used", th: "{name}={v} ใช้ไม่ได้ จะใช้ค่าปกติแทน", es: "{name}={v} no es válido, se usa el valor normal")
}

pub fn fail(label: &str, detail: &str, fix: &str, say: &str, say_fix: &str) {
    FAILS.fetch_add(1, Relaxed);
    if easy() {
        println!("{}", line("❌", say));
        println!("{}", line("🔧", &say!(en: "How to fix: {say_fix}", th: "วิธีแก้: {say_fix}", es: "Cómo arreglarlo: {say_fix}")));
        return;
    }
    println!(" [FAIL] {label:<36} {detail}");
    println!("        -> How to fix: {fix}");
}

/// Exit with code 1 if any `fail()` was reported. Call this once, after all checks have run,
/// so the operator sees every problem at once instead of one per restart.
pub fn abort_if_failed() {
    let n = FAILS.load(Relaxed);
    if n > 0 {
        if easy() {
            println!("{}", line("⛔", &say!(en: "The server did NOT start: {n} problem(s). Fix the lines marked ❌, then start it again", th: "เซิร์ฟเวอร์ไม่ได้เริ่มทำงาน: มีปัญหา {n} จุด แก้บรรทัดที่มี ❌ แล้วเปิดใหม่", es: "El servidor NO arrancó: {n} problema(s). Corrige las líneas con ❌ y vuelve a iniciarlo")));
            std::process::exit(1);
        }
        println!("{DASH}");
        println!(" STARTUP ABORTED: {n} problem(s) found. The server did NOT start.");
        println!(" Fix the [FAIL] lines above, then restart / redeploy.");
        println!("{DASH}");
        std::process::exit(1);
    }
}

/// Report one fatal problem and exit immediately.
pub fn fatal(label: &str, detail: &str, fix: &str, say: &str, say_fix: &str) -> ! {
    fail(label, detail, fix, say, say_fix);
    abort_if_failed();
    std::process::exit(1)
}

pub fn ready(addr: &str) {
    if easy() {
        let port = addr.rsplit(':').next().unwrap_or(addr);
        return println!("{}", line("✅", &say!(en: "Ready. Bots can connect to port {port}", th: "พร้อมใช้งาน บอทเชื่อมต่อได้ที่พอร์ต {port}", es: "Listo. Los bots pueden conectarse al puerto {port}")));
    }
    println!("{DASH}");
    println!(" READY: listening on {addr}");
    println!(" Lavalink clients: connect to this address and send your password.");
    println!("{DASH}");
}
