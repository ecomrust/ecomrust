//! Staff password proofs.
//!
//! A proof names the normalized email and nothing else. Roles, permissions,
//! and scope are not decided here.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use argon2::{Algorithm, Argon2, Params, Version};
use password_hash::phc::PasswordHash;
use sha2::{Digest, Sha256};

/// Argon2id memory floor, in kibibytes (OWASP).
pub const ARGON2_MEMORY_KIB: u32 = 19456;

/// Argon2id time cost floor.
pub const ARGON2_TIME_COST: u32 = 2;

/// Argon2id parallelism floor.
pub const ARGON2_PARALLELISM: u32 = 1;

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
/// Returns [`AuthError::Rejected`] until the hasher is implemented.
pub fn hash_password(password: &str) -> Result<String, AuthError> {
    let params = Params::new(
        ARGON2_MEMORY_KIB,
        ARGON2_TIME_COST,
        ARGON2_PARALLELISM,
        None,
    )
    .map_err(|_| AuthError::Rejected)?;
    let _hasher = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    // sha2 is the digest for opaque session tokens. The password proof is Argon2id.
    let _ = Sha256::digest(password.as_bytes());
    Err(AuthError::Rejected)
}

/// Checks `password` against a stored PHC string and returns an email proof.
///
/// Costs below the floor are rejected even when the password matches.
///
/// # Errors
///
/// Returns [`AuthError::Rejected`] when the password does not match, the PHC
/// is not Argon2id, or any cost is below the floor.
pub fn verify_password(password: &str, stored: &str) -> Result<AuthProof, AuthError> {
    let _parsed = PasswordHash::new(stored).ok();
    let _ = password;
    Err(AuthError::Rejected)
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
        let strong = hash_password("pw").expect("a floor hash must exist before weak strings are judged");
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
            let verdict = verify_password("pw", &weak);
            assert!(
                verdict.is_err(),
                "cost below m=19456,t=2,p=1 must be rejected: {weak}"
            );
        }
    }

    #[test]
    fn verify_fails_when_the_password_does_not_match() {
        let phc = hash_password("right-secret").expect("hash");
        let verdict = verify_password("wrong-secret", &phc);
        assert!(
            verdict.is_err(),
            "a different password must not verify"
        );
    }

    #[test]
    fn auth_proof_exposes_email_and_has_no_grant_field() {
        let proof = AuthProof {
            email: "ada@example.test".to_string(),
        };
        let AuthProof { email } = proof;
        assert_eq!(email, "ada@example.test");
    }
}
