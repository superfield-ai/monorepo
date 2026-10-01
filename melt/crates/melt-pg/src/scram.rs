//! SCRAM-SHA-256 client (RFC 5802, RFC 7677) for Postgres authentication.
//! Limitation: the password is used as UTF-8 bytes with no SASLprep. Non-ASCII passwords may not match.

use crate::base64;
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, PartialEq, Eq)]
pub enum ScramError {
    Malformed(&'static str),
    /// The server did not prove it knows the password.
    ServerSignatureMismatch,
    IterationsOutOfRange,
}

const MAX_ITERATIONS: u32 = 1_000_000;

pub struct Client {
    nonce: String,
    first_bare: String,
    expected_server_sig: Option<Vec<u8>>,
}

fn hmac(key: &[u8], data: &[u8]) -> HmacSha256 {
    let mut m = <HmacSha256 as KeyInit>::new_from_slice(key).expect("hmac accepts any key length");
    m.update(data);
    m
}

fn attr(msg: &str, key: char) -> Option<&str> {
    msg.split(',')
        .find_map(|p| p.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

impl Client {
    /// `nonce` must be random and printable without commas. Postgres ignores the SCRAM user name.
    pub fn new(nonce: &str) -> Client {
        Client::with_user("", nonce)
    }

    pub fn with_user(user: &str, nonce: &str) -> Client {
        Client {
            nonce: nonce.into(),
            first_bare: format!("n={user},r={nonce}"),
            expected_server_sig: None,
        }
    }

    /// The first message, including the gs2 header.
    pub fn first_message(&self) -> String {
        format!("n,,{}", self.first_bare)
    }

    /// Consume the server-first message. Returns the client-final message.
    pub fn final_message(
        &mut self,
        password: &[u8],
        server_first: &str,
    ) -> Result<String, ScramError> {
        let combined = attr(server_first, 'r').ok_or(ScramError::Malformed("no server nonce"))?;
        if !combined.starts_with(&self.nonce) || combined.len() == self.nonce.len() {
            return Err(ScramError::Malformed(
                "server nonce does not extend client nonce",
            ));
        }
        let salt = attr(server_first, 's')
            .and_then(base64::decode)
            .ok_or(ScramError::Malformed("bad salt"))?;
        let iters: u32 = attr(server_first, 'i')
            .and_then(|i| i.parse().ok())
            .ok_or(ScramError::Malformed("bad iteration count"))?;
        if iters == 0 || iters > MAX_ITERATIONS {
            return Err(ScramError::IterationsOutOfRange);
        }

        let mut salted = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(password, &salt, iters, &mut salted);
        let client_key = hmac(&salted, b"Client Key").finalize().into_bytes();
        let stored_key = Sha256::digest(client_key);
        let without_proof = format!("c=biws,r={combined}");
        let auth_message = format!("{},{server_first},{without_proof}", self.first_bare);
        let client_sig = hmac(&stored_key, auth_message.as_bytes())
            .finalize()
            .into_bytes();
        let proof: Vec<u8> = client_key
            .iter()
            .zip(client_sig.iter())
            .map(|(a, b)| a ^ b)
            .collect();

        let server_key = hmac(&salted, b"Server Key").finalize().into_bytes();
        self.expected_server_sig = Some(
            hmac(&server_key, auth_message.as_bytes())
                .finalize()
                .into_bytes()
                .to_vec(),
        );
        Ok(format!("{without_proof},p={}", base64::encode(&proof)))
    }

    /// Check the server-final message. Comparison is constant time.
    pub fn verify_server(&self, server_final: &str) -> Result<(), ScramError> {
        let expected = self
            .expected_server_sig
            .as_ref()
            .ok_or(ScramError::Malformed("final message not built"))?;
        let got = attr(server_final, 'v')
            .and_then(base64::decode)
            .ok_or(ScramError::Malformed("no server signature"))?;
        let mut diff = expected.len() ^ got.len();
        for (a, b) in expected.iter().zip(got.iter()) {
            diff |= usize::from(a ^ b);
        }
        if diff == 0 {
            Ok(())
        } else {
            Err(ScramError::ServerSignatureMismatch)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 7677 section 3.
    const NONCE: &str = "rOprNGfwEbeRWgbNEkqO";
    const SERVER_FIRST: &str =
        "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
    const CLIENT_FINAL: &str = "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=";
    const SERVER_FINAL: &str = "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=";

    #[test]
    fn rfc7677_vector() {
        let mut c = Client::with_user("user", NONCE);
        assert_eq!(c.first_message(), "n,,n=user,r=rOprNGfwEbeRWgbNEkqO");
        assert_eq!(
            c.final_message(b"pencil", SERVER_FIRST).unwrap(),
            CLIENT_FINAL
        );
        c.verify_server(SERVER_FINAL).unwrap();
    }

    #[test]
    fn wrong_password_fails_server_check() {
        let mut c = Client::with_user("user", NONCE);
        c.final_message(b"pencil2", SERVER_FIRST).unwrap();
        assert_eq!(
            c.verify_server(SERVER_FINAL),
            Err(ScramError::ServerSignatureMismatch)
        );
    }

    #[test]
    fn rejects_foreign_nonce_and_bad_iterations() {
        let mut c = Client::with_user("user", NONCE);
        assert!(c
            .final_message(b"x", "r=other,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096")
            .is_err());
        assert!(c
            .final_message(b"x", &SERVER_FIRST.replace("i=4096", "i=0"))
            .is_err());
        assert_eq!(
            c.final_message(b"x", &SERVER_FIRST.replace("i=4096", "i=999999999")),
            Err(ScramError::IterationsOutOfRange)
        );
    }
}
