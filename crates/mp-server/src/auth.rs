// SPDX-License-Identifier: GPL-3.0-or-later
//! HTTP Basic authentication against argon2 or bcrypt hashes.
//!
//! Verifying a hash deliberately costs tens of milliseconds of CPU, and STACK
//! sends credentials with every request. Successful verifications are
//! therefore remembered, keyed by a SHA-256 of user, password and hash, so
//! that a changed hash (after a reload) is verified afresh.

use base64::Engine;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;

const CACHE_LIMIT: usize = 4096;

/// Checks that every hash is a format we can verify.
pub fn validate_users(users: &BTreeMap<String, String>) -> Result<(), String> {
    if users.is_empty() {
        return Err("auth.users is empty; remove [auth] to disable authentication".into());
    }
    for (user, hash) in users {
        if user.contains(':') {
            return Err(format!("auth user '{user}' contains ':'"));
        }
        if !(is_argon2(hash) || is_bcrypt(hash)) {
            return Err(format!(
                "the password hash of auth user '{user}' is neither argon2 ($argon2...) nor bcrypt ($2b$...)"
            ));
        }
    }
    Ok(())
}

fn is_argon2(hash: &str) -> bool {
    argon2::PasswordHash::new(hash).is_ok_and(|h| h.algorithm.as_str().starts_with("argon2"))
}

fn is_bcrypt(hash: &str) -> bool {
    ["$2a$", "$2b$", "$2x$", "$2y$"]
        .iter()
        .any(|p| hash.starts_with(p))
}

/// `Authorization: Basic ...` to (user, password).
pub fn parse_basic(header: &str) -> Option<(String, String)> {
    let (scheme, value) = header.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(value.trim())
        .ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let (u, p) = text.split_once(':')?;
    Some((u.to_string(), p.to_string()))
}

fn verify_hash(password: &str, hash: &str) -> bool {
    if is_bcrypt(hash) {
        return bcrypt::verify(password, hash).unwrap_or(false);
    }
    use argon2::PasswordVerifier;
    match argon2::PasswordHash::new(hash) {
        Ok(h) => argon2::Argon2::default()
            .verify_password(password.as_bytes(), &h)
            .is_ok(),
        Err(_) => false,
    }
}

#[derive(Default)]
pub struct AuthCache {
    ok: Mutex<HashSet<[u8; 32]>>,
}

impl AuthCache {
    /// Verifies the `Authorization` header value against `users`.
    pub async fn check(&self, users: &BTreeMap<String, String>, header: Option<&str>) -> bool {
        let Some((user, password)) = header.and_then(parse_basic) else {
            return false;
        };
        let Some(hash) = users.get(&user) else {
            return false;
        };
        let key: [u8; 32] = Sha256::new()
            .chain_update(user.as_bytes())
            .chain_update([0])
            .chain_update(password.as_bytes())
            .chain_update([0])
            .chain_update(hash.as_bytes())
            .finalize()
            .into();
        if self.ok.lock().expect("auth cache").contains(&key) {
            return true;
        }
        let hash = hash.clone();
        let ok = tokio::task::spawn_blocking(move || verify_hash(&password, &hash))
            .await
            .unwrap_or(false);
        if ok {
            let mut set = self.ok.lock().expect("auth cache");
            if set.len() >= CACHE_LIMIT {
                set.clear();
            }
            set.insert(key);
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic() {
        assert_eq!(
            parse_basic("Basic dXNlcjpwYTpzcw=="),
            Some(("user".into(), "pa:ss".into()))
        );
        assert_eq!(parse_basic("Bearer x"), None);
        assert_eq!(parse_basic("Basic !!!"), None);
    }

    #[tokio::test]
    async fn verifies_bcrypt_and_argon2() {
        use argon2::PasswordHasher;
        let salt = argon2::password_hash::SaltString::encode_b64(b"0123456789abcdef").unwrap();
        let a = argon2::Argon2::default()
            .hash_password(b"secret", &salt)
            .unwrap()
            .to_string();
        let b = bcrypt::hash("secret", 4).unwrap();
        let users = BTreeMap::from([("a".to_string(), a), ("b".to_string(), b)]);
        validate_users(&users).unwrap();
        let cache = AuthCache::default();
        let hdr = |u: &str, p: &str| {
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"))
            )
        };
        for u in ["a", "b"] {
            assert!(cache.check(&users, Some(&hdr(u, "secret"))).await);
            assert!(cache.check(&users, Some(&hdr(u, "secret"))).await, "cached");
            assert!(!cache.check(&users, Some(&hdr(u, "wrong"))).await);
        }
        assert!(!cache.check(&users, Some(&hdr("c", "secret"))).await);
        assert!(!cache.check(&users, None).await);
        let bad = BTreeMap::from([("x".to_string(), "plaintext".to_string())]);
        assert!(validate_users(&bad).is_err());
    }
}
