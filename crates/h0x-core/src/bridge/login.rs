//! Web panel login (ADR-154): a user name, a password and an authenticator code
//! (TOTP, RFC 6238), or a one-time recovery code instead of the code. The
//! Argon2id hash and the TOTP seed live in the secret store (`web.login`);
//! state.json only keeps the user, the last used TOTP step and the recovery
//! code hashes. Lockout is the web layer's job, not this module's.

use super::{Bridge, State, failed, same};
use crate::rpc::RpcError;
use argon2::{Algorithm, Argon2, Params, PasswordHasher, PasswordVerifier, Version};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

const SECRET: &str = "web.login";
/// Identity label prefix of a web session made by a login.
pub(super) const LABEL: &str = "login:";
/// No 0/O/1/I/l: read off a screen and typed on a phone. 31 letters.
const ALPHABET: &[u8; 31] = b"abcdefghjkmnpqrstuvwxyz23456789";
const RECOVERY_CODES: usize = 10;
const STEP_S: u64 = 30;

/// What state.json remembers about the login (the secrets are not in it).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct LoginState {
    pub user: String,
    pub created_ms: u64,
    /// The last TOTP step accepted: a code for it or an earlier step is a replay.
    pub last_step: u64,
    /// SHA-256 hex of each unused recovery code (lower case).
    pub recovery: Vec<String>,
}

/// The one JSON string kept in the secret store.
#[derive(Serialize, Deserialize)]
struct Secret {
    hash: String,
    seed: String,
}

#[derive(Debug)]
pub struct LoginSetup {
    pub user: String,
    /// Only when it was generated.
    pub password: Option<String>,
    pub otpauth: String,
    pub recovery: Vec<String>,
    /// Login sessions signed out by this setup.
    pub revoked: usize,
}

#[derive(Debug, PartialEq)]
pub struct LoginStatus {
    pub enabled: bool,
    pub user: Option<String>,
    pub created_ms: Option<u64>,
    pub recovery_left: usize,
}

fn argon() -> Argon2<'static> {
    let params = Params::new(19456, 2, 1, None).expect("fixed Argon2 parameters");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

fn hash_password(password: &str) -> Result<String, RpcError> {
    let mut salt = [0u8; 16];
    crate::platform::random_bytes(&mut salt);
    argon().hash_password_with_salt(password.as_bytes(), &salt).map(|h| h.to_string()).map_err(failed)
}

fn verify_password(password: &str, hash: &str) -> bool {
    argon().verify_password(password.as_bytes(), hash).is_ok()
}

/// Verified for an unknown user so that the answer takes as long as for a known one.
fn dummy_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| hash_password("no such user").expect("hashing a fixed string"))
}

fn check_user(user: &str) -> Result<(), RpcError> {
    let ok = (1..=64).contains(&user.len())
        && user.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        return Ok(());
    }
    Err(RpcError::new("bad_user", "the user name must be 1 to 64 letters, digits, '.', '_' or '-'", "choose another"))
}

fn check_password(password: &str) -> Result<(), RpcError> {
    if (12..=1024).contains(&password.chars().count()) {
        return Ok(());
    }
    Err(RpcError::new(
        "weak_password",
        "the password must be 12 to 1024 characters",
        "use a longer one, or let it be generated",
    ))
}

/// `n` random characters of [`ALPHABET`] (bytes below 248 only: no modulo bias).
fn random_chars(n: usize) -> String {
    let mut out = String::with_capacity(n);
    while out.len() < n {
        let mut bytes = [0u8; 32];
        crate::platform::random_bytes(&mut bytes);
        for b in bytes.into_iter().filter(|b| *b < 248).take(n - out.len()) {
            out.push(ALPHABET[usize::from(b) % ALPHABET.len()] as char);
        }
    }
    out
}

/// Four groups of five: `abcde-fghjk-mnpqr-stuvw`.
pub fn generate_password() -> String {
    let groups: Vec<String> = (0..4).map(|_| random_chars(5)).collect();
    groups.join("-")
}

fn recovery_code() -> String {
    format!("{}-{}", random_chars(5), random_chars(5))
}

fn code_hash(code: &str) -> String {
    let digest = Sha256::digest(code.trim().to_lowercase().as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// RFC 4648 base32, no padding.
fn base32(bytes: &[u8]) -> String {
    const A: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let (mut out, mut acc, mut bits) = (String::new(), 0u32, 0u32);
    for b in bytes {
        acc = (acc << 8) | u32::from(*b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(A[((acc >> bits) & 31) as usize] as char);
        }
        acc &= (1 << bits) - 1;
    }
    if bits > 0 {
        out.push(A[((acc << (5 - bits)) & 31) as usize] as char);
    }
    out
}

fn unbase32(text: &str) -> Option<Vec<u8>> {
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0u32);
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'2'..=b'7' => c - b'2' + 26,
            _ => return None,
        };
        acc = (acc << 5) | u32::from(v);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// The 6-digit code for one 30 s step (RFC 4226 truncation of HMAC-SHA1).
fn totp(seed: &[u8], step: u64) -> u32 {
    let mut mac = <Hmac<Sha1> as KeyInit>::new_from_slice(seed).expect("HMAC takes any key length");
    mac.update(&step.to_be_bytes());
    let h = mac.finalize().into_bytes();
    let at = usize::from(h[19] & 15);
    let n = u32::from_be_bytes([h[at] & 0x7f, h[at + 1], h[at + 2], h[at + 3]]);
    n % 1_000_000
}

/// The step `code` is the code of, among the steps one before to one after `now_ms`
/// (the latest if several): the caller refuses a step it has already accepted.
fn totp_step(seed: &[u8], code: &str, now_ms: u64) -> Option<u64> {
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let now = now_ms / 1000 / STEP_S;
    let mut found = None;
    for step in now.saturating_sub(1)..=now + 1 {
        if same(format!("{:06}", totp(seed, step)).as_bytes(), code.as_bytes()) {
            found = Some(step);
        }
    }
    found
}

pub(super) fn locked() -> RpcError {
    RpcError::new("bridge", "remote control is locked", "unlock it on that machine")
}

impl Bridge {
    /// Turns the login on for `user` (replacing any earlier one: new seed, new
    /// recovery codes) and signs out the browsers that had signed in. A `None`
    /// password is generated and returned in the setup.
    pub fn login_set(&self, user: &str, password: Option<&str>, now_ms: u64) -> Result<LoginSetup, RpcError> {
        check_user(user)?;
        if let Some(p) = password {
            check_password(p)?;
        }
        let generated = password.is_none().then(generate_password);
        let password = password.or(generated.as_deref()).expect("a password");
        let mut seed = [0u8; 20];
        crate::platform::random_bytes(&mut seed);
        let seed = base32(&seed);
        let recovery: Vec<String> = (0..RECOVERY_CODES).map(|_| recovery_code()).collect();
        let secret = Secret { hash: hash_password(password)?, seed: seed.clone() };
        let _held = self.exclusive()?;
        self.secret_put(SECRET, &serde_json::to_vec(&secret).map_err(failed)?).map_err(failed)?;
        let mut st = self.load()?;
        let revoked = revoke(&mut st);
        st.login = Some(LoginState {
            user: user.into(),
            created_ms: now_ms,
            last_step: 0,
            recovery: recovery.iter().map(|c| code_hash(c)).collect(),
        });
        self.save(&st)?;
        let otpauth = format!(
            "otpauth://totp/Hyper-0x:{user}?secret={seed}&issuer=Hyper-0x&algorithm=SHA1&digits=6&period={STEP_S}"
        );
        Ok(LoginSetup { user: user.into(), password: generated, otpauth, recovery, revoked })
    }

    /// Turns the login off (the secret and the state go) and signs out the
    /// browsers that had signed in: how many.
    pub fn login_off(&self, _now_ms: u64) -> Result<usize, RpcError> {
        let _held = self.exclusive()?;
        let mut st = self.load()?;
        let revoked = revoke(&mut st);
        st.login = None;
        self.save(&st)?;
        self.secret_del(SECRET).map_err(failed)?;
        Ok(revoked)
    }

    pub fn login_status(&self) -> Result<LoginStatus, RpcError> {
        let login = self.load()?.login;
        Ok(LoginStatus {
            enabled: login.is_some(),
            user: login.as_ref().map(|l| l.user.clone()),
            created_ms: login.as_ref().map(|l| l.created_ms),
            recovery_left: login.as_ref().map_or(0, |l| l.recovery.len()),
        })
    }

    /// Whether `user`, `password` and `code` (a TOTP or an unused recovery code)
    /// are right. Anything wrong gives the same `false` after the same work. A TOTP
    /// step is accepted once; a recovery code is used up.
    pub fn login_check(&self, user: &str, password: &str, code: &str, now_ms: u64) -> Result<bool, RpcError> {
        let st = self.load()?;
        let secret = match &st.login {
            Some(_) => self.secret_get(SECRET).map_err(failed)?.and_then(|s| serde_json::from_slice::<Secret>(&s).ok()),
            None => None,
        };
        let known = st.login.as_ref().zip(secret.as_ref()).filter(|(l, _)| same(l.user.as_bytes(), user.as_bytes()));
        let password_ok = verify_password(password, known.map_or(dummy_hash(), |(_, s)| s.hash.as_str()));
        let Some((login, secret)) = known else { return Ok(false) };
        if !password_ok {
            return Ok(false);
        }
        let seed = unbase32(&secret.seed).ok_or_else(|| failed("the stored login seed is damaged"))?;
        let (step, used) = (totp_step(&seed, code, now_ms), code_hash(code));
        // Read again under the lock (the password check above is slow): a code is used once.
        let created_ms = login.created_ms;
        let _held = self.exclusive()?;
        let mut st = self.load()?;
        if st.locked {
            return Err(locked());
        }
        let Some(login) = st.login.as_mut().filter(|l| l.created_ms == created_ms) else { return Ok(false) };
        let recovery = login.recovery.iter().position(|h| same(h.as_bytes(), used.as_bytes()));
        match (step, recovery) {
            (Some(step), _) if step > login.last_step => login.last_step = step,
            (None, Some(at)) => drop(login.recovery.remove(at)),
            _ => return Ok(false),
        }
        self.save(&st)?;
        Ok(true)
    }
}

/// Removes the web sessions made by a login: how many.
fn revoke(st: &mut State) -> usize {
    st.revokes += 1;
    let gone: Vec<String> = st
        .identities
        .iter()
        .filter(|i| i.transport == "web" && i.label.starts_with(LABEL))
        .map(|i| i.user_id.clone())
        .collect();
    st.identities.retain(|i| !(i.transport == "web" && gone.contains(&i.user_id)));
    st.sessions.retain(|user, _| !gone.contains(user));
    st.session_times.retain(|user, _| !gone.contains(user));
    st.devices.retain(|user, _| !gone.contains(user));
    st.quantum_safe.retain(|user| !gone.contains(user));
    gone.len()
}

#[cfg(test)]
mod tests {
    use super::super::{Identity, scratch};
    use super::*;

    const NOW: u64 = 1_700_000_000_000;

    fn seed_of(b: &Bridge) -> Vec<u8> {
        let secret: Secret = serde_json::from_slice(&b.secret_get(SECRET).unwrap().unwrap()).unwrap();
        unbase32(&secret.seed).unwrap()
    }

    fn code_at(seed: &[u8], ms: u64) -> String {
        format!("{:06}", totp(seed, ms / 1000 / STEP_S))
    }

    fn cleanup(b: &Bridge) {
        drop(b.secret_del(SECRET));
        drop(std::fs::remove_dir_all(&b.dir));
    }

    #[test]
    fn totp_matches_the_rfc_6238_sha1_vectors() {
        let key = b"12345678901234567890";
        for (time, eight) in [
            (59u64, 94287082u32),
            (1111111109, 7081804),
            (1111111111, 14050471),
            (1234567890, 89005924),
            (2000000000, 69279037),
            (20000000000, 65353130),
        ] {
            assert_eq!(totp(key, time / 30), eight % 1_000_000, "t={time}");
        }
    }

    #[test]
    fn totp_window_is_one_step_each_way() {
        let key = b"12345678901234567890";
        let now = 1_111_111_109_000u64;
        let step = now / 1000 / 30;
        for (offset, want) in [(-2i64, None), (-1, Some(step - 1)), (0, Some(step)), (1, Some(step + 1)), (2, None)] {
            let code = format!("{:06}", totp(key, step.wrapping_add_signed(offset)));
            assert_eq!(totp_step(key, &code, now), want, "offset {offset}");
        }
        assert_eq!(totp_step(key, "12345", now), None);
        assert_eq!(totp_step(key, "1234567", now), None);
        assert_eq!(totp_step(key, "12345a", now), None);
        assert_eq!(totp_step(key, "", now), None);
    }

    #[test]
    fn base32_matches_rfc_4648_vectors() {
        for (plain, coded) in [
            ("", ""),
            ("f", "MY"),
            ("fo", "MZXQ"),
            ("foo", "MZXW6"),
            ("foob", "MZXW6YQ"),
            ("fooba", "MZXW6YTB"),
            ("foobar", "MZXW6YTBOI"),
        ] {
            assert_eq!(base32(plain.as_bytes()), coded);
            assert_eq!(unbase32(coded).unwrap(), plain.as_bytes());
        }
        assert_eq!(unbase32("mzxw"), None);
        assert_eq!(unbase32("MZX1"), None);
    }

    #[test]
    fn user_and_password_rules() {
        for ok in ["a", "A.b_c-9", &"x".repeat(64)] {
            assert!(check_user(ok).is_ok(), "{ok}");
        }
        for bad in ["", &"x".repeat(65), "a b", "ü", "a/b", "a:b", "a\nb"] {
            assert_eq!(check_user(bad).unwrap_err().kind, "bad_user", "{bad:?}");
        }
        assert!(check_password(&"p".repeat(12)).is_ok());
        assert!(check_password(&"p".repeat(1024)).is_ok());
        assert!(check_password(&"ü".repeat(12)).is_ok());
        assert_eq!(check_password(&"p".repeat(11)).unwrap_err().kind, "weak_password");
        assert_eq!(check_password(&"ü".repeat(11)).unwrap_err().kind, "weak_password");
        assert_eq!(check_password(&"p".repeat(1025)).unwrap_err().kind, "weak_password");
        assert_eq!(check_password("").unwrap_err().kind, "weak_password");
    }

    #[test]
    fn generated_password_and_recovery_codes_use_the_alphabet() {
        let p = generate_password();
        let groups: Vec<&str> = p.split('-').collect();
        assert_eq!(groups.len(), 4, "{p}");
        assert!(groups.iter().all(|g| g.len() == 5 && g.bytes().all(|b| ALPHABET.contains(&b))), "{p}");
        let r = recovery_code();
        assert_eq!(r.len(), 11);
        assert_eq!(r.as_bytes()[5], b'-');
        assert_ne!(generate_password(), generate_password());
    }

    #[test]
    fn argon2_hashes_verify_and_use_the_chosen_parameters() {
        let h = hash_password("correct horse battery").unwrap();
        assert!(h.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"), "{h}");
        assert!(verify_password("correct horse battery", &h));
        assert!(!verify_password("correct horse batterz", &h));
        assert!(!verify_password("", &h));
        assert!(!verify_password("x", "not a hash"));
        assert_ne!(h, hash_password("correct horse battery").unwrap());
    }

    #[test]
    fn set_returns_the_setup_and_status_follows() {
        let b = scratch();
        assert_eq!(
            b.login_status().unwrap(),
            LoginStatus { enabled: false, user: None, created_ms: None, recovery_left: 0 }
        );
        let s = b.login_set("ana", None, NOW).unwrap();
        assert_eq!(s.user, "ana");
        assert!(s.password.is_some());
        assert_eq!(s.recovery.len(), 10);
        assert_eq!(s.revoked, 0);
        let seed = base32(&seed_of(&b));
        assert_eq!(
            s.otpauth,
            format!("otpauth://totp/Hyper-0x:ana?secret={seed}&issuer=Hyper-0x&algorithm=SHA1&digits=6&period=30")
        );
        let st = b.login_status().unwrap();
        assert_eq!(
            st,
            LoginStatus { enabled: true, user: Some("ana".into()), created_ms: Some(NOW), recovery_left: 10 }
        );
        // No secret in state.json.
        let state = std::fs::read_to_string(b.dir.join("state.json")).unwrap();
        assert!(!state.contains(&seed) && !state.contains("argon2"));
        // A chosen password is not echoed back.
        assert_eq!(b.login_set("ana", Some("a long password!"), NOW).unwrap().password, None);
        cleanup(&b);
    }

    #[test]
    fn set_refuses_bad_input_and_changes_nothing() {
        let b = scratch();
        assert_eq!(b.login_set("a b", None, NOW).unwrap_err().kind, "bad_user");
        assert_eq!(b.login_set("ana", Some("short"), NOW).unwrap_err().kind, "weak_password");
        assert!(!b.login_status().unwrap().enabled);
        assert_eq!(b.secret_get(SECRET).unwrap(), None);
        cleanup(&b);
    }

    #[test]
    fn check_accepts_the_right_triple_once_per_step() {
        let b = scratch();
        let s = b.login_set("ana", Some("a long password!"), NOW).unwrap();
        let seed = seed_of(&b);
        let code = code_at(&seed, NOW);
        assert!(!b.login_check("ana", "a long password!", "000000x", NOW).unwrap());
        assert!(b.login_check("ana", "a long password!", &code, NOW).unwrap());
        // The same step again is a replay, in the same or a later window.
        assert!(!b.login_check("ana", "a long password!", &code, NOW).unwrap());
        assert!(!b.login_check("ana", "a long password!", &code, NOW + 30_000).unwrap());
        // The next step is fine; the previous one is now stale.
        assert!(b.login_check("ana", "a long password!", &code_at(&seed, NOW + 30_000), NOW + 30_000).unwrap());
        assert!(!b.login_check("ana", "a long password!", &code, NOW + 30_000).unwrap());
        assert_eq!(s.recovery.len(), 10);
        cleanup(&b);
    }

    #[test]
    fn check_refuses_wrong_user_password_and_code_alike() {
        let b = scratch();
        b.login_set("ana", Some("a long password!"), NOW).unwrap();
        let code = code_at(&seed_of(&b), NOW);
        for (u, p, c) in [
            ("bob", "a long password!", code.as_str()),
            ("ana", "a long password?", code.as_str()),
            ("ana", "a long password!", "000000"),
            ("ANA", "a long password!", code.as_str()),
            ("", "", ""),
        ] {
            assert!(!b.login_check(u, p, c, NOW).unwrap(), "{u:?}");
        }
        // None of that used the step: the right triple still works.
        assert!(b.login_check("ana", "a long password!", &code, NOW).unwrap());
        cleanup(&b);
    }

    #[test]
    fn check_is_false_while_the_login_is_off() {
        let b = scratch();
        assert!(!b.login_check("ana", "a long password!", "123456", NOW).unwrap());
        b.login_set("ana", Some("a long password!"), NOW).unwrap();
        b.login_off(NOW).unwrap();
        assert!(!b.login_check("ana", "a long password!", "123456", NOW).unwrap());
        cleanup(&b);
    }

    #[test]
    fn a_recovery_code_works_once_in_any_case() {
        let b = scratch();
        let s = b.login_set("ana", Some("a long password!"), NOW).unwrap();
        let code = &s.recovery[3];
        assert!(!b.login_check("ana", "wrong password!!", code, NOW).unwrap());
        assert_eq!(b.login_status().unwrap().recovery_left, 10);
        assert!(b.login_check("ana", "a long password!", &code.to_uppercase(), NOW).unwrap());
        assert_eq!(b.login_status().unwrap().recovery_left, 9);
        assert!(!b.login_check("ana", "a long password!", code, NOW).unwrap());
        assert!(b.login_check("ana", "a long password!", &s.recovery[4], NOW).unwrap());
        assert_eq!(b.login_status().unwrap().recovery_left, 8);
        cleanup(&b);
    }

    fn web_session(b: &Bridge, id: u32, user: &str, label: &str) {
        let mut st = b.load().unwrap();
        st.identities.push(Identity {
            id,
            transport: "web".into(),
            user_id: user.into(),
            label: label.into(),
            paired_at_ms: NOW,
        });
        st.sessions.insert(user.into(), "h".into());
        st.session_times.insert(user.into(), NOW);
        st.devices.insert(user.into(), "d".into());
        b.save(&st).unwrap();
    }

    #[test]
    fn set_and_off_revoke_only_login_sessions() {
        let b = scratch();
        web_session(&b, 1, "qr", "Pixel");
        web_session(&b, 2, "lg1", "login:ana");
        web_session(&b, 3, "lg2", "login:ana");
        let s = b.login_set("ana", None, NOW).unwrap();
        assert_eq!(s.revoked, 2);
        let st = b.load().unwrap();
        assert_eq!(st.identities.iter().map(|i| i.user_id.as_str()).collect::<Vec<_>>(), ["qr"]);
        assert_eq!(st.sessions.keys().collect::<Vec<_>>(), ["qr"]);
        assert_eq!(st.session_times.keys().collect::<Vec<_>>(), ["qr"]);
        assert_eq!(st.devices.keys().collect::<Vec<_>>(), ["qr"]);
        web_session(&b, 4, "lg3", "login:ana");
        assert_eq!(b.login_off(NOW).unwrap(), 1);
        assert_eq!(b.login_off(NOW).unwrap(), 0);
        assert_eq!(b.load().unwrap().identities.len(), 1);
        assert_eq!(
            b.login_status().unwrap(),
            LoginStatus { enabled: false, user: None, created_ms: None, recovery_left: 0 }
        );
        assert_eq!(b.secret_get(SECRET).unwrap(), None);
        cleanup(&b);
    }

    #[test]
    fn set_again_replaces_seed_codes_and_password() {
        let b = scratch();
        let first = b.login_set("ana", Some("a long password!"), NOW).unwrap();
        let old_seed = seed_of(&b);
        b.login_set("ana", Some("another password"), NOW).unwrap();
        assert_ne!(seed_of(&b), old_seed);
        assert!(!b.login_check("ana", "a long password!", &first.recovery[0], NOW).unwrap());
        assert!(!b.login_check("ana", "another password", &first.recovery[0], NOW).unwrap());
        cleanup(&b);
    }

    #[test]
    fn a_state_file_without_login_still_loads() {
        let b = scratch();
        std::fs::create_dir_all(&b.dir).unwrap();
        std::fs::write(b.dir.join("state.json"), br#"{"identities":[],"last_id":3}"#).unwrap();
        let st = b.load().unwrap();
        assert_eq!(st.last_id, 3);
        assert!(st.login.is_none());
        assert!(!b.login_status().unwrap().enabled);
        cleanup(&b);
    }

    #[test]
    fn set_refuses_unicode_empty_and_oversized_fields_at_the_boundaries() {
        let b = scratch();
        for user in ["", "ána", "ü", "用户", &"x".repeat(65)] {
            assert_eq!(b.login_set(user, Some("a long password!"), NOW).unwrap_err().kind, "bad_user", "{user:?}");
        }
        for password in ["", "elevenchars", &"p".repeat(1025)] {
            assert_eq!(b.login_set("ana", Some(password), NOW).unwrap_err().kind, "weak_password");
        }
        assert!(!b.login_status().unwrap().enabled);
        assert_eq!(b.secret_get(SECRET).unwrap(), None);
        // Exactly at the limits is fine.
        let user = "x".repeat(64);
        b.login_set(&user, Some("twelve chars"), NOW).unwrap();
        let code = code_at(&seed_of(&b), NOW);
        assert!(b.login_check(&user, "twelve chars", &code, NOW).unwrap());
        cleanup(&b);
    }

    #[test]
    fn check_with_empty_unicode_or_oversized_fields_is_false_and_uses_nothing() {
        let b = scratch();
        let s = b.login_set("ana", Some("a long password!"), NOW).unwrap();
        let code = code_at(&seed_of(&b), NOW);
        let (huge_user, huge_password) = ("a".repeat(100_000), "p".repeat(100_000));
        for (u, p, c) in [
            ("", "a long password!", code.as_str()),
            ("ana", "", code.as_str()),
            ("ana", "a long password!", ""),
            ("ána", "a long password!", code.as_str()),
            (huge_user.as_str(), "a long password!", code.as_str()),
            ("ana", huge_password.as_str(), code.as_str()),
            ("ana", "a long password!", huge_password.as_str()),
            ("ana", "a long password!", " "),
        ] {
            assert!(!b.login_check(u, p, c, NOW).unwrap(), "{:?} {} {}", &u[..u.len().min(8)], p.len(), c.len());
        }
        let login = b.load().unwrap().login.unwrap();
        assert_eq!(login.last_step, 0);
        assert_eq!(login.recovery.len(), 10);
        assert!(b.login_check("ana", "a long password!", &code, NOW).unwrap());
        assert_eq!(s.recovery.len(), 10);
        cleanup(&b);
    }

    #[test]
    fn check_accepts_one_step_each_way_refuses_two_and_never_goes_back() {
        let b = scratch();
        b.login_set("ana", Some("a long password!"), NOW).unwrap();
        let seed = seed_of(&b);
        let at = |k: i64| code_at(&seed, NOW.wrapping_add_signed(k * 30_000));
        assert!(!b.login_check("ana", "a long password!", &at(-2), NOW).unwrap());
        assert!(!b.login_check("ana", "a long password!", &at(2), NOW).unwrap());
        assert!(b.login_check("ana", "a long password!", &at(-1), NOW).unwrap());
        assert!(b.login_check("ana", "a long password!", &at(0), NOW).unwrap());
        assert!(b.login_check("ana", "a long password!", &at(1), NOW).unwrap());
        assert_eq!(b.load().unwrap().login.unwrap().last_step, NOW / 1000 / 30 + 1);
        // Still inside the window, but at or below the last accepted step: replays.
        for k in [-1, 0, 1] {
            assert!(!b.login_check("ana", "a long password!", &at(k), NOW).unwrap(), "offset {k}");
        }
        cleanup(&b);
    }

    #[test]
    fn a_recovery_code_is_not_spent_by_a_wrong_user_and_leaves_the_totp_step_alone() {
        let b = scratch();
        let s = b.login_set("ana", Some("a long password!"), NOW).unwrap();
        let code = &s.recovery[0];
        assert!(!b.login_check("bob", "a long password!", code, NOW).unwrap());
        assert!(!b.login_check("ANA", "a long password!", code, NOW).unwrap());
        assert_eq!(b.login_status().unwrap().recovery_left, 10);
        // The design gives the codes as `xxxxx-xxxxx`; without the dash it is not one.
        assert!(!b.login_check("ana", "a long password!", &code.replace('-', ""), NOW).unwrap());
        assert_eq!(b.login_status().unwrap().recovery_left, 10);
        assert!(b.login_check("ana", "a long password!", code, NOW).unwrap());
        assert_eq!(b.login_status().unwrap().recovery_left, 9);
        assert!(!b.login_check("ana", "a long password!", &code.to_uppercase(), NOW).unwrap());
        assert_eq!(b.login_status().unwrap().recovery_left, 9);
        // A recovery code moved no TOTP step: the current code still works.
        assert_eq!(b.load().unwrap().login.unwrap().last_step, 0);
        assert!(b.login_check("ana", "a long password!", &code_at(&seed_of(&b), NOW), NOW).unwrap());
        cleanup(&b);
    }

    #[test]
    fn every_recovery_code_works_once_until_none_are_left() {
        let b = scratch();
        let s = b.login_set("ana", Some("a long password!"), NOW).unwrap();
        for (used, code) in s.recovery.iter().enumerate() {
            assert!(b.login_check("ana", "a long password!", code, NOW).unwrap(), "{code}");
            assert_eq!(b.login_status().unwrap().recovery_left, 9 - used);
        }
        for code in &s.recovery {
            assert!(!b.login_check("ana", "a long password!", code, NOW).unwrap(), "{code}");
        }
        assert!(b.login_status().unwrap().enabled);
        cleanup(&b);
    }

    #[test]
    fn set_again_revokes_new_login_sessions_and_old_credentials_only() {
        let b = scratch();
        b.login_set("ana", Some("a long password!"), NOW).unwrap();
        let old_seed = seed_of(&b);
        assert!(b.login_check("ana", "a long password!", &code_at(&old_seed, NOW), NOW).unwrap());
        web_session(&b, 1, "qr", "Pixel");
        web_session(&b, 2, "lg1", "login:ana");
        let s = b.login_set("bea", Some("another password"), NOW + 60_000).unwrap();
        assert_eq!(s.revoked, 1);
        let st = b.load().unwrap();
        assert_eq!(st.identities.iter().map(|i| i.user_id.as_str()).collect::<Vec<_>>(), ["qr"]);
        assert_eq!(st.sessions.keys().collect::<Vec<_>>(), ["qr"]);
        let login = st.login.unwrap();
        assert_eq!((login.user.as_str(), login.created_ms, login.last_step), ("bea", NOW + 60_000, 0));
        let later = NOW + 60_000;
        let new_code = code_at(&seed_of(&b), later);
        assert!(!b.login_check("ana", "a long password!", &new_code, later).unwrap());
        assert!(!b.login_check("bea", "a long password!", &new_code, later).unwrap());
        assert!(!b.login_check("bea", "another password", &code_at(&old_seed, later), later).unwrap());
        assert!(b.login_check("bea", "another password", &new_code, later).unwrap());
        cleanup(&b);
    }

    #[test]
    fn off_revokes_only_web_identities_whose_label_starts_with_login() {
        let b = scratch();
        b.login_set("ana", Some("a long password!"), NOW).unwrap();
        web_session(&b, 1, "lg", "login:ana");
        web_session(&b, 2, "w1", "Login:ana");
        web_session(&b, 3, "w2", "my login:ana");
        let mut st = b.load().unwrap();
        st.identities.push(Identity {
            id: 4,
            transport: "telegram".into(),
            user_id: "42".into(),
            label: "login:ana".into(),
            paired_at_ms: NOW,
        });
        b.save(&st).unwrap();
        assert_eq!(b.login_off(NOW).unwrap(), 1);
        let st = b.load().unwrap();
        assert_eq!(st.identities.iter().map(|i| i.user_id.as_str()).collect::<Vec<_>>(), ["w1", "w2", "42"]);
        assert_eq!(st.sessions.keys().collect::<Vec<_>>(), ["w1", "w2"]);
        cleanup(&b);
    }

    #[test]
    fn check_without_the_stored_secret_is_false_not_an_error() {
        let b = scratch();
        b.login_set("ana", Some("a long password!"), NOW).unwrap();
        let code = code_at(&seed_of(&b), NOW);
        b.secret_del(SECRET).unwrap();
        assert!(!b.login_check("ana", "a long password!", &code, NOW).unwrap());
        assert_eq!(b.load().unwrap().login.unwrap().last_step, 0);
        cleanup(&b);
    }

    #[test]
    fn a_state_file_with_a_null_login_still_loads() {
        let b = scratch();
        std::fs::create_dir_all(&b.dir).unwrap();
        std::fs::write(b.dir.join("state.json"), br#"{"identities":[],"last_id":1,"login":null}"#).unwrap();
        assert!(b.load().unwrap().login.is_none());
        assert_eq!(
            b.login_status().unwrap(),
            LoginStatus { enabled: false, user: None, created_ms: None, recovery_left: 0 }
        );
        assert!(!b.login_check("ana", "a long password!", "123456", NOW).unwrap());
        cleanup(&b);
    }

    #[test]
    fn one_code_signs_in_only_one_of_several_logins_at_the_same_moment() {
        let b = scratch();
        let setup = b.login_set("ana", Some("a long password!"), NOW).unwrap();
        let totp = code_at(&seed_of(&b), NOW);
        for code in [setup.recovery[0].clone(), totp] {
            let start = std::sync::Barrier::new(3);
            let passed: Vec<bool> = std::thread::scope(|s| {
                let tries: Vec<_> = (0..3)
                    .map(|_| {
                        let own = Bridge::at(b.dir.clone(), Default::default());
                        let (start, code) = (&start, &code);
                        s.spawn(move || {
                            start.wait();
                            own.login_check("ana", "a long password!", code, NOW).unwrap()
                        })
                    })
                    .collect();
                tries.into_iter().map(|t| t.join().unwrap()).collect()
            });
            assert_eq!(passed.iter().filter(|ok| **ok).count(), 1, "{passed:?}");
        }
        assert_eq!(b.login_status().unwrap().recovery_left, RECOVERY_CODES - 1, "the TOTP spent none");
        cleanup(&b);
    }

    #[test]
    fn a_login_changed_or_turned_off_while_the_password_is_checked_is_refused() {
        for off in [true, false] {
            let b = scratch();
            b.login_set("ana", Some("a long password!"), NOW).unwrap();
            let code = code_at(&seed_of(&b), NOW);
            let other = Bridge::at(b.dir.clone(), Default::default());
            // How long a check takes here, so the change below lands after its password work.
            let began = std::time::Instant::now();
            assert!(!b.login_check("ana", "a wrong password", &code, NOW).unwrap());
            let work = began.elapsed();

            let held = b.exclusive().unwrap();
            let check = std::thread::spawn(move || other.login_check("ana", "a long password!", &code, NOW));
            std::thread::sleep(work.min(std::time::Duration::from_secs(2)) * 2 + std::time::Duration::from_millis(200));
            assert!(!check.is_finished(), "it cannot use the code while the state is held");
            let mut st = b.load().unwrap();
            if off {
                st.login = None;
            } else {
                let login = st.login.as_mut().unwrap();
                (login.created_ms, login.last_step) = (NOW + 1, 0);
                let secret = Secret { hash: hash_password("another password").unwrap(), seed: base32(&[7; 20]) };
                b.secret_put(SECRET, &serde_json::to_vec(&secret).unwrap()).unwrap();
            }
            b.save(&st).unwrap();
            drop(held);
            assert!(!check.join().unwrap().unwrap(), "off: {off}");
            assert_eq!(b.load().unwrap().login.map(|l| l.last_step), (!off).then_some(0), "off: {off}");
            cleanup(&b);
        }
    }
}
