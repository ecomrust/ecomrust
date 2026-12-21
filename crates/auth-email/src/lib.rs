//! Staff password proofs.
//!
//! A proof names the normalized email and nothing else. Roles, permissions,
//! and scope are not decided here.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use argon2::{Algorithm, Argon2, Params, Version};
use password_hash::phc::PasswordHash;

/// Argon2id memory floor, in kibibytes (OWASP).
pub const ARGON2_MEMORY_KIB: u32 = 19456;

/// Argon2id time cost floor.
pub const ARGON2_TIME_COST: u32 = 2;

/// Argon2id parallelism floor.
pub const ARGON2_PARALLELISM: u32 = 1;

/// Passwords longer than this are rejected before Argon2 runs.
const MAX_PASSWORD_BYTES: usize = 1024;

/// Identity established by a password check.
///
/// The only field is the email. This type does not carry grants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthProof {
    /// Normalized staff email.
    pub email: String,
}

/// Password hashing or verification failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// The hasher refused the password or the stored string.
    Rejected,
}

/// Hashes `password` as an Argon2id PHC string at the locked cost floor.
///
/// # Errors
///
/// Returns [`AuthError::Rejected`] when the password is empty, longer than
/// 1024 bytes, or the hasher cannot produce a PHC string.
pub fn hash_password(password: &str) -> Result<String, AuthError> {
    let password = password_bytes(password)?;
    let hash = hasher()?
        .hash_password(password)
        .map_err(|_| AuthError::Rejected)?;
    Ok(hash.to_string())
}

/// Checks `password` against a stored PHC string and returns an email proof.
///
/// `email` is trimmed and lowercased. Costs below the floor are rejected even
/// when the password matches. The proof carries that email and nothing else.
///
/// # Errors
///
/// Returns [`AuthError::Rejected`] when the email is blank, the password does
/// not match, the PHC is not Argon2id, or any cost is below the floor.
pub fn verify_password(email: &str, password: &str, stored: &str) -> Result<AuthProof, AuthError> {
    let email = normalize_email(email)?;
    let password = password_bytes(password)?;
    let parsed = PasswordHash::new(stored).map_err(|_| AuthError::Rejected)?;
    hasher()?
        .verify_password(password, &parsed)
        .map_err(|_| AuthError::Rejected)?;
    if !meets_cost_floor(&parsed)? {
        return Err(AuthError::Rejected);
    }
    Ok(AuthProof { email })
}

fn hasher() -> Result<Argon2<'static>, AuthError> {
    let params = Params::new(
        ARGON2_MEMORY_KIB,
        ARGON2_TIME_COST,
        ARGON2_PARALLELISM,
        None,
    )
    .map_err(|_| AuthError::Rejected)?;
    Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
}

fn password_bytes(password: &str) -> Result<&[u8], AuthError> {
    let bytes = password.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_PASSWORD_BYTES {
        return Err(AuthError::Rejected);
    }
    Ok(bytes)
}

fn normalize_email(email: &str) -> Result<String, AuthError> {
    let email = email.trim().to_lowercase();
    if email.is_empty() {
        return Err(AuthError::Rejected);
    }
    Ok(email)
}

/// Password check already succeeded. Reject a non-Argon2id string or any cost
/// under the locked floor. `Params::try_from` fails closed on a cost the
/// algorithm itself will not accept (for example parallelism of zero).
fn meets_cost_floor(parsed: &PasswordHash) -> Result<bool, AuthError> {
    let algorithm =
        Algorithm::try_from(parsed.algorithm.as_str()).map_err(|_| AuthError::Rejected)?;
    if algorithm != Algorithm::Argon2id {
        return Ok(false);
    }
    let params = Params::try_from(parsed).map_err(|_| AuthError::Rejected)?;
    Ok(params.m_cost() >= ARGON2_MEMORY_KIB
        && params.t_cost() >= ARGON2_TIME_COST
        && params.p_cost() >= ARGON2_PARALLELISM)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_password_emits_argon2id_phc_at_the_cost_floor() {
        let phc = hash_password("correct horse battery staple").expect("hash at the cost floor");
        assert!(
            phc.starts_with("$argon2id$"),
            "algorithm must be Argon2id: {phc}"
        );
        assert!(phc.contains("m=19456"), "memory floor missing: {phc}");
        assert!(phc.contains("t=2"), "time floor missing: {phc}");
        assert!(phc.contains("p=1"), "parallelism floor missing: {phc}");
    }

    #[test]
    fn verify_rejects_stored_string_below_the_cost_floor() {
        let strong =
            hash_password("pw").expect("a floor hash must exist before weak strings are judged");
        assert!(
            strong.contains("m=19456"),
            "reference hash must meet the floor: {strong}"
        );
        let weak_parallelism = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHQ$aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            .replace("p=1", "p=0");
        for weak in [
            "$argon2id$v=19$m=4096,t=2,p=1$c2FsdHNhbHQ$aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "$argon2id$v=19$m=19456,t=1,p=1$c2FsdHNhbHQ$aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            weak_parallelism.as_str(),
        ] {
            let verdict = verify_password("ada@example.test", "pw", weak);
            assert!(
                verdict.is_err(),
                "cost below m=19456,t=2,p=1 must be rejected: {weak}"
            );
        }
    }

    #[test]
    fn verify_rejects_a_weaker_hash_of_the_matching_password() {
        let weak_params = Params::new(8_192, ARGON2_TIME_COST, ARGON2_PARALLELISM, None)
            .expect("8192 KiB is a valid Argon2 memory cost");
        let weak = Argon2::new(Algorithm::Argon2id, Version::V0x13, weak_params)
            .hash_password(b"pw")
            .expect("weak phc")
            .to_string();
        assert!(
            weak.contains("m=8192"),
            "fixture must be below the memory floor: {weak}"
        );
        let verdict = verify_password("ada@example.test", "pw", &weak);
        assert!(
            verdict.is_err(),
            "a matching password must still fail when memory is below 19456"
        );
    }

    #[test]
    fn verify_fails_when_the_password_does_not_match() {
        let phc = hash_password("right-secret").expect("hash");
        let verdict = verify_password("ada@example.test", "wrong-secret", &phc);
        assert!(verdict.is_err(), "a different password must not verify");
    }

    #[test]
    fn auth_proof_exposes_email_and_has_no_grant_field() {
        let phc = hash_password("right-secret").expect("hash");
        let proof = verify_password("  Ada@Example.Test ", "right-secret", &phc)
            .expect("matching password at the floor");
        assert_eq!(proof.email, "ada@example.test");
        let AuthProof { email } = proof;
        assert_eq!(email, "ada@example.test");
    }
}
