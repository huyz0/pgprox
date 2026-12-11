//! SCRAM for tenant roles: the proof is checked here, against the verifier
//! the sidecar returned. ADR 0038.
//!
//! `pgprox-session` owns the message sequence and asks a
//! [`StaticCredentials`] for the arithmetic, which is how the admin path works
//! too. This is the second implementation of that trait: one per login, built
//! from what the sidecar said about one role, rather than one per node built
//! from a password in the environment.
//!
//! # An unknown role must look like a wrong password
//!
//! Postgres answers an unknown role with a mock challenge, so a client cannot
//! ask "does this role exist". The same here: when the sidecar refuses a role,
//! the exchange still runs, against a salt derived from the role name and a
//! key, and fails at the proof like any wrong password.
//!
//! The salt has to be the same every time for the same name, or two attempts
//! would tell an unknown role (salt changes) from a real one (salt stays).
//! It also has to be unpredictable, or anyone could compute what an unknown
//! role's salt would be and compare. So it is an HMAC of the name under a key:
//! `PGPROX_SCRAM_MOCK_KEY` if set, which is how every node in a fleet gives the
//! same answer, and a random key for this process otherwise.

use std::sync::OnceLock;

use pgprox_core::auth::ScramVerifier;
use pgprox_session::auth::{ScramChallenge, StaticCredentials};

/// The iteration count offered with a mock salt: Postgres's default, so a
/// mock challenge looks like a real role's.
pub const MOCK_ITERATIONS: u32 = 4096;

/// The environment variable a fleet-wide mock-salt key comes from.
pub const MOCK_KEY_VAR: &str = "PGPROX_SCRAM_MOCK_KEY";

/// What one login checks its proof against.
///
/// `verifier` is `None` for a role the sidecar refused, which makes every
/// proof fail after a full exchange.
pub struct RoleCredentials {
    role: String,
    verifier: Option<ScramVerifier>,
}

impl std::fmt::Debug for RoleCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The role, and whether it is known. The verifier redacts itself, but
        // there is nothing in it a log line needs.
        f.debug_struct("RoleCredentials")
            .field("role", &self.role)
            .field("known", &self.verifier.is_some())
            .finish()
    }
}

impl RoleCredentials {
    /// Credentials for a role the sidecar knows, or does not (`None`).
    #[must_use]
    pub fn new(role: impl Into<String>, verifier: Option<ScramVerifier>) -> Self {
        Self {
            role: role.into(),
            verifier,
        }
    }
}

impl StaticCredentials for RoleCredentials {
    fn challenge(&self, user: &str) -> Option<ScramChallenge> {
        if user != self.role {
            return None;
        }
        self.verifier.as_ref().map(|v| ScramChallenge {
            salt: v.salt.clone(),
            iterations: v.iterations,
        })
    }

    fn verify(&self, user: &str, auth_message: &str, proof: &str) -> Option<String> {
        if user != self.role {
            return None;
        }
        let verifier = self.verifier.as_ref()?;
        let stored_key = key(verifier.stored_key.expose())?;
        let server_key = key(verifier.server_key.expose())?;
        let proof = base64_decode(proof)?;

        // Constant time, inside `pgprox-auth`, as for the admin.
        pgprox_auth::scram::verify_client_proof(&proof, &stored_key, auth_message).ok()?;
        Some(base64_encode(
            &pgprox_auth::scram::server_signature_from_key(&server_key, auth_message),
        ))
    }
}

/// A base64 key of exactly 32 bytes, or `None`. A verifier whose key is the
/// wrong length fails the proof, which is what it should do.
fn key(text: &str) -> Option<[u8; 32]> {
    base64_decode(text)?.try_into().ok()
}

/// The salt offered for a role the sidecar does not know, base64.
///
/// `None` only when this process has no key and cannot make one, which means
/// the system has no entropy: the caller refuses the connection, as it does
/// for a cancel key. ADR 0019.
#[must_use]
pub fn mock_salt(role: &str) -> Option<String> {
    let key = mock_key()?;
    let tag = aws_lc_rs::hmac::sign(
        &aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, key),
        role.as_bytes(),
    );
    // Sixteen bytes, the length Postgres generates for a real salt.
    Some(base64_encode(&tag.as_ref()[..16]))
}

fn mock_key() -> Option<&'static [u8; 32]> {
    static KEY: OnceLock<Option<[u8; 32]>> = OnceLock::new();
    KEY.get_or_init(|| {
        use aws_lc_rs::rand::{SecureRandom as _, SystemRandom};
        if let Ok(configured) = std::env::var(MOCK_KEY_VAR) {
            return key_from(configured.as_bytes());
        }
        let mut bytes = [0_u8; 32];
        SystemRandom::new().fill(&mut bytes).ok().map(|()| bytes)
    })
    .as_ref()
}

/// Turns a configured key of any length into 32 bytes.
fn key_from(configured: &[u8]) -> Option<[u8; 32]> {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, configured);
    digest.as_ref().try_into().ok()
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(text).ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use pgprox_auth::scram::ScramKeys;
    use pgprox_core::secret::SecretString;

    /// A verifier as Postgres would store it for `password`.
    fn verifier(password: &str) -> ScramVerifier {
        let salt = b"0123456789abcdef";
        let keys = ScramKeys::derive(password.as_bytes(), salt, 4096).unwrap();
        ScramVerifier {
            iterations: 4096,
            salt: base64_encode(salt),
            stored_key: SecretString::new(base64_encode(&keys.stored_key)),
            server_key: SecretString::new(base64_encode(&keys.server_key)),
        }
    }

    const AUTH_MESSAGE: &str = "n=,r=abc,r=abcdef,s=c2FsdA==,i=4096,c=biws,r=abcdef";

    fn proof(password: &str) -> String {
        let keys = ScramKeys::derive(password.as_bytes(), b"0123456789abcdef", 4096).unwrap();
        base64_encode(&pgprox_auth::scram::client_proof(&keys, AUTH_MESSAGE))
    }

    #[test]
    fn the_right_password_passes_and_the_server_signs_what_the_client_expects() {
        let creds = RoleCredentials::new("acme_app", Some(verifier("hunter2")));
        let signature = creds
            .verify("acme_app", AUTH_MESSAGE, &proof("hunter2"))
            .expect("the right password was refused");

        // What a client that knows the password checks the answer against.
        let keys = ScramKeys::derive(b"hunter2", b"0123456789abcdef", 4096).unwrap();
        assert_eq!(
            signature,
            base64_encode(&pgprox_auth::scram::server_signature(&keys, AUTH_MESSAGE))
        );
    }

    #[test]
    fn a_wrong_password_another_role_or_an_unknown_role_fails() {
        let creds = RoleCredentials::new("acme_app", Some(verifier("hunter2")));
        assert!(
            creds
                .verify("acme_app", AUTH_MESSAGE, &proof("hunter3"))
                .is_none()
        );
        assert!(
            creds
                .verify("globex_app", AUTH_MESSAGE, &proof("hunter2"))
                .is_none()
        );
        assert!(
            creds
                .verify("acme_app", AUTH_MESSAGE, "not base64!")
                .is_none()
        );

        let unknown = RoleCredentials::new("nobody", None);
        assert!(unknown.challenge("nobody").is_none());
        assert!(
            unknown
                .verify("nobody", AUTH_MESSAGE, &proof("hunter2"))
                .is_none()
        );
    }

    #[test]
    fn a_known_role_is_challenged_with_its_own_salt() {
        let creds = RoleCredentials::new("acme_app", Some(verifier("hunter2")));
        let challenge = creds.challenge("acme_app").unwrap();
        assert_eq!(challenge.salt, base64_encode(b"0123456789abcdef"));
        assert_eq!(challenge.iterations, 4096);
        assert!(creds.challenge("globex_app").is_none());
    }

    #[test]
    fn a_verifier_with_short_keys_fails_the_proof_rather_than_panicking() {
        let mut bad = verifier("hunter2");
        bad.stored_key = SecretString::new(base64_encode(b"short"));
        let creds = RoleCredentials::new("acme_app", Some(bad));
        assert!(
            creds
                .verify("acme_app", AUTH_MESSAGE, &proof("hunter2"))
                .is_none()
        );
    }

    #[test]
    fn a_mock_salt_is_stable_per_role_and_differs_between_roles() {
        let a = mock_salt("nobody").unwrap();
        assert_eq!(a, mock_salt("nobody").unwrap());
        assert_ne!(a, mock_salt("someone_else").unwrap());
        assert_eq!(base64_decode(&a).unwrap().len(), 16);
    }

    #[test]
    fn a_configured_key_of_any_length_becomes_32_bytes() {
        assert_eq!(key_from(b"x").unwrap().len(), 32);
        assert_ne!(key_from(b"x"), key_from(b"y"));
    }

    #[test]
    fn the_debug_form_names_the_role_and_nothing_secret() {
        let v = verifier("hunter2");
        let stored = v.stored_key.expose().to_owned();
        let printed = format!("{:?}", RoleCredentials::new("acme_app", Some(v)));
        assert!(printed.contains("acme_app"));
        assert!(!printed.contains(&stored));
    }
}
