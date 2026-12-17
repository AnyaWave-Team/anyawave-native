//! Lavalink password check.
//!
//! Simple mode: AW_PASSWORD=<password, 8+ characters>.
//! Digest mode (no plaintext in the environment):
//!   AW_PEPPER=<random, >= 32 chars>  printf '%s' '<password>' | AW_PEPPER=... aw-server --make-digest
//!   -> put the printed hex in AW_PASSWORD_DIGEST, keep the same AW_PEPPER.
//! Lavalink clients send the password over the wire: run the server over HTTPS/WSS.
//! There is no default password.
use hmac::{Hmac, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use std::{collections::HashMap, net::IpAddr, sync::Mutex, time::{Duration, Instant}};

type HmacSha256 = Hmac<Sha256>;

const MIN_PEPPER: usize = 32;
const MIN_PASSWORD: usize = 20;
const MIN_PLAIN: usize = 8;

pub struct Auth {
    pepper: Vec<u8>,
    digest: [u8; 32],
}

fn digest(pepper: &[u8], password: &[u8]) -> [u8; 32] {
    // HMAC accepts keys of any length, so new_from_slice cannot fail here.
    let mut m = HmacSha256::new_from_slice(pepper).expect("hmac accepts any key length");
    m.update(password);
    m.finalize().into_bytes().into()
}

fn decode_hex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

fn encode_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn read_pepper() -> Result<Vec<u8>, String> {
    let p = std::env::var("AW_PEPPER").map_err(|_| "AW_PEPPER is not set".to_string())?;
    if p.len() < MIN_PEPPER {
        return Err(format!("AW_PEPPER must be at least {MIN_PEPPER} characters"));
    }
    Ok(p.into_bytes())
}

impl Auth {
    /// Plain mode: the password itself is in AW_PASSWORD. The pepper is random and lives only in memory.
    fn plain(password: &str) -> Result<Self, String> {
        if password.len() < MIN_PLAIN {
            return Err(format!("AW_PASSWORD must be at least {MIN_PLAIN} characters"));
        }
        let mut pepper = vec![0u8; 32];
        getrandom::getrandom(&mut pepper).map_err(|e| format!("no random source: {e}"))?;
        let digest = digest(&pepper, password.as_bytes());
        Ok(Self { pepper, digest })
    }

    /// Two modes: AW_PASSWORD (simple), or AW_PEPPER + AW_PASSWORD_DIGEST (no plaintext stored).
    /// The digest mode wins when AW_PASSWORD_DIGEST is set. Err => the server must not start.
    pub fn from_env() -> Result<Self, String> {
        let set = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if set("AW_PASSWORD_DIGEST").is_none() {
            let Some(pw) = set("AW_PASSWORD") else {
                return Err("set AW_PASSWORD (or AW_PEPPER + AW_PASSWORD_DIGEST)".into());
            };
            return Self::plain(&pw);
        }
        let pepper = read_pepper()?;
        let hex = std::env::var("AW_PASSWORD_DIGEST").map_err(|_| {
            "AW_PASSWORD_DIGEST is not set (create it with: aw-server --make-digest)".to_string()
        })?;
        let digest = decode_hex32(hex.trim()).ok_or("AW_PASSWORD_DIGEST must be 64 hex characters")?;
        Ok(Self { pepper, digest })
    }

    /// Constant-time check of a presented password.
    pub fn check(&self, presented: &str) -> bool {
        let d = digest(&self.pepper, presented.as_bytes());
        d.as_slice().ct_eq(self.digest.as_slice()).into()
    }
}

/// `aw-server --make-digest`: reads the password from stdin, prints the digest to put in AW_PASSWORD_DIGEST.
pub fn make_digest_from_stdin() -> Result<String, String> {
    let pepper = read_pepper()?;
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| format!("could not read password from stdin: {e}"))?;
    let pw = line.trim_end_matches(['\r', '\n']);
    if pw.len() < MIN_PASSWORD {
        return Err(format!("password must be at least {MIN_PASSWORD} characters (use a random one)"));
    }
    Ok(encode_hex(&digest(&pepper, pw.as_bytes())))
}

/// Failed logins per client address: 10 failures within 60 s block that address for the rest of the window.
#[derive(Default)]
pub struct Throttle { m: Mutex<HashMap<IpAddr, (u32, Instant)>> }

const MAX_FAILS: u32 = 10;
const WINDOW: Duration = Duration::from_secs(60);
const MAX_TRACKED: usize = 10_000;

impl Throttle {
    pub fn blocked(&self, ip: IpAddr) -> bool {
        let m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        m.get(&ip).is_some_and(|(n, t)| *n >= MAX_FAILS && t.elapsed() < WINDOW)
    }
    pub fn fail(&self, ip: IpAddr) {
        let mut m = self.m.lock().unwrap_or_else(|e| e.into_inner());
        if m.len() >= MAX_TRACKED { m.retain(|_, (_, t)| t.elapsed() < WINDOW); }
        if m.len() >= MAX_TRACKED { m.clear(); }
        let e = m.entry(ip).or_insert((0, Instant::now()));
        if e.1.elapsed() >= WINDOW { *e = (0, Instant::now()); }
        e.0 += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make(pepper: &str, pw: &str) -> Auth {
        Auth { pepper: pepper.as_bytes().to_vec(), digest: digest(pepper.as_bytes(), pw.as_bytes()) }
    }

    #[test]
    fn accepts_right_password_only() {
        let a = make("0123456789abcdef0123456789abcdef", "correct horse battery staple!");
        assert!(a.check("correct horse battery staple!"));
        assert!(!a.check("correct horse battery staple?"));
        assert!(!a.check(""));
    }

    #[test]
    fn different_pepper_rejects() {
        let a = make("pepper-one-0123456", "correct horse battery staple!");
        let b = Auth { pepper: b"pepper-two-0123456".to_vec(), digest: a.digest };
        assert!(!b.check("correct horse battery staple!"));
    }

    #[test]
    fn throttles_one_address_only() {
        let t = Throttle::default();
        let (a, b): (IpAddr, IpAddr) = ("1.2.3.4".parse().unwrap(), "5.6.7.8".parse().unwrap());
        for _ in 0..MAX_FAILS { assert!(!t.blocked(a)); t.fail(a); }
        assert!(t.blocked(a));
        assert!(!t.blocked(b));
    }

    #[test]
    fn plain_mode_checks_the_password() {
        let a = Auth::plain("youshallnotpass").unwrap();
        assert!(a.check("youshallnotpass"));
        assert!(!a.check("youshallnotpas"));
        assert!(Auth::plain("short").is_err());
    }

    #[test]
    fn hex_roundtrip() {
        let d = digest(b"0123456789abcdef", b"x");
        assert_eq!(decode_hex32(&encode_hex(&d)), Some(d));
        assert_eq!(decode_hex32("zz"), None);
    }
}
