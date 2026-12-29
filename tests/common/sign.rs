//! Signed index records for tests: a throwaway SLH-DSA-SHA2-128s key and the envelope format of
//! craft-font-index's `docs/signing.md`.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use craft_font_store::{Algorithm, PublicKey, Signer, Trust};
use slh_dsa::signature::Keypair;
use slh_dsa::{Sha2_128s, SigningKey};

pub const REPO: &str = "storytold/craft-font-index";

pub struct Key(SigningKey<Sha2_128s>);

impl Key {
    pub fn new() -> Self {
        Self(SigningKey::new(&mut rand::rng()))
    }

    fn public(&self) -> PublicKey {
        PublicKey::from_raw(
            Algorithm::SlhDsaSha2_128s,
            &self.0.verifying_key().to_bytes(),
        )
        .unwrap()
    }

    /// A trust whose only CI signer is this key.
    pub fn trust(&self) -> Trust {
        Trust::new(REPO, vec![Signer::new(vec![self.public()])], vec![])
    }

    /// A trust whose only CI signer is this key and whose only root signer is `root`.
    pub fn trust_with_root(&self, root: &Key) -> Trust {
        Trust::new(
            REPO,
            vec![Signer::new(vec![self.public()])],
            vec![Signer::new(vec![root.public()])],
        )
    }

    /// A key list file whose only CI signer is this key.
    pub fn key_list(&self, serial: u64) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "format": 1,
            "serial": serial,
            "pin_floor": 0,
            "ci_signers": [[{
                "alg": Algorithm::SlhDsaSha2_128s.name(),
                "key": STANDARD.encode(self.0.verifying_key().to_bytes()),
            }]],
        }))
        .unwrap()
    }

    /// The signature envelope over `message`.
    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        let sig = self.0.try_sign_with_context(message, &[], None).unwrap();
        serde_json::to_vec(&serde_json::json!({
            "format": 1,
            "signatures": [{
                "alg": Algorithm::SlhDsaSha2_128s.name(),
                "key": self.public().id(),
                "sig": STANDARD.encode(sig.to_bytes()),
            }],
        }))
        .unwrap()
    }
}

/// A record file: its exact bytes.
pub fn record(commit: &str, sources_sha256: &str, issued: u64) -> Vec<u8> {
    format!(
        r#"{{"format":1,"repo":"{REPO}","commit":"{commit}","sources_sha256":"{sources_sha256}","issued":{issued},"reader":"1.3"}}"#
    )
    .into_bytes()
}
