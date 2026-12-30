//! Lavalink password check. Two ways to set the server password, and ONE of them is required:
//!
//!   1) AW_PASSWORD       = <your password>      plain text, like the normal Lavalink `password:` setting.
//!   2) AW_PASSWORD_HASH  = $argon2id$v=19$...    Argon2id hash (PHC string, random salt inside). Safer:
//!      the real password is never stored on the server.
//!
//! If NEITHER is set (or the one you set is invalid), the server refuses to start. There is no default
//! password and no automatic password. If BOTH are set, the hash wins and AW_PASSWORD is ignored (with a warning).
//!
//! ---------------------------------------------------------------- mode 1: plain text
//!   AW_PASSWORD=<password>
//!   - Empty / spaces only / the well-known Lavalink default `youshallnotpass` are refused.
//!   - Under 20 characters only gives a warning.
//!   - The password is kept in memory only as a randomly keyed HMAC digest (not as text), and every login is
//!     compared in constant time. AW_PEPPER is not used in this mode (it is ignored with a warning).
//!   - Remember: the password is visible to anyone who can read your environment variables / hosting dashboard.
//!
//! ---------------------------------------------------------------- mode 2: Argon2id hash
//!   AW_PASSWORD_HASH = $argon2id$v=19$m=65536,t=3,p=1$<salt>$<hash>
//!   AW_PEPPER is OPTIONAL. If you set it, it is fed to Argon2 as its "secret" input, so a leaked hash alone
//!   (without the pepper) cannot be used to test password guesses offline. If unset, the hash is a plain
//!   standard Argon2id hash (still strong, random salt inside).
//!
//!   Make a hash:
//!     printf '%s' '<password>' | aw-server --make-hash                                  (no pepper)
//!     printf '%s' '<password>' | AW_PEPPER=<random, >= 16 chars> aw-server --make-hash   (with pepper)
//!   -> put the printed `$argon2id$...` string in AW_PASSWORD_HASH (wrap it in single quotes in a shell:
//!      it contains `$`), and put the same password in your Lavalink client.
//!   The pepper used to create the hash must be used at runtime too: adding, removing or changing
//!   AW_PEPPER later invalidates the hash (every login fails), so generate a new hash.
//!
//! Lavalink clients always send the password in plaintext over the wire: run the server over HTTPS/WSS.
//!
//! Speed (hash mode): Argon2id is slow on purpose (~100+ ms). The first correct login pays that cost once;
//! the server then remembers a per-process, randomly-keyed HMAC of the correct password in memory, so every
//! later request is checked in microseconds (and wrong passwords are rejected without running Argon2).
use aw_engine::say;
use argon2::{password_hash::PasswordHash, Algorithm, Argon2, Params, Version};
use base64::{engine::general_purpose::STANDARD_NO_PAD as B64, Engine};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::sync::{atomic::{AtomicUsize, Ordering::SeqCst}, Mutex, OnceLock};
use std::time::Instant;
use subtle::ConstantTimeEq;

use crate::bootlog;

type HmacSha256 = Hmac<Sha256>;

const MIN_PEPPER: usize = 16;
const MIN_PASSWORD: usize = 20;
const MAX_PRESENTED: usize = 1024;
/// The password every Lavalink tutorial uses. Treated as "no password" and refused.
const WELL_KNOWN_DEFAULT: &str = "youshallnotpass";

// Parameters used by `--make-hash` (OWASP-style: strong, still fine on a small server).
const HASH_M_KIB: u32 = 65_536; // 64 MiB
const HASH_T: u32 = 3;
const HASH_P: u32 = 1;
const HASH_LEN: usize = 32;
// Floor / ceiling accepted at startup, so a weak or absurd hash is refused with a clear message.
const MIN_M_KIB: u32 = 19_456; // 19 MiB
const MIN_T: u32 = 2;
const MAX_M_KIB: u32 = 1_048_576; // 1 GiB

const FIX_NONE: &str = "set ONE of these environment variables: AW_PASSWORD=<your password> (plain text, simplest) \
or AW_PASSWORD_HASH=<argon2id hash> (safer). To make a hash: printf '%s' 'YOUR_PASSWORD' | aw-server --make-hash   \
(add AW_PEPPER=... in front if you use a pepper), then put the printed $argon2id$... line in AW_PASSWORD_HASH.";
const FIX_PEPPER: &str = "use a pepper of at least 16 characters, or remove AW_PEPPER entirely (it is optional). \
If you change it, you must create a new hash.";
const FIX_HASH: &str = "AW_PASSWORD_HASH must be the whole $argon2id$... line printed by: \
printf '%s' 'YOUR_PASSWORD' | aw-server --make-hash   (add AW_PEPPER=... in front if you use a pepper). \
Wrap it in single quotes in a shell: it contains $. Or remove it and use AW_PASSWORD (plain text) instead.";
const FIX_PLAIN: &str = "set AW_PASSWORD to your own password (not empty, not 'youshallnotpass', at most 1024 characters). \
20+ random characters is recommended. Or use AW_PASSWORD_HASH (Argon2id) instead.";

pub struct HashInfo {
    pub version: u32,
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
}

enum Method {
    /// AW_PASSWORD: only a keyed digest of the password is kept, never the text itself.
    Plain { digest: [u8; 32] },
    /// AW_PASSWORD_HASH (+ optional AW_PEPPER)
    Argon2 {
        pepper: Vec<u8>, // empty = no pepper
        phc: String,
        fast: OnceLock<[u8; 32]>,
        slow_gate: Mutex<()>,
        /// logins at the gate, the one inside too
        waiting: AtomicUsize,
    },
}

/// Logins that may wait for the slow check. It takes 0.1 s and more each, one after the other: with more of them the right
/// password would wait for minutes behind the wrong ones.
const MAX_WAITING: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Login {
    Right,
    Wrong,
    /// not looked at: too many are waiting. It says nothing about the password.
    Busy,
}

/// one of the places at the gate, free again when dropped
struct Place<'a>(&'a AtomicUsize);
impl<'a> Place<'a> {
    fn take(n: &'a AtomicUsize) -> Option<Self> {
        let p = Place(n);
        (n.fetch_add(1, SeqCst) < MAX_WAITING).then_some(p)
    }
}
impl Drop for Place<'_> {
    fn drop(&mut self) { self.0.fetch_sub(1, SeqCst); }
}

pub struct Auth {
    session_key: [u8; 32],
    method: Method,
}

// ------------------------------------------------------------------ helpers
fn hash_raw(pepper: &[u8], params: Params, version: Version, pw: &[u8], salt: &[u8], out_len: usize) -> Result<Vec<u8>, String> {
    let a = Argon2::new_with_secret(pepper, Algorithm::Argon2id, version, params)
        .map_err(|e| format!("Argon2 setup failed: {e}"))?;
    let mut out = vec![0u8; out_len];
    a.hash_password_into(pw, salt, &mut out).map_err(|e| format!("Argon2 failed: {e}"))?;
    Ok(out)
}

fn fast_digest(key: &[u8], pw: &[u8]) -> [u8; 32] {
    // HMAC accepts keys of any length, so new_from_slice cannot fail here.
    let mut m = HmacSha256::new_from_slice(key).expect("hmac accepts any key length");
    m.update(pw);
    m.finalize().into_bytes().into()
}

/// Run a CPU-heavy closure without stalling the async workers (when inside a multi-thread runtime).
fn run_blocking<T>(f: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(h) if h.runtime_flavor() == RuntimeFlavor::MultiThread => tokio::task::block_in_place(f),
        _ => f(),
    }
}

fn hash_to_phc(pepper: &[u8], pw: &str) -> Result<String, String> {
    let mut salt = [0u8; 16];
    getrandom::getrandom(&mut salt).map_err(|e| format!("could not get random salt: {e}"))?;
    let params = Params::new(HASH_M_KIB, HASH_T, HASH_P, Some(HASH_LEN)).map_err(|e| format!("bad Argon2 parameters: {e}"))?;
    let out = hash_raw(pepper, params, Version::V0x13, pw.as_bytes(), &salt, HASH_LEN)?;
    Ok(format!("$argon2id$v=19$m={HASH_M_KIB},t={HASH_T},p={HASH_P}${}${}", B64.encode(salt), B64.encode(out)))
}

/// Validate an AW_PASSWORD_HASH value (format, algorithm, strength). Does not need the pepper.
fn inspect(phc: &str) -> Result<HashInfo, String> {
    let ph = PasswordHash::new(phc).map_err(|e| {
        format!("not a valid Argon2 hash ({e}); it must look like $argon2id$v=19$m=...,t=...,p=...$salt$hash")
    })?;
    if ph.algorithm.as_str() != "argon2id" {
        return Err(format!("algorithm is '{}', but it must be argon2id", ph.algorithm));
    }
    if ph.salt.is_none() || ph.hash.is_none() {
        return Err("the hash string is incomplete (salt or hash part is missing)".into());
    }
    let version = Version::try_from(ph.version.unwrap_or(0x13)).map_err(|_| "unsupported Argon2 version".to_string())?;
    let params = Params::try_from(&ph).map_err(|e| format!("invalid Argon2 parameters ({e})"))?;
    if params.m_cost() < MIN_M_KIB {
        return Err(format!("memory cost {} KiB is too weak (minimum {MIN_M_KIB} KiB)", params.m_cost()));
    }
    if params.t_cost() < MIN_T {
        return Err(format!("iteration count {} is too weak (minimum {MIN_T})", params.t_cost()));
    }
    if params.m_cost() > MAX_M_KIB {
        return Err(format!("memory cost {} KiB is above the {MAX_M_KIB} KiB safety limit", params.m_cost()));
    }
    Ok(HashInfo { version: version as u32, m_kib: params.m_cost(), t: params.t_cost(), p: params.p_cost() })
}

/// One full Argon2id verification against the stored PHC string.
fn verify_argon2(pepper: &[u8], phc: &str, pw: &str) -> bool {
    let Ok(ph) = PasswordHash::new(phc) else { return false };
    let (Some(salt), Some(expected)) = (ph.salt, ph.hash) else { return false };
    let Ok(params) = Params::try_from(&ph) else { return false };
    let version = ph.version.and_then(|v| Version::try_from(v).ok()).unwrap_or(Version::V0x13);
    let mut sb = [0u8; 64];
    let Ok(salt_bytes) = salt.decode_b64(&mut sb) else { return false };
    let Ok(out) = hash_raw(pepper, params, version, pw.as_bytes(), salt_bytes, expected.len()) else { return false };
    bool::from(out.as_slice().ct_eq(expected.as_bytes()))
}

/// Problems that make an AW_PASSWORD value unusable (the server must not start): the technical text and the easy one.
/// None = acceptable.
fn plain_error(pw: &str) -> Option<(String, String)> {
    if pw.trim().is_empty() {
        return Some(("it is empty or only spaces".into(), say!(en: "it is empty", th: "รหัสว่างเปล่า", es: "está vacía")));
    }
    if pw.len() > MAX_PRESENTED {
        return Some((format!("it is too long ({} bytes, maximum {MAX_PRESENTED})", pw.len()), say!(en: "it is too long", th: "รหัสยาวเกินไป", es: "es demasiado larga")));
    }
    if pw.eq_ignore_ascii_case(WELL_KNOWN_DEFAULT) {
        return Some((format!("'{WELL_KNOWN_DEFAULT}' is the well-known Lavalink default, anyone can guess it"),
            say!(en: "everybody knows '{WELL_KNOWN_DEFAULT}', it is the Lavalink default", th: "'{WELL_KNOWN_DEFAULT}' เป็นรหัสเริ่มต้นของ Lavalink ที่ใครๆ ก็รู้", es: "todos conocen '{WELL_KNOWN_DEFAULT}', es la de Lavalink por defecto")));
    }
    None
}

fn new_session_key() -> [u8; 32] {
    let mut k = [0u8; 32];
    getrandom::getrandom(&mut k).expect("OS random generator unavailable");
    k
}

impl Auth {
    fn build_hash(pepper: Vec<u8>, phc: String) -> Self {
        Self {
            session_key: new_session_key(),
            method: Method::Argon2 { pepper, phc, fast: OnceLock::new(), slow_gate: Mutex::new(()), waiting: AtomicUsize::new(0) },
        }
    }

    fn build_plain(pw: &str) -> Self {
        let session_key = new_session_key();
        let digest = fast_digest(&session_key, pw.as_bytes());
        Self { session_key, method: Method::Plain { digest } }
    }

    /// Check a presented password (constant-time compare).
    /// Plain mode: one HMAC. Hash mode: Argon2id on the first correct login only, then one HMAC.
    pub fn login(&self, presented: &str) -> Login {
        let answer = |right: bool| if right { Login::Right } else { Login::Wrong };
        if presented.is_empty() || presented.len() > MAX_PRESENTED {
            return Login::Wrong;
        }
        // Both sides are 32-byte keyed digests, so the compare time does not depend on the password length.
        let f = fast_digest(&self.session_key, presented.as_bytes());
        match &self.method {
            Method::Plain { digest } => answer(f.as_slice().ct_eq(digest.as_slice()).into()),
            Method::Argon2 { pepper, phc, fast, slow_gate, waiting } => {
                let known = || fast.get().map(|k| answer(f.as_slice().ct_eq(k.as_slice()).into()));
                if let Some(a) = known() { return a; }
                // Slow path (nobody has logged in correctly yet): one Argon2 run at a time.
                let Some(_place) = Place::take(waiting) else { return Login::Busy };
                // to wait at the gate blocks as much as the check does
                run_blocking(|| {
                    let _gate = slow_gate.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(a) = known() { return a; }
                    let right = verify_argon2(pepper, phc, presented);
                    if right { let _ = fast.set(f); }
                    answer(right)
                })
            }
        }
    }

    pub fn check(&self, presented: &str) -> bool { self.login(presented) == Login::Right }
}

// ------------------------------------------------------------------ startup
/// Reads AW_PASSWORD / AW_PASSWORD_HASH (/ AW_PEPPER) and prints one readable line for each.
/// Nothing set, or anything invalid = None; the caller then calls `bootlog::abort_if_failed()` and the
/// server does not start.
pub fn from_env_checked() -> Option<Auth> {
    if std::env::var("AW_PASSWORD_DIGEST").is_ok() {
        bootlog::warn("Old variable (AW_PASSWORD_DIGEST)", "ignored (old HMAC format); you can delete it",
            &say!(en: "AW_PASSWORD_DIGEST is no longer used, you can delete it", th: "ไม่ใช้ AW_PASSWORD_DIGEST แล้ว ลบได้เลย", es: "AW_PASSWORD_DIGEST ya no se usa, puedes borrarlo"));
    }

    let hash_env = std::env::var("AW_PASSWORD_HASH").ok().map(|h| h.trim().to_string()).filter(|h| !h.is_empty());
    let plain_env = std::env::var("AW_PASSWORD").ok().filter(|p| !p.is_empty());

    match (hash_env, plain_env) {
        (None, None) => {
            bootlog::fail("Password (AW_PASSWORD / AW_PASSWORD_HASH)", "no password is set", FIX_NONE,
                &say!(en: "No password is set", th: "ยังไม่ได้ตั้งรหัสผ่าน", es: "No hay contraseña configurada"),
                &say!(en: "set AW_PASSWORD to a password of your own (20 characters or more)", th: "ตั้ง AW_PASSWORD เป็นรหัสผ่านของคุณเอง (20 ตัวอักษรขึ้นไป)", es: "pon en AW_PASSWORD una contraseña tuya (20 caracteres o más)"));
            None
        }
        (Some(h), plain) => {
            if plain.is_some() {
                bootlog::warn("Password (AW_PASSWORD)", "ignored: AW_PASSWORD_HASH is set and takes priority",
                    &say!(en: "AW_PASSWORD is not used, because AW_PASSWORD_HASH is set too", th: "ไม่ได้ใช้ AW_PASSWORD เพราะตั้ง AW_PASSWORD_HASH ไว้ด้วย", es: "AW_PASSWORD no se usa, porque AW_PASSWORD_HASH también está puesto"));
            }
            from_hash_env(&h)
        }
        (None, Some(p)) => from_plain_env(&p),
    }
}

/// Mode 1: AW_PASSWORD (plain text).
fn from_plain_env(pw: &str) -> Option<Auth> {
    if std::env::var("AW_PEPPER").map(|p| !p.is_empty()).unwrap_or(false) {
        bootlog::warn("Pepper (AW_PEPPER)", "ignored: a pepper only works with AW_PASSWORD_HASH",
            &say!(en: "AW_PEPPER is not used, it only works with AW_PASSWORD_HASH", th: "ไม่ได้ใช้ AW_PEPPER เพราะใช้ได้กับ AW_PASSWORD_HASH เท่านั้น", es: "AW_PEPPER no se usa, solo funciona con AW_PASSWORD_HASH"));
    }
    if let Some((detail, why)) = plain_error(pw) {
        bootlog::fail("Password (AW_PASSWORD)", &detail, FIX_PLAIN,
            &say!(en: "The password in AW_PASSWORD cannot be used ({why})", th: "ใช้รหัสผ่านใน AW_PASSWORD ไม่ได้ ({why})", es: "La contraseña de AW_PASSWORD no sirve ({why})"),
            &say!(en: "choose another one, 20 random characters or more", th: "เลือกรหัสใหม่ แบบสุ่ม 20 ตัวอักษรขึ้นไป", es: "elige otra, de 20 caracteres al azar o más"));
        return None;
    }
    let n = pw.chars().count();
    if pw != pw.trim() {
        bootlog::warn("Password (AW_PASSWORD)", "starts or ends with a space: your Lavalink client must send exactly the same text",
            &say!(en: "The password starts or ends with a space, the bot has to send that space too", th: "รหัสผ่านมีช่องว่างอยู่หัวหรือท้าย บอทต้องส่งช่องว่างนั้นมาด้วย", es: "La contraseña empieza o termina con un espacio, el bot también debe enviarlo"));
    }
    if n < MIN_PASSWORD {
        bootlog::warn("Password (AW_PASSWORD)", &format!("only {n} characters; {MIN_PASSWORD}+ random characters is recommended"),
            &say!(en: "The password is short ({n} characters), {MIN_PASSWORD} or more are safer", th: "รหัสผ่านสั้น ({n} ตัวอักษร) ควรใช้ {MIN_PASSWORD} ตัวขึ้นไป", es: "La contraseña es corta ({n} caracteres), es más seguro usar {MIN_PASSWORD} o más"));
    } else {
        bootlog::ok("Password (AW_PASSWORD)", &format!("set, {n} characters"));
    }
    bootlog::warn("Password storage", "plain text in the environment variable (AW_PASSWORD_HASH is safer)", "");
    let auth = Auth::build_plain(pw);
    bootlog::ok_say("Authentication", "ready (plain-text password; kept in memory only as a keyed digest)",
        &say!(en: "Password is set", th: "ตั้งรหัสผ่านแล้ว", es: "Contraseña configurada"));
    Some(auth)
}

/// Mode 2: AW_PASSWORD_HASH (+ optional AW_PEPPER).
fn from_hash_env(phc: &str) -> Option<Auth> {
    // Pepper is optional: unset/empty = no pepper. If it is set, it must be long enough.
    let pepper: Option<Vec<u8>> = match std::env::var("AW_PEPPER") {
        Ok(p) if p.chars().count() >= MIN_PEPPER => {
            bootlog::ok("Pepper (AW_PEPPER)", &format!("set, {} characters", p.chars().count()));
            Some(p.into_bytes())
        }
        Ok(p) if !p.is_empty() => {
            bootlog::fail("Pepper (AW_PEPPER)", &format!("too short ({} characters, need {MIN_PEPPER}+)", p.chars().count()), FIX_PEPPER,
                &say!(en: "AW_PEPPER is too short", th: "AW_PEPPER สั้นเกินไป", es: "AW_PEPPER es demasiado corto"),
                &say!(en: "use {MIN_PEPPER} characters or more and make a new password hash, or remove AW_PEPPER", th: "ใช้ {MIN_PEPPER} ตัวอักษรขึ้นไปแล้วสร้างแฮชรหัสผ่านใหม่ หรือลบ AW_PEPPER ออก", es: "usa {MIN_PEPPER} caracteres o más y crea un hash nuevo, o quita AW_PEPPER"));
            None
        }
        _ => {
            bootlog::warn("Pepper (AW_PEPPER)", "not set (optional): running without a pepper", "");
            Some(Vec::new())
        }
    };

    let info = match inspect(phc) {
        Ok(i) => {
            bootlog::ok(
                "Password hash (AW_PASSWORD_HASH)",
                &format!("valid Argon2id (v={}, memory {} MiB, iterations {}, parallelism {})", i.version, i.m_kib / 1024, i.t, i.p),
            );
            Some(i)
        }
        Err(e) => {
            bootlog::fail("Password hash (AW_PASSWORD_HASH)", &e, FIX_HASH,
                &say!(en: "AW_PASSWORD_HASH is not an argon2id hash that this server accepts", th: "AW_PASSWORD_HASH ไม่ใช่แฮช argon2id ที่เซิร์ฟเวอร์นี้รับ", es: "AW_PASSWORD_HASH no es un hash argon2id que este servidor acepte"),
                &say!(en: "copy the whole line that begins with $argon2id$, printed by: printf '%s' 'YOUR_PASSWORD' | aw-server --make-hash", th: "คัดลอกทั้งบรรทัดที่ขึ้นต้นด้วย $argon2id$ จากคำสั่ง: printf '%s' 'รหัสผ่านของคุณ' | aw-server --make-hash", es: "copia la línea completa que empieza con $argon2id$, la imprime: printf '%s' 'TU_CONTRASEÑA' | aw-server --make-hash"));
            None
        }
    };

    let (Some(pepper), Some(_)) = (pepper, info) else { return None };

    // Time one verification so the operator knows what a login costs on this machine.
    let t0 = Instant::now();
    let _ = verify_argon2(&pepper, phc, "startup-self-test");
    let ms = t0.elapsed().as_millis();
    if ms > 1500 {
        bootlog::warn("Password check speed", &format!("{ms} ms per Argon2 run (slow: lower memory/iterations or use a bigger instance)"),
            &say!(en: "Checking the password is slow here, the first login takes {s:.1} seconds", th: "เครื่องนี้ตรวจรหัสผ่านช้า ล็อกอินครั้งแรกใช้ {s:.1} วินาที", es: "Comprobar la contraseña es lento aquí, el primer acceso tarda {s:.1} segundos", s = ms as f64 / 1000.0));
    } else {
        bootlog::ok("Password check speed", &format!("{ms} ms for the first login; later logins are instant"));
    }
    let mode = if pepper.is_empty() { "Argon2id, no pepper" } else { "Argon2id + pepper" };
    let auth = Auth::build_hash(pepper, phc.to_string());
    bootlog::ok_say("Authentication", &format!("ready ({mode}; plaintext password is never stored)"),
        &say!(en: "Password is set", th: "ตั้งรหัสผ่านแล้ว", es: "Contraseña configurada"));
    Some(auth)
}

/// Optional pepper for `--make-hash` (same rules as at startup). Empty Vec = no pepper.
fn read_pepper() -> Result<Vec<u8>, String> {
    match std::env::var("AW_PEPPER") {
        Err(_) => Ok(Vec::new()),
        Ok(p) if p.is_empty() => Ok(Vec::new()),
        Ok(p) if p.chars().count() < MIN_PEPPER => Err(format!("AW_PEPPER must be at least {MIN_PEPPER} characters (or leave it unset)")),
        Ok(p) => Ok(p.into_bytes()),
    }
}

/// Hash a password given directly (used by --make-hash and by the AW_SETUP_PASSWORD setup helper).
pub fn make_hash_for(pw: &str) -> Result<String, String> {
    let pepper = read_pepper()?;
    if pw.len() < MIN_PASSWORD {
        return Err(format!("password must be at least {MIN_PASSWORD} characters (use a random one)"));
    }
    hash_to_phc(&pepper, pw)
}

/// `aw-server --make-hash`: reads the password from stdin, prints the value for AW_PASSWORD_HASH.
pub fn make_hash_from_stdin() -> Result<String, String> {
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| format!("could not read password from stdin: {e}"))?;
    make_hash_for(line.trim_end_matches(['\r', '\n']))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Tiny parameters so tests run fast (inspect() would reject these as too weak, by design).
    fn phc_fast(pepper: &str, pw: &str) -> String {
        let params = Params::new(8, 1, 1, Some(32)).unwrap();
        let salt = [7u8; 16];
        let out = hash_raw(pepper.as_bytes(), params, Version::V0x13, pw.as_bytes(), &salt, 32).unwrap();
        format!("$argon2id$v=19$m=8,t=1,p=1${}${}", B64.encode(salt), B64.encode(out))
    }

    fn make(pepper: &str, pw: &str) -> Auth {
        Auth::build_hash(pepper.as_bytes().to_vec(), phc_fast(pepper, pw))
    }

    // ---- mode 2: Argon2id hash
    #[test]
    fn hash_accepts_right_password_only() {
        let a = make("0123456789abcdef", "correct horse battery staple!");
        assert!(!a.check("correct horse battery staple?")); // slow path, wrong
        assert!(!a.check(""));
        assert!(a.check("correct horse battery staple!")); // slow path, right -> cached
        assert!(a.check("correct horse battery staple!")); // fast path
        assert!(!a.check("correct horse battery staple?")); // fast path, wrong
    }

    #[test]
    fn only_a_few_wait_for_the_slow_check() {
        let a = make("", "correct horse battery staple!");
        let Method::Argon2 { waiting, slow_gate, .. } = &a.method else { unreachable!() };
        std::thread::scope(|s| {
            // the check is under way, and all places are taken
            let gate = slow_gate.lock().unwrap();
            let all: Vec<_> = (0..MAX_WAITING).map(|_| s.spawn(|| a.login("wrong"))).collect();
            let t = Instant::now();
            while waiting.load(SeqCst) < MAX_WAITING && t.elapsed().as_secs() < 5 { std::thread::yield_now(); }
            assert_eq!(a.login("correct horse battery staple!"), Login::Busy);
            drop(gate);
            for w in all { assert_eq!(w.join().unwrap(), Login::Wrong); }
        });
        assert_eq!(waiting.load(SeqCst), 0);
        assert_eq!(a.login("correct horse battery staple!"), Login::Right);
    }

    #[test]
    fn different_pepper_rejects() {
        let phc = phc_fast("pepper-one-0123456", "correct horse battery staple!");
        let b = Auth::build_hash(b"pepper-two-0123456".to_vec(), phc);
        assert!(!b.check("correct horse battery staple!"));
    }

    #[test]
    fn hash_works_without_pepper() {
        let a = Auth::build_hash(Vec::new(), phc_fast("", "correct horse battery staple!"));
        assert!(a.check("correct horse battery staple!"));
        assert!(!a.check("correct horse battery staple?"));
        // a hash made with a pepper must not verify without it
        let b = Auth::build_hash(Vec::new(), phc_fast("0123456789abcdef", "correct horse battery staple!"));
        assert!(!b.check("correct horse battery staple!"));
    }

    #[test]
    fn real_parameters_roundtrip() {
        let pepper = b"0123456789abcdef";
        let phc = hash_to_phc(pepper, "correct horse battery staple!").unwrap();
        assert!(phc.starts_with("$argon2id$v=19$m=65536,t=3,p=1$"));
        assert!(inspect(&phc).is_ok());
        let a = Auth::build_hash(pepper.to_vec(), phc);
        assert!(a.check("correct horse battery staple!"));
        assert!(!a.check("nope"));
    }

    #[test]
    fn inspect_rejects_bad_hashes() {
        assert!(inspect("garbage").is_err());
        assert!(inspect("$argon2i$v=19$m=65536,t=3,p=1$c2FsdHNhbHRzYWx0$aGFzaGhhc2hoYXNoaGFzaA").is_err()); // not argon2id
        assert!(inspect(&phc_fast("0123456789abcdef", "x")).is_err()); // too weak
    }

    // ---- mode 1: plain text
    #[test]
    fn plain_accepts_right_password_only() {
        let a = Auth::build_plain("my-plain-password-0123456789");
        assert!(a.check("my-plain-password-0123456789"));
        assert!(!a.check("my-plain-password-012345678")); // one char short
        assert!(!a.check("my-plain-password-0123456789x")); // one char more
        assert!(!a.check("MY-PLAIN-PASSWORD-0123456789")); // case matters
        assert!(!a.check(""));
        assert!(!a.check(&"a".repeat(MAX_PRESENTED + 1)));
    }

    #[test]
    fn plain_password_rules() {
        assert!(plain_error("").is_some());
        assert!(plain_error("     ").is_some());
        assert!(plain_error("youshallnotpass").is_some());
        assert!(plain_error("YouShallNotPass").is_some());
        assert!(plain_error(&"a".repeat(MAX_PRESENTED + 1)).is_some());
        assert!(plain_error("short").is_none()); // short only warns, it does not block
        assert!(plain_error("my-plain-password-0123456789").is_none());
    }
}
